//! Cursor for a private, full JSONL projection. Nothing here is a read-side
//! authorization. Store references to title/attachment records, not raw text.
use super::super::{
    claude_code, claude_record_units, cost, read_line_bounded, sha256_hex, workbuddy, BoundedLine,
    BuildError, JsonlWatermark, Path, PathBuf, QueuedDedup, SourceKind, Unit, Writer,
    INDEX_LINE_LIMIT_BYTES,
};
use super::{Job, SourceConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, Seek, SeekFrom},
};

type Files = [(String, PathBuf)];
type Labels = BTreeMap<String, String>;
type Position = (usize, u64);

fn fail(error: impl std::fmt::Display) -> BuildError {
    BuildError::Failed(format!("JSONL checkpoint: {error}"))
}

/// The logical reader may leave a tail fragment uncommitted. Only digest
/// the exact prefix, keeping WorkBuddy on its already authorized handle.
pub(in super::super) fn opened_digest(file: &mut File, offset: u64) -> Option<String> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut prefix = std::io::Read::take(file, offset);
    let mut hash = Sha256::new();
    let n = std::io::copy(&mut prefix, &mut hash).ok()?;
    (n == offset).then(|| crate::recall::hash::hex_lookup(&hash.finalize()))
}

/// Includes the provider's *ordered* carrier selection and external Codex
/// labels. If an identity or a change stamp is unavailable the caller falls
/// back to verified row reuse, never a byte-offset skip.
fn fingerprint(files: &Files, titles: &Labels) -> Result<Option<String>, BuildError> {
    let mut hash = Sha256::new();
    hash.update(b"jsonl-v2");
    for (relative, path) in files {
        let stamp = crate::recall::fulltext::stamp::platform_file_stamp_full(path)
            .ok_or_else(|| fail(format!("{relative}: carrier metadata unavailable")))?;
        if stamp.meta.change_time_ns == 0
            || stamp.meta.mtime_ns == 0
            || (stamp.meta.identity.is_none() && stamp.unix_identity.is_none())
        {
            return Ok(None);
        }
        hash.update(format!("{relative:?}|{path:?}|{stamp:?}\n").as_bytes());
    }
    hash.update(serde_json::to_vec(titles).map_err(fail)?);
    Ok(Some(crate::recall::hash::hex_lookup(&hash.finalize())))
}

#[derive(Serialize, Deserialize)]
enum ClaudeEvent {
    User(String),
    Held {
        offset: u64,
        line: u64,
        ordinal: usize,
        title: Option<Position>,
    },
}

#[derive(Default, Serialize, Deserialize)]
struct PartialFile {
    offset: u64,
    line: u64,
    oversize: u64,
    claude: Vec<ClaudeEvent>,
}

#[derive(Serialize, Deserialize)]
struct State {
    completed: JsonlWatermark,
    labels: BTreeMap<String, Position>,
    sessions: Vec<(String, Option<String>, Option<String>)>,
    partial: PartialFile,
    oversize: u64,
    compressed_errors: u64,
    added: u64,
    removed: u64,
}

pub(in super::super) struct Cursor<'a> {
    job: &'a Job,
    fingerprint: String,
    state: State,
}

fn record(
    source: &SourceConfig,
    files: &Files,
    (index, offset): Position,
) -> Result<(Value, String), BuildError> {
    let (rel, path) = files
        .get(index)
        .ok_or_else(|| fail("unknown title or prompt file"))?;
    let mut file = if source.kind == SourceKind::Workbuddy {
        workbuddy::open_carrier(Path::new(&source.root), rel)
            .map_err(fail)?
            .0
    } else {
        File::open(path).map_err(fail)?
    };
    file.seek(SeekFrom::Start(offset)).map_err(fail)?;
    let mut bytes = Vec::new();
    match read_line_bounded(
        &mut BufReader::new(file),
        &mut bytes,
        INDEX_LINE_LIMIT_BYTES,
        true,
    )
    .map_err(fail)?
    {
        BoundedLine::Line {
            terminated: true,
            too_long: false,
            ..
        } => {
            while matches!(bytes.last(), Some(b'\n') | Some(b'\r')) {
                bytes.pop();
            }
            Ok((
                serde_json::from_slice(&bytes).map_err(fail)?,
                sha256_hex(&bytes),
            ))
        }
        _ => Err(fail("incomplete referenced record")),
    }
}

