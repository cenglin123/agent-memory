//! `memory_recent`: the live, index-free session hot layer.
//!
//! This module answers "which interactive sessions were active most recently,
//! and what do their last turns say" straight from the host's own records:
//!
//! * OpenCode: the session database, read-only, bounded by `time_updated` and
//!   by `session_message(session_id, seq)` (never a full message scan);
//! * Claude Code: top-level `<project>/<session>.jsonl` chosen by file mtime,
//!   then its tail read backwards in one bounded window;
//! * Codex: the state database's thread update clock plus the matching
//!   rollout tail.
//!
//! Nothing here reads or writes `cache_root`: there is no index, no vector
//! cache and no file write on this path. Parse/projection rules are not
//! restated either — records go through the same `fulltext::build` projectors
//! the live index uses, so a `tail[].ref` is byte-identical to the ref a
//! `memory_search` hit of the same record would carry and can be handed to
//! `memory_read` unchanged.

use crate::providers::claude::{QueuedDedup, QueuedVerdict};
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{
    codes, search_exit_code, status, status_for_code, status_priority, ErrorEntry, RecallError,
    SourceStatus, WarningEntry, ALL_ROLES, ALL_SESSION_KINDS, CONTRACT_VERSION, ROLE_ASSISTANT,
    ROLE_TOOL, ROLE_USER, SCHEMA_CLAUDE_JSONL_V1, SCHEMA_CODEX_ROLLOUT_V1, SCHEMA_DSH_JSONL,
    SCHEMA_HERMES_SQLITE_V1, SCHEMA_SQLITE_V2, SCHEMA_WORKBUDDY_JSONL_V1, SOURCE_KIND_CLAUDE_CODE,
    SOURCE_KIND_CODEX, SOURCE_KIND_DSH, SOURCE_KIND_HERMES, SOURCE_KIND_OPENCODE,
    SOURCE_KIND_WORKBUDDY, UNIT_KIND_TEXT,
};
use crate::recall::fulltext::build::{
    claude_record_units, codex_files, codex_marker_from_reader, codex_record_units,
    dsh_record_units, opencode_part_units, opencode_units, truncate_chars, workbuddy_record_units,
    BuildError,
};
use crate::recall::fulltext::{
    claude_session_kind_with_entrypoint, codex_session_kind, opencode_session_kind, rfc3339,
    workbuddy_session_kind,
};
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::port::model::map_sqlite_error;
use crate::recall::port::probe::{open_readonly, table_columns};
use crate::recall::port::reader::{rel_from_root, resolve_sqlite};
use crate::recall::port::sqlite_v2::{session_parts, MAX_ROW_BYTES};
use crate::recall::providers::codex::{codex_db_path, codex_storage_dir};
use crate::recall::providers::dsh;
use crate::recall::providers::hermes;
use crate::recall::providers::{port_code, port_detail};
use crate::recall::refs::{Fingerprint, HitRef, Locator};
use crate::recall::search::{
    checked_integer, invalid_type, parse_enum_array, parse_rfc3339_ms, reject_unknown,
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Public contract constants
// ---------------------------------------------------------------------------

/// Request fields, all optional. Unknown keys are rejected.
pub const RECENT_REQUEST_KEYS: [&str; 10] = [
    "sources",
    "session_id",
    "limit",
    "session_kinds",
    "exclude_session_ids",
    "since",
    "tail_turns",
    "tail_roles",
    "max_chars_per_turn",
    "max_bytes",
];

pub const RECENT_DEFAULT_LIMIT: usize = 5;
pub const RECENT_MAX_LIMIT: usize = 20;
pub const RECENT_DEFAULT_TAIL_TURNS: usize = 0;
pub const RECENT_MAX_TAIL_TURNS: usize = 20;
pub const RECENT_DEFAULT_MAX_CHARS: usize = 800;
pub const RECENT_MAX_CHARS: usize = 8_000;
pub const RECENT_DEFAULT_MAX_BYTES: usize = 65_536;
/// The output ceiling is a response budget, so it stays far below a whole
/// transcript; 4 MiB is the largest a 20×20×8 000-character tail can need.
pub const RECENT_MAX_BYTES: usize = 4 * 1024 * 1024;

/// The session-bearing source kinds `memory_recent` enumerates by default.
pub const RECENT_SOURCE_KINDS: [&str; 6] = [
    SOURCE_KIND_OPENCODE,
    SOURCE_KIND_CODEX,
    SOURCE_KIND_CLAUDE_CODE,
    SOURCE_KIND_WORKBUDDY,
    SOURCE_KIND_DSH,
    SOURCE_KIND_HERMES,
];

/// First backwards JSONL window per carrier. Claude Code transcripts carry
/// large bookkeeping records (request snapshots, attachments, images) that can
/// fill a fixed window without a single conversation turn, so the window grows
/// by [`RECENT_TAIL_WINDOW_GROWTH`] until the requested turns and a
/// conversation clock are found, the file start is reached, or
/// [`RECENT_TAIL_WINDOW_MAX_BYTES`] is hit. A still-short tail is disclosed.
pub const RECENT_TAIL_WINDOW_BYTES: u64 = 256 * 1024;
pub const RECENT_TAIL_WINDOW_GROWTH: u64 = 4;
pub const RECENT_TAIL_WINDOW_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// One bounded head window (session metadata, cwd, Claude `entrypoint`).
pub const RECENT_HEAD_WINDOW_BYTES: u64 = 64 * 1024;
/// Candidate factor over `limit` for mtime / page ordered enumeration.
pub const RECENT_CANDIDATE_FACTOR: usize = 4;
pub const RECENT_MIN_CANDIDATES: usize = 8;
/// Page ceiling for the OpenCode session table: every page is a small,
/// `session_v2`-only ordered read, never a message-table scan.
pub const RECENT_MAX_PAGES: usize = 5;
/// `session_message` rows read from the tail of one OpenCode session. Bounded
/// independently of `tail_turns` so a run of tool rows cannot unbound the read.
pub const RECENT_OPENCODE_TAIL_ROWS: usize = 200;

/// The exact tail query production issues. Public so the query-plan test
/// asserts the SQL that actually runs instead of a look-alike.
pub const OPENCODE_TAIL_SQL: &str = "SELECT id, seq, type, time_created, length(data), data \
     FROM session_message \
     WHERE session_id = ?1 AND (data IS NULL OR length(data) <= ?2) \
     ORDER BY seq DESC LIMIT ?3";
pub const OPENCODE_TAIL_PLAN_SQL: &str = "EXPLAIN QUERY PLAN SELECT id, seq, type, \
     time_created, length(data), data FROM session_message \
     WHERE session_id = ?1 AND (data IS NULL OR length(data) <= ?2) \
     ORDER BY seq DESC LIMIT ?3";

// ---------------------------------------------------------------------------
// Request
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RecentRequest {
    /// Configured source ids. `None` means every enabled session-type source.
    pub sources: Option<Vec<String>>,
    /// Only this session. It overrides `session_kinds` (a named session is
    /// wanted whatever its kind) and is looked up directly in every source
    /// instead of inside the newest-first candidate window.
    pub session_id: Option<String>,
    pub limit: usize,
    pub session_kinds: Vec<String>,
    pub exclude_session_ids: Vec<String>,
    pub since_ms: Option<i64>,
    pub tail_turns: usize,
    pub tail_roles: Vec<String>,
    pub max_chars_per_turn: usize,
    pub max_bytes: usize,
    /// Not part of the JSON contract (`parse` always leaves it `false`). The
    /// opening brief sets it to stay inside a hook deadline; it trades two
    /// guarantees for speed:
    /// * JSONL tails are read from one bounded end-of-file window without
    ///   counting the lines before it, so a large transcript costs the window
    ///   and not the file. The tail `ref`s are then NOT valid locators, so
    ///   only a caller that never surfaces refs may set it;
    /// * with `since`, a file-per-session carrier last modified well before
    ///   the threshold is skipped unread (see `since_mtime_floor`).
    pub fast_scan: bool,
}

impl Default for RecentRequest {
    fn default() -> Self {
        RecentRequest {
            sources: None,
            session_id: None,
            limit: RECENT_DEFAULT_LIMIT,
            session_kinds: vec![crate::recall::contract::SESSION_KIND_INTERACTIVE.to_string()],
            exclude_session_ids: Vec::new(),
            since_ms: None,
            tail_turns: RECENT_DEFAULT_TAIL_TURNS,
            tail_roles: vec![
                crate::recall::contract::ROLE_USER.to_string(),
                crate::recall::contract::ROLE_ASSISTANT.to_string(),
            ],
            max_chars_per_turn: RECENT_DEFAULT_MAX_CHARS,
            max_bytes: RECENT_DEFAULT_MAX_BYTES,
            fast_scan: false,
        }
    }
}

impl RecentRequest {
    pub fn parse(value: &Value) -> Result<RecentRequest, RecallError> {
        let map = value
            .as_object()
            .ok_or_else(|| invalid_type("request", "object"))?;
        reject_unknown(map, &RECENT_REQUEST_KEYS, "", Some(map))?;

        let sources = match map.get("sources") {
            None => None,
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    return Err(RecallError::invalid(
                        "sources",
                        "empty_sources",
                        "sources must not be an empty array",
                    ));
                }
                let mut ids = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let Value::String(id) = item else {
                        return Err(invalid_type(&format!("sources[{index}]"), "string"));
                    };
                    if id.is_empty() {
                        return Err(RecallError::invalid(
                            &format!("sources[{index}]"),
                            "empty_source_id",
                            "source ids must not be empty",
                        ));
                    }
                    if ids.iter().any(|existing| existing == id) {
                        return Err(RecallError::invalid(
                            &format!("sources[{index}]"),
                            "duplicate_source_id",
                            "sources must not repeat a source_id",
                        ));
                    }
                    ids.push(id.clone());
                }
                Some(ids)
            }
            Some(_) => return Err(invalid_type("sources", "array")),
        };

        let session_id = match map.get("session_id") {
            None => None,
            Some(Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
            Some(Value::String(_)) => {
                return Err(RecallError::invalid(
                    "session_id",
                    "empty_value",
                    "session_id must not be empty",
                ))
            }
            Some(_) => return Err(invalid_type("session_id", "string")),
        };

        let limit = match map.get("limit") {
            None => RECENT_DEFAULT_LIMIT,
            Some(value) => match checked_integer(value, "limit", 1, RECENT_MAX_LIMIT as i64) {
                Ok(limit) => limit,
                Err(_) => {
                    return Err(RecallError::invalid(
                        "limit",
                        "out_of_range",
                        crate::call_surface::recent_limit_message(value.as_i64()),
                    ))
                }
            },
        };
        let session_kinds = parse_enum_array(
            map.get("session_kinds"),
            "session_kinds",
            &ALL_SESSION_KINDS,
            "memory_recent",
            "session_kinds",
        )?
        .unwrap_or_else(|| vec![crate::recall::contract::SESSION_KIND_INTERACTIVE.to_string()]);

        let exclude_session_ids = match map.get("exclude_session_ids") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    return Err(RecallError::invalid(
                        "exclude_session_ids",
                        "empty_array",
                        "exclude_session_ids must not be empty",
                    ));
                }
                let mut ids = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let Value::String(id) = item else {
                        return Err(invalid_type(
                            &format!("exclude_session_ids[{index}]"),
                            "string",
                        ));
                    };
                    if id.trim().is_empty() {
                        return Err(RecallError::invalid(
                            &format!("exclude_session_ids[{index}]"),
                            "empty_value",
                            "exclude_session_ids values must not be empty",
                        ));
                    }
                    if ids.iter().any(|existing| existing == id) {
                        return Err(RecallError::invalid(
                            &format!("exclude_session_ids[{index}]"),
                            "duplicate_value",
                            "exclude_session_ids must not repeat a value",
                        ));
                    }
                    ids.push(id.clone());
                }
                ids
            }
            Some(_) => return Err(invalid_type("exclude_session_ids", "array")),
        };

        let since_ms = parse_rfc3339_ms(map.get("since"), "since")?;
        let tail_turns = match map.get("tail_turns") {
            None => RECENT_DEFAULT_TAIL_TURNS,
            Some(value) => checked_integer(value, "tail_turns", 0, RECENT_MAX_TAIL_TURNS as i64)?,
        };
        let tail_roles = parse_enum_array(
            map.get("tail_roles"),
            "tail_roles",
            &ALL_ROLES,
            "memory_recent",
            "tail_roles",
        )?
        .unwrap_or_else(|| {
            vec![
                crate::recall::contract::ROLE_USER.to_string(),
                crate::recall::contract::ROLE_ASSISTANT.to_string(),
            ]
        });
        let max_chars_per_turn = match map.get("max_chars_per_turn") {
            None => RECENT_DEFAULT_MAX_CHARS,
            Some(value) => {
                checked_integer(value, "max_chars_per_turn", 1, RECENT_MAX_CHARS as i64)?
            }
        };
        let max_bytes = match map.get("max_bytes") {
            None => RECENT_DEFAULT_MAX_BYTES,
            Some(value) => checked_integer(value, "max_bytes", 1, RECENT_MAX_BYTES as i64)?,
        };

        Ok(RecentRequest {
            sources,
            session_id,
            limit,
            session_kinds,
            exclude_session_ids,
            since_ms,
            tail_turns,
            tail_roles,
            max_chars_per_turn,
            max_bytes,
            fast_scan: false,
        })
    }

    fn wants_kind(&self, kind: &str) -> bool {
        if self.session_id.is_some() {
            return true;
        }
        self.session_kinds.iter().any(|value| value == kind)
    }

    fn wants_role(&self, role: &str) -> bool {
        self.tail_roles.iter().any(|value| value == role)
    }

    fn excluded(&self, session_id: &str) -> bool {
        self.exclude_session_ids
            .iter()
            .any(|value| value == session_id)
    }
}

// ---------------------------------------------------------------------------
// Response
// ---------------------------------------------------------------------------

/// One tail entry. `ref` is the frozen `memory_read` reference shape.
#[derive(Debug, Clone, Serialize)]
pub struct RecentTailTurn {
    pub role: &'static str,
    pub timestamp: Option<String>,
    pub text: String,
    pub truncated: bool,
    /// Addresses the first row of the turn when the preview spans multiple rows.
    #[serde(rename = "ref")]
    pub reference: HitRef,
    /// Further rows represented in the preview, ordered after `ref`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_refs: Vec<HitRef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentSession {
    /// Configured source id (`source_status[].source_id`), so a caller can
    /// point `memory_search.sources` at the same value.
    pub source: String,
    pub session_id: String,
    pub session_kind: &'static str,
    pub title: Option<String>,
    pub cwd: Option<String>,
    /// The same instant in UTC (`Z`), from the source's own session clock.
    pub last_activity_at: Option<String>,
    /// The same instant in the host's local zone, seconds precision with the
    /// numeric offset, e.g. `2026-11-06T23:57:38+08:00`. Read this when
    /// telling a person when the session was last active.
    pub last_activity_local: Option<String>,
    /// The session clock at full precision. Not serialized: the rendered
    /// stamps are cut to seconds, so a caller that merges sessions from
    /// several responses orders them by this instead.
    #[serde(skip)]
    pub last_activity_ms: Option<i64>,
    pub tail: Vec<RecentTailTurn>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentResponse {
    pub contract_version: u32,
    pub sessions: Vec<RecentSession>,
    pub source_status: Vec<SourceStatus>,
    pub errors: Vec<ErrorEntry>,
    pub warnings: Vec<WarningEntry>,
    #[serde(skip)]
    pub exit_code: i32,
}

impl RecentResponse {
    pub fn request_failure(error: &RecallError) -> Self {
        RecentResponse {
            contract_version: CONTRACT_VERSION,
            sessions: Vec::new(),
            source_status: Vec::new(),
            errors: vec![ErrorEntry {
                code: error.code,
                message: error.message.clone(),
                source_id: None,
            }],
            warnings: Vec::new(),
            exit_code: error.exit_code(),
        }
    }

    /// The serialized envelope, ready for the CLI / MCP transports.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("recent response serializes")
    }
}

/// Execution options shared with the CLI / MCP wrapper.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecentOptions {
    /// `--strict-snapshot` copies a source root; `memory_recent` reads live
    /// carriers in place and refuses instead of silently ignoring the flag.
    pub strict_snapshot: bool,
    /// Fixed UTC offset in minutes for `last_activity_local`. `None` means the
    /// host's local zone (`chrono::Local`), which is the production path; the
    /// hook's `--utc-offset` only ever sets this for byte-stable tests.
    pub utc_offset_minutes: Option<i32>,
}

// ---------------------------------------------------------------------------
// Internal model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RawTurn {
    role: &'static str,
    timestamp_ms: i64,
    text: String,
    truncated: bool,
    reference: HitRef,
    additional_refs: Vec<HitRef>,
}

#[derive(Debug, Clone)]
struct Candidate {
    // File-backed sessions must match the carrier of a pointer hit too.
    carrier: Option<String>,
    consistent_identity: bool,
    source_id: String,
    session_id: String,
    session_kind: &'static str,
    title: Option<String>,
    cwd: Option<String>,
    last_activity_ms: Option<i64>,
    tail: Vec<RawTurn>,
}

impl Candidate {
    fn to_recent(&self, utc_offset_minutes: Option<i32>) -> RecentSession {
        RecentSession {
            source: self.source_id.clone(),
            session_id: self.session_id.clone(),
            session_kind: self.session_kind,
            title: self.title.clone(),
            cwd: self.cwd.clone(),
            last_activity_at: self.last_activity_ms.and_then(rfc3339),
            last_activity_local: self
                .last_activity_ms
                .and_then(|ms| local_rfc3339(ms, utc_offset_minutes)),
            last_activity_ms: self.last_activity_ms,
            tail: self
                .tail
                .iter()
                .map(|turn| RecentTailTurn {
                    role: turn.role,
                    timestamp: rfc3339(turn.timestamp_ms),
                    text: turn.text.clone(),
                    truncated: turn.truncated,
                    reference: turn.reference.clone(),
                    additional_refs: turn.additional_refs.clone(),
                })
                .collect(),
        }
    }
}

/// One source's contribution: candidates plus the frozen status triple.
struct Collected {
    source_id: String,
    status: &'static str,
    code: Option<&'static str>,
    detail: Option<Value>,
    message: Option<String>,
    sessions: Vec<Candidate>,
    scanned_candidates: u64,
    warnings: Vec<WarningEntry>,
}

