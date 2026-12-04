//! Session-level export and restore (P1).
//!
//! Export reads one session from the live OpenCode database inside a single
//! read transaction, or reconstructs it from the AM index. Restore writes a
//! **copy** of the database; a configured live source database (or an alias of
//! it) is always refused.

use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::fulltext::{index_path, sanitize_source_id};
use crate::recall::hash::sha256_hex;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

pub const EXPORT_SCHEMA: &str = "agent-memory/session-export@1";
pub const DEFAULT_MAX_PART_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub mode: ExportMode,
    pub format: ExportFormat,
    pub out: Option<PathBuf>,
    pub stream: bool,
    pub raw_parts: bool,
    pub max_part_bytes: u64,
    pub include_blobs: bool,
    pub allow_lossy_import: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    Auto,
    Live,
    Index,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Am,
    OpencodeJson,
}

impl ExportFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "am" => Some(ExportFormat::Am),
            "opencode-json" => Some(ExportFormat::OpencodeJson),
            _ => None,
        }
    }
}

impl ExportMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(ExportMode::Auto),
            "live" => Some(ExportMode::Live),
            "index" => Some(ExportMode::Index),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct ExportError {
    pub code: &'static str,
    pub message: String,
}

impl ExportError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        ExportError {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Debug, serde::Serialize)]
pub struct ExportReport {
    pub ok: bool,
    pub mode: String,
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub messages: u64,
    pub parts: u64,
    pub complete: bool,
    pub truncated_parts: u64,
    pub missing: Vec<String>,
    pub index_state: String,
}

#[derive(Debug, serde::Serialize)]
pub struct RestoreReport {
    pub ok: bool,
    pub target: String,
    pub session_id: String,
    pub messages: u64,
    pub parts: u64,
    pub byte_exact: bool,
    pub verified: bool,
    pub missing: Vec<String>,
    pub index_state: String,
}

/// The four index states the switch gate recognizes.
pub fn index_state(conn: &Connection, expected_projector: &str) -> &'static str {
    crate::recall::fulltext::index_state(conn, expected_projector)
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let Ok(mut statement) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

/// Distinguish "table does not exist" from "schema probe failed". A failed
/// probe is unknown, never "no sidecar"; callers must degrade completeness.
fn probe_table_columns(conn: &Connection, table: &str) -> Result<Option<Vec<String>>, ExportError> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|error| ExportError::new("PROBE_FAILED", error.to_string()))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| ExportError::new("PROBE_FAILED", error.to_string()))?;
    let columns: Vec<String> = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| ExportError::new("PROBE_FAILED", error.to_string()))?;
    Ok(if columns.is_empty() {
        None
    } else {
        Some(columns)
    })
}

fn open_read(path: &Path) -> Result<Connection, ExportError> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags)
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))
}

fn source_db(source: &SourceConfig) -> PathBuf {
    match source.db.as_deref() {
        Some(value) => PathBuf::from(value),
        None => Path::new(&source.root).join("opencode.db"),
    }
}

fn parse_model(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::String(text) => json!({"providerID": "unknown", "id": text}),
        Value::Object(_) => value.clone(),
        other => json!({"providerID": "unknown", "id": other.to_string()}),
    }
}

fn part_payload(
    data: &Value,
    raw: Option<&str>,
    max_bytes: u64,
    raw_parts: bool,
) -> (Value, bool, Vec<String>) {
    let canonical = data.to_string();
    let digest_source = raw.unwrap_or(&canonical);
    let mut missing = Vec::new();
    let mut truncated = false;
    let mut data_value = data.clone();
    if digest_source.len() as u64 > max_bytes {
        truncated = true;
        data_value = Value::Null;
        missing.push("part_body_exceeded".to_string());
    }
    let mut out = Map::new();
    out.insert(
        "data_sha256".into(),
        json!(sha256_hex(digest_source.as_bytes())),
    );
    out.insert("data".into(), data_value);
    if raw_parts {
        if let Some(raw) = raw {
            if !truncated {
                out.insert("data_raw".into(), json!(raw));
            }
        }
    }
    if truncated {
        out.insert("truncated".into(), json!(true));
    }
    (Value::Object(out), truncated, missing)
}

fn session_info(conn: &Connection, session_id: &str) -> Result<Value, ExportError> {
    let columns = table_columns(conn, "session_v2");
    let select = |name: &str| -> String {
        if columns.iter().any(|column| column == name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let sql = format!(
        "SELECT id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM session_v2 WHERE id = ?1",
        select("project_id"),
        select("workspace_id"),
        select("parent_id"),
        select("slug"),
        select("version"),
        select("title"),
        select("directory"),
        select("agent"),
        select("model"),
        select("time_created"),
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let row = statement
        .query_row([session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9).unwrap_or(None),
                row.get::<_, Option<i64>>(10)?,
            ))
        })
        .optional()
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let Some((
        id,
        project_id,
        workspace_id,
        parent_id,
        slug,
        version,
        title,
        directory,
        agent,
        model,
        created,
    )) = row
    else {
        return Err(ExportError::new(
            "NOT_FOUND",
            format!("session {session_id} does not exist"),
        ));
    };
    let model = model.map(Value::String).unwrap_or(Value::Null);
    Ok(json!({
        "id": id,
        "project_id": project_id,
        "workspace_id": workspace_id,
        "parent_id": parent_id,
        "slug": slug,
        "version": version,
        "title": title,
        "directory": directory,
        "agent": agent,
        "model": model,
        "time": {"created": created, "updated": Value::Null},
        "cost": Value::Null,
        "tokens": Value::Null,
    }))
}

fn message_time(value: &Value, fallback_created: i64) -> Value {
    let time = value.get("time");
    let get = |name: &str| {
        time.and_then(|time| time.get(name))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let created = time
        .and_then(|time| time.get("created"))
        .and_then(Value::as_i64)
        .unwrap_or(fallback_created);
    json!({
        "created": created,
        "firstToken": get("firstToken"),
        "streamed": get("streamed"),
        "completed": get("completed"),
    })
}

/// OpenCode import requires four timestamp fields. Missing `created` is an
/// error unless the caller explicitly accepts lossy import; the derived fields
/// fall back to `created` and are listed in `time_inferred`.
fn message_time_import(
    value: &Value,
    fallback_created: i64,
    lossy: bool,
) -> Result<(Value, Vec<&'static str>), ExportError> {
    let time = value.get("time");
    let explicit_created = time
        .and_then(|time| time.get("created"))
        .and_then(Value::as_i64);
    let created = explicit_created.unwrap_or(fallback_created);
    if created <= 0 && !lossy {
        return Err(ExportError::new(
            "EXPORT_REQUIRED_FIELD_MISSING",
            "time.created is missing; pass --allow-lossy-import to substitute",
        ));
    }
    let mut inferred = Vec::new();
    let field = |name: &'static str, inferred: &mut Vec<&'static str>| {
        let value = time
            .and_then(|time| time.get(name))
            .and_then(Value::as_i64)
            .unwrap_or_else(|| {
                inferred.push(name);
                created
            });
        json!(value)
    };
    let first_token = field("firstToken", &mut inferred);
    let streamed = field("streamed", &mut inferred);
    let completed = field("completed", &mut inferred);
    Ok((
        json!({
            "created": created,
            "firstToken": first_token,
            "streamed": streamed,
            "completed": completed,
        }),
        inferred,
    ))
}

fn sidecar_parts(
    conn: &Connection,
    session_id: &str,
    message_id: &str,
    max_bytes: u64,
    raw_parts: bool,
) -> Result<(Vec<Value>, bool), ExportError> {
    match probe_table_columns(conn, "session_part") {
        Ok(Some(_)) => {}
        Ok(None) => return Ok((Vec::new(), false)),
        Err(_) => return Ok((Vec::new(), true)),
    }
    let sql = "SELECT ordinal, type, call_id, time_created, time_updated, data \
               FROM session_part WHERE message_id = ?1 AND session_id = ?2 \
               ORDER BY ordinal, type";
    let mut statement = conn
        .prepare(sql)
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let mut rows = statement
        .query([message_id, session_id])
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let mut out = Vec::new();
    let mut seen: std::collections::BTreeSet<(i64, String)> = std::collections::BTreeSet::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?
    {
        let ordinal: i64 = row.get(0).unwrap_or(0);
        let part_type: String = row.get(1).unwrap_or_default();
        if !seen.insert((ordinal, part_type.clone())) {
            return Err(ExportError::new(
                "DUPLICATE_PART_IDENTITY",
                format!("session_part identity ({ordinal}, {part_type}) appears twice"),
            ));
        }
        let call_id: Option<String> = row.get(2).ok().flatten();
        let time_created: Option<i64> = row.get(3).ok().flatten();
        let time_updated: Option<i64> = row.get(4).ok().flatten();
        let data: Option<String> = row.get(5).ok();
        let Some(raw) = data else {
            return Err(ExportError::new(
                "PART_DATA_MISSING",
                format!("session_part ({ordinal}, {part_type}) has no data"),
            ));
        };
        let parsed: Value = serde_json::from_str(&raw).map_err(|error| {
            ExportError::new(
                "INVALID_PART",
                format!("session_part ({ordinal}, {part_type}) is not JSON: {error}"),
            )
        })?;
        let (payload, truncated, missing) = part_payload(&parsed, Some(&raw), max_bytes, raw_parts);
        let mut part = Map::new();
        part.insert("ordinal".into(), json!(ordinal));
        part.insert("type".into(), json!(part_type));
        part.insert(
            "call_id".into(),
            call_id.map(Value::String).unwrap_or(Value::Null),
        );
        part.insert(
            "time".into(),
            json!({"created": time_created, "updated": time_updated}),
        );
        part.insert("carrier".into(), json!("session_part"));
        if let Value::Object(payload) = payload {
            for (key, value) in payload {
                part.insert(key, value);
            }
        }
        if truncated {
            part.insert("truncated".into(), json!(true));
        }
        if !missing.is_empty() {
            part.insert("missing".into(), json!(missing));
        }
        out.push(Value::Object(part));
    }
    Ok((out, false))
}

fn inline_parts(value: &Value, max_bytes: u64, raw_parts: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let items: Vec<(i64, Value)> = match value.get("content") {
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(index, item)| (index as i64, item.clone()))
            .collect(),
        _ => Vec::new(),
    };
    for (ordinal, item) in items {
        let part_type = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_string();
        let canonical = item.to_string();
        let (payload, truncated, missing) =
            part_payload(&item, Some(&canonical), max_bytes, raw_parts);
        let mut part = Map::new();
        part.insert("ordinal".into(), json!(ordinal));
        part.insert("type".into(), json!(part_type));
        part.insert("call_id".into(), factor_call_id(&item));
        part.insert("time".into(), Value::Null);
        part.insert("carrier".into(), json!("session_message"));
        if let Value::Object(payload) = payload {
            for (key, value) in payload {
                part.insert(key, value);
            }
        }
        if truncated {
            part.insert("truncated".into(), json!(true));
        }
        if !missing.is_empty() {
            part.insert("missing".into(), json!(missing));
        }
        out.push(Value::Object(part));
    }
    out
}

