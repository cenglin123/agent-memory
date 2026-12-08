//! Freshness of one indexed source, with **source-side** confirmation.
//!
//! A time gap between channels only *hints* that one channel stopped being
//! indexed; it cannot distinguish "the user did not run tools" from "the tool
//! channel broke". Confirmation therefore reads a bounded amount of the source
//! (`session_part` for tool/reasoning) and compares it with the narrow index
//! metadata. The query hot path never runs this: builds persist a snapshot in
//! `meta.kind_stats`, and `index-health` recomputes it on demand.

use super::{rfc3339, IndexMeta};
use crate::recall::config::{FreshnessConfig, RecallConfig, SourceConfig};
use crate::recall::contract::{SOURCE_KIND_OPENCODE, UNIT_KIND_TEXT};
use crate::recall::port::probe::{open_readonly, table_columns};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STATE_CURRENT: &str = "current";
pub const STATE_STALE: &str = "stale";
pub const STATE_UNESTABLISHED: &str = "unestablished";
pub const STATE_INACTIVE: &str = "inactive";
pub const STATE_DISABLED: &str = "disabled";
pub const STATE_UNKNOWN: &str = "unknown";

/// One kind's freshness. Serialized into `meta.kind_stats` and rendered into
/// `coverage.kinds`; the reason strings are part of the response contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindStat {
    pub rows: u64,
    pub newest_ts: i64,
    pub lag_seconds: i64,
    pub state: String,
    pub reason: String,
    /// True only when source-side evidence proves the gap; a time-gap hint
    /// leaves it false.
    #[serde(default)]
    pub confirmed: bool,
    /// `source_probe` | `file_stamp` | `none` | `budget_exceeded` | `round_max`.
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub source_rows: Option<u64>,
    #[serde(default)]
    pub source_newest_ts: i64,
    #[serde(default)]
    pub affected_sessions: Option<u64>,
    #[serde(default)]
    pub sample_sessions: Vec<String>,
    /// The time gap exceeded the threshold but the source did not confirm it.
    #[serde(default)]
    pub lag_only: bool,
}

impl KindStat {
    fn base(rows: u64, newest_ts: i64) -> Self {
        KindStat {
            rows,
            newest_ts,
            lag_seconds: 0,
            state: STATE_UNKNOWN.to_string(),
            reason: String::new(),
            confirmed: false,
            evidence: "none".to_string(),
            source_rows: None,
            source_newest_ts: 0,
            affected_sessions: None,
            sample_sessions: Vec::new(),
            lag_only: false,
        }
    }
}

/// Index-side per-kind rows/newest, from `doc_keys` only (the FTS body is never
/// read).
fn index_stats(conn: &Connection) -> BTreeMap<String, (u64, i64)> {
    let mut out = BTreeMap::new();
    let Ok(mut statement) = conn.prepare(
        "SELECT kind, COUNT(*), COALESCE(MAX(ts), 0) FROM doc_keys \
         WHERE origin = 'live' GROUP BY kind",
    ) else {
        return out;
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?.max(0) as u64,
            row.get::<_, i64>(2)?,
        ))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        out.insert(row.0, (row.1, row.2));
    }
    out
}

/// Whether the narrow metadata a freshness report depends on exists.
pub fn metadata_columns(conn: &Connection) -> bool {
    let columns = table_columns(conn, "doc_keys")
        .ok()
        .flatten()
        .unwrap_or_default();
    [
        "kind",
        "part_ordinal",
        "part_type",
        "index_sha256",
        "message_seq",
        "truncated",
    ]
    .iter()
    .all(|needed| columns.iter().any(|name| name.as_str() == *needed))
}

/// One channel presence at a source part identity.
#[derive(Debug, Clone)]
struct SourceIdentity {
    session_id: String,
    message_id: String,
    ordinal: i64,
    part_type: String,
    kind: String,
}

