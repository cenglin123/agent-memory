//! Host instruction files: the files a coding host imports through its own
//! configuration key.
//!
//! OpenCode (and other hosts) let a user list extra instruction files in their
//! configuration. The files are ordinary Markdown; the host merely reads them.
//! This module reads that **host configuration**, resolves the listed paths
//! (absolute, `~`, relative to the configuration directory, or a bounded glob),
//! and hands the result to the same heading-chunk pipeline as `memfiles`.
//!
//! It is read-only in the strict sense: the configuration and every referenced
//! file are opened for reading only, links/reparse points of referenced files
//! are never followed, and a referenced directory is never walked recursively
//! unless the pattern itself carries `**` (bounded by the `memfiles` walk
//! limits). `config_path` itself is trusted host input and may be a symlink.
//! Sensitive names and binary carriers are skipped explicitly and counted in
//! the report.
//!
//! `instructions` is a **site convention**, not an OpenCode built-in memory
//! mechanism: the host only imports the files the configuration names.

use crate::recall::config::SourceConfig;
use crate::recall::hash::sha256_hex;
use crate::recall::memfiles;
use serde_json::{Map, Value};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The only host implemented in this build. Other names are accepted by the
/// configuration layer but report `UNSUPPORTED_HOST` at runtime, so adding a
/// Claude/Codex reader later needs no schema change.
pub const HOST_OPENCODE: &str = "opencode";

/// Status codes. Each one is carried as `source_status[].code`, so a caller can
/// tell "no configuration" from "configured, files missing".
pub const CODE_CONFIG_NOT_FOUND: &str = crate::recall::contract::codes::CONFIG_NOT_FOUND;
pub const CODE_CONFIG_UNREADABLE: &str = crate::recall::contract::codes::CONFIG_UNREADABLE;
pub const CODE_CONFIG_PARSE_ERROR: &str = crate::recall::contract::codes::CONFIG_PARSE_ERROR;
pub const CODE_KEY_MISSING: &str = crate::recall::contract::codes::KEY_MISSING;
pub const CODE_KEY_INVALID: &str = crate::recall::contract::codes::KEY_INVALID;
pub const CODE_NO_FILES: &str = crate::recall::contract::codes::NO_FILES;
pub const CODE_UNSUPPORTED_HOST: &str = crate::recall::contract::codes::UNSUPPORTED_HOST;
pub const CODE_PATTERN_INVALID: &str = crate::recall::contract::codes::PATTERN_INVALID;

/// One resolved source file set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolution {
    /// `(ref rel_path, absolute path)`, sorted by rel_path and de-duplicated.
    pub files: Vec<(String, PathBuf)>,
    /// Configured patterns that resolved to no file.
    pub missing_patterns: Vec<String>,
    /// Matched entries that were directories or links (never followed).
    pub skipped_non_files: u64,
    /// Matched entries whose directory/file could not be read.
    pub skipped_unreadable: u64,
    /// Patterns that named a directory explicitly.
    pub skipped_directories: u64,
    /// Files whose name/extension marks a credential or key carrier.
    pub skipped_sensitive: u64,
    /// Files whose content probe found a NUL byte.
    pub skipped_binary: u64,
    /// Files resolved outside the configuration file's own directory.
    pub outside_config_dir: u64,
    /// Patterns that could not be resolved (for example `~` with no
    /// `.config` ancestor). They are reported, not silently dropped.
    pub skipped_invalid: u64,
    /// The same absolute file named more than once.
    pub duplicate_files: u64,
    /// Number of patterns considered (configuration values + extra_files).
    pub patterns: u64,
    /// A bounded glob walk hit its directory ceiling, so the file list is not
    /// authoritative and stale rows must not be pruned.
    pub walk_truncated: bool,
    pub host: String,
    pub key: String,
    /// Basename of the configuration file (never the full path).
    pub config_file: String,
}

