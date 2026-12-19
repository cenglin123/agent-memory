//! WorkBuddy provider (`<root>/<project>/<session-uuid>.jsonl`).
//!
//! WorkBuddy (CodeBuddy) writes one live append JSONL transcript per session
//! under `<root>/projects/<project>/<session-id>.jsonl`, and one worker
//! transcript per dispatched subagent under
//! `<root>/projects/<project>/<session-id>/subagents/agent-*.jsonl`.
//!
//! A transcript line is one record, discriminated by `type`:
//!
//! * `message` — `role` plus a `content` array of `input_text` / `output_text`
//!   blocks; the owner's prompt and the model answer.
//! * `reasoning` — the model's thinking in `rawContent[]` (`reasoning_text`).
//!   `content[]` is usually empty.
//! * `function_call` — `name` + `arguments` (a JSON string), the tool input.
//! * `function_call_result` — `output` (`{type:"text", text}` or a block
//!   array), `status` and `callId`, the tool output.
//! * `session-meta`, `ai-title`, `file-history-snapshot`, … — bookkeeping, not
//!   searchable text (the title feeds `memory_recent`).
//!
//! One record can carry several searchable projections, so a *unit* — not a
//! line — is the searchable object. The ref uses the same coordinate shape as
//! `claude-jsonl-v1` (`session_id`, `message_id`, `record_index`, `pointer`)
//! under `workbuddy-jsonl-v1`: `record_index` is the 0-based line and `pointer`
//! the JSON pointer of the projected block inside it.
//!
//! Subagent transcripts are workers: the lexical path never returns them (the
//! same policy Claude Code applies), while the full-text index stores them with
//! `session_kind = worker`.

use crate::providers::utils::parse_timestamp_to_ms;
use crate::recall::budget::Budget;
use crate::recall::config::SourceConfig;
use crate::recall::contract::{
    codes, status, ROLE_ASSISTANT, ROLE_SYNTHETIC, ROLE_SYSTEM, ROLE_TOOL, ROLE_USER,
    SCHEMA_WORKBUDDY_JSONL_V1, SCORE_KIND_NONE, UNIT_KIND_REASONING, UNIT_KIND_TEXT,
    UNIT_KIND_TOOL_INPUT, UNIT_KIND_TOOL_OUTPUT,
};
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::port::compact_json;
use crate::recall::port::reader::{read_line_bounded, BoundedLine};
use crate::recall::port::Health;
use crate::recall::providers::{rank_hits, ScanMeta, SourceHit, SourceOutcome};
use crate::recall::refs::{Fingerprint, HitRef, Locator};
use crate::recall::text::{fold_ascii, lexical_match, snippet};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Line ceiling shared by search, readback and indexing.
pub const WORKBUDDY_SCAN_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// Cumulative byte budget for reading context around one record. A context
/// request must not turn into an unbounded scan even when the surrounding
/// lines produce no searchable projection.
pub const WORKBUDDY_CONTEXT_SCAN_LIMIT_BYTES: u64 = 8 * 1024 * 1024;

/// The directory holding worker transcripts under a session directory.
pub const WORKBUDDY_WORKER_DIR: &str = "subagents";

/// One searchable projection of one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbuddyUnit {
    pub pointer: String,
    pub text: String,
    pub role: &'static str,
    pub kind: &'static str,
}

/// Per-record metadata that does not depend on the content shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordMeta {
    pub session_id: Option<String>,
    pub uuid: Option<String>,
    pub timestamp_ms: Option<i64>,
    pub is_subagent: bool,
}

pub fn record_meta(value: &Value) -> RecordMeta {
    let is_subagent = value
        .get("providerData")
        .and_then(|data| data.get("isSubAgent"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    RecordMeta {
        session_id: value
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        uuid: value
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        timestamp_ms: value.get("timestamp").and_then(parse_timestamp_to_ms),
        is_subagent,
    }
}

/// The session title WorkBuddy records: `ai-title.aiTitle`, or the title
/// embedded in `session-meta.meta["codebuddy.ai/sessionTitle"]`.
pub fn session_title(value: &Value) -> Option<String> {
    if let Some(title) = value
        .get("aiTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return Some(title.to_string());
    }
    let titles = value
        .get("meta")
        .and_then(|meta| meta.get("codebuddy.ai/sessionTitle"))
        .and_then(Value::as_array)?;
    titles.iter().rev().find_map(|entry| {
        entry
            .get("aiTitle")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
    })
}

/// Projection outcome for one transcript line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkbuddyRecordOutcome {
    Units(Vec<WorkbuddyUnit>),
    /// A legal record with no searchable text (metadata, images, empty blocks).
    Empty,
    /// A record type this source does not index; counted by literal.
    Ignored {
        type_literal: String,
    },
    /// Structural damage in a known record.
    Unresolved {
        reason: &'static str,
    },
}

fn role_of(value: &Value) -> &'static str {
    match value.get("role").and_then(Value::as_str).unwrap_or("") {
        "user" => ROLE_USER,
        "assistant" => ROLE_ASSISTANT,
        "tool" => ROLE_TOOL,
        "system" => ROLE_SYSTEM,
        "synthetic" => ROLE_SYNTHETIC,
        // An unlabelled message block is model output in every observed
        // transcript; keep it searchable rather than dropping it.
        _ => ROLE_ASSISTANT,
    }
}