impl Collected {
    fn new(source_id: &str, status_value: &'static str) -> Self {
        Collected {
            source_id: source_id.to_string(),
            status: status_value,
            code: None,
            detail: None,
            message: None,
            sessions: Vec::new(),
            scanned_candidates: 0,
            warnings: Vec::new(),
        }
    }

    fn unconfigured(source_id: &str, configured_session_sources: &[String]) -> Self {
        let corrected = configured_session_sources
            .first()
            .map(|valid| serde_json::json!({"sources": [valid]}));
        Collected {
            source_id: source_id.to_string(),
            status: status::UNCONFIGURED,
            code: Some(codes::SOURCE_NOT_CONFIGURED),
            detail: None,
            message: Some(crate::call_surface::unknown_source_message(
                None,
                configured_session_sources,
                "session sources",
                corrected.as_ref(),
            )),
            sessions: Vec::new(),
            scanned_candidates: 0,
            warnings: Vec::new(),
        }
    }

    fn unsupported(source_id: &str, reason: &str, message: String) -> Self {
        Collected {
            source_id: source_id.to_string(),
            status: status::UNSUPPORTED,
            code: Some(codes::SCHEMA_UNSUPPORTED),
            detail: Some(json!({ "reason": reason })),
            message: Some(message),
            sessions: Vec::new(),
            scanned_candidates: 0,
            warnings: Vec::new(),
        }
    }

    fn unavailable(source_id: &str, code: &'static str, reason: &str, message: String) -> Self {
        Collected {
            source_id: source_id.to_string(),
            status: status_for_code(code),
            code: Some(code),
            detail: Some(json!({ "reason": reason })),
            message: Some(message),
            sessions: Vec::new(),
            scanned_candidates: 0,
            warnings: Vec::new(),
        }
    }

    fn from_port(source_id: &str, error: &crate::recall::port::PortError) -> Self {
        let code = port_code(error);
        Collected {
            source_id: source_id.to_string(),
            status: status_for_code(code),
            code: Some(code),
            detail: port_detail(error),
            message: Some(error.message()),
            sessions: Vec::new(),
            scanned_candidates: 0,
            warnings: Vec::new(),
        }
    }

    fn exit_status(&self) -> &'static str {
        self.status
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn memory_recent(config: &RecallConfig, request: &RecentRequest) -> RecentResponse {
    memory_recent_with(config, request, &RecentOptions::default())
}

pub fn memory_recent_with(
    config: &RecallConfig,
    request: &RecentRequest,
    options: &RecentOptions,
) -> RecentResponse {
    recent_inner(config, request, options, Audience::Manual)
}

enum Audience<'a> {
    Manual,
    Automatic(Option<&'a HitRef>),
}

pub(crate) fn automatic_recent_with(
    config: &RecallConfig,
    request: &RecentRequest,
    options: &RecentOptions,
    expected: Option<&HitRef>,
) -> RecentResponse {
    if config.version < super::config::CONFIG_VERSION_V3 {
        return memory_recent_with(config, request, options);
    }
    recent_inner(config, request, options, Audience::Automatic(expected))
}

/// Bounded live inventory. None leaves a trusted local provider unrestricted;
/// Some(empty) means no session can participate in automatic retrieval.
pub(crate) fn automatic_session_ids(
    config: &RecallConfig,
    source_id: &str,
) -> Option<std::collections::BTreeSet<String>> {
    automatic_session_ids_with_budget(config, source_id, DSH_POINTER_BYTES)
}

fn automatic_session_ids_with_budget(
    config: &RecallConfig,
    source_id: &str,
    dsh_bytes: usize,
) -> Option<std::collections::BTreeSet<String>> {
    if config.version < super::config::CONFIG_VERSION_V3 {
        return None;
    }
    let Some(source) = config.source(source_id) else {
        return Some(Default::default());
    };
    if !config.automatic_recall.project_scoped(source_id) && source.kind != SourceKind::Codex {
        return None;
    }
    let mapped_dsh =
        source.kind == SourceKind::Dsh && !config.automatic_recall.local_pointer(source_id);
    if mapped_dsh {
        // A large unrelated project may exhaust the global veto registry.
        // Fall back to the original project window, never to Live.
        if let Some(ids) = mapped_dsh_ids(source, &config.automatic_recall, dsh_bytes) {
            return Some(ids);
        }
    }
    let request = RecentRequest {
        sources: Some(vec![source_id.to_string()]),
        session_kinds: crate::recall::contract::ALL_SESSION_KINDS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        limit: AUTOMATIC_SCAN_LIMIT,
        ..RecentRequest::default()
    };
    let inventory = automatic_recent_with(config, &request, &RecentOptions::default(), None);
    // A full scan window cannot prove that an older rival is absent.
    // Only sources previously searched as Live may fall back to Live.
    if source.kind != SourceKind::Codex && config.automatic_recall.local_pointer(source_id) {
        let complete = inventory
            .source_status
            .first()
            .and_then(|s| s.detail.as_ref())
            .is_some_and(|detail| {
                detail["coverage_complete"] == true
                    && detail["scanned_candidates"]
                        .as_u64()
                        .is_some_and(|n| n < AUTOMATIC_SCAN_LIMIT as u64)
            });
        if !complete {
            return None;
        }
    }
    if mapped_dsh {
        let mut remaining = dsh_bytes.saturating_sub(1);
        for session in &inventory.sessions {
            if !charge_dsh_id(&mut remaining, &session.session_id) {
                return Some(Default::default());
            }
        }
    }
    Some(
        inventory
            .sessions
            .into_iter()
            .map(|s| s.session_id)
            .collect(),
    )
}

// Upper bound for one automatic inventory, independent of the presentation limit.
const AUTOMATIC_SCAN_LIMIT: usize = 400;

fn recent_inner(
    config: &RecallConfig,
    request: &RecentRequest,
    options: &RecentOptions,
    audience: Audience<'_>,
) -> RecentResponse {
    let revoked = || {
        RecentResponse::request_failure(&RecallError::new(
            codes::SOURCE_NOT_CONFIGURED,
            "source configuration changed or is unavailable, reload before querying",
        ))
    };
    if !config.still_current() {
        return revoked();
    }
    let result = recent_snapshot(config, request, options, audience);
    if config.still_current() {
        result
    } else {
        revoked()
    }
}

fn recent_snapshot(
    config: &RecallConfig,
    request: &RecentRequest,
    options: &RecentOptions,
    audience: Audience<'_>,
) -> RecentResponse {
    if options.strict_snapshot {
        return RecentResponse::request_failure(&RecallError::new(
            codes::DB_UNAVAILABLE,
            "--strict-snapshot is not supported for memory_recent: the hot layer reads \
             live carriers in place",
        ));
    }

    let mut configured_session_sources: Vec<String> = config
        .enabled_sources()
        .into_iter()
        .filter(|id| {
            config
                .source(id)
                .map(|source| RECENT_SOURCE_KINDS.contains(&source.kind.as_str()))
                .unwrap_or(false)
        })
        .collect();
    // The names are echoed in `SOURCE_NOT_CONFIGURED`, so keep them ordered and
    // stable instead of following configuration order.
    configured_session_sources.sort();

    let requested: Vec<String> = match &request.sources {
        Some(ids) => ids.clone(),
        None => configured_session_sources.clone(),
    };

    // Resolve unknown, disabled, and unsupported source IDs inline (zero OS
    // threads spawned for invalid IDs), then fan out valid enabled session
    // sources across at most 8 bounded worker threads and merge in exact
    // request order (`W1-F19`).
    const MAX_RECENT_WORKERS: usize = 8;
    let mut slots: Vec<Option<Collected>> = (0..requested.len()).map(|_| None).collect();
    let mut valid_work: Vec<(usize, &SourceConfig)> = Vec::new();
    for (index, source_id) in requested.iter().enumerate() {
        match config.source(source_id) {
            Some(source) if source.enabled => {
                if !RECENT_SOURCE_KINDS.contains(&source.kind.as_str()) {
                    slots[index] = Some(Collected::unsupported(
                        source_id,
                        "not_a_session_source",
                        format!(
                            "source {source_id} has kind {}; memory_recent only enumerates \
                             opencode, codex, claude_code, workbuddy, dsh and hermes sessions",
                            source.kind.as_str()
                        ),
                    ));
                } else {
                    valid_work.push((index, source));
                }
            }
            _ => {
                slots[index] = Some(Collected::unconfigured(
                    source_id,
                    &configured_session_sources,
                ));
            }
        }
    }
    let automatic = matches!(audience, Audience::Automatic(_)).then_some(&config.automatic_recall);
    if valid_work.len() <= 1 {
        for (index, source) in valid_work {
            slots[index] = Some(collect_source(source, request, automatic));
        }
    } else {
        let worker_count = valid_work.len().min(MAX_RECENT_WORKERS);
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let results: std::sync::Mutex<Vec<(usize, Collected)>> =
            std::sync::Mutex::new(Vec::with_capacity(valid_work.len()));
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let work = &valid_work;
                let next_idx = &next_idx;
                let results = &results;
                handles.push(scope.spawn(move || loop {
                    let pos = next_idx.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if pos >= work.len() {
                        break;
                    }
                    let (orig_index, source) = work[pos];
                    let collected = collect_source(source, request, automatic);
                    results
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((orig_index, collected));
                }));
            }
            for handle in handles {
                if let Err(payload) = handle.join() {
                    std::panic::resume_unwind(payload);
                }
            }
        });
        for (index, collected) in results
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            slots[index] = Some(collected);
        }
    }
    let mut outcomes: Vec<Collected> = slots
        .into_iter()
        .map(|slot| slot.expect("every requested source resolved"))
        .collect();
    for collected in outcomes.iter_mut() {
        if let Audience::Automatic(expected) = audience {
            // Reject ambiguous identities before visibility filtering, so an
            // unapproved twin cannot borrow an approved session's metadata.
            let mut ids = HashSet::new();
            let mut duplicates = HashSet::new();
            for candidate in &collected.sessions {
                if !ids.insert(candidate.session_id.clone()) {
                    duplicates.insert(candidate.session_id.clone());
                }
            }
            collected.sessions.retain_mut(|candidate| {
                candidate.consistent_identity
                    && !candidate.session_id.is_empty()
                    && super::brief::sanitize_fenced_text(&candidate.session_id)
                        == candidate.session_id
                    && super::brief::sanitize_fenced_text(&candidate.source_id)
                        == candidate.source_id
                    && !duplicates.contains(&candidate.session_id)
                    && candidate.source_id == collected.source_id
                    && expected.is_none_or(|hit| {
                        hit.source_id == candidate.source_id
                            && hit.locator.session_id.as_ref() == Some(&candidate.session_id)
                            && candidate
                                .carrier
                                .as_ref()
                                .is_none_or(|path| path == &hit.rel_path)
                    })
                    && config
                        .automatic_recall
                        .authorize(&candidate.source_id, &mut candidate.cwd)
            });
        }
        if collected.status == status::OK || collected.status == status::PARTIAL {
            let coverage_complete = collected.status == status::OK;
            collected.detail = Some(coverage_detail(
                &collected.detail,
                &collected.sessions,
                collected.scanned_candidates,
                coverage_complete,
            ));
            if collected.sessions.is_empty() && coverage_complete {
                collected.status = status::EMPTY;
            }
        }
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut warnings: Vec<WarningEntry> = config.unsupported_source_warnings("recent");
    warnings.extend(config.unsupported_key_warnings("recent"));
    for outcome in &outcomes {
        candidates.extend(outcome.sessions.iter().cloned());
        warnings.extend(outcome.warnings.iter().cloned());
    }

    candidates.sort_by(|left, right| {
        right
            .last_activity_ms
            .unwrap_or(0)
            .cmp(&left.last_activity_ms.unwrap_or(0))
            .then_with(|| left.source_id.cmp(&right.source_id))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    candidates.truncate(request.limit);

    apply_budget(&mut candidates, request.max_bytes, &mut warnings);

    // Status array: priority, then configuration order, then request order.
    let mut order: Vec<usize> = (0..outcomes.len()).collect();
    order.sort_by_key(|index| {
        (
            status_priority(outcomes[*index].exit_status()),
            config
                .source_order_index(&outcomes[*index].source_id)
                .unwrap_or(usize::MAX),
            *index,
        )
    });

    let source_status: Vec<SourceStatus> = order
        .iter()
        .map(|index| {
            let outcome = &outcomes[*index];
            let mut entry = SourceStatus::new(outcome.source_id.clone(), outcome.exit_status());
            if let Some(code) = outcome.code {
                entry = entry.with_code(code);
            }
            if let Some(detail) = &outcome.detail {
                entry = entry.with_detail(detail.clone());
            }
            entry
        })
        .collect();

    let errors: Vec<ErrorEntry> = order
        .iter()
        .filter_map(|index| {
            let outcome = &outcomes[*index];
            if !crate::recall::contract::is_error_status(outcome.exit_status()) {
                return None;
            }
            Some(ErrorEntry {
                code: outcome.code.unwrap_or(codes::INVALID_REQUEST),
                message: outcome
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("source {}", outcome.exit_status())),
                source_id: Some(outcome.source_id.clone()),
            })
        })
        .collect();

    let statuses: Vec<&str> = outcomes
        .iter()
        .map(|outcome| outcome.exit_status())
        .collect();
    let exit_code = search_exit_code(!candidates.is_empty(), &statuses);

    RecentResponse {
        contract_version: CONTRACT_VERSION,
        sessions: candidates
            .iter()
            .map(|candidate| candidate.to_recent(options.utc_offset_minutes))
            .collect(),
        source_status,
        errors,
        warnings,
        exit_code,
    }
}

fn coverage_detail(
    current: &Option<Value>,
    sessions: &[Candidate],
    scanned_candidates: u64,
    coverage_complete: bool,
) -> Value {
    let mut detail = match current.clone() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut coverage = match detail.remove("coverage") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    // Accepted candidates, not the total number of rows in the source store.
    coverage.insert("sessions_total".into(), json!(sessions.len() as u64));
    detail.insert("coverage".into(), Value::Object(coverage));
    detail.insert("coverage_complete".into(), json!(coverage_complete));
    detail.insert("scanned_candidates".into(), json!(scanned_candidates));
    Value::Object(detail)
}

fn collect_source(
    source: &SourceConfig,
    request: &RecentRequest,
    automatic: Option<&super::automatic::AutomaticRecall>,
) -> Collected {
    let project_policy = automatic.filter(|p| p.project_scoped(&source.source_id));
    // Keep the provider's scan budget independent of the output quota.
    // File inventories expose up to 4x this many candidates, bounded at 400.
    let scan;
    let request = if project_policy.is_some()
        && request.session_id.is_none()
        && matches!(
            source.kind,
            SourceKind::ClaudeCode | SourceKind::Dsh | SourceKind::Workbuddy
        ) {
        scan = RecentRequest {
            limit: AUTOMATIC_SCAN_LIMIT / RECENT_CANDIDATE_FACTOR,
            ..request.clone()
        };
        &scan
    } else {
        request
    };
    match source.kind {
        SourceKind::Opencode => collect_opencode(source, request, project_policy),
        SourceKind::Codex => collect_codex(source, request, automatic),
        SourceKind::ClaudeCode => collect_claude(source, request),
        SourceKind::Workbuddy => collect_workbuddy(source, request, automatic.is_some()),
        SourceKind::Dsh => collect_dsh(source, request, automatic),
        SourceKind::Hermes => collect_hermes(source, request, project_policy),
        SourceKind::Kb
        | SourceKind::Device
        | SourceKind::Docs
        | SourceKind::Memfiles
        | SourceKind::HostInstr
        | SourceKind::Archive => Collected::unsupported(
            &source.source_id,
            "not_a_session_source",
            format!(
                "source {} has kind {}; memory_recent only enumerates session sources",
                source.source_id,
                source.kind.as_str()
            ),
        ),
    }
}

// ---------------------------------------------------------------------------
// OpenCode (SQLite V2)
// ---------------------------------------------------------------------------

fn collect_opencode(
    source: &SourceConfig,
    request: &RecentRequest,
    project_policy: Option<&super::automatic::AutomaticRecall>,
) -> Collected {
    let root = Path::new(&source.root);
    let carrier = match resolve_sqlite(root, &source.root, source.db.as_deref()) {
        Ok(Some(carrier)) => carrier,
        Ok(None) => {
            return Collected::unavailable(
                &source.source_id,
                codes::DB_UNAVAILABLE,
                "database_missing",
                format!(
                    "opencode database is not available under {}",
                    root.display()
                ),
            )
        }
        Err(error) => return Collected::from_port(&source.source_id, &error),
    };
    if carrier.probe.generation != SCHEMA_SQLITE_V2 {
        return Collected::unsupported(
            &source.source_id,
            "recent_requires_sqlite_v2",
            format!(
                "memory_recent reads session_v2/session_message; this database probes as {}",
                carrier.probe.generation
            ),
        );
    }
    let conn = match open_readonly(&carrier.path) {
        Ok(conn) => conn,
        Err(error) => return Collected::from_port(&source.source_id, &error),
    };
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let _ = conn.execute_batch("PRAGMA query_only = ON;");
    let tail_indexed = opencode_tail_is_indexed(&conn);
    let has_parts = match session_parts::available(&conn) {
        Ok(available) => available,
        Err(error) => return Collected::from_port(&source.source_id, &map_sqlite_error(error)),
    };
    // `session_part`'s optional columns are a property of the database, not of
    // a message: probe them once per connection instead of once per assistant
    // message.
    let part_columns = if has_parts {
        session_parts::columns(&conn).unwrap_or_default()
    } else {
        session_parts::Columns::default()
    };

    let parent_expr = if carrier.probe.parent_id_available {
        "parent_id"
    } else {
        "NULL"
    };
    let sessions_sql = format!(
        "SELECT id, title, directory, {parent_expr}, time_updated FROM session_v2 \
         WHERE (?3 IS NULL OR id = ?3) \
         ORDER BY time_updated DESC, id ASC LIMIT ?1 OFFSET ?2"
    );

    let page = if project_policy.is_some() {
        AUTOMATIC_SCAN_LIMIT / RECENT_MAX_PAGES
    } else {
        (request.limit * RECENT_CANDIDATE_FACTOR).max(RECENT_MIN_CANDIDATES)
    };
    let mut collected = Collected::new(&source.source_id, status::OK);
    let mut accepted: Vec<Candidate> = Vec::new();
    let mut offset = 0usize;
    let mut unreadable = 0u64;
    let mut considered = 0u64;

    for _page in 0..RECENT_MAX_PAGES {
        if accepted.len() >= request.limit {
            break;
        }
        let mut statement = match conn.prepare(&sessions_sql) {
            Ok(statement) => statement,
            Err(error) => {
                let error = crate::recall::port::model::map_sqlite_error(error);
                return Collected::from_port(&source.source_id, &error);
            }
        };
        let rows = statement.query_map(
            rusqlite::params![page as i64, offset as i64, request.session_id.as_deref()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                ))
            },
        );
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                let error = crate::recall::port::model::map_sqlite_error(error);
                return Collected::from_port(&source.source_id, &error);
            }
        };
        let mut seen_this_page = 0usize;
        for row in rows {
            let (session_id, title, cwd, parent_id, time_updated) = match row {
                Ok(row) => row,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            seen_this_page += 1;
            considered += 1;
            let session_kind = opencode_session_kind(parent_id.as_deref(), title.as_deref());
            let last_activity_ms = (time_updated > 0).then_some(time_updated);
            if !wanted(&session_id, session_kind, last_activity_ms, request) {
                continue;
            }
            if project_policy.is_some_and(|p| !p.authorize(&source.source_id, &mut cwd.clone())) {
                continue;
            }
            let tail = opencode_tail(
                &conn,
                has_parts,
                part_columns,
                source,
                &carrier.rel_path,
                &session_id,
                title.as_deref(),
                session_kind,
                request,
            );
            accepted.push(Candidate {
                carrier: None,
                consistent_identity: true,
                source_id: source.source_id.clone(),
                session_id,
                session_kind,
                title: title.filter(|value| !value.is_empty()),
                cwd: cwd.filter(|value| !value.is_empty()),
                last_activity_ms,
                tail,
            });
            if accepted.len() >= request.limit {
                break;
            }
        }
        if seen_this_page < page {
            break;
        }
        offset += seen_this_page;
    }

    if unreadable > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::RECORD_SKIPPED);
        collected.message = Some(format!(
            "opencode session rows could not be read (unreadable={unreadable})"
        ));
    }
    let mut detail = Map::new();
    detail.insert(
        "coverage".into(),
        json!({ "sessions_considered": considered }),
    );
    if !tail_indexed {
        // The database has no usable `(session_id, seq)` index: the tail read
        // is still row-capped, but it is no longer an index range. Disclose it
        // instead of claiming a bound the schema cannot back.
        detail.insert("reason".into(), json!("tail_query_unindexed"));
    }
    collected.detail = Some(Value::Object(detail));
    collected.scanned_candidates = considered;
    collected.sessions = accepted;
    collected
}