impl Resolution {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The `source_status[].detail` block. Absolute paths are not included.
    pub fn detail(&self) -> Map<String, Value> {
        let mut detail = Map::new();
        detail.insert("files".into(), Value::from(self.files.len()));
        detail.insert("host".into(), Value::String(self.host.clone()));
        detail.insert("key".into(), Value::String(self.key.clone()));
        detail.insert(
            "config_file".into(),
            Value::String(self.config_file.clone()),
        );
        detail.insert("patterns".into(), Value::from(self.patterns));
        if !self.missing_patterns.is_empty() {
            detail.insert(
                "missing_patterns".into(),
                Value::Array(
                    self.missing_patterns
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if self.skipped_non_files > 0 {
            detail.insert(
                "skipped_non_files".into(),
                Value::from(self.skipped_non_files),
            );
        }
        if self.skipped_unreadable > 0 {
            detail.insert(
                "skipped_unreadable".into(),
                Value::from(self.skipped_unreadable),
            );
        }
        if self.skipped_directories > 0 {
            detail.insert(
                "skipped_directories".into(),
                Value::from(self.skipped_directories),
            );
        }
        if self.skipped_sensitive > 0 {
            detail.insert(
                "skipped_sensitive".into(),
                Value::from(self.skipped_sensitive),
            );
        }
        if self.skipped_binary > 0 {
            detail.insert("skipped_binary".into(), Value::from(self.skipped_binary));
        }
        if self.outside_config_dir > 0 {
            detail.insert(
                "outside_config_dir".into(),
                Value::from(self.outside_config_dir),
            );
        }
        if self.skipped_invalid > 0 {
            detail.insert("skipped_invalid".into(), Value::from(self.skipped_invalid));
        }
        if self.duplicate_files > 0 {
            detail.insert("duplicate_files".into(), Value::from(self.duplicate_files));
        }
        if self.walk_truncated {
            detail.insert("walk_truncated".into(), Value::Bool(true));
        }
        detail
    }
}

/// A resolution failure: the `code` is reported in `source_status[].code`, the
/// `detail` map is merged into `source_status[].detail`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolveError {
    pub code: &'static str,
    pub message: String,
    pub detail: Map<String, Value>,
}

impl ResolveError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        ResolveError {
            code,
            message: message.into(),
            detail: Map::new(),
        }
    }

    fn with_detail(mut self, key: &str, value: Value) -> Self {
        self.detail.insert(key.to_string(), value);
        self
    }
}