impl<'a> Cursor<'a> {
    pub(in super::super) fn begin(
        job: Option<&'a Job>,
        source: &SourceConfig,
        files: &Files,
        titles: &mut Labels,
        writer: &mut Writer<'_>,
    ) -> Result<Option<Self>, BuildError> {
        let Some(job) = job else { return Ok(None) };
        let Some(fingerprint) = fingerprint(files, titles)? else {
            return Ok(None);
        };
        let saved = job.restore(writer.conn, &fingerprint)?;
        let state: State = if let Some(value) = saved {
            let state: State = serde_json::from_str(
                value
                    .as_str()
                    .ok_or_else(|| fail("unknown cursor version"))?,
            )
            .map_err(fail)?;
            // A metadata-only Windows handle can outlive the right to read
            // data (e.g. another program holds an exclusive lock). A skipped
            // carrier must still pass the current provider's read checks.
            for (rel, path) in files
                .iter()
                .take(state.completed.files.len() + state.compressed_errors as usize)
            {
                if source.kind == SourceKind::Workbuddy {
                    workbuddy::open_carrier(Path::new(&source.root), rel).map_err(fail)?;
                } else {
                    File::open(path).map_err(|e| fail(format!("{rel}: {e}")))?;
                }
            }
            for (id, label, kind) in &state.sessions {
                writer
                    .conn
                    .execute(
                        "INSERT INTO sessions(session_id,title,session_kind) VALUES(?1,?2,?3)",
                        rusqlite::params![id, label, kind],
                    )
                    .map_err(fail)?;
            }
            for (id, &pos) in &state.labels {
                titles.insert(id.clone(), Self::title(source, files, pos)?);
            }
            writer.added = state.added;
            writer.removed = state.removed;
            cost::counter(
                "index.jsonl_resumed_files",
                state.completed.files.len() as u64,
            );
            cost::counter("index.jsonl_resumed_bytes", state.partial.offset);
            state
        } else {
            State {
                completed: JsonlWatermark::new(),
                labels: BTreeMap::new(),
                sessions: Vec::new(),
                partial: PartialFile::default(),
                oversize: 0,
                compressed_errors: 0,
                added: 0,
                removed: 0,
            }
        };
        Ok(Some(Self {
            job,
            fingerprint,
            state,
        }))
    }

    fn title(source: &SourceConfig, files: &Files, pos: Position) -> Result<String, BuildError> {
        let (value, _) = record(source, files, pos)?;
        let raw = match source.kind {
            SourceKind::Workbuddy => workbuddy::session_title(&value),
            _ => claude_code::record_title(&value).map(|(_, title)| title),
        }
        .ok_or_else(|| fail("title record changed"))?;
        Ok(crate::providers::utils::truncate_summary(
            &raw,
            crate::providers::utils::TITLE_MAX_CHARS,
        ))
    }

    pub(in super::super) fn restore_prefix(
        &self,
        watermark: &mut JsonlWatermark,
    ) -> (usize, u64, u64) {
        *watermark = self.state.completed.clone();
        (
            self.index(),
            self.state.oversize,
            self.state.compressed_errors,
        )
    }

    fn index(&self) -> usize {
        self.state.completed.files.len() + self.state.compressed_errors as usize
    }

    pub(in super::super) fn position(&self) -> (u64, u64) {
        (self.state.partial.offset, self.state.partial.line)
    }

