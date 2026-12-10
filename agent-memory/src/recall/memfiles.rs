//! Host memory files: an explicit allow-list of individual files (or bounded
//! globs), indexed as markdown chunks.
//!
//! A host such as OpenCode may inject a `memories.md` file into every session
//! while keeping it outside every session-store root. This module enumerates
//! exactly the files the configuration names: it never walks a whole directory
//! on its own, never follows a symlink/junction, and never writes. A pattern
//! only reaches as deep as its own segments; `**` is the single explicit opt-in
//! to a deep walk and is bounded by [`MAX_WALK_DIRS`].
//!
//! Path policy: every pattern is drive-absolute. `~` is *not* expanded (the
//! crate has no real-home resolution); installers write the absolute home path.
//! When `root` is omitted the source derives the deepest directory that contains
//! every pattern's literal prefix, so `rel_path` stays root-relative and no
//! private absolute path has to be embedded in a ref.

use crate::recall::config::{normalize_for_compare, SourceConfig};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Bytes of one file that are indexed. A larger file contributes only its
/// prefix; the build report counts it in `truncated_files`. The limit keeps one
/// runaway note from dominating an index round and the vector cache.
pub const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Upper bound on directories one glob may visit, even with `**`. Exceeding it
/// marks the file set `walk_truncated` instead of stalling the round.
const MAX_WALK_DIRS: u64 = 10_000;

/// `**` depth guard. Ten levels is far beyond any host config layout.
const MAX_WALK_DEPTH: usize = 16;

/// One expansion of a source's `files` patterns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileSet {
    /// `(root-relative path, absolute path)`, sorted and de-duplicated.
    pub files: Vec<(String, PathBuf)>,
    /// Patterns that matched nothing (missing file, missing glob base, or a
    /// glob that matched only directories).
    pub missing_patterns: Vec<String>,
    /// Symlinks, junctions and directories matched by a pattern: skipped, never
    /// followed or recursed.
    pub skipped_non_files: u64,
    /// Entries whose directory or pattern could not be read (permission).
    pub skipped_unreadable: u64,
    /// Matched files that do not sit below the configured/derived root.
    pub skipped_outside_root: u64,
    /// The glob walk hit [`MAX_WALK_DIRS`].
    pub walk_truncated: bool,
}