/// Whether the tail query resolves to an index range on this database. A
/// missing `(session_id, seq)` index turns a plan into `SCAN session_message`;
/// the caller discloses that instead of pretending the read is bounded.
fn opencode_tail_is_indexed(conn: &rusqlite::Connection) -> bool {
    let Ok(mut statement) = conn.prepare(OPENCODE_TAIL_PLAN_SQL) else {
        return false;
    };
    let rows = statement.query_map(
        rusqlite::params!["", MAX_ROW_BYTES as i64, RECENT_OPENCODE_TAIL_ROWS as i64],
        |row| row.get::<_, String>(3),
    );
    let Ok(rows) = rows else {
        return false;
    };
    for detail in rows.flatten() {
        if detail.contains("SCAN session_message") {
            return false;
        }
    }
    true
}

fn opencode_tail(
    conn: &rusqlite::Connection,
    has_parts: bool,
    part_columns: session_parts::Columns,
    source: &SourceConfig,
    rel_path: &str,
    session_id: &str,
    title: Option<&str>,
    session_kind: &'static str,
    request: &RecentRequest,
) -> Vec<RawTurn> {
    if request.tail_turns == 0 {
        return Vec::new();
    }
    let mut statement = match conn.prepare(OPENCODE_TAIL_SQL) {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let rows = match statement.query_map(
        rusqlite::params![
            session_id,
            MAX_ROW_BYTES as i64,
            RECENT_OPENCODE_TAIL_ROWS as i64
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            ))
        },
    ) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    let mut turns: Vec<RawTurn> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    'rows: for row in rows {
        let Ok((message_id, message_type, time_created, data, data_len)) = row else {
            continue;
        };
        // Only conversation turns. `synthetic` rows carry instruction files the
        // host injected (AGENTS.md and the like), `system` rows host notices;
        // `compaction`, `idle` and the `*-switched` rows are bookkeeping.
        if !matches!(message_type.as_deref(), Some("user") | Some("assistant")) {
            continue;
        }
        let Some(data) = data else { continue };
        if data_len as u64 > MAX_ROW_BYTES {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if !value.is_object() || crate::recall::port::project::is_injected(&value) {
            continue;
        }
        if has_parts
            && request.wants_role(ROLE_ASSISTANT)
            && session_parts::is_fallback(message_type.as_deref().unwrap_or(""), &value)
        {
            if let Some(turn) = opencode_part_turn(
                conn,
                part_columns,
                source,
                rel_path,
                session_id,
                &message_id,
                title.unwrap_or(session_id),
                session_kind,
                time_created,
                request.max_chars_per_turn,
            ) {
                turns.push(turn);
                if turns.len() >= request.tail_turns {
                    break;
                }
            }
            continue;
        }
        let row_sha256 = if request.fast_scan {
            String::new()
        } else {
            sha256_hex(data.as_bytes())
        };
        let units = opencode_units(
            session_id,
            &message_id,
            title.unwrap_or(session_id),
            session_kind,
            rel_path,
            time_created,
            message_type.as_deref().unwrap_or(""),
            &row_sha256,
            &value,
            0,
            None,
            None,
        );
        for unit in units.iter().rev() {
            // Reasoning never becomes a recent turn; inline tool units keep
            // their existing `tail_roles:["tool"]` behavior.
            if unit.kind == crate::recall::contract::UNIT_KIND_REASONING {
                continue;
            }
            let role = if unit.kind == UNIT_KIND_TEXT {
                unit.role
            } else {
                ROLE_TOOL
            };
            if !request.wants_role(role) {
                continue;
            }
            if !seen.insert(format!("{}|{}", unit.locator.compact_json(), unit.kind)) {
                continue;
            }
            turns.push(raw_turn(
                source,
                SOURCE_KIND_OPENCODE,
                SCHEMA_SQLITE_V2,
                rel_path,
                unit,
                request.max_chars_per_turn,
            ));
            if turns.len() >= request.tail_turns {
                break 'rows;
            }
        }
    }
    turns.reverse();
    turns
}

/// Recent counts one assistant message as one turn, but each source row
/// retains its own readback ref, just as it does in the full-text index.
#[allow(clippy::too_many_arguments)]
fn opencode_part_turn(
    conn: &rusqlite::Connection,
    part_columns: session_parts::Columns,
    source: &SourceConfig,
    rel_path: &str,
    session_id: &str,
    message_id: &str,
    title: &str,
    session_kind: &'static str,
    time_created: i64,
    max_chars: usize,
) -> Option<RawTurn> {
    let mut turn: Option<RawTurn> = None;
    let mut remaining = max_chars;
    let cols = part_columns;
    session_parts::visit_message(
        conn,
        cols,
        session_id,
        message_id,
        session_parts::Policy::TextOnly,
        |part| {
            let Some(unit) = opencode_part_units(
                session_id,
                message_id,
                title,
                session_kind,
                rel_path,
                time_created,
                &part,
                "assistant",
                0,
                None,
                None,
            )
            .into_iter()
            .find(|unit| unit.kind == crate::recall::contract::UNIT_KIND_TEXT) else {
                return true;
            };
            // Use the same blank-line separator as SessionMessage's text projection.
            const SEPARATOR: &str = "\n\n";
            if let Some(acc) = &mut turn {
                if remaining <= SEPARATOR.len() {
                    acc.truncated = true;
                    return false;
                }
                let next = raw_turn(
                    source,
                    SOURCE_KIND_OPENCODE,
                    SCHEMA_SQLITE_V2,
                    rel_path,
                    &unit,
                    remaining - SEPARATOR.len(),
                );
                remaining -= SEPARATOR.len() + next.text.chars().count();
                acc.text.push_str(SEPARATOR);
                acc.text.push_str(&next.text);
                acc.additional_refs.push(next.reference);
                acc.truncated = next.truncated;
                !acc.truncated
            } else {
                let first = raw_turn(
                    source,
                    SOURCE_KIND_OPENCODE,
                    SCHEMA_SQLITE_V2,
                    rel_path,
                    &unit,
                    remaining,
                );
                remaining -= first.text.chars().count();
                let keep_reading = !first.truncated;
                turn = Some(first);
                keep_reading
            }
        },
    )
    .ok()?;
    turn
}

// ---------------------------------------------------------------------------
// Claude Code (top-level JSONL transcripts)
// ---------------------------------------------------------------------------

fn collect_claude(source: &SourceConfig, request: &RecentRequest) -> Collected {
    let root = Path::new(&source.root);
    let mut files: Vec<(String, PathBuf, i64)> = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            return Collected::unavailable(
                &source.source_id,
                codes::SOURCE_ROOT_INVALID,
                "root_unreadable",
                format!(
                    "claude_code root cannot be enumerated: {}: {error}",
                    root.display()
                ),
            )
        }
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let project = entry.file_name().to_string_lossy().to_string();
        let Ok(children) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for child in children.flatten() {
            let Ok(kind) = child.file_type() else {
                continue;
            };
            // Top-level transcripts only: `<session>/subagents/*.jsonl` is a
            // worker transcript and is not a session candidate.
            if !kind.is_file() || kind.is_symlink() {
                continue;
            }
            let name = child.file_name().to_string_lossy().to_string();
            if !crate::recall::providers::claude_code::is_transcript_name(&name) {
                continue;
            }
            let mtime = mtime_ms(&child.path()).unwrap_or(0);
            files.push((format!("{project}/{name}"), child.path(), mtime));
        }
    }
    if let Some(target) = request.session_id.as_deref() {
        files.retain(|(rel_path, _, _)| {
            crate::recall::providers::claude_code::infer_session_id(rel_path).as_deref()
                == Some(target)
        });
    } else if let Some(floor) = since_mtime_floor(request) {
        files.retain(|(_, _, mtime)| *mtime == 0 || *mtime >= floor);
    }
    files.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));

    let window = (request.limit * RECENT_CANDIDATE_FACTOR)
        .max(RECENT_MIN_CANDIDATES)
        .min(files.len());
    let mut accepted: Vec<Candidate> = Vec::new();
    let mut unreadable = 0u64;
    let mut collected = Collected::new(&source.source_id, status::OK);
    // The candidate window is selected by file mtime, but the ranking key is
    // the conversation clock, and the two diverge once bookkeeping records
    // (queue-operation etc.) touch the file: a session whose last turn is the
    // newest can carry an older mtime than its neighbours. Every file in the
    // window is therefore projected; the shared cross-source sort and
    // `truncate(limit)` decide which sessions survive.
    for (rel_path, path, mtime) in files.into_iter().take(window) {
        collected.scanned_candidates += 1;
        match claude_candidate(source, &rel_path, &path, mtime, request) {
            Ok(Some((candidate, warnings))) => {
                if !wanted(
                    &candidate.session_id,
                    candidate.session_kind,
                    candidate.last_activity_ms,
                    request,
                ) {
                    continue;
                }
                accepted.push(candidate);
                collected.warnings.extend(warnings);
            }
            Ok(None) => {}
            Err(_) => unreadable += 1,
        }
    }
    if unreadable > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::RECORD_SKIPPED);
        collected.message = Some(format!(
            "claude_code transcripts could not be read (unreadable={unreadable})"
        ));
    }
    collected.sessions = accepted;
    collected
}

/// A Claude Code record that carries a conversation turn. Compaction summary
/// records are `type: "user"` and therefore count; a human mid-turn prompt
/// (`queued_command` attachment) is a turn too. `queue-operation`, `system`,
/// `summary`, `file-history-snapshot`, `task-notification` attachments and any
/// other type do not.
fn claude_is_conversation_record(value: &Value) -> bool {
    match value.get("type").and_then(Value::as_str) {
        Some("user") | Some("assistant") => true,
        Some("attachment") => matches!(
            crate::recall::providers::claude_code::project_record(value),
            crate::recall::providers::claude_code::ClaudeRecordOutcome::Units(_)
        ),
        _ => false,
    }
}

/// A reminder plus a suffix in a single string has no separate authorship
/// marker. Keep the provider projection unchanged. The brief must neither
/// quote that suffix nor fall back across it to a possibly obsolete decision.
fn claude_mixed_reminder_block(value: &Value) -> Option<usize> {
    fn mixed(text: &str) -> bool {
        let mut rest = text.trim_start();
        if !rest.starts_with("<system-reminder>") {
            return false;
        }
        while let Some(body) = rest.strip_prefix("<system-reminder>") {
            let Some((_, suffix)) = body.split_once("</system-reminder>") else {
                return true;
            };
            rest = suffix.trim_start();
        }
        !rest.is_empty()
    }
    if value.get("type")?.as_str()? != "user"
        || value.get("isMeta").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    match value.pointer("/message/content")? {
        Value::String(text) => mixed(text).then_some(0),
        Value::Array(items) => items.iter().rposition(|item| {
            item.get("type").and_then(Value::as_str) == Some("text")
                && item.get("text").and_then(Value::as_str).is_some_and(mixed)
        }),
        _ => None,
    }
}

fn claude_candidate(
    source: &SourceConfig,
    rel_path: &str,
    path: &Path,
    mtime: i64,
    request: &RecentRequest,
) -> Result<Option<(Candidate, Vec<WarningEntry>)>, std::io::Error> {
    let head = read_head_values(path, RECENT_HEAD_WINDOW_BYTES)?;

    let mut session_id: Option<String> =
        crate::recall::providers::claude_code::infer_session_id(rel_path);
    let mut consistent_identity = true;
    let mut cwd: Option<String> = None;
    let mut title: Option<String> = None;
    let mut entrypoint: Option<String> = None;
    let mut is_sidechain = false;

    for (_, value) in &head {
        let meta = crate::recall::providers::claude_code::record_meta(value);
        consistent_identity &= session_id
            .as_ref()
            .zip(meta.session_id.as_ref())
            .is_none_or(|(a, b)| a == b)
            && cwd
                .as_deref()
                .zip(value.get("cwd").and_then(Value::as_str))
                .is_none_or(|(a, b)| a == b);
        is_sidechain |= meta.is_sidechain;
        if session_id.is_none() {
            session_id = meta.session_id.clone();
        }
        if cwd.is_none() {
            cwd = value
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
        }
        if entrypoint.is_none() {
            entrypoint = value
                .get("entrypoint")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string);
        }
        if title.is_none() && value.get("type").and_then(Value::as_str) == Some("summary") {
            title = value
                .get("summary")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string);
        }
    }

    let mut window_bytes = RECENT_TAIL_WINDOW_BYTES;
    let (turns, conversation_ms, any_record_ms, window_truncated) = loop {
        let tail = read_tail_lines(
            path,
            window_bytes,
            request.tail_turns > 0 && !request.fast_scan,
        )?;
        let mut turns: Vec<Option<RawTurn>> = Vec::new();
        let mut boundary = None;
        let mut held: Vec<(String, usize, RawTurn)> = Vec::new();
        let mut dedup = QueuedDedup::default();
        let mut seen: HashSet<String> = HashSet::new();
        let mut conversation_ms: Option<i64> = None;
        let mut any_record_ms: Option<i64> = None;
        for line in tail.lines.iter().rev() {
            let Ok(value) = serde_json::from_slice::<Value>(&line.bytes) else {
                continue;
            };
            let meta = crate::recall::providers::claude_code::record_meta(&value);
            consistent_identity &= session_id
                .as_ref()
                .zip(meta.session_id.as_ref())
                .is_none_or(|(a, b)| a == b)
                && cwd
                    .as_deref()
                    .zip(value.get("cwd").and_then(Value::as_str))
                    .is_none_or(|(a, b)| a == b);
            is_sidechain |= meta.is_sidechain;
            if let Some(ms) = meta.timestamp_ms {
                if any_record_ms.is_none() {
                    any_record_ms = Some(ms);
                }
                if conversation_ms.is_none() && claude_is_conversation_record(&value) {
                    conversation_ms = Some(ms);
                }
            }
            if cwd.is_none() {
                cwd = value
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
            }
            if entrypoint.is_none() {
                entrypoint = value
                    .get("entrypoint")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_string);
            }
            if title.is_none() && value.get("type").and_then(Value::as_str) == Some("summary") {
                title = value
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_string);
            }
            if request.tail_turns == 0 {
                continue;
            }
            let mixed = if request.fast_scan && boundary.is_none() {
                claude_mixed_reminder_block(&value)
            } else {
                None
            };
            // The title can come from the file head. Even when the tail is
            // full, a mixed reminder inside this window can invalidate it.
            if held.is_empty() && turns.len() >= request.tail_turns {
                if mixed.is_some() {
                    boundary = Some(turns.len());
                }
                continue;
            }
            let row_sha256 = if request.fast_scan {
                String::new()
            } else {
                sha256_hex(&line.bytes)
            };
            let units = claude_record_units(rel_path, line.index, &value, &row_sha256);
            for unit in units.iter().rev() {
                if let Some(index) = mixed {
                    let later = unit
                        .locator
                        .pointer
                        .as_deref()
                        .and_then(|p| p.strip_prefix("/message/content/"))
                        .and_then(|p| p.parse::<usize>().ok())
                        .is_some_and(|block| block > index);
                    if !later {
                        boundary.get_or_insert(turns.len());
                    }
                }
                // A mid-turn prompt whose text an ordinary user record also
                // carries is one turn, not two. The verdict is resolved after
                // the whole window is projected (`held` slots).
                let ordinary_user_text = unit.kind == UNIT_KIND_TEXT && unit.role == ROLE_USER;
                let verdict = dedup.observe(
                    unit.locator.pointer.as_deref(),
                    ordinary_user_text,
                    &unit.text,
                );
                if verdict == QueuedVerdict::Drop {
                    continue;
                }
                let role = if unit.kind == UNIT_KIND_TEXT {
                    unit.role
                } else {
                    ROLE_TOOL
                };
                if !request.wants_role(role) {
                    continue;
                }
                if !seen.insert(format!("{}|{}", unit.locator.compact_json(), unit.kind)) {
                    continue;
                }
                let turn = raw_turn(
                    source,
                    SOURCE_KIND_CLAUDE_CODE,
                    SCHEMA_CLAUDE_JSONL_V1,
                    rel_path,
                    unit,
                    request.max_chars_per_turn,
                );
                if verdict == QueuedVerdict::Hold {
                    held.push((unit.text.trim().to_string(), turns.len(), turn));
                    turns.push(None);
                } else {
                    turns.push(Some(turn));
                }
            }
            if mixed.is_some() {
                boundary.get_or_insert(turns.len());
            }
        }
        // Release the held prompts no ordinary user record duplicated, then keep
        // the newest `tail_turns` (the window was walked newest first).
        for (key, slot, turn) in held {
            if dedup.release(&key) {
                turns[slot] = Some(turn);
            }
        }
        // Preserve the normal scan depth for identity checks and queued
        // deduplication. Only cut the final window, before compacting slots.
        let short = turns.iter().flatten().take(request.tail_turns).count() < request.tail_turns
            || conversation_ms.is_none();
        if !short || !tail.window_truncated || window_bytes >= RECENT_TAIL_WINDOW_MAX_BYTES {
            if let Some(limit) = boundary {
                if title.is_some() || turns.iter().any(Option::is_some) {
                    title = Some("部分内容来源不明，需核对原会话".to_string());
                }
                turns.truncate(limit);
            }
            let mut turns: Vec<RawTurn> = turns
                .into_iter()
                .flatten()
                .take(request.tail_turns)
                .collect();
            turns.reverse();
            break (turns, conversation_ms, any_record_ms, tail.window_truncated);
        }
        window_bytes = (window_bytes * RECENT_TAIL_WINDOW_GROWTH).min(RECENT_TAIL_WINDOW_MAX_BYTES);
    };

    let session_id = session_id.unwrap_or_else(|| rel_path.to_string());
    // A turn is what happened in the conversation; later bookkeeping records
    // (queue-operation, system, attachment, summary, file-history-snapshot)
    // must not move the clock. Fall back to the newest record of any type, then
    // to the file mtime.
    let last_activity_ms = conversation_ms
        .or(any_record_ms)
        .or((mtime > 0).then_some(mtime));
    let session_kind =
        claude_session_kind_with_entrypoint(rel_path, is_sidechain, entrypoint.as_deref());

    let mut warnings = Vec::new();
    if request.tail_turns > 0 && window_truncated && turns.len() < request.tail_turns {
        warnings.push(WarningEntry {
            scope: "recent",
            source_id: Some(source.source_id.clone()),
            hit_id: None,
            code: crate::recall::contract::WARN_RECENT_TAIL_WINDOW,
            detail: Some(json!({
                "reason": "tail_window",
                "rel_path": rel_path,
                "window_bytes": window_bytes,
            })),
        });
    }

    Ok(Some((
        Candidate {
            carrier: Some(rel_path.to_string()),
            consistent_identity,
            source_id: source.source_id.clone(),
            session_id,
            session_kind,
            title,
            cwd,
            last_activity_ms,
            tail: turns,
        },
        warnings,
    )))
}