/// Read the host configuration and resolve every file it names.
pub fn resolve(source: &SourceConfig) -> Result<Resolution, ResolveError> {
    let host = source.host.as_deref().unwrap_or(HOST_OPENCODE).to_string();
    if !host.eq_ignore_ascii_case(HOST_OPENCODE) {
        return Err(
            ResolveError::new(CODE_UNSUPPORTED_HOST, "unsupported host configuration")
                .with_detail("host", Value::String(host.clone())),
        );
    }
    let config_path = source
        .config_path
        .as_deref()
        .ok_or_else(|| ResolveError::new(CODE_CONFIG_NOT_FOUND, "config_path is not set"))?;
    let config_path = Path::new(config_path);
    let metadata = match std::fs::metadata(config_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ResolveError::new(
                CODE_CONFIG_NOT_FOUND,
                "host configuration file does not exist",
            ))
        }
        Err(error) => {
            return Err(ResolveError::new(
                CODE_CONFIG_UNREADABLE,
                "host configuration cannot be read",
            )
            .with_detail("io_error", Value::String(error.kind().to_string())))
        }
    };
    if !metadata.is_file() {
        return Err(ResolveError::new(
            CODE_CONFIG_NOT_FOUND,
            "host configuration path is not a file",
        ));
    }
    let bytes = std::fs::read(config_path).map_err(|error| {
        ResolveError::new(CODE_CONFIG_UNREADABLE, "host configuration cannot be read")
            .with_detail("io_error", Value::String(error.kind().to_string()))
    })?;
    let text = String::from_utf8(strip_bom(&bytes).to_vec()).map_err(|_| {
        ResolveError::new(CODE_CONFIG_PARSE_ERROR, "host configuration is not UTF-8")
    })?;
    let jsonc = strip_jsonc(&text);
    let value: Value = serde_json::from_str(&jsonc).map_err(|error| {
        ResolveError::new(
            CODE_CONFIG_PARSE_ERROR,
            format!("host configuration is not valid JSONC: {error}"),
        )
        .with_detail("line", Value::from(error.line()))
        .with_detail("column", Value::from(error.column()))
    })?;

    let key = source.key.as_deref().unwrap_or("instructions").to_string();
    let config_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // `extra_files` is a standalone compatibility list: a deployment may keep
    // the host key absent and still want those files indexed.
    let mut patterns = match extract_patterns(&value, &key) {
        Ok(patterns) => patterns,
        Err(error)
            if error.code == CODE_KEY_MISSING && !source.extra_files.is_empty() =>
        {
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    patterns.extend(source.extra_files.iter().cloned());

    let mut resolution = Resolution {
        host,
        key,
        config_file: config_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default(),
        patterns: patterns.len() as u64,
        ..Resolution::default()
    };
    let config_dir_norm = memfiles::normalize_pattern(&config_dir.to_string_lossy());
    let mut seen = std::collections::BTreeSet::new();
    for raw in &patterns {
        let pattern = match resolve_pattern(raw, &config_dir) {
            Ok(pattern) => pattern,
            Err(_) => {
                // One unusable pattern must not discard the other files the
                // configuration names; it is reported and the rest still
                // resolve. When *every* pattern is unusable the caller gets an
                // explicit `PATTERN_INVALID` below.
                resolution.skipped_invalid += 1;
                resolution.missing_patterns.push(raw.clone());
                continue;
            }
        };
        if !memfiles::has_glob(&pattern) {
            if let Ok(meta) = std::fs::symlink_metadata(Path::new(&pattern)) {
                if meta.is_dir() && !is_link_or_reparse(&meta) {
                    resolution.skipped_directories += 1;
                    resolution.missing_patterns.push(raw.clone());
                    continue;
                }
            }
        }
        let anchor = pattern_anchor(&pattern).unwrap_or_else(|| drive_root(&pattern));
        let set = memfiles::expand_patterns(std::slice::from_ref(&pattern), &anchor).map_err(
            |error| {
                ResolveError::new(
                    CODE_CONFIG_UNREADABLE,
                    format!("referenced pattern cannot be expanded: {error}"),
                )
                .with_detail("pattern", Value::String(raw.clone()))
            },
        )?;
        resolution.skipped_non_files += set.skipped_non_files;
        resolution.skipped_unreadable += set.skipped_unreadable;
        resolution.walk_truncated |= set.walk_truncated;
        if set.files.is_empty() {
            resolution.missing_patterns.push(raw.clone());
            continue;
        }
        for (_, path) in set.files {
            let absolute = memfiles::normalize_pattern(&path.to_string_lossy());
            if has_link_on_path(&path) {
                resolution.skipped_non_files += 1;
                continue;
            }
            if sensitive_name(&absolute) {
                resolution.skipped_sensitive += 1;
                continue;
            }
            if probe_binary(&path) {
                resolution.skipped_binary += 1;
                continue;
            }
            if !seen.insert(absolute.to_ascii_lowercase()) {
                resolution.duplicate_files += 1;
                continue;
            }
            let (rel, outside) = reference_path(&config_dir_norm, &absolute, &path);
            if outside {
                resolution.outside_config_dir += 1;
            }
            resolution.files.push((rel, path));
        }
    }
    resolution.files.sort_by(|left, right| left.0.cmp(&right.0));
    if resolution.files.is_empty()
        && resolution.skipped_invalid > 0
        && resolution.skipped_invalid == resolution.patterns
    {
        return Err(ResolveError::new(
            CODE_PATTERN_INVALID,
            "no configured pattern could be resolved",
        )
        .with_detail("patterns", Value::from(resolution.patterns))
        .with_detail("skipped_invalid", Value::from(resolution.skipped_invalid)));
    }
    Ok(resolution)
}

/// Membership check used by readback: re-resolve the configuration and return
/// the file that currently carries `rel_path`.
pub fn find(source: &SourceConfig, rel_path: &str) -> Result<Option<PathBuf>, ResolveError> {
    let rel_path = rel_path.replace('\\', "/");
    Ok(resolve(source)?
        .files
        .into_iter()
        .find(|(rel, _)| *rel == rel_path)
        .map(|(_, path)| path))
}

fn extract_patterns(value: &Value, key: &str) -> Result<Vec<String>, ResolveError> {
    let Some(value) = value.get(key) else {
        return Err(ResolveError::new(
            CODE_KEY_MISSING,
            format!("configuration key {key} is missing"),
        )
        .with_detail("key", Value::String(key.to_string())));
    };
    match value {
        Value::String(pattern) => {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return Err(ResolveError::new(
                    CODE_NO_FILES,
                    format!("configuration key {key} is empty"),
                )
                .with_detail("key", Value::String(key.to_string())));
            }
            Ok(vec![pattern.to_string()])
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let Some(pattern) = item.as_str() else {
                    return Err(ResolveError::new(
                        CODE_KEY_INVALID,
                        format!("configuration key {key}[{index}] is not a string"),
                    )
                    .with_detail("key", Value::String(key.to_string()))
                    .with_detail("index", Value::from(index)));
                };
                if pattern.trim().is_empty() {
                    return Err(ResolveError::new(
                        CODE_KEY_INVALID,
                        format!("configuration key {key}[{index}] is empty"),
                    )
                    .with_detail("key", Value::String(key.to_string()))
                    .with_detail("index", Value::from(index)));
                }
                out.push(pattern.trim().to_string());
            }
            if out.is_empty() {
                return Err(ResolveError::new(
                    CODE_NO_FILES,
                    format!("configuration key {key} is an empty array"),
                )
                .with_detail("key", Value::String(key.to_string())));
            }
            Ok(out)
        }
        _ => Err(ResolveError::new(
            CODE_KEY_INVALID,
            format!("configuration key {key} must be a string or an array of strings"),
        )
        .with_detail("key", Value::String(key.to_string()))),
    }
}