/// The single definition of what one transcript line contributes to recall.
pub fn project_record(value: &Value) -> WorkbuddyRecordOutcome {
    let record_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    match record_type {
        "message" => message_units(value),
        "reasoning" => reasoning_units(value),
        "function_call" => function_call_units(value),
        "function_call_result" => function_call_result_units(value),
        "" => WorkbuddyRecordOutcome::Empty,
        other => WorkbuddyRecordOutcome::Ignored {
            type_literal: other.to_string(),
        },
    }
}

struct TextBlock {
    pointer: String,
    text: String,
}

/// Every text-bearing block of a content array, with its JSON pointer.
///
/// WorkBuddy uses `input_text` / `output_text` for message content and
/// `reasoning_text` for thinking. Tool blocks are accepted too so a future
/// inline shape stays searchable instead of silently disappearing.
fn content_blocks(
    value: Option<&Value>,
    pointer_prefix: &str,
) -> Vec<(String, &'static str, String)> {
    let mut out = Vec::new();
    let Some(Value::Array(items)) = value else {
        return out;
    };
    for (index, item) in items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let unit_kind = match kind {
            "input_text" | "output_text" | "text" => UNIT_KIND_TEXT,
            "reasoning_text" | "reasoning" | "thinking" => UNIT_KIND_REASONING,
            "tool_use" | "tool_call" | "function_call" => UNIT_KIND_TOOL_INPUT,
            "tool_result" | "function_call_result" => UNIT_KIND_TOOL_OUTPUT,
            _ => continue,
        };
        let Some(text) = item.get("text").and_then(Value::as_str) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        out.push((
            format!("{pointer_prefix}/{index}"),
            unit_kind,
            text.to_string(),
        ));
    }
    out
}

fn message_units(value: &Value) -> WorkbuddyRecordOutcome {
    let role = role_of(value);
    let Some(content) = value.get("content") else {
        return WorkbuddyRecordOutcome::Empty;
    };
    match content {
        Value::String(text) => {
            if text.trim().is_empty() {
                return WorkbuddyRecordOutcome::Empty;
            }
            WorkbuddyRecordOutcome::Units(vec![WorkbuddyUnit {
                pointer: "/content".to_string(),
                text: text.clone(),
                role,
                kind: UNIT_KIND_TEXT,
            }])
        }
        Value::Array(_) => {
            let units = content_blocks(Some(content), "/content")
                .into_iter()
                .map(|(pointer, kind, text)| WorkbuddyUnit {
                    pointer,
                    text,
                    role,
                    kind,
                })
                .collect::<Vec<_>>();
            if units.is_empty() {
                WorkbuddyRecordOutcome::Empty
            } else {
                WorkbuddyRecordOutcome::Units(units)
            }
        }
        _ => WorkbuddyRecordOutcome::Unresolved {
            reason: "content_not_string_or_array",
        },
    }
}

fn reasoning_units(value: &Value) -> WorkbuddyRecordOutcome {
    // `content[]` is canonical when present; `rawContent[]` carries the
    // provider's own stream when `content` is empty.
    let mut units = content_blocks(value.get("content"), "/content");
    if units.is_empty() {
        units = content_blocks(value.get("rawContent"), "/rawContent");
    }
    if units.is_empty() {
        return WorkbuddyRecordOutcome::Empty;
    }
    WorkbuddyRecordOutcome::Units(
        units
            .into_iter()
            .map(|(pointer, _kind, text)| WorkbuddyUnit {
                pointer,
                text,
                role: ROLE_ASSISTANT,
                kind: UNIT_KIND_REASONING,
            })
            .collect(),
    )
}