// ---------------------------------------------------------------------------
// WorkBuddy (top-level JSONL transcripts)
// ---------------------------------------------------------------------------

fn collect_workbuddy(source: &SourceConfig, request: &RecentRequest, automatic: bool) -> Collected {
    let root = Path::new(&source.root);
    let all = match crate::recall::providers::workbuddy::transcript_files(root) {
        Ok(files) => files,
        Err(error) => {
            return Collected::unavailable(
                &source.source_id,
                codes::SOURCE_ROOT_INVALID,
                "root_unreadable",
                format!("workbuddy root cannot be enumerated: {error}"),
            )
        }
    };
    let mut files: Vec<(String, PathBuf, i64)> = Vec::new();
    for (rel_path, path) in all {
        // Top-level transcripts only: `<session>/subagents/*.jsonl` is a
        // worker transcript and is not a session candidate.
        if crate::recall::providers::workbuddy::is_subagent_path(&rel_path) {
            continue;
        }
        if let Some(target) = request.session_id.as_deref().filter(|_| !automatic) {
            let id = crate::recall::providers::workbuddy::session_id_hint(root, &rel_path)
                .or_else(|| crate::recall::providers::workbuddy::infer_session_id(&rel_path));
            if id.as_deref() != Some(target) {
                continue;
            }
        }
        let mtime = mtime_ms(&path).unwrap_or(0);
        if request.session_id.is_none() {
            if let Some(floor) = since_mtime_floor(request) {
                if mtime != 0 && mtime < floor {
                    continue;
                }
            }
        }
        files.push((rel_path, path, mtime));
    }
    files.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));

    let window = if automatic && request.session_id.is_some() {
        AUTOMATIC_SCAN_LIMIT.min(files.len())
    } else {
        (request.limit * RECENT_CANDIDATE_FACTOR)
            .max(RECENT_MIN_CANDIDATES)
            .min(files.len())
    };
    let mut accepted: Vec<Candidate> = Vec::new();
    let mut unreadable = 0u64;
    let mut collected = Collected::new(&source.source_id, status::OK);
    for (rel_path, path, mtime) in files.into_iter().take(window) {
        collected.scanned_candidates += 1;
        if let Some(target) = request.session_id.as_deref().filter(|_| automatic) {
            let id = crate::recall::providers::workbuddy::session_id_hint(root, &rel_path)
                .or_else(|| crate::recall::providers::workbuddy::infer_session_id(&rel_path));
            if id.as_deref() != Some(target) {
                continue;
            }
        }
        match workbuddy_candidate(source, &rel_path, &path, mtime, request) {
            Ok(Some((candidate, warnings))) => {
                if !wanted(
                    &candidate.session_id,
                    candidate.session_kind,
                    candidate.last_activity_ms,
                    request,
                ) {
                    continue;
                }
                accepted.push(candidate);
                collected.warnings.extend(warnings);
            }
            Ok(None) => {}
            Err(_) => unreadable += 1,
        }
    }
    if unreadable > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::RECORD_SKIPPED);
        collected.message = Some(format!(
            "workbuddy transcripts could not be read (unreadable={unreadable})"
        ));
    }
    collected.sessions = accepted;
    collected
}

fn workbuddy_candidate(
    source: &SourceConfig,
    rel_path: &str,
    _path: &Path,
    mtime: i64,
    request: &RecentRequest,
) -> Result<Option<(Candidate, Vec<WarningEntry>)>, std::io::Error> {
    let (mut file, _opened) =
        crate::recall::providers::workbuddy::open_carrier(Path::new(&source.root), rel_path)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::PermissionDenied, error))?;
    let head = read_head_values_from_file(&mut file, RECENT_HEAD_WINDOW_BYTES)?;

    let mut session_id: Option<String> = None;
    let mut consistent_identity = true;
    let mut cwd: Option<String> = None;
    let mut title: Option<String> = None;

    for (_, value) in &head {
        let meta = crate::recall::providers::workbuddy::record_meta(value);
        consistent_identity &= session_id
            .as_ref()
            .zip(meta.session_id.as_ref())
            .is_none_or(|(a, b)| a == b)
            && cwd
                .as_deref()
                .zip(value.get("cwd").and_then(Value::as_str))
                .is_none_or(|(a, b)| a == b);
        if session_id.is_none() {
            session_id = meta.session_id.clone();
        }
        if cwd.is_none() {
            cwd = value
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
        }
        if title.is_none() {
            title = crate::recall::providers::workbuddy::session_title(value);
        }
    }

    let mut window_bytes = RECENT_TAIL_WINDOW_BYTES;
    let (turns, conversation_ms, any_record_ms, window_truncated) = loop {
        let tail = read_tail_lines_from_file(
            &mut file,
            window_bytes,
            request.tail_turns > 0 && !request.fast_scan,
        )?;
        let mut turns: Vec<RawTurn> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut conversation_ms: Option<i64> = None;
        let mut any_record_ms: Option<i64> = None;
        for line in tail.lines.iter().rev() {
            let Ok(value) = serde_json::from_slice::<Value>(&line.bytes) else {
                continue;
            };
            let meta = crate::recall::providers::workbuddy::record_meta(&value);
            consistent_identity &= session_id
                .as_ref()
                .zip(meta.session_id.as_ref())
                .is_none_or(|(a, b)| a == b)
                && cwd
                    .as_deref()
                    .zip(value.get("cwd").and_then(Value::as_str))
                    .is_none_or(|(a, b)| a == b);
            if session_id.is_none() {
                session_id = meta.session_id.clone();
            }
            if let Some(ms) = meta.timestamp_ms {
                if any_record_ms.is_none() {
                    any_record_ms = Some(ms);
                }
                if conversation_ms.is_none() && workbuddy_is_conversation_record(&value) {
                    conversation_ms = Some(ms);
                }
            }
            if cwd.is_none() {
                cwd = value
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
            }
            if title.is_none() {
                title = crate::recall::providers::workbuddy::session_title(&value);
            }
            if request.tail_turns == 0 {
                continue;
            }
            if turns.len() >= request.tail_turns {
                // Older lines cannot change the answer once the requested turns
                // are collected (the clocks above are already updated).
                continue;
            }
            let row_sha256 = if request.fast_scan {
                String::new()
            } else {
                sha256_hex(&line.bytes)
            };
            for unit in workbuddy_record_units(rel_path, line.index, &value, &row_sha256, None)
                .iter()
                .rev()
            {
                // Recent tails are the conversation itself: message text only,
                // never reasoning or tool traffic.
                if unit.kind != UNIT_KIND_TEXT || !request.wants_role(unit.role) {
                    continue;
                }
                if !seen.insert(format!("{}|{}", unit.locator.compact_json(), unit.kind)) {
                    continue;
                }
                turns.push(raw_turn(
                    source,
                    SOURCE_KIND_WORKBUDDY,
                    SCHEMA_WORKBUDDY_JSONL_V1,
                    rel_path,
                    unit,
                    request.max_chars_per_turn,
                ));
                if turns.len() >= request.tail_turns {
                    break;
                }
            }
        }
        turns.truncate(request.tail_turns);
        turns.reverse();
        let short = turns.len() < request.tail_turns || conversation_ms.is_none();
        if !short || !tail.window_truncated || window_bytes >= RECENT_TAIL_WINDOW_MAX_BYTES {
            break (turns, conversation_ms, any_record_ms, tail.window_truncated);
        }
        window_bytes = (window_bytes * RECENT_TAIL_WINDOW_GROWTH).min(RECENT_TAIL_WINDOW_MAX_BYTES);
    };

    let session_id = session_id
        .or_else(|| crate::recall::providers::workbuddy::infer_session_id(rel_path))
        .unwrap_or_else(|| rel_path.to_string());
    let last_activity_ms = conversation_ms
        .or(any_record_ms)
        .or((mtime > 0).then_some(mtime));
    let session_kind = workbuddy_session_kind(rel_path);

    let mut warnings = Vec::new();
    if request.tail_turns > 0 && window_truncated && turns.len() < request.tail_turns {
        warnings.push(WarningEntry {
            scope: "recent",
            source_id: Some(source.source_id.clone()),
            hit_id: None,
            code: crate::recall::contract::WARN_RECENT_TAIL_WINDOW,
            detail: Some(json!({
                "reason": "tail_window",
                "rel_path": rel_path,
                "window_bytes": window_bytes,
            })),
        });
    }

    Ok(Some((
        Candidate {
            carrier: Some(rel_path.to_string()),
            consistent_identity,
            source_id: source.source_id.clone(),
            session_id,
            session_kind,
            title,
            cwd,
            last_activity_ms,
            tail: turns,
        },
        warnings,
    )))
}

/// A WorkBuddy record that carries a conversation turn. Only `message` records
/// (the owner prompt and the model answer) count as turns; reasoning and tool
/// records move the clock but are not tail turns.
fn workbuddy_is_conversation_record(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(Value::as_str),
        Some("message") | Some("reasoning") | Some("function_call") | Some("function_call_result")
    )
}

// ---------------------------------------------------------------------------
// DSH (frame-append session logs)
// ---------------------------------------------------------------------------

fn same_dsh_header(a: &dsh::DshHeader, b: &dsh::DshHeader) -> bool {
    a.session_id == b.session_id
        && a.version == b.version
        && a.cwd == b.cwd
        && a.origin == b.origin
        && a.parent_session == b.parent_session
}

const DSH_POINTER_IDS: usize = 4096;
const DSH_POINTER_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct MappedDshHeaders {
    approved: HashMap<String, bool>,
    unreadable: u64,
    unsupported: u64,
    remaining_bytes: Option<usize>,
    overflow: bool,
}

fn charge_dsh_id(remaining: &mut usize, id: &str) -> bool {
    if id.len() > *remaining {
        return false;
    }
    let Some(left) = remaining.checked_sub(json!(id).to_string().len() + 1) else {
        return false;
    };
    *remaining = left;
    true
}

impl MappedDshHeaders {
    fn register(&mut self, id: String) -> bool {
        if self.overflow {
            return false;
        }
        if let Some(previous) = self.approved.get_mut(&id) {
            *previous = false;
            return false;
        }
        // Charge vetoes and JSON escaping too. Recent keeps its own window.
        if let Some(bytes) = &mut self.remaining_bytes {
            if self.approved.len() >= DSH_POINTER_IDS || !charge_dsh_id(bytes, &id) {
                self.overflow = true;
                return false;
            }
        }
        self.approved.insert(id, false);
        true
    }

    fn read(
        &mut self,
        session: &dsh::DshSessionFile,
        source_id: &str,
        policy: &super::automatic::AutomaticRecall,
        target: Option<&str>,
        rank_window: bool,
    ) -> Option<(dsh::DshHeader, Option<i64>)> {
        let Ok((header, rank_hint_ms)) =
            dsh::read_header_with_rank_hint(&session.path, &session.rel_path, |header| {
                rank_window && policy.authorize(source_id, &mut header.cwd.clone())
            })
        else {
            self.unreadable += 1;
            return None;
        };
        // Every readable identity can veto, regardless of project or generation.
        let unique = self.register(header.session_id.clone());
        if header.version > dsh::DSH_MAX_GENERATION {
            self.unsupported += 1;
            return None;
        }
        if !unique
            || target.is_some_and(|id| id != header.session_id)
            || !policy.authorize(source_id, &mut header.cwd.clone())
        {
            return None;
        }
        self.approved.insert(header.session_id.clone(), true);
        Some((header, rank_hint_ms))
    }
}

// Prefilter only. authorized_session still checks the live carrier and exact ref.
fn mapped_dsh_ids(
    source: &SourceConfig,
    policy: &super::automatic::AutomaticRecall,
    budget: usize,
) -> Option<std::collections::BTreeSet<String>> {
    if !source.enabled || super::brief::sanitize_fenced_text(&source.source_id) != source.source_id
    {
        return None;
    }
    let mut scan = MappedDshHeaders {
        remaining_bytes: Some(budget.saturating_sub(1)), // opening JSON bracket
        ..Default::default()
    };
    let inventory = dsh::mapped_inventory(Path::new(&source.root), &mut |id| {
        scan.register(id);
    })
    .ok()?;
    for session in inventory.sessions {
        if scan.overflow {
            return None;
        }
        scan.read(&session, &source.source_id, policy, None, false);
    }
    if scan.overflow {
        return None;
    }
    Some(
        scan.approved
            .into_iter()
            .filter(|(id, approved)| {
                *approved && !id.is_empty() && super::brief::sanitize_fenced_text(id) == *id
            })
            .map(|(id, _)| id)
            .collect(),
    )
}