/// Resolve one configured pattern to a drive-absolute `/`-separated pattern.
fn resolve_pattern(raw: &str, config_dir: &Path) -> Result<String, ResolveError> {
    let raw = raw.trim();
    let expanded = expand_tilde(raw, config_dir)?;
    let candidate = Path::new(&expanded);
    let joined = if is_drive_absolute(&expanded) {
        candidate.to_path_buf()
    } else {
        config_dir.join(candidate)
    };
    let absolute = std::path::absolute(&joined)
        .map_err(|_| ResolveError::new(CODE_PATTERN_INVALID, "pattern cannot be made absolute"))?;
    let normalized = memfiles::normalize_pattern(&absolute.to_string_lossy());
    let segments: Vec<&str> = normalized.split('/').collect();
    if segments.len() < 2
        || segments[0].len() != 2
        || !segments[0].as_bytes()[0].is_ascii_alphabetic()
        || segments[0].as_bytes()[1] != b':'
    {
        return Err(ResolveError::new(
            CODE_PATTERN_INVALID,
            "pattern must resolve to a drive-absolute path",
        ));
    }
    if segments[1..]
        .iter()
        .any(|segment| *segment == "." || *segment == "..")
    {
        return Err(ResolveError::new(
            CODE_PATTERN_INVALID,
            "pattern still carries a traversal segment after resolution",
        ));
    }
    if normalized[2..].contains(':') {
        // A colon after the drive prefix is an NTFS alternate data stream
        // (or an invalid component); readback cannot address it.
        return Err(ResolveError::new(
            CODE_PATTERN_INVALID,
            "pattern carries a colon after the drive prefix",
        ));
    }
    Ok(normalized)
}