fn factor_call_id(item: &Value) -> Value {
    item.get("callID")
        .or_else(|| item.get("call_id"))
        .or_else(|| item.get("id"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Merge inline and side-table views by part identity. The sidecar is the
/// current carrier, so it wins when both carry the same `(ordinal, type)`;
/// inline-only parts are preserved instead of being dropped wholesale.
fn merge_parts(inline: Vec<Value>, sidecar: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let key = |part: &Value| {
        (
            part.get("ordinal").and_then(Value::as_i64).unwrap_or(-1),
            part.get("type")
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_string(),
        )
    };
    for part in inline {
        merged.push(part);
    }
    for part in sidecar {
        let identity = key(&part);
        if let Some(index) = merged.iter().position(|existing| key(existing) == identity) {
            merged[index] = part;
        } else {
            merged.push(part);
        }
    }
    merged.sort_by(|left, right| key(left).cmp(&key(right)));
    merged
}

/// One live message (all fields the AM contract carries).
fn live_message(
    conn: &Connection,
    session_id: &str,
    message_id: &str,
    message_type: &str,
    seq: i64,
    time_created: i64,
    raw: &str,
    options: &ExportOptions,
) -> Result<(Value, bool), ExportError> {
    let value: Value = serde_json::from_str(raw).map_err(|error| {
        ExportError::new(
            "INVALID_MESSAGE",
            format!("session_message {message_id} is not JSON: {error}"),
        )
    })?;
    let (sidecar, probe_failed) = sidecar_parts(
        conn,
        session_id,
        message_id,
        options.max_part_bytes,
        options.raw_parts,
    )?;
    let inline = inline_parts(&value, options.max_part_bytes, options.raw_parts);
    let parts = merge_parts(inline, sidecar);
    let text = match message_type {
        "user" | "system" | "synthetic" => value.get("text").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let mut message = Map::new();
    message.insert("id".into(), json!(message_id));
    message.insert("type".into(), json!(message_type));
    message.insert("seq".into(), json!(seq));
    message.insert("time".into(), message_time(&value, time_created));
    message.insert(
        "agent".into(),
        value.get("agent").cloned().unwrap_or(Value::Null),
    );
    message.insert(
        "model".into(),
        value.get("model").map(parse_model).unwrap_or(Value::Null),
    );
    message.insert("text".into(), text);
    message.insert("data_sha256".into(), json!(sha256_hex(raw.as_bytes())));
    message.insert("data".into(), value);
    if options.raw_parts {
        message.insert("data_raw".into(), json!(raw));
    }
    message.insert("parts".into(), Value::Array(parts));
    if probe_failed {
        message.insert("sidecar_probe_failed".into(), json!(true));
    }
    Ok((Value::Object(message), probe_failed))
}

fn write_separator(writer: &mut dyn Write, index: u64) -> std::io::Result<()> {
    if index > 0 {
        writer.write_all(b",")?;
    }
    Ok(())
}

fn count_message(
    message: &Value,
    parts: &mut u64,
    by_type: &mut Map<String, Value>,
    truncated: &mut u64,
) {
    if let Some(items) = message.get("parts").and_then(Value::as_array) {
        *parts += items.len() as u64;
        for part in items {
            if let Some(kind) = part.get("type").and_then(Value::as_str) {
                let entry = by_type.entry(kind.to_string()).or_insert_with(|| json!(0));
                *entry = json!(entry.as_u64().unwrap_or(0) + 1);
            }
            if part.get("truncated").and_then(Value::as_bool) == Some(true) {
                *truncated += 1;
            }
        }
    }
}

fn update_hash(hasher: &mut Sha256, value: &Value) {
    hasher.update(value.to_string().as_bytes());
    hasher.update(b"\n");
}

fn integrity(messages: u64, parts: u64, messages_sha256: String, parts_sha256: String) -> Value {
    json!({
        "complete": true,
        "message_count": messages,
        "part_count": parts,
        "messages_sha256": messages_sha256,
        "parts_sha256": parts_sha256,
    })
}

fn am_prefix(
    exported_at: &str,
    source: &SourceConfig,
    completeness: &Value,
    session: &Value,
) -> Value {
    json!({
        "schema": EXPORT_SCHEMA,
        "exported_at": exported_at,
        "source": {
            "source_id": source.source_id,
            "kind": source.kind.as_str(),
            "schema_gen": "sqlite-v2",
            "root_sha256": crate::recall::hash::root_sha256(&source.root),
            "snapshot": {"mode": "read-transaction", "opened_at": exported_at},
        },
        "completeness": completeness,
        "session": session,
    })
}

fn completeness_live(truncated: u64, raw: bool, byte_exact: bool, probe_failed: bool) -> Value {
    let exact = byte_exact && raw && truncated == 0 && !probe_failed;
    let level = if truncated > 0 {
        "truncated"
    } else if exact {
        "exact"
    } else {
        "semantic"
    };
    let mut missing: Vec<&str> = Vec::new();
    if truncated > 0 {
        missing.push("truncated_parts");
    }
    if !raw || !byte_exact {
        missing.push("part_data_raw");
    }
    if probe_failed {
        missing.push("sidecar_probe_failed");
    }
    json!({
        "mode": "live",
        "level": level,
        "byte_exact": exact,
        "missing": missing,
        "truncated_parts": truncated,
        "index_built_at": Value::Null,
        "notes": [],
    })
}

fn completeness_index(truncated: u64) -> Value {
    let level = if truncated > 0 { "truncated" } else { "lossy" };
    json!({
        "mode": "index",
        "level": level,
        "byte_exact": false,
        "missing": ["tool.state.metadata", "tool.state.status", "part.time", "non_conversation_parts"],
        "truncated_parts": truncated,
        "index_built_at": Value::Null,
        "notes": ["the index drops this session on the next build after the source deletes it; this export is only valid in that window"],
    })
}

/// Live export of one session. Runs inside one read transaction; messages are
/// streamed one at a time.
fn export_live(
    conn: &Connection,
    source: &SourceConfig,
    session_id: &str,
    options: &ExportOptions,
    exported_at: &str,
    writer: &mut dyn Write,
) -> Result<Value, ExportError> {
    conn.execute_batch("BEGIN")
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let session = session_info(conn, session_id)?;
    let mut statement = conn
        .prepare(
            "SELECT id, type, COALESCE(seq, 0), COALESCE(time_created, 0), data \
             FROM session_message WHERE session_id = ?1 ORDER BY seq, id",
        )
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let mut rows = statement
        .query([session_id])
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;

    if options.stream {
        let header = json!({
            "record": "header",
            "schema": EXPORT_SCHEMA,
            "exported_at": exported_at,
            "source": {"source_id": source.source_id, "kind": source.kind.as_str(), "schema_gen": "sqlite-v2"},
            "completeness": completeness_live(0, options.raw_parts, false, false),
            "session": session,
        });
        writeln!(writer, "{}", header)
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
    } else {
        let mut prefix = am_prefix(
            exported_at,
            source,
            &completeness_live(0, options.raw_parts, false, false),
            &session,
        );
        // Placeholder: the real completeness comes with the footer.
        prefix.as_object_mut().expect("object").remove("messages");
        writer
            .write_all(b"{\"schema\":")
            .and_then(|_| write!(writer, "{}", serde_json::to_string(&EXPORT_SCHEMA).unwrap()))
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
        for key in ["exported_at", "source", "session"] {
            writer
                .write_all(format!(",\"{key}\":").as_bytes())
                .and_then(|_| write!(writer, "{}", prefix[key]))
                .map_err(|error| ExportError::new("IO", error.to_string()))?;
        }
        writer
            .write_all(b",\"messages\":[")
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
    }

    let mut messages = 0u64;
    let mut parts = 0u64;
    let mut truncated = 0u64;
    let mut byte_exact = options.raw_parts;
    let mut messages_probe_failed = false;
    let mut by_type = Map::new();
    let mut message_hash = Sha256::new();
    let mut part_hash = Sha256::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?
    {
        let id: String = row.get(0).unwrap_or_default();
        let message_type: String = row.get(1).unwrap_or_default();
        let seq: i64 = row.get(2).unwrap_or(0);
        let time_created: i64 = row.get(3).unwrap_or(0);
        let data: Option<String> = row.get(4).ok();
        let Some(raw) = data else {
            return Err(ExportError::new(
                "MESSAGE_DATA_MISSING",
                format!("session_message {id} has no data"),
            ));
        };
        let (message, probe_failed) = live_message(
            conn,
            session_id,
            &id,
            &message_type,
            seq,
            time_created,
            &raw,
            options,
        )?;
        if probe_failed {
            byte_exact = false;
            messages_probe_failed = true;
        }
        count_message(&message, &mut parts, &mut by_type, &mut truncated);
        if options.raw_parts {
            if let Some(items) = message.get("parts").and_then(Value::as_array) {
                for part in items {
                    if part.get("data_raw").and_then(Value::as_str).is_none()
                        || part.get("carrier").and_then(Value::as_str) == Some("session_message")
                    {
                        byte_exact = false;
                    }
                }
            }
        } else {
            byte_exact = false;
        }
        update_hash(&mut message_hash, &message);
        if let Some(items) = message.get("parts").and_then(Value::as_array) {
            for part in items {
                update_hash(&mut part_hash, part);
            }
        }
        match (options.stream, options.format) {
            (true, _) => {
                writeln!(
                    writer,
                    "{}",
                    json!({"record": "message", "message": message})
                )
                .map_err(|error| ExportError::new("IO", error.to_string()))?;
            }
            (false, ExportFormat::Am) => {
                write_separator(writer, messages)
                    .and_then(|_| {
                        write!(writer, "{}", serde_json::to_string(&message).unwrap()).map(|_| ())
                    })
                    .map_err(|error| ExportError::new("IO", error.to_string()))?;
            }
            (false, ExportFormat::OpencodeJson) => {
                // Opencode JSON is built from the same messages after the loop;
                // this branch is handled by `export_opencode_json`.
                unreachable!("handled by export_opencode_json")
            }
        }
        messages += 1;
    }
    drop(rows);
    drop(statement);
    conn.execute_batch("COMMIT")
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;

    let counts = json!({
        "messages": messages,
        "parts": parts,
        "by_type": by_type,
    });
    let integrity = integrity(messages, parts, hex(&message_hash), hex(&part_hash));
    if options.stream {
        writeln!(
            writer,
            "{}",
            json!({"record": "footer", "complete": true, "counts": counts, "integrity": integrity,
                   "completeness": completeness_live(truncated, options.raw_parts, byte_exact, messages_probe_failed)})
        )
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    } else {
        writer
            .write_all(b"],")
            .and_then(|_| {
                write!(
                    writer,
                    "\"counts\":{},\"integrity\":{},\"completeness\":{}",
                    counts,
                    integrity,
                    completeness_live(
                        truncated,
                        options.raw_parts,
                        byte_exact,
                        messages_probe_failed
                    )
                )
                .map(|_| ())
            })
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
        writer
            .write_all(b"}")
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
    }
    Ok(json!({
        "messages": messages,
        "parts": parts,
        "complete": true,
        "truncated_parts": truncated,
        "missing": [],
    }))
}

/// `opencode session export`-shaped output from the live database.
fn export_opencode_json(
    conn: &Connection,
    session_id: &str,
    options: &ExportOptions,
    writer: &mut dyn Write,
) -> Result<Value, ExportError> {
    conn.execute_batch("BEGIN")
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let session = session_info(conn, session_id)?;
    let model = session.get("model").cloned().unwrap_or(Value::Null);
    let agent = session.get("agent").cloned().unwrap_or(Value::Null);
    if (agent.is_null() || model.is_null()) && !options.allow_lossy_import {
        return Err(ExportError::new(
            "EXPORT_REQUIRED_FIELD_MISSING",
            "assistant messages require agent/model; pass --allow-lossy-import to substitute unknown",
        ));
    }
    let info = json!({
        "id": session["id"],
        "projectID": session["project_id"],
        "agent": if agent.is_null() { json!("unknown") } else { agent },
        "model": if model.is_null() { json!({"providerID":"unknown","id":"unknown"}) } else { model },
        "title": session["title"],
        "time": session["time"],
        "location": session["directory"],
    });
    writer
        .write_all(format!("{{\"info\":{},\"messages\":[", info).as_bytes())
        .map_err(|error| ExportError::new("IO", error.to_string()))?;

    let mut statement = conn
        .prepare(
            "SELECT id, type, COALESCE(time_created, 0), data \
             FROM session_message WHERE session_id = ?1 ORDER BY seq, id",
        )
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let mut rows = statement
        .query([session_id])
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    let mut messages = 0u64;
    let mut parts = 0u64;
    let mut truncated = 0u64;
    let mut probe_failed_any = false;
    while let Some(row) = rows
        .next()
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?
    {
        let id: String = row.get(0).unwrap_or_default();
        let message_type: String = row.get(1).unwrap_or_default();
        let created: i64 = row.get(2).unwrap_or(0);
        let data: Option<String> = row.get(3).ok();
        let Some(raw) = data else {
            return Err(ExportError::new(
                "MESSAGE_DATA_MISSING",
                format!("session_message {id} has no data"),
            ));
        };
        let value: Value = serde_json::from_str(&raw).map_err(|error| {
            ExportError::new(
                "INVALID_MESSAGE",
                format!("session_message {id} is not JSON: {error}"),
            )
        })?;
        let (time, inferred) = message_time_import(&value, created, options.allow_lossy_import)?;
        let mut message = Map::new();
        message.insert("id".into(), json!(id));
        message.insert("type".into(), json!(message_type));
        message.insert("time".into(), time.clone());
        if !inferred.is_empty() {
            message.insert("time_inferred".into(), json!(inferred));
        }
        let message_agent = value.get("agent").cloned().unwrap_or(Value::Null);
        let message_model = value.get("model").map(parse_model).unwrap_or(Value::Null);
        if message_type == "assistant"
            && (message_agent.is_null() || message_model.is_null())
            && !options.allow_lossy_import
        {
            return Err(ExportError::new(
                "EXPORT_REQUIRED_FIELD_MISSING",
                "an assistant message has no agent/model; pass --allow-lossy-import to substitute unknown",
            ));
        }
        message.insert(
            "agent".into(),
            if message_agent.is_null() {
                json!("unknown")
            } else {
                message_agent
            },
        );
        message.insert(
            "model".into(),
            if message_model.is_null() {
                json!({"providerID":"unknown","id":"unknown"})
            } else {
                message_model
            },
        );
        let (side, probe_failed) = sidecar_parts(
            conn,
            session_id,
            &id,
            options.max_part_bytes,
            options.raw_parts,
        )?;
        if probe_failed {
            probe_failed_any = true;
        }
        let inline = inline_parts(&value, options.max_part_bytes, options.raw_parts);
        let source_parts = merge_parts(inline, side);
        if message_type == "assistant" {
            let content: Vec<Value> = source_parts
                .iter()
                .map(|part| part.get("data").cloned().unwrap_or(Value::Null))
                .filter(|part| !part.is_null())
                .collect();
            parts += content.len() as u64;
            for part in &source_parts {
                if part.get("truncated").and_then(Value::as_bool) == Some(true) {
                    truncated += 1;
                }
            }
            message.insert("content".into(), Value::Array(content));
        } else if let Some(text) = value.get("text") {
            message.insert("text".into(), text.clone());
        }
        if messages > 0 {
            writer
                .write_all(b",")
                .map_err(|error| ExportError::new("IO", error.to_string()))?;
        }
        write!(writer, "{}", Value::Object(message))
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
        messages += 1;
    }
    drop(rows);
    drop(statement);
    conn.execute_batch("COMMIT")
        .map_err(|error| ExportError::new("SOURCE_UNAVAILABLE", error.to_string()))?;
    writer
        .write_all(b"]}")
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    Ok(json!({
        "messages": messages,
        "parts": parts,
        "complete": true,
        "truncated_parts": truncated,
        "missing": if probe_failed_any {
            json!(["sidecar_probe_failed"])
        } else if options.allow_lossy_import {
            json!(["agent_or_model_substituted"])
        } else {
            json!([])
        },
    }))
}

/// Index-mode export: rebuilds the message/part shape from `doc_keys` + `units`.
fn export_index(
    conn: &Connection,
    source: &SourceConfig,
    session_id: &str,
    options: &ExportOptions,
    exported_at: &str,
    writer: &mut dyn Write,
) -> Result<Value, ExportError> {
    let state = index_state(
        conn,
        crate::recall::fulltext::projector_version(source.kind),
    );
    if state == "old" {
        return Err(ExportError::new(
            "METADATA_UNAVAILABLE",
            "index predates the part metadata; run agent-memory index first",
        ));
    }
    if state == "rebuild_failed" {
        return Err(ExportError::new(
            "INDEX_NOT_READY",
            "the last rebuild produced no rows while the source has data; keep the old snapshot and rebuild",
        ));
    }
    // One read transaction: title, session existence and every doc_keys/units
    // row come from the same snapshot even when a build runs concurrently.
    conn.execute_batch("BEGIN")
        .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.to_string()))?;
    let title: Option<String> = conn
        .query_row(
            "SELECT title FROM sessions WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if title.is_none() && !session_exists(conn, session_id)? {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(ExportError::new(
            "NOT_FOUND",
            "session is not in the index; it was deleted from the source and the next build removed it",
        ));
    }
    let session = json!({
        "id": session_id,
        "project_id": Value::Null,
        "workspace_id": Value::Null,
        "parent_id": Value::Null,
        "slug": Value::Null,
        "version": Value::Null,
        "title": title,
        "directory": Value::Null,
        "agent": Value::Null,
        "model": Value::Null,
        "time": Value::Null,
        "cost": Value::Null,
        "tokens": Value::Null,
    });

    let mut statement = conn
        .prepare(
            "SELECT d.message_id, d.message_seq, d.part_ordinal, d.part_type, d.kind, d.ts, \
                    d.agent, d.model, d.call_id, d.index_sha256, u.range_sha256, \
                    u.text, u.tool_input, u.tool_output, d.message_type, d.truncated \
             FROM doc_keys d JOIN units u ON u.rowid = d.rowid \
             WHERE d.session_id = ?1 AND d.origin = 'live' AND d.message_id IS NOT NULL \
             ORDER BY d.message_seq, d.message_id, d.part_ordinal, d.part_type, d.kind",
        )
        .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.to_string()))?;
    let mut rows = statement
        .query([session_id])
        .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.to_string()))?;

    struct Pending {
        id: String,
        seq: i64,
        message_type: String,
        agent: Option<String>,
        model: Option<String>,
        text: Value,
        parts: Vec<(i64, String, Value, bool)>,
    }
    let mut pending: Option<Pending> = None;
    let mut messages = 0u64;
    let mut parts_written = 0u64;
    let mut truncated_count = 0u64;
    let mut by_type = Map::new();
    let mut message_hash = Sha256::new();
    let mut part_hash = Sha256::new();

    fn flush(
        writer: &mut dyn Write,
        pending: Pending,
        stream: bool,
        messages: &mut u64,
        parts_written: &mut u64,
        truncated_count: &mut u64,
        by_type: &mut Map<String, Value>,
        message_hash: &mut Sha256,
        part_hash: &mut Sha256,
    ) -> Result<(), ExportError> {
        let mut merged: Vec<Value> = Vec::new();
        for (ordinal, part_type, data, truncated) in pending.parts {
            let position = merged.iter().position(|part| {
                part["ordinal"] == json!(ordinal) && part["type"] == json!(part_type)
            });
            if let Some(index) = position {
                if part_type == "tool" {
                    let base = &mut merged[index];
                    let was_truncated =
                        base.get("truncated").and_then(Value::as_bool) == Some(true);
                    if was_truncated || truncated {
                        // Any truncated channel makes the whole tool body
                        // unreadable; never let the other channel turn
                        // `data:null` back into an object.
                        base["truncated"] = json!(true);
                        base["data"] = Value::Null;
                    } else {
                        if base["data"]["state"].is_null() {
                            base["data"]["state"] = json!({});
                        }
                        if base["data"]["state"]["input"].is_null() {
                            base["data"]["state"]["input"] = data["state"]["input"].clone();
                        }
                        if base["data"]["state"]["output"].is_null() {
                            base["data"]["state"]["output"] = data["state"]["output"].clone();
                        }
                    }
                }
                continue;
            }
            let canonical = if truncated {
                String::new()
            } else {
                data.to_string()
            };
            merged.push(json!({
                "ordinal": ordinal,
                "type": part_type,
                "call_id": Value::Null,
                "time": Value::Null,
                "carrier": "index",
                "data_sha256": sha256_hex(canonical.as_bytes()),
                "data": if truncated { Value::Null } else { data },
                "truncated": truncated,
                "part_time_inferred": Value::Null,
            }));
        }
        merged.sort_by(|left, right| {
            (
                left["ordinal"].as_i64().unwrap_or(-1),
                left["type"].as_str().unwrap_or(""),
            )
                .cmp(&(
                    right["ordinal"].as_i64().unwrap_or(-1),
                    right["type"].as_str().unwrap_or(""),
                ))
        });
        // The final merged object is the hash input; the per-channel value
        // computed when the part was first seen is stale after merging.
        for part in &mut merged {
            if part.get("truncated").and_then(Value::as_bool) == Some(true) {
                part["data"] = Value::Null;
            }
            let canonical = part["data"].to_string();
            part["data_sha256"] = json!(sha256_hex(canonical.as_bytes()));
        }
        let data = if pending.message_type == "assistant" {
            json!({
                "content": merged
                    .iter()
                    .map(|part| part["data"].clone())
                    .filter(|part| !part.is_null())
                    .collect::<Vec<_>>(),
            })
        } else if !pending.text.is_null() {
            json!({ "text": pending.text })
        } else {
            Value::Null
        };
        let message = json!({
            "id": pending.id,
            "type": pending.message_type,
            "seq": pending.seq,
            "time": Value::Null,
            "agent": pending.agent,
            "model": pending.model,
            "text": pending.text,
            "data_sha256": Value::Null,
            "data": data,
            "parts": merged,
        });
        *parts_written += merged.len() as u64;
        for part in message["parts"].as_array().into_iter().flatten() {
            if let Some(kind) = part.get("type").and_then(Value::as_str) {
                let entry = by_type.entry(kind.to_string()).or_insert_with(|| json!(0));
                *entry = json!(entry.as_u64().unwrap_or(0) + 1);
            }
            if part.get("truncated").and_then(Value::as_bool) == Some(true) {
                *truncated_count += 1;
            }
        }
        if stream {
            writeln!(
                writer,
                "{}",
                json!({"record": "message", "message": message})
            )
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
        } else {
            if *messages > 0 {
                writer
                    .write_all(b",")
                    .map_err(|error| ExportError::new("IO", error.to_string()))?;
            }
            write!(writer, "{}", message)
                .map_err(|error| ExportError::new("IO", error.to_string()))?;
        }
        update_hash(message_hash, &message);
        for part in message["parts"].as_array().into_iter().flatten() {
            update_hash(part_hash, part);
        }
        *messages += 1;
        Ok(())
    }

    if options.stream {
        writeln!(
            writer,
            "{}",
            json!({
                "record": "header", "schema": EXPORT_SCHEMA, "exported_at": exported_at,
                "source": {"source_id": source.source_id, "kind": source.kind.as_str(), "schema_gen": "sqlite-v2"},
                "completeness": completeness_index(0), "session": session,
            })
        )
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    } else {
        writer
            .write_all(
                format!(
                    "{{\"schema\":\"{EXPORT_SCHEMA}\",\"exported_at\":{},\"source\":{{\"source_id\":{},\"kind\":{},\"schema_gen\":\"sqlite-v2\",\"root_sha256\":{}}},\"session\":{},\"messages\":[",
                    json!(exported_at),
                    json!(source.source_id),
                    json!(source.kind.as_str()),
                    json!(crate::recall::hash::root_sha256(&source.root)),
                    session,
                )
                .as_bytes(),
            )
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
    }

    while let Some(row) = rows
        .next()
        .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.to_string()))?
    {
        let Some(message_id) = row.get::<_, Option<String>>(0).ok().flatten() else {
            continue;
        };
        if pending.as_ref().map(|item| item.id.as_str()) != Some(message_id.as_str()) {
            if let Some(item) = pending.take() {
                flush(
                    writer,
                    item,
                    options.stream,
                    &mut messages,
                    &mut parts_written,
                    &mut truncated_count,
                    &mut by_type,
                    &mut message_hash,
                    &mut part_hash,
                )?;
            }
            pending = Some(Pending {
                id: message_id.clone(),
                seq: row.get(1).unwrap_or(0),
                message_type: row
                    .get::<_, Option<String>>(14)
                    .ok()
                    .flatten()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "assistant".to_string()),
                agent: row.get::<_, Option<String>>(6).ok().flatten(),
                model: row.get::<_, Option<String>>(7).ok().flatten(),
                text: Value::Null,
                parts: Vec::new(),
            });
        }
        let part_type: String = row.get(3).unwrap_or_default();
        let kind: String = row.get(4).unwrap_or_default();
        let ordinal: i64 = row.get(2).unwrap_or(-1);
        let text: String = match kind.as_str() {
            "tool_input" => row.get::<_, String>(12).unwrap_or_default(),
            "tool_output" => row.get::<_, String>(13).unwrap_or_default(),
            _ => row.get::<_, String>(11).unwrap_or_default(),
        };
        let truncated: bool = row.get::<_, i64>(15).unwrap_or(0) != 0;
        if part_type == "message_text" {
            pending.as_mut().expect("pending").text = json!(text);
            continue;
        }
        let data = match part_type.as_str() {
            "tool" => {
                let (name, input) = split_tool_input(&text);
                if kind == "tool_output" {
                    json!({"type":"tool","name":name.unwrap_or_default(),
                           "state":{"input": Value::Null, "output": text, "status": Value::Null}})
                } else {
                    json!({"type":"tool","name":name.unwrap_or_default(),
                           "state":{"input": input, "output": Value::Null, "status": Value::Null}})
                }
            }
            "reasoning" => json!({"type":"reasoning","text":text}),
            _ => json!({"type":"text","text":text}),
        };
        pending
            .as_mut()
            .expect("pending")
            .parts
            .push((ordinal, part_type, data, truncated));
    }
    if let Some(item) = pending.take() {
        flush(
            writer,
            item,
            options.stream,
            &mut messages,
            &mut parts_written,
            &mut truncated_count,
            &mut by_type,
            &mut message_hash,
            &mut part_hash,
        )?;
    }
    let counts = json!({"messages": messages, "parts": parts_written, "by_type": by_type});
    let integrity_value = integrity(messages, parts_written, hex(&message_hash), hex(&part_hash));
    if options.stream {
        writeln!(
            writer,
            "{}",
            json!({"record": "footer", "complete": true, "counts": counts, "integrity": integrity_value,
                   "completeness": completeness_index(truncated_count)})
        )
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    } else {
        writer
            .write_all(
                format!(
                    "],\"counts\":{},\"integrity\":{},\"completeness\":{}}}",
                    counts,
                    integrity_value,
                    completeness_index(truncated_count)
                )
                .as_bytes(),
            )
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
    }
    drop(rows);
    drop(statement);
    conn.execute_batch("COMMIT")
        .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.to_string()))?;
    Ok(json!({
        "messages": messages,
        "parts": parts_written,
        "complete": true,
        "truncated_parts": truncated_count,
        "missing": ["tool.state.metadata", "tool.state.status", "part.time", "non_conversation_parts"],
        "index_state": state,
    }))
}