fn collect_dsh(
    source: &SourceConfig,
    request: &RecentRequest,
    policy: Option<&super::automatic::AutomaticRecall>,
) -> Collected {
    let root = Path::new(&source.root);
    let mapped = policy
        .filter(|p| p.project_scoped(&source.source_id) && !p.local_pointer(&source.source_id));
    let mut headers = MappedDshHeaders::default();
    let inventory = if mapped.is_some() {
        dsh::mapped_inventory(root, &mut |id| {
            headers.register(id);
        })
    } else {
        dsh::inventory(root)
    };
    let inventory = match inventory {
        Ok(inventory) => inventory,
        Err(error) => {
            return Collected::unavailable(
                &source.source_id,
                codes::SOURCE_ROOT_INVALID,
                "root_unreadable",
                format!("dsh root cannot be enumerated: {}: {error}", root.display()),
            )
        }
    };
    // The inventory already tells us a local prefilter would saturate.
    // Avoid opening hundreds of tails only to discard the partial set.
    if request.session_id.is_none()
        && inventory.sessions.len() >= AUTOMATIC_SCAN_LIMIT
        && policy.is_some_and(|p| p.local_pointer(&source.source_id))
    {
        return Collected::new(&source.source_id, status::PARTIAL);
    }
    let automatic = policy.is_some();
    let mut unreadable = 0u64;
    let mut unsupported = inventory.unsupported.len() as u64;
    let mut files = Vec::new();
    let now_ms = chrono::Utc::now().timestamp_millis();
    for session in inventory.sessions {
        let (cached_header, rank_hint_ms) = if let Some(policy) = mapped {
            let Some((header, rank_hint_ms)) = headers.read(
                &session,
                &source.source_id,
                policy,
                request.session_id.as_deref(),
                request.session_id.is_none(),
            ) else {
                continue;
            };
            (Some(header), rank_hint_ms)
        } else {
            if let Some(target) = request.session_id.as_deref().filter(|_| !automatic) {
                if session.dir_name != target {
                    // The header id is authoritative; the directory name is a path
                    // encoding of it and may carry a prefix.
                    match dsh::read_header(&session.path, &session.rel_path) {
                        Ok(header) if header.session_id == target => {}
                        _ => continue,
                    }
                }
            }
            (None, None)
        };
        let mtime = mtime_ms(&session.path).unwrap_or(0);
        // Mapped copies can preserve an old mtime across revisions. Use it for
        // window ordering and fallback, and let wanted() check activity after the tail read.
        if mapped.is_none() && request.session_id.is_none() {
            if let Some(floor) = since_mtime_floor(request) {
                if mtime != 0 && mtime < floor {
                    continue;
                }
            }
        }
        // Creation or the first buffered message is a ranking hint only.
        let rank_ms = rank_hint_ms
            .filter(|at| *at <= now_ms)
            .map_or(mtime, |at| at.max(mtime));
        files.push((session, mtime, cached_header, rank_ms));
    }
    if mapped.is_some() {
        unreadable += headers.unreadable;
        unsupported += headers.unsupported;
        files.retain(|(_, _, header, _)| {
            header
                .as_ref()
                .is_some_and(|h| headers.approved[&h.session_id])
        });
    }
    files.sort_by(|left, right| {
        right
            .3
            .cmp(&left.3)
            .then_with(|| left.0.rel_path.cmp(&right.0.rel_path))
    });
    let window = if automatic && request.session_id.is_some() {
        AUTOMATIC_SCAN_LIMIT.min(files.len())
    } else if request.session_id.is_some() {
        files.len()
    } else {
        (request.limit * RECENT_CANDIDATE_FACTOR)
            .max(RECENT_MIN_CANDIDATES)
            .min(files.len())
    };

    let mut collected = Collected::new(&source.source_id, status::OK);
    let mut accepted: Vec<Candidate> = Vec::new();
    if mapped.is_some() && files.len() > window {
        collected.status = status::PARTIAL;
    }
    collected.scanned_candidates = unsupported + unreadable;
    for (session, mtime, cached_header, _) in files.into_iter().take(window) {
        let dsh::DshSessionFile {
            rel_path,
            path,
            dir_name,
            ..
        } = session;
        collected.scanned_candidates += 1;
        let header = match cached_header
            .map(Ok)
            .unwrap_or_else(|| dsh::read_header(&path, &rel_path))
        {
            Ok(header) => header,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        if automatic
            && request
                .session_id
                .as_ref()
                .is_some_and(|id| id != &header.session_id)
        {
            continue;
        }
        if header.version > dsh::DSH_MAX_GENERATION {
            unsupported += 1;
            continue;
        }
        let log = match dsh::open_tail(&path, &rel_path) {
            Ok(log) => log,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        // Inventory and tail reads can be separated by a long header scan.
        // Reject a changed carrier before projecting its tail with stale metadata.
        if mapped.is_some()
            && !dsh::read_header(&path, &rel_path)
                .is_ok_and(|current| same_dsh_header(&current, &header))
        {
            unreadable += 1;
            continue;
        }
        let meta = dsh::checked_meta_with_header(&header, &log, &dir_name);
        if log.state == dsh::DshReadState::Corrupt {
            // An interior corrupt frame means the tail after it is not the real
            // tail; the session is disclosed as unreadable instead of guessed.
            unreadable += 1;
            continue;
        }
        let Some((meta, invalid)) = meta else {
            unsupported += 1;
            continue;
        };
        if invalid > 0 {
            // Keep independently readable turns but disclose incomplete evidence.
            unreadable += 1;
        }
        let last_activity_ms = meta
            .conversation_ms
            .or(meta.any_ms)
            .or((mtime > 0).then_some(mtime));
        if !wanted(
            &meta.session_id,
            meta.session_kind,
            last_activity_ms,
            request,
        ) {
            continue;
        }
        let mut incomplete_user = false;
        let mut turns: Vec<RawTurn> = Vec::new();
        if request.tail_turns > 0 {
            let lines: Vec<_> = log.lines().collect();
            let mut seen: HashSet<String> = HashSet::new();
            for line in lines.iter().rev() {
                if turns.len() >= request.tail_turns {
                    break;
                }
                let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
                    continue;
                };
                let row_sha256 = if request.fast_scan {
                    String::new()
                } else {
                    sha256_hex(line.bytes)
                };
                let units =
                    dsh_record_units(rel_path.as_str(), line.index, &value, &row_sha256, &meta);

                // Only a bound brief needs a full user event. Public tails retain
                // one independent reference per projected block.
                if automatic
                    && request.fast_scan
                    && value["type"] == "user/message"
                    && !turns.iter().any(|t| {
                        t.role == ROLE_USER && super::brief::usable_request_text(&t.text).is_some()
                    })
                {
                    let data = &value["data"];
                    let nested = &data["message"];
                    let parts = [data, nested]
                        .into_iter()
                        .filter_map(|m| m.get("content")?.as_array())
                        .find(|a| a.len() > 1);
                    if let Some(parts) = parts {
                        let author = if data.get("content").is_some() {
                            data
                        } else {
                            nested
                        };
                        let complete = author["role"] == "user"
                            && author["source"]["kind"] == "user"
                            && !(data.get("message").is_some()
                                && (data.get("content").is_some()
                                    || data.get("role").is_some()
                                    || data.get("source").is_some()))
                            && parts.len() <= RECENT_MAX_TAIL_TURNS
                            && units.len() == parts.len()
                            && units.iter().all(|u| {
                                u.role == ROLE_USER && u.kind == UNIT_KIND_TEXT && !u.truncated
                            });
                        let combined = complete
                            .then(|| {
                                super::brief::dsh_request_parts(
                                    units.iter().map(|u| u.text.as_str()),
                                )
                            })
                            .flatten();
                        if let Some(text) = combined {
                            let mut turn = raw_turn(
                                source,
                                SOURCE_KIND_DSH,
                                SCHEMA_DSH_JSONL,
                                &rel_path,
                                &units[0],
                                request.max_chars_per_turn,
                            );
                            turn.text = text;
                            turns.push(turn);
                        } else {
                            incomplete_user = true;
                            turns.clear();
                        }
                        break;
                    }
                }
                for unit in units.iter().rev() {
                    if turns.len() >= request.tail_turns {
                        break;
                    }
                    let role = if unit.kind == UNIT_KIND_TEXT {
                        unit.role
                    } else {
                        ROLE_TOOL
                    };
                    if !request.wants_role(role) {
                        continue;
                    }
                    if !seen.insert(format!("{}|{}", unit.locator.compact_json(), unit.kind)) {
                        continue;
                    }
                    turns.push(raw_turn(
                        source,
                        SOURCE_KIND_DSH,
                        SCHEMA_DSH_JSONL,
                        &rel_path,
                        unit,
                        request.max_chars_per_turn,
                    ));
                }
            }
            turns.reverse();
        }

        let mut warnings = Vec::new();
        if request.tail_turns > 0 && log.window_truncated && turns.len() < request.tail_turns {
            warnings.push(WarningEntry {
                scope: "recent",
                source_id: Some(source.source_id.clone()),
                hit_id: None,
                code: crate::recall::contract::WARN_RECENT_TAIL_WINDOW,
                detail: Some(json!({
                    "reason": "tail_window",
                    "rel_path": rel_path,
                    "window_bytes": dsh::DSH_SCAN_LIMIT_BYTES,
                })),
            });
        }
        collected.warnings.extend(warnings);
        accepted.push(Candidate {
            carrier: Some(rel_path),
            consistent_identity: true,
            source_id: source.source_id.clone(),
            session_id: meta.session_id,
            session_kind: meta.session_kind,
            title: if incomplete_user {
                Some("多段发言需核对原会话".into())
            } else if meta.title.is_empty() {
                None
            } else {
                Some(meta.title)
            },
            cwd: meta.cwd,
            last_activity_ms,
            tail: turns,
        });
    }
    if unsupported > 0 {
        let mut detail = Map::new();
        detail.insert(
            "coverage".into(),
            json!({ "unsupported_sessions": unsupported }),
        );
        collected.detail = Some(Value::Object(detail));
    }
    if unreadable > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::RECORD_SKIPPED);
        collected.message = Some(format!(
            "dsh session logs could not be read (unreadable={unreadable})"
        ));
    } else if unsupported > 0 && accepted.is_empty() {
        collected.status = status::UNSUPPORTED;
        collected.code = Some(codes::SCHEMA_UNSUPPORTED);
        collected.message = Some(format!(
            "{unsupported} session(s) use an unknown DSH generation"
        ));
    } else if unsupported > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::SCHEMA_UNSUPPORTED);
        collected.message = Some(format!(
            "{unsupported} session(s) use an unknown DSH generation"
        ));
    }
    collected.sessions = accepted;
    collected
}

// ---------------------------------------------------------------------------
// Codex (state DB thread clock + rollout tail)
// ---------------------------------------------------------------------------

struct CodexThread {
    id: String,
    title: Option<String>,
    cwd: Option<String>,
    updated_ms: Option<i64>,
    rollout_path: Option<PathBuf>,
    #[cfg(windows)]
    confirmed_identity: Option<String>,
    rollout_only: bool,
}

// Only compare local drive aliases of the registered inventory. In particular,
// stripping the verbatim prefix must never admit UNC/device paths or streams.
#[cfg(windows)]
fn codex_inventory_key(path: &Path) -> Option<PathBuf> {
    let raw = path.to_str()?;
    let drive = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    super::config::validate_drive_path(drive, "").ok()?;
    if drive[2..].contains([':', '\0']) || drive.ends_with(['/', '\\']) {
        return None;
    }
    Some(PathBuf::from(drive.replace('/', r"\").to_lowercase()))
}

#[cfg(not(windows))]
fn codex_inventory_key(path: &Path) -> Option<PathBuf> {
    Some(path.to_path_buf())
}

impl CodexThread {
    fn confirm_inventory_path(&mut self, physical: &Path) -> bool {
        let Some(candidate) = self.rollout_path.as_deref() else {
            return true;
        };
        let Some(key) = codex_inventory_key(candidate) else {
            return false;
        };
        if codex_inventory_key(physical).as_ref() != Some(&key) {
            return false;
        }
        #[cfg(windows)]
        if candidate.as_os_str() != physical.as_os_str() {
            // Case-sensitive directories can contain distinct files. Only
            // probe metadata after a unique inventory match and bind it to
            // the validated handle actually used for both marker and tail.
            if super::host_instr::has_link_on_path(candidate) {
                return false;
            }
            let Some(identity) = super::fulltext::stamp::file_identity(candidate) else {
                return false;
            };
            self.confirmed_identity = Some(identity);
        }
        self.rollout_path = Some(physical.to_owned());
        true
    }
}

/// Enumerate only plain files below the approved storage, rejecting links
/// before recursion. Only inventory files are eligible for content reads.
fn automatic_codex_files(
    source: &SourceConfig,
    storage: &Path,
) -> Result<Vec<(String, PathBuf)>, BuildError> {
    let mut pending = vec![storage.to_path_buf()];
    let mut files = Vec::new();
    let fail = |err: std::io::Error| BuildError::Failed(err.to_string());
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(fail)? {
            let path = entry.map_err(fail)?.path();
            let meta = std::fs::symlink_metadata(&path).map_err(fail)?;
            if super::port::reader::is_link_or_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() && path.extension().is_some_and(|s| s == "jsonl") {
                if let Some(rel) = rel_from_root(&source.root, &path) {
                    files.push((rel, path));
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

fn collect_codex(
    source: &SourceConfig,
    request: &RecentRequest,
    automatic: Option<&super::automatic::AutomaticRecall>,
) -> Collected {
    let root = Path::new(&source.root);
    let storage = codex_storage_dir(source, root).unwrap_or_default();
    {
        let db = source
            .db
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join(crate::codex_state_db::CODEX_STATE_DB_FILENAME));
        if super::host_instr::has_link_on_path(&storage) || super::host_instr::has_link_on_path(&db)
        {
            return Collected::unavailable(
                &source.source_id,
                codes::SOURCE_ROOT_INVALID,
                "unsafe_path",
                "linked Codex carrier".to_owned(),
            );
        }
    }
    if !storage.is_dir() {
        return Collected::unavailable(
            &source.source_id,
            codes::DB_UNAVAILABLE,
            "storage_missing",
            format!(
                "codex storage directory is not available under {}",
                root.display()
            ),
        );
    }
    let inventory = if automatic.is_some() {
        automatic_codex_files(source, &storage)
    } else {
        codex_files(source)
    };
    let files = match inventory {
        Ok(files) => files,
        Err(error) => {
            let code = match error {
                BuildError::Unsupported(_) => codes::SCHEMA_UNSUPPORTED,
                _ => codes::DB_UNAVAILABLE,
            };
            return Collected::unavailable(
                &source.source_id,
                code,
                "storage_unreadable",
                error.message(),
            );
        }
    };
    let mut by_id: HashMap<String, (String, PathBuf)> = HashMap::new();
    let mut ambiguous = HashSet::new();
    for (rel_path, path) in &files {
        // Codex keeps rotated/retired carriers under backup directories. They
        // are not live sessions: supplementing from them resurrects history the
        // state DB has already moved on from.
        if is_retired_codex_rel(rel_path) {
            continue;
        }
        if let Some(id) = crate::providers::codex::infer_session_id_from_filename(path) {
            if automatic.is_some() && by_id.contains_key(&id) {
                ambiguous.insert(id.clone());
            }
            by_id
                .entry(id)
                .or_insert_with(|| (rel_path.clone(), path.clone()));
        }
    }

    for id in ambiguous {
        by_id.remove(&id);
    }
    let pool = if automatic.is_some() {
        AUTOMATIC_SCAN_LIMIT
    } else {
        (request.limit * RECENT_CANDIDATE_FACTOR * 2)
            .max(RECENT_MIN_CANDIDATES * 2)
            .min(400)
    };
    let db = codex_db_path(source, root);
    // One read-only handle answers both the page query and the rollout
    // anti-join: reopening the same state database for the id probe paid a
    // second file open and a second schema read for every relaxed page.
    let mut db_conn: Option<rusqlite::Connection> = None;
    let threads = match db.as_deref() {
        Some(db) if db.is_file() => match open_readonly(db) {
            Ok(conn) => {
                let _ = conn.busy_timeout(Duration::from_millis(250));
                let _ = conn.execute_batch("PRAGMA query_only = ON;");
                let loaded = load_codex_threads(&conn, pool, request.session_id.as_deref());
                db_conn = Some(conn);
                loaded
            }
            Err(error) => Err(error.message()),
        },
        _ => Err("codex state database is not available".to_string()),
    };

    let mut collected = Collected::new(&source.source_id, status::OK);
    let (mut threads, fallback_reason) = match threads {
        Ok(mut threads) => {
            // A successful SQL query does not prove coverage: an empty table,
            // a directed miss, or rows filtered below the requested limit all
            // need the rollout inventory. A rollout whose thread row exists is
            // dropped here, so the database row always wins its session entry
            // no matter which tier is more active.
            if request.session_id.is_none() || threads.is_empty() {
                // Only pay for the anti-join when the supplement actually runs:
                // a directed lookup or a full page needs no extra query.
                let known_ids = db_conn
                    .as_ref()
                    .map(|conn| codex_known_ids(conn, by_id.keys()))
                    .unwrap_or_default();
                // A rollout supplement must not be crowded out by DB rows that
                // sit outside the SQL window: exclude every rollout that has a
                // thread row anywhere in the table, not just the fetched page.
                threads.extend(codex_rollout_threads(
                    &by_id,
                    request.session_id.as_deref(),
                    pool,
                    &known_ids,
                ));
            }
            (threads, None)
        }
        Err(reason) => (
            codex_rollout_threads(&by_id, request.session_id.as_deref(), pool, &HashSet::new()),
            Some(reason),
        ),
    };
    if automatic.is_some() {
        // A database row can confirm a registered path, never nominate a
        // file. Validate before even the activity-clock metadata probe.
        threads.retain_mut(|thread| {
            let Some((_, physical)) = by_id.get(&thread.id) else {
                return false;
            };
            #[cfg(not(windows))]
            if let Some(path) = thread.rollout_path.as_ref() {
                if path
                    .to_str()
                    .is_none_or(|raw| super::config::validate_drive_path(raw, "").is_err())
                {
                    return false;
                }
            }
            if !thread.confirm_inventory_path(physical) {
                return false;
            }
            thread.rollout_path = None;
            true
        });
    } else {
        // The DB may still name a rollout in a previously configured tree.
        // Resolve only against the inventory before stat/reading, including
        // carriers whose names do not encode a UUID.
        let mut inventory = HashMap::new();
        for (rel, path) in &files {
            if !is_retired_codex_rel(rel) {
                if let Some(key) = codex_inventory_key(path) {
                    inventory
                        .entry(key)
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(path));
                }
            }
        }
        threads.retain_mut(|thread| {
            if let Some(candidate) = thread.rollout_path.as_deref() {
                if thread.rollout_only {
                    return true;
                }
                let Some(Some(path)) =
                    codex_inventory_key(candidate).and_then(|key| inventory.get(&key))
                else {
                    return false;
                };
                if crate::providers::codex::infer_session_id_from_filename(path)
                    .is_some_and(|id| id != thread.id)
                {
                    return false;
                }
                return thread.confirm_inventory_path(path);
            }
            true
        });
    }
    // Both tiers form one list on the same normalized activity clock the
    // response ranks by (`updated_ms`, else the rollout mtime, exactly like
    // `codex_candidate`): the accept loop's early `limit` cut then always
    // keeps the newest sessions, so `limit=1` is a prefix of `limit=2` even
    // when a missing thread row hides the newest rollout. Stable order keeps
    // the SQL order among ties; rows without any clock sort last instead of
    // failing the source.
    // Computing the activity clock once per thread (`sort_by_cached_key`) keeps
    // the former comparator's `stat` calls out of the O(n log n) comparison
    // loop; the stable sort still preserves SQL order among equal clocks.
    threads.sort_by_cached_key(|thread| std::cmp::Reverse(codex_thread_activity(thread, &by_id)));
    // The merged candidate pool stays bounded: two tiers may contribute up to
    // one pool each, so trim back to the advertised window after ranking.
    threads.truncate(pool);
    if let Some(reason) = fallback_reason {
        let mut detail = Map::new();
        detail.insert(
            "reason".into(),
            json!(format!("state_db_fallback: {reason}")),
        );
        collected.detail = Some(Value::Object(detail));
    }

    let mut accepted: Vec<Candidate> = Vec::new();
    let mut unreadable = 0u64;
    let mut seen: HashSet<String> = HashSet::new();
    for thread in threads {
        if automatic.is_none() && accepted.len() >= request.limit {
            break;
        }
        // Dedupe by the session a rollout really carries, not by the filename
        // key: a retired alias file may embed another session's id, and
        // reserving that id before the filters run would hide the real session.
        // Only an accepted candidate consumes its identity.
        collected.scanned_candidates += 1;
        match codex_candidate(source, root, &by_id, thread, request, automatic) {
            Ok(Some(candidate)) => {
                if !wanted(
                    &candidate.session_id,
                    candidate.session_kind,
                    candidate.last_activity_ms,
                    request,
                ) {
                    continue;
                }
                if automatic.is_none() && !seen.insert(candidate.session_id.clone()) {
                    continue;
                }
                accepted.push(candidate);
            }
            Ok(None) => {}
            Err(_) => unreadable += 1,
        }
    }

    if unreadable > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::RECORD_SKIPPED);
        collected.message = Some(format!(
            "codex rollouts could not be read (unreadable={unreadable})"
        ));
    }
    collected.sessions = accepted;
    collected
}

/// Rollout carriers under retired directories are archived history, not live
/// sessions. Codex rotates them out of `sessions/` but a crash can leave a
/// copy behind; supplementing recall from those resurrects finished work.
fn is_retired_codex_rel(rel_path: &str) -> bool {
    rel_path
        .split(['/', '\\'])
        .any(|part| matches!(part, "backup" | "backups" | "archived_sessions"))
}

/// Thread ids the state DB already knows, for the rollout supplement's
/// anti-join. Only the ids present on disk are probed, in chunks, so a large
/// `threads` table is never loaded wholesale; any read failure degrades to an
/// empty set (the supplement then behaves like the no-DB fallback).
fn codex_known_ids<'a>(
    conn: &rusqlite::Connection,
    ids: impl Iterator<Item = &'a String>,
) -> HashSet<String> {
    let all: Vec<&String> = ids.collect();
    let mut known = HashSet::new();
    for chunk in all.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT id FROM threads WHERE id IN ({placeholders})");
        let Ok(mut statement) = conn.prepare(&sql) else {
            continue;
        };
        let Ok(rows) = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            row.get::<_, String>(0)
        }) else {
            continue;
        };
        for id in rows.flatten() {
            known.insert(id);
        }
    }
    known
}

