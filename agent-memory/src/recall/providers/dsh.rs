//! DSH (DeepSeek Harness) session logs (`dsh-jsonl`).
//!
//! Layout: `<root>/<project-slug>/<session-dir>/<generation file>`.
//!
//! * `<project-slug>` is a lossy encoding of the session `cwd`; it is never
//!   decoded. The authoritative cwd is the header line.
//! * `<session-dir>` is `session-…` for a top-level session and a bare UUID for
//!   a subagent (worker).
//! * One directory can hold several immutable generations:
//!   `session.jsonl.zstd` (logical format v0/v1), `session.v3.jsonl.zstd` and
//!   `session.v4.jsonl.zstd`. Only the highest generation is read. A generation
//!   this build does not know (for example `session.v5.jsonl.zstd`) makes the
//!   whole directory `SCHEMA_UNSUPPORTED`; the reader never guesses.
//!
//! Physical shape: one per-session append-only logical JSONL stream stored as a
//! sequence of checksummed Zstandard frames. Reading is frame by frame: a torn
//! last frame stops the stream at the last complete line and is disclosed as
//! `partial_tail`, while an interior corrupt frame is `RECORD_SKIPPED`. A
//! plaintext `.jsonl` carrier (DSH configured with `compression: none`) is read
//! as one region with the same line rules.
//!
//! Projection (one definition shared by search, the live index, `memory_read`
//! and `memory_recent`, so a tail ref and a search-hit ref are byte-identical):
//! user/assistant text blocks, `tool/call` inputs and `tool/result` outputs.
//! `reasoning`, `system/message`, `agent/inbox/spliced`, chunks and every other
//! envelope are not projected.

use crate::recall::budget::Budget;
use crate::recall::config::SourceConfig;
use crate::recall::contract::{
    codes, status, ROLE_ASSISTANT, ROLE_TOOL, ROLE_USER, SCHEMA_DSH_JSONL, SCORE_KIND_NONE,
    UNIT_KIND_TEXT, UNIT_KIND_TOOL_INPUT, UNIT_KIND_TOOL_OUTPUT,
};
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::port::reader::rel_from_root;
use crate::recall::port::Health;
use crate::recall::providers::{rank_hits, ScanMeta, SourceHit, SourceOutcome};
use crate::recall::refs::{Fingerprint, HitRef, Locator};
use crate::recall::text::{fold_ascii, lexical_match, snippet};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Logical (decompressed) byte ceiling for one session log. It is shared by
/// search, index, readback and the recent tail so one session can never make a
/// request unbounded.
pub const DSH_SCAN_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
/// Physical (compressed) file ceiling: a file above it is refused instead of
/// being read into memory.
pub const DSH_PHYSICAL_LIMIT_BYTES: u64 = 256 * 1024 * 1024;
/// Highest logical session format generation this build understands.
pub const DSH_MAX_GENERATION: u32 = 4;
/// Streaming decode chunk. A frame is never materialized whole: it is fed to
/// the accumulator in chunks so [`DSH_SCAN_LIMIT_BYTES`] applies while decoding
/// (a high-ratio frame cannot allocate more than the ceiling plus one chunk).
const STREAM_CHUNK_BYTES: usize = 256 * 1024;
/// The header reader stops after this many decoded bytes (the header is line 0).
const HEADER_DECODE_LIMIT_BYTES: usize = 1024 * 1024;

/// One immutable generation file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DshGeneration {
    /// `session.jsonl.zstd`: logical format v0 or v1 (header decides).
    Legacy,
    V3,
    V4,
}

impl DshGeneration {
    pub fn version(self) -> u32 {
        match self {
            DshGeneration::Legacy => 1,
            DshGeneration::V3 => 3,
            DshGeneration::V4 => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshFilename {
    Supported(DshGeneration),
    /// A canonical `session.vN` name this build does not read.
    Unsupported(u32),
}

/// Parse one canonical generation filename. `.jsonl.zstd` (the default DSH
/// storage) and plaintext `.jsonl` are both accepted; temporary, uppercase,
/// leading-zero and non-`session` names are not generation files.
///
/// Canonical `session.v1.jsonl(.zstd)` / `session.v2.jsonl(.zstd)` parse as
/// [`DshFilename::Unsupported`]: their header shape is not implemented, so the
/// directory is refused (`SCHEMA_UNSUPPORTED`) instead of being read with the
/// v0/v1 rules.
pub fn parse_log_filename(name: &str) -> Option<DshFilename> {
    let stem = name
        .strip_suffix(".zstd")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    if stem == "session" {
        return Some(DshFilename::Supported(DshGeneration::Legacy));
    }
    let rest = stem.strip_prefix("session.v")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let version: u32 = rest.parse().ok()?;
    if rest != version.to_string() {
        return None;
    }
    Some(match version {
        3 => DshFilename::Supported(DshGeneration::V3),
        4 => DshFilename::Supported(DshGeneration::V4),
        other => DshFilename::Unsupported(other),
    })
}

// ---------------------------------------------------------------------------
// Enumeration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DshSessionFile {
    /// `<project-slug>/<session-dir>` (forward slashes).
    pub rel_dir: String,
    /// `<project-slug>/<session-dir>/<carrier>` (forward slashes).
    pub rel_path: String,
    pub path: PathBuf,
    pub generation: DshGeneration,
    pub dir_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct DshInventory {
    pub sessions: Vec<DshSessionFile>,
    /// Session directories whose highest generation is unknown.
    pub unsupported: Vec<String>,
}

fn is_dir_entry(entry: &std::fs::DirEntry) -> bool {
    entry
        .metadata()
        .map(|kind| kind.is_dir() && !crate::recall::port::reader::is_link_or_reparse(&kind))
        .unwrap_or(false)
}

/// Enumerate every `<root>/<project>/<session-dir>` and select its highest
/// readable generation. Symlinks are never followed.
pub fn inventory(root: &Path) -> Result<DshInventory, String> {
    inventory_inner(root, None)
}

/// Only the mapped automatic projection needs to detect collisions with
/// unsupported carriers. Such headers can veto an ID but never grant access.
pub(in crate::recall) fn mapped_inventory(
    root: &Path,
    veto: &mut dyn FnMut(String),
) -> Result<DshInventory, String> {
    inventory_inner(root, Some(veto))
}

fn inventory_inner(
    root: &Path,
    mut veto: Option<&mut dyn FnMut(String)>,
) -> Result<DshInventory, String> {
    if crate::recall::host_instr::has_link_on_path(root) {
        return Err("linked dsh source".to_string());
    }
    let entries = std::fs::read_dir(root)
        .map_err(|error| format!("dsh root cannot be enumerated: {error}"))?;
    let mut projects: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("dsh root cannot be enumerated: {error}"))?;
        if is_dir_entry(&entry) {
            projects.push(entry.path());
        }
    }
    projects.sort();
    let mut sessions = Vec::new();
    let mut unsupported = Vec::new();
    for project in projects {
        let Some(project_name) = project.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(children) = std::fs::read_dir(&project) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = Vec::new();
        for child in children.flatten() {
            if is_dir_entry(&child) {
                dirs.push(child.path());
            }
        }
        dirs.sort();
        for dir in dirs {
            let Some(dir_name) = dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut best: Option<(DshGeneration, String)> = None;
            let mut future: Option<u32> = None;
            let mut unsupported_names = Vec::new();
            for file in files.flatten() {
                let Ok(file_type) = file.metadata() else {
                    continue;
                };
                if crate::recall::port::reader::is_link_or_reparse(&file_type)
                    || !file_type.is_file()
                {
                    continue;
                }
                let name = file.file_name().to_string_lossy().to_string();
                match parse_log_filename(&name) {
                    Some(DshFilename::Supported(generation)) => {
                        if best
                            .as_ref()
                            .map(|(current, _)| generation > *current)
                            .unwrap_or(true)
                        {
                            best = Some((generation, name));
                        }
                    }
                    Some(DshFilename::Unsupported(version)) => {
                        if veto.is_some() {
                            unsupported_names.push((version, name));
                        }
                        future = Some(future.unwrap_or(0).max(version));
                    }
                    None => {}
                }
            }
            let rel_dir = format!("{project_name}/{dir_name}");
            let supported_version = best.as_ref().map(|(g, _)| g.version()).unwrap_or(0);
            if let Some(version) = future {
                // Collision evidence is independent of normal generation
                // selection. Include v0 alone and v1 tied with a legacy log.
                if version >= supported_version {
                    if let Some(reject) = veto.as_mut() {
                        for (generation, name) in unsupported_names {
                            if generation == version {
                                if let Ok(header) =
                                    read_header(&dir.join(&name), &format!("{rel_dir}/{name}"))
                                {
                                    reject(header.session_id);
                                }
                            }
                        }
                    }
                }
                if version > supported_version || (veto.is_some() && best.is_none()) {
                    unsupported.push(rel_dir);
                    continue;
                }
            }
            let Some((generation, name)) = best else {
                continue;
            };
            sessions.push(DshSessionFile {
                rel_dir: rel_dir.clone(),
                rel_path: format!("{rel_dir}/{name}"),
                path: dir.join(&name),
                generation,
                dir_name: dir_name.to_string(),
            });
        }
    }
    sessions.sort_by(|left, right| left.rel_dir.cmp(&right.rel_dir));
    unsupported.sort();
    Ok(DshInventory {
        sessions,
        unsupported,
    })
}

// ---------------------------------------------------------------------------
// Frame-level reading
// ---------------------------------------------------------------------------

/// How much of the physical stream is readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshReadState {
    /// Every frame decoded and ended on a complete line.
    Complete,
    /// The last frame is torn or fails its checksum (the documented crashed
    /// append). Complete lines before it are usable.
    PartialTail,
    /// An interior frame is corrupt, or the logical cap was hit: the session is
    /// counted `RECORD_SKIPPED`.
    Corrupt,
}

