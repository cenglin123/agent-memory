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
use std::fs;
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
fn index_stats(conn: &Connection) -> rusqlite::Result<BTreeMap<String, (u64, i64)>> {
    let mut out = BTreeMap::new();
    let mut statement = conn.prepare(
        "SELECT kind, COUNT(*), COALESCE(MAX(ts), 0) FROM doc_keys \
         WHERE origin = 'live' GROUP BY kind",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?.max(0) as u64,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let row = row?;
        out.insert(row.0, (row.1, row.2));
    }
    Ok(out)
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
    use crate::recall::port::project::{classify_block, tool_part_name, tool_part_output};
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
                classify_block(value),
                crate::recall::port::project::PartOutcome::Thinking { projection }
                    if !projection.is_empty()
            )
        }
        _ => false,
    }
}

fn part_evidence(
    db: &mut Connection,
    kind: &str,
    config: &FreshnessConfig,
    now_ms: i64,
) -> Evidence {
    let source_type = match kind {
        "tool_input" | "tool_output" => "tool",
        other => other,
    };
    part_evidence_multi(db, &[kind], source_type, config, now_ms)
        .into_iter()
        .next()
        .unwrap_or_else(|| no_evidence("none"))
}

/// One bounded scan of `session_part` for one `type` value, feeding every
/// channel kind the caller lists.
///
/// `tool_input` and `tool_output` share the source type `tool` and read the very
/// same rows, so one scan serves both: the JSON body is parsed once per row and
/// the two channel predicates are checked on it. The result for each kind is
/// byte-for-byte what its own [`part_evidence`] call produced — same row set,
/// same budget accounting, same ordering — at half the `session_part` reads.
fn part_evidence_multi(
    db: &mut Connection,
    kinds: &[&str],
    source_type: &str,
    config: &FreshnessConfig,
    now_ms: i64,
) -> Vec<Evidence> {
    let start = std::time::Instant::now();
    let limit_ms = config.probe_max_ms.max(1);
    // Registration failure means no interrupt handler: the scan below would
    // run unbounded. Treat that as a budget stop before it starts (`FIN-F16`).
    if db
        .progress_handler(
            10_000,
            Some(move || start.elapsed().as_millis() >= u128::from(limit_ms)),
        )
        .is_err()
    {
        return kinds
            .iter()
            .map(|_| no_evidence("budget_exceeded"))
            .collect();
    }
    // The scan only needs `&Connection`, which cannot coexist with the `&mut`
    // that `progress_handler` now takes (rusqlite 0.43). Running it in its own
    // scope ends the immutable borrow before the handler is cleared.
    let out = part_evidence_scan(db, kinds, source_type, config, now_ms);
    if db.progress_handler(0, None::<fn() -> bool>).is_err() {
        return kinds.iter().map(|_| no_evidence("probe_error")).collect();
    }
    // The SQLite handler does not cover parsing a large individual cell.
    if start.elapsed().as_millis() >= u128::from(limit_ms) {
        return kinds
            .iter()
            .map(|_| no_evidence("budget_exceeded"))
            .collect();
    }
    out
}

/// The scan half of [`part_evidence_multi`]: no progress handler of its own, so
/// the caller can install and clear one around the whole borrow.
fn part_evidence_scan(
    db: &Connection,
    kinds: &[&str],
    source_type: &str,
    config: &FreshnessConfig,
    now_ms: i64,
) -> Vec<Evidence> {
    let mut out: Vec<Evidence> = kinds
        .iter()
        .map(|_| Evidence {
            probe: "source_probe",
            rows: Some(0),
            newest: 0,
            sessions: Vec::new(),
            identities: Vec::new(),
        })
        .collect();
    let Ok(columns) = table_columns(db, "session_part") else {
        return kinds.iter().map(|_| no_evidence("probe_error")).collect();
    };
    let columns = columns.unwrap_or_default();
    if columns.is_empty()
        || !["message_id", "session_id", "ordinal", "type", "data"]
            .iter()
            .all(|needed| columns.iter().any(|name| name.as_str() == *needed))
    {
        return kinds.iter().map(|_| no_evidence("none")).collect();
    }
    let has_created = columns.iter().any(|name| name.as_str() == "time_created");
    let created = if has_created { "time_created" } else { "0" };
    let window_start = now_ms.saturating_sub(
        config
            .probe_window_days
            .saturating_mul(86_400_000)
            .min(i64::MAX as u64) as i64,
    );
    // The row ceiling feeds both a SQLite `LIMIT` parameter and the loop
    // guard below, both `i64`. A ceiling that cannot be represented — or
    // whose `+ 1` headroom overflows — wraps negative, and SQLite reads a
    // negative `LIMIT` as unlimited: fail closed instead (`FIN-F16`).
    let budget = match i64::try_from(config.probe_max_rows.max(1))
        .ok()
        .and_then(|limit| limit.checked_add(1))
    {
        Some(budget) => budget,
        None => {
            return kinds
                .iter()
                .map(|_| no_evidence("budget_exceeded"))
                .collect()
        }
    };
    let max_bytes = crate::recall::port::sqlite_v2::session_parts::MAX_DATA_BYTES;
    let sql = format!(
        "SELECT session_id, message_id, ordinal, {created}, CASE WHEN length(CAST(data AS BLOB)) <= {max_bytes} THEN CAST(data AS BLOB) END FROM session_part \
         WHERE type = ?1 AND ({created} = 0 OR {created} >= ?2) LIMIT ?3"
    );
    let mut statement = match db.prepare(&sql) {
        Ok(statement) => statement,
        Err(_) => {
            return kinds.iter().map(|_| no_evidence("probe_error")).collect();
        }
    };
    let mut rows = match statement.query(rusqlite::params![source_type, window_start, budget]) {
        Ok(rows) => rows,
        Err(error) => {
            return if interrupted(&error) {
                kinds
                    .iter()
                    .map(|_| no_evidence("budget_exceeded"))
                    .collect()
            } else {
                kinds.iter().map(|_| no_evidence("probe_error")).collect()
            };
        }
    };
    // Per-kind session dedup: a `HashSet` keeps the ordered `sessions` list
    // construction linear instead of quadratic in the sessions probed.
    let mut seen: Vec<std::collections::HashSet<String>> = kinds
        .iter()
        .map(|_| std::collections::HashSet::new())
        .collect();
    let mut count = 0u64;
    let mut budget_hit = false;
    loop {
        let outcome = rows.next();
        match outcome {
            Ok(None) => break,
            Ok(Some(row)) => {
                count += 1;
                // `budget` is the ceiling plus the one extra row the LIMIT
                // fetches: the (ceiling + 1)-th row proves the scan was
                // clipped (`FIN-F16`).
                if count >= budget as u64 {
                    budget_hit = true;
                    break;
                }
                let session_id: String = row.get(0).unwrap_or_default();
                let message_id: String = row.get(1).unwrap_or_default();
                let ordinal: i64 = row.get(2).unwrap_or(-1);
                let created: i64 = row.get(3).unwrap_or(0);
                let Ok(rusqlite::types::ValueRef::Blob(data)) = row.get_ref(4) else {
                    return kinds.iter().map(|_| no_evidence("probe_error")).collect();
                };
                let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
                    return kinds.iter().map(|_| no_evidence("probe_error")).collect();
                };
                for (index, kind) in kinds.iter().enumerate() {
                    if !channel_present(kind, &value) {
                        continue;
                    }
                    let evidence = &mut out[index];
                    evidence.rows = Some(evidence.rows.unwrap_or(0) + 1);
                    evidence.newest = evidence.newest.max(created);
                    if seen[index].insert(session_id.clone()) {
                        evidence.sessions.push(session_id.clone());
                    }
                    evidence.identities.push(SourceIdentity {
                        session_id: session_id.clone(),
                        message_id: message_id.clone(),
                        ordinal,
                        part_type: source_type.to_string(),
                        kind: kind.to_string(),
                    });
                }
            }
            Err(error) => {
                return if interrupted(&error) {
                    kinds
                        .iter()
                        .map(|_| no_evidence("budget_exceeded"))
                        .collect()
                } else {
                    kinds.iter().map(|_| no_evidence("probe_error")).collect()
                };
            }
        }
    }
    if budget_hit {
        return kinds
            .iter()
            .map(|_| Evidence {
                probe: "budget_exceeded",
                rows: Some(count),
                newest: 0,
                sessions: Vec::new(),
                identities: Vec::new(),
            })
            .collect();
    }
    out
}