fn function_call_units(value: &Value) -> WorkbuddyRecordOutcome {
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let arguments = value.get("arguments");
    let arguments_text = match arguments {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                // The field is a JSON-encoded string in every observed record;
                // normalise it so the indexed text matches the other providers
                // (and fall back to the raw text when it is not valid JSON).
                serde_json::from_str::<Value>(trimmed)
                    .map(|parsed| compact_json(&parsed))
                    .unwrap_or_else(|_| trimmed.to_string())
            }
        }
        Some(Value::Null) | None => String::new(),
        Some(other) => compact_json(other),
    };
    let text = match (name.is_empty(), arguments_text.is_empty()) {
        (true, true) => return WorkbuddyRecordOutcome::Empty,
        (true, false) => arguments_text,
        (false, true) => name.to_string(),
        (false, false) => format!("{name}\n{arguments_text}"),
    };
    let pointer = if arguments.is_some() {
        "/arguments"
    } else {
        "/name"
    };
    WorkbuddyRecordOutcome::Units(vec![WorkbuddyUnit {
        pointer: pointer.to_string(),
        text,
        role: ROLE_ASSISTANT,
        kind: UNIT_KIND_TOOL_INPUT,
    }])
}

fn output_text(output: Option<&Value>) -> Vec<TextBlock> {
    let Some(output) = output else {
        return Vec::new();
    };
    match output {
        Value::String(text) => {
            if text.trim().is_empty() {
                Vec::new()
            } else {
                vec![TextBlock {
                    pointer: "/output".to_string(),
                    text: text.clone(),
                }]
            }
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                if text.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![TextBlock {
                        pointer: "/output/text".to_string(),
                        text: text.to_string(),
                    }]
                }
            } else {
                Vec::new()
            }
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let (pointer, text) = match item {
                    Value::String(text) => (format!("/output/{index}"), text.as_str()),
                    _ => {
                        let text = item.get("text").and_then(Value::as_str)?;
                        (format!("/output/{index}/text"), text)
                    }
                };
                if text.trim().is_empty() {
                    return None;
                }
                Some(TextBlock {
                    pointer,
                    text: text.to_string(),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn function_call_result_units(value: &Value) -> WorkbuddyRecordOutcome {
    let mut blocks = output_text(value.get("output"));
    if blocks.is_empty() {
        // Some renderers only fill the display payload, never `output`. Prefer
        // the rendered string, then the raw content string; a non-string
        // wrapper must not hide a usable content field.
        let rendered = value
            .get("providerData")
            .and_then(|data| data.get("toolResult"))
            .and_then(|result| {
                result
                    .get("renderer")
                    .and_then(|renderer| renderer.get("value"))
                    .and_then(Value::as_str)
                    .map(|text| ("/providerData/toolResult/renderer/value", text))
                    .or_else(|| {
                        result
                            .get("content")
                            .and_then(Value::as_str)
                            .map(|text| ("/providerData/toolResult/content", text))
                    })
            })
            .filter(|(_, text)| !text.trim().is_empty());
        if let Some((pointer, text)) = rendered {
            blocks.push(TextBlock {
                pointer: pointer.to_string(),
                text: text.to_string(),
            });
        }
    }
    if blocks.is_empty() {
        return WorkbuddyRecordOutcome::Empty;
    }
    WorkbuddyRecordOutcome::Units(
        blocks
            .into_iter()
            .map(|block| WorkbuddyUnit {
                pointer: block.pointer,
                text: block.text,
                role: ROLE_TOOL,
                kind: UNIT_KIND_TOOL_OUTPUT,
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// File enumeration
// ---------------------------------------------------------------------------

/// The only carrier layouts WorkBuddy may index or read:
/// `<project>/<session>.jsonl` and
/// `<project>/<session>/subagents/agent-*.jsonl`.
fn rel_parts(rel_path: &str) -> Option<Vec<String>> {
    let normalized = rel_path.replace('\\', "/");
    let parts: Vec<String> = normalized.split('/').map(str::to_string).collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || part == "." || part == ".." || part.contains(':'))
    {
        return None;
    }
    match parts.as_slice() {
        [project, file] if !project.is_empty() && is_transcript_name(file) => Some(parts),
        [project, session, worker, file]
            if !project.is_empty()
                && !session.is_empty()
                && worker == WORKBUDDY_WORKER_DIR
                && is_worker_name(file) =>
        {
            Some(parts)
        }
        _ => None,
    }
}

/// Worker transcripts are named `agent-*.jsonl`; any other file under
/// `subagents/` is not a WorkBuddy carrier.
pub fn is_worker_name(name: &str) -> bool {
    name.starts_with("agent-") && is_transcript_name(name)
}

fn data_root(root: &Path) -> PathBuf {
    // The WorkBuddy home (`~/.workbuddy`) contains the transcript tree under
    // `projects/`; an explicit projects root is also accepted.
    if root.file_name().and_then(|name| name.to_str()) == Some(".workbuddy")
        && root.join("projects").is_dir()
    {
        root.join("projects")
    } else {
        root.to_path_buf()
    }
}

fn check_components(
    root: &Path,
    parts: &[String],
) -> Result<(PathBuf, crate::recall::port::reader::PathIdentity), String> {
    let base = data_root(root);
    let mut path = base.to_path_buf();
    let mut identity = crate::recall::port::reader::PathIdentity { dev: 0, ino: 0 };
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("carrier path cannot be inspected: {error}"))?;
        if crate::recall::port::reader::is_link_or_reparse(&meta) {
            return Err("carrier path contains a symlink or reparse point".to_string());
        }
        let last = index + 1 == parts.len();
        if last {
            if !meta.is_file() {
                return Err("carrier path is not a regular file".to_string());
            }
            identity = crate::recall::port::reader::metadata_identity(&meta);
        } else if !meta.is_dir() {
            return Err("carrier path component is not a directory".to_string());
        }
    }
    if !crate::recall::port::reader::path_within_root(&base, &path) {
        return Err("carrier path resolves outside the configured root".to_string());
    }
    Ok((path, identity))
}

/// Validate one carrier relative path against the WorkBuddy layout and the
/// configured root. Enumeration, indexing and readback share this rule.
pub fn verify_carrier_path(root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let parts =
        rel_parts(rel_path).ok_or_else(|| "unsupported WorkBuddy carrier path".to_string())?;
    check_components(root, &parts).map(|(path, _)| path)
}

/// Validate and open one carrier, then prove the opened handle still belongs to
/// the validated file (Windows: final handle path; Unix: dev+inode).
pub fn open_carrier(root: &Path, rel_path: &str) -> Result<(File, PathBuf), String> {
    open_carrier_inner(root, rel_path, None)
}

fn open_carrier_inner(
    root: &Path,
    rel_path: &str,
    expected_override: Option<crate::recall::port::reader::PathIdentity>,
) -> Result<(File, PathBuf), String> {
    let base = data_root(root);
    let parts =
        rel_parts(rel_path).ok_or_else(|| "unsupported WorkBuddy carrier path".to_string())?;
    let (path, validated_identity) = check_components(root, &parts)?;
    let expected = expected_override.unwrap_or(validated_identity);
    let file = File::open(&path).map_err(|error| format!("carrier cannot be opened: {error}"))?;
    #[cfg(windows)]
    {
        let opened = crate::recall::port::reader::final_path_of_open_file(&file)
            .map_err(|error| format!("opened carrier path cannot be resolved: {error}"))?;
        if !crate::recall::port::reader::path_within_root(&base, &opened) {
            return Err("opened carrier escapes the configured root".to_string());
        }
    }
    #[cfg(not(windows))]
    {
        if !crate::recall::port::reader::path_within_root(&base, &path) {
            return Err("opened carrier escapes the configured root".to_string());
        }
    }
    let opened = crate::recall::port::reader::metadata_identity(
        &file
            .metadata()
            .map_err(|error| format!("opened carrier metadata cannot be read: {error}"))?,
    );
    if opened != expected {
        return Err("opened carrier identity changed after validation".to_string());
    }
    Ok((file, path))
}

/// The record `sessionId` a directed `session_id` lookup uses. Reads only a
/// few short records, so a renamed carrier whose path no longer contains the id
/// is still found. Falls back to the file stem when no record carries one.
pub fn session_id_hint(root: &Path, rel_path: &str) -> Option<String> {
    let (file, _path) = open_carrier(root, rel_path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut buffer: Vec<u8> = Vec::new();
    for _ in 0..8 {
        buffer.clear();
        let line = read_line_bounded(&mut reader, &mut buffer, 64 * 1024, true).ok()?;
        let (terminated, too_long) = match line {
            BoundedLine::Eof => break,
            BoundedLine::Line {
                terminated,
                too_long,
                ..
            } => (terminated, too_long),
        };
        if too_long {
            continue;
        }
        if !terminated {
            break;
        }
        while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
            buffer.pop();
        }
        if buffer.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&buffer) else {
            continue;
        };
        if let Some(session_id) = record_meta(&value).session_id {
            return Some(session_id);
        }
    }
    None
}

/// Every transcript under `root`, as `(rel_path, absolute path)` pairs with
/// forward-slash relative paths. Subagent transcripts are included; callers
/// decide whether to use them. Every candidate is checked with the same
/// carrier rule readback uses; links/reparse points never cross the root.
pub fn transcript_files(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let base = data_root(root);
    let entries = std::fs::read_dir(&base)
        .map_err(|error| format!("workbuddy root cannot be enumerated: {error}"))?;
    let mut projects: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("workbuddy root cannot be enumerated: {error}"))?;
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_dir() {
            continue;
        }
        projects.push(entry.path());
    }
    projects.sort();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for project in projects {
        let project_name = match project.file_name().and_then(|name| name.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };
        let Ok(entries) = std::fs::read_dir(&project) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if crate::recall::port::reader::is_link_or_reparse(&meta) {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if meta.is_file() {
                if !is_transcript_name(&name) {
                    continue;
                }
                let rel = format!("{project_name}/{name}");
                if let Ok(path) = verify_carrier_path(root, &rel) {
                    files.push((rel, path));
                }
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            // `<project>/<session>/subagents/agent-*.jsonl`
            let subagents = path.join(WORKBUDDY_WORKER_DIR);
            let Ok(sub_meta) = std::fs::symlink_metadata(&subagents) else {
                continue;
            };
            if crate::recall::port::reader::is_link_or_reparse(&sub_meta) || !sub_meta.is_dir() {
                continue;
            }
            let Ok(sub_entries) = std::fs::read_dir(&subagents) else {
                continue;
            };
            for sub in sub_entries.flatten() {
                let Ok(sub_meta) = std::fs::symlink_metadata(sub.path()) else {
                    continue;
                };
                if crate::recall::port::reader::is_link_or_reparse(&sub_meta) || !sub_meta.is_file()
                {
                    continue;
                }
                let sub_name = sub.file_name().to_string_lossy().to_string();
                if !is_worker_name(&sub_name) {
                    continue;
                }
                let rel = format!("{project_name}/{name}/{WORKBUDDY_WORKER_DIR}/{sub_name}");
                if let Ok(path) = verify_carrier_path(root, &rel) {
                    files.push((rel, path));
                }
            }
        }
    }
    files.retain(|(rel, _)| !rel.contains("//"));
    files.sort();
    Ok(files)
}

pub(crate) fn is_transcript_name(name: &str) -> bool {
    name.ends_with(".jsonl") && name != "journal.jsonl"
}

/// Session id from a transcript path: always the file stem. A subagent
/// transcript is named `agent-*.jsonl`; its record `sessionId` (the worker id)
/// wins when present, and the stem is only the fallback so a record without one
/// can never be attributed to the parent session.
pub fn infer_session_id(rel_path: &str) -> Option<String> {
    let parts: Vec<&str> = rel_path.split(['/', '\\']).collect();
    let file = parts.last()?;
    Some(file.strip_suffix(".jsonl").unwrap_or(file).to_string())
}

/// True when this transcript is a subagent (worker) transcript. The
/// `subagents` component must sit immediately before the file name, so a
/// project directory literally named `subagents` is still interactive.
pub fn is_subagent_path(rel_path: &str) -> bool {
    let parts: Vec<&str> = rel_path.split(['/', '\\']).collect();
    parts.len() >= 4 && parts[parts.len() - 2] == WORKBUDDY_WORKER_DIR
}

// ---------------------------------------------------------------------------
// Lexical search (same capability as the other live sources)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Bytes,
    Time,
}

pub fn search_at(
    source: &SourceConfig,
    terms: &[String],
    budget: &Budget,
    snippet_bytes: usize,
    session_filter: Option<&str>,
    read_root: &Path,
) -> SourceOutcome {
    search_rows(
        source,
        terms,
        budget,
        snippet_bytes,
        session_filter,
        read_root,
        false,
    )
}

pub(crate) fn search_rows(
    source: &SourceConfig,
    terms: &[String],
    budget: &Budget,
    snippet_bytes: usize,
    session_filter: Option<&str>,
    read_root: &Path,
    exact: bool,
) -> SourceOutcome {
    let started = Instant::now();
    let files = match transcript_files(read_root) {
        Ok(files) => files,
        Err(message) => {
            return SourceOutcome {
                source_id: source.source_id.clone(),
                status: status::UNAVAILABLE,
                code: Some(codes::SOURCE_ROOT_INVALID),
                detail: Some(json!({ "reason": "root_unreadable" })),
                hits: Vec::new(),
                warnings: Vec::new(),
                error_message: Some(message),
                side_effects: Vec::new(),
                violations: Vec::new(),
            }
        }
    };
    // Worker transcripts are never returned by the lexical path.
    let files: Vec<(String, PathBuf)> = files
        .into_iter()
        .filter(|(rel, _)| {
            !is_subagent_path(rel)
                && (exact
                    || session_filter.is_none_or(|id| {
                        session_id_hint(read_root, rel)
                            .or_else(|| infer_session_id(rel))
                            .as_deref()
                            == Some(id)
                    }))
        })
        .collect();
    let total_sessions = files.len() as u64;
    let mut scanned_sessions = 0u64;
    let mut health = Health::default();
    let mut hits: Vec<SourceHit> = Vec::new();
    let mut ignored_types: BTreeMap<String, u64> = BTreeMap::new();
    let mut unresolved = 0u64;
    let mut stop: Option<StopReason> = None;
    let mut buffer: Vec<u8> = Vec::new();

    'files: for (rel_path, _path) in &files {
        if health.bytes >= budget.max_bytes_per_source {
            stop = Some(StopReason::Bytes);
            break;
        }
        if started.elapsed().as_millis() as u64 >= budget.max_elapsed_ms_per_source {
            stop = Some(StopReason::Time);
            break;
        }
        let Ok((file, _path)) = open_carrier(read_root, rel_path) else {
            health.error();
            continue;
        };
        let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
        scanned_sessions += 1;
        let mut line_index: u64 = 0;
        let mut carrier_bytes: u64 = 0;
        loop {
            if health.bytes >= budget.max_bytes_per_source {
                stop = Some(StopReason::Bytes);
                break 'files;
            }
            if started.elapsed().as_millis() as u64 >= budget.max_elapsed_ms_per_source {
                stop = Some(StopReason::Time);
                break 'files;
            }
            let remaining = WORKBUDDY_SCAN_LIMIT_BYTES.saturating_sub(carrier_bytes);
            let line_limit = budget.max_bytes_per_source.min(remaining);
            buffer.clear();
            let line = match read_line_bounded(&mut reader, &mut buffer, line_limit, true) {
                Ok(line) => line,
                Err(_) => {
                    health.error();
                    break;
                }
            };
            let (consumed, terminated, too_long) = match line {
                BoundedLine::Eof => break,
                BoundedLine::Line {
                    consumed,
                    terminated,
                    too_long,
                } => (consumed, terminated, too_long),
            };
            carrier_bytes = carrier_bytes.saturating_add(consumed);
            health.consume(consumed);
            if too_long {
                health.note_oversize();
                line_index += 1;
                if !terminated {
                    break;
                }
                continue;
            }
            if carrier_bytes > WORKBUDDY_SCAN_LIMIT_BYTES {
                health.skip_without_bytes();
                break;
            }
            while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
                buffer.pop();
            }
            if buffer.is_empty() {
                line_index += 1;
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(&buffer) else {
                if !terminated {
                    break;
                }
                health.skip(0);
                line_index += 1;
                continue;
            };
            if !terminated {
                // Half-written final line of a live append: not a record.
                break;
            }
            let line_start = carrier_bytes.saturating_sub(consumed);
            match project_record(&value) {
                WorkbuddyRecordOutcome::Units(units) => {
                    let row_sha256 = sha256_hex(&buffer);
                    let meta = record_meta(&value);
                    let line_time = meta.timestamp_ms.unwrap_or(0);
                    let session_id = meta
                        .session_id
                        .clone()
                        .or_else(|| infer_session_id(rel_path))
                        .unwrap_or_else(|| rel_path.clone());
                    // A transcript may contain several session IDs. Match the index per row.
                    if session_filter.is_some_and(|id| id != session_id) {
                        line_index += 1;
                        continue;
                    }
                    for unit in units {
                        let Some(found) = lexical_match(&fold_ascii(&unit.text), terms) else {
                            continue;
                        };
                        let text_bytes = unit.text.as_bytes();
                        let (display, truncated) = snippet(
                            &unit.text,
                            found.first_byte,
                            found.first_term_len,
                            snippet_bytes,
                        );
                        let reference = HitRef {
                            source_id: source.source_id.clone(),
                            source_kind: crate::recall::contract::SOURCE_KIND_WORKBUDDY.to_string(),
                            root_sha256: root_sha256(&source.root),
                            rel_path: rel_path.clone(),
                            schema_gen: SCHEMA_WORKBUDDY_JSONL_V1.to_string(),
                            locator: Locator::workbuddy(
                                &session_id,
                                meta.uuid.as_deref(),
                                line_index,
                                &unit.pointer,
                                line_start,
                                consumed,
                            ),
                            fingerprint: Fingerprint {
                                range_sha256: sha256_hex(text_bytes),
                                file_sha256: None,
                                row_sha256: Some(row_sha256.clone()),
                            },
                            text_range: TextRange::from_span(text_bytes, 0, text_bytes.len()),
                        };
                        let hit = SourceHit {
                            hit: reference,
                            title: session_id.clone(),
                            snippet: display,
                            snippet_truncated: truncated,
                            score: None,
                            score_kind: SCORE_KIND_NONE,
                            rank_basis: crate::recall::contract::RANK_BASIS_LEXICAL_WINDOW,
                            distinct_terms: found.distinct_terms,
                            first_byte: found.first_byte,
                            sort_time: if line_time != 0 {
                                line_time
                            } else {
                                line_index as i64
                            },
                            sort_id: format!("{}:{:020}", session_id, line_index),
                            related: Vec::new(),
                            exact: None,
                            scan_meta: Some(ScanMeta {
                                role: unit.role,
                                kind: unit.kind,
                                session_kind: crate::recall::fulltext::workbuddy_session_kind(
                                    rel_path,
                                ),
                            }),
                        };
                        hits.push(hit);
                    }
                }
                WorkbuddyRecordOutcome::Empty => {}
                WorkbuddyRecordOutcome::Ignored { type_literal } => {
                    if !type_literal.is_empty() {
                        *ignored_types.entry(type_literal).or_insert(0) += 1;
                    }
                }
                WorkbuddyRecordOutcome::Unresolved { .. } => unresolved += 1,
            }
            line_index += 1;
        }
    }

    rank_hits(&mut hits);
    let mut detail = Map::new();
    let mut coverage = json!({
        "scanned_sessions": scanned_sessions,
        "total_sessions": total_sessions,
    });
    if let Some(id) = session_filter {
        coverage["session_filter"] = json!(id);
    }
    detail.insert("coverage".into(), coverage);
    if !ignored_types.is_empty() {
        let map: Map<String, Value> = ignored_types
            .iter()
            .map(|(key, count)| (key.clone(), json!(count)))
            .collect();
        detail.insert("ignored_types".into(), Value::Object(map));
    }
    if unresolved > 0 {
        detail.insert("CONTENT_UNRESOLVED".into(), json!(unresolved));
    }
    if let Some(reason) = stop {
        let mut budget_detail = Map::new();
        match reason {
            StopReason::Bytes => {
                budget_detail.insert("reason".into(), json!(codes::BUDGET_BYTES));
                budget_detail.insert("consumed_bytes".into(), json!(health.bytes));
            }
            StopReason::Time => {
                budget_detail.insert("reason".into(), json!(codes::BUDGET_TIME));
                budget_detail.insert(
                    "elapsed_ms".into(),
                    json!(started.elapsed().as_millis() as u64),
                );
            }
        }
        detail.insert("budget".into(), Value::Object(budget_detail));
    }

    let content_loss = health.skipped > 0 || health.errors > 0 || unresolved > 0;
    let (status_value, code, message) = if content_loss {
        (
            status::PARTIAL,
            Some(if health.skipped > 0 || health.errors > 0 {
                codes::RECORD_SKIPPED
            } else {
                codes::CONTENT_UNRESOLVED
            }),
            Some(format!(
                "scan lost records (skipped={}, errors={}, unresolved={})",
                health.skipped, health.errors, unresolved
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

/// Search reading from `read_root` (configured root or a snapshot copy).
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(windows)]
    fn make_dir_link(link: &Path, target: &Path) -> bool {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.map(|status| status.success()).unwrap_or(false) {
            return true;
        }
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }

    #[cfg(unix)]
    fn make_dir_link(link: &Path, target: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn remove_dir_link(link: &Path) {
        let _ = std::fs::remove_dir(link);
    }

    #[cfg(unix)]
    fn remove_dir_link(link: &Path) {
        let _ = std::fs::remove_file(link);
    }

    struct DirLink(PathBuf);

    impl Drop for DirLink {
        fn drop(&mut self) {
            remove_dir_link(&self.0);
        }
    }

    fn units(value: Value) -> Vec<(String, String, &'static str, &'static str)> {
        match project_record(&value) {
            WorkbuddyRecordOutcome::Units(units) => units
                .into_iter()
                .map(|unit| (unit.pointer, unit.text, unit.role, unit.kind))
                .collect(),
            other => panic!("expected units, got {other:?}"),
        }
    }

    #[test]
    fn user_and_assistant_messages_project_text_blocks() {
        let user = json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "装回 Python 3.13"}]
        });
        assert_eq!(
            units(user),
            [(
                "/content/0".to_string(),
                "装回 Python 3.13".to_string(),
                ROLE_USER,
                UNIT_KIND_TEXT
            )]
        );

        let assistant = json!({
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "output_text", "text": "先看这个缺口"},
                {"type": "image", "source": {"type": "base64"}}
            ]
        });
        assert_eq!(
            units(assistant),
            [(
                "/content/0".to_string(),
                "先看这个缺口".to_string(),
                ROLE_ASSISTANT,
                UNIT_KIND_TEXT
            )]
        );
    }

    #[test]
    fn reasoning_prefers_content_but_falls_back_to_raw_content() {
        let raw = json!({
            "type": "reasoning",
            "content": [],
            "rawContent": [{"type": "reasoning_text", "text": "先确认磁盘状态"}]
        });
        assert_eq!(
            units(raw),
            [(
                "/rawContent/0".to_string(),
                "先确认磁盘状态".to_string(),
                ROLE_ASSISTANT,
                UNIT_KIND_REASONING
            )]
        );
    }

    #[test]
    fn function_call_and_result_are_separate_channels() {
        let call = json!({
            "type": "function_call",
            "name": "Bash",
            "arguments": "{\"command\":\"python -V\"}"
        });
        assert_eq!(
            units(call),
            [(
                "/arguments".to_string(),
                "Bash\n{\"command\":\"python -V\"}".to_string(),
                ROLE_ASSISTANT,
                UNIT_KIND_TOOL_INPUT
            )]
        );

        let result = json!({
            "type": "function_call_result",
            "name": "Bash",
            "output": {"type": "text", "text": "Python 3.13.17"}
        });
        assert_eq!(
            units(result),
            [(
                "/output/text".to_string(),
                "Python 3.13.17".to_string(),
                ROLE_TOOL,
                UNIT_KIND_TOOL_OUTPUT
            )]
        );
    }

    #[test]
    fn output_blocks_and_renderer_fallback_keep_exact_pointers() {
        let array = json!({
            "type": "function_call_result",
            "output": [
                {"type": "input_text", "text": "first block"},
                "second block"
            ]
        });
        assert_eq!(
            units(array),
            [
                (
                    "/output/0/text".to_string(),
                    "first block".to_string(),
                    ROLE_TOOL,
                    UNIT_KIND_TOOL_OUTPUT
                ),
                (
                    "/output/1".to_string(),
                    "second block".to_string(),
                    ROLE_TOOL,
                    UNIT_KIND_TOOL_OUTPUT
                ),
            ]
        );

        let rendered = json!({
            "type": "function_call_result",
            "output": null,
            "providerData": {
                "toolResult": {"renderer": {"type": "text", "value": "rendered payload"}}
            }
        });
        assert_eq!(
            units(rendered),
            [(
                "/providerData/toolResult/renderer/value".to_string(),
                "rendered payload".to_string(),
                ROLE_TOOL,
                UNIT_KIND_TOOL_OUTPUT
            )]
        );
    }

    #[test]
    fn bookkeeping_records_are_ignored_by_type() {
        assert_eq!(
            project_record(&json!({"type": "file-history-snapshot"})),
            WorkbuddyRecordOutcome::Ignored {
                type_literal: "file-history-snapshot".to_string()
            }
        );
        assert_eq!(
            project_record(&json!({"type": "session-meta"})),
            WorkbuddyRecordOutcome::Ignored {
                type_literal: "session-meta".to_string()
            }
        );
        assert_eq!(
            project_record(&json!({"type": "message", "role": "user", "content": []})),
            WorkbuddyRecordOutcome::Empty
        );
    }

    #[test]
    fn path_classification_requires_subagents_immediately_before_the_file() {
        assert_eq!(
            infer_session_id("proj/session/subagents/agent-abc.jsonl").as_deref(),
            Some("agent-abc")
        );
        assert!(is_subagent_path("proj/session/subagents/agent-abc.jsonl"));
        // A project directory named `subagents` is not a worker tree.
        assert!(!is_subagent_path("subagents/session.jsonl"));
        assert_eq!(
            infer_session_id("subagents/session.jsonl").as_deref(),
            Some("session")
        );
    }

    #[test]
    fn session_id_hint_rejects_a_root_outside_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        let outside_project = outside.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside_project).unwrap();
        let mut temp = tempfile::NamedTempFile::new_in(&outside_project).unwrap();
        use std::io::Write;
        temp.write_all(b"{\"sessionId\":\"outside\"}\n").unwrap();
        temp.persist(outside_project.join("session.jsonl")).unwrap();
        let link = root.join("proj");
        if !make_dir_link(&link, &outside_project) {
            panic!("could not create the root-outside link");
        }
        let _guard = DirLink(link);
        assert!(session_id_hint(&root, "proj/session.jsonl").is_none());
    }

    #[test]
    fn open_rejects_a_validation_identity_mismatch() {
        use crate::recall::port::reader::PathIdentity;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let mut temp = tempfile::NamedTempFile::new_in(&project).unwrap();
        use std::io::Write;
        temp.write_all(b"{}\n").unwrap();
        let file = project.join("session.jsonl");
        temp.persist(&file).unwrap();
        let parts = rel_parts("proj/session.jsonl").unwrap();
        let (_, identity) = check_components(&root, &parts).unwrap();
        let fake = PathIdentity {
            dev: identity.dev.wrapping_add(1),
            ino: identity.ino.wrapping_add(1),
        };
        let error = open_carrier_inner(&root, "proj/session.jsonl", Some(fake))
            .expect_err("identity mismatch must fail");
        assert!(error.contains("identity"), "{error}");
    }

    #[test]
    fn session_title_reads_ai_title_and_session_meta() {
        assert_eq!(
            session_title(&json!({"type": "ai-title", "aiTitle": "修 Python"})),
            Some("修 Python".to_string())
        );
        assert_eq!(
            session_title(&json!({
                "type": "session-meta",
                "meta": {"codebuddy.ai/sessionTitle": [{"aiTitle": "嵌套标题"}]}
            })),
            Some("嵌套标题".to_string())
        );
    }
}