fn session_exists(conn: &Connection, session_id: &str) -> Result<bool, ExportError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM doc_keys WHERE session_id = ?1)",
        [session_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.to_string()))
}

fn split_tool_input(text: &str) -> (Option<String>, Value) {
    let mut lines = text.splitn(2, '\n');
    let name = lines.next().map(str::to_string);
    let input = lines
        .next()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or(Value::Null);
    (name, input)
}

fn hex(hasher: &Sha256) -> String {
    hasher
        .clone()
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn export_path(
    config: &RecallConfig,
    session_id: &str,
    requested: Option<&Path>,
) -> Result<PathBuf, ExportError> {
    if let Some(path) = requested {
        return Ok(path.to_path_buf());
    }
    let Some(root) = config.cache_root.as_deref() else {
        return Err(ExportError::new(
            "USAGE",
            "cache_root is required to choose the default export path; pass --out",
        ));
    };
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    Ok(Path::new(root)
        .join("exports")
        .join(format!("{session_id}-{stamp}.json")))
}

struct DigestWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> DigestWriter<W> {
    fn finish(self) -> (String, u64) {
        (hex(&self.hasher), self.bytes)
    }
}

fn write_output(
    config: &RecallConfig,
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> Result<Value, ExportError>,
) -> Result<(Value, String, u64), ExportError> {
    validate_output_path(config, path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| ExportError::new("IO", error.to_string()))?;
    }
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let tmp = PathBuf::from(format!("{}.tmp-{stamp}", path.display()));
    validate_output_path(config, &tmp)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    let mut writer = DigestWriter {
        inner: BufWriter::new(file),
        hasher: Sha256::new(),
        bytes: 0,
    };
    let result = write(&mut writer)?;
    writer
        .flush()
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    let (digest, bytes) = writer.finish();
    // Re-check immediately before replacing: the target could have been
    // swapped for a source alias between the first check and this point.
    validate_output_path(config, path)?;
    if path.exists() {
        fs::remove_file(path).map_err(|error| ExportError::new("IO", error.to_string()))?;
    }
    fs::rename(&tmp, path).map_err(|error| ExportError::new("IO", error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    let sidecar = PathBuf::from(format!("{}.sha256", path.display()));
    validate_output_path(config, &sidecar)?;
    if sidecar.exists() {
        fs::remove_file(&sidecar).map_err(|error| ExportError::new("IO", error.to_string()))?;
    }
    let mut side = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sidecar)
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    writeln!(side, "{digest}  {}", path.display())
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    Ok((result, digest, bytes))
}

pub fn export_session(
    config: &RecallConfig,
    source: &SourceConfig,
    session_id: &str,
    options: &ExportOptions,
) -> Result<ExportReport, ExportError> {
    if options.include_blobs {
        return Err(ExportError::new(
            "UNSUPPORTED_OPTION",
            "--include-blobs is reserved but not implemented; the export omits binary payloads",
        ));
    }
    let db_path = source_db(source);
    let cache_root = config
        .cache_root
        .as_deref()
        .ok_or_else(|| ExportError::new("USAGE", "cache_root is required"))?;
    let index_path = index_path(Path::new(cache_root), &source.source_id);
    let live = db_path.is_file();
    let mode = match options.mode {
        ExportMode::Live if !live => {
            return Err(ExportError::new(
                "NOT_FOUND",
                "live source database does not exist",
            ))
        }
        ExportMode::Live => ExportMode::Live,
        ExportMode::Index => ExportMode::Index,
        ExportMode::Auto => {
            if live
                && open_read(&db_path)
                    .and_then(|conn| session_info(&conn, session_id).map(|_| ()))
                    .is_ok()
            {
                ExportMode::Live
            } else {
                ExportMode::Index
            }
        }
    };
    if mode == ExportMode::Live && options.format == ExportFormat::OpencodeJson {
        let conn = open_read(&db_path)?;
        let path = export_path(config, session_id, options.out.as_deref())?;
        let (result, digest, bytes) = write_output(config, &path, |writer| {
            export_opencode_json(&conn, session_id, options, writer)
        })?;
        return Ok(ExportReport {
            ok: true,
            mode: "live".into(),
            path: path.to_string_lossy().to_string(),
            sha256: digest,
            bytes,
            messages: result["messages"].as_u64().unwrap_or(0),
            parts: result["parts"].as_u64().unwrap_or(0),
            complete: true,
            truncated_parts: result["truncated_parts"].as_u64().unwrap_or(0),
            missing: result["missing"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            index_state: read_index_state(config, source),
        });
    }
    let exported_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let path = export_path(config, session_id, options.out.as_deref())?;
    let (result, digest, bytes) = match mode {
        ExportMode::Live => {
            let conn = open_read(&db_path)?;
            write_output(config, &path, |writer| {
                export_live(&conn, source, session_id, options, &exported_at, writer)
            })?
        }
        ExportMode::Index => {
            let conn = open_read(&index_path)
                .map_err(|error| ExportError::new("INDEX_UNAVAILABLE", error.message))?;
            write_output(config, &path, |writer| {
                export_index(&conn, source, session_id, options, &exported_at, writer)
            })?
        }
        ExportMode::Auto => unreachable!(),
    };
    Ok(ExportReport {
        ok: true,
        mode: if mode == ExportMode::Live {
            "live"
        } else {
            "index"
        }
        .into(),
        path: path.to_string_lossy().to_string(),
        sha256: digest,
        bytes,
        messages: result["messages"].as_u64().unwrap_or(0),
        parts: result["parts"].as_u64().unwrap_or(0),
        complete: result["complete"].as_bool().unwrap_or(false),
        truncated_parts: result["truncated_parts"].as_u64().unwrap_or(0),
        missing: result["missing"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        index_state: read_index_state(config, source),
    })
}

fn read_index_state(config: &RecallConfig, source: &SourceConfig) -> String {
    let Some(root) = config.cache_root.as_deref() else {
        return "old".into();
    };
    let path = index_path(Path::new(root), &source.source_id);
    match open_read(&path) {
        Ok(conn) => index_state(
            &conn,
            crate::recall::fulltext::projector_version(source.kind),
        )
        .into(),
        Err(_) => "old".into(),
    }
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub from: PathBuf,
    pub target: PathBuf,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    pub replace: bool,
    pub allow_live: bool,
    pub understand_live: bool,
    pub verify: bool,
    pub repair_parts: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    volume: u64,
    index: u64,
}

#[cfg(windows)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    let file = fs::File::open(path).ok()?;
    file_id_from_windows_handle(file.as_raw_handle() as _)
}

#[cfg(windows)]
fn file_id_from_windows_handle(handle: *mut std::ffi::c_void) -> Option<FileId> {
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct Info {
        attributes: u32,
        creation: FileTime,
        access: FileTime,
        write: FileTime,
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut Info) -> i32;
    }
    let mut info = Info {
        attributes: 0,
        creation: FileTime { low: 0, high: 0 },
        access: FileTime { low: 0, high: 0 },
        write: FileTime { low: 0, high: 0 },
        volume: 0,
        size_high: 0,
        size_low: 0,
        links: 0,
        index_high: 0,
        index_low: 0,
    };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    (ok != 0).then_some(FileId {
        volume: u64::from(info.volume),
        index: (u64::from(info.index_high) << 32) | u64::from(info.index_low),
    })
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).ok()?;
    Some(FileId {
        volume: metadata.dev(),
        index: metadata.ino(),
    })
}