/// Bounded source evidence for one non-text kind.
#[derive(Debug, Clone)]
struct Evidence {
    probe: &'static str,
    rows: Option<u64>,
    newest: i64,
    sessions: Vec<String>,
    identities: Vec<SourceIdentity>,
}

fn no_evidence(probe: &'static str) -> Evidence {
    Evidence {
        probe,
        rows: None,
        newest: 0,
        sessions: Vec::new(),
        identities: Vec::new(),
    }
}

fn interrupted(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

/// Project the source row for one channel. `None` means the channel would not
/// produce a unit under the same rules the index projector uses.
fn channel_present(kind: &str, value: &serde_json::Value) -> bool {
    use crate::recall::port::project::{tool_part_name, tool_part_output};
    match kind {
        "tool_input" => tool_part_name(value).is_some(),
        "tool_output" => {
            let state = value.get("state");
            tool_part_output(state)
                .map(|output| !output.trim().is_empty())
                .unwrap_or(false)
        }
        "reasoning" => {
            matches!(
                crate::recall::port::project::classify_part(
                    &crate::recall::port::model::PartData::Block(value.clone())
                ),
                crate::recall::port::project::PartOutcome::Thinking { projection }
                    if !projection.is_empty()
            )
        }
        _ => false,
    }
}

fn part_evidence(db: &Connection, kind: &str, config: &FreshnessConfig, now_ms: i64) -> Evidence {
    let source_type = match kind {
        "tool_input" | "tool_output" => "tool",
        other => other,
    };
    let columns = table_columns(db, "session_part")
        .ok()
        .flatten()
        .unwrap_or_default();
    if columns.is_empty()
        || !["message_id", "session_id", "ordinal", "type", "data"]
            .iter()
            .all(|needed| columns.iter().any(|name| name.as_str() == *needed))
    {
        return no_evidence("none");
    }
    let has_created = columns.iter().any(|name| name.as_str() == "time_created");
    let created = if has_created { "time_created" } else { "0" };
    let window_start = now_ms.saturating_sub(
        config
            .probe_window_days
            .saturating_mul(86_400_000)
            .min(i64::MAX as u64) as i64,
    );
    let budget = config.probe_max_rows.max(1) as i64;
    let start = std::time::Instant::now();
    let limit_ms = config.probe_max_ms.max(1);
    let _ = db.progress_handler(
        10_000,
        Some(move || start.elapsed().as_millis() >= u128::from(limit_ms)),
    );
    let sql = format!(
        "SELECT session_id, message_id, ordinal, {created}, data FROM session_part \
         WHERE type = ?1 AND ({created} = 0 OR {created} >= ?2) LIMIT ?3"
    );
    let mut statement = match db.prepare(&sql) {
        Ok(statement) => statement,
        Err(_) => {
            let _ = db.progress_handler(0, None::<fn() -> bool>);
            return no_evidence("none");
        }
    };
    let mut rows = match statement.query(rusqlite::params![source_type, window_start, budget + 1]) {
        Ok(rows) => rows,
        Err(error) => {
            let _ = db.progress_handler(0, None::<fn() -> bool>);
            return if interrupted(&error) {
                no_evidence("budget_exceeded")
            } else {
                no_evidence("none")
            };
        }
    };
    let mut evidence = Evidence {
        probe: "source_probe",
        rows: Some(0),
        newest: 0,
        sessions: Vec::new(),
        identities: Vec::new(),
    };
    let mut count = 0u64;
    let mut budget_hit = false;
    loop {
        match rows.next() {
            Ok(None) => break,
            Ok(Some(row)) => {
                count += 1;
                if count > budget as u64 {
                    budget_hit = true;
                    break;
                }
                let session_id: String = row.get(0).unwrap_or_default();
                let message_id: String = row.get(1).unwrap_or_default();
                let ordinal: i64 = row.get(2).unwrap_or(-1);
                let created: i64 = row.get(3).unwrap_or(0);
                let data: Option<String> = row.get(4).ok();
                let Some(data) = data else { continue };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&data) else {
                    continue;
                };
                if !channel_present(kind, &value) {
                    continue;
                }
                evidence.rows = Some(evidence.rows.unwrap_or(0) + 1);
                evidence.newest = evidence.newest.max(created);
                if !evidence.sessions.iter().any(|seen| seen == &session_id) {
                    evidence.sessions.push(session_id.clone());
                }
                evidence.identities.push(SourceIdentity {
                    session_id,
                    message_id,
                    ordinal,
                    part_type: source_type.to_string(),
                    kind: kind.to_string(),
                });
            }
            Err(error) => {
                let _ = db.progress_handler(0, None::<fn() -> bool>);
                return if interrupted(&error) {
                    no_evidence("budget_exceeded")
                } else {
                    no_evidence("none")
                };
            }
        }
    }
    let _ = db.progress_handler(0, None::<fn() -> bool>);
    if budget_hit {
        return Evidence {
            probe: "budget_exceeded",
            rows: Some(count),
            newest: 0,
            sessions: Vec::new(),
            identities: Vec::new(),
        };
    }
    evidence
}