pub struct DshLog {
    pub rel_path: String,
    pub physical_len: u64,
    pub frames: usize,
    /// Physical frames decoded (`frames` for every streaming decode).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) decoded_frames: usize,
    pub state: DshReadState,
    /// The full-read decompressed stream exceeded [`DSH_SCAN_LIMIT_BYTES`].
    pub truncated: bool,
    /// A tail read dropped older complete lines to stay inside the ceiling.
    pub window_truncated: bool,
    /// Whether the decoded stream inspected every frame and carries complete
    /// stream metadata (always `true` for the exact streaming decoder).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) tail_metadata_complete: bool,
    /// Logical line index of the first retained line.
    first_index: u64,
    logical: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct DshLine<'a> {
    /// 0-based logical line index (the header is line 0).
    pub index: u64,
    /// Line bytes without the terminating `\n` (a trailing `\r` is stripped).
    pub bytes: &'a [u8],
    /// Byte offset of this line's first byte inside the logical stream. The
    /// archive collector uses it as the record's logical source offset.
    pub start: u64,
    /// Byte offset just past the terminating `\n` (the start of the next line).
    pub end: u64,
}

pub struct DshLines<'a> {
    bytes: &'a [u8],
    position: usize,
    index: u64,
    done: bool,
}

impl<'a> Iterator for DshLines<'a> {
    type Item = DshLine<'a>;

    fn next(&mut self) -> Option<DshLine<'a>> {
        if self.done {
            return None;
        }
        let rest = &self.bytes[self.position..];
        let Some(offset) = rest.iter().position(|byte| *byte == b'\n') else {
            // A trailing fragment without a newline is a torn append, not a
            // line: it is never produced.
            self.done = true;
            return None;
        };
        let mut end = offset;
        while end > 0 && rest[end - 1] == b'\r' {
            end -= 1;
        }
        let line = DshLine {
            index: self.index,
            bytes: &rest[..end],
            start: self.position as u64,
            end: (self.position + offset + 1) as u64,
        };
        self.position += offset + 1;
        self.index += 1;
        Some(line)
    }
}

impl DshLog {
    pub fn lines(&self) -> DshLines<'_> {
        DshLines {
            bytes: &self.logical,
            position: 0,
            index: self.first_index,
            done: false,
        }
    }

    /// Complete lines only (a torn fragment is not counted).
    pub fn line_count(&self) -> u64 {
        self.first_index + self.logical.iter().filter(|byte| **byte == b'\n').count() as u64
    }

    pub fn first_line(&self) -> Option<&[u8]> {
        self.lines().next().map(|line| line.bytes)
    }

    /// The retained logical bytes (the archive collector commits exact slices
    /// of this stream).
    pub fn logical_bytes(&self) -> &[u8] {
        &self.logical
    }
}

/// Build a [`DshLog`] from already-decoded logical bytes: stage-2 S5 rebuilds
/// committed evidence into memory, and the archive-fallback readback must run
/// the same line/projection rules as a live carrier instead of a second scanner.
pub fn log_from_logical(rel_path: &str, logical: Vec<u8>) -> DshLog {
    DshLog {
        rel_path: rel_path.to_string(),
        physical_len: logical.len() as u64,
        frames: 0,
        decoded_frames: 0,
        state: DshReadState::Complete,
        truncated: false,
        window_truncated: false,
        tail_metadata_complete: true,
        first_index: 0,
        logical,
    }
}

fn zstd_magic_at(bytes: &[u8]) -> Option<usize> {
    const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    bytes.windows(4).position(|window| window == MAGIC)
}

/// Split the physical stream into complete frames. Bytes after the last
/// complete frame are classified: a torn/unreadable tail is `partial_tail`,
/// while a damaged frame followed by a readable frame is `corrupt`.
fn frame_spans(bytes: &[u8]) -> (Vec<(usize, usize)>, DshReadState, u64) {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut state = DshReadState::Complete;
    let mut corrupt = 0u64;
    let mut position = 0usize;
    while position < bytes.len() {
        match zstd::zstd_safe::find_frame_compressed_size(&bytes[position..]) {
            Ok(size) if size > 0 => {
                if position + size > bytes.len() {
                    // The declared frame runs past EOF: the tail is torn.
                    state = DshReadState::PartialTail;
                    break;
                }
                spans.push((position, position + size));
                position += size;
            }
            _ => {
                // Damaged header/body. Try to resynchronize on the next frame
                // magic; a later readable frame proves the damage is interior.
                if let Some(offset) = zstd_magic_at(&bytes[position.saturating_add(1)..]) {
                    let candidate = position + 1 + offset;
                    if let Ok(size) =
                        zstd::zstd_safe::find_frame_compressed_size(&bytes[candidate..])
                    {
                        if size > 0 && candidate + size <= bytes.len() {
                            corrupt += 1;
                            state = DshReadState::Corrupt;
                            position = candidate;
                            continue;
                        }
                    }
                }
                state = DshReadState::PartialTail;
                break;
            }
        }
    }
    (spans, state, corrupt)
}