#[cfg(not(any(windows, unix)))]
fn file_id(_path: &Path) -> Option<FileId> {
    None
}

/// File identity of the physical main database the SQLite connection holds.
/// Windows obtains the actual HANDLE from `SQLITE_FCNTL_WIN32_GET_HANDLE` and
/// calls `GetFileInformationByHandle`; Unix first asks SQLite whether the open
/// file has been renamed/unlinked (`SQLITE_FCNTL_HAS_MOVED`, implemented with
/// fstat on the open descriptor), then resolves the reported path.
fn connection_file_id(conn: &Connection) -> Option<FileId> {
    #[cfg(windows)]
    {
        use rusqlite::ffi::{sqlite3_file_control, SQLITE_FCNTL_WIN32_GET_HANDLE};
        let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
        let rc = unsafe {
            sqlite3_file_control(
                conn.handle(),
                b"main\0".as_ptr() as *const std::ffi::c_char,
                SQLITE_FCNTL_WIN32_GET_HANDLE,
                &mut raw as *mut _ as *mut std::ffi::c_void,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK || raw.is_null() {
            return None;
        }
        return file_id_from_windows_handle(raw);
    }
    #[cfg(unix)]
    {
        use rusqlite::ffi::{sqlite3_file_control, SQLITE_FCNTL_HAS_MOVED};
        let mut moved: std::ffi::c_int = 0;
        let rc = unsafe {
            sqlite3_file_control(
                conn.handle(),
                b"main\0".as_ptr() as *const std::ffi::c_char,
                SQLITE_FCNTL_HAS_MOVED,
                &mut moved as *mut _ as *mut std::ffi::c_void,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK || moved != 0 {
            return None;
        }
        let path: String = conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .ok()?;
        file_id(Path::new(&path))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let path: String = conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .ok()?;
        file_id(Path::new(&path))
    }
}

/// Absolute path with the nearest existing ancestor canonicalized, so a file
/// that does not exist yet is compared by its real parent directory.
fn normalized(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.as_path();
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            let mut out = canonical;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        let name = current.file_name()?.to_os_string();
        tail.push(name);
        current = current.parent()?;
    }
}

fn same_file(left: &Path, right: &Path) -> bool {
    if normalized(left).is_some() && normalized(left) == normalized(right) {
        return true;
    }
    match (file_id(left), file_id(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn inside_source_root(config: &RecallConfig, path: &Path) -> bool {
    let Some(path) = normalized(path) else {
        return false;
    };
    config.sources.iter().any(|source| {
        normalized(Path::new(&source.root))
            .map(|root| path.starts_with(root))
            .unwrap_or(false)
    })
}

fn conflicts_with_configured_source(config: &RecallConfig, path: &Path) -> bool {
    if inside_source_root(config, path) {
        return true;
    }
    config
        .sources
        .iter()
        .any(|source| same_file(&source_db(source), path))
}

fn validate_output_path(config: &RecallConfig, path: &Path) -> Result<(), ExportError> {
    if conflicts_with_configured_source(config, path) {
        return Err(ExportError::new(
            "EXPORT_PATH_IN_SOURCE",
            "the export file must not be written inside or onto a configured source",
        ));
    }
    if path.is_dir() {
        return Err(ExportError::new("IO", "the export path is a directory"));
    }
    Ok(())
}

fn target_guard(
    config: &RecallConfig,
    target: &Path,
    options: &RestoreOptions,
) -> Result<(), ExportError> {
    if conflicts_with_configured_source(config, target) {
        return Err(ExportError::new(
            "TARGET_IS_CONFIGURED_SOURCE",
            "the target is a configured live source (or an alias of it); restore never writes it",
        ));
    }
    if !target.is_file() {
        return Err(ExportError::new(
            "IO",
            "the restore target must already exist",
        ));
    }
    if !options.allow_live && !options.understand_live {
        // Default mode still refuses an active database: a non-empty WAL or a
        // live SHM file means another process may be writing it.
        let wal = PathBuf::from(format!("{}-wal", target.display()));
        let shm = PathBuf::from(format!("{}-shm", target.display()));
        if fs::metadata(&wal)
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
            || shm.exists()
        {
            return Err(ExportError::new(
                "TARGET_BUSY",
                "the target has an active WAL/SHM; stop the writer before restoring",
            ));
        }
    }
    if options.allow_live && !options.understand_live {
        return Err(ExportError::new(
            "LIVE_WRITE_NOT_CONFIRMED",
            "--allow-live also requires --i-understand-live-write",
        ));
    }
    let wal = PathBuf::from(format!("{}-wal", target.display()));
    let shm = PathBuf::from(format!("{}-shm", target.display()));
    if fs::metadata(&wal)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false)
        || shm.exists()
    {
        return Err(ExportError::new(
            "TARGET_BUSY",
            "the target has an active WAL/SHM; stop the writer before restoring",
        ));
    }
    Ok(())
}

/// The physical main database file SQLite actually opened. It is checked by
/// identity, not by string, and must be the same file captured before open.
fn ensure_opened_target(
    config: &RecallConfig,
    target: &Path,
    conn: &Connection,
    expected: FileId,
) -> Result<(), ExportError> {
    let opened_path: String = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_default();
    if opened_path.trim().is_empty() {
        return Err(ExportError::new(
            "TARGET_IDENTITY_UNAVAILABLE",
            "SQLite did not report a main database file",
        ));
    }
    let opened = Path::new(&opened_path);
    if conflicts_with_configured_source(config, opened) {
        return Err(ExportError::new(
            "TARGET_IS_CONFIGURED_SOURCE",
            "the opened main database is a configured source (or an alias)",
        ));
    }
    let Some(opened_id) = connection_file_id(conn) else {
        return Err(ExportError::new(
            "TARGET_IDENTITY_UNAVAILABLE",
            "the connection does not expose a physical main database identity",
        ));
    };
    if opened_id != expected {
        return Err(ExportError::new(
            "TARGET_CHANGED",
            "the SQLite connection opened a different file than the approved target",
        ));
    }
    let Some(target_id) = file_id(target) else {
        return Err(ExportError::new(
            "TARGET_IDENTITY_UNAVAILABLE",
            "the target file disappeared after the SQLite open",
        ));
    };
    if target_id != opened_id {
        return Err(ExportError::new(
            "TARGET_CHANGED",
            "the target path no longer names the file SQLite opened",
        ));
    }
    Ok(())
}

fn export_hashes(messages: &[Value]) -> (String, String) {
    let mut message_hash = Sha256::new();
    let mut part_hash = Sha256::new();
    for message in messages {
        update_hash(&mut message_hash, message);
        if let Some(parts) = message.get("parts").and_then(Value::as_array) {
            for part in parts {
                update_hash(&mut part_hash, part);
            }
        }
    }
    (hex(&message_hash), hex(&part_hash))
}

fn validate_export(value: Value) -> Result<Value, ExportError> {
    if value.get("schema").and_then(Value::as_str) != Some(EXPORT_SCHEMA) {
        return Err(ExportError::new("INVALID_EXPORT", "unknown export schema"));
    }
    let session_id = value
        .get("session")
        .and_then(|session| session.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| ExportError::new("INVALID_EXPORT", "session.id is missing"))?;
    if session_id.is_empty() {
        return Err(ExportError::new("INVALID_EXPORT", "session.id is empty"));
    }
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| ExportError::new("INVALID_EXPORT", "messages[] is missing"))?;
    let parts: u64 = messages
        .iter()
        .map(|message| {
            message
                .get("parts")
                .and_then(Value::as_array)
                .map(|items| items.len() as u64)
                .unwrap_or(0)
        })
        .sum();
    let counts = value
        .get("counts")
        .ok_or_else(|| ExportError::new("INVALID_EXPORT", "counts is missing"))?;
    if counts.get("messages").and_then(Value::as_u64) != Some(messages.len() as u64) {
        return Err(ExportError::new(
            "INVALID_EXPORT",
            "counts.messages does not match messages[]",
        ));
    }
    if counts.get("parts").and_then(Value::as_u64) != Some(parts) {
        return Err(ExportError::new(
            "INVALID_EXPORT",
            "counts.parts does not match parts[]",
        ));
    }
    let integrity = value
        .get("integrity")
        .ok_or_else(|| ExportError::new("INCOMPLETE_EXPORT", "integrity is missing"))?;
    if integrity.get("complete").and_then(Value::as_bool) != Some(true) {
        return Err(ExportError::new(
            "INCOMPLETE_EXPORT",
            "the export has no complete footer",
        ));
    }
    if integrity.get("message_count").and_then(Value::as_u64) != Some(messages.len() as u64)
        || integrity.get("part_count").and_then(Value::as_u64) != Some(parts)
    {
        return Err(ExportError::new(
            "INVALID_EXPORT",
            "integrity counts do not match the payload",
        ));
    }
    let (message_sha, part_sha) = export_hashes(messages);
    if integrity.get("messages_sha256").and_then(Value::as_str) != Some(message_sha.as_str())
        || integrity.get("parts_sha256").and_then(Value::as_str) != Some(part_sha.as_str())
    {
        return Err(ExportError::new(
            "INVALID_EXPORT",
            "export rolling digests do not match the payload",
        ));
    }
    Ok(value)
}

fn load_export(path: &Path) -> Result<Value, ExportError> {
    let raw = fs::read_to_string(path)
        .map_err(|error| ExportError::new("IO", format!("{}: {error}", path.display())))?;
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        return validate_export(value);
    }
    // NDJSON: header + message lines + footer. No footer means the writer was
    // interrupted; the stream is not a complete export.
    let mut header: Option<Value> = None;
    let mut messages = Vec::new();
    let mut footer: Option<Value> = None;
    for (index, line) in raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        let record: Value = serde_json::from_str(line).map_err(|error| {
            ExportError::new("INVALID_EXPORT", format!("line {}: {error}", index + 1))
        })?;
        match record.get("record").and_then(Value::as_str) {
            Some("header") if index == 0 => header = Some(record),
            Some("message") => {
                let message = record.get("message").cloned().ok_or_else(|| {
                    ExportError::new("INVALID_EXPORT", "message record has no message")
                })?;
                messages.push(message);
            }
            Some("footer") => {
                footer = Some(record);
                break;
            }
            Some(other) => {
                return Err(ExportError::new(
                    "INVALID_EXPORT",
                    format!("unknown NDJSON record {other:?}"),
                ))
            }
            None => {
                return Err(ExportError::new(
                    "INVALID_EXPORT",
                    "NDJSON record has no record discriminator",
                ))
            }
        }
    }
    let Some(header) = header else {
        return Err(ExportError::new(
            "INVALID_EXPORT",
            "NDJSON header is missing",
        ));
    };
    let Some(footer) = footer else {
        return Err(ExportError::new(
            "INCOMPLETE_EXPORT",
            "NDJSON footer is missing (interrupted export)",
        ));
    };
    if footer.get("complete").and_then(Value::as_bool) != Some(true) {
        return Err(ExportError::new(
            "INCOMPLETE_EXPORT",
            "NDJSON footer is not complete",
        ));
    }
    let value = json!({
        "schema": header["schema"],
        "session": header["session"],
        "source": header["source"],
        "completeness": header.get("completeness").cloned().unwrap_or(Value::Null),
        "messages": messages,
        "counts": footer.get("counts").cloned().unwrap_or(Value::Null),
        "integrity": footer.get("integrity").cloned().unwrap_or(Value::Null),
    });
    validate_export(value)
}

pub fn restore_session(
    config: &RecallConfig,
    source: &SourceConfig,
    options: &RestoreOptions,
) -> Result<RestoreReport, ExportError> {
    let export = load_export(&options.from)?;
    let expected_identity = file_id(&options.target).ok_or_else(|| {
        ExportError::new(
            "TARGET_IDENTITY_UNAVAILABLE",
            "the target file identity is unavailable before opening",
        )
    })?;
    target_guard(config, &options.target, options)?;
    let conn = Connection::open(&options.target)
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    ensure_opened_target(config, &options.target, &conn, expected_identity)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    let integrity_check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap_or_default();
    if integrity_check != "ok" {
        return Err(ExportError::new("TARGET_CORRUPT", integrity_check));
    }
    let session = export.get("session").cloned().unwrap_or(json!({}));
    let session_id = options
        .session_id
        .clone()
        .or_else(|| {
            session
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .ok_or_else(|| ExportError::new("INVALID_EXPORT", "session id is missing"))?;
    if session_id == "new" {
        return Err(ExportError::new(
            "USAGE",
            "--session-id new is not supported by the direct writer",
        ));
    }
    let messages = export
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // The repair branch writes before the main transaction check below.
    ensure_opened_target(config, &options.target, &conn, expected_identity)?;
    if options.repair_parts {
        let (parts, byte_exact) = repair_parts(&conn, &session_id, &messages, options)?;
        return Ok(RestoreReport {
            ok: true,
            target: options.target.to_string_lossy().to_string(),
            session_id,
            messages: messages.len() as u64,
            parts,
            byte_exact,
            verified: true,
            missing: if byte_exact {
                Vec::new()
            } else {
                vec!["byte_exact_carrier".into()]
            },
            index_state: read_index_state(config, source),
        });
    }
    let _ = source;
    // Final binding check immediately before the write transaction.
    ensure_opened_target(config, &options.target, &conn, expected_identity)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    if options.replace {
        tx.execute(
            "DELETE FROM session_part WHERE session_id = ?1",
            [&session_id],
        )
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
        tx.execute(
            "DELETE FROM session_message WHERE session_id = ?1",
            [&session_id],
        )
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
        tx.execute("DELETE FROM session_v2 WHERE id = ?1", [&session_id])
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
    } else {
        let exists: i64 = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id = ?1)",
                [&session_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if exists != 0 {
            return Err(ExportError::new(
                "SESSION_EXISTS",
                "target already holds this session; pass --replace",
            ));
        }
    }
    let needs_project = table_columns(&tx, "session_v2")
        .iter()
        .any(|column| column == "project_id");
    let project_id: Option<String> = if !needs_project {
        None
    } else {
        options
            .project_id
            .clone()
            .or_else(|| {
                session
                    .get("project_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| {
                tx.query_row("SELECT id FROM project LIMIT 1", [], |row| {
                    row.get::<_, String>(0)
                })
                .ok()
            })
            .ok_or_else(|| {
                ExportError::new(
                    "PROJECT_MISSING",
                    "no project exists in the target database",
                )
            })?
            .into()
    };
    insert_session(&tx, &session, &session_id, project_id.as_deref())?;
    let mut parts_written = 0u64;
    let mut byte_exact = true;
    for message in &messages {
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (data, exact) = message_data(message)?;
        byte_exact &= exact;
        let seq = message.get("seq").and_then(Value::as_i64).unwrap_or(0);
        let time = message.get("time").cloned().unwrap_or(Value::Null);
        let created = time.get("created").and_then(Value::as_i64).unwrap_or(0);
        let updated = time
            .get("completed")
            .and_then(Value::as_i64)
            .unwrap_or(created);
        let mut pairs: Vec<(&str, rusqlite::types::Value)> = vec![
            ("id", rusqlite::types::Value::Text(message_id.to_string())),
            (
                "session_id",
                rusqlite::types::Value::Text(session_id.clone()),
            ),
            (
                "type",
                rusqlite::types::Value::Text(
                    message
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("assistant")
                        .to_string(),
                ),
            ),
            ("seq", rusqlite::types::Value::Integer(seq)),
            (
                "data",
                data.map(rusqlite::types::Value::Text)
                    .unwrap_or(rusqlite::types::Value::Null),
            ),
        ];
        let columns = table_columns(&tx, "session_message");
        if columns.iter().any(|column| column == "time_created") {
            pairs.push(("time_created", rusqlite::types::Value::Integer(created)));
        }
        if columns.iter().any(|column| column == "time_updated") {
            pairs.push(("time_updated", rusqlite::types::Value::Integer(updated)));
        }
        insert_dynamic(&tx, "session_message", &pairs, false)?;
        let message_parts = message
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for part in message_parts {
            let ordinal = part.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
            let (part_data, part_exact) = part_data(&part)?;
            byte_exact &= part_exact;
            let part_time = part.get("time").cloned().unwrap_or(Value::Null);
            let part_created = part_time
                .get("created")
                .and_then(Value::as_i64)
                .unwrap_or(created);
            let part_updated = part_time
                .get("updated")
                .and_then(Value::as_i64)
                .unwrap_or(part_created);
            insert_part(
                &tx,
                message_id,
                &session_id,
                ordinal,
                part_type,
                part.get("call_id").and_then(Value::as_str),
                part_created,
                part_updated,
                part_data,
            )?;
            parts_written += 1;
        }
    }
    if !verify_restore(&tx, &session_id, &messages)? {
        return Err(ExportError::new(
            "RESTORE_VERIFY_FAILED",
            "the restored rows do not match the export; transaction rolled back",
        ));
    }
    tx.commit()
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    Ok(RestoreReport {
        ok: true,
        target: options.target.to_string_lossy().to_string(),
        session_id,
        messages: messages.len() as u64,
        parts: parts_written,
        byte_exact,
        verified: true,
        missing: if byte_exact {
            Vec::new()
        } else {
            vec!["byte_exact_carrier".into()]
        },
        index_state: read_index_state(config, source),
    })
}

/// Read the restored rows back and compare them with the export before the
/// caller commits. Raw exports are compared byte for byte; semantic exports are
/// compared as parsed objects. A missing/extra row is a failure.
fn verify_restore(
    conn: &Connection,
    session_id: &str,
    messages: &[Value],
) -> Result<bool, ExportError> {
    let message_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_message WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let expected_parts: u64 = messages
        .iter()
        .map(|message| {
            message
                .get("parts")
                .and_then(Value::as_array)
                .map(|parts| parts.len() as u64)
                .unwrap_or(0)
        })
        .sum();
    let part_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_part WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if message_count as usize != messages.len() || part_count as u64 != expected_parts {
        return Ok(false);
    }
    for message in messages {
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let stored: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT type, data FROM session_message WHERE id = ?1 AND session_id = ?2",
                rusqlite::params![message_id, session_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0).ok().flatten(),
                        row.get::<_, Option<String>>(1).ok().flatten(),
                    ))
                },
            )
            .optional()
            .map_err(|error| ExportError::new("IO", error.to_string()))?;
        let Some((stored_type, stored_data)) = stored else {
            return Ok(false);
        };
        let expected_type = message.get("type").and_then(Value::as_str).unwrap_or("");
        if stored_type.as_deref() != Some(expected_type) {
            return Ok(false);
        }
        if let Some(raw) = message.get("data_raw").and_then(Value::as_str) {
            if stored_data.as_deref() != Some(raw) {
                return Ok(false);
            }
        } else {
            let expected = message.get("data").cloned().unwrap_or(Value::Null);
            match stored_data {
                Some(stored) => {
                    let stored_value: Value = serde_json::from_str(&stored).unwrap_or(Value::Null);
                    if stored_value != expected {
                        return Ok(false);
                    }
                }
                None => {
                    if !expected.is_null() {
                        return Ok(false);
                    }
                }
            }
        }
        for part in message
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let ordinal = part.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
            let stored_row: Option<Option<String>> = conn
                .query_row(
                    "SELECT data FROM session_part WHERE message_id = ?1 AND session_id = ?2 \
                     AND ordinal = ?3 AND type = ?4",
                    rusqlite::params![message_id, session_id, ordinal, part_type],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(|error| ExportError::new("IO", error.to_string()))?;
            let Some(stored) = stored_row else {
                return Ok(false);
            };
            if let Some(raw) = part.get("data_raw").and_then(Value::as_str) {
                if stored.as_deref() != Some(raw) {
                    return Ok(false);
                }
            } else if part.get("truncated").and_then(Value::as_bool) == Some(true)
                || part.get("data").map(Value::is_null).unwrap_or(true)
            {
                // A truncated part must be SQL NULL, never the string "null".
                if stored.is_some() {
                    return Ok(false);
                }
            } else {
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let stored_value: Value = serde_json::from_str(&stored).unwrap_or(Value::Null);
                if stored_value != part["data"] {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

fn insert_session(
    conn: &Connection,
    session: &Value,
    session_id: &str,
    project_id: Option<&str>,
) -> Result<(), ExportError> {
    let columns = table_columns(conn, "session_v2");
    let mut pairs: Vec<(&str, rusqlite::types::Value)> =
        vec![("id", rusqlite::types::Value::Text(session_id.to_string()))];
    if columns.iter().any(|column| column == "project_id") {
        pairs.push((
            "project_id",
            rusqlite::types::Value::Text(project_id.unwrap_or_default().to_string()),
        ));
    }
    let mut push = |name: &'static str, value: rusqlite::types::Value| {
        pairs.push((name, value));
    };
    if columns.iter().any(|column| column == "title") {
        push(
            "title",
            rusqlite::types::Value::Text(
                session
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(session_id)
                    .to_string(),
            ),
        );
    }
    if columns.iter().any(|column| column == "directory") {
        if let Some(directory) = session.get("directory").and_then(Value::as_str) {
            push(
                "directory",
                rusqlite::types::Value::Text(directory.to_string()),
            );
        }
    }
    if columns.iter().any(|column| column == "agent") {
        if let Some(agent) = session.get("agent").and_then(Value::as_str) {
            push("agent", rusqlite::types::Value::Text(agent.to_string()));
        }
    }
    if columns.iter().any(|column| column == "model") {
        if let Some(model) = session.get("model") {
            push("model", rusqlite::types::Value::Text(model.to_string()));
        }
    }
    for (name, key) in [("time_created", "created"), ("time_updated", "updated")] {
        if !columns.iter().any(|column| column == name) {
            continue;
        }
        let value = session
            .get("time")
            .and_then(|time| time.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        push(name, rusqlite::types::Value::Integer(value));
    }
    drop(push);
    insert_dynamic(conn, "session_v2", &pairs, false)?;
    Ok(())
}

/// Name-agnostic insert, so restore works against the shipped schema and the
/// narrower synthetic fixtures (which omit project/time columns).
fn insert_dynamic(
    conn: &Connection,
    table: &str,
    pairs: &[(&str, rusqlite::types::Value)],
    replace: bool,
) -> Result<(), ExportError> {
    let names: Vec<&str> = pairs.iter().map(|(name, _)| *name).collect();
    let placeholders: Vec<String> = (1..=pairs.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "{} INTO {table}({}) VALUES ({})",
        if replace {
            "INSERT OR REPLACE"
        } else {
            "INSERT"
        },
        names.join(", "),
        placeholders.join(", ")
    );
    conn.execute(
        &sql,
        rusqlite::params_from_iter(pairs.iter().map(|(_, value)| value)),
    )
    .map_err(|error| ExportError::new("IO", error.to_string()))?;
    Ok(())
}

fn insert_part(
    conn: &Connection,
    message_id: &str,
    session_id: &str,
    ordinal: i64,
    part_type: &str,
    call_id: Option<&str>,
    created: i64,
    updated: i64,
    data: Option<String>,
) -> Result<(), ExportError> {
    let mut pairs: Vec<(&str, rusqlite::types::Value)> = vec![
        (
            "message_id",
            rusqlite::types::Value::Text(message_id.to_string()),
        ),
        (
            "session_id",
            rusqlite::types::Value::Text(session_id.to_string()),
        ),
        ("ordinal", rusqlite::types::Value::Integer(ordinal)),
        ("type", rusqlite::types::Value::Text(part_type.to_string())),
        (
            "data",
            data.map(rusqlite::types::Value::Text)
                .unwrap_or(rusqlite::types::Value::Null),
        ),
    ];
    let columns = table_columns(conn, "session_part");
    if columns.iter().any(|column| column == "call_id") {
        pairs.push((
            "call_id",
            call_id
                .map(|value| rusqlite::types::Value::Text(value.to_string()))
                .unwrap_or(rusqlite::types::Value::Null),
        ));
    }
    if columns.iter().any(|column| column == "time_created") {
        pairs.push(("time_created", rusqlite::types::Value::Integer(created)));
    }
    if columns.iter().any(|column| column == "time_updated") {
        pairs.push(("time_updated", rusqlite::types::Value::Integer(updated)));
    }
    insert_dynamic(conn, "session_part", &pairs, true)
}

fn message_data(message: &Value) -> Result<(Option<String>, bool), ExportError> {
    if let Some(raw) = message.get("data_raw").and_then(Value::as_str) {
        let actual = sha256_hex(raw.as_bytes());
        let expected = message.get("data_sha256").and_then(Value::as_str);
        if expected.is_some() && expected != Some(actual.as_str()) {
            return Err(ExportError::new(
                "HASH_MISMATCH",
                "message data_raw does not match data_sha256",
            ));
        }
        return Ok((Some(raw.to_string()), true));
    }
    match message.get("data") {
        Some(Value::Null) | None => Err(ExportError::new(
            "INVALID_EXPORT",
            "message has no data object or data_raw",
        )),
        Some(value) => Ok((Some(value.to_string()), false)),
    }
}

fn part_data(part: &Value) -> Result<(Option<String>, bool), ExportError> {
    if let Some(raw) = part.get("data_raw").and_then(Value::as_str) {
        let actual = sha256_hex(raw.as_bytes());
        let expected = part.get("data_sha256").and_then(Value::as_str);
        if expected.is_some() && expected != Some(actual.as_str()) {
            return Err(ExportError::new(
                "HASH_MISMATCH",
                "part data_raw does not match data_sha256",
            ));
        }
        return Ok((Some(raw.to_string()), true));
    }
    match part.get("data") {
        Some(Value::Null) if part.get("truncated").and_then(Value::as_bool) == Some(true) => {
            Ok((None, false))
        }
        Some(Value::Null) | None => Err(ExportError::new(
            "INVALID_EXPORT",
            "part has neither data nor a truncated null body",
        )),
        Some(value) => Ok((Some(value.to_string()), false)),
    }
}

fn repair_parts(
    conn: &Connection,
    session_id: &str,
    messages: &[Value],
    _options: &RestoreOptions,
) -> Result<(u64, bool), ExportError> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    // The repair owns the session's part rows: remove any partial set from an
    // earlier import so the verification below sees exactly the export.
    tx.execute(
        "DELETE FROM session_part WHERE session_id = ?1",
        [session_id],
    )
    .map_err(|error| ExportError::new("IO", error.to_string()))?;
    let mut written = 0u64;
    let mut byte_exact = true;
    for message in messages {
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target_type: Option<String> = tx
            .query_row(
                "SELECT type FROM session_message WHERE id = ?1 AND session_id = ?2",
                rusqlite::params![message_id, session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| ExportError::new("IO", error.to_string()))?
            .flatten();
        let Some(target_type) = target_type else {
            return Err(ExportError::new(
                "REPAIR_TARGET_MESSAGE_MISSING",
                format!("target has no message {message_id}; run the official import first"),
            ));
        };
        let expected_type = message.get("type").and_then(Value::as_str).unwrap_or("");
        if target_type != expected_type {
            return Err(ExportError::new(
                "REPAIR_TARGET_MESSAGE_MISMATCH",
                format!(
                    "target message {message_id} has type {target_type}, export has {expected_type}"
                ),
            ));
        }
        let created = message
            .get("time")
            .and_then(|time| time.get("created"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        for part in message
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let (data, exact) = part_data(&part)?;
            byte_exact &= exact;
            let ordinal = part.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
            let part_created = part
                .get("time")
                .and_then(|time| time.get("created"))
                .and_then(Value::as_i64)
                .unwrap_or(created);
            let part_updated = part
                .get("time")
                .and_then(|time| time.get("updated"))
                .and_then(Value::as_i64)
                .unwrap_or(part_created);
            insert_part(
                &tx,
                message_id,
                session_id,
                ordinal,
                part_type,
                part.get("call_id").and_then(Value::as_str),
                part_created,
                part_updated,
                data,
            )?;
            written += 1;
        }
    }
    if !verify_restore(&tx, session_id, messages)? {
        return Err(ExportError::new(
            "REPAIR_VERIFY_FAILED",
            "restored parts do not match the export; transaction rolled back",
        ));
    }
    tx.commit()
        .map_err(|error| ExportError::new("IO", error.to_string()))?;
    Ok((written, byte_exact))
}

/// Resolve `--source` for the session CLI; defaults to the only OpenCode source.
pub fn resolve_source<'a>(
    config: &'a RecallConfig,
    source_id: Option<&str>,
) -> Result<&'a SourceConfig, ExportError> {
    match source_id {
        Some(id) => config
            .sources
            .iter()
            .find(|source| source.source_id == id && source.kind == SourceKind::Opencode)
            .ok_or_else(|| ExportError::new("USAGE", format!("unknown opencode source {id:?}"))),
        None => config
            .sources
            .iter()
            .find(|source| source.kind == SourceKind::Opencode)
            .ok_or_else(|| ExportError::new("USAGE", "no opencode source is configured")),
    }
}

/// Kept for the CLI's default-export path: the same `sanitize_source_id` rule
/// as the index, so exports never escape `cache_root`.
pub fn export_dir(config: &RecallConfig, source: &SourceConfig) -> Option<PathBuf> {
    let root = config.cache_root.as_deref()?;
    Some(
        Path::new(root)
            .join("exports")
            .join(sanitize_source_id(&source.source_id)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_file_identity_is_the_physical_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE t(x INTEGER);").unwrap();
        let by_path = file_id(&path).expect("path identity");
        let by_conn = connection_file_id(&conn).expect("connection identity");
        assert_eq!(by_conn, by_path);
    }

    #[test]
    fn probe_errors_are_not_reported_as_missing_tables() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(probe_table_columns(&conn, "missing").unwrap().is_none());
        assert!(probe_table_columns(&conn, "session_part; broken").is_err());
    }
}