impl FileSet {
    /// A compact set of reasons for `detail`; every count is omitted at zero.
    pub fn detail(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut detail = serde_json::Map::new();
        detail.insert("files".into(), serde_json::json!(self.files.len()));
        if !self.missing_patterns.is_empty() {
            detail.insert(
                "missing_patterns".into(),
                serde_json::json!(self.missing_patterns.len()),
            );
        }
        if self.skipped_non_files > 0 {
            detail.insert(
                "skipped_non_files".into(),
                serde_json::json!(self.skipped_non_files),
            );
        }
        if self.skipped_unreadable > 0 {
            detail.insert(
                "skipped_unreadable".into(),
                serde_json::json!(self.skipped_unreadable),
            );
        }
        if self.skipped_outside_root > 0 {
            detail.insert(
                "skipped_outside_root".into(),
                serde_json::json!(self.skipped_outside_root),
            );
        }
        if self.walk_truncated {
            detail.insert("walk_truncated".into(), serde_json::json!(true));
        }
        detail
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Normalize one configured pattern to `/` separators. Store this form in
/// [`SourceConfig::files`] so matching, root derivation and readback agree.
pub fn normalize_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_slash = false;
    for ch in raw.chars() {
        if ch == '/' || ch == '\\' {
            if !last_slash {
                out.push('/');
                last_slash = true;
            }
        } else {
            out.push(ch);
            last_slash = false;
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

/// Whether a pattern contains a glob metacharacter this crate understands.
pub fn has_glob(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

/// Read at most `max` bytes of one file, plus one byte to detect truncation.
/// The returned prefix ends on a UTF-8 boundary; `true` means more bytes exist.
pub fn read_limited(path: &Path, max: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() <= max {
        return Ok((bytes, false));
    }
    let mut end = max;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    bytes.truncate(end);
    Ok((bytes, true))
}

/// The directory that bounds one pattern, using **strings only** (no filesystem
/// access): everything before the first wildcard segment, or the file's parent
/// for a literal pattern. `None` for a wildcard drive or a too-shallow anchor.
fn literal_anchor(pattern: &str) -> Option<Vec<String>> {
    let segments: Vec<&str> = pattern.split('/').collect();
    if segments.len() < 3
        || segments[0].len() != 2
        || !segments[0].as_bytes()[0].is_ascii_alphabetic()
        || segments[0].as_bytes()[1] != b':'
    {
        return None;
    }
    let first_glob = segments.iter().position(|segment| has_glob(segment));
    let end = match first_glob {
        Some(index) if index >= 2 => index,
        // A wildcard inside the drive prefix (`C:/*/x`) has no usable anchor.
        Some(_) => return None,
        None => segments.len() - 1,
    };
    if end < 2 {
        return None;
    }
    Some(segments[..end].iter().map(|s| s.to_string()).collect())
}

/// Deepest common directory of every pattern's literal prefix, or `None` when
/// the patterns do not share one below the drive root (or use a wildcard drive).
pub fn derive_root(patterns: &[String]) -> Option<String> {
    let mut common: Option<Vec<String>> = None;
    for pattern in patterns {
        let anchor = literal_anchor(pattern)?;
        common = Some(match common {
            None => anchor,
            Some(current) => {
                let shared = current
                    .iter()
                    .zip(anchor.iter())
                    .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
                    .count();
                current[..shared].to_vec()
            }
        });
    }
    let common = common?;
    if common.len() < 2 {
        return None;
    }
    Some(common.join("/"))
}

/// Whether a pattern lexically stays inside `root`. Matched files are checked
/// again after discovery, so this only keeps configuration mistakes explicit.
pub fn pattern_within_root(pattern: &str, root: &str) -> bool {
    let literal = match pattern.find(['*', '?']) {
        Some(index) => &pattern[..index],
        None => pattern,
    };
    let literal = normalize_for_compare(literal.trim_end_matches('/'));
    let root = normalize_for_compare(root.trim_end_matches('/'));
    literal == root || literal.starts_with(&format!("{root}/"))
}

/// Whether any component below `root` is a link/reparse point. `readback`
/// refuses such a path, so indexing it would produce a hit that cannot be read.
fn has_link_below(root: &str, rel: &str) -> bool {
    let mut current = PathBuf::from(root);
    for component in rel.split('/') {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if is_link_or_reparse(&metadata) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Root-relative `/`-separated name of `path`, using the same ASCII-folded
/// comparison as the rest of the configuration layer.
pub fn rel_in_root(root: &str, path: &Path) -> Option<String> {
    let path_text = normalize_pattern(&path.to_string_lossy());
    let root_text = normalize_pattern(root);
    let path_parts: Vec<&str> = path_text
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let root_parts: Vec<&str> = root_text
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if path_parts.len() <= root_parts.len() {
        return None;
    }
    let under_root = path_parts
        .iter()
        .zip(root_parts.iter())
        .all(|(path_part, root_part)| path_part.eq_ignore_ascii_case(root_part));
    if !under_root {
        return None;
    }
    Some(path_parts[root_parts.len()..].join("/"))
}

/// Expand one source's `files` allow-list. Errors only for unexpected I/O;
/// missing and unreadable patterns are reported in the returned [`FileSet`].
pub fn expand(source: &SourceConfig) -> std::io::Result<FileSet> {
    expand_patterns(&source.files, &source.root)
}

/// Expand an explicit pattern list under one root. Shared with `host_instr`,
/// which resolves its patterns from a host configuration file at runtime.
pub fn expand_patterns(patterns: &[String], root: &str) -> std::io::Result<FileSet> {
    let mut set = FileSet::default();
    let mut seen = std::collections::BTreeSet::new();
    for raw in patterns {
        let pattern = normalize_pattern(raw);
        let matches = expand_pattern(&pattern, &mut set)?;
        if matches.is_empty() {
            set.missing_patterns.push(raw.clone());
        }
        for path in matches {
            match rel_in_root(root, &path) {
                Some(rel) => {
                    if has_link_below(root, &rel) {
                        set.skipped_non_files += 1;
                        continue;
                    }
                    if seen.insert(rel.clone()) {
                        set.files.push((rel, path));
                    }
                }
                None => set.skipped_outside_root += 1,
            }
        }
    }
    set.files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(set)
}

/// Expand with at least one usable file; the caller turns the empty case into
/// `source-unavailable` (paths still exist in the configuration, they are just
/// not readable right now).
pub fn require_files(source: &SourceConfig) -> std::io::Result<FileSet> {
    let set = expand(source)?;
    if set.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "no memfiles matched: {} pattern(s) missing or unusable",
                set.missing_patterns.len().max(1)
            ),
        ));
    }
    Ok(set)
}

/// Symlinks and (on Windows) junctions/reparse points are never followed.
fn is_link_or_reparse(metadata: &std::fs::Metadata) -> bool {
    let mut link = metadata.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        link |= metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    }
    link
}

fn expand_pattern(pattern: &str, set: &mut FileSet) -> std::io::Result<Vec<PathBuf>> {
    if !has_glob(pattern) {
        let path = Path::new(pattern);
        return match std::fs::symlink_metadata(path) {
            Ok(meta) if is_link_or_reparse(&meta) => {
                set.skipped_non_files += 1;
                Ok(Vec::new())
            }
            Ok(meta) if meta.is_file() => Ok(vec![path.to_path_buf()]),
            Ok(_) => {
                set.skipped_non_files += 1;
                Ok(Vec::new())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                set.skipped_unreadable += 1;
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        };
    }

    let segments: Vec<&str> = pattern.split('/').collect();
    let first_glob = segments
        .iter()
        .position(|segment| has_glob(segment))
        .expect("has_glob checked above");
    if first_glob < 2 {
        // The configuration layer rejects a wildcard drive; fail closed here.
        set.skipped_unreadable += 1;
        return Ok(Vec::new());
    }
    let base = segments[..first_glob].join("/");
    let base = Path::new(&base);
    match std::fs::symlink_metadata(base) {
        Ok(meta) if meta.is_dir() && !is_link_or_reparse(&meta) => {}
        Ok(_) => {
            set.skipped_non_files += 1;
            return Ok(Vec::new());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            set.skipped_unreadable += 1;
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    }

    let remaining = segments.len() - first_glob;
    let depth_limit = if pattern.contains("**") {
        MAX_WALK_DEPTH
    } else {
        remaining.saturating_sub(1)
    };
    let mut matches = Vec::new();
    let mut visited = 0u64;
    walk(
        base,
        0,
        depth_limit,
        pattern,
        &mut matches,
        &mut visited,
        set,
    )?;
    Ok(matches)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    dir: &Path,
    depth: usize,
    depth_limit: usize,
    pattern: &str,
    matches: &mut Vec<PathBuf>,
    visited: &mut u64,
    set: &mut FileSet,
) -> std::io::Result<()> {
    if depth > depth_limit {
        return Ok(());
    }
    if *visited >= MAX_WALK_DIRS {
        set.walk_truncated = true;
        return Ok(());
    }
    *visited += 1;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            set.skipped_unreadable += 1;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut paths: Vec<(PathBuf, bool)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                set.skipped_unreadable += 1;
                continue;
            }
            Err(error) => return Err(error),
        };
        // `DirEntry::metadata` describes the entry itself (no traversal), so a
        // junction is visible here instead of looking like its target.
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                set.skipped_unreadable += 1;
                continue;
            }
            Err(error) => return Err(error),
        };
        if is_link_or_reparse(&metadata) {
            set.skipped_non_files += 1;
            continue;
        }
        paths.push((entry.path(), metadata.is_dir()));
    }
    paths.sort();
    for (path, is_dir) in paths {
        if is_dir {
            // Descend only when another pattern segment can still name a file.
            if depth < depth_limit {
                walk(
                    &path,
                    depth + 1,
                    depth_limit,
                    pattern,
                    matches,
                    visited,
                    set,
                )?;
            }
            continue;
        }
        let normalized = path.to_string_lossy().replace('\\', "/");
        if crate::recall::docs::glob_match(pattern, &normalized) {
            matches.push(path);
        }
    }
    Ok(())
}

/// Membership check used by readback: the literal `rel_path` must still name a
/// file the current configuration expands to. A forged ref can never borrow
/// another file under the same root.
pub fn find(source: &SourceConfig, rel_path: &str) -> std::io::Result<Option<PathBuf>> {
    let rel_path = rel_path.replace('\\', "/");
    Ok(expand(source)?
        .files
        .into_iter()
        .find(|(rel, _)| *rel == rel_path)
        .map(|(_, path)| path))
}