/// Decode a carrier. `keep_tail` retains only the last
/// [`DSH_SCAN_LIMIT_BYTES`] of the logical stream (counting dropped lines so
/// absolute indices stay exact); otherwise the head is kept and decoding stops
/// at the ceiling (`truncated`), so a frame is never fully materialized.
/// A build can inspect the exact physical bytes that it is about to decode.
fn decode_stream(
    path: &Path,
    rel_path: &str,
    keep_tail: bool,
    inspect: Option<&mut dyn FnMut(&[u8])>,
) -> Result<DshLog, String> {
    let metadata = std::fs::metadata(path).map_err(|error| format!("{rel_path}: {error}"))?;
    if metadata.len() > DSH_PHYSICAL_LIMIT_BYTES {
        return Err(format!(
            "{rel_path}: carrier exceeds the physical read ceiling ({} bytes)",
            metadata.len()
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("{rel_path}: {error}"))?;
    if let Some(visit) = inspect {
        visit(&bytes);
    }
    let compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.ends_with(".zstd"))
        .unwrap_or(false);
    // Always use the exact streaming decoder (reused DCtx + O(1) chunk ring
    // buffer): every frame checksum, metadata event, and line boundary is
    // verified without approximate frame skipping (`W1-F16`).
    let mut stream = Accumulator::new(keep_tail);
    // One decoder context and one scratch buffer serve every frame: a
    // multi-frame carrier used to allocate a fresh DCtx and a zeroed 256 KiB
    // buffer per frame.
    let mut scratch = vec![0u8; STREAM_CHUNK_BYTES];

    let (frames, mut state) = if compressed {
        let (spans, mut state, mut corrupt_frames) = frame_spans(&bytes);
        let mut decoder = zstd::stream::raw::Decoder::new().map_err(|error| error.to_string())?;
        for (position, (start, end)) in spans.iter().enumerate() {
            // Streaming decode: the frame's logical bytes are consumed in
            // chunks, and the head cap stops reading as soon as it is reached.
            // A frame that fails is rolled back for a head read, so a corrupt
            // frame contributes no lines (its decoded prefix is discarded).
            let mark = stream.mark();
            let decoded = decode_frame(
                &mut decoder,
                &bytes[*start..*end],
                &mut scratch,
                &mut stream,
            );
            if decoded.is_err() {
                stream.rollback(mark);
                corrupt_frames += 1;
                state = if position + 1 == spans.len() && state == DshReadState::Complete {
                    DshReadState::PartialTail
                } else {
                    DshReadState::Corrupt
                };
                break;
            }
            if stream.truncated {
                break;
            }
        }
        if corrupt_frames > 0 && state == DshReadState::Complete {
            state = DshReadState::PartialTail;
        }
        (spans.len(), state)
    } else {
        // `compression = none`: one logical region. A trailing fragment without
        // a newline is the same torn append a zstd frame tail represents.
        stream.absorb(&bytes);
        let torn = !bytes.is_empty() && !bytes.ends_with(b"\n");
        (
            usize::from(!bytes.is_empty()),
            if torn {
                DshReadState::PartialTail
            } else {
                DshReadState::Complete
            },
        )
    };
    if stream.truncated {
        state = DshReadState::Corrupt;
    }
    stream.finish();
    Ok(DshLog {
        rel_path: rel_path.to_string(),
        physical_len: metadata.len(),
        frames,
        decoded_frames: frames,
        state,
        truncated: stream.truncated,
        window_truncated: stream.window_truncated,
        tail_metadata_complete: true,
        first_index: stream.first_index(),
        logical: stream.logical,
    })
}

/// Decompressed-stream accumulator. A full read keeps the head up to the
/// ceiling; a tail read keeps the last ceiling-sized window and counts the
/// dropped complete lines so indices stay absolute.
///
/// The tail window is a ring of decoded chunks (`VecDeque<Vec<u8>>`): dropping
/// old bytes pops whole chunks in O(1) instead of `Vec::drain(..drop)` moving
/// the remaining 64 MiB per 256 KiB read. Only `finish` flattens once.
struct Accumulator {
    keep_tail: bool,
    cap: usize,
    /// Head reads (and the flattened tail window after `finish`).
    logical: Vec<u8>,
    tail_chunks: std::collections::VecDeque<Vec<u8>>,
    tail_retained: usize,
    truncated: bool,
    window_truncated: bool,
    dropped_lines: u64,
    dropped_ends_with_newline: bool,
}

/// Rollback point for a failed frame (head reads only: a tail window may have
/// already dropped older bytes and cannot be rewound cheaply).
#[derive(Debug, Clone, Copy)]
struct Mark {
    len: usize,
    truncated: bool,
}

impl Accumulator {
    fn new(keep_tail: bool) -> Self {
        Accumulator {
            keep_tail,
            cap: DSH_SCAN_LIMIT_BYTES as usize,
            logical: Vec::new(),
            tail_chunks: std::collections::VecDeque::new(),
            tail_retained: 0,
            truncated: false,
            window_truncated: false,
            dropped_lines: 0,
            dropped_ends_with_newline: true,
        }
    }

    fn absorb(&mut self, chunk: &[u8]) {
        if self.keep_tail {
            if chunk.is_empty() {
                return;
            }
            self.tail_retained += chunk.len();
            self.tail_chunks.push_back(chunk.to_vec());
            // Pop a whole front chunk only when the rest still covers `cap`, so
            // at most `cap + STREAM_CHUNK_BYTES` bytes stay resident.
            while let Some(front) = self.tail_chunks.front() {
                if self.tail_retained.saturating_sub(front.len()) >= self.cap {
                    self.drop_tail_prefix(front.len());
                } else {
                    break;
                }
            }
        } else if self.logical.len() + chunk.len() > self.cap {
            let room = self.cap.saturating_sub(self.logical.len());
            self.logical
                .extend_from_slice(&chunk[..room.min(chunk.len())]);
            self.truncated = true;
        } else {
            self.logical.extend_from_slice(chunk);
        }
    }

    /// Drop exactly `count` bytes from the front of the tail ring, counting the
    /// newlines that leave the window (their indices stay absolute).
    fn drop_tail_prefix(&mut self, count: usize) {
        let mut remaining = count.min(self.tail_retained);
        while remaining > 0 {
            let front = match self.tail_chunks.front() {
                Some(front) => front,
                None => break,
            };
            if front.len() <= remaining {
                let front = self.tail_chunks.pop_front().expect("front exists");
                remaining -= front.len();
                self.tail_retained -= front.len();
                self.dropped_lines += front.iter().filter(|byte| **byte == b'\n').count() as u64;
                if let Some(last) = front.last() {
                    self.dropped_ends_with_newline = *last == b'\n';
                }
            } else {
                let front = self.tail_chunks.pop_front().expect("front exists");
                self.tail_retained -= remaining;
                self.dropped_lines += front[..remaining]
                    .iter()
                    .filter(|byte| **byte == b'\n')
                    .count() as u64;
                self.dropped_ends_with_newline = front[remaining - 1] == b'\n';
                self.tail_chunks.push_front(front[remaining..].to_vec());
                remaining = 0;
            }
            self.window_truncated = true;
        }
    }

    /// Trim the tail window to exactly `cap` bytes and flatten the ring once.
    fn finish(&mut self) {
        if !self.keep_tail {
            return;
        }
        if self.tail_retained > self.cap {
            let excess = self.tail_retained - self.cap;
            self.drop_tail_prefix(excess);
        }
        self.logical = Vec::with_capacity(self.tail_retained);
        for chunk in self.tail_chunks.drain(..) {
            self.logical.extend_from_slice(&chunk);
        }
        self.tail_retained = self.logical.len();
    }

    fn mark(&self) -> Mark {
        Mark {
            len: self.logical.len(),
            truncated: self.truncated,
        }
    }

    /// Discard what a failed frame appended. A tail read keeps its window (the
    /// reader already reports the carrier as corrupt/partial); a head read
    /// restores the exact pre-frame prefix.
    fn rollback(&mut self, mark: Mark) {
        if self.keep_tail {
            return;
        }
        self.logical.truncate(mark.len);
        self.truncated = mark.truncated;
    }

    fn first_index(&mut self) -> u64 {
        if self.window_truncated && !self.dropped_ends_with_newline {
            // The retained window starts inside a line; that line's prefix is
            // gone, so it is not a readable line.
            if let Some(position) = self.logical.iter().position(|byte| *byte == b'\n') {
                self.logical.drain(..=position);
                self.dropped_lines += 1;
            }
        }
        self.dropped_lines
    }
}

/// Decode one complete zstd frame into `stream`, reusing the caller's `DCtx` and
/// scratch buffer. `Operation::run` returns `0` when the frame ends.
fn decode_frame(
    decoder: &mut zstd::stream::raw::Decoder<'static>,
    input: &[u8],
    scratch: &mut Vec<u8>,
    stream: &mut Accumulator,
) -> std::io::Result<()> {
    use zstd::stream::raw::{InBuffer, Operation as _, OutBuffer};
    decoder.reinit()?;
    let mut input_buffer = InBuffer::around(input);
    loop {
        let mut output_buffer = OutBuffer::around(scratch);
        let hint = decoder.run(&mut input_buffer, &mut output_buffer)?;
        let written = output_buffer.pos();
        stream.absorb(&scratch[..written]);
        if !stream.keep_tail && stream.truncated {
            return Ok(());
        }
        if hint == 0 {
            return Ok(());
        }
        if written == 0 && input_buffer.pos() >= input.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated zstd frame",
            ));
        }
    }
}