/// Source identities that the index does not hold. This catches a long session
/// that already has one old unit but missed later parts of the same channel.
fn affected_sessions(
    conn: &Connection,
    identities: &[SourceIdentity],
    limit: usize,
) -> (u64, Vec<String>) {
    if identities.is_empty() {
        return (0, Vec::new());
    }
    let created = conn.execute_batch(
        "DROP TABLE IF EXISTS temp.kind_source_ids;
         CREATE TEMP TABLE kind_source_ids (
             session_id TEXT NOT NULL,
             message_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL,
             part_type TEXT NOT NULL,
             kind TEXT NOT NULL
         );",
    );
    if created.is_err() {
        return (0, Vec::new());
    }
    if let Ok(mut insert) = conn.prepare(
        "INSERT INTO kind_source_ids(session_id, message_id, ordinal, part_type, kind) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    ) {
        for identity in identities {
            let _ = insert.execute(rusqlite::params![
                identity.session_id,
                identity.message_id,
                identity.ordinal,
                identity.part_type,
                identity.kind
            ]);
        }
    }
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT s.session_id) FROM kind_source_ids s
             WHERE NOT EXISTS (
                 SELECT 1 FROM doc_keys d
                 WHERE d.session_id = s.session_id AND d.message_id = s.message_id
                   AND d.part_ordinal = s.ordinal AND d.part_type = s.part_type
                   AND d.kind = s.kind AND d.origin = 'live'
             )",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let mut samples = Vec::new();
    if let Ok(mut statement) = conn.prepare(
        "SELECT s.session_id FROM kind_source_ids s
         WHERE NOT EXISTS (
             SELECT 1 FROM doc_keys d
             WHERE d.session_id = s.session_id AND d.message_id = s.message_id
               AND d.part_ordinal = s.ordinal AND d.part_type = s.part_type
               AND d.kind = s.kind AND d.origin = 'live'
         )
         GROUP BY s.session_id LIMIT ?1",
    ) {
        if let Ok(rows) = statement.query_map([limit as i64], |row| row.get::<_, String>(0)) {
            for session in rows.flatten() {
                samples.push(session);
            }
        }
    }
    (count.max(0) as u64, samples)
}