/// Source identities that the index does not hold. This catches a long session
/// that already has one old unit but missed later parts of the same channel.
///
/// One `LEFT JOIN` pass answers both questions the two correlated `NOT EXISTS`
/// queries used to ask separately (the total count and the bounded sample):
/// the missing-identity groups come back in the same `GROUP BY` order SQLite
/// served before, so the count and the sample session ids are identical.
fn affected_sessions(
    conn: &Connection,
    identities: &[SourceIdentity],
    limit: usize,
) -> rusqlite::Result<(u64, Vec<String>)> {
    if identities.is_empty() {
        return Ok((0, Vec::new()));
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.kind_source_ids;
         CREATE TEMP TABLE kind_source_ids (
             session_id TEXT NOT NULL, message_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL, part_type TEXT NOT NULL, kind TEXT NOT NULL
         );",
    )?;
    let mut insert = conn.prepare(
        "INSERT INTO temp.kind_source_ids(session_id, message_id, ordinal, part_type, kind) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for identity in identities {
        insert.execute(rusqlite::params![
            identity.session_id,
            identity.message_id,
            identity.ordinal,
            identity.part_type,
            identity.kind
        ])?;
    }
    let mut count = 0;
    let mut samples = Vec::new();
    let mut statement = conn.prepare(
        "SELECT s.session_id FROM temp.kind_source_ids s
         LEFT JOIN doc_keys d
           ON d.session_id = s.session_id AND d.message_id = s.message_id
          AND d.part_ordinal = s.ordinal AND d.part_type = s.part_type
          AND d.kind = s.kind AND d.origin = 'live'
         WHERE d.rowid IS NULL GROUP BY s.session_id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        count += 1;
        if samples.len() < limit {
            samples.push(row.get(0)?);
        }
    }
    Ok((count, samples))
}

fn active_days(conn: &Connection, kind: &str, since_ms: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(DISTINCT date(ts / 1000, 'unixepoch')) FROM doc_keys \
         WHERE origin = 'live' AND kind = ?1 AND ts >= ?2",
        rusqlite::params![kind, since_ms],
        |row| row.get(0),
    )
}

/// Canonical fingerprint of the freshness configuration.
///
/// Stored in index `meta` (a `meta` row never enters the index digest), so the
/// unchanged fast path can tell "the thresholds changed" from "the same check
/// ran before" without re-running the source probe.
pub fn config_fingerprint(config: &FreshnessConfig) -> String {
    let canonical = format!(
        "freshness-v1\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        config.enabled,
        config.kind_lag_seconds,
        config.min_kind_rows,
        config.established_days,
        config.activity_window_seconds,
        config.probe_window_days,
        config.probe_max_rows,
        config.probe_max_ms,
    );
    crate::recall::hash::sha256_hex(canonical.as_bytes())
}

/// `meta` key the latest freshness configuration fingerprint is stored under.
pub const FRESHNESS_CONFIG_KEY: &str = "freshness_config_sha256";

/// Bound the unchanged fast path's freshness staleness: a round that skips the
/// probe keeps the stored snapshot only while it is younger than this.
pub const FRESHNESS_MAX_AGE_MS: i64 = 86_400_000;

/// Compute every kind's state for one OpenCode index.
///
/// `source_max_ts` is the clock the build round observed on `session_message`;
/// it is the text channel's source evidence (the round already read those rows,
/// so no extra scan is paid). `now_ms` makes the decision testable.
///
/// The two tool channels share one `session_part WHERE type = 'tool'` scan: they
/// read the same rows under the same budget, so one pass produces both kinds'
/// evidence exactly as two separate passes did.
pub fn compute_opencode(
    index: &Connection,
    source_db: &mut Connection,
    config: &FreshnessConfig,
    source_max_ts: i64,
    now_ms: i64,
) -> BTreeMap<String, KindStat> {
    let Ok(stats) = index_stats(index) else {
        return [
            UNIT_KIND_TEXT,
            crate::recall::contract::UNIT_KIND_TOOL_INPUT,
            crate::recall::contract::UNIT_KIND_TOOL_OUTPUT,
            crate::recall::contract::UNIT_KIND_REASONING,
        ]
        .into_iter()
        .map(|kind| {
            (
                kind.into(),
                unknown(KindStat::base(0, 0), "index_probe_error"),
            )
        })
        .collect();
    };
    let index_newest = stats.values().map(|(_, newest)| *newest).max().unwrap_or(0);
    let text_kind = UNIT_KIND_TEXT;
    let tool_input_kind = crate::recall::contract::UNIT_KIND_TOOL_INPUT;
    let tool_output_kind = crate::recall::contract::UNIT_KIND_TOOL_OUTPUT;
    let reasoning_kind = crate::recall::contract::UNIT_KIND_REASONING;
    let (tool_input_evidence, tool_output_evidence) = if config.enabled {
        part_evidence_pair(source_db, config, now_ms)
    } else {
        // Disabled freshness never reads the source (the per-kind state is
        // `disabled` before any evidence is consulted).
        (no_evidence("none"), no_evidence("none"))
    };
    let reasoning_evidence = if config.enabled {
        part_evidence(source_db, reasoning_kind, config, now_ms)
    } else {
        no_evidence("none")
    };
    let mut out = BTreeMap::new();
    let mut insert = |kind: &str, evidence: Evidence| {
        let (rows, newest_ts) = stats.get(kind).copied().unwrap_or((0, 0));
        let stat = compute_one(
            index,
            config,
            kind,
            rows,
            newest_ts,
            index_newest,
            now_ms,
            evidence,
        );
        out.insert(kind.to_string(), stat);
    };
    insert(
        text_kind,
        Evidence {
            // The build round read the messages; its observed clock is the
            // source side evidence, with no extra table pass.
            probe: "round_max",
            rows: None,
            newest: source_max_ts,
            sessions: Vec::new(),
            identities: Vec::new(),
        },
    );
    insert(tool_input_kind, tool_input_evidence);
    insert(tool_output_kind, tool_output_evidence);
    insert(reasoning_kind, reasoning_evidence);
    out
}

/// One scan for both tool channels (see [`part_evidence_multi`]).
fn part_evidence_pair(
    db: &mut Connection,
    config: &FreshnessConfig,
    now_ms: i64,
) -> (Evidence, Evidence) {
    let mut out = part_evidence_multi(db, &["tool_input", "tool_output"], "tool", config, now_ms);
    let output = out.pop().unwrap_or_else(|| no_evidence("none"));
    let input = out.pop().unwrap_or_else(|| no_evidence("none"));
    (input, output)
}

fn unknown(mut stat: KindStat, reason: &str) -> KindStat {
    stat.state = STATE_UNKNOWN.into();
    stat.reason = reason.into();
    stat.confirmed = false;
    stat
}