    pub(in super::super) fn label(&mut self, session: &str, offset: u64) {
        self.state
            .labels
            .insert(session.to_owned(), (self.index(), offset));
    }

    pub(in super::super) fn user(&mut self, digest: String) {
        self.state.partial.claude.push(ClaudeEvent::User(digest));
    }

    pub(in super::super) fn hold(&mut self, offset: u64, line: u64, ordinal: usize, session: &str) {
        self.state.partial.claude.push(ClaudeEvent::Held {
            offset,
            line,
            ordinal,
            title: self.state.labels.get(session).copied(),
        });
    }

    pub(in super::super) fn resume_queue(
        &self,
        source: &SourceConfig,
        files: &Files,
        dedup: &mut QueuedDedup,
        held: &mut Vec<(String, Unit)>,
    ) -> Result<(), BuildError> {
        for event in &self.state.partial.claude {
            match *event {
                ClaudeEvent::User(ref digest) => {
                    dedup.observe(None, true, digest);
                }
                ClaudeEvent::Held {
                    offset,
                    line,
                    ordinal,
                    title,
                } => {
                    let (value, hash) = record(source, files, (self.index(), offset))?;
                    let rel = &files[self.index()].0;
                    let mut unit = claude_record_units(rel, line, &value, &hash)
                        .into_iter()
                        .nth(ordinal)
                        .ok_or_else(|| fail("queued prompt changed"))?;
                    if let Some(pos) = title {
                        let label = Self::title(source, files, pos)?;
                        if !label.is_empty() {
                            unit.title = label;
                        }
                    }
                    let digest = sha256_hex(unit.text.trim().as_bytes());
                    dedup.observe(unit.locator.pointer.as_deref(), false, &digest);
                    held.push((digest, unit));
                }
            }
        }
        Ok(())
    }

    fn save(&mut self, writer: &Writer<'_>) -> Result<(), BuildError> {
        let mut stmt = writer
            .conn
            .prepare("SELECT session_id,title,session_kind FROM sessions ORDER BY session_id")
            .map_err(fail)?;
        self.state.sessions = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(fail)?
            .collect::<rusqlite::Result<_>>()
            .map_err(fail)?;
        drop(stmt);
        self.state.added = writer.added;
        self.state.removed = writer.removed;
        // Keep one compact string: expanding every completed watermark into
        // a separate JSON object for each seal would duplicate large trees.
        let body = Value::String(serde_json::to_string(&self.state).map_err(fail)?);
        self.job.checkpoint(writer.conn, &self.fingerprint, &body)
    }

    pub(in super::super) fn line(
        &mut self,
        writer: &Writer<'_>,
        offset: u64,
        line: u64,
        oversize: u64,
    ) -> Result<(), BuildError> {
        if self.job.due() || offset.saturating_sub(self.state.partial.offset) >= 16 * 1024 * 1024 {
            self.state.partial.offset = offset;
            self.state.partial.line = line;
            self.state.partial.oversize = oversize;
            self.save(writer)?;
        }
        Ok(())
    }

    pub(in super::super) fn oversize(&self) -> u64 {
        self.state.partial.oversize
    }

    pub(in super::super) fn complete(
        &mut self,
        writer: &Writer<'_>,
        rel: &str,
        file: Option<&super::super::JsonlFile>,
        oversize: u64,
    ) -> Result<(), BuildError> {
        self.state.partial = PartialFile::default();
        self.state.oversize += oversize;
        if let Some(file) = file {
            self.state.completed.files.insert(rel.into(), file.clone());
        } else {
            self.state.compressed_errors += 1;
        }
        if self.job.due() || self.index().is_multiple_of(128) || file.is_none() {
            self.save(writer)?;
        }
        Ok(())
    }

    pub(in super::super) fn finish(&mut self, writer: &Writer<'_>) -> Result<(), BuildError> {
        if !self.job.pending.borrow().is_empty() {
            self.save(writer)?;
        }
        Ok(())
    }
}