fn expand_tilde(raw: &str, config_dir: &Path) -> Result<String, ResolveError> {
    let rest = if raw == "~" {
        Some("")
    } else {
        raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
    };
    let Some(rest) = rest else {
        return Ok(raw.to_string());
    };
    let home = inferred_home(config_dir).ok_or_else(|| {
        ResolveError::new(
            CODE_PATTERN_INVALID,
            "~ cannot be expanded: no synthetic home and no .config ancestor",
        )
    })?;
    let joined = if rest.is_empty() {
        home
    } else {
        home.join(rest.replace('\\', "/"))
    };
    Ok(memfiles::normalize_pattern(&joined.to_string_lossy()))
}

/// `CC_SWITCH_TEST_HOME` when the test harness authorizes one; otherwise the
/// parent of the configuration directory's `.config` segment. A real user
/// profile is never consulted implicitly.
fn inferred_home(config_dir: &Path) -> Option<PathBuf> {
    if let Some(home) = crate::config::authorized_home() {
        return Some(home);
    }
    let components: Vec<Component<'_>> = config_dir.components().collect();
    let index = components.iter().rposition(|component| {
        matches!(component, Component::Normal(name) if name.to_string_lossy().eq_ignore_ascii_case(".config"))
    })?;
    let mut home = PathBuf::new();
    for component in &components[..index] {
        home.push(component.as_os_str());
    }
    if home.as_os_str().is_empty() {
        None
    } else {
        Some(home)
    }
}

fn is_drive_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn drive_root(pattern: &str) -> String {
    let drive = pattern.split('/').next().unwrap_or("C:");
    format!("{drive}/")
}

/// The literal prefix directory of one pattern: everything before the first
/// wildcard segment, or the file's parent for a literal pattern.
fn pattern_anchor(pattern: &str) -> Option<String> {
    let segments: Vec<&str> = pattern.split('/').collect();
    if segments.len() < 3 {
        return None;
    }
    let first_glob = segments
        .iter()
        .position(|segment| memfiles::has_glob(segment));
    let end = match first_glob {
        Some(index) if index >= 2 => index,
        Some(_) => return None,
        None => segments.len() - 1,
    };
    if end < 2 {
        return None;
    }
    Some(segments[..end].join("/"))
}

/// Reference name: relative to the configuration directory when the file sits
/// below it, otherwise `@outside/<hash>/<name>` so a ref never embeds the
/// absolute home path.
fn reference_path(config_dir: &str, absolute: &str, path: &Path) -> (String, bool) {
    if let Some(rel) = memfiles::rel_in_root(config_dir, Path::new(absolute)) {
        return (rel, false);
    }
    let hash = sha256_hex(absolute.to_ascii_lowercase().as_bytes());
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    (format!("@outside/{}/{}", &hash[..16], name), true)
}

fn sensitive_name(absolute: &str) -> bool {
    const SENSITIVE_NAMES: [&str; 12] = [
        ".env",
        ".netrc",
        ".npmrc",
        ".pypirc",
        "auth.json",
        "credentials",
        "credentials.json",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "id_rsa",
        "secrets",
    ];
    const SENSITIVE_EXTENSIONS: [&str; 17] = [
        "age", "asc", "cer", "crt", "der", "env", "gpg", "jks", "key", "kdbx", "keystore", "p12",
        "pem", "pfx", "ppk", "pvk", "sqlite",
    ];
    let name = absolute.rsplit('/').next().unwrap_or(absolute);
    let lower = name.to_ascii_lowercase();
    if SENSITIVE_NAMES.contains(&lower.as_str()) {
        return true;
    }
    lower
        .rsplit_once('.')
        .map(|(_, extension)| SENSITIVE_EXTENSIONS.contains(&extension))
        .unwrap_or(false)
}