fn codex_rollout_threads(
    by_id: &HashMap<String, (String, PathBuf)>,
    session_id: Option<&str>,
    pool: usize,
    exclude: &HashSet<String>,
) -> Vec<CodexThread> {
    let mut fallback: Vec<(String, String, PathBuf, i64)> = by_id
        .iter()
        .filter(|(id, _)| {
            session_id
                .map(|target| target == id.as_str())
                .unwrap_or(true)
        })
        .filter(|(id, _)| !exclude.contains(id.as_str()))
        .map(|(id, (rel_path, path))| {
            (
                id.clone(),
                rel_path.clone(),
                path.clone(),
                mtime_ms(path).unwrap_or(0),
            )
        })
        .collect();
    fallback.sort_by(|left, right| right.3.cmp(&left.3).then_with(|| left.1.cmp(&right.1)));
    fallback
        .into_iter()
        .take(pool)
        .map(|(id, _, path, mtime)| CodexThread {
            id,
            title: None,
            cwd: None,
            updated_ms: (mtime > 0).then_some(mtime),
            rollout_path: Some(path),
            #[cfg(windows)]
            confirmed_identity: None,
            rollout_only: true,
        })
        .collect()
}

/// The activity clock a thread is ranked by: the normalized thread clock, or
/// the rollout mtime when the state DB carries no usable clock. Mirrors
/// `codex_candidate`'s `last_activity_ms` fallback so the merge order and the
/// ranked response never disagree.
fn codex_thread_activity(
    thread: &CodexThread,
    by_id: &HashMap<String, (String, PathBuf)>,
) -> Option<i64> {
    thread.updated_ms.or_else(|| {
        thread
            .rollout_path
            .as_deref()
            .and_then(|path| mtime_ms(path))
            .filter(|ms| *ms > 0)
            .or_else(|| {
                by_id
                    .get(&thread.id)
                    .and_then(|(_, path)| mtime_ms(path))
                    .filter(|ms| *ms > 0)
            })
    })
}

fn codex_candidate(
    source: &SourceConfig,
    root: &Path,
    by_id: &HashMap<String, (String, PathBuf)>,
    thread: CodexThread,
    request: &RecentRequest,
    automatic: Option<&super::automatic::AutomaticRecall>,
) -> Result<Option<Candidate>, std::io::Error> {
    let (rel_path, path) = match thread.rollout_path.as_deref() {
        Some(path)
            if !thread.rollout_only
                && path.is_file()
                && rel_from_root(&source.root, path).is_some()
                && rel_from_root(&root.to_string_lossy(), path).is_some() =>
        {
            (
                rel_from_root(&source.root, path).unwrap_or_default(),
                path.to_path_buf(),
            )
        }
        Some(_) if !thread.rollout_only => return Ok(None),
        _ => match by_id.get(&thread.id) {
            Some(entry) => entry.clone(),
            None => return Ok(None),
        },
    };
    // Read marker and tail from one validated handle. Reopening a
    // pathname after the inventory check could switch the carrier.
    let mut file = std::fs::File::open(&path)?;
    #[cfg(windows)]
    if thread.confirmed_identity.as_ref().is_some_and(|expected| {
        super::fulltext::stamp::file_identity_from_file(&file).as_ref() != Some(expected)
    }) {
        return Ok(None);
    }
    let Some(storage) = codex_storage_dir(source, root) else {
        return Ok(None);
    };
    #[cfg(windows)]
    let opened = super::port::reader::final_path_of_open_file(&file)?;
    #[cfg(not(windows))]
    let opened = path.clone();
    if !crate::session_export::is_single_link_file(&file)
        || !super::port::reader::path_within_root(&storage, &opened)
        || super::host_instr::has_link_on_path(&path)
        || super::port::reader::metadata_identity(&file.metadata()?)
            != super::port::reader::metadata_identity(&std::fs::symlink_metadata(&path)?)
    {
        return Ok(None);
    }
    let marker = codex_marker_from_reader(&mut BufReader::with_capacity(64 * 1024, &mut file));
    let session_id = marker
        .as_ref()
        .and_then(|marker| marker.session_id.clone())
        .or_else(|| crate::providers::codex::infer_session_id_from_filename(&path))
        .unwrap_or_else(|| thread.id.clone());
    let session_kind = codex_session_kind(marker.as_ref().and_then(|m| m.source.as_deref()));
    if !thread.rollout_only && thread.rollout_path.is_some() && session_id != thread.id {
        return Ok(None);
    }
    let file_mtime = mtime_ms(&path).unwrap_or(0);
    let last_activity_ms = thread.updated_ms.or((file_mtime > 0).then_some(file_mtime));
    let consistent_identity = session_id == thread.id
        && thread
            .cwd
            .as_ref()
            .zip(marker.as_ref().and_then(|m| m.cwd.as_ref()))
            .is_none_or(|(a, b)| a == b);
    let cwd = thread
        .cwd
        .or_else(|| marker.as_ref().and_then(|marker| marker.cwd.clone()));
    if let Some(policy) = automatic {
        if !consistent_identity
            || marker
                .as_ref()
                .and_then(|m| m.session_id.as_ref())
                .is_none()
            || !policy.authorize(&source.source_id, &mut cwd.clone())
        {
            return Ok(None);
        }
    }
    let title = thread.title.filter(|value| !value.trim().is_empty());

    let mut turns: Vec<RawTurn> = Vec::new();
    if request.tail_turns > 0 {
        let tail =
            read_tail_lines_from_file(&mut file, RECENT_TAIL_WINDOW_BYTES, !request.fast_scan)?;
        let mut seen: HashSet<String> = HashSet::new();
        for line in tail.lines.iter().rev() {
            let Ok(value) = serde_json::from_slice::<Value>(&line.bytes) else {
                continue;
            };
            if turns.len() >= request.tail_turns {
                break;
            }
            let row_sha256 = if request.fast_scan {
                String::new()
            } else {
                sha256_hex(&line.bytes)
            };
            let units =
                codex_record_units(&rel_path, line.index, &value, &row_sha256, marker.as_ref());
            for unit in units.iter().rev() {
                if turns.len() >= request.tail_turns {
                    break;
                }
                let role = if unit.kind == UNIT_KIND_TEXT {
                    unit.role
                } else {
                    ROLE_TOOL
                };
                if !request.wants_role(role) {
                    continue;
                }
                if !seen.insert(format!("{}|{}", unit.locator.compact_json(), unit.kind)) {
                    continue;
                }
                turns.push(raw_turn(
                    source,
                    SOURCE_KIND_CODEX,
                    SCHEMA_CODEX_ROLLOUT_V1,
                    &rel_path,
                    unit,
                    request.max_chars_per_turn,
                ));
            }
        }
        turns.reverse();
    }

    Ok(Some(Candidate {
        carrier: Some(rel_path),
        consistent_identity,
        source_id: source.source_id.clone(),
        session_id,
        session_kind,
        title,
        cwd,
        last_activity_ms,
        tail: turns,
    }))
}

fn load_codex_threads(
    conn: &rusqlite::Connection,
    limit: usize,
    session_id: Option<&str>,
) -> Result<Vec<CodexThread>, String> {
    let columns = table_columns(conn, "threads")
        .map_err(|error| error.message())?
        .ok_or_else(|| "codex state database has no threads table".to_string())?;
    if !columns.contains("id") {
        return Err("codex threads table has no id column".to_string());
    }
    // Codex bumps the state schema; probe for a clock instead of guessing one.
    const TIME_COLUMNS: [&str; 6] = [
        "updated_at_ms",
        "updated_at",
        "updated_ms",
        "updated",
        "created_at_ms",
        "created_at",
    ];
    let time_column = TIME_COLUMNS
        .iter()
        .find(|column| columns.contains(**column))
        .copied();
    let title = if columns.contains("title") {
        "title"
    } else {
        "NULL"
    };
    let cwd = if columns.contains("cwd") {
        "cwd"
    } else {
        "NULL"
    };
    let rollout = if columns.contains("rollout_path") {
        "rollout_path"
    } else {
        "NULL"
    };
    let time_expr = time_column.unwrap_or("NULL");
    let order = match time_column {
        Some(column) => {
            // Normalize numeric clocks before LIMIT; otherwise every millisecond
            // value sorts ahead of every seconds value regardless of the actual
            // instant. SQLite must sort the candidate rows instead of using a
            // raw clock index: a large threads table pays one bounded top-N sort,
            // while tail reads and decoded rows remain capped by `limit`.
            let key = format!(
                "CASE WHEN typeof({column}) IN ('integer', 'real') THEN \
                 CASE WHEN CAST({column} AS REAL) >= 100000000000.0 \
                 THEN CAST({column} AS INTEGER) \
                 ELSE CAST({column} AS INTEGER) * 1000 END \
                 WHEN typeof({column}) = 'text' \
                 THEN CAST(ROUND((julianday({column}) - 2440587.5) * 86400000.0) AS INTEGER) \
                 ELSE NULL END"
            );
            // Unparseable clocks sort after every parseable row and stay
            // deterministic (`id ASC`); a full window may still exclude them,
            // which is the same tail the raw ORDER BY dropped. Injecting a
            // synthetic instant would promote malformed rows instead.
            format!("({key} IS NULL), {key} DESC, id ASC")
        }
        None => "rowid DESC".to_string(),
    };
    let sql = format!(
        "SELECT id, {title}, {cwd}, {rollout}, {time_expr} FROM threads \
         WHERE (?2 IS NULL OR id = ?2) ORDER BY {order} LIMIT ?1"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| map_sqlite_error(error).message())?;
    let rows = statement
        .query_map(rusqlite::params![limit as i64, session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, rusqlite::types::Value>(4)?,
            ))
        })
        .map_err(|error| map_sqlite_error(error).message())?;
    let mut threads = Vec::new();
    for row in rows {
        let (id, title, cwd, rollout_path, raw_time): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            rusqlite::types::Value,
        ) = row.map_err(|error| map_sqlite_error(error).message())?;
        threads.push(CodexThread {
            id,
            title,
            cwd,
            updated_ms: sqlite_time_ms(&raw_time),
            rollout_path: rollout_path
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from),
            #[cfg(windows)]
            confirmed_identity: None,
            rollout_only: false,
        });
    }
    Ok(threads)
}

fn sqlite_time_ms(value: &rusqlite::types::Value) -> Option<i64> {
    use rusqlite::types::Value as SqlValue;
    match value {
        SqlValue::Integer(number) => ms_from_integer(*number),
        SqlValue::Real(number) => ms_from_integer(*number as i64),
        SqlValue::Text(text) => chrono::DateTime::parse_from_rfc3339(text.trim())
            .ok()
            .map(|stamp| stamp.timestamp_millis()),
        _ => None,
    }
}

/// SQLite stores the thread clock as milliseconds in current Codex builds and
/// as seconds in older rows; `1e11` cleanly separates the two.
fn ms_from_integer(number: i64) -> Option<i64> {
    if number <= 0 {
        return None;
    }
    if number >= 100_000_000_000 {
        Some(number)
    } else {
        number.checked_mul(1_000)
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Slack between a carrier's mtime and the `since` threshold before the
/// carrier is skipped unread.
const SINCE_MTIME_SLACK_MS: i64 = 24 * 60 * 60 * 1_000;

/// `fast_scan` only. A file-per-session carrier is appended to, so its mtime
/// is normally never older than its newest record: one last modified well
/// before `since` is skipped without being opened. That is an assumption about
/// the host's clock and file handling (a carrier restored with an old mtime,
/// or records stamped in the future, break it), which is why the exact path
/// never applies it. An unknown mtime (0) is never skipped.
fn since_mtime_floor(request: &RecentRequest) -> Option<i64> {
    if !request.fast_scan {
        return None;
    }
    request
        .since_ms
        .map(|since| since.saturating_sub(SINCE_MTIME_SLACK_MS))
}

fn wanted(
    session_id: &str,
    session_kind: &str,
    last_activity_ms: Option<i64>,
    request: &RecentRequest,
) -> bool {
    if !request.wants_kind(session_kind) {
        return false;
    }
    if let Some(target) = request.session_id.as_deref() {
        if session_id != target {
            return false;
        }
    }
    if request.excluded(session_id) {
        return false;
    }
    if let Some(since) = request.since_ms {
        match last_activity_ms {
            Some(ms) if ms >= since => {}
            _ => return false,
        }
    }
    true
}

/// Build one tail entry from an already projected index unit. `range_*` and
/// `row_sha256` keep describing the whole projection, so the ref verifies even
/// when the displayed text was cut to `max_chars_per_turn` characters.
fn raw_turn(
    source: &SourceConfig,
    source_kind: &str,
    schema_gen: &str,
    rel_path: &str,
    unit: &crate::recall::fulltext::Unit,
    max_chars: usize,
) -> RawTurn {
    let role = if unit.kind == UNIT_KIND_TEXT {
        unit.role
    } else {
        ROLE_TOOL
    };
    let (text, truncated) = truncate_chars(&unit.text, max_chars);
    RawTurn {
        role,
        timestamp_ms: unit.timestamp_ms,
        text,
        truncated: truncated || unit.truncated,
        additional_refs: Vec::new(),
        reference: HitRef {
            source_id: source.source_id.clone(),
            source_kind: source_kind.to_string(),
            root_sha256: root_sha256(&source.root),
            rel_path: rel_path.to_string(),
            schema_gen: schema_gen.to_string(),
            locator: unit.locator.clone(),
            fingerprint: Fingerprint {
                range_sha256: unit.range_sha256.clone(),
                file_sha256: None,
                row_sha256: unit.row_sha256.clone(),
            },
            text_range: TextRange::new(0, unit.range_len, 0, unit.range_lines),
        },
    }
}

fn mtime_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_millis()).ok()
}

/// The same instant rendered in the host's local zone: seconds precision with a
/// numeric offset (`2026-11-06T23:57:38+08:00`). `offset_minutes` pins the zone
/// for byte-stable tests; `None` uses `chrono::Local`. The process never reads
/// `TZ`/`TZDIR` itself — `recall_boundary` forbids environment reads in this
/// tree, so zone resolution stays inside `chrono`.
fn local_rfc3339(ms: i64, offset_minutes: Option<i32>) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    let utc = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)?;
    match offset_minutes {
        Some(minutes) => {
            let offset = chrono::FixedOffset::east_opt(minutes.checked_mul(60)?)?;
            Some(
                utc.with_timezone(&offset)
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            )
        }
        None => Some(
            utc.with_timezone(&chrono::Local)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        ),
    }
}

struct TailLine {
    /// 0-based ordinal of this line in the whole file.
    index: u64,
    /// Line bytes without the terminating `\n` (a trailing `\r` is stripped,
    /// matching what readback hashes).
    bytes: Vec<u8>,
}

struct TailRead {
    lines: Vec<TailLine>,
    /// The window did not reach the start of the file.
    window_truncated: bool,
}

/// Read the last `max_bytes` bytes of a live JSONL carrier in one bounded
/// window and return only complete, newline-terminated lines with their
/// absolute 0-based ordinals. A half-written final line is dropped, never an
/// error. When `need_indices` is set, the newline count is tracked in the same
/// pass so line indices are exact without ever holding the file in memory;
/// when no refs are requested the read starts at the window offset directly.
fn read_tail_lines(
    path: &Path,
    max_bytes: u64,
    need_indices: bool,
) -> Result<TailRead, std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    read_tail_lines_from_file(&mut file, max_bytes, need_indices)
}

fn read_tail_lines_from_file(
    file: &mut std::fs::File,
    max_bytes: u64,
    need_indices: bool,
) -> Result<TailRead, std::io::Error> {
    let keep = max_bytes as usize;
    let mut window: Vec<u8> = Vec::new();
    let mut newlines: u64 = 0;
    file.seek(SeekFrom::Start(0))?;
    // Where the retained window starts, tracked from the bytes actually read
    // instead of a `metadata().len()` snapshot: a live carrier grows or is
    // rotated while this reader runs, and the stale length would then name the
    // wrong absolute start (and a shrinking file made `read_exact` fail).
    let window_start: u64;
    if need_indices {
        // Bounded ring of read chunks. Popping a whole chunk only when the rest
        // still covers `keep` keeps at most `keep + one chunk` bytes and turns
        // the former per-chunk `Vec::drain(..drop)` memmoves (quadratic on a
        // large growing file) into O(1) front pops plus one final flatten.
        let mut chunks: VecDeque<Vec<u8>> = VecDeque::new();
        let mut retained = 0usize;
        let mut total_read: u64 = 0;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = file.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            total_read += read as u64;
            newlines += chunk[..read].iter().filter(|byte| **byte == b'\n').count() as u64;
            retained += read;
            chunks.push_back(chunk[..read].to_vec());
            while let Some(front) = chunks.front() {
                if retained.saturating_sub(front.len()) >= keep {
                    retained -= front.len();
                    chunks.pop_front();
                } else {
                    break;
                }
            }
        }
        window.reserve(retained);
        for chunk in chunks {
            window.extend_from_slice(&chunk);
        }
        if window.len() > keep {
            let drop = window.len() - keep;
            window.drain(..drop);
        }
        window_start = total_read.saturating_sub(window.len() as u64);
    } else {
        // No refs requested: snapshot EOF once and bound the read strictly to
        // `[start, eof)` so a continuously growing file can never exceed the
        // tail window or brief deadline (`W1-F17`).
        let eof = file.metadata()?.len();
        let start = eof.saturating_sub(max_bytes);
        let to_read = eof.saturating_sub(start);
        file.seek(SeekFrom::Start(start))?;
        let mut chunk = vec![0u8; 64 * 1024];
        let mut read_total = 0u64;
        while read_total < to_read {
            let remaining = (to_read - read_total) as usize;
            let want = chunk.len().min(remaining);
            let read = file.read(&mut chunk[..want])?;
            if read == 0 {
                break;
            }
            read_total += read as u64;
            window.extend_from_slice(&chunk[..read]);
        }
        if window.len() > keep {
            let drop = window.len() - keep;
            window.drain(..drop);
        }
        window_start = start + read_total.saturating_sub(window.len() as u64);
    }
    let mut first_is_partial = false;
    if window_start > 0 {
        file.seek(SeekFrom::Start(window_start - 1))?;
        let mut previous = [0u8; 1];
        if file.read(&mut previous)? == 1 {
            first_is_partial = previous[0] != b'\n';
        }
    }

    let mut complete: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    for (position, byte) in window.iter().enumerate() {
        if *byte == b'\n' {
            complete.push(&window[start..position]);
            start = position + 1;
        }
    }
    // `window[start..]` is the trailing partial line (or empty): never a record.
    if first_is_partial && !complete.is_empty() {
        complete.remove(0);
    }
    let count = complete.len() as u64;
    let mut lines = Vec::with_capacity(complete.len());
    for (position, mut bytes) in complete.into_iter().enumerate() {
        while matches!(bytes.last(), Some(b'\r')) {
            bytes = &bytes[..bytes.len() - 1];
        }
        lines.push(TailLine {
            index: newlines.saturating_sub(count) + position as u64,
            bytes: bytes.to_vec(),
        });
    }
    Ok(TailRead {
        lines,
        window_truncated: window_start > 0,
    })
}

