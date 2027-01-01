//! L5b rework: coverage and freshness of one indexed live source.
//!
//! `memory_search` answers from the last `index` snapshot. An agent that gets
//! zero hits cannot tell "nothing was ever said" from "the index is behind", so
//! every exact/hybrid source detail carries a `coverage` block:
//!
//! ```json
//! {"indexed_at": "2026-10-30T02:11:07Z", "newest_unit_ts": "2026-10-30T01:58:12Z",
//!  "rows": 207230, "sessions": 812, "vectors": 28926, "stale_since": "…"?}
//! ```
//!
//! Freshness is deliberately cheap: one aggregate query on the OpenCode database
//! or `stat`-only comparisons against the JSONL/files watermarks. No record body
//! is read, and every failure only omits the block — coverage never changes a
//! query's status or exit code.

use super::{file_stamp, rfc3339, sanitize_source_id, IndexMeta, LIVE_DIR, VECTORS_FILENAME};
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::semantic::embed::EmbeddingPlan;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Build the `coverage` block for one source, or `None` when there is no index
/// that belongs to this configuration (missing, unreadable, other identity).
///
/// The projector/schema generation is intentionally **not** part of this check:
/// a stale index still has useful coverage numbers, and the source status
/// already names the stale reason.
pub fn source_coverage(config: &RecallConfig, source: &SourceConfig) -> Option<Value> {
    let opened = super::open_for_query_handle(config, source).ok()?;
    let plan = EmbeddingPlan::from_config(config);
    source_coverage_with_open(source, &opened, plan.as_ref())
}

/// [`source_coverage`] for a query that already holds the index handle. The
/// identity check matches the historical one (schema/projector staleness still
/// gets coverage); `plan` is the already-resolved embedding plan.
pub fn source_coverage_with_open(
    source: &SourceConfig,
    opened: &super::OpenedIndex,
    plan: Option<&EmbeddingPlan>,
) -> Option<Value> {
    QueryCoverage::new(plan, false).with_open(source, opened)
}

/// Keep the source access policy with the embedding plan for both query
/// paths and scan fallback. Index diagnostics retain their live checks.
#[derive(Clone, Copy)]
pub(crate) struct QueryCoverage<'a> {
    plan: Option<&'a EmbeddingPlan>,
    strict_snapshot: bool,
}

impl<'a> QueryCoverage<'a> {
    pub(crate) fn new(plan: Option<&'a EmbeddingPlan>, strict_snapshot: bool) -> Self {
        Self {
            plan,
            strict_snapshot,
        }
    }

    pub(crate) fn with_open(
        self,
        source: &SourceConfig,
        opened: &super::OpenedIndex,
    ) -> Option<Value> {
        let meta = &opened.meta;
        if meta.source_id != source.source_id || meta.source_root != source.root {
            return None;
        }
        if meta.source_kind != source.kind.as_str() {
            return None;
        }
        Some(coverage_block(
            &opened.cache_root,
            source,
            &opened.conn,
            meta,
            self.plan,
            self.strict_snapshot,
        ))
    }
}