fn active_days(conn: &Connection, kind: &str, since_ms: i64) -> i64 {
    conn.query_row(
        "SELECT COUNT(DISTINCT date(ts / 1000, 'unixepoch')) FROM doc_keys \
         WHERE origin = 'live' AND kind = ?1 AND ts >= ?2",
        rusqlite::params![kind, since_ms],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

/// Compute every kind's state for one OpenCode index.
///
/// `source_max_ts` is the clock the build round observed on `session_message`;
/// it is the text channel's source evidence (the round already read those rows,
/// so no extra scan is paid). `now_ms` makes the decision testable.
pub fn compute_opencode(
    index: &Connection,
    source_db: &Connection,
    config: &FreshnessConfig,
    source_max_ts: i64,
    now_ms: i64,
) -> BTreeMap<String, KindStat> {
    let stats = index_stats(index);
    let index_newest = stats.values().map(|(_, newest)| *newest).max().unwrap_or(0);
    let kinds = [
        UNIT_KIND_TEXT,
        crate::recall::contract::UNIT_KIND_TOOL_INPUT,
        crate::recall::contract::UNIT_KIND_TOOL_OUTPUT,
        crate::recall::contract::UNIT_KIND_REASONING,
    ];
    let mut out = BTreeMap::new();
    for entry in kinds {
        let (rows, newest_ts) = stats.get(entry).copied().unwrap_or((0, 0));
        let stat = compute_one(
            index,
            source_db,
            config,
            entry,
            rows,
            newest_ts,
            index_newest,
            source_max_ts,
            now_ms,
        );
        out.insert(entry.to_string(), stat);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn compute_one(
    index: &Connection,
    source_db: &Connection,
    config: &FreshnessConfig,
    kind: &str,
    rows: u64,
    newest_ts: i64,
    index_newest: i64,
    source_max_ts: i64,
    now_ms: i64,
) -> KindStat {
    let mut stat = KindStat::base(rows, newest_ts);
    if !config.enabled {
        stat.state = STATE_DISABLED.to_string();
        stat.reason = "disabled".to_string();
        return stat;
    }
    let lag_seconds = index_newest.saturating_sub(newest_ts).max(0) / 1000;
    stat.lag_seconds = lag_seconds;
    let (probe, source_rows, source_newest, source_sessions, source_ids) = match kind {
        UNIT_KIND_TEXT => {
            // The build round read the messages; its observed clock is the
            // source side evidence, with no extra table pass.
            (
                "round_max".to_string(),
                None,
                source_max_ts,
                Vec::new(),
                Vec::new(),
            )
        }
        _ => {
            let evidence = part_evidence(source_db, kind, config, now_ms);
            (
                evidence.probe.to_string(),
                evidence.rows,
                evidence.newest,
                evidence.sessions,
                evidence.identities,
            )
        }
    };
    stat.evidence = probe.clone();
    stat.source_rows = source_rows;
    stat.source_newest_ts = source_newest;

    if probe == "budget_exceeded" {
        stat.state = STATE_UNKNOWN.to_string();
        stat.reason = "probe_budget_exceeded".to_string();
        return stat;
    }

    let confirmed_missing = source_rows.unwrap_or(0) > 0 && rows == 0;
    let confirmed_lag = source_newest > 0
        && source_newest.saturating_sub(newest_ts).max(0) / 1000 > config.kind_lag_seconds;
    let (affected, samples) = if kind == UNIT_KIND_TEXT || source_sessions.is_empty() {
        (0, Vec::new())
    } else {
        affected_sessions(index, &source_ids, 5)
    };
    stat.affected_sessions = (affected > 0).then_some(affected);
    stat.sample_sessions = samples;
    let confirmed = confirmed_missing || confirmed_lag || affected > 0;
    stat.confirmed = confirmed;

    if rows == 0 {
        if confirmed_missing {
            stat.state = STATE_STALE.to_string();
            stat.reason = "source_has_rows_index_empty".to_string();
        } else {
            stat.state = STATE_UNESTABLISHED.to_string();
            stat.reason = "no_rows".to_string();
        }
        return stat;
    }
    // A source-side confirmed gap outranks every sampled/time guard. Low row
    // counts, a short established history or a missing index clock must not
    // turn "source has a part identity the index lacks" back into ok.
    if confirmed {
        stat.state = STATE_STALE.to_string();
        stat.reason = if confirmed_missing {
            "source_has_rows_index_empty".to_string()
        } else if affected > 0 {
            "source_sessions_missing_kind".to_string()
        } else {
            "source_lag".to_string()
        };
        return stat;
    }
    if index_newest <= 0 {
        stat.state = STATE_UNKNOWN.to_string();
        stat.reason = "no_index_clock".to_string();
        return stat;
    }
    if rows < config.min_kind_rows {
        stat.state = STATE_UNESTABLISHED.to_string();
        stat.reason = "min_kind_rows".to_string();
        return stat;
    }
    if active_days(index, kind, index_newest - 14 * 86_400_000) < config.established_days as i64 {
        stat.state = STATE_UNESTABLISHED.to_string();
        stat.reason = "established_days".to_string();
        return stat;
    }
    let index_idle =
        now_ms.saturating_sub(index_newest).max(0) / 1000 > config.activity_window_seconds;
    let source_idle = source_newest <= index_newest;
    if index_idle && source_idle {
        stat.state = STATE_INACTIVE.to_string();
        stat.reason = "inactive".to_string();
        return stat;
    }
    stat.state = STATE_CURRENT.to_string();
    if lag_seconds > config.kind_lag_seconds {
        stat.lag_only = true;
        stat.reason = "kind_lag".to_string();
    }
    stat
}

/// Apply the whole-chain file-stamp signal: when the host file moved and the
/// index did not follow, every kind is stale regardless of channel balance.
pub fn apply_source_stale(stats: &mut BTreeMap<String, KindStat>, stale_since: Option<i64>) {
    let Some(_stamp) = stale_since else {
        return;
    };
    for stat in stats.values_mut() {
        // Never erase a stronger channel proof. A confirmed missing kind or a
        // budget status stays visible when the whole-chain stamp also moved.
        if stat.confirmed || stat.reason == "probe_budget_exceeded" {
            continue;
        }
        stat.state = STATE_STALE.to_string();
        stat.reason = "source_changed".to_string();
        stat.confirmed = false;
        stat.lag_only = true;
        stat.evidence = "file_stamp".to_string();
    }
}

/// Render `kinds` for `coverage.kinds` (RFC3339 UTC for every instant).
pub fn kinds_value(stats: &BTreeMap<String, KindStat>) -> Value {
    let mut kinds = Map::new();
    let mut stale = Vec::new();
    for (kind, stat) in stats {
        let mut block = Map::new();
        block.insert("rows".into(), json!(stat.rows));
        block.insert("newest_ts".into(), json!(rfc3339(stat.newest_ts)));
        block.insert("lag_seconds".into(), json!(stat.lag_seconds));
        block.insert("state".into(), json!(stat.state));
        if !stat.reason.is_empty() {
            block.insert("reason".into(), json!(stat.reason));
        }
        block.insert("confirmed".into(), json!(stat.confirmed));
        block.insert("evidence".into(), json!(stat.evidence));
        block.insert("source_rows".into(), json!(stat.source_rows));
        block.insert(
            "source_newest_ts".into(),
            json!(rfc3339(stat.source_newest_ts)),
        );
        if let Some(affected) = stat.affected_sessions {
            block.insert("affected_sessions".into(), json!(affected));
            block.insert("sample_sessions".into(), json!(stat.sample_sessions));
        }
        if stat.lag_only {
            block.insert("lag_only".into(), json!(true));
        }
        if stat.confirmed && stat.state == STATE_STALE {
            stale.push(kind.clone());
        }
        kinds.insert(kind.clone(), Value::Object(block));
    }
    let mut out = Map::new();
    out.insert("kinds".into(), Value::Object(kinds));
    out.insert("stale_kinds".into(), json!(stale));
    Value::Object(out)
}

pub fn persisted(meta: &IndexMeta) -> &BTreeMap<String, KindStat> {
    &meta.kind_stats
}

/// Read the host database path for an OpenCode source.
pub fn opencode_db_path(source: &SourceConfig) -> PathBuf {
    match source.db.as_deref() {
        Some(value) => PathBuf::from(value),
        None => Path::new(&source.root).join("opencode.db"),
    }
}

/// Recompute one source's health on demand (`index-health`).
pub fn health_report(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
) -> (String, u8, Value) {
    health_report_with_path(config, source, index_path, None)
}

/// Like [`health_report`], with the configuration path that produced `config`
/// so every repair hint is directly executable (`--config` included).
pub fn health_report_with_path(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    config_path: Option<&Path>,
) -> (String, u8, Value) {
    let mut out = Map::new();
    out.insert("source_id".into(), json!(source.source_id));
    out.insert("source_kind".into(), json!(source.kind.as_str()));
    if let Some(reason) = &source.reason {
        out.insert("reason".into(), json!(reason));
    }
    out.insert(
        "thresholds".into(),
        json!({
            "kind_lag_seconds": config.freshness.kind_lag_seconds,
            "min_kind_rows": config.freshness.min_kind_rows,
            "established_days": config.freshness.established_days,
            "activity_window_seconds": config.freshness.activity_window_seconds,
            "probe_window_days": config.freshness.probe_window_days,
            "probe_max_rows": config.freshness.probe_max_rows,
            "probe_max_ms": config.freshness.probe_max_ms,
        }),
    );
    if source.kind.as_str() != SOURCE_KIND_OPENCODE {
        out.insert("status".into(), json!("unsupported_source"));
        return ("unsupported_source".into(), 3, Value::Object(out));
    }
    if !index_path.is_file() {
        out.insert("status".into(), json!("missing_index"));
        return ("missing_index".into(), 3, Value::Object(out));
    }
    let header_ok = super::sqlite_header_ok(index_path).unwrap_or(false);
    if !header_ok {
        out.insert("status".into(), json!("index_unreadable"));
        insert_index_repair(
            &mut out,
            config_path,
            &source.source_id,
            true,
            Some("index is not a SQLite database"),
        );
        return ("index_unreadable".into(), 3, Value::Object(out));
    }
    let index = match open_readonly(index_path) {
        Ok(connection) => connection,
        Err(_) => {
            out.insert("status".into(), json!("index_unreadable"));
            insert_index_repair(
                &mut out,
                config_path,
                &source.source_id,
                true,
                Some("index is not a readable SQLite database"),
            );
            return ("index_unreadable".into(), 3, Value::Object(out));
        }
    };
    let meta = match IndexMeta::load(&index) {
        Ok(Some(meta)) => meta,
        _ => {
            out.insert("status".into(), json!("metadata_unavailable"));
            insert_index_repair(&mut out, config_path, &source.source_id, false, None);
            return ("metadata_unavailable".into(), 8, Value::Object(out));
        }
    };
    let expected = super::projector_version(source.kind);
    if meta.schema_version != super::INDEX_SCHEMA_VERSION {
        out.insert("status".into(), json!("schema_stale"));
        insert_index_repair(
            &mut out,
            config_path,
            &source.source_id,
            true,
            Some("schema_version is stale"),
        );
        return ("schema_stale".into(), 8, Value::Object(out));
    }
    if super::schema_migration_state(&index).as_deref() == Some(super::MIGRATION_HALF) {
        out.insert("status".into(), json!("schema_half_migrated"));
        insert_index_repair(
            &mut out,
            config_path,
            &source.source_id,
            true,
            Some("layout migration did not finish"),
        );
        return ("schema_half_migrated".into(), 8, Value::Object(out));
    }
    if meta.redaction_enabled != config.redact
        || meta.redaction_patterns_sha256
            != super::redact::patterns_sha256(&config.redact_patterns)
    {
        out.insert("status".into(), json!("redaction_changed"));
        insert_index_repair(
            &mut out,
            config_path,
            &source.source_id,
            true,
            Some("redaction configuration changed"),
        );
        return ("redaction_changed".into(), 8, Value::Object(out));
    }
    out.insert(
        "projector".into(),
        json!({"expected": expected, "stored": meta.projector_version, "matches": meta.projector_version == expected}),
    );
    if meta.projector_version != expected || meta.kind_stats.is_empty() {
        out.insert("status".into(), json!("migrated_only"));
        insert_index_repair(&mut out, config_path, &source.source_id, true, None);
        return ("migrated_only".into(), 8, Value::Object(out));
    }
    let state = super::index_state(&index, expected);
    if state == "old" {
        out.insert("status".into(), json!("metadata_unavailable"));
        insert_index_repair(&mut out, config_path, &source.source_id, false, None);
        return ("metadata_unavailable".into(), 8, Value::Object(out));
    }
    if state == "rebuild_failed" {
        out.insert("status".into(), json!("rebuild_failed"));
        return ("rebuild_failed".into(), 8, Value::Object(out));
    }
    if !metadata_columns(&index) {
        out.insert("status".into(), json!("metadata_unavailable"));
        insert_index_repair(&mut out, config_path, &source.source_id, false, None);
        return ("metadata_unavailable".into(), 8, Value::Object(out));
    }
    let db_path = opencode_db_path(source);
    let Ok(db) = open_readonly(&db_path) else {
        out.insert("status".into(), json!("source_unavailable"));
        return ("source_unavailable".into(), 3, Value::Object(out));
    };
    let source_max_ts: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(time_created), 0) FROM session_message",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let mut stats = compute_opencode(
        &index,
        &db,
        &config.freshness,
        source_max_ts,
        super::now_ms(),
    );
    let stale_since = super::coverage::source_stale_since_for(source, &meta);
    apply_source_stale(&mut stats, stale_since);
    let kinds = kinds_value(&stats);
    let stale: Vec<String> = kinds
        .get("stale_kinds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let budget = stats
        .values()
        .any(|stat| stat.reason == "probe_budget_exceeded");
    out.insert(
        "kinds".into(),
        kinds.get("kinds").cloned().unwrap_or(Value::Null),
    );
    out.insert("stale_kinds".into(), json!(stale));
    out.insert("indexed_at".into(), json!(rfc3339(meta.built_at_ms)));
    out.insert("rows".into(), json!(meta.rows));
    out.insert("redacted_units".into(), json!(meta.redacted_units));
    out.insert("redacted_fields".into(), json!(meta.redacted_fields));
    if !stale.is_empty() {
        out.insert("status".into(), json!("stale"));
        return ("stale".into(), 8, Value::Object(out));
    }
    if budget {
        out.insert("status".into(), json!("probe_budget_exceeded"));
        return ("probe_budget_exceeded".into(), 8, Value::Object(out));
    }
    out.insert("status".into(), json!("ok"));
    ("ok".into(), 0, Value::Object(out))
}

fn insert_index_repair(
    out: &mut Map<String, Value>,
    config_path: Option<&Path>,
    source_id: &str,
    rebuild: bool,
    reason: Option<&str>,
) {
    let hint = crate::call_surface::index_repair_hint(config_path, source_id, rebuild, reason);
    out.insert("hint".into(), json!(hint.hint));
    out.insert("command_args".into(), json!(hint.command_args));
    out.insert("command_sh".into(), json!(hint.command_sh));
    if let Some(command) = hint.command {
        out.insert("command".into(), json!(command));
    }
    if let Some(command_ps) = hint.command_ps {
        out.insert("command_ps".into(), json!(command_ps));
    }
    if let Some(command_pwsh) = hint.command_pwsh {
        out.insert("command_pwsh".into(), json!(command_pwsh));
    }
    if let Some(note) = hint.note {
        out.insert("command_note".into(), json!(note));
    }
}