/// Complete records from the first `max_bytes` bytes (bounded head window).
fn read_head_values(path: &Path, max_bytes: u64) -> Result<Vec<(u64, Value)>, std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    read_head_values_from_file(&mut file, max_bytes)
}

fn read_head_values_from_file(
    file: &mut std::fs::File,
    max_bytes: u64,
) -> Result<Vec<(u64, Value)>, std::io::Error> {
    file.seek(SeekFrom::Start(0))?;
    let len = file.metadata()?.len();
    let take = len.min(max_bytes) as usize;
    let mut bytes = vec![0u8; take];
    let read = file.read(&mut bytes)?;
    bytes.truncate(read);
    let truncated = len > take as u64;
    let mut values = Vec::new();
    let mut start = 0usize;
    let mut index = 0u64;
    for (position, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let mut line = &bytes[start..position];
        while matches!(line.last(), Some(b'\r')) {
            line = &line[..line.len() - 1];
        }
        if let Ok(value) = serde_json::from_slice::<Value>(line) {
            values.push((index, value));
        }
        index += 1;
        start = position + 1;
    }
    if !truncated {
        let mut line = &bytes[start..];
        while matches!(line.last(), Some(b'\r')) {
            line = &line[..line.len() - 1];
        }
        if !line.is_empty() {
            if let Ok(value) = serde_json::from_slice::<Value>(line) {
                values.push((index, value));
            }
        }
    }
    Ok(values)
}

/// Drop the oldest tail turns until the emitted text fits `max_bytes`.
fn apply_budget(sessions: &mut [Candidate], max_bytes: usize, warnings: &mut Vec<WarningEntry>) {
    let total: usize = sessions
        .iter()
        .flat_map(|session| session.tail.iter())
        .map(|turn| turn.text.len())
        .sum();
    if total <= max_bytes {
        return;
    }
    let mut order: Vec<(i64, usize, usize)> = Vec::new();
    for (session_index, session) in sessions.iter().enumerate() {
        for (turn_index, turn) in session.tail.iter().enumerate() {
            order.push((turn.timestamp_ms, session_index, turn_index));
        }
    }
    order.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    let mut dropped: Vec<Vec<bool>> = sessions
        .iter()
        .map(|session| vec![false; session.tail.len()])
        .collect();
    let mut remaining = total;
    for (_, session_index, turn_index) in order {
        if remaining <= max_bytes {
            break;
        }
        let turn = &sessions[session_index].tail[turn_index];
        dropped[session_index][turn_index] = true;
        remaining = remaining.saturating_sub(turn.text.len());
    }
    for (session_index, session) in sessions.iter_mut().enumerate() {
        let keep: Vec<bool> = dropped[session_index].clone();
        let dropped_turns = keep.iter().filter(|value| **value).count();
        if dropped_turns == 0 {
            continue;
        }
        let mut turn_index = 0usize;
        session.tail.retain(|_| {
            let keep_turn = !keep[turn_index];
            turn_index += 1;
            keep_turn
        });
        warnings.push(WarningEntry {
            scope: "recent",
            source_id: Some(session.source_id.clone()),
            hit_id: None,
            code: crate::recall::contract::WARN_RECENT_TAIL_BUDGET,
            detail: Some(json!({
                "session_id": session.session_id,
                "dropped_turns": dropped_turns as u64,
                "max_bytes": max_bytes,
            })),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn mapped_dsh_view(local: &Path, root: &Path) -> RecallConfig {
        let config = RecallConfig::from_value(&json!({
            "version":3,"domain":"default",
            "sources":[{"source_id":"a","kind":"dsh","root":root,"enabled":true}],
            "source_order":["a"],"interpreter":{"kb":{"command":"C:/tools/python.exe"}},
            "automatic_recall":{"sources":[{"source_id":"a","kind":"dsh","root":root,"scope":"mapped",
                "projects":[{"remote_root":"/approved","local_root":local}]}]}
        })).unwrap();
        config.automatic_config(Some(local)).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn mapped_dsh_since_uses_conversation_time_despite_stale_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("repo");
        let root = tmp.path().join("dsh");
        std::fs::create_dir_all(&local).unwrap();
        let since = 1_793_880_000_000_i64;
        for (id, at) in [("recent", since), ("expired", since - 1)] {
            let dir = root.join("project").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let header = json!({"type":"session","id":id,"cwd":"/approved","version":3});
            let event = json!({"type":"user/message","time":at,"data":{"content":[{"type":"text","text":"hello"}]}});
            dsh_fixture_at(&dir, &format!("{header}\n{event}\n"), 1_600_000_000);
        }
        let view = mapped_dsh_view(&local, &root);
        let req = RecentRequest {
            since_ms: Some(since),
            fast_scan: true,
            ..RecentRequest::default()
        };
        let result = collect_dsh(&view.sources[0], &req, Some(&view.automatic_recall));
        assert_eq!(result.sessions.len(), 1);
        assert_eq!(result.sessions[0].session_id, "recent");
        assert!(collect_dsh(&view.sources[0], &req, None)
            .sessions
            .is_empty());
    }

    #[cfg(windows)]
    fn dsh_fixture_at(dir: &Path, body: &str, seconds: u64) {
        use std::io::Write;
        use std::time::{Duration, UNIX_EPOCH};
        let mut file = tempfile::NamedTempFile::new_in(dir).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        file.as_file()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
        file.persist(dir.join("session.jsonl")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn mapped_dsh_created_at_only_promotes_valid_past_headers_into_window() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("repo");
        let root = tmp.path().join("dsh");
        std::fs::create_dir_all(&local).unwrap();
        let fixture = |id: &str, created: &str, modified: u64| {
            let dir = root.join("project").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let header =
                json!({"type":"session","id":id,"cwd":"/approved","version":3,"createdAt":created});
            let event = json!({"type":"user/message","time":1_704_067_201_000_i64});
            dsh_fixture_at(&dir, &format!("{header}\n{event}\n"), modified);
        };
        for i in 0..AUTOMATIC_SCAN_LIMIT {
            fixture(
                &format!("background-{i}"),
                "2020-01-01T00:00:00Z",
                1_700_000_000,
            );
        }
        fixture("revised", "2024-01-01T08:00:00+08:00", 1_690_000_000);
        fixture("invalid", "2024-02-31T00:00:00Z", 1_690_000_000);
        fixture("future", "9999-01-01T00:00:00Z", 1_690_000_000);
        for (id, cwd, time) in [
            ("undated", "/approved", 1_704_067_202_000_i64),
            ("unmapped", "/other", 1_704_067_203_000_i64),
            ("clock-skew", "/approved", 253_402_300_799_000_i64),
        ] {
            let dir = root.join("project").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let header = json!({"type":"session","id":id,"cwd":cwd,"version":3});
            let event = json!({"type":"user/message","seq":1,"time":time});
            dsh_fixture_at(&dir, &format!("{header}\n{event}\n"), 1_690_000_000);
        }
        let view = mapped_dsh_view(&local, &root);
        let req = RecentRequest {
            limit: AUTOMATIC_SCAN_LIMIT / RECENT_CANDIDATE_FACTOR,
            ..RecentRequest::default()
        };
        let result = collect_dsh(&view.sources[0], &req, Some(&view.automatic_recall));
        assert_eq!(result.status, status::PARTIAL);
        assert_eq!(result.scanned_candidates, AUTOMATIC_SCAN_LIMIT as u64);
        assert!(result.sessions.iter().any(|s| s.session_id == "undated"));
        assert!(!result
            .sessions
            .iter()
            .any(|s| matches!(s.session_id.as_str(), "clock-skew" | "unmapped")));
        let revised = result
            .sessions
            .iter()
            .find(|s| s.session_id == "revised")
            .unwrap();
        assert_eq!(revised.last_activity_ms, Some(1_704_067_201_000));
        assert!(!result
            .sessions
            .iter()
            .any(|s| matches!(s.session_id.as_str(), "invalid" | "future")));
    }

    #[test]
    fn mapped_dsh_pointer_id_limits_include_json_escaping_and_vetoes() {
        let mut scan = MappedDshHeaders {
            remaining_bytes: Some(DSH_POINTER_BYTES - 1),
            ..Default::default()
        };
        for i in 0..DSH_POINTER_IDS {
            assert!(scan.register(i.to_string()));
        }
        assert!(!scan.register("overflow".into()));
        assert!(scan.overflow);
        assert_eq!(scan.approved.len(), DSH_POINTER_IDS);

        let mut scan = MappedDshHeaders {
            remaining_bytes: Some(DSH_POINTER_BYTES - 1),
            ..Default::default()
        };
        assert!(scan.register("\"".repeat((DSH_POINTER_BYTES - 4) / 2)));
        assert_eq!(scan.remaining_bytes, Some(0));
        assert!(!scan.register("x".into()));
        assert!(scan.overflow);
    }

    #[cfg(windows)]
    #[test]
    fn mapped_dsh_pointer_rechecks_project_and_filters_invalid_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("repo");
        let root = tmp.path().join("dsh");
        std::fs::create_dir_all(&local).unwrap();
        for (dir, id, cwd) in [
            ("a", "keep", "/approved"),
            ("b", "other", "/other"),
            ("c", "bad\u{200b}id", "/approved"),
            ("d", "twin", "/approved"),
            ("e", "twin", "/other"),
        ] {
            let path = root.join("project").join(dir);
            std::fs::create_dir_all(&path).unwrap();
            let line = json!({"type":"session","id":id,"cwd":cwd,"version":3});
            crate::recall::automatic::fixture_file(&path, "session.jsonl", &format!("{line}\n"));
        }
        let view = mapped_dsh_view(&local, &root);
        assert_eq!(
            automatic_session_ids(&view, "a").unwrap(),
            ["keep".to_string()].into()
        );
        // The source exceeds eight bytes, but the project window fits ["keep"].
        assert!(mapped_dsh_ids(&view.sources[0], &view.automatic_recall, 8).is_none());
        assert_eq!(
            automatic_session_ids_with_budget(&view, "a", 8).unwrap(),
            ["keep".to_string()].into()
        );
        assert!(automatic_session_ids_with_budget(&view, "a", 7)
            .unwrap()
            .is_empty());
        let revoked = json!({"type":"session","id":"keep","cwd":"/other","version":3});
        crate::recall::automatic::fixture_file(
            &root.join("project/a"),
            "session.jsonl",
            &format!("{revoked}\n"),
        );
        assert!(automatic_session_ids(&view, "a").unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn mapped_dsh_tail_budget_reports_incomplete_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("repo");
        let root = tmp.path().join("dsh");
        std::fs::create_dir_all(&local).unwrap();
        for i in 0..=AUTOMATIC_SCAN_LIMIT {
            let dir = root.join("project").join(format!("session-{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            let line = json!({"type":"session","id":i.to_string(),"cwd":"/approved","version":3});
            crate::recall::automatic::fixture_file(&dir, "session.jsonl", &format!("{line}\n"));
        }
        let view = mapped_dsh_view(&local, &root);
        let ids = automatic_session_ids(&view, "a").unwrap();
        assert_eq!(ids.len(), AUTOMATIC_SCAN_LIMIT + 1);
        assert!((0..=AUTOMATIC_SCAN_LIMIT).all(|i| ids.contains(&i.to_string())));
        let req = RecentRequest {
            limit: AUTOMATIC_SCAN_LIMIT / RECENT_CANDIDATE_FACTOR,
            ..RecentRequest::default()
        };
        let result = collect_dsh(&view.sources[0], &req, Some(&view.automatic_recall));
        assert_eq!(result.status, status::PARTIAL);
        assert_eq!(result.scanned_candidates, AUTOMATIC_SCAN_LIMIT as u64);
        assert_eq!(result.sessions.len(), AUTOMATIC_SCAN_LIMIT);
    }

    #[cfg(windows)]
    #[test]
    fn mapped_dsh_future_filename_can_veto_but_never_supply_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("repo");
        let root = tmp.path().join("dsh");
        std::fs::create_dir_all(&local).unwrap();
        for id in ["one", "two", "zero", "zeroz", "tie", "keep"] {
            let path = root.join("a").join(id);
            std::fs::create_dir_all(&path).unwrap();
            let line = json!({"type":"session","id":id,"cwd":"/approved","version":3});
            crate::recall::automatic::fixture_file(&path, "session.jsonl", &format!("{line}\n"));
        }
        for (dir, id, version, compressed) in [
            ("unrelated", "one", 999, false),
            ("alt", "two", 999, true),
            ("future", "three", 999, false),
            ("zero1", "zero", 0, false),
            ("zero2", "zeroz", 0, true),
            ("tie", "tie", 1, false),
        ] {
            let path = root.join("z").join(dir);
            std::fs::create_dir_all(&path).unwrap();
            let line = json!({"type":"session","id":id,"cwd":"/approved","version":version});
            if version == 1 {
                let legacy = json!({"type":"session","id":"separate","cwd":"/other","version":1});
                crate::recall::automatic::fixture_file(
                    &path,
                    "session.jsonl",
                    &format!("{legacy}\n"),
                );
            }
            let data = format!("{line}\n");
            if compressed {
                let bytes = zstd::stream::encode_all(data.as_bytes(), 0).unwrap();
                use std::io::Write;
                let mut file = tempfile::NamedTempFile::new_in(&path).unwrap();
                file.write_all(&bytes).unwrap();
                file.persist(path.join(format!("session.v{version}.jsonl.zstd")))
                    .unwrap();
            } else {
                crate::recall::automatic::fixture_file(
                    &path,
                    &format!("session.v{version}.jsonl"),
                    &data,
                );
            }
        }
        let view = mapped_dsh_view(&local, &root);
        assert_eq!(
            automatic_session_ids(&view, "a").unwrap(),
            ["keep".to_string()].into()
        );
        let request = RecentRequest::default();
        let result = collect_dsh(&view.sources[0], &request, Some(&view.automatic_recall));
        assert_eq!(result.status, status::PARTIAL);
        assert_eq!(
            result
                .sessions
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            ["keep"]
        );
        assert_eq!(
            collect_dsh(&view.sources[0], &request, None).sessions.len(),
            7
        );
    }

    #[cfg(windows)]
    #[test]
    fn mapped_dsh_rejects_twin_with_future_header_and_reports_bad_carriers() {
        use crate::recall::automatic::fixture_file;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("repo");
        let root = temp.path().join("sessions");
        std::fs::create_dir_all(local.join(".git")).unwrap();
        fixture_file(&local.join(".git"), "HEAD", "ref: refs/heads/main\n");
        for (dir, body) in [
            (
                "a",
                r#"{"type":"session","id":"same","cwd":"/approved","version":3}"#,
            ),
            (
                "b",
                r#"{"type":"session","id":"same","cwd":"/other","version":999}"#,
            ),
            ("c", "invalid"),
        ] {
            let path = root.join("project").join(dir);
            std::fs::create_dir_all(&path).unwrap();
            fixture_file(&path, "session.jsonl", &format!("{body}\n"));
        }
        let view = mapped_dsh_view(&local, &root);
        assert!(automatic_session_ids(&view, "a").unwrap().is_empty());
        let request = RecentRequest {
            session_id: Some("same".into()),
            ..RecentRequest::default()
        };
        let result = collect_dsh(&view.sources[0], &request, Some(&view.automatic_recall));
        assert!(result.sessions.is_empty());
        assert_eq!(result.status, status::PARTIAL);
        assert_eq!(result.code, Some(codes::RECORD_SKIPPED));
        assert_eq!(
            result.detail.unwrap()["coverage"]["unsupported_sessions"],
            1
        );
        assert_eq!(result.scanned_candidates, 2);
    }

    #[cfg(windows)]
    #[test]
    fn local_opencode_saturated_inventory_keeps_old_sessions_reachable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = rusqlite::Connection::open(root.join("opencode.db")).unwrap();
        db.execute_batch(
            "
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, parent_id TEXT,
                directory TEXT, time_created INTEGER, time_updated INTEGER);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER,
                type TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
            CREATE INDEX by_session ON session_message(session_id, seq);
            INSERT INTO session_v2 VALUES ('old', 'first', NULL, 'C:/one/repo', 1, 1),
                ('rival', 'second', NULL, 'C:/one/repo', 1, 2),
                ('different', 'third', NULL, 'C:/two/repo', 1, 3);",
        )
        .unwrap();
        let mut settings = tempfile::NamedTempFile::new_in(root).unwrap();
        serde_json::to_writer(&mut settings, &json!({
            "version":3,"domain":"default",
            "sources":[{"source_id":"a","kind":"opencode","root":root,"enabled":true}],
            "source_order":["a"],"interpreter":{"kb":{"command":"C:/tools/python.exe"}},
            "automatic_recall":{"sources":[{"source_id":"a","kind":"opencode","root":root,"scope":"local"}]}
        })).unwrap();
        let config = crate::recall::config::load_config(settings.path()).unwrap();
        let view = config
            .pointer_config(Some(Path::new("C:/one/repo")), Some("dsh"))
            .unwrap();
        assert_eq!(
            automatic_session_ids(&view, "a").unwrap(),
            ["old".into(), "rival".into()].into()
        );
        db.execute_batch("WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<420)
            INSERT INTO session_v2 SELECT 'new'||n, 'other', NULL, 'C:/two/repo', 1, n+10 FROM numbers;").unwrap();
        assert!(automatic_session_ids(&view, "a").is_none());
        let request = RecentRequest {
            session_id: Some("old".into()),
            ..RecentRequest::default()
        };
        let recent = automatic_recent_with(&view, &request, &RecentOptions::default(), None);
        assert_eq!(recent.sessions[0].session_id, "old");
        let authorized = request.clone();
        let request = RecentRequest {
            session_id: Some("different".into()),
            ..request
        };
        assert!(
            automatic_recent_with(&view, &request, &RecentOptions::default(), None)
                .sessions
                .is_empty()
        );
        assert_eq!(memory_recent(&config, &request).sessions.len(), 1);
        settings.close().unwrap();
        for denied in [
            memory_recent(&config, &request),
            automatic_recent_with(&view, &authorized, &RecentOptions::default(), None),
        ] {
            assert!(denied.sessions.is_empty());
            assert!(!denied.errors.is_empty());
        }
    }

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

    #[cfg(windows)]
    #[test]
    fn automatic_codex_requires_registered_carrier_and_rejects_linked_or_ambiguous_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("a");
        let db = root.join("state.sqlite");
        let storage = root.join("sessions");
        let outside = temp.path().join("b").join("sessions");
        let sibling = root.join("other");
        let id = "11111111-1111-4111-8111-111111111111";
        let file = format!("rollout-{id}.jsonl");
        let body =
            json!({"type":"session_meta","payload":{"id":id,"cwd":"/remote","source":"cli"}});
        for dir in [&storage, &outside, &sibling] {
            std::fs::create_dir_all(dir).unwrap();
            if dir != &storage {
                crate::recall::automatic::fixture_file(dir, &file, &format!("{body}\n"));
            }
        }
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, rollout_path TEXT, title TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads VALUES(?1,'/remote',NULL,'synthetic')",
            [id],
        )
        .unwrap();
        let config = RecallConfig::from_value(&json!({
            "version":3, "domain":"default", "source_order":["c"],
            "sources":[{"source_id":"c","kind":"codex","root":root,"db":db,"storage":storage,"enabled":true}],
            "interpreter":{"kb":{"command":"C:/tools/python.exe"}},
            "automatic_recall":{"sources":[{"source_id":"c","kind":"codex","root":root,"db":db,"storage":storage,"scope":"local"}]}
        })).unwrap();
        let view = config.automatic_config(None).unwrap();
        let check = |path: &Path, allowed: bool| {
            conn.execute(
                "UPDATE threads SET rollout_path=?1",
                [path.to_str().unwrap()],
            )
            .unwrap();
            let ids = automatic_session_ids(&view, "c").unwrap();
            assert_eq!(ids.contains(id), allowed, "{:?}", path);
            let manual = memory_recent(
                &config,
                &RecentRequest {
                    tail_turns: 1,
                    ..Default::default()
                },
            );
            assert_eq!(
                manual.sessions.iter().any(|s| s.session_id == id),
                allowed,
                "manual {path:?}"
            );
        };
        check(&sibling.join(&file), false);
        check(
            &root.join("..").join("b").join("sessions").join(&file),
            false,
        );
        let link = storage.join("link");
        assert!(make_dir_link(&link, &outside));
        let _guard = DirLink(link.clone());
        check(&link.join(&file), false);
        let valid = storage.join(&file);
        crate::recall::automatic::fixture_file(&storage, &file, &format!("{body}\n"));
        check(&sibling.join(&file), false);
        check(&storage.join("..").join("sessions").join(&file), false);
        check(&valid, true);
        #[cfg(windows)]
        {
            let extended = PathBuf::from(format!(r"\\?\{}", valid.display()));
            check(&extended, true);
            check(
                &PathBuf::from(valid.to_string_lossy().to_ascii_uppercase()),
                true,
            );
        }
        let alias = outside.join("second-link");
        std::fs::hard_link(&valid, &alias).unwrap();
        check(&valid, false);
        std::fs::remove_file(alias).unwrap();
        check(&valid, true);
        crate::recall::automatic::fixture_file(
            &storage,
            &format!("copy-{file}"),
            &format!("{body}\n"),
        );
        // Automatic use must reject an ambiguous ID. The manual DB still
        // names a unique, in-scope file in this last case.
        assert!(!automatic_session_ids(&view, "c").unwrap().contains(id));
        let alias = root.join("redirected");
        assert!(make_dir_link(&alias, &outside));
        let _alias_guard = DirLink(alias.clone());
        let mut redirected = config.sources[0].clone();
        redirected.storage = Some(alias.to_string_lossy().into_owned());
        assert!(codex_files(&redirected).is_err());
        assert!(codex_storage_dir(&redirected, &root).is_none());
    }

    #[test]
    fn codex_titles_reject_a_redirected_database_and_index() {
        use crate::recall::providers::codex::{codex_db_path, load_titles};
        let temp = tempfile::tempdir().unwrap();
        let actual = temp.path().join("outside");
        let link = temp.path().join("redirect");
        std::fs::create_dir_all(&actual).unwrap();
        crate::test_support::write_file(
            actual.join("session_index.jsonl"),
            r#"{"id":"index-id","thread_name":"restricted label"}"#,
        )
        .unwrap();
        let db = rusqlite::Connection::open(actual.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, title TEXT, first_user_message TEXT);
             INSERT INTO threads VALUES ('db-id','other restricted label',NULL);",
        )
        .unwrap();
        drop(db);
        let config = |root: &Path| {
            RecallConfig::from_value(&json!({
                "version":2, "domain":"default", "source_order":["c"],
                "sources":[{"source_id":"c","kind":"codex","root":root,"enabled":true}],
                "interpreter":{"kb":{"command":"C:/tools/python.exe"}}
            }))
            .unwrap()
        };
        let direct = load_titles(&actual, &config(&actual).sources[0]);
        assert!(
            direct.contains_key("index-id") && direct.contains_key("db-id"),
            "{direct:?}"
        );
        assert!(make_dir_link(&link, &actual));
        let _guard = DirLink(link.clone());
        let redirected = config(&link);
        assert!(codex_db_path(&redirected.sources[0], &link).is_none());
        assert!(load_titles(&link, &redirected.sources[0]).is_empty());
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn session_inventory_refuses_redirected_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("claude");
        let project = root.join("project");
        let session = project.join("session");
        let elsewhere = temp.path().join("unrelated");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        crate::test_support::write_file(elsewhere.join("agent-hidden.jsonl"), "hidden").unwrap();
        let link = session.join("subagents");
        assert!(make_dir_link(&link, &elsewhere));
        let _guard = DirLink(link.clone());
        assert!(
            crate::recall::providers::claude_code::transcript_files(&root)
                .unwrap()
                .is_empty()
        );
        assert!(crate::recall::providers::dsh::inventory(&link).is_err());
        assert!(
            crate::recall::port::reader::resolve_sqlite(&link, link.to_str().unwrap(), None)
                .is_err()
        );
    }

    #[test]
    fn workbuddy_candidate_rejects_a_root_outside_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        let outside_project = outside.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside_project).unwrap();
        let mut temp = tempfile::NamedTempFile::new_in(&outside_project).unwrap();
        use std::io::Write;
        temp.write_all(
            b"{\"sessionId\":\"outside\",\"type\":\"message\",\"role\":\"user\",\"content\":[]}\n",
        )
        .unwrap();
        temp.persist(outside_project.join("session.jsonl")).unwrap();
        let link = root.join("proj");
        if !make_dir_link(&link, &outside_project) {
            panic!("could not create the root-outside link");
        }
        let _guard = DirLink(link);
        let config = crate::recall::config::RecallConfig::from_value(&json!({
            "version": 2,
            "sources": [{
                "source_id": "wb",
                "kind": "workbuddy",
                "root": root.to_string_lossy(),
                "enabled": true
            }],
            "source_order": ["wb"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false}
        }))
        .unwrap();
        let request = RecentRequest::parse(&json!({"sources": ["wb"]})).unwrap();
        let path = root.join("proj/session.jsonl");
        assert!(
            workbuddy_candidate(&config.sources[0], "proj/session.jsonl", &path, 0, &request)
                .is_err()
        );
    }

    fn ms(rfc3339: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .expect("timestamp")
            .timestamp_millis()
    }

    #[test]
    fn local_time_keeps_the_instant_and_carries_the_offset() {
        assert_eq!(
            local_rfc3339(ms("2026-11-06T15:57:38Z"), Some(8 * 60)).as_deref(),
            Some("2026-11-06T23:57:38+08:00")
        );
        assert_eq!(
            local_rfc3339(ms("2026-11-06T15:57:38Z"), Some(0)).as_deref(),
            Some("2026-11-06T15:57:38+00:00")
        );
        // Both directions cross the local date boundary.
        assert_eq!(
            local_rfc3339(ms("2026-11-06T20:30:00Z"), Some(8 * 60)).as_deref(),
            Some("2026-11-07T04:30:00+08:00")
        );
        assert_eq!(
            local_rfc3339(ms("2026-11-06T03:00:00Z"), Some(-5 * 60)).as_deref(),
            Some("2026-11-05T22:00:00-05:00")
        );
        // Seconds precision: sub-second input is truncated, not rounded.
        assert_eq!(
            local_rfc3339(ms("2026-11-06T15:57:38.999Z"), Some(8 * 60)).as_deref(),
            Some("2026-11-06T23:57:38+08:00")
        );
    }

    #[test]
    fn local_time_is_none_for_unknown_instants_and_impossible_offsets() {
        assert_eq!(local_rfc3339(0, Some(8 * 60)), None);
        assert_eq!(local_rfc3339(-1, Some(8 * 60)), None);
        assert_eq!(
            local_rfc3339(ms("2026-11-06T15:57:38Z"), Some(24 * 60)),
            None
        );
        assert_eq!(
            local_rfc3339(ms("2026-11-06T15:57:38Z"), Some(i32::MAX)),
            None
        );
    }
}