/// Whether any component of `path` (including its parents) is a link or
/// reparse point. `memfiles` checks below its walk root; the host instruction
/// list may name a file through a junction above that root, so every component
/// is checked here before the file is admitted.
pub(crate) fn has_link_on_path(path: &Path) -> bool {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if is_link_or_reparse(&metadata) => return true,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

fn probe_binary(path: &Path) -> bool {
    const PROBE_BYTES: usize = 4096;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0u8; PROBE_BYTES];
    match file.take(PROBE_BYTES as u64).read(&mut buffer) {
        Ok(read) => buffer[..read].contains(&0),
        Err(_) => false,
    }
}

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

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// Remove `//` and `/* */` comments plus trailing commas outside strings, the
/// two JSONC extensions a host configuration uses. A malformed comment is left
/// in place so `serde_json` reports the position instead of us guessing.
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(b'"');
            index += 1;
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            let comment_start = index;
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            if index + 1 >= bytes.len() {
                // An unclosed block comment is not JSONC: keep it verbatim so
                // serde reports the position instead of silently swallowing
                // the rest of the file.
                out.extend_from_slice(&bytes[comment_start..]);
                break;
            }
            // Replace the comment bytes with spaces but keep every newline, so
            // the parse error's line/column still refer to the original file.
            for comment_byte in &bytes[comment_start..index + 2] {
                out.push(if *comment_byte == b'\n' { b'\n' } else { b' ' });
            }
            index += 2;
            continue;
        }
        out.push(byte);
        index += 1;
    }
    let text = String::from_utf8(out).expect("JSONC stripping preserves UTF-8");
    strip_trailing_commas(&text)
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(b'"');
            index += 1;
            continue;
        }
        if byte == b',' {
            let mut lookahead = index + 1;
            while lookahead < bytes.len() && bytes[lookahead].is_ascii_whitespace() {
                lookahead += 1;
            }
            if matches!(bytes.get(lookahead), Some(b'}') | Some(b']')) {
                index += 1;
                continue;
            }
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8(out).expect("trailing-comma stripping preserves UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_comments_and_trailing_commas_are_tolerated() {
        let text = r#"{
            // a line comment with "quotes" and {braces}
            "instructions": ["a.md", "b.md",], /* block */
            "url": "https://example.test/a//b",
        }"#;
        let parsed: Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(parsed["instructions"], serde_json::json!(["a.md", "b.md"]));
        assert_eq!(parsed["url"], "https://example.test/a//b");
    }

    #[test]
    fn block_comments_keep_line_numbers_and_unclosed_ones_fail() {
        let text = "{\n/* one\ntwo */\n\"x\": 1\n}";
        let stripped = strip_jsonc(text);
        assert_eq!(stripped.lines().count(), text.lines().count());
        assert!(serde_json::from_str::<Value>(&stripped).is_ok());

        let unclosed = "{\n/* oops\n\"x\": 1\n}";
        assert!(serde_json::from_str::<Value>(&strip_jsonc(unclosed)).is_err());
    }

    #[test]
    fn sensitive_names_are_detected_by_extension_and_name() {
        assert!(sensitive_name("C:/x/.env"));
        assert!(sensitive_name("C:/x/server.pem"));
        assert!(sensitive_name("C:/x/id_rsa"));
        assert!(!sensitive_name("C:/x/memories.md"));
        assert!(!sensitive_name("C:/x/instructions.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn tilde_expands_from_the_config_directory() {
        let dir = Path::new("C:/Users/example/.config/opencode");
        assert_eq!(
            expand_tilde("~/.claude/CLAUDE.md", dir).unwrap(),
            "C:/Users/example/.claude/CLAUDE.md"
        );
        assert_eq!(
            resolve_pattern("notes/memo.md", dir).unwrap(),
            "C:/Users/example/.config/opencode/notes/memo.md"
        );
    }
}