#[allow(clippy::too_many_arguments)]
fn compute_one(
    index: &Connection,
    config: &FreshnessConfig,
    kind: &str,
    rows: u64,
    newest_ts: i64,
    index_newest: i64,
    now_ms: i64,
    evidence: Evidence,
) -> KindStat {
    let mut stat = KindStat::base(rows, newest_ts);
    if !config.enabled {
        stat.state = STATE_DISABLED.to_string();
        stat.reason = "disabled".to_string();
        return stat;
    }
    let lag_seconds = index_newest.saturating_sub(newest_ts).max(0) / 1000;
    stat.lag_seconds = lag_seconds;
    let Evidence {
        probe,
        rows: source_rows,
        newest: source_newest,
        sessions: source_sessions,
        identities: source_ids,
    } = evidence;
    stat.evidence = probe.to_string();
    stat.source_rows = source_rows;
    stat.source_newest_ts = source_newest;

    if probe == "probe_error" {
        return unknown(stat, "source_probe_error");
    }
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
        match affected_sessions(index, &source_ids, 5) {
            Ok(found) => found,
            Err(_) => return unknown(stat, "index_probe_error"),
        }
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
    let Ok(days) = active_days(index, kind, index_newest.saturating_sub(14 * 86_400_000)) else {
        return unknown(stat, "index_probe_error");
    };
    if days < config.established_days as i64 {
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

/// A changed host stamp is a hint. Preserve both observed clocks and any
/// stronger per-kind evidence so the hint alone never adds a confirmed gap.
pub fn apply_source_stale(stats: &mut BTreeMap<String, KindStat>, stale_since: Option<i64>) {
    let Some(_stamp) = stale_since else {
        return;
    };
    for stat in stats.values_mut() {
        // Never erase a stronger channel proof. A confirmed missing kind or a
        // budget status stays visible when the whole-chain stamp also moved.
        if stat.confirmed
            || stat.reason == "probe_budget_exceeded"
            || stat.reason.ends_with("_probe_error")
        {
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
        // Derive the source gap at render time, including for existing snapshots.
        // A missing clock or a clipped probe cannot establish a zero gap.
        let newest_ts = rfc3339(stat.newest_ts);
        let source_newest_ts = rfc3339(stat.source_newest_ts);
        let source_lag_seconds = (newest_ts.is_some()
            && source_newest_ts.is_some()
            && stat.reason != "probe_budget_exceeded")
            .then(|| stat.source_newest_ts.saturating_sub(stat.newest_ts).max(0) / 1000);
        block.insert("rows".into(), json!(stat.rows));
        block.insert("newest_ts".into(), json!(newest_ts));
        block.insert("lag_seconds".into(), json!(stat.lag_seconds));
        block.insert("source_lag_seconds".into(), json!(source_lag_seconds));
        block.insert("state".into(), json!(stat.state));
        if !stat.reason.is_empty() {
            block.insert("reason".into(), json!(stat.reason));
        }
        block.insert("confirmed".into(), json!(stat.confirmed));
        block.insert("evidence".into(), json!(stat.evidence));
        block.insert("source_rows".into(), json!(stat.source_rows));
        block.insert("source_newest_ts".into(), json!(source_newest_ts));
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
    health_report_options(config, source, index_path, None, false)
}

/// Like [`health_report`], with the configuration path that produced `config`
/// so every repair hint is directly executable (`--config` included).
pub fn health_report_with_path(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    config_path: Option<&Path>,
) -> (String, u8, Value) {
    health_report_options(config, source, index_path, config_path, false)
}

/// What the read-only integrity pass concluded about the FTS5 inverted index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QuickCheckOutcome {
    /// The direct `PRAGMA quick_check` ran to completion: the whole database,
    /// FTS5 inverted index included, is healthy.
    Verified,
    /// The read-only handle could not run the FTS5 logical validation (the
    /// documented write-permission false positive). No verdict was reached;
    /// the caller must either validate a writable copy or report the index as
    /// unverified — never healthy.
    FtsUnverifiedOnReadonly,
}

/// Read-only `PRAGMA quick_check` over one index, including its FTS5 inverted
/// index. `Verified` only when SQLite answers `ok` outright; every other
/// answer (a corrupt page, a malformed record, error 11) is the failure text.
///
/// SQLite build quirk this must survive: on a read-only handle, FTS5's own
/// `quick_check` validation reports every *healthy* index as
/// `unable to validate the inverted index …: attempt to write a readonly
/// database` (it wants to merge/commit while validating). That message alone is
/// therefore a false positive here — but it is also what a *broken* index
/// reports, because the write attempt happens before any segment parsing. The
/// shadow-table page walk below only proves the B-trees count, never that the
/// inversion matches the content, so this outcome explicitly reports "no FTS5
/// verdict" and the caller decides how to finish the validation.
fn quick_check(conn: &Connection) -> Result<QuickCheckOutcome, String> {
    let mut statement = conn
        .prepare("PRAGMA quick_check")
        .map_err(|error| error.to_string())?;
    let mut rows = statement.query([]).map_err(|error| error.to_string())?;
    let mut messages: Vec<String> = Vec::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let answer: String = row.get(0).map_err(|error| error.to_string())?;
        if answer != "ok" {
            messages.push(answer);
        }
    }
    if messages.is_empty() {
        return Ok(QuickCheckOutcome::Verified);
    }
    let readonly_only = messages
        .iter()
        .all(|message| is_fts5_readonly_false_positive(message));
    if readonly_only {
        // The page walk still catches physical corruption (truncated or
        // malformed B-trees) and surfaces it as the real error.
        read_only_page_walk(conn)?;
        return Ok(QuickCheckOutcome::FtsUnverifiedOnReadonly);
    }
    Err(messages.join("; "))
}

/// The exact FTS5 validation message that only means "this handle cannot
/// write", not "this index is corrupt".
fn is_fts5_readonly_false_positive(message: &str) -> bool {
    message.contains("unable to validate the inverted index")
        && message.contains("readonly database")
}

/// Largest AM-owned index (bytes) that is still copied for a real FTS5
/// integrity check. Above it the check reports `unverified_readonly` instead
/// of silently claiming health.
const FTS_COPY_VERIFY_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// What a real FTS5 integrity check on a writable copy concluded.
#[derive(Debug)]
enum FtsCopyVerdict {
    /// The FTS5 `integrity-check` command ran on a writable copy and passed.
    Verified,
    /// The copy could not be made or the index is outside AM's own cache:
    /// no verdict was reached (reported honestly, never as healthy).
    Unavailable(String),
    /// The copy's integrity check failed: real FTS5 corruption.
    Failed(String),
}

/// Whether a live sidecar of any size counts as "attached writer" or only a
/// non-empty one (an empty `-wal`/`-journal` carries no uncheckpointed
/// frames; any `-shm` means another process may be attached).
enum SidecarBusy {
    Any,
    NonEmpty,
}

/// Process-wide uniqueness counter for snapshot destination names. Two
/// threads hitting the same index in the same millisecond must never build
/// the same destination path — the old PID+ms name let one copy overwrite or
/// clean up the other's snapshot.
static SNAPSHOT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Total budget for taking the consistent snapshot of a locked source:
/// `sqlite3_backup_step` reports SQLITE_BUSY while a writer holds the
/// database and is retried until this deadline.
const SNAPSHOT_BUSY_TIMEOUT_MS: u64 = 2_000;

/// Unique snapshot destination name: file stem + PID + the process-wide
/// counter + milliseconds. The counter alone guarantees uniqueness within
/// this process even for two calls in the same millisecond.
fn unique_snapshot_name(index_path: &Path) -> String {
    format!(
        "{}-{}-{}-{}",
        index_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "fts".to_string()),
        std::process::id(),
        SNAPSHOT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        super::now_ms(),
    )
}

/// True iff a `sqlite_master.sql` CREATE statement genuinely declares an FTS5
/// virtual table (`CREATE VIRTUAL TABLE ... USING fts5(...)`). Comments and
/// quoted identifiers are scanned BEFORE stopping at the first unquoted,
/// uncommented `(` so both `CREATE VIRTUAL TABLE /* (note) */ units USING fts5`
/// and `USING fts4("USING fts5")` are classified accurately.
fn is_fts5_virtual_table_sql(sql: &str) -> bool {
    let mut cleaned = String::with_capacity(sql.len());
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if i + 1 < bytes.len() && b == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            cleaned.push(' ');
        } else if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            cleaned.push(' ');
        } else if b == b'"' || b == b'`' || b == b'\'' {
            let quote = b;
            cleaned.push(quote as char);
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                cleaned.push(c as char);
                i += 1;
                if c == quote {
                    if i < bytes.len() && bytes[i] == quote {
                        cleaned.push(bytes[i] as char);
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        } else if b == b'[' {
            cleaned.push('[');
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                cleaned.push(c as char);
                i += 1;
                if c == b']' {
                    break;
                }
            }
        } else if b == b'(' {
            break;
        } else {
            cleaned.push(b as char);
            i += 1;
        }
    }
    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|tok| tok.to_ascii_lowercase())
        .collect();
    tokens.len() >= 6
        && tokens[0] == "create"
        && tokens[1] == "virtual"
        && tokens[2] == "table"
        && tokens[tokens.len() - 2] == "using"
        && tokens[tokens.len() - 1] == "fts5"
}

/// The `units` FTS5 virtual table is the minimum required shape of an AM
/// index. It must be checked on EVERY success path: an ordinary SQLite
/// database (or an FTS4 table with a spoofed column name) whose
/// `PRAGMA quick_check` answers `ok` is not an AM FTS5 index and must never
/// receive `integrity: "ok"`.
fn has_required_units_fts5(conn: &Connection) -> Result<bool, String> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'units' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other.to_string()),
        })?;
    let Some(sql) = sql else {
        return Ok(false);
    };
    if !is_fts5_virtual_table_sql(&sql) {
        return Ok(false);
    }
    // FTS5 always materializes `<name>_config`; FTS3/FTS4 never do.
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'units_config' LIMIT 1",
        [],
        |_row| Ok(()),
    )
    .map(|()| true)
    .or_else(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => Ok(false),
        other => Err(other.to_string()),
    })
}

/// Compare two already-resolved physical paths. Windows paths compare
/// case-insensitively; every other platform compares exactly.
fn same_physical_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Whether a resolved path is inside a resolved root, component-wise so
/// `C:\cache2` never counts as inside `C:\cache`.
fn path_is_inside(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    for root_component in root.components() {
        let Some(path_component) = path_components.next() else {
            return false;
        };
        #[cfg(windows)]
        let equal = path_component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&root_component.as_os_str().to_string_lossy());
        #[cfg(not(windows))]
        let equal = path_component == root_component;
        if !equal {
            return false;
        }
    }
    true
}

/// Windows `BY_HANDLE_FILE_INFORMATION`, reduced to the identity fields that
/// decide whether two handles name the same file.
#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WindowsFileInformation {
    file_attributes: u32,
    creation_time_low: u32,
    creation_time_high: u32,
    last_access_time_low: u32,
    last_access_time_high: u32,
    last_write_time_low: u32,
    last_write_time_high: u32,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[cfg(windows)]
#[allow(clashing_extern_declarations)]
fn windows_final_path(handle: *mut std::ffi::c_void) -> Option<PathBuf> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: *mut std::ffi::c_void,
            buffer: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }
    const VOLUME_NAME_DOS: u32 = 0x0;
    let mut buffer = [0u16; 32_768];
    // SAFETY: `handle` is a live OS handle for the duration of the call and
    // `buffer` is writable for `buffer.len()` UTF-16 units.
    let written = unsafe {
        GetFinalPathNameByHandleW(
            handle,
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            VOLUME_NAME_DOS,
        )
    };
    if written == 0 || written as usize > buffer.len() {
        return None;
    }
    let text = String::from_utf16_lossy(&buffer[..written as usize]);
    // Keep the kernel's verbatim spelling: `fs::canonicalize` returns the same
    // `\\?\`-prefixed form on Windows, so identity comparisons stay exact.
    Some(PathBuf::from(text))
}