fn hermes_db_failure(
    source: &SourceConfig,
    reason: &'static str,
    error: &rusqlite::Error,
) -> Collected {
    let code = hermes::db_error_code(error);
    let mut collected = Collected::unavailable(
        &source.source_id,
        code,
        reason,
        format!("hermes db read failed: {error}"),
    );
    if code == codes::DB_LOCKED {
        collected.status = status::DEGRADED;
    }
    collected
}

/// Hermes sessions from the configured `state.db`. Ordering is the sessions
/// table's own `last_activity_at` (seconds → ms at the projection edge); a
/// tail is assembled from the projected rows in reverse insertion order.
fn collect_hermes(
    source: &SourceConfig,
    request: &RecentRequest,
    policy: Option<&super::automatic::AutomaticRecall>,
) -> Collected {
    let read_root = Path::new(&source.root);
    let mapped = match crate::recall::read::remap_configured(
        read_root,
        &source.root,
        source.db.as_deref(),
    ) {
        Some(mapped) if !mapped.is_empty() => mapped,
        _ => {
            return Collected::unavailable(
                &source.source_id,
                codes::SOURCE_ROOT_INVALID,
                "db_unconfigured",
                "hermes source has no db path configured".to_string(),
            )
        }
    };
    let path = Path::new(&mapped);
    if !path.is_file() {
        return Collected::unavailable(
            &source.source_id,
            codes::SOURCE_ROOT_INVALID,
            "db_missing",
            format!("hermes db does not exist: {mapped}"),
        );
    }
    let readonly = match rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(error) => {
            return hermes_db_failure(source, "db_unavailable", &error);
        }
    };
    let _ = readonly.busy_timeout(Duration::from_millis(250));
    let _ = readonly.execute_batch("PRAGMA query_only = ON;");
    // Read sessions and turn tails inside ONE `BEGIN DEFERRED` snapshot so
    // concurrent inserts cannot repeat boundary turns, and stream session
    // keyset batches until `request.limit` eligible sessions pass (`W1-F18`).
    let snapshot = match readonly.unchecked_transaction() {
        Ok(tx) => tx,
        Err(error) => {
            return hermes_db_failure(source, "db_query_failed", &error);
        }
    };
    let batch_size = if policy.is_some() {
        AUTOMATIC_SCAN_LIMIT / RECENT_MAX_PAGES
    } else {
        (request.limit * RECENT_CANDIDATE_FACTOR).max(RECENT_MIN_CANDIDATES)
    };
    let mut collected = Collected::new(&source.source_id, status::OK);
    let mut accepted = 0usize;
    let mut unreadable = 0u64;
    let mut cursor: Option<(f64, String)> = None;
    'batches: loop {
        if policy.is_some() && collected.scanned_candidates >= AUTOMATIC_SCAN_LIMIT as u64 {
            break;
        }
        let batch = match hermes::load_sessions_batch(
            &snapshot,
            cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())),
            batch_size,
            request.session_id.as_deref(),
        ) {
            Ok(batch) => batch,
            Err(error) => {
                return hermes_db_failure(source, "db_query_failed", &error);
            }
        };
        let fetched = batch.len();
        if fetched == 0 {
            break;
        }
        for (session, sort_ts) in &batch {
            cursor = Some((*sort_ts, session.id.clone()));
            if accepted >= request.limit && request.session_id.is_none() {
                break 'batches;
            }
            collected.scanned_candidates += 1;
            if !wanted(
                &session.id,
                crate::recall::contract::SESSION_KIND_INTERACTIVE,
                session.last_activity_ms,
                request,
            ) {
                continue;
            }
            if policy.is_some_and(|p| !p.authorize(&source.source_id, &mut session.cwd.clone())) {
                continue;
            }
            let messages = if request.tail_turns == 0 {
                Vec::new()
            } else {
                let roles: Vec<&str> = request.tail_roles.iter().map(String::as_str).collect();
                match hermes::load_message_tail(&snapshot, &session.id, request.tail_turns, &roles)
                {
                    Ok(messages) => messages,
                    Err(error) => {
                        if hermes::db_error_code(&error) == codes::DB_LOCKED {
                            return hermes_db_failure(source, "db_query_failed", &error);
                        }
                        unreadable += 1;
                        collected.warnings.push(WarningEntry {
                            scope: "source",
                            source_id: Some(source.source_id.clone()),
                            hit_id: None,
                            code: codes::RECORD_SKIPPED,
                            detail: Some(
                                json!({"session_id": session.id, "error": error.to_string()}),
                            ),
                        });
                        continue;
                    }
                }
            };
            let mut turns: Vec<RawTurn> = Vec::new();
            for message in messages.iter() {
                if turns.len() >= request.tail_turns {
                    break;
                }
                if !request.wants_role(message.role) {
                    continue;
                }
                let reference = HitRef {
                    source_id: source.source_id.clone(),
                    source_kind: SOURCE_KIND_HERMES.to_string(),
                    root_sha256: root_sha256(&source.root),
                    rel_path: source.db.clone().unwrap_or_default().replace('\\', "/"),
                    schema_gen: SCHEMA_HERMES_SQLITE_V1.to_string(),
                    locator: Locator::codex(
                        &session.id,
                        Some(&message.id.to_string()),
                        message.id as u64,
                        "/content",
                    ),
                    fingerprint: Fingerprint {
                        range_sha256: sha256_hex(message.content.as_bytes()),
                        file_sha256: None,
                        row_sha256: Some(sha256_hex(
                            format!("{}:{}", message.id, message.content).as_bytes(),
                        )),
                    },
                    text_range: crate::recall::hash::TextRange::new(
                        0,
                        message.content.len() as u64,
                        0,
                        message.content.lines().count() as u64,
                    ),
                };
                let (text, truncated) =
                    truncate_chars(&message.content, request.max_chars_per_turn);
                turns.push(RawTurn {
                    role: message.role,
                    timestamp_ms: message.timestamp_ms,
                    text,
                    truncated,
                    reference,
                    additional_refs: Vec::new(),
                });
            }
            turns.reverse();
            collected.sessions.push(Candidate {
                carrier: None,
                consistent_identity: true,
                source_id: source.source_id.clone(),
                session_id: session.id.clone(),
                session_kind: crate::recall::contract::SESSION_KIND_INTERACTIVE,
                title: session.title.clone(),
                cwd: session.cwd.clone(),
                last_activity_ms: session.last_activity_ms,
                tail: turns,
            });
            accepted += 1;
        }
        if request.session_id.is_some()
            || fetched < batch_size
            || (accepted >= request.limit && request.session_id.is_none())
        {
            break;
        }
    }
    drop(snapshot);
    if unreadable > 0 {
        collected.status = status::PARTIAL;
        collected.code = Some(codes::RECORD_SKIPPED);
        collected.message = Some(format!(
            "hermes messages could not be read (unreadable={unreadable})"
        ));
    }
    collected
}

#[cfg(test)]
mod ring_buffer_tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write as _};

    #[test]
    fn chunked_ring_keeps_the_same_tail_lines_and_absolute_indices() {
        let mut file = tempfile::tempfile().expect("temp file");
        let mut written: Vec<String> = Vec::new();
        for index in 0..5000usize {
            let line = format!("line {index} {}", "x".repeat(index % 50));
            writeln!(file, "{line}").expect("write");
            written.push(line);
        }
        file.seek(SeekFrom::Start(0)).expect("rewind");

        let tail = read_tail_lines_from_file(&mut file, 4096, true).expect("tail");
        let first = written.len() - tail.lines.len();
        assert!(tail.window_truncated);
        for (offset, line) in tail.lines.iter().enumerate() {
            assert_eq!(line.bytes, written[first + offset].as_bytes());
            assert_eq!(line.index, (first + offset) as u64);
        }

        // The no-indices mode reads the same final window, only the ordinals
        // are window-relative (no refs are emitted in that mode).
        file.seek(SeekFrom::Start(0)).expect("rewind");
        let plain = read_tail_lines_from_file(&mut file, 4096, false).expect("tail");
        let plain_bytes: Vec<Vec<u8>> = plain.lines.iter().map(|line| line.bytes.clone()).collect();
        let indexed_bytes: Vec<Vec<u8>> =
            tail.lines.iter().map(|line| line.bytes.clone()).collect();
        assert_eq!(plain_bytes, indexed_bytes);
    }
}

#[cfg(test)]
#[path = "../../tests/support/mixed_probe.rs"]
mod mixed_probe;