/// Read one log file from the start. The whole physical file is bounded by
/// [`DSH_PHYSICAL_LIMIT_BYTES`]; the decompressed stream by
/// [`DSH_SCAN_LIMIT_BYTES`].
pub fn open_log(path: &Path, rel_path: &str) -> Result<DshLog, String> {
    decode_stream(path, rel_path, false, None)
}

pub(crate) fn open_index_log(
    path: &Path,
    rel_path: &str,
    inspect: &mut dyn FnMut(&[u8]),
) -> Result<DshLog, String> {
    decode_stream(path, rel_path, false, Some(inspect))
}

/// Read one log file keeping only its logical tail (the `memory_recent` path).
/// Line indices remain absolute: dropped lines are counted, not renumbered.
pub fn open_tail(path: &Path, rel_path: &str) -> Result<DshLog, String> {
    decode_stream(path, rel_path, true, None)
}

/// [`open_tail`] for a caller that never emits refs (`--brief`): streams the
/// full frame sequence with a reused decompression context and O(1) tail ring,
/// preserving exact interior corruption detection and logical-size caps.
pub fn open_tail_fast(path: &Path, rel_path: &str) -> Result<DshLog, String> {
    decode_stream(path, rel_path, true, None)
}

// ---------------------------------------------------------------------------
// Header, metadata and projection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DshHeader {
    pub version: u32,
    pub session_id: String,
    pub cwd: Option<String>,
    pub parent_session: Option<String>,
    pub origin: Option<String>,
}

pub fn parse_header(line: &[u8]) -> Option<DshHeader> {
    header_from_value(&serde_json::from_slice(line).ok()?)
}

fn header_from_value(value: &Value) -> Option<DshHeader> {
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let session_id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_string();
    Some(DshHeader {
        version: value
            .get("version")
            .and_then(Value::as_u64)
            .unwrap_or_default() as u32,
        session_id,
        cwd: value
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_string),
        parent_session: value
            .get("parentSession")
            .and_then(Value::as_str)
            .filter(|parent| !parent.is_empty())
            .map(str::to_string),
        origin: value
            .get("origin")
            .and_then(Value::as_str)
            .filter(|origin| !origin.is_empty())
            .map(str::to_string),
    })
}

/// Session-level facts shared by every unit of one session.
#[derive(Debug, Clone)]
pub struct DshSessionMeta {
    pub session_id: String,
    pub session_kind: &'static str,
    pub title: String,
    pub cwd: Option<String>,
    /// Newest `user/message` / `assistant/message` time.
    pub conversation_ms: Option<i64>,
    /// Newest event time of any kind.
    pub any_ms: Option<i64>,
}

pub fn event_type(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or("")
}

pub fn event_seq(value: &Value) -> Option<u64> {
    value.get("seq").and_then(Value::as_u64)
}

pub fn event_time(value: &Value) -> Option<i64> {
    value.get("time").and_then(Value::as_i64)
}

fn is_conversation_event(value: &Value) -> bool {
    matches!(event_type(value), "user/message" | "assistant/message")
}

/// Decode just enough of the carrier to read the header line. This never reads
/// or decompresses the whole session: a compressed carrier contributes only its
/// first frame, decoded until the first newline or the header size bound.
pub fn read_header(path: &Path, rel_path: &str) -> Result<DshHeader, String> {
    read_header_with_rank_hint(path, rel_path, |_| false).map(|(header, _)| header)
}

pub(crate) fn read_header_with_rank_hint(
    path: &Path,
    rel_path: &str,
    allow_event: impl FnOnce(&DshHeader) -> bool,
) -> Result<(DshHeader, Option<i64>), String> {
    let compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.ends_with(".zstd"))
        .unwrap_or(false);
    if compressed {
        let (bytes, end) = read_first_frame(path, rel_path)?;
        let (frame, extra) = bytes.split_at(end);
        let decoder = zstd::stream::Decoder::new(frame)
            .map_err(|_| format!("{rel_path}: header frame is unreadable"))?;
        parse_ranked_header(decoder, rel_path, allow_event, extra)
    } else {
        let file = std::fs::File::open(path).map_err(|error| format!("{rel_path}: {error}"))?;
        parse_ranked_header(file, rel_path, allow_event, &[])
    }
}

fn parse_ranked_header(
    mut source: impl Read,
    rel_path: &str,
    allow_event: impl FnOnce(&DshHeader) -> bool,
    compressed_remainder: &[u8],
) -> Result<(DshHeader, Option<i64>), String> {
    let mut buffer = Vec::new();
    let mut reader = read_header_bytes(&mut source, &mut buffer)
        .map_err(|error| format!("{rel_path}: {error}"))?;
    let end = buffer
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| format!("{rel_path}: header line is missing"))?;
    let mut line = &buffer[..end];
    while line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    let invalid = || format!("{rel_path}: header line is not a session header");
    let value: Value = serde_json::from_slice(line).map_err(|_| invalid())?;
    let header = header_from_value(&value).ok_or_else(invalid)?;
    let created_ms = value
        .get("createdAt")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|time| time.timestamp_millis());
    // A copied file can lack creation metadata and have an old mtime.
    // Only the approved ranking path may inspect an adjacent event.
    let hint = if value.get("createdAt").is_none()
        && header.version <= DSH_MAX_GENERATION
        && allow_event(&header)
    {
        if !compressed_remainder.is_empty() && reader.buffer().is_empty()
            && reader.get_ref().limit() > 0
            // The decoder sees only the in-memory first frame. Do not skip a
            // byte of a preceding event or mistake a capped read for EOF.
            && matches!(reader.get_mut().read(&mut [0]), Ok(0))
        {
            adjacent_frame_time(compressed_remainder, reader.get_ref().limit() as usize)
        } else {
            buffered_conversation_time(reader.buffer())
        }
    } else {
        created_ms
    };
    Ok((header, hint))
}