fn coverage_block(
    cache_root: &Path,
    source: &SourceConfig,
    conn: &Connection,
    meta: &IndexMeta,
    plan: Option<&EmbeddingPlan>,
    strict_snapshot: bool,
) -> Value {
    let mut block = Map::new();
    if let Some(indexed_at) = rfc3339(meta.built_at_ms) {
        block.insert("indexed_at".into(), Value::String(indexed_at));
    }
    if let Some(newest) = rfc3339(meta.newest_unit_ts) {
        block.insert("newest_unit_ts".into(), Value::String(newest));
    }
    block.insert("rows".into(), json!(meta.rows));
    // `sessions` counts live-source sessions only; sessions served from the
    // archive are reported separately as `archive_only_sessions` below
    // (rework 3 / N4).
    let sessions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions              WHERE session_id NOT IN (SELECT session_id FROM archive_sessions)",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    block.insert("sessions".into(), json!(sessions));
    let pending = plan.and_then(|_| super::vectors::incomplete(cache_root, &source.source_id));
    if let Some(reason) = pending {
        block.insert("vector_degradation".into(), json!(reason));
    }
    let vectors = plan.filter(|_| pending.is_none()).and_then(|plan| {
        let path = cache_root
            .join(LIVE_DIR)
            .join(sanitize_source_id(&source.source_id))
            .join(VECTORS_FILENAME);
        super::vectors::cached_units(&path, plan)
    });
    block.insert(
        "vectors".into(),
        vectors.map(Value::from).unwrap_or(Value::Null),
    );
    // Stage-2 S5 archive fallback: present only when this index was built with
    // an archive source; every pre-S5 coverage block is unchanged.
    if let Some(fallback) = &meta.fallback {
        block.insert(
            "archive_only_sessions".into(),
            json!(fallback.archive_only_sessions),
        );
        block.insert("archive_root".into(), json!(fallback.archive_root));
    }
    // A strict Device response may describe its configured index but must
    // not list or stat the original notes, even on an empty result page.
    let stale_since = if strict_snapshot && source.kind == SourceKind::Device {
        None
    } else {
        stale_since(source, meta)
    };
    if source.kind == SourceKind::Opencode {
        block.insert("rotation_open".into(), json!(rotation_open(meta)));
        if !super::freshness::opencode_db_path(source).is_file() {
            block.insert("source_unavailable".into(), json!(true));
        }
    }
    if let Some(stale) = stale_since {
        if let Some(label) = rfc3339(stale) {
            block.insert("stale_since".into(), Value::String(label));
        }
    }
    // Per-kind freshness snapshot from the last build. The query path only
    // reads `meta`; a source-side probe is paid by the build / `index-health`.
    if !meta.kind_stats.is_empty() {
        let mut stats = meta.kind_stats.clone();
        super::freshness::apply_source_stale(&mut stats, stale_since);
        let kinds = super::freshness::kinds_value(&stats);
        block.insert(
            "kinds".into(),
            kinds.get("kinds").cloned().unwrap_or(Value::Null),
        );
        block.insert(
            "stale_kinds".into(),
            kinds.get("stale_kinds").cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(block)
}

/// The whole-chain file-stamp signal, shared with `index-health`.
pub fn source_stale_since_for(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    stale_since(source, meta)
}

/// Newest source change not covered by the index, in milliseconds. `None` means
/// the index is current as far as a cheap check can tell.
fn stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    match source.kind {
        SourceKind::Opencode => opencode_stale_since(source, meta),
        SourceKind::Codex | SourceKind::ClaudeCode | SourceKind::Workbuddy => {
            jsonl_stale_since(source, meta)
        }
        SourceKind::Dsh => dsh_stale_since(source, meta),
        SourceKind::Hermes => hermes_stale_since(source, meta),
        SourceKind::Device => files_stale_since(source, meta),
        SourceKind::Docs => super::build::docs_stale_since(source, meta),
        SourceKind::Memfiles => super::build::memfiles_stale_since(source, meta),
        SourceKind::HostInstr => super::build::host_instr_stale_since(source, meta),
        SourceKind::Kb | SourceKind::Archive => None,
    }
}

/// OpenCode: the cheap check is the **host file stamp**, the same signal the
/// round itself uses. `COUNT(*)` / `MAX(<ts>)` over `session_message` (the
/// pre-004b check) is a full pass over a table that can be gigabytes, paid by
/// every query; two `stat`s answer the same question — "did the source move
/// since the index?" — and can only ever be wrong in the safe direction (a
/// write that does not move the file stamps is invisible to both sides).
pub(crate) fn rotation_open(meta: &IndexMeta) -> Option<bool> {
    Some(meta.watermark["quiet_rounds"].as_u64()? < meta.watermark["reconcile_window"].as_u64()?)
}

fn opencode_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let Ok(watermark) =
        serde_json::from_value::<super::watermark::SqliteWatermark>(meta.watermark.clone())
    else {
        return Some(meta.built_at_ms);
    };
    let db_path = match source.db.as_deref() {
        Some(value) => PathBuf::from(value),
        None => Path::new(&source.root).join("opencode.db"),
    };
    if !db_path.is_file() {
        // No live view to validate. Never allow a missing DB to enable an
        // automatic evidence path that requires a fresh snapshot.
        return Some(meta.built_at_ms);
    }
    super::build::opencode_source_changed_at(&db_path, &watermark)
}