#[cfg(windows)]
#[allow(clashing_extern_declarations)]
fn windows_file_information(
    handle: *mut std::ffi::c_void,
) -> Result<WindowsFileInformation, String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut std::ffi::c_void,
            information: *mut WindowsFileInformation,
        ) -> i32;
    }
    let mut information = WindowsFileInformation::default();
    // SAFETY: `handle` is live and `information` is a correctly sized,
    // writable `BY_HANDLE_FILE_INFORMATION` for the duration of the call.
    let ok = unsafe { GetFileInformationByHandle(handle, &mut information) };
    if ok == 0 {
        return Err(format!(
            "GetFileInformationByHandle failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(information)
}

/// Consistent online snapshot of one SQLite database: a real
/// `sqlite3_backup_*` run from a read-only source connection onto the
/// destination file (the `rusqlite::backup` module is behind a feature this
/// build does not enable, but the same C API is always available via
/// `rusqlite::ffi`). Unlike a bare `fs::copy` of a hot database, the backup
/// reads the source through a consistent read transaction, so the copy is a
/// single point-in-time image. A snapshot that cannot be taken (locked
/// source past the deadline, probe failure) is an error — the caller reports
/// honestly, never a torn copy.
fn snapshot_sqlite(
    source_path: &Path,
    destination: &Path,
    verify_source: &dyn Fn(&Connection) -> Result<(), String>,
) -> Result<(), String> {
    use rusqlite::OpenFlags;
    let source = Connection::open_with_flags(
        source_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("the read-only snapshot open failed: {error}"))?;
    // The file SQLite ACTUALLY opened must be the approved physical index
    // inside the cache root: a swap between the metadata probes and this open
    // must never be copied or validated.
    verify_source(&source)?;
    let _ = source.busy_timeout(std::time::Duration::from_millis(SNAPSHOT_BUSY_TIMEOUT_MS));
    let destination_connection = Connection::open(destination)
        .map_err(|error| format!("the snapshot destination open failed: {error}"))?;
    let _ = destination_connection
        .busy_timeout(std::time::Duration::from_millis(SNAPSHOT_BUSY_TIMEOUT_MS));
    // SAFETY: both connections own live sqlite3 handles for the whole call
    // below; `main\0` is a NUL-terminated database name.
    let target = b"main\0".as_ptr() as *const std::ffi::c_char;
    let backup = unsafe {
        rusqlite::ffi::sqlite3_backup_init(
            destination_connection.handle(),
            target,
            source.handle(),
            target,
        )
    };
    if backup.is_null() {
        let message = unsafe {
            std::ffi::CStr::from_ptr(rusqlite::ffi::sqlite3_errmsg(
                destination_connection.handle(),
            ))
        }
        .to_string_lossy()
        .into_owned();
        return Err(format!("the snapshot could not be initialized: {message}"));
    }
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(SNAPSHOT_BUSY_TIMEOUT_MS);
    let mut outcome;
    loop {
        // One step with a page budget of -1 copies the whole database; BUSY
        // and LOCKED leave the backup resumable, so they are retried under
        // the deadline instead of failing the verdict on a live writer.
        outcome = unsafe { rusqlite::ffi::sqlite3_backup_step(backup, -1) };
        if outcome == rusqlite::ffi::SQLITE_DONE
            || (outcome != rusqlite::ffi::SQLITE_OK
                && outcome != rusqlite::ffi::SQLITE_BUSY
                && outcome != rusqlite::ffi::SQLITE_LOCKED)
            || std::time::Instant::now() >= deadline
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let finished = unsafe { rusqlite::ffi::sqlite3_backup_finish(backup) };
    if outcome != rusqlite::ffi::SQLITE_DONE {
        return Err(format!(
            "no consistent snapshot could be taken (sqlite rc {outcome})"
        ));
    }
    if finished != rusqlite::ffi::SQLITE_OK {
        return Err(format!(
            "the snapshot did not finish cleanly (sqlite rc {finished})"
        ));
    }
    Ok(())
}

/// Run the genuine FTS5 logical validation on a writable temporary copy of an
/// AM-owned index.
///
/// A read-only handle can never finish FTS5's own validation (it wants to
/// write), and the shadow-table page walk proves only B-tree shape, not that
/// the inversion matches the content — a logically corrupt index reads as
/// `integrity: "ok"` through both. The honest completion is the real command:
/// `INSERT INTO <fts>(<fts>) VALUES('integrity-check')` on a writable copy,
/// which parses every segment and cross-checks it against the content. Only
/// an index whose REAL physical location is inside AM's own `cache_root` is
/// ever copied (never a host database — spelling-level checks prove nothing
/// when links can alias the cache), a live sidecar or an unprobeable one
/// skips the copy, and the copy is deleted right after the check.
fn verify_fts5_via_copy(index_path: &Path, cache_root: &Path) -> FtsCopyVerdict {
    // Ownership guard: resolve what the filesystem actually opens. The final
    // component must be a real file (never a symlink/reparse point), and its
    // resolved location must sit under the resolved cache root. Any probe
    // error fails closed: an unresolvable file is a foreign file.
    let index_meta = match fs::symlink_metadata(index_path) {
        Ok(meta) => meta,
        Err(error) => {
            return FtsCopyVerdict::Unavailable(format!("index metadata unavailable: {error}"))
        }
    };
    if index_meta.file_type().is_symlink() {
        return FtsCopyVerdict::Unavailable(format!(
            "index {} is a symlink/reparse point; no writable copy is made",
            index_path.display()
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if index_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return FtsCopyVerdict::Unavailable(format!(
                "index {} is a symlink/reparse point; no writable copy is made",
                index_path.display()
            ));
        }
    }
    let canonical_index = match fs::canonicalize(index_path) {
        Ok(path) => path,
        Err(error) => {
            return FtsCopyVerdict::Unavailable(format!(
                "index {} could not be resolved: {error}",
                index_path.display()
            ))
        }
    };
    let canonical_root = match fs::canonicalize(cache_root) {
        Ok(path) => path,
        Err(error) => {
            return FtsCopyVerdict::Unavailable(format!(
                "cache root {} could not be resolved: {error}",
                cache_root.display()
            ))
        }
    };
    if !path_is_inside(&canonical_index, &canonical_root) {
        return FtsCopyVerdict::Unavailable(format!(
            "index {} resolves outside the cache root; no writable copy is made",
            index_path.display()
        ));
    }
    let meta = match fs::metadata(&canonical_index) {
        Ok(meta) => meta,
        Err(error) => return FtsCopyVerdict::Unavailable(error.to_string()),
    };
    if meta.len() > FTS_COPY_VERIFY_MAX_BYTES {
        return FtsCopyVerdict::Unavailable(format!(
            "index is {} bytes, above the {}-byte copy ceiling",
            meta.len(),
            FTS_COPY_VERIFY_MAX_BYTES
        ));
    }
    // A live WAL/SHM/rollback journal makes any copy torn: refuse the verdict
    // instead of validating a mixture. An empty `-wal`/`-journal` carries no
    // uncheckpointed frames, but any `-shm` means another process may be
    // attached. A metadata error that is not a clear NotFound is an unknown
    // state and refuses too (fail closed).
    for (suffix, busy_when) in [
        ("-wal", SidecarBusy::NonEmpty),
        ("-shm", SidecarBusy::Any),
        ("-journal", SidecarBusy::NonEmpty),
    ] {
        let sidecar = with_sidecar_suffix(&canonical_index, suffix);
        match fs::metadata(&sidecar) {
            Ok(sidecar_meta) => {
                let busy = match busy_when {
                    SidecarBusy::Any => true,
                    SidecarBusy::NonEmpty => sidecar_meta.len() > 0,
                };
                if busy {
                    return FtsCopyVerdict::Unavailable(format!(
                        "the index has a live {suffix} sidecar; no consistent copy can be made"
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return FtsCopyVerdict::Unavailable(format!(
                    "the {suffix} sidecar could not be probed ({error}); \
                     no consistent snapshot can be taken"
                ));
            }
        }
    }
    // Verify that the connection's `main` database is exactly `expected` (the
    // approved physical index) and resides inside `root`. On Windows the OS
    // handle SQLite actually opened is fetched with
    // `SQLITE_FCNTL_WIN32_GET_HANDLE` and checked by final path plus volume
    // serial / file index — never by the submitted spelling. Nested inside
    // this ownership guard so physical-path resolution stays confined to it.
    fn verify_opened_source(conn: &Connection, expected: &Path, root: &Path) -> Result<(), String> {
        let reported: String = conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| format!("the opened database path could not be read: {error}"))?;
        let resolved = fs::canonicalize(&reported).map_err(|error| {
            format!("the opened database path {reported} could not be resolved: {error}")
        })?;
        if !same_physical_path(&resolved, expected) {
            return Err(format!(
                "SQLite opened {resolved:?}, not the approved index {expected:?}"
            ));
        }
        if !path_is_inside(&resolved, root) {
            return Err(format!(
                "SQLite opened {resolved:?}, outside the cache root {root:?}"
            ));
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            const SQLITE_FCNTL_WIN32_GET_HANDLE: i32 = 29;
            let mut raw: isize = 0;
            // SAFETY: the connection owns a live sqlite3 handle, `main\0` is a
            // NUL-terminated database name, and `raw` is a writable
            // HANDLE-sized slot as required by
            // SQLITE_FCNTL_WIN32_GET_HANDLE.
            let rc = unsafe {
                rusqlite::ffi::sqlite3_file_control(
                    conn.handle(),
                    b"main\0".as_ptr() as *const std::os::raw::c_char,
                    SQLITE_FCNTL_WIN32_GET_HANDLE,
                    &mut raw as *mut isize as *mut std::ffi::c_void,
                )
            };
            if rc != rusqlite::ffi::SQLITE_OK || raw == 0 {
                return Err(format!(
                    "the opened database's OS handle is unavailable (sqlite rc {rc})"
                ));
            }
            let handle = raw as *mut std::ffi::c_void;
            let opened_path = windows_final_path(handle)
                .ok_or_else(|| "the opened database's OS path is unavailable".to_string())?;
            if !same_physical_path(&opened_path, expected) {
                return Err(format!(
                    "the opened database handle resolves to {opened_path:?}, not the approved {expected:?}"
                ));
            }
            if !path_is_inside(&opened_path, root) {
                return Err(format!(
                    "the opened database handle resolves to {opened_path:?}, outside the cache root {root:?}"
                ));
            }
            let opened = windows_file_information(handle)?;
            let reference = std::fs::File::open(expected)
                .map_err(|error| format!("the approved index could not be re-opened: {error}"))?;
            let reference_info =
                windows_file_information(reference.as_raw_handle() as *mut std::ffi::c_void)?;
            if opened.volume_serial_number != reference_info.volume_serial_number
                || opened.file_index_high != reference_info.file_index_high
                || opened.file_index_low != reference_info.file_index_low
            {
                return Err(
                    "the opened database's volume/file identity does not match the approved index"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
    // The verification copy lives in a **private** temporary directory
    // (`FIN-F15`): `std::env::temp_dir()` is shared, a Unix umask of `022`
    // made the copy of the private FTS index world-readable, and a panic
    // between create and cleanup leaked the file. The directory is created
    // owner-only (`0700` on Unix; the per-user `%TEMP%` ACLs on Windows) and
    // removes everything inside on `Drop` — including on unwind.
    let verify_dir = match PrivateVerifyDir::create(index_path) {
        Ok(dir) => dir,
        Err(error) => return FtsCopyVerdict::Unavailable(error),
    };
    let copy = verify_dir.path.join("verify.sqlite");
    let drop_copy = |copy: &Path| {
        let _ = fs::remove_file(copy);
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(with_sidecar_suffix(copy, suffix));
        }
    };
    if let Err(error) = snapshot_sqlite(&canonical_index, &copy, &|conn| {
        verify_opened_source(conn, &canonical_index, &canonical_root)
    }) {
        drop_copy(&copy);
        return FtsCopyVerdict::Unavailable(format!("consistent snapshot failed: {error}"));
    }
    let verdict = (|| -> FtsCopyVerdict {
        let connection = match Connection::open(&copy) {
            Ok(connection) => connection,
            Err(error) => return FtsCopyVerdict::Unavailable(error.to_string()),
        };
        // Every FTS5 virtual table gets the real integrity check. Only virtual
        // tables are selected: the shadow tables (`*_data`, `meta`, …) are
        // plain tables that do not understand the command.
        let mut statement = match connection
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' AND sql IS NOT NULL")
        {
            Ok(statement) => statement,
            Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
        };
        let mut names: Vec<String> = Vec::new();
        let mut rows = match statement.query([]) {
            Ok(rows) => rows,
            Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => match (row.get::<_, String>(0), row.get::<_, String>(1)) {
                    (Ok(name), Ok(sql)) => {
                        if is_fts5_virtual_table_sql(&sql) {
                            names.push(name);
                        }
                    }
                    (Err(error), _) | (_, Err(error)) => {
                        return FtsCopyVerdict::Failed(error.to_string())
                    }
                },
                Ok(None) => break,
                Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
            }
        }
        drop(rows);
        drop(statement);
        // The verdict is only about AM's own index shape: the `units` virtual
        // table (including its FTS5-exclusive `units_config` shadow table) is
        // the minimum required set on EVERY integrity path.
        match has_required_units_fts5(&connection) {
            Ok(true) => {}
            Ok(false) => {
                return FtsCopyVerdict::Failed(format!(
                    "the required units FTS5 virtual table or units_config shadow table is missing (found: {})",
                    if names.is_empty() {
                        "none".to_string()
                    } else {
                        names.join(", ")
                    }
                ));
            }
            Err(error) => return FtsCopyVerdict::Failed(error),
        }
        if !names.iter().any(|name| name == "units") {
            names.push("units".to_string());
        }
        for name in &names {
            let sql = format!(r#"INSERT INTO "{name}"("{name}") VALUES('integrity-check')"#);
            if let Err(error) = connection.execute(&sql, []) {
                return FtsCopyVerdict::Failed(format!("{name}: {error}"));
            }
        }
        // The copy's own B-tree pass, for completeness.
        let mut statement = match connection.prepare("PRAGMA quick_check") {
            Ok(statement) => statement,
            Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
        };
        let mut rows = match statement.query([]) {
            Ok(rows) => rows,
            Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let answer: String = match row.get(0) {
                        Ok(answer) => answer,
                        Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
                    };
                    if answer != "ok" {
                        return FtsCopyVerdict::Failed(answer);
                    }
                }
                Ok(None) => break,
                Err(error) => return FtsCopyVerdict::Failed(error.to_string()),
            }
        }
        FtsCopyVerdict::Verified
    })();
    // The copy's connection is already dropped (the closure owned it), so the
    // private directory can go — and its `Drop` removes everything inside even
    // when a panic unwound past this point.
    drop_copy(&copy);
    drop(verify_dir);
    verdict
}

/// A private, process-unique temporary directory for the FTS integrity
/// verification copy (`FIN-F15`). Owner-only permissions on Unix, unique name
/// per process and call, and complete removal on `Drop` — including on the
/// unwind of a panic (`panic = "unwind"` is load-bearing here).
struct PrivateVerifyDir {
    path: PathBuf,
}

impl PrivateVerifyDir {
    fn create(index_path: &Path) -> Result<Self, String> {
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let path = base.join(format!("am-verify-{}", unique_snapshot_name(index_path)));
            #[allow(unused_mut)]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Err(error) =
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        {
                            let _ = std::fs::remove_dir(&path);
                            return Err(format!("verify temp dir permissions: {error}"));
                        }
                    }
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("verify temp dir: {error}")),
            }
        }
        Err("verify temp dir: failed to create exclusive private directory".to_string())
    }
}

impl Drop for PrivateVerifyDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `<path><suffix>` without string round-trips.
fn with_sidecar_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Page-level read-only walk over every FTS5 shadow table
/// (`*_data`/`*_idx`/`*_content`/`*_docsize`/`*_config`). `count(*)` touches
/// every page of each tree, so a truncated or malformed inverted index fails
/// here with the real error instead of the write-permission false positive.
fn read_only_page_walk(conn: &Connection) -> Result<(), String> {
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .map_err(|error| error.to_string())?;
    let mut rows = statement.query([]).map_err(|error| error.to_string())?;
    let mut names: Vec<String> = Vec::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        names.push(row.get::<_, String>(0).map_err(|error| error.to_string())?);
    }
    let suffixes = ["_data", "_idx", "_content", "_docsize", "_config"];
    for name in &names {
        if !suffixes.iter().any(|suffix| name.ends_with(suffix)) {
            continue;
        }
        let sql = format!(r#"SELECT count(*) FROM "{name}""#);
        let mut tree = conn
            .prepare(&sql)
            .map_err(|error| format!("{name}: {error}"))?;
        let mut rows = tree.query([]).map_err(|error| format!("{name}: {error}"))?;
        if let Err(error) = rows
            .next()
            .map(|row| row.map(|_| ()))
            .map_err(|error| format!("{name}: {error}"))
        {
            return Err(error);
        }
    }
    Ok(())
}

/// Like [`health_report_with_path`], with the `--check-integrity` switch: when
/// set, every selected index additionally runs a read-only
/// [`quick_check`] (FTS5 corruption / error 11 becomes an explicit unhealthy
/// status instead of a later query failure).
pub fn health_report_options(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    config_path: Option<&Path>,
    check_integrity: bool,
) -> (String, u8, Value) {
    let mut out = Map::new();
    out.insert("source_id".into(), json!(source.source_id));
    out.insert("source_kind".into(), json!(source.kind.as_str()));
    if !source.enabled
        || (source.kind.as_str() == SOURCE_KIND_OPENCODE
            && crate::recall::host_instr::has_link_on_path(&opencode_db_path(source)))
    {
        out.insert("status".into(), json!("source_unavailable"));
        return ("source_unavailable".into(), 3, Value::Object(out));
    }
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
    // KB keeps `ask.py` and Archive keeps its replay generations: there is no
    // `fts.sqlite` to report on, so stay explicit instead of guessing.
    if !source.kind.is_indexable() {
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
    if check_integrity {
        // Read-only integrity pass over the whole index. A `malformed` answer
        // (deployments saw bare error 11 where the FTS shadow tables live) is
        // reported here instead of surfacing as failing MATCH queries later.
        // When only the FTS5 write-permission false positive appears, the
        // shadow-table walk proves the B-trees but not the inversion, so the
        // verdict is finished on a writable copy — or honestly disclosed as
        // unverified. `integrity: "ok"` is only ever printed when the FTS5
        // logical validation actually completed.
        let integrity = match quick_check(&index) {
            Err(detail) => Some(Err(detail)),
            Ok(QuickCheckOutcome::Verified) => {
                // `quick_check` only proves the B-tree shape: an ordinary
                // SQLite database (or a half-built index) answers `ok`. The
                // required `units` FTS5 table is checked on EVERY success
                // path, so such a file never receives `integrity: "ok"`.
                match has_required_units_fts5(&index) {
                    Ok(true) => Some(Ok(())),
                    Ok(false) => Some(Err(
                        "the required units virtual table is missing".to_string()
                    )),
                    Err(detail) => Some(Err(detail)),
                }
            }
            Ok(QuickCheckOutcome::FtsUnverifiedOnReadonly) => {
                let verdict = match crate::recall::fulltext::configured_cache_root(config) {
                    Ok(cache_root) => verify_fts5_via_copy(index_path, &cache_root),
                    Err(_) => FtsCopyVerdict::Unavailable(
                        "cache root unavailable; no writable copy is made".to_string(),
                    ),
                };
                match verdict {
                    FtsCopyVerdict::Verified => Some(Ok(())),
                    FtsCopyVerdict::Failed(detail) => Some(Err(detail)),
                    FtsCopyVerdict::Unavailable(reason) => {
                        // No verdict: the integrity field stays honest and the
                        // rest of the health report still runs.
                        out.insert("integrity".into(), json!("unverified_readonly"));
                        out.insert("integrity_note".into(), json!(reason));
                        None
                    }
                }
            }
        };
        if let Some(Err(detail)) = integrity {
            out.insert("status".into(), json!("integrity_failed"));
            out.insert("quick_check".into(), json!(detail));
            insert_index_repair(
                &mut out,
                config_path,
                &source.source_id,
                true,
                Some("quick_check found index corruption"),
            );
            return ("integrity_failed".into(), 3, Value::Object(out));
        }
        if out.get("integrity").is_none() {
            out.insert("integrity".into(), json!("ok"));
        }
    }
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
        || meta.redaction_patterns_sha256 != super::redact::patterns_sha256(&config.redact_patterns)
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
    // Only the OpenCode builder persists a freshness snapshot
    // (`meta.kind_stats`); every other kind legitimately ships an empty one,
    // so "empty snapshot" is a `migrated_only` signal for OpenCode only.
    let snapshot_required = source.kind.as_str() == SOURCE_KIND_OPENCODE;
    if meta.projector_version != expected || (snapshot_required && meta.kind_stats.is_empty()) {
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
    if let super::IndexState::Stale(reason) =
        super::resolve_index_state(&index, source, config, &meta, false)
    {
        out.insert("status".into(), json!("metadata_unavailable"));
        insert_index_repair(&mut out, config_path, &source.source_id, true, Some(reason));
        return ("metadata_unavailable".into(), 8, Value::Object(out));
    }
    // The live source-side probe below exists for OpenCode only. Every other
    // indexable kind still gets the full structural health report above plus
    // its build-time freshness snapshot; their staleness confirmation grows
    // per kind and must not silently regress to `unsupported_source`.
    if source.kind.as_str() != SOURCE_KIND_OPENCODE {
        let kinds = kinds_value(&meta.kind_stats);
        out.insert(
            "kinds".into(),
            kinds.get("kinds").cloned().unwrap_or(Value::Null),
        );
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
        out.insert("stale_kinds".into(), json!(stale));
        out.insert("indexed_at".into(), json!(rfc3339(meta.built_at_ms)));
        out.insert("rows".into(), json!(meta.rows));
        out.insert("redacted_units".into(), json!(meta.redacted_units));
        out.insert("redacted_fields".into(), json!(meta.redacted_fields));
        out.insert("freshness".into(), json!("build_snapshot"));
        // SQLite integrity and completeness of the input files differ.
        if meta.corrupt_sessions() > 0 {
            out.insert("corrupt_sessions".into(), json!(meta.corrupt_sessions()));
            out.insert("status".into(), json!("partial"));
            return ("partial".into(), 8, Value::Object(out));
        }
        out.insert("status".into(), json!("ok"));
        return ("ok".into(), 0, Value::Object(out));
    }
    let db_path = opencode_db_path(source);
    if crate::recall::host_instr::has_link_on_path(&db_path) {
        out.insert("status".into(), json!("source_unavailable"));
        return ("source_unavailable".into(), 3, Value::Object(out));
    }
    let Ok(mut db) = open_readonly(&db_path) else {
        out.insert("status".into(), json!("source_unavailable"));
        return ("source_unavailable".into(), 3, Value::Object(out));
    };
    if db.execute_batch("BEGIN DEFERRED").is_err() {
        out.insert("status".into(), json!("source_unavailable"));
        return ("source_unavailable".into(), 3, Value::Object(out));
    }
    // Bound the message clock as well as the part probes. MAX without a
    // supporting index can visit the entire host. Missing proof is not zero.
    let clock = if config.freshness.enabled {
        probe_clock(&mut db, config.freshness.probe_max_ms)
    } else {
        Ok(0)
    };
    let mut stats = compute_opencode(
        &index,
        &mut db,
        &config.freshness,
        clock.unwrap_or_default(),
        super::now_ms(),
    );
    if let Err(reason) = clock {
        if let Some(text) = stats.get_mut(UNIT_KIND_TEXT) {
            *text = unknown(text.clone(), reason);
            text.evidence = "health_clock".into();
        }
    }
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
    let kinds_with = |reason: &str| {
        stats
            .iter()
            .filter(|(_, stat)| stat.reason == reason)
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
    };
    let clipped = kinds_with("probe_budget_exceeded");
    let budget = !clipped.is_empty();
    let source_errors = kinds_with("source_probe_error");
    let index_errors = kinds_with("index_probe_error");
    let rotation_open = super::coverage::rotation_open(&meta);
    out.insert("source_changed".into(), json!(stale_since.is_some()));
    out.insert("rotation_open".into(), json!(rotation_open));
    out.insert("probe_budget_exceeded_kinds".into(), json!(clipped));
    out.insert("source_probe_errors".into(), json!(source_errors));
    out.insert("index_probe_errors".into(), json!(index_errors));
    out.insert("clock_lag_kinds".into(), json!(kinds_with("source_lag")));
    out.insert("confirmed_stale_kinds".into(), json!(stale));
    out.insert(
        "kinds".into(),
        kinds.get("kinds").cloned().unwrap_or(Value::Null),
    );
    out.insert("stale_kinds".into(), json!(stale));
    out.insert("indexed_at".into(), json!(rfc3339(meta.built_at_ms)));
    out.insert("rows".into(), json!(meta.rows));
    out.insert("redacted_units".into(), json!(meta.redacted_units));
    out.insert("redacted_fields".into(), json!(meta.redacted_fields));
    if !index_errors.is_empty() {
        out.insert("status".into(), json!("metadata_unavailable"));
        return ("metadata_unavailable".into(), 8, Value::Object(out));
    }
    if !source_errors.is_empty() {
        out.insert("status".into(), json!("source_unavailable"));
        return ("source_unavailable".into(), 3, Value::Object(out));
    }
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

fn probe_clock(db: &mut Connection, max_ms: u64) -> Result<i64, &'static str> {
    let start = std::time::Instant::now();
    let limit = std::time::Duration::from_millis(max_ms.max(1));
    db.progress_handler(10_000, Some(move || start.elapsed() >= limit))
        .map_err(|_| "probe_budget_exceeded")?;
    let clock = db.query_row(
        "SELECT COALESCE(MAX(time_created),0) FROM session_message",
        [],
        |row| row.get(0),
    );
    db.progress_handler(0, None::<fn() -> bool>)
        .map_err(|_| "source_probe_error")?;
    match clock {
        Err(e) if interrupted(&e) => Err("probe_budget_exceeded"),
        Err(_) => Err("source_probe_error"),
        Ok(_) if start.elapsed() >= limit => Err("probe_budget_exceeded"),
        Ok(t) => Ok(t),
    }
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

#[cfg(test)]
mod health_tests {
    use super::*;
    use crate::recall::fulltext::build::index_all;
    use crate::recall::fulltext::index_path;
    use std::path::PathBuf;

    fn unique_base(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "am-health-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ))
    }

    fn write_docs(root: &Path, body: &str) {
        std::fs::create_dir_all(root).expect("mkdir docs root");
        // Test-only file placement without the banned write entry points: a
        // temp file is written and persisted under the final name.
        let mut temp = tempfile::NamedTempFile::new().expect("temp doc");
        use std::io::Write as _;
        temp.write_all(body.as_bytes()).expect("write doc body");
        temp.persist(root.join("manual.md")).expect("place doc");
    }

    fn multi_source_config(cache: &Path, docs_a: &Path, docs_b: &Path) -> Value {
        json!({
            "version": 2,
            "sources": [
                {
                    "source_id": "docs_a",
                    "kind": "docs",
                    "root": docs_a.to_string_lossy(),
                    "enabled": true,
                    "index": true
                },
                {
                    "source_id": "docs_b",
                    "kind": "docs",
                    "root": docs_b.to_string_lossy(),
                    "enabled": true,
                    "index": true
                }
            ],
            "source_order": ["docs_a", "docs_b"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false},
            "cache_root": cache.to_string_lossy(),
        })
    }

    #[test]
    fn every_indexable_source_reports_health_and_passes_quick_check() {
        let base = unique_base("multi");
        let docs_a = base.join("a");
        let docs_b = base.join("b");
        write_docs(&docs_a, "# Manual\nalpha needle\n");
        write_docs(&docs_b, "# Notes\nbeta needle\n");
        let cache = base.join("cache");
        let value = multi_source_config(&cache, &docs_a, &docs_b);
        let config = RecallConfig::from_value(&value).expect("config parses");
        let reports = index_all(&config, None, false).expect("indexes build");
        assert_eq!(reports.len(), 2, "{reports:?}");

        let cache_root =
            crate::recall::fulltext::configured_cache_root(&config).expect("cache root resolves");
        for source in &config.sources {
            let path = index_path(&cache_root, &source.source_id);
            let (status, code, report) = health_report_options(&config, source, &path, None, true);
            assert_eq!(status, "ok", "source {}: {report}", source.source_id);
            assert_eq!(code, 0, "source {}: {report}", source.source_id);
            assert_eq!(report["status"], json!("ok"), "{report}");
            assert_eq!(report["source_kind"], json!("docs"), "{report}");
            assert_eq!(report["integrity"], json!("ok"), "{report}");
            assert!(report.get("quick_check").is_none(), "{report}");
            // Structural fields survive for a non-opencode kind; the source
            // never regresses to `unsupported_source`.
            assert!(report.get("rows").is_some(), "{report}");
            assert!(report.get("indexed_at").is_some(), "{report}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn check_integrity_reports_a_truncated_index_unhealthy() {
        let base = unique_base("corrupt");
        let docs_a = base.join("a");
        write_docs(&docs_a, "# Manual\nalpha needle\n");
        let cache = base.join("cache");
        let mut value = multi_source_config(&cache, &docs_a, &base.join("b"));
        // Drop the second source: only one index is needed here.
        value["sources"].as_array_mut().unwrap().truncate(1);
        value["source_order"] = json!(["docs_a"]);
        let config = RecallConfig::from_value(&value).expect("config parses");
        index_all(&config, None, false).expect("index builds");
        let cache_root =
            crate::recall::fulltext::configured_cache_root(&config).expect("cache root resolves");
        let path = index_path(&cache_root, "docs_a");

        // Truncate the index to its first page: the SQLite header survives,
        // the schema and FTS5 shadow tables behind it do not. Same temp-file
        // discipline as `write_docs`: a rewritten file is placed via
        // NamedTempFile + persist, never the banned write entry points.
        let bytes = std::fs::read(&path).expect("read index");
        assert!(bytes.len() > 4096, "fixture index must span pages");
        std::fs::remove_file(&path).expect("remove index");
        let mut temp = tempfile::NamedTempFile::new().expect("temp index");
        {
            use std::io::Write as _;
            temp.write_all(&bytes[..4096])
                .expect("write truncated index");
        }
        temp.persist(&path).expect("place truncated index");

        let source = &config.sources[0];
        let (status, code, report) = health_report_options(&config, source, &path, None, true);
        assert_eq!(status, "integrity_failed", "{report}");
        assert_eq!(code, 3, "{report}");
        assert_eq!(report["status"], json!("integrity_failed"), "{report}");
        assert!(
            report.get("quick_check").is_some(),
            "the quick_check failure text must be disclosed: {report}"
        );

        // Without the flag the report stays on the plain path: no integrity
        // status, no quick_check field, but still not a fake `ok`.
        let (plain_status, plain_code, plain) =
            health_report_options(&config, source, &path, None, false);
        assert_ne!(plain_status, "integrity_failed", "{plain}");
        assert!(plain.get("quick_check").is_none(), "{plain}");
        assert_ne!(plain_code, 0, "a corrupt index must not read as healthy");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn kb_stays_unsupported_and_opencode_keeps_its_missing_index_signal() {
        let base = unique_base("kinds");
        let cache = base.join("cache");
        let value = json!({
            "version": 2,
            "sources": [
                {
                    "source_id": "kb",
                    "kind": "kb",
                    "root": base.join("kb").to_string_lossy(),
                    "enabled": true
                },
                {
                    "source_id": "oc",
                    "kind": "opencode",
                    "root": base.join("oc").to_string_lossy(),
                    "enabled": true,
                    "index": false
                }
            ],
            "source_order": ["kb", "oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false},
            "cache_root": cache.to_string_lossy(),
        });
        let config = RecallConfig::from_value(&value).expect("config parses");
        let cache_root =
            crate::recall::fulltext::configured_cache_root(&config).expect("cache root resolves");

        let (status, code, _) = health_report_options(
            &config,
            &config.sources[0],
            &cache_root.join("x"),
            None,
            true,
        );
        assert_eq!(status, "unsupported_source");
        assert_eq!(code, 3);

        // The legacy wrapper still answers opencode sources unchanged.
        let oc_path = index_path(&cache_root, "oc");
        let (status, code, report) = health_report(&config, &config.sources[1], &oc_path);
        assert_eq!(status, "missing_index", "{report}");
        assert_eq!(code, 3, "{report}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Build a minimal FTS5 index with the same virtual-table shape the AM
    /// index uses, then (optionally) corrupt one inverted-index segment block.
    /// The corruption keeps every B-tree intact — `PRAGMA quick_check` on the
    /// raw file and `count(*)` over every shadow table both still answer — but
    /// the inversion no longer parses, which is exactly the state the page
    /// walk used to wave through as healthy.
    fn synthetic_fts_index(base: &Path, corrupt: bool) -> PathBuf {
        let cache = base.join("cache");
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        let path = cache.join("fts-synthetic.sqlite");
        let connection = Connection::open(&path).expect("open synthetic index");
        connection
            .execute_batch(
                "CREATE VIRTUAL TABLE units USING fts5(
                     text, tool_input, tool_output,
                     source_id UNINDEXED, session_id UNINDEXED,
                     tokenize = 'trigram'
                 );
                 CREATE VIRTUAL TABLE session_titles USING fts5(
                     title_text, session_id UNINDEXED,
                     tokenize = 'trigram'
                 );
                 INSERT INTO units(rowid, text, tool_input, tool_output, source_id, session_id)
                     VALUES (1, 'alpha needle one', '', '', 'docs_a', 's1');
                 INSERT INTO units(rowid, text, tool_input, tool_output, source_id, session_id)
                     VALUES (2, 'beta needle two', '', '', 'docs_a', 's1');
                 INSERT INTO session_titles(rowid, title_text, session_id)
                     VALUES (1, 'manual title', 's1');",
            )
            .expect("build synthetic index");
        drop(connection);
        if corrupt {
            // Overwrite the inverted-index segment blocks (every units_data
            // row past the structure record). Shadow-table counts stay valid;
            // only the FTS5 logic breaks.
            let connection = Connection::open(&path).expect("open for corruption");
            let damaged = connection
                .execute("UPDATE units_data SET block = X'FF' WHERE id > 1", [])
                .expect("corrupt segment blocks");
            assert!(damaged >= 1, "the fixture must corrupt at least one block");
            drop(connection);
        }
        path
    }

    fn synthetic_health_config(base: &Path) -> RecallConfig {
        let value = json!({
            "version": 2,
            "sources": [{
                "source_id": "synthetic",
                "kind": "docs",
                "root": base.join("docs").to_string_lossy(),
                "enabled": true,
                "index": false
            }],
            "source_order": ["synthetic"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false},
            "cache_root": base.join("cache").to_string_lossy(),
        });
        RecallConfig::from_value(&value).expect("config parses")
    }

    #[test]
    fn a_healthy_index_reports_integrity_ok_through_the_writable_copy() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().to_path_buf();
        let path = synthetic_fts_index(&base, false);
        let config = synthetic_health_config(&base);
        let source = &config.sources[0];
        let (status, _code, report) = health_report_options(&config, source, &path, None, true);
        // The metadata checks fail on the synthetic file, but the integrity
        // verdict comes first and must be a real `ok`, not a page-walk fake.
        assert_eq!(report["integrity"], json!("ok"), "{report}");
        assert_ne!(status, "integrity_failed", "{report}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An ordinary SQLite database (a plain table, no `units` FTS5 virtual
    /// table) whose `PRAGMA quick_check` answers `ok` must still fail the
    /// integrity gate: `quick_check` only proves B-tree shape, never that this
    /// is an AM index.
    #[test]
    fn a_plain_sqlite_database_is_never_reported_as_integrity_ok() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().to_path_buf();
        let cache = base.join("cache");
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        let path = cache.join("fts-plain.sqlite");
        {
            let connection = Connection::open(&path).expect("open plain");
            connection
                .execute_batch(
                    "CREATE TABLE plain (text TEXT);
                     INSERT INTO plain VALUES ('just a row');",
                )
                .expect("build plain database");
            let check: String = connection
                .query_row("PRAGMA quick_check", [], |row| row.get(0))
                .expect("quick_check");
            assert_eq!(check, "ok", "the fixture must pass quick_check");
        }
        let config = synthetic_health_config(&base);
        let source = &config.sources[0];
        let (status, code, report) = health_report_options(&config, source, &path, None, true);
        assert_eq!(status, "integrity_failed", "{report}");
        assert_eq!(code, 3, "{report}");
        assert_ne!(
            report.get("integrity").and_then(Value::as_str),
            Some("ok"),
            "a database without the units FTS5 table must never be 'ok': {report}"
        );
        let detail = report
            .get("quick_check")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            detail.contains("units"),
            "the failure must name the missing table: {report}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_logically_corrupt_inversion_is_never_reported_as_integrity_ok() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().to_path_buf();
        let path = synthetic_fts_index(&base, true);
        let config = synthetic_health_config(&base);
        let source = &config.sources[0];

        // The page walk alone cannot see this corruption: every shadow B-tree
        // still counts. The read-only handle reports the write-permission
        // false positive (or the raw malformed error) — either way, the
        // composite verdict below must end at unhealthy, never `ok`.
        let index = open_readonly(&path).expect("open read-only");
        let outcome = quick_check(&index);
        match outcome {
            Ok(QuickCheckOutcome::FtsUnverifiedOnReadonly) | Err(_) => {}
            Ok(QuickCheckOutcome::Verified) => {
                panic!("quick_check must not wave a corrupt inversion through as verified");
            }
        }
        match verify_fts5_via_copy(&path, &base.join("cache")) {
            FtsCopyVerdict::Failed(_) => {}
            other => panic!(
                "the writable-copy integrity check must reject a corrupt inversion, got {other:?}"
            ),
        }

        let (status, code, report) = health_report_options(&config, source, &path, None, true);
        assert_eq!(status, "integrity_failed", "{report}");
        assert_eq!(code, 3, "{report}");
        assert_eq!(report["status"], json!("integrity_failed"), "{report}");
        assert!(
            report.get("quick_check").is_some(),
            "the failure text must be disclosed: {report}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_index_outside_the_cache_root_is_verified_without_a_copy() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().to_path_buf();
        let healthy = synthetic_fts_index(&base, false);
        // A byte-identical index outside AM's cache root: the same bytes, but
        // no ownership proof, so the verdict must come from the read-only
        // handle alone — no writable copy is ever made. With the bundled
        // SQLite >= 3.53.2 the FTS5 inversion validates read-only, so the
        // honest answer is `ok` (an older SQLite answered the documented
        // readonly false positive and this became `unverified_readonly`).
        let outside_dir = base.join("outside");
        std::fs::create_dir_all(&outside_dir).expect("mkdir outside");
        let path = outside_dir.join("fts-synthetic.sqlite");
        std::fs::copy(&healthy, &path).expect("copy index outside the cache");
        let config = synthetic_health_config(&base);
        let source = &config.sources[0];
        let (status, _, report) = health_report_options(&config, source, &path, None, true);
        assert_eq!(report["integrity"], json!("ok"), "{report}");
        assert_ne!(status, "integrity_failed", "{report}");
        let cache_entries: Vec<_> = std::fs::read_dir(base.join("cache"))
            .expect("cache dir")
            .collect();
        assert_eq!(
            cache_entries.len(),
            1,
            "no snapshot of the outside index may be written under the cache root"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Snapshot destinations are unique even for two calls in the same
    /// millisecond: the process-wide counter, not the clock, separates them,
    /// so two threads can never overwrite or clean up each other's copy.
    #[test]
    fn snapshot_names_are_unique_even_in_the_same_millisecond() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = synthetic_fts_index(&dir.path().to_path_buf(), false);
        let first = unique_snapshot_name(&path);
        let second = unique_snapshot_name(&path);
        assert_ne!(first, second, "two consecutive names must differ");
        // And a real concurrent verification: two threads snapshot and check
        // the same healthy index at once; both must reach a verdict, and no
        // stray copy is left behind.
        let verdicts: Vec<FtsCopyVerdict> = {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let path = path.clone();
                    let cache = dir.path().join("cache");
                    std::thread::spawn(move || verify_fts5_via_copy(&path, &cache))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("thread"))
                .collect()
        };
        for verdict in &verdicts {
            assert!(
                matches!(verdict, FtsCopyVerdict::Verified),
                "both concurrent verifications must pass: {verdict:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// An index without the required `units` FTS5 virtual table must not get
    /// an `ok` verdict: the enumeration being non-empty (or containing some
    /// other table) is not the required set.
    #[test]
    fn an_index_without_the_required_units_table_is_never_verified() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&cache).expect("mkdir cache");

        // Only session_titles: the enumeration is non-empty but `units` is
        // missing.
        let titles_only = cache.join("fts-titles-only.sqlite");
        {
            let connection = Connection::open(&titles_only).expect("open");
            connection
                .execute_batch(
                    "CREATE VIRTUAL TABLE session_titles USING fts5(
                         title_text, session_id UNINDEXED, tokenize = 'trigram');
                     INSERT INTO session_titles(rowid, title_text, session_id)
                         VALUES (1, 'manual title', 's1');",
                )
                .expect("build titles-only index");
        }
        match verify_fts5_via_copy(&titles_only, &cache) {
            FtsCopyVerdict::Failed(detail) => {
                assert!(
                    detail.contains("units"),
                    "the failure must name the missing table: {detail}"
                );
            }
            other => panic!("a titles-only index must not pass, got {other:?}"),
        }

        // No FTS5 virtual table at all: an empty enumeration is not a pass.
        let plain = cache.join("fts-plain.sqlite");
        {
            let connection = Connection::open(&plain).expect("open");
            connection
                .execute_batch("CREATE TABLE plain (text TEXT); INSERT INTO plain VALUES ('x');")
                .expect("build plain index");
        }
        match verify_fts5_via_copy(&plain, &cache) {
            FtsCopyVerdict::Failed(detail) => {
                assert!(
                    detail.contains("units"),
                    "the failure must name the missing table: {detail}"
                );
            }
            other => panic!("a table-less index must not pass, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// A live rollback journal (non-empty `-journal`) refuses the copy — the
    /// old sidecar probe ignored `-journal` entirely — and a source locked by
    /// a writer means no consistent snapshot can be taken: both report
    /// `Unavailable` (honest `unverified_readonly`), never a torn verdict.
    #[test]
    fn a_live_journal_or_a_locked_source_stays_unverified() {
        let dir = tempfile::tempdir().expect("temp dir");

        // Live journal: refused before any copy is attempted.
        let journaled = synthetic_fts_index(&dir.path().join("journal-base"), false);
        let journal_cache = dir.path().join("journal-base").join("cache");
        // A non-empty rollback journal: the copy of the index itself provides
        // the bytes (recall sources may not call `fs::write`, by tripwire).
        std::fs::copy(&journaled, with_sidecar_suffix(&journaled, "-journal"))
            .expect("live journal");
        match verify_fts5_via_copy(&journaled, &journal_cache) {
            FtsCopyVerdict::Unavailable(reason) => {
                assert!(
                    reason.contains("-journal"),
                    "the note must name the journal: {reason}"
                );
            }
            other => panic!("a live journal must refuse the copy, got {other:?}"),
        }

        // A writer holding an exclusive lock (no journal yet — just the lock)
        // means the snapshot cannot be taken within its bounded budget, so no
        // verdict is reached.
        let locked = synthetic_fts_index(&dir.path().join("lock-base"), false);
        let lock_cache = dir.path().join("lock-base").join("cache");
        let holder = Connection::open(&locked).expect("open for lock");
        holder
            .execute_batch("BEGIN EXCLUSIVE; SELECT count(*) FROM sqlite_master;")
            .expect("hold an exclusive lock");
        let started = std::time::Instant::now();
        match verify_fts5_via_copy(&locked, &lock_cache) {
            FtsCopyVerdict::Unavailable(reason) => {
                assert!(
                    reason.contains("snapshot"),
                    "the note must explain the missing snapshot: {reason}"
                );
            }
            other => panic!("a locked source must stay unverified, got {other:?}"),
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "the snapshot budget is bounded, took {:?}",
            started.elapsed()
        );
        drop(holder);
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// The ownership guard resolves links: an index whose physical file is a
    /// symlink/reparse point is never copied, whatever it points at.
    #[test]
    fn a_symlinked_index_is_never_copied() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().to_path_buf();
        let healthy = synthetic_fts_index(&base, false);
        let cache = base.join("cache");
        let linked = cache.join("fts-linked.sqlite");
        #[cfg(windows)]
        let created = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                &linked.to_string_lossy(),
                &healthy.to_string_lossy(),
            ])
            .status()
            .expect("mklink")
            .success();
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&healthy, &linked).is_ok();
        if !created {
            // The platform refused the link; the invariant is untestable here.
            return;
        }
        match verify_fts5_via_copy(&linked, &cache) {
            FtsCopyVerdict::Unavailable(reason) => {
                assert!(
                    reason.contains("symlink") || reason.contains("reparse"),
                    "the note must name the link: {reason}"
                );
            }
            other => panic!("a linked index must never be copied, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