// Independent best-effort hint. A missing or corrupt second frame never
// invalidates a readable session identity, including a duplicate veto.
fn adjacent_frame_time(extra: &[u8], remaining: usize) -> Option<i64> {
    const CAP: usize = 8 * 1024;
    let input = &extra[..extra.len().min(CAP)];
    let size = zstd::zstd_safe::find_frame_compressed_size(input).ok()?;
    let frame = input.get(..size)?;
    let mut out = [0u8; CAP];
    let n = zstd::bulk::decompress_to_buffer(frame, &mut out[..remaining.min(CAP)]).ok()?;
    buffered_conversation_time(&out[..n])
}

fn buffered_conversation_time(bytes: &[u8]) -> Option<i64> {
    #[derive(serde::Deserialize)]
    struct Stamp<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        time: i64,
        seq: u64,
    }
    let end = bytes.iter().position(|&b| b == b'\n')?;
    let stamp: Stamp<'_> = serde_json::from_slice(&bytes[..end]).ok()?;
    (stamp.seq > 0 && stamp.time > 0 && matches!(stamp.kind, "user/message" | "assistant/message"))
        .then_some(stamp.time)
}

/// Read bytes until the first newline or the header bound, whichever comes
/// first. The decoder is dropped right after, so a high-ratio first frame can
/// never be materialized in full.
fn read_header_bytes<'a, R: Read>(
    reader: &'a mut R,
    buffer: &mut Vec<u8>,
) -> std::io::Result<std::io::BufReader<std::io::Take<&'a mut R>>> {
    use std::io::{BufRead, BufReader};
    // Place the cap below buffering so a short or missing line cannot
    // cause reads past the bound, even with fragmented input.
    let mut buffered = BufReader::new(reader.take(HEADER_DECODE_LIMIT_BYTES as u64));
    buffered.read_until(b'\n', buffer)?;
    Ok(buffered)
}

/// Return the bytes fetched to locate the first frame and its exact end.
/// Never issue a read to obtain bytes beyond that frame for ranking.
fn read_first_frame(path: &Path, rel_path: &str) -> Result<(Vec<u8>, usize), String> {
    let mut file = std::fs::File::open(path).map_err(|error| format!("{rel_path}: {error}"))?;
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if !buffer.is_empty() {
            if let Ok(size) = zstd::zstd_safe::find_frame_compressed_size(&buffer) {
                if size > 0 {
                    if size as u64 > DSH_PHYSICAL_LIMIT_BYTES {
                        return Err(format!(
                            "{rel_path}: header frame exceeds the physical read ceiling ({size} bytes)"
                        ));
                    }
                    if size > buffer.len() {
                        let start = buffer.len();
                        buffer.resize(size, 0);
                        file.read_exact(&mut buffer[start..])
                            .map_err(|error| format!("{rel_path}: {error}"))?;
                    }
                    return Ok((buffer, size));
                }
            }
        }
        let read = file
            .read(&mut chunk)
            .map_err(|error| format!("{rel_path}: {error}"))?;
        if read == 0 {
            return Err(format!("{rel_path}: header frame is missing"));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() as u64 > DSH_PHYSICAL_LIMIT_BYTES {
            return Err(format!(
                "{rel_path}: header frame exceeds the physical read ceiling"
            ));
        }
    }
}

/// Derive the session facts from the header plus every event line. Returns
/// `None` for a header this build does not understand (`SCHEMA_UNSUPPORTED`).
pub fn scan_meta(log: &DshLog, dir_name: &str) -> Option<DshSessionMeta> {
    checked_meta(log, dir_name).map(|(meta, _)| meta)
}

/// The frame decoder cannot establish whether the complete JSON records
/// inside a frame are readable. Count rejected records in the existing pass.
pub(crate) fn checked_meta(log: &DshLog, dir_name: &str) -> Option<(DshSessionMeta, u64)> {
    let header = parse_header(log.first_line()?)?;
    checked_meta_with_header(&header, log, dir_name)
}

/// [`scan_meta`] for a tail log whose first retained line is not the header.
pub fn scan_meta_with_header(
    header: &DshHeader,
    log: &DshLog,
    dir_name: &str,
) -> Option<DshSessionMeta> {
    checked_meta_with_header(header, log, dir_name).map(|(meta, _)| meta)
}

pub(crate) fn checked_meta_with_header(
    header: &DshHeader,
    log: &DshLog,
    dir_name: &str,
) -> Option<(DshSessionMeta, u64)> {
    let mut invalid = 0;
    if header.version > DSH_MAX_GENERATION {
        return None;
    }
    let mut title: Option<String> = None;
    let mut descriptor: Option<String> = None;
    let mut conversation_ms: Option<i64> = None;
    let mut any_ms: Option<i64> = None;
    for line in log.lines() {
        let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
            if !line.bytes.iter().all(u8::is_ascii_whitespace) {
                invalid += 1;
            }
            continue;
        };
        if let Some(time) = event_time(&value) {
            any_ms = Some(any_ms.unwrap_or(time).max(time));
            if is_conversation_event(&value) {
                conversation_ms = Some(conversation_ms.unwrap_or(time).max(time));
            }
        }
        match event_type(&value) {
            "session/title" => {
                if let Some(value) = value
                    .get("data")
                    .and_then(|data| data.get("title"))
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                {
                    title = Some(value.to_string());
                }
            }
            "subagent/descriptor" => {
                if let Some(value) = value
                    .get("data")
                    .and_then(|data| data.get("label"))
                    .and_then(Value::as_str)
                    .filter(|label| !label.trim().is_empty())
                {
                    descriptor = Some(value.to_string());
                }
            }
            _ => {}
        }
    }
    let session_kind = crate::recall::fulltext::dsh_session_kind(
        header.origin.as_deref(),
        header.parent_session.as_deref(),
        dir_name,
    );
    let title = match title {
        Some(title) => title,
        None if session_kind == crate::recall::contract::SESSION_KIND_WORKER => {
            descriptor.unwrap_or_default()
        }
        None => String::new(),
    };
    Some((
        DshSessionMeta {
            session_id: header.session_id.clone(),
            session_kind,
            title,
            cwd: header.cwd.clone(),
            conversation_ms,
            any_ms,
        },
        invalid,
    ))
}

/// One searchable projection of one DSH event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshUnit {
    pub pointer: String,
    pub text: String,
    pub role: &'static str,
    pub kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DshEventOutcome {
    Units(Vec<DshUnit>),
    /// A legal envelope with no searchable text under the DSH rules.
    Empty,
    /// An envelope type this source does not project; counted by literal.
    Ignored {
        type_literal: String,
    },
}