fn jsonl_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let watermark =
        serde_json::from_value::<super::watermark::JsonlWatermark>(meta.watermark.clone()).ok()?;
    let files: Vec<(String, PathBuf)> = match source.kind {
        SourceKind::Codex => super::build::codex_files(source).ok()?,
        SourceKind::Workbuddy => {
            crate::recall::providers::workbuddy::transcript_files(Path::new(&source.root)).ok()?
        }
        _ => {
            crate::recall::providers::claude_code::transcript_files(Path::new(&source.root)).ok()?
        }
    };
    let mut newest: Option<i64> = None;
    let mut matched_recorded: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (rel_path, path) in &files {
        if watermark.files.contains_key(rel_path) {
            matched_recorded.insert(rel_path.as_str());
        }
        let Some(stamp) = super::stamp::file_stamp_full(path) else {
            continue;
        };
        let changed = match watermark.files.get(rel_path) {
            None => true,
            Some(entry) => {
                entry.size != stamp.size
                    || entry.mtime_ns != stamp.mtime_ns
                    || super::build::identity_changed(
                        &entry.file_identity,
                        stamp.identity.as_deref(),
                    )
                    || super::build::change_time_moved(entry.change_time_ns, stamp.change_time_ns)
            }
        };
        if changed {
            newest = Some(newest.unwrap_or(0).max(ms_from_ns(stamp.mtime_ns)));
        }
    }
    // A file that disappeared makes the index stale too, but it has no mtime:
    // the index itself is the newest evidence of that state.
    let deleted = matched_recorded.len() < watermark.files.len();
    if deleted {
        newest = Some(newest.unwrap_or(0).max(meta.built_at_ms));
    }
    newest
}

/// DSH: a changed carrier (size, mtime or highest generation) or a vanished
/// session directory makes the index stale.
fn dsh_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let watermark =
        serde_json::from_value::<super::watermark::DshWatermark>(meta.watermark.clone()).ok()?;
    let inventory = crate::recall::providers::dsh::inventory(Path::new(&source.root)).ok()?;
    let mut newest: Option<i64> = None;
    let mut matched_recorded: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for session in &inventory.sessions {
        if watermark.files.contains_key(&session.rel_dir) {
            matched_recorded.insert(session.rel_dir.as_str());
        }
        let Some(stamp) = super::stamp::file_stamp_full(&session.path) else {
            continue;
        };
        let changed = match watermark.files.get(&session.rel_dir) {
            None => true,
            Some(entry) => {
                entry.file != session.rel_path
                    || entry.size != stamp.size
                    || entry.mtime_ns != stamp.mtime_ns
                    || super::build::identity_changed(
                        &entry.file_identity,
                        stamp.identity.as_deref(),
                    )
                    || super::build::change_time_moved(entry.change_time_ns, stamp.change_time_ns)
            }
        };
        if changed {
            newest = Some(newest.unwrap_or(0).max(ms_from_ns(stamp.mtime_ns)));
        }
    }
    let deleted = matched_recorded.len() < watermark.files.len();
    if deleted {
        newest = Some(newest.unwrap_or(0).max(meta.built_at_ms));
    }
    newest
}

/// Hermes uses the same database/WAL stamp comparison as the build round.
fn hermes_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let watermark =
        serde_json::from_value::<super::watermark::SqliteWatermark>(meta.watermark.clone()).ok()?;
    let path = source.db.as_deref()?;
    super::build::opencode_source_changed_at(Path::new(path), &watermark)
}

fn files_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let watermark =
        serde_json::from_value::<super::watermark::FilesWatermark>(meta.watermark.clone()).ok()?;
    let root = Path::new(&source.root);
    let entries = std::fs::read_dir(root).ok()?;
    let mut newest: Option<i64> = None;
    let mut matched_recorded: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if crate::recall::providers::device::admitted_note_date(&name).is_none() {
            continue;
        }
        if watermark.files.contains_key(&name) {
            matched_recorded.insert(name.clone());
        }
        let Some((size, mtime_ns)) = file_stamp(&entry.path()) else {
            continue;
        };
        let changed = match watermark.files.get(&name) {
            None => true,
            Some(stamp) => stamp.size != size || stamp.mtime_ns != mtime_ns,
        };
        if changed {
            newest = Some(newest.unwrap_or(0).max(ms_from_ns(mtime_ns)));
        }
    }
    let deleted = matched_recorded.len() < watermark.files.len();
    if deleted {
        newest = Some(newest.unwrap_or(0).max(meta.built_at_ms));
    }
    newest
}

fn ms_from_ns(nanos: u128) -> i64 {
    (nanos / 1_000_000).min(i64::MAX as u128) as i64
}