fn text_of(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn text_blocks(content: Option<&Value>, prefix: &str, role: &'static str) -> Vec<DshUnit> {
    let mut units = Vec::new();
    match content {
        None => {}
        Some(Value::String(text)) => {
            if !text.trim().is_empty() {
                units.push(DshUnit {
                    pointer: prefix.to_string(),
                    text: text.clone(),
                    role,
                    kind: UNIT_KIND_TEXT,
                });
            }
        }
        Some(Value::Array(blocks)) => {
            for (index, block) in blocks.iter().enumerate() {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(text) = text_of(block.get("text")) else {
                    continue;
                };
                units.push(DshUnit {
                    pointer: format!("{prefix}/{index}"),
                    text: text.to_string(),
                    role,
                    kind: UNIT_KIND_TEXT,
                });
            }
        }
        Some(_) => {}
    }
    units
}

fn user_units(data: &Value) -> DshEventOutcome {
    // A `source.kind` that is present and is not `user` marks a client-injected
    // or synthetic message; it is not user-authored text.
    let message = data.get("message");
    let source_kind = data
        .get("source")
        .or_else(|| message.and_then(|message| message.get("source")))
        .and_then(|source| source.get("kind"))
        .and_then(Value::as_str);
    if let Some(kind) = source_kind {
        if kind != "user" {
            return DshEventOutcome::Empty;
        }
    }
    let (content, prefix) = match data.get("content") {
        Some(content) => (Some(content), "/data/content"),
        None => (
            message.and_then(|message| message.get("content")),
            "/data/message/content",
        ),
    };
    let units = text_blocks(content, prefix, ROLE_USER);
    if units.is_empty() {
        DshEventOutcome::Empty
    } else {
        DshEventOutcome::Units(units)
    }
}

fn assistant_units(data: &Value) -> DshEventOutcome {
    let message = data.get("message").unwrap_or(&Value::Null);
    if let Some(role) = message.get("role").and_then(Value::as_str) {
        if role != "assistant" {
            return DshEventOutcome::Empty;
        }
    }
    let units = text_blocks(
        message.get("content"),
        "/data/message/content",
        ROLE_ASSISTANT,
    );
    if units.is_empty() {
        DshEventOutcome::Empty
    } else {
        DshEventOutcome::Units(units)
    }
}

fn tool_call_units(data: &Value) -> DshEventOutcome {
    let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
    let arguments = data
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if name.trim().is_empty() && arguments.trim().is_empty() {
        return DshEventOutcome::Empty;
    }
    let text = if arguments.trim().is_empty() {
        name.to_string()
    } else {
        format!("{name}\n{arguments}")
    };
    DshEventOutcome::Units(vec![DshUnit {
        pointer: "/data/arguments".to_string(),
        text,
        role: ROLE_TOOL,
        kind: UNIT_KIND_TOOL_INPUT,
    }])
}

/// Text blocks of a v4 tool result (`data.message.content[]`), or of the v3
/// wrapper (`data.message.content[0]` = `{type: "tool-result", content: […]}`).
fn tool_result_units(data: &Value) -> DshEventOutcome {
    let message = data.get("message").unwrap_or(&Value::Null);
    let content = message.get("content");
    let mut units = Vec::new();
    let wrapper = content
        .and_then(Value::as_array)
        .and_then(|blocks| blocks.first())
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool-result"));
    match wrapper {
        Some(wrapper) => {
            let inner = wrapper.get("content").or_else(|| wrapper.get("output"));
            match inner {
                Some(Value::Array(blocks)) => {
                    for (index, block) in blocks.iter().enumerate() {
                        if block.get("type").and_then(Value::as_str) != Some("text") {
                            continue;
                        }
                        let Some(text) = text_of(block.get("text")) else {
                            continue;
                        };
                        units.push(DshUnit {
                            pointer: format!("/data/message/content/0/content/{index}"),
                            text: text.to_string(),
                            role: ROLE_TOOL,
                            kind: UNIT_KIND_TOOL_OUTPUT,
                        });
                    }
                }
                Some(Value::String(text)) if !text.trim().is_empty() => {
                    units.push(DshUnit {
                        pointer: "/data/message/content/0/content".to_string(),
                        text: text.clone(),
                        role: ROLE_TOOL,
                        kind: UNIT_KIND_TOOL_OUTPUT,
                    });
                }
                _ => {}
            }
        }
        None => {
            for (index, block) in content
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(text) = text_of(block.get("text")) else {
                    continue;
                };
                units.push(DshUnit {
                    pointer: format!("/data/message/content/{index}"),
                    text: text.to_string(),
                    role: ROLE_TOOL,
                    kind: UNIT_KIND_TOOL_OUTPUT,
                });
            }
        }
    }
    if units.is_empty() {
        DshEventOutcome::Empty
    } else {
        DshEventOutcome::Units(units)
    }
}

/// The single projection definition for one event envelope.
pub fn project_event(value: &Value) -> DshEventOutcome {
    let event_type = event_type(value);
    if event_type.is_empty() {
        return DshEventOutcome::Empty;
    }
    let data = value.get("data").unwrap_or(&Value::Null);
    match event_type {
        "user/message" => user_units(data),
        "assistant/message" => assistant_units(data),
        "tool/call" => tool_call_units(data),
        "tool/result" => tool_result_units(data),
        other => DshEventOutcome::Ignored {
            type_literal: other.to_string(),
        },
    }
}

/// True when a DSH session is a worker (never returned by the lexical path).
pub fn is_worker(meta: &DshSessionMeta) -> bool {
    meta.session_kind == crate::recall::contract::SESSION_KIND_WORKER
}

// ---------------------------------------------------------------------------
// Lexical search (the no-index fallback, same capability as other live sources)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Bytes,
    Time,
}

#[derive(Debug)]
struct PendingHit {
    scan_meta: ScanMeta,
    line_index: u64,
    event_seq: Option<u64>,
    pointer: String,
    text: String,
    range_sha256: String,
    row_sha256: String,
    time: i64,
}

pub fn search_at(
    source: &SourceConfig,
    terms: &[String],
    budget: &Budget,
    snippet_bytes: usize,
    session_filter: Option<&str>,
    read_root: &Path,
) -> SourceOutcome {
    let started = Instant::now();
    let inventory = match inventory(read_root) {
        Ok(inventory) => inventory,
        Err(message) => {
            return SourceOutcome {
                source_id: source.source_id.clone(),
                status: status::UNAVAILABLE,
                code: Some(codes::SOURCE_ROOT_INVALID),
                detail: Some(serde_json::json!({ "reason": "root_unreadable" })),
                hits: Vec::new(),
                warnings: Vec::new(),
                error_message: Some(message),
                side_effects: Vec::new(),
                violations: Vec::new(),
            }
        }
    };
    let total_sessions = inventory.sessions.len() as u64;
    let unsupported_sessions = inventory.unsupported.len() as u64;
    let mut health = Health::default();
    let mut scanned_sessions = 0u64;
    let mut partial_tail = 0u64;
    let mut corrupt_sessions = 0u64;
    let mut ignored_types: BTreeMap<String, u64> = BTreeMap::new();
    let mut hits: Vec<SourceHit> = Vec::new();
    let mut stop: Option<StopReason> = None;

    'sessions: for session in &inventory.sessions {
        if health.bytes >= budget.max_bytes_per_source {
            stop = Some(StopReason::Bytes);
            break;
        }
        if started.elapsed().as_millis() as u64 >= budget.max_elapsed_ms_per_source {
            stop = Some(StopReason::Time);
            break;
        }
        let log = match open_log(&session.path, &session.rel_path) {
            Ok(log) => log,
            Err(_) => {
                health.error();
                continue;
            }
        };
        health.consume(log.physical_len);
        if log.state == DshReadState::PartialTail {
            partial_tail += 1;
        }
        if log.state == DshReadState::Corrupt {
            corrupt_sessions += 1;
            health.skip(0);
        }
        let Some((meta, invalid)) = checked_meta(&log, &session.dir_name) else {
            health.skip_without_bytes();
            continue;
        };
        if invalid > 0 && log.state != DshReadState::Corrupt {
            corrupt_sessions += 1;
            health.skip(0);
        }
        if is_worker(&meta) {
            continue;
        }
        if let Some(filter) = session_filter {
            if meta.session_id != filter && session.dir_name != filter {
                continue;
            }
        }
        scanned_sessions += 1;
        let mut pending: Vec<PendingHit> = Vec::new();
        for line in log.lines() {
            if health.bytes >= budget.max_bytes_per_source {
                stop = Some(StopReason::Bytes);
                break 'sessions;
            }
            if started.elapsed().as_millis() as u64 >= budget.max_elapsed_ms_per_source {
                stop = Some(StopReason::Time);
                break 'sessions;
            }
            let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
                continue;
            };
            match project_event(&value) {
                DshEventOutcome::Units(units) => {
                    let row_sha256 = sha256_hex(line.bytes);
                    let time = event_time(&value).unwrap_or(0);
                    let seq = event_seq(&value);
                    for unit in units {
                        if unit.text.trim().is_empty() {
                            continue;
                        }
                        if lexical_match(&fold_ascii(&unit.text), terms).is_some() {
                            pending.push(PendingHit {
                                scan_meta: ScanMeta {
                                    role: unit.role,
                                    kind: unit.kind,
                                    session_kind: meta.session_kind,
                                },
                                line_index: line.index,
                                event_seq: seq,
                                pointer: unit.pointer,
                                range_sha256: sha256_hex(unit.text.as_bytes()),
                                row_sha256: row_sha256.clone(),
                                text: unit.text,
                                time,
                            });
                        }
                    }
                }
                DshEventOutcome::Empty => {}
                DshEventOutcome::Ignored { type_literal } => {
                    *ignored_types.entry(type_literal).or_insert(0) += 1;
                }
            }
        }
        for hit in pending {
            let Some(found) = lexical_match(&fold_ascii(&hit.text), terms) else {
                continue;
            };
            let text_bytes = hit.text.as_bytes();
            let (display, truncated) = snippet(
                &hit.text,
                found.first_byte,
                found.first_term_len,
                snippet_bytes,
            );
            let session_id = meta.session_id.clone();
            hits.push(SourceHit {
                hit: HitRef {
                    source_id: source.source_id.clone(),
                    source_kind: crate::recall::contract::SOURCE_KIND_DSH.to_string(),
                    root_sha256: root_sha256(&source.root),
                    rel_path: session.rel_path.clone(),
                    schema_gen: SCHEMA_DSH_JSONL.to_string(),
                    locator: Locator::dsh(
                        &session_id,
                        hit.line_index,
                        &hit.pointer,
                        hit.event_seq,
                        Some(&session.rel_path),
                    ),
                    fingerprint: Fingerprint {
                        range_sha256: hit.range_sha256,
                        file_sha256: None,
                        row_sha256: Some(hit.row_sha256),
                    },
                    text_range: TextRange::from_span(text_bytes, 0, text_bytes.len()),
                },
                title: if meta.title.is_empty() {
                    session_id.clone()
                } else {
                    meta.title.clone()
                },
                snippet: display,
                snippet_truncated: truncated,
                score: None,
                score_kind: SCORE_KIND_NONE,
                rank_basis: crate::recall::contract::RANK_BASIS_LEXICAL_WINDOW,
                distinct_terms: found.distinct_terms,
                first_byte: found.first_byte,
                // Only event times can prove time filters. Keep line order in sort_id.
                sort_time: hit.time,
                sort_id: format!("{}:{:020}", session_id, hit.line_index),
                related: Vec::new(),
                exact: None,
                scan_meta: Some(hit.scan_meta),
            });
        }
    }

    rank_hits(&mut hits);
    let mut detail = Map::new();
    let mut coverage = serde_json::json!({
        "scanned_sessions": scanned_sessions,
        "total_sessions": total_sessions,
    });
    if partial_tail > 0 {
        coverage["partial_tail"] = serde_json::json!(partial_tail);
    }
    if corrupt_sessions > 0 {
        coverage["corrupt_sessions"] = serde_json::json!(corrupt_sessions);
    }
    if unsupported_sessions > 0 {
        coverage["unsupported_sessions"] = serde_json::json!(unsupported_sessions);
    }
    if let Some(id) = session_filter {
        coverage["session_filter"] = serde_json::json!(id);
    }
    detail.insert("coverage".into(), coverage);
    if !ignored_types.is_empty() {
        let map: Map<String, Value> = ignored_types
            .iter()
            .map(|(key, count)| (key.clone(), serde_json::json!(count)))
            .collect();
        detail.insert("ignored_types".into(), Value::Object(map));
    }
    if let Some(reason) = stop {
        let mut budget_detail = Map::new();
        match reason {
            StopReason::Bytes => {
                budget_detail.insert("reason".into(), serde_json::json!(codes::BUDGET_BYTES));
                budget_detail.insert("consumed_bytes".into(), serde_json::json!(health.bytes));
            }
            StopReason::Time => {
                budget_detail.insert("reason".into(), serde_json::json!(codes::BUDGET_TIME));
                budget_detail.insert(
                    "elapsed_ms".into(),
                    serde_json::json!(started.elapsed().as_millis() as u64),
                );
            }
        }
        detail.insert("budget".into(), Value::Object(budget_detail));
    }

    let unsupported_only = unsupported_sessions > 0 && total_sessions == 0;
    let (status_value, code, message) = if health.skipped > 0 || health.errors > 0 {
        (
            status::PARTIAL,
            Some(codes::RECORD_SKIPPED),
            Some(format!(
                "scan lost records (skipped={}, errors={})",
                health.skipped, health.errors
            )),
        )
    } else if unsupported_only {
        (
            status::UNSUPPORTED,
            Some(codes::SCHEMA_UNSUPPORTED),
            Some(format!(
                "{unsupported_sessions} session(s) use an unknown DSH generation"
            )),
        )
    } else if unsupported_sessions > 0 {
        (
            status::PARTIAL,
            Some(codes::SCHEMA_UNSUPPORTED),
            Some(format!(
                "{unsupported_sessions} session(s) use an unknown DSH generation"
            )),
        )
    } else if let Some(reason) = stop {
        (
            status::TRUNCATED,
            Some(match reason {
                StopReason::Bytes => codes::BUDGET_BYTES,
                StopReason::Time => codes::BUDGET_TIME,
            }),
            Some("source budget exhausted before the scan completed".to_string()),
        )
    } else if hits.is_empty() {
        (status::EMPTY, None, None)
    } else {
        (status::OK, None, None)
    };

    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code,
        detail: if detail.is_empty() {
            None
        } else {
            Some(Value::Object(detail))
        },
        hits,
        warnings: Vec::new(),
        error_message: message,
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

/// Search reading from the configured root.
pub fn search(
    source: &SourceConfig,
    terms: &[String],
    budget: &Budget,
    snippet_bytes: usize,
    session_filter: Option<&str>,
) -> SourceOutcome {
    search_at(
        source,
        terms,
        budget,
        snippet_bytes,
        session_filter,
        Path::new(&source.root),
    )
}

/// True when `path` is inside both the configured root and the read root.
pub fn ensure_inside_root(source: &SourceConfig, read_root: &Path, carrier: &Path) -> bool {
    let root_str = read_root.to_string_lossy().to_string();
    rel_from_root(&root_str, carrier).is_some() && rel_from_root(&source.root, carrier).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_scan_stops_at_first_line_and_never_reads_past_cap() {
        let mut bytes = vec![b'x'; HEADER_DECODE_LIMIT_BYTES + 1];
        bytes[15] = b'\n';
        let mut source = std::io::Cursor::new(&bytes);
        let mut buf = Vec::new();
        read_header_bytes(&mut source, &mut buf).unwrap();
        assert_eq!(buf, bytes[..16]);
        assert!(source.position() < HEADER_DECODE_LIMIT_BYTES as u64);

        bytes[15] = b'x';
        bytes[HEADER_DECODE_LIMIT_BYTES] = b'\n';
        let mut source = std::io::Cursor::new(&bytes);
        buf.clear();
        read_header_bytes(&mut source, &mut buf).unwrap();
        assert_eq!(source.position(), HEADER_DECODE_LIMIT_BYTES as u64);
        assert!(!buf.contains(&b'\n'));
    }

    #[test]
    fn rank_hint_uses_only_the_already_buffered_first_event() {
        let header = "{\"type\":\"session\",\"id\":\"a\",\"version\":4,\"cwd\":\"/ok\"}\n";
        let event =
            "{\"type\":\"user/message\",\"time\":123,\"seq\":1,\"data\":{\"content\":\"test\"}}\n";
        let data = format!("{header}{event}");
        let mut cursor = std::io::Cursor::new(&data);
        let hint = parse_ranked_header(&mut cursor, "fixture", |_| true, &[])
            .unwrap()
            .1;
        assert_eq!(hint, Some(123));
        assert_eq!(
            parse_ranked_header(data.as_bytes(), "fixture", |_| false, &[])
                .unwrap()
                .1,
            None
        );
        let fragmented = std::io::Cursor::new(header.as_bytes()).chain(event.as_bytes());
        assert_eq!(
            parse_ranked_header(fragmented, "fixture", |_| true, &[])
                .unwrap()
                .1,
            None
        );
        for invalid in [
            event.trim_end().to_owned(),
            event.replace("user/message", "session/title"),
            event.replace("123", "-1"),
            event.replace("123", "123,\"time\":456"),
            format!("bad\n{event}"),
            event.replace("\"seq\":1", "\"seq\":null"),
        ] {
            assert_eq!(buffered_conversation_time(invalid.as_bytes()), None);
        }
        let same = write_frames(&[data.as_bytes()]);
        let separate = write_frames(&[header.as_bytes(), event.as_bytes()]);
        for (file, want) in [(same, Some(123)), (separate, Some(123))] {
            assert_eq!(
                read_header_with_rank_hint(file.path(), "fixture", |_| true)
                    .unwrap()
                    .1,
                want
            );
        }
    }

    #[test]
    fn adjacent_frame_hint_preserves_header_and_never_skips_a_record() {
        let header = b"{\"type\":\"session\",\"id\":\"a\",\"version\":4,\"cwd\":\"/ok\"}\n";
        let event = b"{\"type\":\"user/message\",\"time\":123,\"seq\":1}\n";
        let frame = zstd::stream::encode_all(&event[..], 0).unwrap();
        assert_eq!(adjacent_frame_time(&frame, event.len()), Some(123));
        assert_eq!(adjacent_frame_time(&frame, event.len() - 1), None);
        assert_eq!(adjacent_frame_time(&frame[..frame.len() - 1], 8192), None);
        assert_eq!(adjacent_frame_time(b"not a frame", 8192), None);
        let mut big = event.to_vec();
        big.resize(16384, b'x');
        let zipped = zstd::stream::encode_all(&big[..], 0).unwrap();
        assert_eq!(adjacent_frame_time(&zipped, usize::MAX), None);
        let header_with_prefix = [&header[..], b"partial"].concat();
        let first_title = b"{\"type\":\"session/title\",\"time\":321,\"seq\":1}\n";
        for file in [
            write_frames(&[header, first_title, event]),
            write_frames(&[&header_with_prefix, event]),
            write_frames(&[header, &big, event]),
        ] {
            let (h, time) = read_header_with_rank_hint(file.path(), "fixture", |_| true).unwrap();
            assert_eq!(h.session_id, "a");
            assert_eq!(time, None);
        }
        let file = write_frames(&[header, event]);
        assert_eq!(
            read_header_with_rank_hint(file.path(), "fixture", |_| false)
                .unwrap()
                .1,
            None
        );
        assert_eq!(read_header(file.path(), "fixture").unwrap().session_id, "a");
    }

    fn write_frames(frames: &[&[u8]]) -> tempfile::NamedTempFile {
        use std::io::Write as _;
        let mut file = tempfile::Builder::new()
            .suffix(".jsonl.zstd")
            .tempfile()
            .expect("temp carrier");
        for payload in frames {
            let frame = zstd::stream::encode_all(*payload, 0).expect("encode frame");
            file.write_all(&frame).expect("write carrier");
        }
        file.flush().expect("flush carrier");
        file
    }

    #[test]
    fn multi_frame_tail_matches_the_head_and_the_fast_scan_never_skips_indices() {
        let file = write_frames(&[
            b"{\"type\":\"session\",\"id\":\"s\"}\nfirst\n",
            b"second\nthird\n",
            b"fourth\n",
        ]);
        let path = file.path();
        let head = open_log(path, "session.jsonl.zstd").expect("head");
        let head_lines: Vec<(u64, Vec<u8>)> = head
            .lines()
            .map(|line| (line.index, line.bytes.to_vec()))
            .collect();
        assert_eq!(head.decoded_frames, head.frames);
        assert!(head.frames >= 3);

        // `open_tail` means "indices are emitted": it must decode every frame.
        let tail = open_tail(&path, "session.jsonl.zstd").expect("tail");
        let tail_lines: Vec<(u64, Vec<u8>)> = tail
            .lines()
            .map(|line| (line.index, line.bytes.to_vec()))
            .collect();
        assert_eq!(tail_lines, head_lines);
        assert_eq!(tail.decoded_frames, tail.frames);
        assert_eq!(tail.first_index, 0);

        // The `--brief` fast scan may skip frames but must produce the same
        // logical tail (it degrades to the full read when nothing can be
        // skipped, e.g. when the whole stream fits the window).
        let fast = open_tail_fast(&path, "session.jsonl.zstd").expect("fast tail");
        let fast_lines: Vec<(u64, Vec<u8>)> = fast
            .lines()
            .map(|line| (line.index, line.bytes.to_vec()))
            .collect();
        assert_eq!(fast_lines, tail_lines);
        assert_eq!(fast.state, tail.state);
        assert!(fast.tail_metadata_complete || fast.decoded_frames < fast.frames);
    }

    #[test]
    fn a_single_frame_fast_scan_is_the_full_scan() {
        let file = write_frames(&[b"one\ntwo\nthree\n"]);
        let path = file.path();
        let full = open_tail(path, "session.jsonl.zstd").expect("tail");
        let fast = open_tail_fast(path, "session.jsonl.zstd").expect("fast");
        assert_eq!(fast.decoded_frames, fast.frames);
        assert_eq!(fast.decoded_frames, full.decoded_frames);
        let a: Vec<&[u8]> = full.lines().map(|line| line.bytes).collect();
        let b: Vec<&[u8]> = fast.lines().map(|line| line.bytes).collect();
        assert_eq!(a, b);
    }
}
