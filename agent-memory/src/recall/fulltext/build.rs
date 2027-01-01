//! L2: build and incrementally update the live-source full-text index.
//!
//! Every builder follows the same shape:
//!
//! 1. open the source read-only (a live source is never written),
//! 2. compare the stored watermark with the current source identity,
//! 3. either rebuild the whole index (identity/schema change, row-count shrink,
//!    or `--rebuild`) or apply only the changed records,
//! 4. commit inside one transaction and rewrite `meta`.
//!
//! Deleting the index and rebuilding it produces the same rows: nothing in the
//! index depends on build order or on the previous index contents.
//!
//! # Per-carrier change classification
//!
//! JSONL and DSH carriers are classified by `size` / `mtime_ns` first, then by
//! the content probes and the file identity the watermark carries; the full
//! decision table (and the declared probe blind spot) is the documentation of
//! [`super::watermark`]. Two outcomes exist besides append / rescan:
//!
//! * **same bytes, new timestamp** — `index.mtime_only_refresh`; the round
//!   reads two 8 KiB windows plus one full-carrier hash: the stored whole-file
//!   digest must match before the round may read nothing else, because the
//!   probes never see the middle of a carrier (`W1-F2`);
//! * **a completed trailing fragment** — the previous round stopped at a
//!   half-written final line, so `offset < size`; the round reads
//!   `[offset, size)` (`index.tail_completion`) and never the file;
//! * **a watermark written before the probes existed** — the entry is completed
//!   in place without a rescan (the upgrade round), so the next round can use
//!   the probes.
//!
//! Everything the finalize step reports (`rows`, `newest_unit_ts`) is answered
//! from the narrow `doc_keys` table, never from the FTS5 body: see
//! [`COUNT_UNITS_SQL`] and [`NEWEST_UNIT_TS_SQL`].

use super::redact::Redactor;
use super::watermark::{
    DshFile, DshWatermark, FileStamp, FilesWatermark, JsonlFile, JsonlGaps, JsonlWatermark,
    OversizeRow, SqliteStamp, SqliteWatermark,
};
use super::{
    claude_session_kind, codex_session_kind, configured_cache_root, file_stamp, open_writable,
    opencode_session_kind, projector_version, IndexMeta, Unit, INDEX_SCHEMA_VERSION, ORIGIN_LIVE,
    TOOL_OUTPUT_MAX_CHARS,
};
use crate::cost::{self, Cost};
use crate::providers::claude::{QueuedDedup, QueuedVerdict};
use crate::providers::utils::parse_timestamp_to_ms;
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{
    RecallError, ROLE_ASSISTANT, ROLE_DOC, ROLE_SYNTHETIC, ROLE_SYSTEM, ROLE_TOOL, ROLE_USER,
    SCHEMA_HERMES_SQLITE_V1, SCHEMA_SQLITE_V2, SESSION_KIND_INTERACTIVE, SESSION_KIND_UNKNOWN,
    UNIT_KIND_REASONING, UNIT_KIND_TEXT, UNIT_KIND_TOOL_INPUT, UNIT_KIND_TOOL_OUTPUT,
};
use crate::recall::hash::{sha256_hex, TextRange};
use crate::recall::port::probe::open_readonly;
use crate::recall::port::probe::probe;
use crate::recall::port::probe::table_columns;
use crate::recall::port::project::{classify_block, compact_json};
use crate::recall::port::reader::{read_line_bounded, rel_from_root, BoundedLine};
use crate::recall::port::sqlite_v2::session_parts;
use crate::recall::port::PartOutcome;
use crate::recall::providers::claude_code::{self, ClaudeRecordOutcome, ClaudeUnit};
use crate::recall::providers::codex::{self, project_record, RecordOutcome};
use crate::recall::providers::device::admitted_note_date;
use crate::recall::providers::dsh::{self, DshEventOutcome, DshSessionMeta};
use crate::recall::providers::hermes;
use crate::recall::providers::workbuddy::{self, WorkbuddyRecordOutcome, WorkbuddyUnit};
use crate::recall::refs::Locator;
use crate::recall::semantic::embed::EmbeddingPlan;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[path = "migration.rs"]
mod migration;
#[path = "opencode_snapshot.rs"]
mod opencode_snapshot;

/// JSONL line ceiling for indexing: a longer line is skipped and counted.
pub const INDEX_LINE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// One source's build report (also one element of the CLI `index` output).
#[derive(Debug, Clone, Serialize)]
pub struct BuildReport {
    pub source_id: String,
    pub source_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `built|updated|unchanged|skipped_disabled|skipped_not_indexable|skipped_index_opt_out|skipped_eval_in_progress|unsupported|unavailable|failed`
    pub status: String,
    pub rows: u64,
    pub added: u64,
    pub removed: u64,
    pub rebuilt: bool,
    /// Units in the final index with at least one masked field, and the number
    /// of field slots (body or title) masked. Index-wide, from `doc_keys`.
    #[serde(default)]
    pub redacted_units: u64,
    #[serde(default)]
    pub redacted_fields: u64,
    pub duration_ms: u64,
    pub index_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// §A measurement of this source's build (counters and phase times only).
    pub cost: Cost,
}

impl BuildReport {
    fn skipped(source: &SourceConfig, status: &str, reason: &str) -> BuildReport {
        BuildReport {
            source_id: source.source_id.clone(),
            source_kind: source.kind.as_str().to_string(),
            path: None,
            status: status.to_string(),
            rows: 0,
            added: 0,
            removed: 0,
            rebuilt: false,
            redacted_units: 0,
            redacted_fields: 0,
            duration_ms: 0,
            index_bytes: 0,
            reason: Some(reason.to_string()),
            detail: None,
            error: None,
            cost: Cost::default(),
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Stats {
    rows: u64,
    added: u64,
    removed: u64,
    rebuilt: bool,
    /// Units in the final index with a masked field, and field slots masked.
    redacted_units: u64,
    redacted_fields: u64,
    /// Why a full rebuild happened, when it is worth naming (`index` reports it).
    reason: Option<&'static str>,
    detail: Option<Value>,
}

impl Stats {
    fn absorb(&mut self, fresh: Self) {
        self.rows = fresh.rows;
        self.redacted_units = fresh.redacted_units;
        self.redacted_fields = fresh.redacted_fields;
        self.added = self.added.saturating_add(fresh.added);
        self.removed = self.removed.saturating_add(fresh.removed);
        self.detail = fresh.detail;
    }
}

pub(crate) enum BuildError {
    Unsupported(String),
    Unavailable(String),
    Failed(String),
}

impl BuildError {
    pub(crate) fn message(&self) -> String {
        match self {
            BuildError::Unsupported(message)
            | BuildError::Unavailable(message)
            | BuildError::Failed(message) => message.clone(),
        }
    }

    fn status(&self) -> &'static str {
        match self {
            BuildError::Unsupported(_) => "unsupported",
            BuildError::Unavailable(_) => "unavailable",
            BuildError::Failed(_) => "failed",
        }
    }
}

#[path = "certify.rs"]
mod certify;
#[path = "revision.rs"]
mod revision;

pub(super) use revision::VectorGuard;

/// The async worker cannot extend the authorization captured at launch.
pub(super) fn current_vector_access(
    config: &RecallConfig,
    source: &SourceConfig,
    plan: &EmbeddingPlan,
) -> bool {
    config.still_current()
        && source.enabled
        && source.index
        && config.source(&source.source_id) == Some(source)
        && EmbeddingPlan::from_config(config).is_some_and(|now| {
            now.spec == plan.spec
                && now.ollama_url == plan.ollama_url
                && now.script == plan.script
                && now.interpreter == plan.interpreter
                && now.interpreter_args == plan.interpreter_args
                && now.interpreter_env == plan.interpreter_env
        })
}

/// Build every enabled, indexable source that permits indexing (or just `only`).
pub fn index_all(
    config: &RecallConfig,
    only: Option<&str>,
    rebuild: bool,
) -> Result<Vec<BuildReport>, RecallError> {
    let cache_root = configured_cache_root(config)?;
    if let Some(id) = only {
        if config.source(id).is_none() {
            return Err(RecallError::invalid(
                "source",
                "unknown_source",
                format!("--source {id} is not configured"),
            ));
        }
    }
    // Stage 7 §C rework: a live `eval-recall` pauses the refresh. The marker
    // is never deleted here (only the eval guard removes it); an expired one
    // is ignored and disclosed by the CLI report.
    let pause = crate::eval_pause::inspect(&cache_root, crate::eval_pause::now_unix_ms());
    // Per-source skip reports are decided in configuration order; the
    // buildable sources are then built concurrently (one `index.lock` for the
    // whole round, `min(cores, 4)` workers, results merged by source index).
    let mut slots: Vec<Option<BuildReport>> = (0..config.sources.len()).map(|_| None).collect();
    let mut candidates: Vec<usize> = Vec::new();
    for (index, source) in config.sources.iter().enumerate() {
        if let Some(id) = only {
            if source.source_id != id {
                continue;
            }
        }
        if !source.enabled {
            slots[index] = Some(BuildReport::skipped(source, "skipped_disabled", "disabled"));
            continue;
        }
        if !source.kind.is_indexable() {
            slots[index] = Some(BuildReport::skipped(
                source,
                "skipped_not_indexable",
                "kb keeps ask.py; archive keeps its replay generations",
            ));
            continue;
        }
        if source.index && pause.blocks_index() {
            // `Active` is a live evaluation; `Unreadable` is a fail-closed
            // transient read failure. Both skip: a read error on the marker
            // must never let `index` rebuild underneath an evaluation.
            let reason = if pause.is_active() {
                "eval_in_progress"
            } else {
                "eval_pause_unreadable"
            };
            let mut report = BuildReport::skipped(source, "skipped_eval_in_progress", reason);
            // The literal `skipped` marker names the reason in the same shape
            // as the capture driver's skip ledger (`skipped = locked`), so a
            // consumer can read it without knowing the status vocabulary.
            report.detail = Some(serde_json::json!({ "skipped": reason }));
            slots[index] = Some(report);
            continue;
        }
        if !source.index {
            // Same decision `index_source` makes before it takes any lock.
            slots[index] = Some(BuildReport::skipped(
                source,
                "skipped_index_opt_out",
                "index_false",
            ));
            continue;
        }
        candidates.push(index);
    }
    if !candidates.is_empty() {
        // `index.lock` is acquired once for the round; workers must not each
        // take it (a second acquisition is `INDEX_WRITER_BUSY`).
        match crate::index_lock::acquire_index_lock(&cache_root) {
            Ok(_lock) => {
                let inputs: Vec<&SourceConfig> = candidates
                    .iter()
                    .map(|&index| &config.sources[index])
                    .collect();
                if inputs.len() == 1 {
                    let report =
                        index_source_inner(config, inputs[0], &cache_root, rebuild, None, None, 0);
                    slots[candidates[0]] = Some(report);
                } else {
                    // Prepare shared `Redactor` and `FallbackContext` ONCE
                    // serially under `index.lock` before fanning out, avoiding
                    // concurrent `archive-inventory/` races and duplicate cold
                    // manifest parses (`W2-2-P1-1`).
                    let shared_redactor = match Redactor::from_config(config) {
                        Ok(redactor) => redactor,
                        Err(error) => {
                            let reason =
                                format!("invalid redaction configuration: {}", error.message);
                            for index in candidates {
                                let source = &config.sources[index];
                                slots[index] =
                                    Some(BuildReport::skipped(source, "failed", &reason));
                            }
                            return Ok(slots.into_iter().flatten().collect());
                        }
                    };
                    let parses_before = crate::archive::thread_manifest_parse_count();
                    let shared_fallback = match super::fallback::FallbackContext::prepare(config) {
                        Ok(context) => Some(context),
                        Err(error) => {
                            if super::fallback::configured_archive_root(config).is_some() {
                                Some(super::fallback::FallbackContext::unavailable(error))
                            } else {
                                None
                            }
                        }
                    };
                    let round_parses =
                        crate::archive::thread_manifest_parse_count().saturating_sub(parses_before);
                    let first_fallback_slot = inputs.iter().position(|source| {
                        matches!(
                            source.kind,
                            SourceKind::Opencode
                                | SourceKind::Codex
                                | SourceKind::ClaudeCode
                                | SourceKind::Workbuddy
                                | SourceKind::Dsh
                        )
                    });
                    let built = crate::parallel::map_ordered(&inputs, 4, |slot_idx, source| {
                        let extra_parses = if first_fallback_slot == Some(slot_idx) {
                            round_parses
                        } else {
                            0
                        };
                        index_source_inner(
                            config,
                            source,
                            &cache_root,
                            rebuild,
                            Some(&shared_redactor),
                            Some(shared_fallback.as_ref()),
                            extra_parses,
                        )
                    });
                    for (index, report) in candidates.iter().copied().zip(built) {
                        slots[index] = Some(report);
                    }
                }
            }
            Err(reason) => {
                for index in candidates {
                    let source = &config.sources[index];
                    slots[index] = Some(BuildReport::skipped(source, "failed", &reason));
                }
            }
        }
    }
    Ok(slots.into_iter().flatten().collect())
}

/// Build or incrementally update one source's index, then its conversation
/// vector cache when `interpreter.embedding` is configured.
///
/// The vector step never turns a successful full-text build into a failure: an
/// unavailable model is reported as `detail.vectors.status = "degraded"` and the
/// command still exits 0. A full-text failure keeps its own non-zero status.
pub fn index_source(
    config: &RecallConfig,
    source: &SourceConfig,
    cache_root: &Path,
    rebuild: bool,
) -> BuildReport {
    if !source.index {
        return BuildReport::skipped(source, "skipped_index_opt_out", "index_false");
    }
    let _index_lock = match crate::index_lock::acquire_index_lock(cache_root) {
        Ok(lock) => lock,
        Err(reason) => return BuildReport::skipped(source, "failed", &reason),
    };
    index_source_inner(config, source, cache_root, rebuild, None, None, 0)
}

/// Body of one source build. The caller owns `index.lock`.
fn index_source_inner(
    config: &RecallConfig,
    source: &SourceConfig,
    cache_root: &Path,
    rebuild: bool,
    shared_redactor: Option<&Redactor>,
    shared_fallback: Option<Option<&super::fallback::FallbackContext>>,
    extra_manifest_parses: u64,
) -> BuildReport {
    if !source.index {
        return BuildReport::skipped(source, "skipped_index_opt_out", "index_false");
    }
    let cache_component = |id: &str| {
        let component = super::sanitize_source_id(id);
        if cfg!(windows) {
            component.trim_end_matches('.').to_ascii_lowercase()
        } else {
            component
        }
    };
    let component = cache_component(&source.source_id);
    // Defensive cache-identity collision check (`FIN-F05`): two sources whose
    // cache directory names collide case-insensitively (Windows) or after
    // sanitization would corrupt each other's generations in a parallel
    // `index_all`. Configuration validation rejects such configurations, and
    // this check makes the collision unrunnable even when a caller bypasses
    // `index_all`. Only concurrently buildable sources (`index: true`) can
    // race, so an opt-out alias keeps its own, narrower diagnosis below.
    if config.sources.iter().any(|other| {
        !std::ptr::eq(other, source)
            && other.kind.is_indexable()
            && other.index
            && cache_component(&other.source_id) == component
    }) {
        return BuildReport::skipped(source, "failed", "cache_path_collision");
    }
    if config.sources.iter().any(|other| {
        !other.index && other.kind.is_indexable() && cache_component(&other.source_id) == component
    }) {
        return BuildReport::skipped(source, "failed", "cache_path_aliases_index_opt_out");
    }
    let owned_redactor = match shared_redactor {
        Some(_) => None,
        None => match Redactor::from_config(config) {
            Ok(redactor) => Some(redactor),
            Err(error) => {
                return BuildReport::skipped(
                    source,
                    "failed",
                    &format!("invalid redaction configuration: {}", error.message),
                )
            }
        },
    };
    let redactor: &Redactor = shared_redactor
        .or(owned_redactor.as_ref())
        .expect("redactor resolved above");
    let started = Instant::now();
    // RAII guard ensures `cost::Recorder` is never leaked on early returns or
    // unwinds (`W2-2-P1-3`).
    let recorder = cost::RecordingGuard::start();
    let manifests_before = crate::archive::thread_manifest_parse_count();
    // Never unlink a corrupt/dangling `current.json` before the replacement
    // index passes `PRAGMA quick_check`: concurrent readers must stay
    // fail-closed (`W2-1-P1-2`). Instead force a staged rebuild.
    let active_resolved = super::resolve_active_index_typed(cache_root, &source.source_id);
    // An ownership violation (a symlink/reparse point on the cache root,
    // `live`, the source directory, the pointer or the target database) is
    // NEVER repaired by rebuilding: the rebuild would stage and write into
    // the aliased directory (`FIN-F03`). Fail closed without touching
    // anything.
    if let Err(super::IndexResolveError::OwnershipViolation(reason)) = &active_resolved {
        return BuildReport::skipped(
            source,
            "failed",
            &format!("index cache ownership violation: {reason}"),
        );
    }
    let pointer_invalid = active_resolved.is_err();
    let pointer_present = pointer_invalid
        || super::current_index_pointer(cache_root, &source.source_id)
            .ok()
            .flatten()
            .is_some();
    let mut path =
        active_resolved.unwrap_or_else(|_| super::index_path(cache_root, &source.source_id));
    // A cache file replaced by non-SQLite bytes cannot be opened, migrated or
    // rebuilt in place. Move it aside BEFORE deciding staged generation or
    // reading previous meta so `index --rebuild` preserves the corrupt artifact
    // under `*.corrupt-*` and derives a clean replacement.
    let quarantined = if !pointer_invalid && path.is_file() {
        match super::quarantine_non_sqlite(&path) {
            Ok(moved) => moved,
            Err(error) => {
                return BuildReport::skipped(
                    source,
                    "failed",
                    &format!(
                        "cannot quarantine corrupt index {}: {error}",
                        path.display()
                    ),
                )
            }
        }
    } else {
        None
    };
    let active_existed = !pointer_invalid && quarantined.is_none() && path.is_file();
    if active_existed {
        if let Err(reason) = migration::recover(cache_root, &path) {
            return BuildReport::skipped(source, "failed", &format!("rollback journal: {reason}"));
        }
    }
    // Read previous meta before staging so `redaction_changed` is known up
    // front (preserving `reason: "redaction_changed"` and enforcing `INV-C7`
    // purge verification on superseded plaintext files).
    let prev_meta = if active_existed {
        rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
        .and_then(|conn| super::IndexMeta::load(&conn).ok().flatten())
    } else {
        None
    };
    let redaction_changed = prev_meta.as_ref().is_some_and(|meta| {
        meta.redaction_enabled != redactor.enabled()
            || meta.redaction_patterns_sha256 != redactor.patterns_sha256()
    });
    // A pending redaction purge from an earlier round (`FIN-F01`): the marker
    // says a superseded plaintext generation may still be on disk behind a
    // reader — `current.json` has already moved on, so `redaction_changed`
    // alone can never re-derive this debt. An unreadable marker is treated as
    // pending (fail closed).
    let pending_purge = match super::has_pending_redaction_purge(cache_root, &source.source_id) {
        Ok(pending) => pending,
        Err(_) => true,
    };
    let must_purge = redaction_changed || pending_purge;
    // Persist the pending-purge marker BEFORE mutating any index (staged OR
    // in-place) so an interrupted policy rebuild can never lose purge debt on
    // the next retry (`FIN-F01`).
    if must_purge {
        if let Err(error) = super::write_pending_redaction_purge(cache_root, &source.source_id) {
            return BuildReport::skipped(
                source,
                "failed",
                &format!("cannot record pending redaction purge: {error}"),
            );
        }
    }
    let stale_layout = !pointer_invalid
        && quarantined.is_none()
        && super::stored_schema_version(&path)
            .is_some_and(|version| version != INDEX_SCHEMA_VERSION);
    // Archive fallback preparation runs once per round (shared in parallel
    // `index_all`, or prepared inline for single-source builds).
    let owned_fallback = match shared_fallback {
        Some(_) => None,
        None => {
            let _manifest = cost::phase("archive_manifest_parse");
            match super::fallback::FallbackContext::prepare(config) {
                Ok(context) => Some(context),
                Err(error) => {
                    if super::fallback::configured_archive_root(config).is_some() {
                        Some(super::fallback::FallbackContext::unavailable(error))
                    } else {
                        None
                    }
                }
            }
        }
    };
    let fallback: Option<&super::fallback::FallbackContext> = match shared_fallback {
        Some(pre) => pre,
        None => owned_fallback.as_ref(),
    };
    let effective_rebuild = rebuild || pointer_invalid || quarantined.is_some();
    let hosts = matches!(
        source.kind,
        SourceKind::Opencode
            | SourceKind::Codex
            | SourceKind::ClaudeCode
            | SourceKind::Workbuddy
            | SourceKind::Dsh
    );
    let identity = fallback.map(|f| f.identity());
    let mut reason = rebuild_reason(prev_meta.as_ref(), source, identity.as_ref(), redactor);
    if hosts
        && !effective_rebuild
        && !must_purge
        && !stale_layout
        && active_existed
        && matches!(
            reason,
            Some("source_selection_changed" | "fallback_rule_changed")
        )
        && certify::certify(config, source, &path, fallback, redactor).is_some()
    {
        reason = None;
    }
    let mut live = if source.kind == SourceKind::Opencode {
        match opencode_snapshot::Capture::new(source) {
            Ok(capture) => Some(capture),
            Err(error) => return BuildReport::skipped(source, error.status(), &error.message()),
        }
    } else {
        None
    };
    if !effective_rebuild && !stale_layout && reason.is_none() {
        if let (Some(capture), Some(meta)) = (&mut live, prev_meta.as_ref()) {
            match capture.classify(meta) {
                Ok(found) => reason = found,
                Err(error) => {
                    return BuildReport::skipped(source, error.status(), &error.message())
                }
            }
        }
    }
    let migrate =
        hosts && (effective_rebuild || prev_meta.is_none() || reason.is_some() || stale_layout);
    let mut staged = staged_generation(
        cache_root,
        source,
        migrate
            || (effective_rebuild && active_existed)
            || pointer_invalid
            || (quarantined.is_some() && pointer_present),
    );
    let job = if let Some(stage) = staged.as_mut().filter(|_| migrate) {
        // This never matches an active file or any current.json pointer. The
        // normal purge sweep recognizes this numeric staging suffix.
        stage.temporary = stage.final_path.with_file_name("fts.sqlite.tmp.0.39");
        let intent = format!(
            "{:?}|{}|{}|{:?}|{}|{}|{}|{:?}",
            super::selection_digest(source),
            redactor.enabled(),
            redactor.patterns_sha256(),
            identity,
            projector_version(source.kind),
            effective_rebuild,
            must_purge,
            reason
        );
        let may_seed = !effective_rebuild
            && !must_purge
            && !stale_layout
            && active_existed
            && matches!(
                reason,
                Some(
                    "fallback_removed"
                        | "source_selection_changed"
                        | "fallback_rule_changed"
                        | "fallback_archive_changed"
                )
            );
        match migration::Job::start(
            config.origin.clone(),
            cache_root,
            source,
            &stage.temporary,
            may_seed.then_some(path.as_path()),
            &intent,
        ) {
            Ok(candidate) => Some(candidate),
            Err(reason) => {
                return BuildReport::skipped(
                    source,
                    "failed",
                    &format!("migration staging: {reason}"),
                )
            }
        }
    } else {
        None
    };
    let build_path = match &staged {
        Some(stage) => stage.temporary.clone(),
        None => path.clone(),
    };
    let jsonl_cut = staged
        .as_ref()
        .and_then(|_| revision::JsonlCut::take(config, source));
    let mut sealed_meta = None;
    let mut seal = if staged.is_some() && hosts && live.is_none() && jsonl_cut.is_none() {
        revision::physical(config, source)
    } else {
        None
    };
    let project = |host_rebuild: bool,
                   job: Option<&migration::Job>,
                   capture: &mut Option<opencode_snapshot::Capture>| match source
        .kind
    {
        SourceKind::Opencode => build_opencode(
            config,
            source,
            &build_path,
            host_rebuild,
            fallback,
            redactor,
            job,
            capture
                .as_mut()
                .ok_or_else(|| BuildError::Failed("missing source guard".into()))?,
        ),
        SourceKind::Codex | SourceKind::ClaudeCode | SourceKind::Workbuddy => build_jsonl(
            config,
            source,
            &build_path,
            host_rebuild,
            fallback,
            redactor,
            job,
            jsonl_cut.as_ref(),
        ),
        SourceKind::Dsh => build_dsh(
            config,
            source,
            &build_path,
            host_rebuild,
            fallback,
            redactor,
            job,
        ),
        SourceKind::Hermes => {
            build_hermes(config, source, &build_path, effective_rebuild, redactor)
        }
        SourceKind::Device => build_files(config, source, &build_path, effective_rebuild, redactor),
        SourceKind::Docs => build_docs(config, source, &build_path, effective_rebuild, redactor),
        SourceKind::Memfiles => {
            build_memfiles(config, source, &build_path, effective_rebuild, redactor)
        }
        SourceKind::HostInstr => {
            build_host_instr(config, source, &build_path, effective_rebuild, redactor)
        }
        SourceKind::Kb | SourceKind::Archive => Err(BuildError::Unsupported(
            "source kind is not indexed".to_string(),
        )),
    };
    let verify_archive = || {
        if let Some(held) = identity.as_ref() {
            let current = super::fallback::FallbackContext::prepare(config)
                .map_err(|_| BuildError::Failed("archive_access_changed".into()))?;
            if &current.identity() != held {
                return Err(BuildError::Failed("archive_access_changed".into()));
            }
        }
        Ok(())
    };
    let result =
        project(effective_rebuild || migrate, job.as_ref(), &mut live).and_then(|mut stats| {
            if !hosts || staged.is_none() {
                return Ok(stats);
            }
            if let Some(capture) = live.as_ref() {
                // Keep C0 and its authenticated prefix untouched until the
                // generation is published. Optimizing or checking a large FTS
                // can take longer than applying the actual input changes.
                capture.verify()?;
                return Ok(stats);
            }
            if let Some(cut) = &jsonl_cut {
                let conn = Connection::open_with_flags(
                    &build_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(failed)?;
                let meta = IndexMeta::load(&conn)
                    .map_err(failed)?
                    .ok_or_else(|| BuildError::Failed("missing staged metadata".into()))?;
                let pending = cut
                    .check(config, source, &meta)
                    .ok_or_else(|| BuildError::Failed("source_changed_during_build".into()))?;
                if let Some(detail) = stats.detail.as_mut() {
                    detail["catchup_pending"] = json!(pending);
                }
                sealed_meta = Some(meta);
                return Ok(stats);
            }
            for attempt in 0..=2 {
                if !config.still_current() {
                    return Err(BuildError::Failed("configuration_changed".into()));
                }
                let Some(now) = revision::physical(config, source) else {
                    return Err(BuildError::Failed("source_version_unavailable".into()));
                };
                if seal.as_ref() == Some(&now) {
                    return Ok(stats);
                }
                if attempt == 2 || seal.is_none() {
                    return Err(BuildError::Failed("source_changed_during_build".into()));
                }
                verify_archive()?;
                seal = Some(now);
                cost::counter("index.catchup_passes", 1);
                let fresh = project(false, None, &mut live)?;
                if let Some(job) = job.as_ref() {
                    job.reseal(&build_path)?;
                }
                stats.absorb(fresh);
            }
            Err(BuildError::Failed("source_changed_during_build".into()))
        });
    match result {
        Ok(mut stats) => {
            // Publish a staged generation before the vector stage: the vectors
            // builder resolves the index through the pointer, so it must see the
            // rebuilt file.
            if let Some(ref migration) = job {
                if !effective_rebuild {
                    stats.reason = reason.or(stats.reason);
                }
                if let Some(detail) = stats.detail.as_mut() {
                    detail["migration"] = migration.report();
                }
                if let Err(error) = migration.progress("validating") {
                    return BuildReport::skipped(source, "failed", &error);
                }
            }
            if !config.still_current() {
                return BuildReport::skipped(source, "failed", "configuration_changed");
            }
            let published = match &staged {
                Some(staged) => match publish_staged_generation(
                    cache_root,
                    source,
                    staged,
                    pointer_invalid,
                    must_purge,
                    quarantined.as_deref(),
                    job.as_ref(),
                    || {
                        if !config.still_current() {
                            return Err("configuration_changed".into());
                        }
                        if let Some(capture) = &live {
                            capture.verify().map_err(|e| e.message())?;
                            verify_archive().map_err(|e| e.message())?;
                        } else if let (Some(cut), Some(meta)) = (&jsonl_cut, &sealed_meta) {
                            cut.check(config, source, meta)
                                .ok_or_else(|| "source_changed_during_validation".to_string())?;
                        } else if hosts
                            && (seal.is_none() || revision::physical(config, source) != seal)
                        {
                            return Err("source_changed_during_validation".into());
                        }
                        Ok(())
                    },
                ) {
                    Ok(path) => path,
                    Err(error) => {
                        if job.is_none() {
                            let _ = std::fs::remove_file(&staged.temporary);
                        }
                        if !pointer_invalid && path.is_file() && job.is_none() {
                            mark_index_build_failed(&path);
                        }
                        cost::counter(
                            "manifest_parse_count",
                            crate::archive::thread_manifest_parse_count()
                                .saturating_sub(manifests_before)
                                .saturating_add(extra_manifest_parses),
                        );
                        return BuildReport {
                            source_id: source.source_id.clone(),
                            source_kind: source.kind.as_str().to_string(),
                            path: Some(path.to_string_lossy().to_string()),
                            status: "failed".to_string(),
                            rows: 0,
                            added: 0,
                            removed: 0,
                            rebuilt: false,
                            redacted_units: 0,
                            redacted_fields: 0,
                            duration_ms: started.elapsed().as_millis() as u64,
                            index_bytes: 0,
                            reason: None,
                            detail: None,
                            error: Some(error),
                            cost: recorder.finish(),
                        };
                    }
                },
                None => {
                    // Sweep any superseded generations that were previously
                    // held by readers on every successful incremental run
                    // too. When a redaction purge is owed, the debt is
                    // recorded BEFORE the sweep (a crash must never forget
                    // it) and the marker is cleared only after a complete
                    // sweep (`FIN-F01`).
                    let purge_outcome: Result<(), String> = (|| {
                        if must_purge && !pending_purge {
                            super::write_pending_redaction_purge(cache_root, &source.source_id)?;
                        }
                        if !must_purge {
                            return Ok(());
                        }
                        if !super::sweep_superseded_generations(
                            cache_root,
                            &source.source_id,
                            &path,
                        ) {
                            return Err("redaction_purge_blocked_by_reader".to_string());
                        }
                        super::clear_pending_redaction_purge(cache_root, &source.source_id)
                    })();
                    if let Err(error) = purge_outcome {
                        cost::counter(
                            "manifest_parse_count",
                            crate::archive::thread_manifest_parse_count()
                                .saturating_sub(manifests_before)
                                .saturating_add(extra_manifest_parses),
                        );
                        return BuildReport {
                            source_id: source.source_id.clone(),
                            source_kind: source.kind.as_str().to_string(),
                            path: Some(path.to_string_lossy().to_string()),
                            status: "failed".to_string(),
                            rows: 0,
                            added: 0,
                            removed: 0,
                            rebuilt: false,
                            redacted_units: 0,
                            redacted_fields: 0,
                            duration_ms: started.elapsed().as_millis() as u64,
                            index_bytes: 0,
                            reason: Some("redaction_changed".to_string()),
                            detail: None,
                            error: Some(error),
                            cost: recorder.finish(),
                        };
                    }
                    path.clone()
                }
            };
            path = published;
            if job.is_some() {
                if let Err(error) = migration::clear_published(&path) {
                    return BuildReport::skipped(source, "failed", &error);
                }
            }
            if let (Some(capture), Some(migration)) = (&mut live, job.as_ref()) {
                // At this point a crash always leaves a complete, queryable
                // generation. Reconcile against one later cut in a normal
                // SQLite transaction. Never overwrite the resume proof of a
                // private image with a cursor for different input.
                let published_ms = started.elapsed().as_millis() as u64;
                cost::counter("index.opencode_published_ms", published_ms);
                if capture.pending() {
                    let _phase = cost::phase("index.opencode_catchup");
                    cost::counter("index.catchup_passes", 1);
                    let fresh = (|| {
                        migration.progress("lexical").map_err(BuildError::Failed)?;
                        if !config.still_current() {
                            return Err(BuildError::Failed("configuration_changed".into()));
                        }
                        verify_archive()?;
                        build_opencode(
                            config, source, &path, false, fallback, redactor, None, capture,
                        )
                    })();
                    match fresh {
                        Ok(fresh) => stats.absorb(fresh),
                        Err(err) => {
                            let mut report = BuildReport::skipped(source, "failed", &err.message());
                            report.path = Some(path.to_string_lossy().into_owned());
                            report.rows = stats.rows;
                            report.rebuilt = stats.rebuilt;
                            report.duration_ms = started.elapsed().as_millis() as u64;
                            report.detail = Some(json!({"opencode":{"snapshot_published":true},
                                "migration":migration.report(),"catchup_pending":true}));
                            report.cost = recorder.finish();
                            return report;
                        }
                    }
                }
                capture.image = None;
                if let Some(detail) = stats.detail.as_mut() {
                    detail["migration"] = migration.report();
                    detail["opencode"]["published_ms"] = json!(published_ms);
                }
            }
            let index_bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            // Extracted before the vector stage: the vectors unchanged skip is
            // allowed only when this round changed nothing in the index (no
            // unit added, removed or rebuilt, no label rewritten) — a text-only
            // edit still lands here with `added > 0` and takes the full path.
            let labels_changed = stats
                .detail
                .as_ref()
                .and_then(|detail| detail.get("labels_changed"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let full_text_unchanged =
                stats.added == 0 && stats.removed == 0 && !stats.rebuilt && labels_changed == 0;
            let vector_report = match EmbeddingPlan::from_config(config) {
                Some(plan) => {
                    let _vectors = cost::phase("vectors");
                    super::vectors::build(config, source, &plan, full_text_unchanged)
                }
                None => super::vectors::VectorReport::skipped("embedding_not_configured"),
            };
            if let Some(ref migration) = job {
                if let Err(error) = migration.progress("lexical") {
                    return BuildReport::skipped(source, "failed", &error);
                }
            }
            if let (Some(capture), Some(detail)) = (&live, stats.detail.as_mut()) {
                let pending = capture.pending();
                detail["catchup_pending"] = json!(pending);
                detail["opencode"]["snapshot_published"] = json!(staged.is_some());
                cost::counter("index.opencode_catchup_pending", u64::from(pending));
            }
            if let (Some(cut), Some(meta), Some(detail)) =
                (&jsonl_cut, &sealed_meta, stats.detail.as_mut())
            {
                detail["catchup_pending"] = json!(cut.check(config, source, meta).unwrap_or(true));
                detail["snapshot_published"] = json!(true);
            }
            let vector_value = serde_json::to_value(&vector_report).unwrap_or(Value::Null);
            match stats.detail.as_mut() {
                Some(Value::Object(map)) => {
                    map.insert("vectors".into(), vector_value);
                }
                _ => {
                    let mut map = serde_json::Map::new();
                    map.insert("vectors".into(), vector_value);
                    stats.detail = Some(Value::Object(map));
                }
            }
            if let Some(moved) = &quarantined {
                if let Some(Value::Object(map)) = stats.detail.as_mut() {
                    map.insert(
                        "quarantined".into(),
                        json!(moved.to_string_lossy().to_string()),
                    );
                }
            }
            cost::counter(
                "manifest_parse_count",
                crate::archive::thread_manifest_parse_count()
                    .saturating_sub(manifests_before)
                    .saturating_add(extra_manifest_parses),
            );
            BuildReport {
                source_id: source.source_id.clone(),
                source_kind: source.kind.as_str().to_string(),
                path: Some(path.to_string_lossy().to_string()),
                status: if stats.rebuilt {
                    "built".to_string()
                } else if stats.added > 0 || stats.removed > 0 || labels_changed > 0 {
                    "updated".to_string()
                } else {
                    "unchanged".to_string()
                },
                rows: stats.rows,
                added: stats.added,
                removed: stats.removed,
                rebuilt: stats.rebuilt,
                redacted_units: stats.redacted_units,
                redacted_fields: stats.redacted_fields,
                duration_ms: started.elapsed().as_millis() as u64,
                index_bytes,
                reason: stats
                    .reason
                    .or(redaction_changed.then_some("redaction_changed"))
                    .or(stale_layout.then_some("index_schema_changed"))
                    .map(str::to_string),
                detail: stats.detail,
                error: None,
                cost: recorder.finish(),
            }
        }
        Err(error) => {
            if let Some(staged) = staged.as_ref().filter(|_| job.is_none()) {
                let _ = std::fs::remove_file(&staged.temporary);
            }
            if !pointer_invalid && staged.is_none() && path.is_file() {
                mark_index_build_failed(&path);
            }
            let index_bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            cost::counter(
                "manifest_parse_count",
                crate::archive::thread_manifest_parse_count()
                    .saturating_sub(manifests_before)
                    .saturating_add(extra_manifest_parses),
            );
            BuildReport {
                source_id: source.source_id.clone(),
                source_kind: source.kind.as_str().to_string(),
                path: Some(path.to_string_lossy().to_string()),
                status: error.status().to_string(),
                rows: 0,
                added: 0,
                removed: 0,
                rebuilt: false,
                redacted_units: 0,
                redacted_fields: 0,
                duration_ms: started.elapsed().as_millis() as u64,
                index_bytes,
                reason: None,
                detail: None,
                error: Some(error.message()),
                cost: recorder.finish(),
            }
        }
    }
}

/// A rebuild staged into a fresh immutable generation file (`V-10`).
struct StagedGeneration {
    /// `fts-g<N>.sqlite.tmp.<pid>.<seq>` while the build runs.
    temporary: PathBuf,
    /// `fts-g<N>.sqlite`, published only after `PRAGMA quick_check`.
    final_path: PathBuf,
    generation: u64,
}

/// Choose a staged generation for a rebuild over an existing database.
fn staged_generation(
    cache_root: &Path,
    source: &SourceConfig,
    requested: bool,
) -> Option<StagedGeneration> {
    if !requested {
        return None;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
    let generation = super::next_index_generation(cache_root, &source.source_id);
    let final_path = super::generation_index_path(cache_root, &source.source_id, generation);
    let file_name = final_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("fts-g{generation}.sqlite"));
    let sequence = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temporary =
        final_path.with_file_name(format!("{file_name}.tmp.{}.{sequence}", std::process::id()));
    Some(StagedGeneration {
        temporary,
        final_path,
        generation,
    })
}

/// `true` for the Windows errors a rename hits while a reader holds the target.
fn is_share_violation(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(5) | Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// Finalize and publish a staged rebuild, returning the path readers resolve.
///
/// The legacy `fts.sqlite` name is still preferred when no pointer exists and a
/// rename can replace it. A persistent reader (or an existing/corrupt pointer)
/// switches to an immutable generation plus an atomic `current.json`; superseded
/// files are swept (and MUST all be unlinked when a redaction purge is owed so
/// plaintext credentials never survive on disk, `INV-C7` / `FIN-F01`).
///
/// `must_purge` covers both a redaction policy change in this round and a
/// pending purge debt left by an earlier round. The debt is persisted BEFORE
/// the new generation becomes visible, so a crash between publish and sweep
/// leaves the marker for the next build; only a complete sweep clears it.
fn publish_staged_generation(
    cache_root: &Path,
    source: &SourceConfig,
    staged: &StagedGeneration,
    pointer_invalid: bool,
    must_purge: bool,
    quarantined: Option<&Path>,
    job: Option<&migration::Job>,
    verify: impl Fn() -> Result<(), String>,
) -> Result<PathBuf, String> {
    // Optimize the FTS5 b-trees after the bulk insert and prove the file is
    // readable before it becomes visible.
    {
        let conn = rusqlite::Connection::open(&staged.temporary)
            .map_err(|error| format!("staged index cannot be reopened: {error}"))?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(10));
        if !job.is_some_and(migration::Job::all_reused) {
            let _optimize = cost::phase("index.optimize");
            conn.execute_batch("INSERT INTO units(units) VALUES('optimize')")
                .map_err(|e| format!("cannot optimize staged FTS: {e}"))?;
        }
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let _check = cost::phase("index.quick_check");
        let check: String = conn
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .map_err(|error| format!("staged index quick_check failed: {error}"))?;
        if check != "ok" {
            return Err(format!("staged index failed quick_check: {check}"));
        }
    }
    if let Some(migration) = job {
        migration.publishing(staged.generation)?;
    }
    let legacy = super::index_path(cache_root, &source.source_id);
    let pointer_present = pointer_invalid
        || super::current_index_pointer(cache_root, &source.source_id)
            .ok()
            .flatten()
            .is_some();
    if must_purge {
        // Persist the purge debt before anything on disk changes: the marker
        // is the only memory of the plaintext generation a reader may still
        // hold once `current.json` moves (`FIN-F01`).
        super::write_pending_redaction_purge(cache_root, &source.source_id)?;
    }
    verify()?;
    // Preserve just this repair's corrupt artifact. A redaction purge always
    // overrides retention, including previously quarantined data.
    let recovery = quarantined.filter(|_| !must_purge);
    if !pointer_present {
        match std::fs::rename(&staged.temporary, &legacy) {
            Ok(()) => {
                let all_swept =
                    super::sweep_except_recovery(cache_root, &source.source_id, &legacy, recovery);
                if must_purge {
                    if !all_swept {
                        return Err("redaction_purge_blocked_by_reader".to_string());
                    }
                    super::clear_pending_redaction_purge(cache_root, &source.source_id)?;
                }
                return Ok(legacy);
            }
            Err(error) if is_share_violation(&error) => {}
            Err(error) => {
                return Err(format!(
                    "staged index cannot replace {}: {error}",
                    legacy.display()
                ))
            }
        }
    }
    if let Some(parent) = staged.final_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::rename(&staged.temporary, &staged.final_path).map_err(|error| {
        format!(
            "staged index cannot be published as {}: {error}",
            staged.final_path.display()
        )
    })?;
    let file_name = staged
        .final_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| "staged index has no file name".to_string())?;
    verify()?;
    super::write_index_pointer(cache_root, &source.source_id, staged.generation, &file_name)?;
    let all_swept =
        super::sweep_except_recovery(cache_root, &source.source_id, &staged.final_path, recovery);
    if must_purge {
        if !all_swept {
            return Err("redaction_purge_blocked_by_reader".to_string());
        }
        super::clear_pending_redaction_purge(cache_root, &source.source_id)?;
    }
    Ok(staged.final_path.clone())
}

/// Record a failed build in the index meta without touching the units. A
/// successful build rewrites meta and clears the flag.
fn mark_index_build_failed(path: &Path) {
    if let Ok(conn) = open_writable(path) {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('last_build_failed', '1')",
            [],
        );
    }
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Registration facts of one archive-fallback session (`archive_sessions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchiveRegistration {
    /// `FALLBACK_RULE_VERSION` that produced the rows.
    pub rule_version: Option<String>,
    /// Units the projection wrote (`None` on a row written before the column).
    pub projected_units: Option<u64>,
    /// Carrier-group fingerprint the projection read.
    pub carrier_fingerprint: Option<String>,
    /// Why a zero-row projection is final (`unretrievable_reason`), if known.
    pub unretrievable_reason: Option<String>,
}

/// Stable label of a registered session whose projection produced no rows: the
/// carrier holds the session metadata but no retrievable body (injected context,
/// an encrypted compaction, or a session created and never used).
pub const UNRETRIEVABLE_EMPTY_CARRIER: &str = "empty_carrier";

const INSERT_CONVERSATION: &str =
    "INSERT INTO conversation_units(rowid, doc_key, text_sha256, session_id, \
    message_id, ts, role, session_kind, title) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";

pub(crate) struct Writer<'a> {
    conn: &'a Connection,
    source_id: &'a str,
    redactor: &'a Redactor,
    added: u64,
    removed: u64,
    rebuilt: bool,
    /// `session_id` -> label already stored in `sessions`, so one build writes
    /// each session label once instead of once per unit. `None` means the
    /// session has no row yet. Seeded lazily from the index.
    titles: BTreeMap<String, Option<String>>,
    /// `doc_key`s inserted while `rebuilt` is true: the tables were just
    /// cleared, so neither a stored-digest probe nor a delete of the previous
    /// row can find anything, and both queries are skipped. Not a cache of the
    /// database — it is dropped the moment the tables stop being empty.
    job: Option<&'a migration::Job>,
    inserted_rebuilt: std::collections::HashSet<String>,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(conn: &'a Connection, source_id: &'a str, redactor: &'a Redactor) -> Self {
        Writer {
            conn,
            source_id,
            redactor,
            added: 0,
            removed: 0,
            rebuilt: false,
            titles: BTreeMap::new(),
            job: None,
            inserted_rebuilt: std::collections::HashSet::new(),
        }
    }

    /// The redactor this build writes with (used by the archive fallback, which
    /// writes `sessions` rows of its own).
    pub(crate) fn redactor(&self) -> &Redactor {
        self.redactor
    }

    fn remove_rows(&mut self, rows: Vec<(i64, String)>) -> rusqlite::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut delete_units = self
            .conn
            .prepare_cached("DELETE FROM units WHERE rowid = ?1")?;
        let mut delete_keys = self
            .conn
            .prepare_cached("DELETE FROM doc_keys WHERE doc_key = ?1")?;
        let mut delete_conversation = self
            .conn
            .prepare_cached("DELETE FROM conversation_units WHERE rowid = ?1")?;
        if let Some(job) = self.job {
            job.flush_conversations(self.conn)?;
            job.forget(&rows);
        }
        for (rowid, key) in rows {
            delete_units.execute([rowid])?;
            delete_keys.execute([key])?;
            delete_conversation.execute([rowid])?;
            self.removed += 1;
        }
        Ok(())
    }

    fn remove_doc_key(&mut self, key: &str) -> rusqlite::Result<()> {
        let rows = self.select_rows(
            "SELECT rowid, doc_key FROM doc_keys WHERE doc_key = ?1",
            params![key],
        )?;
        self.remove_rows(rows)
    }

    /// Drop rows of one message that the latest projection no longer produces
    /// (a text block replaced by a tool call, an output that vanished, or a row
    /// that stopped projecting at all — empty `keep`).
    ///
    /// Only `origin = 'live'` rows are matched: an archive-fallback row of the
    /// same session/message is evidence replayed from the archive, not something
    /// a live read is entitled to delete.
    fn prune_message(
        &mut self,
        session_id: &str,
        message_id: &str,
        keep: &[String],
    ) -> rusqlite::Result<u64> {
        let rows = self.select_rows(
            "SELECT rowid, doc_key FROM doc_keys \
             WHERE session_id = ?1 AND message_id = ?2 AND origin = 'live'",
            params![session_id, message_id],
        )?;
        let stale: Vec<(i64, String)> = rows
            .into_iter()
            .filter(|(_, key)| !keep.iter().any(|k| k == key))
            .collect();
        let removed = stale.len() as u64;
        self.remove_rows(stale)?;
        Ok(removed)
    }

    /// Drop the live rows of one session whose message the host no longer
    /// holds. Empty `host_ids` therefore removes every live row of the session —
    /// the whole-session-delete case, after which the archive fallback decides
    /// whether the session has evidence.
    fn remove_stale_session_rows(
        &mut self,
        session_id: &str,
        host_ids: &BTreeSet<String>,
    ) -> rusqlite::Result<u64> {
        let stale = self.indexed_live_rows(
            "SELECT rowid, doc_key, message_id FROM doc_keys \
             WHERE session_id = ?1 AND origin = 'live' AND message_id IS NOT NULL",
            params![session_id],
            host_ids,
        )?;
        let removed = stale.len() as u64;
        self.remove_rows(stale)?;
        Ok(removed)
    }

    /// The pre-004b reconcile, kept for the upgrade round: every indexed live
    /// row whose message the host table no longer holds.
    fn remove_stale_live_rows(&mut self, host_ids: &BTreeSet<String>) -> rusqlite::Result<u64> {
        let stale = self.indexed_live_rows(
            "SELECT rowid, doc_key, message_id FROM doc_keys \
             WHERE origin = 'live' AND message_id IS NOT NULL",
            [],
            host_ids,
        )?;
        let removed = stale.len() as u64;
        self.remove_rows(stale)?;
        Ok(removed)
    }

    fn indexed_live_rows(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        host_ids: &BTreeSet<String>,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut statement = self.conn.prepare(sql)?;
        let rows = statement.query_map(params, |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut stale: Vec<(i64, String)> = Vec::new();
        for row in rows {
            let (rowid, doc_key, message_id) = row?;
            if !host_ids.contains(&message_id) {
                stale.push((rowid, doc_key));
            }
        }
        Ok(stale)
    }

    fn remove_rel_path(&mut self, rel_path: &str) -> rusqlite::Result<()> {
        let rows = self.select_rows(
            "SELECT rowid, doc_key FROM doc_keys WHERE rel_path = ?1",
            params![rel_path],
        )?;
        self.remove_rows(rows)
    }

    fn select_rows(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut statement = self.conn.prepare(sql)?;
        let rows = statement.query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// Mirror the unit's session label into the narrow `sessions` table.
    ///
    /// `sessions` is the one-row-per-session label store: the short-term query
    /// path scans it (a term shorter than the trigram minimum cannot enter
    /// `MATCH`) and the build derives the `session_titles` FTS rows from it when
    /// a round changed the index (see [`rebuild_session_titles`]). A unit that
    /// carries no label (or only its session id as a fallback) never overwrites
    /// a real one. The label passed here is already redacted by [`Writer::insert`].
    fn remember_session_label(
        &mut self,
        session_id: &str,
        label: &str,
        session_kind: &'static str,
    ) -> rusqlite::Result<()> {
        let label = label.trim();
        if label.is_empty() || label == session_id {
            return Ok(());
        }
        let current = match self.titles.get(session_id) {
            Some(current) => current.clone(),
            None => {
                let current: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT title FROM sessions WHERE session_id = ?1",
                        [session_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .ok()
                    .flatten()
                    .filter(|title| !title.is_empty());
                self.titles.insert(session_id.to_string(), current.clone());
                current
            }
        };
        if current.as_deref() == Some(label) {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO sessions(session_id, title, session_kind) VALUES (?1, ?2, ?3) \
             ON CONFLICT(session_id) DO UPDATE SET title = excluded.title, \
             session_kind = excluded.session_kind",
            params![session_id, label, session_kind],
        )?;
        self.titles
            .insert(session_id.to_string(), Some(label.to_string()));
        Ok(())
    }

    /// The legacy digest describes searchable bytes, not all of the
    /// provenance carried alongside them (e.g. invocation IDs and sequence).
    /// Keep the on-disk format, comparing these fields in the same lookup.
    fn stored_match(
        &self,
        key: &str,
        digest: &str,
        unit: &Unit,
        hits: i64,
    ) -> rusqlite::Result<Option<bool>> {
        use rusqlite::OptionalExtension;
        self.conn
            .prepare_cached(
                "SELECT digest IS ?2 AND message_type IS ?3 AND part_type IS ?4
             AND part_ordinal IS ?5 AND message_seq IS ?6 AND agent IS ?7 AND model IS ?8
             AND tool_name IS ?9 AND call_id IS ?10 AND truncated IS ?11 AND redacted_fields IS ?12
             AND origin IS ?13 AND session_id IS ?14 AND message_id IS ?15 AND ts IS ?16
             AND kind IS ?17 AND rel_path IS ?18 FROM doc_keys WHERE doc_key = ?1",
            )?
            .query_row(
                params![
                    key,
                    digest,
                    unit.message_type,
                    unit.part_type,
                    unit.part_ordinal,
                    unit.message_seq,
                    unit.agent.as_deref().unwrap_or(""),
                    unit.model.as_deref().unwrap_or(""),
                    unit.tool_name.as_deref().unwrap_or(""),
                    unit.call_id.as_deref().unwrap_or(""),
                    unit.truncated,
                    hits,
                    unit.origin,
                    unit.session_id,
                    unit.locator_message_id(),
                    unit.timestamp_ms,
                    unit.kind,
                    unit.rel_path
                ],
                |row| row.get(0),
            )
            .optional()
    }

    pub(crate) fn insert(&mut self, unit: &Unit) -> rusqlite::Result<()> {
        // Mask before anything is hashed or written: the digest, the two sha
        // columns and every stored field must be computed from the masked text,
        // so a repeated build is a no-op and no table ever sees the original.
        let (title, title_hits) = self.redactor.redact(&unit.title);
        let (text, text_hits) = self.redactor.redact(&unit.text);
        self.remember_session_label(&unit.session_id, &title, unit.session_kind)?;
        // One locator render serves the key, the digest and the stored row.
        let locator_json = unit.locator.compact_json();
        let key = unit.doc_key_with(self.source_id, &locator_json);
        let digest = unit.doc_digest_with_locator(self.source_id, &text, &title, &locator_json);
        // After a rebuild the tables are empty: the stored-digest probe and the
        // previous-row delete cannot find anything, so both are skipped and the
        // in-memory `doc_key` set stands in for the database check. A key the
        // set already holds (a duplicate inside one rebuilt round, whose digest
        // may have changed) falls back to the exact stored-row comparison.
        if self.job.is_some() {
            if !self.try_reuse(
                unit,
                &key,
                &digest,
                &locator_json,
                &text,
                &title,
                i64::from(text_hits > 0) + i64::from(title_hits > 0),
            )? {
                self.insert_masked(
                    unit,
                    &key,
                    &digest,
                    &locator_json,
                    &text,
                    &title,
                    text_hits,
                    title_hits,
                )?;
            }
            return Ok(());
        }
        if self.rebuilt {
            if !self.inserted_rebuilt.contains(&key) {
                self.insert_masked(
                    unit,
                    &key,
                    &digest,
                    &locator_json,
                    &text,
                    &title,
                    text_hits,
                    title_hits,
                )?;
                self.inserted_rebuilt.insert(key);
                return Ok(());
            }
            let stored = self.stored_match(
                &key,
                &digest,
                unit,
                i64::from(text_hits > 0) + i64::from(title_hits > 0),
            )?;
            if stored == Some(true) {
                return Ok(());
            }
            self.remove_doc_key(&key)?;
            self.insert_masked(
                unit,
                &key,
                &digest,
                &locator_json,
                &text,
                &title,
                text_hits,
                title_hits,
            )?;
            return Ok(());
        }
        let stored = self.stored_match(
            &key,
            &digest,
            unit,
            i64::from(text_hits > 0) + i64::from(title_hits > 0),
        )?;
        if stored == Some(true) {
            return Ok(());
        }
        if stored.is_some() {
            // Only a stored previous row can be deleted; a fresh key pays no
            // probe-and-delete round trip.
            self.remove_doc_key(&key)?;
        }
        self.insert_masked(
            unit,
            &key,
            &digest,
            &locator_json,
            &text,
            &title,
            text_hits,
            title_hits,
        )?;
        Ok(())
    }

    /// Write one already-masked unit's rows (`units`, `doc_keys`, and the
    /// conversation mirror). Shared by the unchanged-digest skip logic in
    /// [`Writer::insert`].
    #[allow(clippy::too_many_arguments)]
    fn insert_masked(
        &mut self,
        unit: &Unit,
        key: &str,
        digest: &str,
        locator_json: &str,
        text: &str,
        title: &str,
        text_hits: u64,
        title_hits: u64,
    ) -> rusqlite::Result<()> {
        let (text, tool_input, tool_output) = match unit.kind {
            UNIT_KIND_TOOL_INPUT => (String::new(), text.to_string(), String::new()),
            UNIT_KIND_TOOL_OUTPUT => (String::new(), String::new(), text.to_string()),
            _ => (text.to_string(), String::new(), String::new()),
        };
        let field_hits = u64::from(text_hits > 0) + u64::from(title_hits > 0);
        let text_sha256 = sha256_hex(text.as_bytes());
        let mut insert_unit = self.conn.prepare_cached(
            "INSERT INTO units(text, tool_input, tool_output, session_id, message_id, \
             record_index, pointer, locator, rel_path, ts, role, kind, session_kind, title, range_len, \
             range_lines, range_sha256, row_sha256, origin) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        )?;
        insert_unit.execute(params![
            text,
            tool_input,
            tool_output,
            unit.session_id,
            unit.locator_message_id(),
            unit.locator.record_index.map(|value| value as i64),
            unit.locator.pointer,
            locator_json,
            unit.rel_path,
            unit.timestamp_ms,
            unit.role,
            unit.kind,
            unit.session_kind,
            title,
            unit.range_len as i64,
            unit.range_lines as i64,
            unit.range_sha256,
            unit.row_sha256,
            unit.origin,
        ])?;
        let rowid = self.conn.last_insert_rowid();
        let mut insert_key = self.conn.prepare_cached(
            "INSERT INTO doc_keys(doc_key, rowid, session_id, message_id, rel_path, digest, origin, ts, \
             kind, message_type, part_type, part_ordinal, message_seq, agent, model, tool_name, call_id, \
             index_sha256, redacted_fields, truncated) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        )?;
        insert_key.execute(params![
            key,
            rowid,
            unit.session_id,
            unit.locator_message_id(),
            unit.rel_path,
            digest,
            unit.origin,
            unit.timestamp_ms,
            unit.kind,
            unit.message_type,
            unit.part_type,
            unit.part_ordinal,
            unit.message_seq,
            unit.agent.as_deref().unwrap_or(""),
            unit.model.as_deref().unwrap_or(""),
            unit.tool_name.as_deref().unwrap_or(""),
            unit.call_id.as_deref().unwrap_or(""),
            text_sha256,
            field_hits as i64,
            if unit.truncated { 1i64 } else { 0i64 },
        ])?;
        if is_conversation_unit(unit) {
            // The hybrid semantic branch scans only this owned subset: it avoids
            // touching the tool-text payloads that dominate an FTS5 full scan.
            // `title` is denormalised here so the vector stage can read its
            // metadata without joining into the FTS5 table.
            if let Some(job) = self.job {
                job.queue_conversation(self.conn, rowid, key, &text_sha256, unit, title)?;
            } else {
                let mut insert_conversation = self.conn.prepare_cached(INSERT_CONVERSATION)?;
                insert_conversation.execute(params![
                    rowid,
                    key,
                    text_sha256,
                    unit.session_id,
                    unit.locator_message_id(),
                    unit.timestamp_ms,
                    unit.role,
                    unit.session_kind,
                    title,
                ])?;
            }
        }
        if let Some(job) = self.job {
            job.record(
                self.conn,
                rowid,
                text.len() + tool_input.len() + tool_output.len(),
                false,
            )?;
        }
        self.added += 1;
        Ok(())
    }

    fn reset(&mut self) -> rusqlite::Result<()> {
        if self.job.is_none() {
            self.conn.execute("DELETE FROM units", [])?;
            self.conn.execute("DELETE FROM doc_keys", [])?;
            self.conn.execute("DELETE FROM conversation_units", [])?;
        }
        self.conn.execute("DELETE FROM sessions", [])?;
        self.conn.execute("DELETE FROM session_titles", [])?;
        self.conn.execute("DELETE FROM archive_sessions", [])?;
        if self.job.is_some() {
            self.conn
                .execute("DELETE FROM meta WHERE key NOT GLOB 'migration_*'", [])?;
        } else {
            self.conn.execute("DELETE FROM meta", [])?;
        }
        self.titles.clear();
        self.inserted_rebuilt.clear();
        self.rebuilt = true;
        Ok(())
    }

    /// Remove only the archive-fallback rows of one session. Live rows of the
    /// same session (it reappeared in the live source) are never touched.
    pub(crate) fn remove_archive_session(&mut self, session_id: &str) -> rusqlite::Result<()> {
        if self.job.is_some() {
            return Ok(());
        }
        let rows = self.select_rows(
            "SELECT rowid, doc_key FROM doc_keys WHERE session_id = ?1 AND origin = 'archive'",
            params![session_id],
        )?;
        self.remove_rows(rows)?;
        // A label from the old projection cannot outlive that projection.
        // Keep labels already observed on live rows in this transaction.
        if !self.titles.contains_key(session_id) {
            self.conn.execute(
                "DELETE FROM sessions WHERE session_id = ?1 AND EXISTS \
                 (SELECT 1 FROM archive_sessions WHERE session_id = ?1)",
                params![session_id],
            )?;
        }
        Ok(())
    }

    /// True when the index already holds archive-fallback rows for a session.
    pub(crate) fn archive_rows_present(&self, session_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM doc_keys WHERE session_id = ?1 AND origin = 'archive')",
                params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value != 0)
            .unwrap_or(false)
    }

    /// Register a session the archive fallback now backs, together with the
    /// rule version that produced its rows, how many units it projected, and
    /// the carrier-group fingerprint the projection read from.
    ///
    /// A session whose projection is empty (`projected_units == 0`) is
    /// recorded as such **for that carrier state**, so the next run can skip
    /// re-reading its carrier while the evidence stays identical. A new
    /// capture changes the fingerprint and forces the session through the
    /// projector again even though the rule version is unchanged.
    pub(crate) fn remember_archive_session(
        &self,
        session_id: &str,
        projected_units: u64,
        carrier_fingerprint: &str,
        unretrievable_reason: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO archive_sessions(session_id, rule_version, projected_units, carrier_fingerprint, unretrievable_reason) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                super::FALLBACK_RULE_VERSION,
                projected_units as i64,
                carrier_fingerprint,
                unretrievable_reason
            ],
        )?;
        Ok(())
    }

    /// Registration facts of an archive-backed session; `None` when it is not
    /// registered at all. Old rows written before the bookkeeping columns
    /// existed read as all-`None` fields.
    pub(crate) fn archive_session_state(
        &self,
        session_id: &str,
    ) -> rusqlite::Result<Option<ArchiveRegistration>> {
        let mut statement = self.conn.prepare(
            "SELECT rule_version, projected_units, carrier_fingerprint, unretrievable_reason FROM archive_sessions WHERE session_id = ?1",
        )?;
        let mut rows = statement.query(params![session_id])?;
        match rows.next()? {
            Some(row) => {
                let rule_version: Option<String> = row.get(0)?;
                let units: Option<i64> = row.get(1)?;
                let carrier_fingerprint: Option<String> = row.get(2)?;
                let unretrievable_reason: Option<String> = row.get(3)?;
                Ok(Some(ArchiveRegistration {
                    rule_version,
                    projected_units: units.map(|value| value.max(0) as u64),
                    carrier_fingerprint,
                    unretrievable_reason,
                }))
            }
            None => Ok(None),
        }
    }

    /// Archive rows this session currently has in the index.
    pub(crate) fn archive_unit_count(&self, session_id: &str) -> rusqlite::Result<u64> {
        if let Some(job) = self.job {
            let seen = job.seen.borrow();
            return self
                .conn
                .prepare_cached(
                    "SELECT rowid FROM doc_keys WHERE session_id=?1 AND origin='archive'",
                )?
                .query_map([session_id], |r| r.get::<_, i64>(0))?
                .try_fold(0u64, |n, id| Ok(n + u64::from(seen.contains(&id?))));
        }
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM doc_keys WHERE session_id = ?1 AND origin = 'archive'",
                params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value.max(0) as u64)
    }

    /// Registered archive-only sessions that projected no rows, grouped by
    /// `unretrievable_reason` (a registration written without one reads as
    /// `unknown`).
    pub(crate) fn archive_unretrievable_counts(&self) -> rusqlite::Result<BTreeMap<String, u64>> {
        let mut statement = self.conn.prepare(
            "SELECT COALESCE(unretrievable_reason, 'unknown'), COUNT(*) \
             FROM archive_sessions WHERE COALESCE(projected_units, 0) = 0 \
             GROUP BY 1",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        rows.collect()
    }

    pub(crate) fn forget_archive_session(&self, session_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM archive_sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// Sessions the live scan currently backs with live rows.
    pub(crate) fn live_sessions(&self) -> rusqlite::Result<BTreeSet<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT DISTINCT session_id FROM doc_keys WHERE origin = 'live'")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    }

    /// Sessions the registry says are currently backed by archive rows.
    pub(crate) fn archive_sessions(&self) -> rusqlite::Result<BTreeSet<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT session_id FROM archive_sessions")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    }

    /// Sessions the live OpenCode source currently holds: rows the live scan
    /// indexed **plus** sessions whose rows produced no units (every message
    /// deleted, say) but whose `session_v2` row the live scan still refreshed
    /// into the `sessions` table. Registry entries are excluded — they are the
    /// archive-fallback sessions, never "live". A session that reappeared in
    /// the live source is covered by its live rows even while it is still
    /// registered (the registry is cleaned up in the same pass).
    pub(crate) fn opencode_live_sessions(&self) -> rusqlite::Result<BTreeSet<String>> {
        let registered = self.archive_sessions()?;
        let mut live = self.live_sessions()?;
        let mut statement = self.conn.prepare("SELECT session_id FROM sessions")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for session in rows {
            let session = session?;
            if !registered.contains(&session) {
                live.insert(session);
            }
        }
        Ok(live)
    }
}

/// The units the hybrid semantic branch may embed and scan: user/assistant
/// conversation text only. Tool inputs and outputs stay lexical.
fn is_conversation_unit(unit: &Unit) -> bool {
    unit.kind == UNIT_KIND_TEXT && matches!(unit.role, ROLE_USER | ROLE_ASSISTANT)
}

/// True when a stored freshness snapshot may stand in for a fresh probe: every
/// kind was decided and none of them was `stale` or `unknown`.
fn kind_stats_clean(
    stats: &std::collections::BTreeMap<String, super::freshness::KindStat>,
) -> bool {
    !stats.is_empty()
        && stats.values().all(|stat| {
            stat.state != super::freshness::STATE_STALE
                && stat.state != super::freshness::STATE_UNKNOWN
        })
}

/// The comparison [`finish_counts`]'s label sync performs, read-only: the
/// unchanged probes decline (and let the regular round write the repair) when
/// `session_titles` no longer mirrors `sessions`. A query failure counts as a
/// drift.
fn session_titles_in_sync(conn: &Connection) -> bool {
    let wanted: std::collections::BTreeSet<(String, String)> = match (|| {
        let mut statement = conn.prepare(
            "SELECT session_id, title FROM sessions \
              WHERE title IS NOT NULL AND title <> ''",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()
    })() {
        Ok(wanted) => wanted,
        Err(_) => return false,
    };
    let current: std::collections::BTreeSet<(String, String)> = match (|| {
        let mut statement = conn.prepare("SELECT session_id, title FROM session_titles")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?;
        rows.collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()
    })() {
        Ok(current) => current,
        Err(_) => return false,
    };
    wanted == current
}

/// [`Writer::opencode_live_sessions`] against a read-only connection (the
/// unchanged probe path never builds a `Writer`).
fn opencode_probe_live_sessions(
    conn: &Connection,
) -> rusqlite::Result<std::collections::BTreeSet<String>> {
    let mut live = std::collections::BTreeSet::new();
    {
        let mut statement =
            conn.prepare("SELECT DISTINCT session_id FROM doc_keys WHERE origin = 'live'")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            live.insert(row?);
        }
    }
    let registered: std::collections::BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT session_id FROM archive_sessions")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    {
        let mut statement = conn.prepare("SELECT session_id FROM sessions")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let session = row?;
            if !registered.contains(&session) {
                live.insert(session);
            }
        }
    }
    Ok(live)
}

/// Distinct sessions of live doc rows (the unit-backed live set), read-only.
fn opencode_probe_unit_backed(
    conn: &Connection,
) -> rusqlite::Result<std::collections::BTreeSet<String>> {
    let mut statement =
        conn.prepare("SELECT DISTINCT session_id FROM doc_keys WHERE origin = 'live'")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

/// The finalize queries.
///
/// Both read the **narrow** `doc_keys` table (the newest time through its `ts`
/// index): `COUNT(*)` / `MAX(ts)` over the FTS5 table would read every unit body
/// on every round (~3 GB for the OpenCode source). The regression suite asserts
/// these statements' plans never touch `units`.
///
/// `COUNT(*)` rather than a running counter on purpose: rows can disappear from
/// the index without going through the writer (a lost-rows recovery, a damaged
/// file), and the reported number has to describe what is actually there.
pub const COUNT_UNITS_SQL: &str = "SELECT COUNT(*) FROM doc_keys";
pub const NEWEST_UNIT_TS_SQL: &str = "SELECT COALESCE(MAX(ts), 0) FROM doc_keys";

/// Close one build: the values `meta` and `coverage` report, without reading
/// a single FTS5 row.
///
/// The values keep their meaning: the number of units in the index, the newest
/// unit timestamp inside it (0 when no unit carries a time), and the redaction
/// bookkeeping summed from the same narrow table.
struct FinalCounts {
    rows: u64,
    newest_unit_ts: i64,
    /// Index-wide redaction bookkeeping, summed from the narrow `doc_keys`
    /// table: units with at least one masked field, and the number of field
    /// values masked. Removing a row removes its contribution.
    redacted_units: u64,
    redacted_fields: u64,
}

/// The newest-unit-time floor a build must not fall below.
fn newest_floor(previous: Option<&IndexMeta>) -> i64 {
    previous.map(|meta| meta.newest_unit_ts).unwrap_or(0)
}

fn finish_counts(conn: &Connection, floor: i64) -> rusqlite::Result<FinalCounts> {
    // The label index is a pure function of `sessions`: one FTS row per labelled
    // session. Comparing the two small tables (one pass each, no write) and
    // rewriting only on a real difference keeps a 300-unit session at one label
    // row, makes a rename a single pass, leaves a round that changed nothing free
    // of writes, and can never drift from the state a rebuild would produce.
    sync_session_titles(conn)?;
    // One pass over the narrow table answers all four finalize numbers
    // (`COUNT(*)`, `MAX(ts)` and the two redaction sums were three separate
    // scans before). The values keep their exact former definitions.
    let (rows, newest_unit_ts, redacted_units, redacted_fields) = conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(ts), 0), \
                COALESCE(SUM(CASE WHEN redacted_fields > 0 THEN 1 ELSE 0 END), 0), \
                COALESCE(SUM(redacted_fields), 0) \
         FROM doc_keys",
        [],
        |row| {
            Ok((
                row.get::<_, i64>(0)?.max(0) as u64,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    Ok(FinalCounts {
        rows,
        // Monotonic guard: the reported newest time never goes backwards. A row
        // deleted since the last build can leave it above the current maximum;
        // that over-report is bounded by the newest row this index ever held and
        // is accepted (README). It also means a narrow `ts` that a downgraded
        // writer left at 0 can never make the number regress.
        newest_unit_ts: newest_unit_ts.max(floor),
        redacted_units: redacted_units.max(0) as u64,
        redacted_fields: redacted_fields.max(0) as u64,
    })
}

/// Make `session_titles` equal `sessions` (the label source of truth).
///
/// One labelled FTS row per session, in `session_id` order so two builds write
/// the same content. Returns whether anything was rewritten.
fn sync_session_titles(conn: &Connection) -> rusqlite::Result<bool> {
    use std::collections::BTreeSet;
    let wanted: BTreeSet<(String, String)> = {
        let mut statement = conn.prepare(
            "SELECT session_id, title FROM sessions \
              WHERE title IS NOT NULL AND title <> ''",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<BTreeSet<_>>>()?
    };
    let current: BTreeSet<(String, String)> = {
        let mut statement = conn.prepare("SELECT session_id, title FROM session_titles")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?;
        rows.collect::<rusqlite::Result<BTreeSet<_>>>()?
    };
    if wanted == current {
        return Ok(false);
    }
    conn.execute("DELETE FROM session_titles", [])?;
    let mut insert = conn
        .prepare("INSERT INTO session_titles(title_text, session_id, title) VALUES (?1, ?2, ?3)")?;
    for (session_id, title) in &wanted {
        insert.execute(params![title, session_id, title])?;
    }
    Ok(true)
}

/// Why the stored index cannot be reused, or `None` when it can.
///
/// `projector_version_changed` is reported verbatim by `index`: a projection fix
/// changes which text an index contains, so an index built by older rules is not
/// merely smaller, it can be missing whole channels.
///
/// The archive-fallback rule version and the archive root join the identity: a
/// rule change means existing archive rows were built by other rules, and a
/// different archive root means they address other evidence. An inventory
/// fingerprint change is deliberately **not** a rebuild (new evidence is
/// applied incrementally).
fn rebuild_reason(
    previous: Option<&IndexMeta>,
    source: &SourceConfig,
    fallback: Option<&FallbackIdentity>,
    redactor: &Redactor,
) -> Option<&'static str> {
    let meta = previous?;
    if meta.schema_version != INDEX_SCHEMA_VERSION
        || (meta.source_id.is_empty() && meta.source_root.is_empty())
    {
        // The second shape is the marker-only meta a layout migration commits
        // before the rebuild that fills it: its version is current but it has no
        // source identity yet.
        return Some("index_schema_changed");
    }
    // Redaction is part of the content identity: rows written without it (or
    // with another pattern set) may hold plaintext and cannot be reused.
    if meta.redaction_enabled != redactor.enabled()
        || meta.redaction_patterns_sha256 != redactor.patterns_sha256()
    {
        return Some("redaction_changed");
    }
    if meta.source_id != source.source_id
        || meta.source_kind != source.kind.as_str()
        || meta.source_root != source.root
    {
        return Some("source_identity_changed");
    }
    if meta.projector_version != projector_version(source.kind) {
        return Some("projector_version_changed");
    }
    if !super::selection_matches(meta, source) {
        return Some("source_selection_changed");
    }
    if fallback.is_none() && meta.fallback.is_some() {
        return Some("fallback_removed");
    }
    if let Some(fallback) = fallback {
        if let Some(reason) = fallback.rebuild_reason(previous) {
            return Some(reason);
        }
    }
    None
}

/// Identity of the archive fallback for one build: resolved once per `index`
/// run from the configuration, passed to every builder.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackIdentity {
    pub rule_version: &'static str,
    /// Archive runtime root (empty when no archive source is configured).
    pub archive_root: String,
    /// Manifest-set fingerprint of the archive at preparation time.
    pub inventory_fingerprint: String,
}

impl FallbackIdentity {
    /// The rebuild decision against a stored meta. `Some` when existing archive
    /// rows were built by other rules or address other evidence. `None` —
    /// including "archive just configured, index has none yet" — updates
    /// incrementally.
    fn rebuild_reason(&self, previous: Option<&IndexMeta>) -> Option<&'static str> {
        let stored = &previous?.fallback;
        let stored = stored.as_ref()?;
        if self.archive_root.is_empty() {
            return Some("fallback_removed");
        }
        if stored.rule_version != self.rule_version {
            return Some("fallback_rule_changed");
        }
        if stored.archive_root != self.archive_root {
            return Some("fallback_archive_changed");
        }
        None
    }
}

// ---------------------------------------------------------------------------
// OpenCode (`session_message`, SQLite V2)
// ---------------------------------------------------------------------------

struct SessionRow {
    title: String,
    session_kind: &'static str,
}

/// The side table plus the optional columns it actually carries.
#[derive(Clone, Copy)]
struct PartsSource<'a> {
    db: &'a Connection,
    columns: session_parts::Columns,
}

/// One buffered `session_message` row: `(id, session_id, time_created, data,
/// type, seq)`. `seq` is `0` when the host schema has no such column.
type OpencodeRow = (String, String, i64, Vec<u8>, String, i64);

/// A host row that is still there but cannot project into units — NULL `data`,
/// above the per-record ceiling, or a body the projector turns into nothing
/// (`content: []`, an empty text block, invalid JSON).
///
/// A rebuild skips such a row entirely, so a round that sees it must drop the
/// live units the index still holds for that message. Otherwise an in-place
/// emptying leaves units that a rebuild never produces, and the index stops
/// being equivalent to a rebuild for good.
///
/// `oversize` separates the rows that feed `skipped_oversize` (the ceiling) from
/// a NULL body, which was never counted there.
struct SkippedRow {
    session_id: String,
    message_id: String,
    oversize: bool,
}

/// The tail read: the rows above `max_rowid`, the sessions they touch, and the
/// rows that cannot project.
type TailRead = (Vec<OpencodeRow>, BTreeSet<String>, Vec<SkippedRow>);

/// One session read: the message ids the host holds, the rows to project, and
/// the rows that cannot project.
type SessionRead = (BTreeSet<String>, Vec<OpencodeRow>, Vec<SkippedRow>);

/// Sessions a rolling reconcile pass visits over one day of 30-minute rounds.
///
/// The slice size is `ceil(sessions / OPENCODE_RECONCILE_ROUNDS)`, so one pass
/// costs about 1/48 of the corpus whatever the corpus size, and a full rotation
/// takes `ceil(sessions / slice)` rounds. A rotation is therefore bounded by 48
/// rounds (24 h) once the corpus holds at least 48 sessions; a smaller corpus
/// rotates in as many rounds as it has sessions. The bound is reported by every
/// round (`detail.opencode.window_rounds`).
pub const OPENCODE_RECONCILE_ROUNDS: u64 = 48;

/// The channel a unit occupies inside its part. `text` and `reasoning` share
/// the FTS text column but are different part types; tool input/output share
/// the part and differ here.
fn unit_channel(unit: &Unit) -> &'static str {
    match unit.kind {
        UNIT_KIND_TOOL_INPUT => "tool_input",
        UNIT_KIND_TOOL_OUTPUT => "tool_output",
        UNIT_KIND_REASONING => "text",
        _ => "text",
    }
}

/// Projection identity, used to merge inline and side-table views of the same
/// part without ever collapsing a text part and a reasoning part that share an
/// ordinal.
fn unit_identity(unit: &Unit) -> (i64, &'static str, &'static str) {
    (unit.part_ordinal, unit.part_type, unit_channel(unit))
}

fn opencode_message_role(message_type: &str) -> &'static str {
    match message_type {
        "user" => ROLE_USER,
        "assistant" => ROLE_ASSISTANT,
        "synthetic" => ROLE_SYNTHETIC,
        _ => ROLE_SYSTEM,
    }
}

fn inline_part_type(item: &Value, outcome: &PartOutcome) -> &'static str {
    match outcome {
        PartOutcome::Thinking { .. } => "reasoning",
        PartOutcome::Text { is_tool: true, .. } => "tool",
        PartOutcome::Text { .. } => "text",
        _ => match item.get("type").and_then(Value::as_str) {
            Some("tool") => "tool",
            Some("reasoning") => "reasoning",
            _ => "text",
        },
    }
}

fn static_part_type(value: &str) -> &'static str {
    match value {
        "tool" => "tool",
        "reasoning" => "reasoning",
        _ => "text",
    }
}

pub(crate) fn message_agent_model(value: &Value) -> (Option<String>, Option<String>) {
    let agent = value
        .get("agent")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let model = value.get("model").map(|model| match model {
        Value::String(text) => text.clone(),
        other => crate::recall::port::project::compact_json(other),
    });
    (agent, model)
}

fn tool_call_id(block: &Value) -> Option<String> {
    block
        .get("callID")
        .or_else(|| block.get("call_id"))
        .or_else(|| block.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Project buffered `session_message` rows into live units (the shared body
/// of the watermark scan and the stage-2 S5 rework-2 targeted rescan).
///
/// A row that no longer projects — invalid JSON, a non-object body, or a body
/// whose projection is empty (`content: []`, an empty text block) — drops the
/// live units the index still holds for that message. The host still holds the
/// row, so the id-set reconcile ([`Writer::remove_stale_session_rows`]) cannot
/// see it; without this prune an in-place emptying would leave units forever.
///
/// Inline `content[]` wins per `(ordinal, part_type)`; the side table
/// fills only the identities inline does not produce. This keeps the historic
/// text projection stable while adding the tool/reasoning parts the sidecar
/// holds for the same messages.
#[allow(clippy::too_many_arguments)]
fn project_opencode_buffer(
    parts_db: Option<PartsSource<'_>>,
    source: &SourceConfig,
    sessions: &BTreeMap<String, SessionRow>,
    rel_path: &str,
    buffered: Vec<OpencodeRow>,
    writer: &mut Writer<'_>,
) -> Result<(), BuildError> {
    for (message_id, session_id, time_created, data, message_type, message_seq) in buffered {
        let parsed = serde_json::from_slice::<Value>(&data).ok();
        let value = match parsed {
            Some(value) if value.is_object() => value,
            // Invalid JSON and a non-object body both project to nothing.
            _ => {
                drop_units(writer, &session_id, &message_id)?;
                cost::counter("index.opencode_unprojectable_rows", 1);
                continue;
            }
        };
        let Some(session) = sessions.get(&session_id) else {
            drop_units(writer, &session_id, &message_id)?;
            continue;
        };
        let title = session.title.clone();
        let session_kind = session.session_kind;
        let row_sha256 = sha256_hex(&data);
        let (agent, model) = message_agent_model(&value);
        let mut units = opencode_units(
            &session_id,
            &message_id,
            &title,
            session_kind,
            rel_path,
            time_created,
            &message_type,
            &row_sha256,
            &value,
            message_seq,
            agent.as_deref(),
            model.as_deref(),
        );
        let mut identities: BTreeSet<(i64, &'static str, &'static str)> =
            units.iter().map(unit_identity).collect();
        if let Some(parts) = parts_db {
            let db = parts.db;
            let cols = parts.columns;
            let mut sidecar_seen: BTreeSet<(i64, String)> = BTreeSet::new();
            let mut duplicates: BTreeSet<(i64, String)> = BTreeSet::new();
            session_parts::visit_message(
                db,
                cols,
                &session_id,
                &message_id,
                session_parts::Policy::All,
                |part| {
                    let identity = (part.ordinal, part.part_type.clone());
                    if !sidecar_seen.insert(identity.clone()) {
                        // The live schema's primary key makes this impossible;
                        // a variant/corrupt schema fails closed instead of
                        // letting `row_sha256` depend on row order.
                        duplicates.insert(identity);
                        return true;
                    }
                    let part_units = opencode_part_units(
                        &session_id,
                        &message_id,
                        &title,
                        session_kind,
                        rel_path,
                        time_created,
                        &part,
                        &message_type,
                        message_seq,
                        agent.as_deref(),
                        model.as_deref(),
                    );
                    // The input and output refs authenticate the *whole* tool
                    // projection. Never retain just the obsolete output of a
                    // sidecar if the inline block superseded its input.
                    if part.part_type == "tool"
                        && identities.contains(&(part.ordinal, "tool", "tool_input"))
                    {
                        cost::counter(
                            "index.opencode_inline_side_conflicts",
                            part_units.len() as u64,
                        );
                        return true;
                    }
                    for unit in part_units {
                        // Inline text is authoritative only for the same
                        // identity. A sidecar text part at an ordinal the
                        // inline array does not have is still a distinct part.
                        let key = unit_identity(&unit);
                        if identities.contains(&key) {
                            cost::counter("index.opencode_inline_side_conflicts", 1);
                            continue;
                        }
                        identities.insert(key);
                        units.push(unit);
                    }
                    true
                },
            )
            .map_err(|error| BuildError::Failed(error.to_string()))?;
            if !duplicates.is_empty() {
                cost::counter(
                    "index.opencode_duplicate_part_identity",
                    duplicates.len() as u64,
                );
                units.retain(|unit| {
                    !duplicates.contains(&(unit.part_ordinal, unit.part_type.to_string()))
                });
            }
        }
        if units.is_empty() {
            drop_units(writer, &session_id, &message_id)?;
            cost::counter("index.opencode_unprojectable_rows", 1);
            continue;
        }
        let mut keys = Vec::with_capacity(units.len());
        for unit in &units {
            keys.push(unit.doc_key(&source.source_id));
            writer
                .insert(unit)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
        }
        writer
            .prune_message(&session_id, &message_id, &keys)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
    }
    Ok(())
}

/// Apply [`drop_units`] to the rows a host read skipped before projection (NULL
/// `data`, above the ceiling). They are counted as unprojectable here so the
/// counter covers both halves of the same rule.
fn drop_unprojectable(writer: &mut Writer<'_>, rows: &[SkippedRow]) -> Result<(), BuildError> {
    for row in rows {
        drop_units(writer, &row.session_id, &row.message_id)?;
        cost::counter("index.opencode_unprojectable_rows", 1);
    }
    Ok(())
}

/// Drop the units one message the host still holds no longer projects. A
/// cleared table (`writer.rebuilt`) holds nothing to prune: the per-message
/// key lookups are skipped entirely.
fn drop_units(
    writer: &mut Writer<'_>,
    session_id: &str,
    message_id: &str,
) -> Result<(), BuildError> {
    // A cleared table (`writer.rebuilt`) holds nothing to prune: the
    // per-message key lookups are skipped entirely.
    if !writer.rebuilt {
        let removed = writer
            .prune_message(session_id, message_id, &[])
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        if removed > 0 {
            cost::counter("index.opencode_unprojectable_units_removed", removed);
        }
    }
    Ok(())
}

/// The read-only unchanged probe of the OpenCode round (§B "skip" fast path).
///
/// Every check the in-transaction `unchanged` mode performs is re-verified
/// here against a read-only index connection, **before** `fts.sqlite` is opened
/// writable; the probe fires only when the round it replaces would have written
/// nothing:
///
/// * stored identity and redaction projector facts match (`rebuild_reason`
///   answers `None`),
/// * the watermark is current-generation with a tail pointer, no narrow relabel
///   is pending, and `MAX(rowid)` did not regress,
/// * the host stamp matches the watermark with the rotation closed
///   (`quiet_rounds >= reconcile_window`) and the `session_part` tail pointer
///   still names the host's rightmost part row,
/// * the archive fallback recorded the inventory the run prepared
///   (`fallback_unchanged`) and read-only synthesis reproduces its report,
/// * and the freshness snapshot passes the `V-6` guard: the configuration is
///   unchanged, no kind was `stale` or `unknown` when it was taken, and it is
///   younger than [`FRESHNESS_MAX_AGE_MS`]. An older or previously dirty
///   snapshot sends the round through the regular path, which re-runs
///   [`super::freshness::compute_opencode`].
///
/// `Ok(None)` = take the regular round. The returned stats carry exactly the
/// values the regular unchanged round reports (`rows`, redaction bookkeeping and
/// the `detail` block read from the stored meta), so the report — and the index
/// digest behind it — are identical, minus the writes.
#[allow(clippy::too_many_arguments)]
fn opencode_unchanged_probe(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    stamp: Option<&HostStamp>,
    host_max_rowid: i64,
    ts_column: &str,
    host_part_rowid: Option<i64>,
    fallback: Option<&super::fallback::FallbackContext>,
    redactor: &Redactor,
) -> Result<Option<Stats>, BuildError> {
    let Some(stamp) = stamp else {
        return Ok(None);
    };
    let Ok(conn) =
        Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        // No readable index yet (first build, quarantine): regular round.
        return Ok(None);
    };
    let Ok(Some(meta)) = IndexMeta::load(&conn) else {
        return Ok(None);
    };
    // A failed build must run the regular round: it is what rewrites `meta`
    // and clears the failure flag.
    if meta.last_build_failed {
        return Ok(None);
    }
    let identity = fallback.map(|context| context.identity());
    if !super::fallback::registry_valid(&conn, &meta)
        || rebuild_reason(Some(&meta), source, identity.as_ref(), redactor).is_some()
    {
        return Ok(None);
    }
    let watermark: SqliteWatermark =
        match serde_json::from_value::<SqliteWatermark>(meta.watermark.clone()) {
            Ok(watermark) => watermark,
            Err(_) => return Ok(None),
        };
    // The in-transaction unchanged rule: current generation, matching clock
    // column, a tail pointer (not the pre-004b upgrade state), a closed
    // rotation, and a host stamp that still matches.
    if watermark.generation != SCHEMA_SQLITE_V2
        || watermark.ts_column != ts_column
        || watermark.max_rowid.is_none()
    {
        return Ok(None);
    }
    if watermark.quiet_rounds < watermark.reconcile_window || !stamp.matches(&watermark) {
        return Ok(None);
    }
    // The part tail pointer must still name the host's rightmost part row: the
    // stamp covers `session_part` writes too (one file), so this is a
    // belt-and-braces check; a mismatch only costs one regular round and
    // self-heals there.
    if watermark.part_max_rowid != host_part_rowid {
        return Ok(None);
    }
    if Some(host_max_rowid) != watermark.max_rowid {
        // Any tail append or rowid regression must go through the regular round.
        return Ok(None);
    }
    // A pending narrow relabel means sessions must be re-projected.
    match super::narrow_relabel_sessions(&conn) {
        Ok(relabel) if relabel.is_empty() => {}
        _ => return Ok(None),
    }
    // A pending narrow repair must land through a writable round.
    if super::narrow_repair_pending(&conn) {
        return Ok(None);
    }
    // The label sync the finalize performs must have nothing to do either.
    if !session_titles_in_sync(&conn) {
        return Ok(None);
    }
    // `V-6` freshness guard: only a young, clean snapshot taken under the same
    // configuration may stand in for a fresh probe.
    if !kind_stats_clean(&meta.kind_stats) {
        return Ok(None);
    }
    let stored_freshness_sha: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [super::freshness::FRESHNESS_CONFIG_KEY],
            |row| row.get(0),
        )
        .ok();
    if stored_freshness_sha.as_deref()
        != Some(super::freshness::config_fingerprint(&config.freshness).as_str())
    {
        return Ok(None);
    }
    let now = super::now_ms();
    if now < meta.built_at_ms
        || now.saturating_sub(meta.built_at_ms) >= super::freshness::FRESHNESS_MAX_AGE_MS
    {
        return Ok(None);
    }
    // `fallback_unchanged`: the stored fallback meta must be exactly what this
    // run's context would write again.
    let archive_report = match fallback {
        None => {
            if meta.fallback.is_some() {
                // A stale registry row the regular round clears.
                return Ok(None);
            }
            None
        }
        Some(context) => {
            if !context.inventory_current(&meta) {
                return Ok(None);
            }
            let live_sessions = match opencode_probe_live_sessions(&conn) {
                Ok(live_sessions) => live_sessions,
                Err(_) => return Ok(None),
            };
            let unit_backed = match opencode_probe_unit_backed(&conn) {
                Ok(unit_backed) => unit_backed,
                Err(_) => return Ok(None),
            };
            let report = match context.unchanged_report_opencode(
                &conn,
                source,
                &live_sessions,
                &unit_backed,
            ) {
                Ok(Some(report)) => report,
                Ok(None) | Err(_) => return Ok(None),
            };
            let archive_count_matches = meta
                .fallback
                .as_ref()
                .map(|stored| stored.archive_only_sessions == report.archive_only_sessions)
                .unwrap_or(false);
            if context.available() && !archive_count_matches {
                return Ok(None);
            }
            Some((context, report))
        }
    };

    // The report values, read from the stored meta.
    let _finalize = cost::phase("finalize");
    let session_count: u64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|value| value.max(0) as u64)
        .unwrap_or(0);
    let mut detail = json!({
        "ts_column": ts_column,
        "max_rowid": host_max_rowid,
        "max_ts": watermark.max_ts,
        "sessions": session_count,
        "opencode": {
            "mode": "unchanged",
            "tail_rows": 0,
            "tail_sessions": 0,
            "reconcile_sessions": 0,
            "reconcile_rows": 0,
            "slice_sessions": 0,
            "stale_rows_removed": 0,
            // The guarantee: a session is verified again at most this many rounds
            // after its last verification (`ceil(sessions / slice)`).
            "window_rounds": watermark.reconcile_window,
            "round": watermark.reconcile_round,
            "oldest_rounds": watermark.reconcile_window,
            "rotation_open": watermark.quiet_rounds < watermark.reconcile_window,
            "cursor": watermark.reconcile_cursor.clone(),
        },
    });
    if meta.skipped_oversize > 0 {
        detail["skipped_oversize"] = json!(meta.skipped_oversize);
    }
    // A clean snapshot has no confirmed-stale kind, so `stale_kinds` stays
    // absent — exactly what a fresh compute on an unchanged source produces.
    if let Some((context, report)) = &archive_report {
        detail["archive"] = context.detail(report, None);
    }
    Ok(Some(Stats {
        rows: meta.rows,
        added: 0,
        removed: 0,
        rebuilt: false,
        redacted_units: meta.redacted_units,
        redacted_fields: meta.redacted_fields,
        reason: None,
        detail: Some(detail),
    }))
}

/// One round of the OpenCode live index.
///
/// # What a round reads (implementation-004b)
///
/// The batch replaces the full passes a round used to make (`SELECT COUNT(*)`
/// and `SELECT MAX(<ts>)` over `session_message`, plus the whole primary-key set
/// for deletion detection) with three bounded reads:
///
/// * **the source stamp** — `size`, `mtime` and file identity of `opencode.db`
///   and `opencode.db-wal`, plus the WAL's checkpoint counter and salts. When
///   neither file moved since the last round, the source holds what the index
///   holds, so the round skips the live scan **and** the rolling reconcile: no
///   table is read, no cursor advances, `status = unchanged`
///   (`index.opencode_unchanged = 1`).
/// * **the tail** — `MAX(rowid)` is an index dive into the rowid btree; the new
///   rows are those above the recorded `max_rowid`, read in rowid order. A row
///   appended to an idle session is visible in the same round.
/// * **the rolling slice** — `ceil(sessions / 48)` sessions, taken in a
///   deterministic order after the recorded cursor, are read through the host's
///   `session_id` index and compared message by message. This is the path that
///   sees an in-place update whose clock did not move, a row deleted without
///   leaving anything above the tail, or a write to `session_part` without a
///   parent message write. One rotation takes at most
///   [`OPENCODE_RECONCILE_ROUNDS`] rounds, so every change is visible within
///   that window (`detail.opencode.window_rounds`).
///
/// A full rebuild (`--rebuild`, identity/schema change, `MAX(rowid)` regression)
/// still reads the whole table; nothing else does. The one upgrade round of a
/// pre-004b index runs the old conservative rule once (clock watermark plus the
/// full key-set reconcile) so no change is lost, then switches to the tail.
#[allow(clippy::too_many_arguments)]
fn build_opencode(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    fallback: Option<&super::fallback::FallbackContext>,
    redactor: &Redactor,
    job: Option<&migration::Job>,
    capture: &mut opencode_snapshot::Capture,
) -> Result<Stats, BuildError> {
    let live_scan = cost::phase("live_scan");
    let db_path = match source.db.as_deref() {
        Some(value) => PathBuf::from(value),
        None => Path::new(&source.root).join("opencode.db"),
    };
    if crate::recall::host_instr::has_link_on_path(&db_path) {
        return Err(BuildError::Unavailable("linked database carrier".into()));
    }
    if !db_path.is_file() {
        return Err(BuildError::Unavailable(format!(
            "opencode database does not exist: {}",
            db_path.display()
        )));
    }
    let rel_path = rel_from_root(&source.root, &db_path)
        .ok_or_else(|| BuildError::Failed("database is outside the configured root".into()))?;

    let (mut db, known_tail) = match capture.prepared.take() {
        Some((held, tail)) if job.is_none() => {
            capture.verify()?;
            (held, Some(tail))
        }
        _ => (capture.open(job.is_some())?, None),
    };
    let catchup = capture.image.as_ref();
    let probed = probe(&db).map_err(|error| BuildError::Unsupported(error.message()))?;
    if probed.generation != SCHEMA_SQLITE_V2 {
        return Err(BuildError::Unsupported(format!(
            "the live index covers SQLite V2 (session_v2/session_message) only; \
             the configured database probes as {}",
            probed.generation
        )));
    }
    let has_parts =
        session_parts::available(&db).map_err(|error| BuildError::Failed(error.to_string()))?;
    let parts_db = if has_parts {
        Some(PartsSource {
            db: &db,
            columns: session_parts::columns(&db)
                .map_err(|error| BuildError::Failed(error.to_string()))?,
        })
    } else {
        None
    };
    let columns = table_columns(&db, "session_message")
        .map_err(|error| BuildError::Failed(error.message()))?
        .unwrap_or_default();
    let ts_column = if columns.contains("time_updated") {
        "time_updated"
    } else {
        "time_created"
    };

    let stamp = capture.stamp.clone();
    // The rightmost rowid: an index dive into the rowid btree, never a scan.
    let host_max_rowid = match known_tail {
        Some(t) => t,
        None => opencode_snapshot::tail(&db)?,
    };
    cost::counter("index.opencode_max_rowid_queries", 1);

    // §B "skip" fast path: when nothing the watermark describes moved, the whole
    // round answers from the stored `meta` through a read-only connection — no
    // write transaction, no `meta` rewrite, no finalize scan, no fsync. Every
    // condition the in-transaction `unchanged` mode checks is re-verified here
    // first; anything it cannot verify read-only (including a bounded freshness
    // guard, see `V-6`) falls through to the regular round.
    let host_part_rowid_now = if has_parts {
        let rowid: i64 = db
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM session_part",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        Some(rowid)
    } else {
        None
    };
    if !rebuild && catchup.is_none() {
        if let Some(stats) = opencode_unchanged_probe(
            config,
            source,
            index_path,
            stamp.as_ref(),
            host_max_rowid,
            ts_column,
            host_part_rowid_now,
            fallback,
            redactor,
        )? {
            cost::counter("index.opencode_unchanged", 1);
            return Ok(stats);
        }
    }

    let mut conn = open_writable(index_path)
        .map_err(|error| BuildError::Failed(format!("index cannot be opened: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| BuildError::Failed(format!("index transaction failed: {error}")))?;
    let previous = if job.is_some() {
        None
    } else {
        IndexMeta::load(&tx)
            .map_err(|error| BuildError::Failed(format!("index meta unreadable: {error}")))?
    };
    let previous_watermark = previous
        .as_ref()
        .and_then(|meta| serde_json::from_value::<SqliteWatermark>(meta.watermark.clone()).ok());
    let mut writer = Writer::new(&tx, &source.source_id, redactor);
    writer.job = job;
    let identity = fallback.as_ref().map(|context| context.identity());
    let identity_reason = rebuild_reason(previous.as_ref(), source, identity.as_ref(), redactor)
        .or_else(|| {
            previous
                .as_ref()
                .filter(|meta| !super::fallback::registry_valid(&tx, meta))
                .map(|_| "fallback_registry_incomplete")
        });
    // A `MAX(rowid)` below the recorded one means the rowid space was renumbered
    // (VACUUM on a table without an INTEGER PRIMARY KEY) or the database was
    // replaced: the tail pointer no longer names a position, so the round falls
    // back to a full rebuild instead of resuming in the middle.
    let rowid_regression = !rebuild
        && catchup.is_none()
        && previous_watermark
            .as_ref()
            .and_then(|watermark| watermark.max_rowid)
            .map(|stored| host_max_rowid < stored)
            .unwrap_or(false);
    let full = rebuild
        || identity_reason.is_some()
        || rowid_regression
        || previous_watermark
            .as_ref()
            .map(|watermark| {
                watermark.generation != SCHEMA_SQLITE_V2 || watermark.ts_column != ts_column
            })
            .unwrap_or(true);
    // A watermark written before this batch carries no `max_rowid`: there is no
    // tail pointer to resume from, so the upgrade round runs the pre-004b rule
    // once (clock watermark + full key-set reconcile) and records one.
    let legacy = !full
        && previous_watermark
            .as_ref()
            .and_then(|watermark| watermark.max_rowid)
            .is_none();
    let relabel = if full {
        Vec::new()
    } else {
        super::narrow_relabel_sessions(&tx)
            .map_err(|error| BuildError::Failed(format!("relabel list unreadable: {error}")))?
    };
    // A relabel list means a downgraded writer renamed units in place and this
    // round must re-project those sessions, so it is never an "unchanged" round.
    //
    // The fast path also stays off while a rotation is open
    // (`quiet_rounds < reconcile_window`): a round that saw a write may not have
    // reached the written session with its slice, and the following rounds carry
    // no write signal of their own, so the rotation has to finish before the
    // source counts as quiet.
    let stamp_matches = |watermark: &SqliteWatermark| {
        stamp
            .as_ref()
            .map(|current| current.matches(watermark))
            .unwrap_or(false)
    };
    let part_max_rowid = previous_watermark
        .as_ref()
        .and_then(|watermark| watermark.part_max_rowid);
    let part_max_updated = previous_watermark
        .as_ref()
        .map(|watermark| watermark.part_max_updated)
        .unwrap_or(0);
    let unchanged = !full
        && catchup.is_none()
        && !legacy
        && relabel.is_empty()
        && previous_watermark
            .as_ref()
            .map(|watermark| {
                watermark.quiet_rounds >= watermark.reconcile_window
                    && stamp_matches(watermark)
                    && watermark.max_rowid == Some(host_max_rowid)
                    && watermark.part_max_rowid == host_part_rowid_now
            })
            .unwrap_or(false);
    let stamp_changed = previous_watermark
        .as_ref()
        .map(|watermark| {
            !stamp_matches(watermark)
                || watermark.max_rowid != Some(host_max_rowid)
                || watermark.part_max_rowid != host_part_rowid_now
        })
        .unwrap_or(true);

    // Part-side watermarks. `host_part_rowid_now` was already answered by one
    // O(log n) rowid dive above; `time_updated` only runs when the round is
    // doing work.
    let (host_part_rowid, host_part_updated) = if unchanged {
        (part_max_rowid, part_max_updated)
    } else if let Some(parts) = parts_db {
        let updated: i64 = if parts.columns.time_updated {
            db.query_row(
                "SELECT COALESCE(MAX(time_updated), 0) FROM session_part",
                [],
                |row| row.get(0),
            )
            .map_err(|error| BuildError::Failed(error.to_string()))?
        } else {
            0
        };
        (host_part_rowid_now, updated)
    } else {
        (None, 0)
    };

    // `skipped_oversize` is a current count, so the rows it names are kept in
    // the watermark and maintained per session: a session read in full replaces
    // its entries with what it just saw, a tail adds, a whole-session delete
    // drops. A row that is no longer above the ceiling stops being counted once
    // the rotation reaches its session (bounded by `window_rounds`).
    let mut oversize: BTreeSet<OversizeRow> = previous_watermark
        .as_ref()
        .map(|watermark| watermark.oversize_rows.iter().cloned().collect())
        .unwrap_or_default();
    let mut mode = "full";
    let mut max_ts = previous_watermark
        .as_ref()
        .map(|watermark| watermark.max_ts)
        .unwrap_or(0);
    let mut cursor = previous_watermark
        .as_ref()
        .and_then(|watermark| watermark.reconcile_cursor.clone());
    let mut round = previous_watermark
        .as_ref()
        .map(|watermark| watermark.reconcile_round)
        .unwrap_or(0);
    let mut window_rounds = previous_watermark
        .as_ref()
        .map(|watermark| watermark.reconcile_window)
        .unwrap_or(0);
    let mut tail_rows = 0u64;
    let mut tail_sessions = 0u64;
    let mut reconcile_sessions = 0u64;
    let mut reconcile_rows = 0u64;
    let mut stale_removed = 0u64;
    let mut slice_len = 0u64;
    let mut part_sessions: BTreeSet<String> = BTreeSet::new();
    let mut quiet_rounds = previous_watermark
        .as_ref()
        .map(|watermark| watermark.quiet_rounds)
        .unwrap_or(0);
    let session_count: u64;

    if unchanged {
        // Nothing was written to the host since the last round: no table is
        // read, no cursor moves, and the round reports `unchanged`.
        mode = "unchanged";
        session_count = tx
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|value| value.max(0) as u64)
            .unwrap_or(0);
        cost::counter("index.opencode_unchanged", 1);
    } else {
        let sessions = load_sessions(&db, probed.parent_id_available)
            .map_err(|error| BuildError::Failed(error.message()))?;
        session_count = sessions.len() as u64;
        if full {
            writer
                .reset()
                .map_err(|error| BuildError::Failed(format!("index clear failed: {error}")))?;
        }
        // Session labels move independently of message rows. A title or parent
        // change is content for this index (the digest embeds both), so the
        // affected sessions are re-projected from their live rows.
        let mut renamed = update_session_columns(&tx, &sessions, full, redactor)
            .map_err(|error| BuildError::Failed(format!("session refresh failed: {error}")))?;
        for session_id in &relabel {
            if !renamed.contains(session_id) {
                renamed.push(session_id.clone());
            }
        }
        // Sessions the index mirrored last round: the difference to the host's
        // list is exactly the set whose live rows must go — a whole-session
        // delete is reconciled in the round that observes it, whether or not the
        // rolling slice reaches the session.
        let previous_sessions = if full {
            BTreeSet::new()
        } else {
            index_session_ids(&tx)
                .map_err(|error| BuildError::Failed(format!("session list unreadable: {error}")))?
        };
        refresh_sessions(&tx, &sessions, redactor).map_err(|error| {
            BuildError::Failed(format!("session table refresh failed: {error}"))
        })?;
        let removed_sessions: Vec<String> = previous_sessions
            .into_iter()
            .filter(|session_id| !sessions.contains_key(session_id))
            .collect();

        if full {
            // Job scope already binds source selection, redaction, fallback
            // and projector version. Also bind the local schema and locator.
            let mut witness = opencode_snapshot::Prefix::new(&sessions, parts_db);
            let checkpoint = job.map(|job| {
                let identity = capture.id();
                let key = sha256_hex(
                    format!("oc-v2|{identity}|{ts_column}|{has_parts}|{rel_path}").as_bytes(),
                );
                (job, key)
            });
            let mut progress = OpencodeProgress::default();
            if let Some((job, key)) = &checkpoint {
                if let Some(saved) =
                    job.restore_checked(&tx, key, |saved| witness.verify(&db, ts_column, saved))?
                {
                    progress = serde_json::from_value(saved).map_err(|error| {
                        BuildError::Failed(format!("invalid OpenCode checkpoint: {error}"))
                    })?;
                    cost::counter("index.opencode_resumed_rows", progress.rows);
                }
            }
            let restored = progress.rows;
            let (buffered, skipped, observed_ts) = scan_opencode_rows(
                &db,
                ts_column,
                &mut progress,
                job.map(|_| &mut witness),
                Some(&mut |batch, prefix| {
                    project_opencode_buffer(
                        parts_db,
                        source,
                        &sessions,
                        &rel_path,
                        batch,
                        &mut writer,
                    )?;
                    if let Some((job, key)) = &checkpoint {
                        if job.due() {
                            job.checkpoint(&tx, key, &json!(prefix))?;
                        }
                    }
                    Ok(())
                }),
            )?;
            // Full scans consume the skipped rows in the batch that owns them.
            debug_assert!(skipped.is_empty());
            max_ts = max_ts.max(observed_ts);
            project_opencode_buffer(
                parts_db,
                source,
                &sessions,
                &rel_path,
                buffered,
                &mut writer,
            )?;
            // Keep the last short batch across an interruption during archive
            // projection, validation or publication, including a skipped tail.
            if let Some((job, key)) = &checkpoint {
                if progress.rows > restored {
                    job.checkpoint(&tx, key, &json!(&progress))?;
                }
            }
            oversize = progress.oversize;
            // A full rebuild reconciled every session, so the source counts as
            // quiet for as long as a rotation would take.
            slice_len = reconcile_slice_len(sessions.len());
            window_rounds = reconcile_window(sessions.len());
            quiet_rounds = window_rounds;
        } else if let Some(image) = catchup {
            mode = "snapshot_delta";
            (reconcile_sessions, reconcile_rows, stale_removed, max_ts) =
                opencode_snapshot::apply_delta(
                    image,
                    &db,
                    parts_db,
                    &sessions,
                    source,
                    &rel_path,
                    ts_column,
                    &mut writer,
                    &mut oversize,
                    &renamed,
                    &removed_sessions,
                )?;
            slice_len = reconcile_slice_len(sessions.len());
            window_rounds = reconcile_window(sessions.len());
            quiet_rounds = window_rounds;
        } else if legacy {
            // The pre-004b round, running once. It is the only place that still
            // counts the table: after it, `max_rowid` exists and the tail takes
            // over.
            mode = "legacy";
            cost::counter("index.opencode_legacy_rounds", 1);
            // The old rule cannot see an in-place text edit, so a rotation runs
            // after it (one slice per round) until the corpus has been walked.
            slice_len = reconcile_slice_len(sessions.len());
            window_rounds = reconcile_window(sessions.len());
            quiet_rounds = 0;
            let changed_since = previous_watermark
                .as_ref()
                .map(|watermark| watermark.max_ts)
                .unwrap_or(0);
            let (buffered, skipped, observed_ts) = scan_opencode_rows(
                &db,
                ts_column,
                &mut OpencodeProgress {
                    ts: changed_since,
                    ..Default::default()
                },
                None,
                None,
            )?;
            // Only the rows at or above the clock watermark are in hand, so the
            // oversize set is kept for the rows the host still holds and takes
            // this scan's witnesses: the rest wait for their session's turn in
            // the rotation that follows.
            let witnessed: Vec<SkippedRow> = {
                drop_unprojectable(&mut writer, &skipped)?;
                skipped.into_iter().filter(|row| row.oversize).collect()
            };
            max_ts = max_ts.max(observed_ts);
            project_opencode_buffer(
                parts_db,
                source,
                &sessions,
                &rel_path,
                buffered,
                &mut writer,
            )?;
            for session_id in &renamed {
                let skipped = reproject_opencode_session(
                    &db,
                    parts_db,
                    ts_column,
                    source,
                    &sessions,
                    &rel_path,
                    session_id,
                    &mut writer,
                )?;
                // A rename reads the session in full: its entries are replaced.
                oversize.retain(|row| &row.session_id != session_id);
                oversize.extend(
                    skipped
                        .iter()
                        .filter(|row| row.oversize)
                        .map(|row| OversizeRow {
                            session_id: row.session_id.clone(),
                            message_id: row.message_id.clone(),
                        }),
                );
            }
            // The old reconcile: every indexed live row whose message the host no
            // longer holds. This is what a fresh index (or the upgrade round)
            // needs; the rolling slice replaces it from the next round on. The
            // key set doubles as this round's row count and as the live filter
            // for the oversize set, so no `COUNT(*)` runs.
            let live_ids = opencode_message_ids(&db)?;
            cost::counter("index.opencode_legacy_rows", live_ids.len() as u64);
            oversize.retain(|row| live_ids.contains(&row.message_id));
            oversize.extend(witnessed.into_iter().map(|row| OversizeRow {
                session_id: row.session_id,
                message_id: row.message_id,
            }));
            stale_removed += writer
                .remove_stale_live_rows(&live_ids)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
        } else {
            mode = "incremental";
            // (A) The tail: rows above the recorded rowid, in rowid order.
            let tail_from = previous_watermark
                .as_ref()
                .and_then(|watermark| watermark.max_rowid)
                .unwrap_or(-1);
            let (tail, changed_sessions, skipped) =
                read_opencode_tail(&db, ts_column, tail_from, &mut max_ts)?;
            // (A2) The part tail: rows appended to `session_part` whose parent
            // message did not move. The rolling slice would eventually see
            // them, but not within a bounded latency.
            if let Some(host) = host_part_rowid {
                let regression = part_max_rowid.map(|stored| host < stored).unwrap_or(false);
                let from = if regression {
                    -1
                } else {
                    part_max_rowid.unwrap_or(-1)
                };
                if host > from {
                    let mut statement = db
                        .prepare("SELECT DISTINCT session_id FROM session_part WHERE rowid > ?1")
                        .map_err(|error| BuildError::Failed(error.to_string()))?;
                    let rows = statement
                        .query_map([from], |row| row.get::<_, String>(0))
                        .map_err(|error| BuildError::Failed(error.to_string()))?;
                    for session in rows {
                        part_sessions.insert(
                            session.map_err(|error| BuildError::Failed(error.to_string()))?,
                        );
                    }
                    cost::counter(
                        "index.opencode_part_tail_sessions",
                        part_sessions.len() as u64,
                    );
                }
            }
            // (A3) In-place updates: a part whose `time_updated` advanced but
            // whose rowid did not (streaming text/reasoning, tool output
            // completion). Only supported when the host carries the column.
            if parts_db.is_some_and(|parts| parts.columns.time_updated)
                && host_part_updated > part_max_updated
            {
                let from = part_max_updated.max(0);
                let mut statement = db
                    .prepare("SELECT DISTINCT session_id FROM session_part WHERE time_updated > ?1")
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
                let rows = statement
                    .query_map([from], |row| row.get::<_, String>(0))
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
                let mut updated_rows = 0u64;
                for session in rows {
                    part_sessions
                        .insert(session.map_err(|error| BuildError::Failed(error.to_string()))?);
                    updated_rows += 1;
                }
                cost::counter("index.opencode_part_updated_sessions", updated_rows);
            }
            drop_unprojectable(&mut writer, &skipped)?;
            // A tail witness is authoritative for its own row; it adds to the
            // current set (the row is new, so nothing of it was counted before).
            oversize.extend(
                skipped
                    .iter()
                    .filter(|row| row.oversize)
                    .map(|row| OversizeRow {
                        session_id: row.session_id.clone(),
                        message_id: row.message_id.clone(),
                    }),
            );
            tail_rows = tail.len() as u64;
            tail_sessions = changed_sessions.len() as u64;
            // (B) The deterministic rolling slice over the host's sessions.
            let host_ids: Vec<String> = sessions.keys().cloned().collect();
            let total = host_ids.len();
            slice_len = reconcile_slice_len(total);
            let start = match cursor.as_deref() {
                Some(position) => host_ids.partition_point(|id| id.as_str() <= position),
                None => 0,
            };
            let start = if total > 0 { start % total } else { 0 };
            let take = (slice_len as usize).min(total);
            let mut slice: Vec<String> = Vec::new();
            for offset in 0..take {
                slice.push(host_ids[(start + offset) % total].clone());
            }
            window_rounds = reconcile_window(total);
            if total > 0 {
                let last = (start + take - 1) % total;
                cursor = Some(host_ids[last].clone());
                // The position inside the rotation; a corpus that changed size
                // makes it approximate, which is why the guarantee reported to
                // callers is `window_rounds`, not this number.
                round = (start / slice_len as usize) as u64;
            } else {
                cursor = None;
                round = 0;
            }
            let renamed_set: BTreeSet<&String> = renamed.iter().collect();
            // (C) The union: sessions the tail touched, sessions whose label
            // changed, sessions the host no longer has, and this round's slice.
            let mut work: BTreeSet<String> = BTreeSet::new();
            work.extend(removed_sessions.iter().cloned());
            work.extend(renamed.iter().cloned());
            work.extend(slice.iter().cloned());
            work.extend(part_sessions.iter().cloned());
            // A tail row of a session the host's session table does not know (a
            // dangling row) is reconciled here so its stale rows cannot stay.
            work.extend(
                changed_sessions
                    .iter()
                    .filter(|session_id| !sessions.contains_key(*session_id))
                    .cloned(),
            );
            for session_id in &work {
                let (host_ids, buffered, skipped) =
                    read_opencode_session(&db, ts_column, session_id, true)?;
                drop_unprojectable(&mut writer, &skipped)?;
                // A full session read replaces that session's oversize entries:
                // the set stays a current count, not a tally.
                oversize.retain(|row| &row.session_id != session_id);
                oversize.extend(
                    skipped
                        .iter()
                        .filter(|row| row.oversize)
                        .map(|row| OversizeRow {
                            session_id: row.session_id.clone(),
                            message_id: row.message_id.clone(),
                        }),
                );
                reconcile_sessions += 1;
                reconcile_rows += buffered.len() as u64;
                if renamed_set.contains(session_id) {
                    // The rename cost the documented counters too: the label is
                    // content, so the session is re-projected, not relabelled.
                    cost::counter("index.session_reprojections", 1);
                    cost::counter("index.session_reprojection_rows", buffered.len() as u64);
                }
                project_opencode_buffer(
                    parts_db,
                    source,
                    &sessions,
                    &rel_path,
                    buffered,
                    &mut writer,
                )?;
                stale_removed += writer
                    .remove_stale_session_rows(session_id, &host_ids)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
            }
            // Sessions only the tail touched are not re-read in full: their tail
            // rows are already in memory, and only the host's id set is needed to
            // drop a child row deleted since the last round. Their oversize
            // entries therefore stay as the tail left them until the rotation
            // reaches the session.
            let tail_only: Vec<String> = changed_sessions
                .iter()
                .filter(|session_id| !work.contains(*session_id))
                .cloned()
                .collect();
            for session_id in &tail_only {
                let (host_ids, _, _) = read_opencode_session(&db, ts_column, session_id, false)?;
                let rows: Vec<OpencodeRow> = tail
                    .iter()
                    .filter(|row| &row.1 == session_id)
                    .cloned()
                    .collect();
                project_opencode_buffer(parts_db, source, &sessions, &rel_path, rows, &mut writer)?;
                stale_removed += writer
                    .remove_stale_session_rows(session_id, &host_ids)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
            }
            // A session the host dropped can no longer hold an oversized row.
            for session_id in &removed_sessions {
                oversize.retain(|row| &row.session_id != session_id);
            }
            cost::counter("index.opencode_reconcile_sessions", reconcile_sessions);
            cost::counter("index.opencode_reconcile_rows", reconcile_rows);
            cost::counter(
                "index.opencode_tail_reconcile_sessions",
                tail_only.len() as u64,
            );
            cost::counter("index.opencode_slice_sessions", slice.len() as u64);
            cost::counter("index.opencode_reconcile_window", window_rounds);
            cost::counter("index.opencode_reconcile_round", round);
            cost::counter("index.opencode_tail_rows", tail_rows);
            cost::counter("index.opencode_tail_sessions", tail_sessions);
            // Quiet rounds are what closes the rotation: each one visits the next
            // slice, so after `window_rounds` quiet rounds every session has been
            // read once since the last write.
            quiet_rounds = if stamp_changed { 0 } else { quiet_rounds + 1 };
        }

        // Return-to-live (stage-2 S5 rework 2, verifier B2): a session the
        // registry holds as archive-only but that exists in the live source again
        // switches back immediately — its archive rows are dropped and its rows
        // are re-scanned **by session id**, not by the time watermark (a restored
        // row can carry an older timestamp than `watermark.max_ts`). The fallback
        // step below then sees it as live and leaves it alone.
        if !full {
            let registered = writer
                .archive_sessions()
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            for session_id in
                registered.intersection(&sessions.keys().cloned().collect::<BTreeSet<String>>())
            {
                let session_id = session_id.clone();
                writer
                    .remove_archive_session(&session_id)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
                writer
                    .forget_archive_session(&session_id)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
                let (_, buffered, skipped) =
                    read_opencode_session(&db, ts_column, &session_id, true)?;
                drop_unprojectable(&mut writer, &skipped)?;
                oversize.retain(|row| row.session_id != session_id);
                oversize.extend(
                    skipped
                        .iter()
                        .filter(|row| row.oversize)
                        .map(|row| OversizeRow {
                            session_id: row.session_id.clone(),
                            message_id: row.message_id.clone(),
                        }),
                );
                project_opencode_buffer(
                    parts_db,
                    source,
                    &sessions,
                    &rel_path,
                    buffered,
                    &mut writer,
                )?;
            }
        }
    }
    cost::counter("index.opencode_stale_rows_removed", stale_removed);
    let rotation_open = quiet_rounds < window_rounds;
    cost::counter("index.opencode_rotation_open", rotation_open as u64);
    // The recorded set *is* the count: a rotation that reached a session replaced
    // its entries, so this number describes the table now (up to the window).
    let skipped_oversize = oversize.len() as u64;

    if !db.is_autocommit() {
        db.execute_batch("ROLLBACK").map_err(failed)?;
    }
    drop(live_scan);
    // Archive fallback (stage-2 S5): sessions present in the evidence but gone
    // from the live database get units built from the replayed rows, marked
    // `origin = archive` in the same index. Failures degrade the detail block,
    // never the live build.
    writer.prune_private(true)?;
    let mut archive_report = super::fallback::Report::new();
    if let Some(context) = fallback {
        archive_report = super::fallback::apply_opencode(context, source, &tx, &mut writer)
            .map_err(|error| BuildError::Failed(format!("archive projection failed: {error}")))?;
    }
    writer.prune_private(false)?;

    let finalize = cost::phase("finalize");
    let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
        .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
    let rows = counts.rows;
    let mut meta = IndexMeta::new(source, Value::Null, redactor);
    meta.rows = rows;
    meta.built_at_ms = super::now_ms();
    meta.newest_unit_ts = counts.newest_unit_ts;
    meta.skipped_oversize = skipped_oversize;
    meta.redacted_units = counts.redacted_units;
    meta.redacted_fields = counts.redacted_fields;
    // Freshness snapshot: index-side counts plus bounded source-side evidence.
    // A probe that exceeds its budget reports `unknown`, never a false stale.
    meta.kind_stats = super::freshness::compute_opencode(
        &tx,
        &mut db,
        &config.freshness,
        max_ts,
        super::now_ms(),
    );
    let stale_kinds: Vec<String> = meta
        .kind_stats
        .iter()
        .filter(|(_, stat)| stat.confirmed && stat.state == super::freshness::STATE_STALE)
        .map(|(kind, _)| kind.clone())
        .collect();
    meta.watermark = serde_json::to_value(SqliteWatermark {
        kind: "sqlite-v2".to_string(),
        ts_column: ts_column.to_string(),
        // Retired: carried over so a downgraded binary reads a consistent value.
        rows: previous_watermark
            .as_ref()
            .map(|watermark| watermark.rows)
            .unwrap_or(0),
        max_ts,
        generation: SCHEMA_SQLITE_V2.to_string(),
        max_rowid: Some(host_max_rowid),
        reconcile_cursor: cursor.clone(),
        reconcile_round: round,
        reconcile_window: window_rounds,
        db_stamp: stamp.as_ref().map(|current| current.db.clone()),
        wal_stamp: stamp.as_ref().and_then(|current| current.wal.clone()),
        wal_salt: stamp
            .as_ref()
            .map(|current| current.salt.clone())
            .unwrap_or_default(),
        db_header: stamp
            .as_ref()
            .map(|current| current.db_header.clone())
            .unwrap_or_default(),
        shm_header: stamp
            .as_ref()
            .map(|current| current.shm_header.clone())
            .unwrap_or_default(),
        quiet_rounds,
        oversize_rows: oversize.into_iter().collect(),
        part_max_rowid: if unchanged {
            part_max_rowid
        } else {
            host_part_rowid
        },
        part_max_updated: if unchanged {
            part_max_updated
        } else {
            host_part_updated
        },
    })
    .unwrap_or(Value::Null);
    if let Some(context) = fallback {
        if context.available() && archive_report.reason.is_none() {
            context.record_inventory(&mut meta, archive_report.archive_only_sessions);
        }
    }
    if job.is_some() {
        migration::Job::preserve(&tx)?;
    }
    meta.store_for_source(source, &tx)
        .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    // The freshness configuration this snapshot was taken under (an additive
    // `meta` row; the index digest never reads `meta`). The unchanged probe
    // compares it instead of re-running the source probe on every skip.
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![
            super::freshness::FRESHNESS_CONFIG_KEY,
            super::freshness::config_fingerprint(&config.freshness)
        ],
    )
    .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    // After `meta` is rewritten (that write clears the table): the narrow-table
    // fingerprint the next open compares against.
    super::record_narrow_fingerprint(&tx)
        .map_err(|error| BuildError::Failed(format!("index fingerprint write failed: {error}")))?;
    // The finalize stage ends here: the commit and the report are not part of it.
    drop(finalize);
    let added = writer.added;
    let removed = writer.removed;
    let rebuilt = writer.rebuilt;
    let redacted_units = counts.redacted_units;
    let redacted_fields = counts.redacted_fields;
    if let Some(job) = job {
        job.seal(&tx)?;
    }
    if !config.still_current() {
        return Err(BuildError::Failed("configuration_changed".into()));
    }
    capture.verify()?;
    if let Some(held) = identity {
        let current = super::fallback::FallbackContext::prepare(config)
            .map_err(|_| BuildError::Failed("archive_access_changed".into()))?;
        if current.identity() != held {
            return Err(BuildError::Failed("archive_access_changed".into()));
        }
    }
    tx.commit()
        .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;
    if job.is_some() {
        capture.image = Some(db);
    }

    let mut detail = json!({
        "committed":true,
        "ts_column": ts_column,
        "max_rowid": host_max_rowid,
        "max_ts": max_ts,
        "sessions": session_count,
        "opencode": {
            "mode": mode,
            "tail_rows": tail_rows,
            "tail_sessions": tail_sessions,
            "reconcile_sessions": reconcile_sessions,
            "reconcile_rows": reconcile_rows,
            "slice_sessions": slice_len,
            "stale_rows_removed": stale_removed,
            // The guarantee: a session is verified again at most this many rounds
            // after its last verification (`ceil(sessions / slice)`).
            "window_rounds": window_rounds,
            "round": round,
            "oldest_rounds": window_rounds,
            "rotation_open": rotation_open,
            "cursor": cursor,
        },
    });
    if skipped_oversize > 0 {
        detail["skipped_oversize"] = json!(skipped_oversize);
    }
    if !stale_kinds.is_empty() {
        detail["stale_kinds"] = json!(stale_kinds);
    }
    if let Some(context) = fallback {
        detail["archive"] = context.detail(&archive_report, identity_reason);
    }
    let reason = if rebuild {
        None
    } else if identity_reason.is_some() {
        identity_reason
    } else if rowid_regression {
        Some("watermark_rowid_regression")
    } else {
        None
    };
    Ok(Stats {
        rows,
        added,
        removed,
        rebuilt,
        redacted_units,
        redacted_fields,
        reason,
        detail: Some(detail),
    })
}

// ---------------------------------------------------------------------------
// OpenCode round helpers
// ---------------------------------------------------------------------------

/// `opencode.db` + `opencode.db-wal` + `-shm` stamps and committed-frame signal.
#[derive(Clone, PartialEq, Eq)]
struct HostStamp {
    db: SqliteStamp,
    wal: Option<SqliteStamp>,
    salt: String,
    db_header: String,
    shm_header: String,
}

impl HostStamp {
    /// `None` when the database file itself cannot be stamped, a hot rollback
    /// journal is present, or a non-empty WAL lacks a verifiable committed-frame
    /// signal: the round then never takes the "unchanged" path.
    fn read(db_path: &Path) -> Option<HostStamp> {
        if sqlite_sidecar_path(db_path, "-journal").exists() {
            return None;
        }
        let db = sqlite_stamp(db_path)?;
        let db_header = read_sqlite_db_header(db_path);
        let wal_path = sqlite_wal_path(db_path);
        let wal = sqlite_stamp(&wal_path);
        let (salt, shm_header) = match &wal {
            Some(wal_stamp) if wal_stamp.size > 32 => {
                let wal_hdr = read_wal_header_32(&wal_path)?;
                let salt: String = wal_hdr[12..24]
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                let shm_path = sqlite_sidecar_path(db_path, "-shm");
                let shm_header = match read_valid_shm_header(&shm_path, &wal_hdr[16..24]) {
                    Some(hdr) => hdr,
                    None => {
                        // WAL carries frames without a matching `-shm` header
                        // (crash recovery or persisted WAL): hash small WALs or
                        // decline unchanged (`W1-F2`).
                        const MAX_FALLBACK_WAL_HASH_BYTES: u64 = 16 * 1024 * 1024;
                        if wal_stamp.size > MAX_FALLBACK_WAL_HASH_BYTES {
                            return None;
                        }
                        let digest = sha256_file(&wal_path)?;
                        format!("wal-sha256:{digest}")
                    }
                };
                (salt, shm_header)
            }
            Some(_) => (read_wal_salt(&wal_path), String::new()),
            None => (String::new(), String::new()),
        };
        Some(HostStamp {
            db,
            wal,
            salt,
            db_header,
            shm_header,
        })
    }

    /// Both files, their identities, DB header counters, and the committed WAL
    /// frame header are what the watermark recorded.
    fn matches(&self, watermark: &SqliteWatermark) -> bool {
        watermark.db_stamp.as_ref() == Some(&self.db)
            && watermark.wal_stamp == self.wal
            && watermark.wal_salt == self.salt
            && watermark.db_header == self.db_header
            && watermark.shm_header == self.shm_header
    }
}

fn sqlite_stamp(path: &Path) -> Option<SqliteStamp> {
    // One metadata-only handle answers size, mtime, change time and identity.
    let physical = super::stamp::platform_file_stamp_full(path)?;
    let mut meta = physical.meta;
    if let Some((dev, ino)) = physical.unix_identity {
        meta.identity = Some(format!("{dev}:{ino}"));
    }
    Some(SqliteStamp {
        size: meta.size,
        mtime_ns: meta.mtime_ns,
        identity: meta.identity.unwrap_or_default(),
        change_time_ns: meta.change_time_ns,
    })
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// `<db>-wal`, the name SQLite gives its write-ahead log.
fn sqlite_wal_path(db_path: &Path) -> PathBuf {
    sqlite_sidecar_path(db_path, "-wal")
}

/// Bytes 24..44 of the main SQLite database header: file change counter,
/// page count, freelist trunk/count, and schema cookie.
fn read_sqlite_db_header(path: &Path) -> String {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut header = [0u8; 44];
    match std::io::Read::read_exact(&mut file, &mut header) {
        Ok(()) => crate::recall::hash::hex_lookup(&header[24..44]),
        Err(_) => String::new(),
    }
}

fn read_wal_header_32(path: &Path) -> Option<[u8; 32]> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 32];
    std::io::Read::read_exact(&mut file, &mut header).ok()?;
    crate::cost::counter("index.opencode_wal_header_reads", 1);
    Some(header)
}

/// Read the 48-byte `WalIndexHdr` (`iChange`, `mxFrame`, `nPage`,
/// `aFrameCksum`, `aSalt`, `aCksum`) when both header copies in `-shm` match,
/// `isInit == 1`, and `aSalt` matches `-wal` bytes `16..24`.
fn read_valid_shm_header(path: &Path, wal_salts: &[u8]) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 96];
    std::io::Read::read_exact(&mut file, &mut buf).ok()?;
    if buf[0..48] != buf[48..96] || buf[12] != 1 || &buf[32..40] != wal_salts {
        return None;
    }
    Some(crate::recall::hash::hex_lookup(&buf[0..48]))
}

fn sha256_file(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(crate::recall::hash::hex_lookup(&hasher.finalize()))
}

/// Bytes 12..24 of the WAL header: the checkpoint counter and the two salts. A
/// checkpoint resets both salts and may leave the file the same size, so this is
/// what separates "rewritten" from "appended" when size and mtime are
/// inconclusive. Empty when the header cannot be read (the round then relies on
/// size and mtime).
fn read_wal_salt(path: &Path) -> String {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut header = [0u8; 24];
    match std::io::Read::read_exact(&mut file, &mut header) {
        Ok(()) => {
            crate::cost::counter("index.opencode_wal_header_reads", 1);
            header[12..]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        }
        Err(_) => String::new(),
    }
}

/// Sessions one round reconciles, for a corpus of `total` sessions: `ceil(total / 48)`.
fn reconcile_slice_len(total: usize) -> u64 {
    if total == 0 {
        0
    } else {
        (total as u64).div_ceil(OPENCODE_RECONCILE_ROUNDS).max(1)
    }
}

/// Rounds one full rotation takes, for a corpus of `total` sessions.
fn reconcile_window(total: usize) -> u64 {
    let slice = reconcile_slice_len(total);
    if slice == 0 {
        0
    } else {
        (total as u64).div_ceil(slice)
    }
}

/// When the host database moved since the watermark was recorded, in
/// milliseconds (the newest of the database and WAL modification times);
/// `None` when both files still match.
///
/// Two `stat`s and a 24-byte WAL header read — never a table, so the freshness
/// check a query pays for cannot cost the corpus. A write the index has not seen
/// yet always moves one of the files (an in-place edit included), which is why
/// this is a *superset* of what the round itself can act on; the round's own
/// window is documented in `README.md`.
pub(crate) fn opencode_source_changed_at(
    db_path: &Path,
    watermark: &SqliteWatermark,
) -> Option<i64> {
    let Some(stamp) = HostStamp::read(db_path) else {
        // Hot rollback journal or unverifiable WAL: treat as changed if the DB
        // file still exists so coverage never certifies it as fresh.
        return file_stamp(db_path).map(|(_, ns)| (ns / 1_000_000).min(i64::MAX as u128) as i64);
    };
    if stamp.matches(watermark) {
        return None;
    }
    let mut newest = stamp.db.mtime_ns;
    if let Some(wal) = &stamp.wal {
        newest = newest.max(wal.mtime_ns);
    }
    Some((newest / 1_000_000).min(i64::MAX as u128) as i64)
}

/// `session_id`s the index currently mirrors from the host (`sessions`).
fn index_session_ids(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut statement = conn.prepare("SELECT session_id FROM sessions")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

/// Every message id the host table holds — the pre-004b reconcile's key set,
/// used by the upgrade round only.
fn opencode_message_ids(db: &Connection) -> Result<BTreeSet<String>, BuildError> {
    let mut statement = db
        .prepare("SELECT id FROM session_message")
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut ids = BTreeSet::new();
    for row in rows {
        ids.insert(row.map_err(|error| BuildError::Failed(error.to_string()))?);
        cost::counter("index.opencode_host_rows_read", 1);
    }
    Ok(ids)
}

/// `seq` is optional in older V2 variants; a missing column reads as 0.
fn seq_expr(db: &Connection) -> String {
    if table_columns(db, "session_message")
        .ok()
        .flatten()
        .map(|columns| columns.contains("seq"))
        .unwrap_or(false)
    {
        "COALESCE(seq, 0)".to_string()
    } else {
        "0".to_string()
    }
}

/// Last entirely projected input batch, including NULL bodies and oversized
/// witnesses. The full scan uses the rowid b-tree, including clock ties.
#[derive(Default, serde::Deserialize, Serialize)]
struct OpencodeProgress {
    ts: i64,
    input: String,
    rowid: i64,
    rows: u64,
    skipped: u64,
    oversize: BTreeSet<OversizeRow>,
}

type OpencodeBatch<'a> =
    &'a mut dyn FnMut(Vec<OpencodeRow>, &OpencodeProgress) -> Result<(), BuildError>;

/// Full scans emit complete prefixes and return the last partial buffer. The
/// legacy clock scan instead returns all rows, including the ids it must prune.
fn scan_opencode_rows(
    db: &Connection,
    ts_column: &str,
    progress: &mut OpencodeProgress,
    mut witness: Option<&mut opencode_snapshot::Prefix<'_>>,
    mut flush: Option<OpencodeBatch<'_>>,
) -> Result<(Vec<OpencodeRow>, Vec<SkippedRow>, i64), BuildError> {
    // Sorting large JSON bodies by clock creates a multi-gigabyte temporary
    // sorter. A private full scan needs only an exact, resumable input order.
    let query = if flush.is_none() {
        opencode_snapshot::scan_sql(db, ts_column, &format!("WHERE {ts_column} >= ?1"))
    } else if progress.rows == 0 {
        opencode_snapshot::scan_sql(db, ts_column, "")
    } else {
        opencode_snapshot::scan_sql(db, ts_column, "WHERE rowid > ?1")
    };
    let mut statement = db.prepare(&query).map_err(failed)?;
    let mut rows = if flush.is_none() {
        statement.query([progress.ts])
    } else if progress.rows == 0 {
        statement.query([])
    } else {
        statement.query([progress.rowid])
    }
    .map_err(failed)?;
    let mut buffered: Vec<OpencodeRow> = Vec::new();
    let mut skipped: Vec<SkippedRow> = Vec::new();
    let mut batch_bytes = 0usize;
    let mut max_ts = progress.ts;
    while let Some(row) = rows
        .next()
        .map_err(|error| BuildError::Failed(error.to_string()))?
    {
        cost::counter("index.opencode_host_rows_read", 1);
        let message_id: String = row.get(0).map_err(failed)?;
        let session_id: String = row.get(1).map_err(failed)?;
        let time_created: i64 = row.get::<_, Option<i64>>(2).map_err(failed)?.unwrap_or(0);
        let data_len: i64 = row.get::<_, Option<i64>>(3).map_err(failed)?.unwrap_or(0);
        let data: Option<String> = row.get(4).map_err(failed)?;
        let message_type: Option<String> = row.get(5).map_err(failed)?;
        let ts: i64 = row.get::<_, Option<i64>>(6).map_err(failed)?.unwrap_or(0);
        let seq: i64 = row.get::<_, Option<i64>>(7).map_err(failed)?.unwrap_or(0);
        if ts > max_ts {
            max_ts = ts;
        }
        if let Some(emit) = flush.as_mut() {
            // Flush before advancing to the next row, even when it is skipped.
            if progress.rows > 0
                && (progress.rows.is_multiple_of(2048)
                    || batch_bytes.saturating_add(data.as_ref().map_or(0, String::len))
                        > 4 * 1024 * 1024)
            {
                if let Some(w) = &witness {
                    progress.input = w.hex();
                }
                emit(std::mem::take(&mut buffered), progress)?;
                batch_bytes = 0;
            }
            if let Some(w) = witness.as_mut() {
                w.observe(row).map_err(failed)?;
            }
            progress.ts = max_ts;
            progress.rowid = row.get(8).map_err(failed)?;
            progress.rows += 1;
        }
        let oversize = data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES;
        let Some(data) = data.filter(|_| !oversize) else {
            if flush.is_some() {
                // A reset writer has no matching live units to prune.
                cost::counter("index.opencode_unprojectable_rows", 1);
                progress.skipped += 1;
                if oversize {
                    progress.oversize.insert(OversizeRow {
                        session_id,
                        message_id,
                    });
                }
            } else {
                skipped.push(SkippedRow {
                    session_id,
                    message_id,
                    oversize,
                });
            }
            continue;
        };
        batch_bytes = batch_bytes.saturating_add(data.len());
        buffered.push((
            message_id,
            session_id,
            time_created,
            data.into_bytes(),
            message_type.unwrap_or_default(),
            seq,
        ));
    }
    if let Some(w) = &witness {
        progress.input = w.hex();
    }
    Ok((buffered, skipped, max_ts))
}

fn failed(error: rusqlite::Error) -> BuildError {
    BuildError::Failed(error.to_string())
}

/// The tail: rows above `tail_from`, in rowid order, plus the ids of the sessions
/// they belong to. `max_ts` follows the clock values those rows carry. A row the
/// tail cannot hand to the projector is returned in the skipped list (see
/// [`SkippedRow`]) and its units are pruned straight from that list, so such a
/// session does not have to enter the reconcile work set.
fn read_opencode_tail(
    db: &Connection,
    ts_column: &str,
    tail_from: i64,
    max_ts: &mut i64,
) -> Result<TailRead, BuildError> {
    let seq = seq_expr(db);
    let query = format!(
        "SELECT id, session_id, time_created, {}, type, {ts_column}, {seq} \
         FROM session_message WHERE rowid > ?1 ORDER BY rowid",
        opencode_snapshot::payload()
    );
    let mut statement = db
        .prepare(&query)
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut rows = statement
        .query([tail_from])
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut buffered: Vec<OpencodeRow> = Vec::new();
    let mut sessions: BTreeSet<String> = BTreeSet::new();
    let mut skipped: Vec<SkippedRow> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| BuildError::Failed(error.to_string()))?
    {
        cost::counter("index.opencode_host_rows_read", 1);
        let message_id: String = row.get(0).map_err(failed)?;
        let session_id: String = row.get(1).map_err(failed)?;
        let time_created: i64 = row.get::<_, Option<i64>>(2).map_err(failed)?.unwrap_or(0);
        let data_len: i64 = row.get::<_, Option<i64>>(3).map_err(failed)?.unwrap_or(0);
        let data: Option<String> = row.get(4).map_err(failed)?;
        let message_type: Option<String> = row.get(5).map_err(failed)?;
        let ts: i64 = row.get::<_, Option<i64>>(6).map_err(failed)?.unwrap_or(0);
        let seq: i64 = row.get::<_, Option<i64>>(7).map_err(failed)?.unwrap_or(0);
        if ts > *max_ts {
            *max_ts = ts;
        }
        let Some(data) = data else {
            skipped.push(SkippedRow {
                session_id,
                message_id,
                oversize: data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES,
            });
            continue;
        };
        if data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES {
            skipped.push(SkippedRow {
                session_id,
                message_id,
                oversize: true,
            });
            continue;
        }
        sessions.insert(session_id.clone());
        buffered.push((
            message_id,
            session_id,
            time_created,
            data.into_bytes(),
            message_type.unwrap_or_default(),
            seq,
        ));
    }
    Ok((buffered, sessions, skipped))
}

/// One session's host rows through the `session_id` index: the ids that exist
/// (for the stale-row diff), the rows themselves when `with_data`, and the rows
/// that cannot project (pruned by the caller — see [`SkippedRow`]).
fn read_opencode_session(
    db: &Connection,
    ts_column: &str,
    session_id: &str,
    with_data: bool,
) -> Result<SessionRead, BuildError> {
    let query = if with_data {
        let seq = seq_expr(db);
        format!(
            "SELECT id, session_id, time_created, {}, type, {seq} \
             FROM session_message WHERE session_id = ?1 ORDER BY {ts_column}, id",
            opencode_snapshot::payload()
        )
    } else {
        "SELECT id, session_id, 0, 0, NULL, type, 0 FROM session_message WHERE session_id = ?1"
            .to_string()
    };
    let mut statement = db
        .prepare(&query)
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut rows = statement
        .query([session_id])
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut buffered: Vec<OpencodeRow> = Vec::new();
    let mut skipped: Vec<SkippedRow> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| BuildError::Failed(error.to_string()))?
    {
        cost::counter("index.opencode_host_rows_read", 1);
        let message_id: String = row.get(0).map_err(failed)?;
        let row_session: String = row.get(1).map_err(failed)?;
        let time_created: i64 = row.get::<_, Option<i64>>(2).map_err(failed)?.unwrap_or(0);
        let data_len: i64 = row.get::<_, Option<i64>>(3).map_err(failed)?.unwrap_or(0);
        let data: Option<String> = row.get(4).map_err(failed)?;
        let message_type: Option<String> = row.get(5).map_err(failed)?;
        let seq: i64 = row.get::<_, Option<i64>>(6).map_err(failed)?.unwrap_or(0);
        ids.insert(message_id.clone());
        if !with_data {
            // The id-only read (a session the tail touched) cannot judge a row
            // body, so nothing is reported as skipped here.
            continue;
        }
        let Some(data) = data else {
            skipped.push(SkippedRow {
                session_id: row_session,
                message_id,
                oversize: data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES,
            });
            continue;
        };
        if data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES {
            skipped.push(SkippedRow {
                session_id: row_session,
                message_id,
                oversize: true,
            });
            continue;
        }
        buffered.push((
            message_id,
            row_session,
            time_created,
            data.into_bytes(),
            message_type.unwrap_or_default(),
            seq,
        ));
    }
    Ok((ids, buffered, skipped))
}

fn load_sessions(
    conn: &Connection,
    parent_id_available: bool,
) -> Result<BTreeMap<String, SessionRow>, crate::recall::port::PortError> {
    let sql = if parent_id_available {
        "SELECT id, title, parent_id FROM session_v2"
    } else {
        "SELECT id, title, NULL FROM session_v2"
    };
    let mut statement = conn
        .prepare(sql)
        .map_err(crate::recall::port::model::map_sqlite_error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(crate::recall::port::model::map_sqlite_error)?;
    let mut sessions = BTreeMap::new();
    for row in rows {
        let (id, title, parent) = row.map_err(crate::recall::port::model::map_sqlite_error)?;
        let session_kind = opencode_session_kind(parent.as_deref(), title.as_deref());
        sessions.insert(
            id,
            SessionRow {
                title: title.unwrap_or_default(),
                session_kind,
            },
        );
    }
    Ok(sessions)
}

/// Mirror the live source's session list. The table is rebuilt (delete +
/// re-insert) on **every** run, not only on full rebuilds: a session deleted
/// from the live source must leave it in the same pass — `coverage.sessions`
/// and the archive fallback's live-session set both read it (stage-2 S5
/// rework 2, verifier B1/N4). Rows are tiny and the whole build is one
/// transaction, so the cost is O(live sessions) inserts.
fn refresh_sessions(
    conn: &Connection,
    sessions: &BTreeMap<String, SessionRow>,
    redactor: &Redactor,
) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM sessions", [])?;
    let mut statement = conn.prepare(
        "INSERT OR REPLACE INTO sessions(session_id, title, session_kind) VALUES (?1, ?2, ?3)",
    )?;
    for (id, session) in sessions {
        let (title, _) = redactor.redact(&session.title);
        statement.execute(params![id, title.as_ref(), session.session_kind])?;
    }
    Ok(())
}

/// Sessions whose denormalised label (`title`, `session_kind`) differs from what
/// the index holds.
///
/// The label is **content** here: every unit's content digest embeds the title
/// and the kind, so relabelling in place would leave `doc_keys.digest`
/// describing the old label and the increment would stop matching a rebuild.
/// The caller re-projects each returned session from its live rows instead
/// (see [`reproject_opencode_session`]) — the same projector the watermark scan
/// uses, so the digests come out exactly as a rebuild would write them.
fn update_session_columns(
    conn: &Connection,
    sessions: &BTreeMap<String, SessionRow>,
    full: bool,
    redactor: &Redactor,
) -> rusqlite::Result<Vec<String>> {
    if full {
        return Ok(Vec::new());
    }
    let mut changed: Vec<String> = Vec::new();
    {
        let mut statement = conn.prepare("SELECT session_id, title, session_kind FROM sessions")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (id, title, kind) = row?;
            let Some(current) = sessions.get(&id) else {
                continue;
            };
            let expected_title = redactor.redact(&current.title).0.into_owned();
            if title.as_deref() != Some(expected_title.as_str())
                || kind.as_deref() != Some(current.session_kind)
            {
                changed.push(id);
            }
        }
    }
    Ok(changed)
}

/// Re-project one OpenCode session from the live database.
///
/// Reads that session's rows only (`session_id` has an index in the host
/// database), so the cost is proportional to the session, not to the source.
fn reproject_opencode_session(
    db: &Connection,
    parts_db: Option<PartsSource<'_>>,
    ts_column: &str,
    source: &SourceConfig,
    sessions: &BTreeMap<String, SessionRow>,
    rel_path: &str,
    session_id: &str,
    writer: &mut Writer<'_>,
) -> Result<Vec<SkippedRow>, BuildError> {
    let seq = seq_expr(db);
    let query = format!(
        "SELECT id, session_id, time_created, {}, type, {seq} \
         FROM session_message WHERE session_id = ?1 ORDER BY {ts_column}, id",
        opencode_snapshot::payload()
    );
    let mut statement = db
        .prepare(&query)
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut buffered: Vec<OpencodeRow> = Vec::new();
    let rows = statement
        .query_map([session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?.unwrap_or(0),
            ))
        })
        .map_err(|error| BuildError::Failed(error.to_string()))?;
    let mut skipped: Vec<SkippedRow> = Vec::new();
    for row in rows {
        let (message_id, session_id, time_created, data_len, data, message_type, seq) =
            row.map_err(|error| BuildError::Failed(error.to_string()))?;
        let Some(data) = data else {
            skipped.push(SkippedRow {
                session_id,
                message_id,
                oversize: data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES,
            });
            continue;
        };
        if data_len as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES {
            skipped.push(SkippedRow {
                session_id,
                message_id,
                oversize: true,
            });
            continue;
        }
        buffered.push((
            message_id,
            session_id,
            time_created,
            data.into_bytes(),
            message_type.unwrap_or_default(),
            seq,
        ));
    }
    if !buffered.is_empty() {
        cost::counter("index.session_reprojections", 1);
        cost::counter("index.session_reprojection_rows", buffered.len() as u64);
    }
    project_opencode_buffer(parts_db, source, sessions, rel_path, buffered, writer)?;
    drop_unprojectable(writer, &skipped)?;
    Ok(skipped)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn opencode_units(
    session_id: &str,
    message_id: &str,
    title: &str,
    session_kind: &'static str,
    rel_path: &str,
    time_created: i64,
    message_type: &str,
    row_sha256: &str,
    value: &Value,
    message_seq: i64,
    agent: Option<&str>,
    model: Option<&str>,
) -> Vec<Unit> {
    let mut units = Vec::new();
    let message_role = opencode_message_role(message_type);

    // Assistant and user messages carry their blocks in `content[]`. A user
    // message only contributes text (attachments/quotes never become tool or
    // reasoning units); system/synthetic text is message-level below.
    if matches!(message_type, "assistant" | "user") {
        if let Some(Value::Array(items)) = value.get("content") {
            for (index, item) in items.iter().enumerate() {
                let pointer = format!("/content/{index}");
                // Borrowed: the block is only read here, so the per-item clone
                // the owned `PartData::Block` entry point needed is gone.
                let outcome = classify_block(item);
                if message_type == "user"
                    && !matches!(outcome, PartOutcome::Text { is_tool: false, .. })
                {
                    continue;
                }
                let part_type = inline_part_type(item, &outcome);
                let locator = Locator::v2(session_id, message_id, &pointer);
                units.extend(opencode_block_units(
                    session_id,
                    title,
                    session_kind,
                    rel_path,
                    time_created,
                    message_role,
                    row_sha256,
                    locator,
                    item,
                    outcome,
                    part_type,
                    index as i64,
                    message_type,
                    message_seq,
                    agent,
                    model,
                    None,
                ));
            }
            return units;
        }
    }

    if let Some(Value::String(text)) = value.get("text") {
        if crate::recall::port::project::is_injected(value) || text.is_empty() {
            return units;
        }
        units.push(Unit {
            session_id: session_id.to_string(),
            session_kind,
            title: title.to_string(),
            rel_path: rel_path.to_string(),
            locator: Locator::v2(session_id, message_id, "/text"),
            timestamp_ms: time_created,
            role: message_role,
            kind: UNIT_KIND_TEXT,
            text: text.clone(),
            range_len: text.len() as u64,
            range_lines: super::projection_line_end(text),
            range_sha256: sha256_hex(text.as_bytes()),
            row_sha256: Some(row_sha256.to_string()),
            truncated: false,
            origin: ORIGIN_LIVE,
            message_type: message_type.to_string(),
            part_type: "message_text",
            part_ordinal: 0,
            message_seq,
            agent: agent.map(str::to_string),
            model: model.map(str::to_string),
            tool_name: None,
            call_id: None,
        });
    }
    units
}

/// Project one side-table part using the same block path and unit shape as an
/// inline item, but fingerprint the actual carrier row. A tool part yields up
/// to two units (input/output); text/reasoning yield at most one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn opencode_part_units(
    session_id: &str,
    message_id: &str,
    title: &str,
    session_kind: &'static str,
    rel_path: &str,
    time_created: i64,
    part: &session_parts::PartRow,
    message_type: &str,
    message_seq: i64,
    agent: Option<&str>,
    model: Option<&str>,
) -> Vec<Unit> {
    let Some(value) = part.value() else {
        cost::counter("index.opencode_part_not_object", 1);
        return Vec::new();
    };
    let data_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    if data_type != part.part_type {
        // `type` in the row is the identity; a body of another type is a
        // different part and must not be projected under this coordinate.
        cost::counter("index.opencode_part_type_mismatch", 1);
        return Vec::new();
    }
    let pointer = match part.part_type.as_str() {
        "text" => "/text",
        "reasoning" => "/reasoning",
        "tool" => "/state/input",
        _ => return Vec::new(),
    };
    // Borrowed entry point: the row's `data` is only read here.
    let outcome = classify_block(&value);
    let locator = Locator::v2_part(session_id, message_id, &part.id(), &part.part_type, pointer);
    opencode_block_units(
        session_id,
        title,
        session_kind,
        rel_path,
        time_created,
        opencode_message_role(message_type),
        &sha256_hex(&part.bytes),
        locator,
        &value,
        outcome,
        static_part_type(&part.part_type),
        part.ordinal,
        message_type,
        message_seq,
        agent,
        model,
        part.call_id.as_deref(),
    )
}

/// The block-level OpenCode projector shared by the V2 row builder
/// ([`opencode_units`]) and the stage-2 S5 archive fallback (V1 `part` blocks):
/// one `text` block becomes one text unit, one `reasoning` block one reasoning
/// unit, one `tool` block separate input and output units. The channel bodies
/// differ per unit while `range_*` always describe the whole block projection,
/// so a ref of either channel readback-verifies against the re-projected block.
///
/// Block parsing lives here (and in `classify_part`) only - no caller
/// re-parses blocks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn opencode_block_units(
    session_id: &str,
    title: &str,
    session_kind: &'static str,
    rel_path: &str,
    time_created: i64,
    message_role: &'static str,
    row_sha256: &str,
    locator: Locator,
    block: &Value,
    outcome: PartOutcome,
    part_type: &'static str,
    part_ordinal: i64,
    message_type: &str,
    message_seq: i64,
    agent: Option<&str>,
    model: Option<&str>,
    part_call_id: Option<&str>,
) -> Vec<Unit> {
    const PART_MAX_CHARS: usize = 20_000;
    let mut units = Vec::new();
    match outcome {
        PartOutcome::Text {
            projection,
            is_tool: false,
        } => {
            if projection.is_empty() {
                return units;
            }
            units.push(Unit {
                session_id: session_id.to_string(),
                session_kind,
                title: title.to_string(),
                rel_path: rel_path.to_string(),
                locator,
                timestamp_ms: time_created,
                role: message_role,
                kind: UNIT_KIND_TEXT,
                text: projection.clone(),
                range_len: projection.len() as u64,
                range_lines: super::projection_line_end(&projection),
                range_sha256: sha256_hex(projection.as_bytes()),
                row_sha256: Some(row_sha256.to_string()),
                truncated: false,
                origin: ORIGIN_LIVE,
                message_type: message_type.to_string(),
                part_type,
                part_ordinal,
                message_seq,
                agent: agent.map(str::to_string),
                model: model.map(str::to_string),
                tool_name: None,
                call_id: None,
            });
        }
        PartOutcome::Thinking { projection } => {
            if projection.is_empty() {
                return units;
            }
            let (text, truncated) = truncate_chars(&projection, PART_MAX_CHARS);
            units.push(Unit {
                session_id: session_id.to_string(),
                session_kind,
                title: title.to_string(),
                rel_path: rel_path.to_string(),
                locator,
                timestamp_ms: time_created,
                role: ROLE_ASSISTANT,
                kind: UNIT_KIND_REASONING,
                text,
                range_len: projection.len() as u64,
                range_lines: super::projection_line_end(&projection),
                range_sha256: sha256_hex(projection.as_bytes()),
                row_sha256: Some(row_sha256.to_string()),
                truncated,
                origin: ORIGIN_LIVE,
                message_type: message_type.to_string(),
                part_type,
                part_ordinal,
                message_seq,
                agent: agent.map(str::to_string),
                model: model.map(str::to_string),
                tool_name: None,
                call_id: None,
            });
        }
        PartOutcome::Text {
            projection,
            is_tool: true,
        } => {
            if projection.is_empty() {
                return units;
            }
            let range_len = projection.len() as u64;
            let range_lines = super::projection_line_end(&projection);
            let range_sha256 = sha256_hex(projection.as_bytes());
            let name = crate::recall::port::project::tool_part_name(block);
            let state = block.get("state");
            let input = state
                .and_then(|state| state.get("input"))
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            let input_full = format!(
                "{}\n{}",
                name.clone().unwrap_or_default(),
                compact_json(&input)
            );
            let (input_text, input_truncated) = truncate_chars(&input_full, PART_MAX_CHARS);
            let call_id = part_call_id
                .map(str::to_string)
                .or_else(|| tool_call_id(block));
            if !input_text.trim().is_empty() {
                units.push(Unit {
                    session_id: session_id.to_string(),
                    session_kind,
                    title: title.to_string(),
                    rel_path: rel_path.to_string(),
                    locator: locator.clone(),
                    timestamp_ms: time_created,
                    role: ROLE_ASSISTANT,
                    kind: UNIT_KIND_TOOL_INPUT,
                    text: input_text,
                    range_len,
                    range_lines,
                    range_sha256: range_sha256.clone(),
                    row_sha256: Some(row_sha256.to_string()),
                    truncated: input_truncated,
                    origin: ORIGIN_LIVE,
                    message_type: message_type.to_string(),
                    part_type,
                    part_ordinal,
                    message_seq,
                    agent: agent.map(str::to_string),
                    model: model.map(str::to_string),
                    tool_name: name.clone(),
                    call_id: call_id.clone(),
                });
            }
            match crate::recall::port::project::tool_part_output(state) {
                Ok(output) => {
                    let (output_text, truncated) = truncate_chars(&output, PART_MAX_CHARS);
                    if !output_text.trim().is_empty() {
                        let mut output_locator = locator;
                        // A side-table tool part is addressed by its channel,
                        // so input and output refs are different pointers over
                        // the same part row.
                        if output_locator.part_id.is_some()
                            && output_locator.session_message_id.is_some()
                        {
                            output_locator.pointer = Some("/state/output".to_string());
                        }
                        units.push(Unit {
                            session_id: session_id.to_string(),
                            session_kind,
                            title: title.to_string(),
                            rel_path: rel_path.to_string(),
                            locator: output_locator,
                            timestamp_ms: time_created,
                            role: ROLE_TOOL,
                            kind: UNIT_KIND_TOOL_OUTPUT,
                            text: output_text,
                            range_len,
                            range_lines,
                            range_sha256,
                            row_sha256: Some(row_sha256.to_string()),
                            truncated,
                            origin: ORIGIN_LIVE,
                            message_type: message_type.to_string(),
                            part_type,
                            part_ordinal,
                            message_seq,
                            agent: agent.map(str::to_string),
                            model: model.map(str::to_string),
                            tool_name: name,
                            call_id,
                        });
                    }
                }
                Err(_) => cost::counter("index.opencode_tool_output_unresolved", 1),
            }
        }
        _ => {}
    }
    units
}

/// Truncate by characters (never splitting one) and report whether it cut.
pub fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.len() <= max_chars {
        // Byte length bounds the character count: the string already fits, so
        // no scan (and no cut) is needed.
        return (text.to_string(), false);
    }
    // One scan to the boundary instead of `chars().count()` + `take()`.
    match text.char_indices().nth(max_chars) {
        Some((offset, _)) => (text[..offset].to_string(), true),
        None => (text.to_string(), false),
    }
}

// ---------------------------------------------------------------------------
// DSH session logs (`dsh-jsonl`)
// ---------------------------------------------------------------------------

/// One index unit per projected DSH unit. The locator keeps the logical line,
/// the block pointer and the event `seq`; nothing here depends on the physical
/// frame layout, so appending a frame keeps every existing `record_index`.
pub(crate) fn dsh_record_units(
    rel_path: &str,
    line_index: u64,
    value: &Value,
    row_sha256: &str,
    meta: &DshSessionMeta,
) -> Vec<Unit> {
    let DshEventOutcome::Units(units) = dsh::project_event(value) else {
        return Vec::new();
    };
    let timestamp_ms = dsh::event_time(value).unwrap_or(0);
    let event_seq = dsh::event_seq(value);
    let mut out = Vec::new();
    for unit in units {
        if unit.text.trim().is_empty() {
            continue;
        }
        let (indexed, truncated) = if unit.kind == UNIT_KIND_TOOL_OUTPUT {
            truncate_chars(&unit.text, TOOL_OUTPUT_MAX_CHARS)
        } else {
            (unit.text.clone(), false)
        };
        out.push(Unit {
            session_id: meta.session_id.clone(),
            session_kind: meta.session_kind,
            title: if meta.title.is_empty() {
                meta.session_id.clone()
            } else {
                meta.title.clone()
            },
            rel_path: rel_path.to_string(),
            locator: Locator::dsh(
                &meta.session_id,
                line_index,
                &unit.pointer,
                event_seq,
                Some(rel_path),
            ),
            timestamp_ms,
            role: unit.role,
            kind: unit.kind,
            text: indexed,
            range_len: unit.text.len() as u64,
            range_lines: super::projection_line_end(&unit.text),
            range_sha256: sha256_hex(unit.text.as_bytes()),
            row_sha256: Some(row_sha256.to_string()),
            truncated,
            origin: ORIGIN_LIVE,
            ..Unit::default()
        });
    }
    out
}

// An incomplete projection supplies readable rows but never an append cursor.
#[derive(serde::Deserialize, Serialize)]
struct DshGap {
    stamp: FileStamp,
    partial_tail: bool,
}

fn dsh_gaps(meta: &IndexMeta) -> Result<BTreeMap<String, DshGap>, BuildError> {
    match meta.watermark.get("dsh_pending") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| BuildError::Failed("invalid dsh pending paths".into())),
        None => Ok(BTreeMap::new()),
    }
}

fn dsh_records_checked(meta: &IndexMeta) -> bool {
    meta.watermark
        .get("dsh_records_checked")
        .and_then(Value::as_bool)
        == Some(true)
}

fn dsh_archive_gaps(meta: &IndexMeta) -> Result<BTreeMap<String, u64>, BuildError> {
    match meta.watermark.get("dsh_archive_invalid") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| BuildError::Failed("invalid dsh archive coverage".into())),
        None => Ok(BTreeMap::new()),
    }
}

fn dsh_gap_counts(
    detail: &mut Value,
    gaps: &BTreeMap<String, DshGap>,
    mut partial_tail: u64,
    mut corrupt_sessions: u64,
) {
    for gap in gaps.values() {
        if gap.partial_tail {
            partial_tail += 1;
        } else {
            corrupt_sessions += 1;
        }
    }
    if partial_tail > 0 {
        detail["partial_tail"] = json!(partial_tail);
    }
    if corrupt_sessions > 0 {
        detail["corrupt_sessions"] = json!(corrupt_sessions);
    }
}

fn discard_dsh_stamp(
    writer: &mut Writer<'_>,
    watermark: &mut DshWatermark,
    dir: &str,
) -> Result<(), BuildError> {
    if let Some(entry) = watermark.files.remove(dir) {
        writer
            .remove_rel_path(&entry.file)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
    }
    Ok(())
}

fn build_dsh(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    fallback: Option<&super::fallback::FallbackContext>,
    redactor: &Redactor,
    job: Option<&migration::Job>,
) -> Result<Stats, BuildError> {
    let live_scan = cost::phase("live_scan");
    let inventory = dsh::inventory(Path::new(&source.root)).map_err(BuildError::Unavailable)?;
    // Unchanged fast path: every carrier is byte-identical, no log is opened and
    // the report answers read-only from the stored meta (see the probe).
    if !rebuild {
        if let Some(stats) = dsh_unchanged_probe(source, index_path, fallback, redactor)? {
            return Ok(stats);
        }
    }
    let mut conn = open_writable(index_path)
        .map_err(|error| BuildError::Failed(format!("index cannot be opened: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| BuildError::Failed(format!("index transaction failed: {error}")))?;
    let previous = if job.is_some() {
        None
    } else {
        IndexMeta::load(&tx)
            .map_err(|error| BuildError::Failed(format!("index meta unreadable: {error}")))?
    };
    let identity = fallback.as_ref().map(|context| context.identity());
    let identity_reason = rebuild_reason(previous.as_ref(), source, identity.as_ref(), redactor)
        .or_else(|| {
            previous
                .as_ref()
                .filter(|meta| !super::fallback::registry_valid(&tx, meta))
                .map(|_| "fallback_registry_incomplete")
        });
    let identity_changed = previous.is_none() || identity_reason.is_some();
    let mut watermark = if rebuild || identity_changed {
        DshWatermark::new()
    } else {
        previous
            .as_ref()
            .and_then(|meta| serde_json::from_value::<DshWatermark>(meta.watermark.clone()).ok())
            .unwrap_or_else(DshWatermark::new)
    };
    let mut writer = Writer::new(&tx, &source.source_id, redactor);
    writer.job = job;
    if rebuild || identity_changed {
        writer
            .reset()
            .map_err(|error| BuildError::Failed(format!("index clear failed: {error}")))?;
    }
    // Before record coverage was tracked a complete frame stamp could
    // include invalid JSON. Certify retained carriers once without replacing
    // healthy units or vectors. All new or changed carriers are read below.
    let records_checked = previous.as_ref().is_some_and(dsh_records_checked);
    let mut old_gaps = match &previous {
        Some(meta) if !rebuild && !identity_changed => dsh_gaps(meta)?,
        _ => BTreeMap::new(),
    };
    let mut pending = BTreeMap::new();
    // Membership set, not a list: the stale-file diff below is O(N), never O(N²).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut corrupt_sessions = 0u64;
    let mut unclassified_tails = 0u64;
    let mut unsupported_sessions = inventory.unsupported.len() as u64;
    let mut generation_rebuilt = false;
    // Carriers of sessions an older writer renamed in place: the repair recorded
    // them and no disk byte moved since, so nothing in `decide_dsh` can see them.
    // A reset build re-projects everything anyway.
    let relabelled: Vec<String> = if rebuild || identity_changed {
        Vec::new()
    } else {
        super::narrow_relabel_paths(&tx)
            .map_err(|error| BuildError::Failed(format!("relabel list unreadable: {error}")))?
    };
    for session in &inventory.sessions {
        seen.insert(session.rel_dir.clone());
        let Some(meta_stamp) = super::stamp::file_stamp_full(&session.path) else {
            corrupt_sessions += 1;
            discard_dsh_stamp(&mut writer, &mut watermark, &session.rel_dir)?;
            continue;
        };
        if let Some(gap) = old_gaps.remove(&session.rel_path) {
            if records_checked
                && file_stamp_unchanged(&gap.stamp, &meta_stamp)
                && !relabelled.contains(&session.rel_path)
            {
                pending.insert(session.rel_path.clone(), gap);
                continue;
            }
            writer
                .remove_rel_path(&session.rel_path)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
        }
        let size = meta_stamp.size;
        let mtime_ns = meta_stamp.mtime_ns;
        let change_time_ns = meta_stamp.change_time_ns;
        let identity = meta_stamp.identity;
        let recorded = watermark.files.get(&session.rel_dir).cloned();
        // The title is content and an older writer changed it in `units` only,
        // so every digest of this carrier still describes the old label while no
        // byte on disk moved. The repair named the session; re-read the carrier
        // so the projector writes the digests a rebuild would write. Its own
        // reason: this is not a carrier change.
        let plan = if relabelled.iter().any(|rel| rel == &session.rel_path) {
            CarrierPlan::Rescan("narrow_relabel")
        } else {
            decide_dsh(
                recorded.as_ref(),
                &session.rel_path,
                size,
                mtime_ns,
                change_time_ns,
                identity.as_deref(),
                &session.path,
            )
        };
        let plan = if !records_checked
            && matches!(
                &plan,
                CarrierPlan::Unchanged { .. } | CarrierPlan::MtimeOnly
            ) {
            cost::counter("index.dsh_record_checks", 1);
            match dsh::open_log(&session.path, &session.rel_path) {
                Ok(log)
                    if log.state == dsh::DshReadState::Complete
                        && matches!(dsh::checked_meta(&log, &session.dir_name), Some((_, 0))) =>
                {
                    plan
                }
                _ => CarrierPlan::Rescan("dsh_record_gap"),
            }
        } else {
            plan
        };
        let (mut start_line, mut must_rebuild) = match plan {
            CarrierPlan::Unchanged { fill: false } => continue,
            CarrierPlan::Unchanged { fill: true } => {
                if let Some(entry) = recorded {
                    let (head_probe, anchor_probe) = fresh_probes(&session.path, entry.size, None);
                    watermark.files.insert(
                        session.rel_dir.clone(),
                        DshFile {
                            head_probe,
                            anchor_probe,
                            file_identity: keep_identity(identity.as_deref(), &entry.file_identity),
                            change_time_ns: keep_change_time(change_time_ns, entry.change_time_ns),
                            ..entry
                        },
                    );
                }
                continue;
            }
            CarrierPlan::MtimeOnly => {
                let entry = recorded.expect("MtimeOnly requires a watermark");
                cost::counter("index.mtime_only_refresh", 1);
                watermark.files.insert(
                    session.rel_dir.clone(),
                    DshFile {
                        mtime_ns,
                        file_identity: keep_identity(identity.as_deref(), &entry.file_identity),
                        change_time_ns: keep_change_time(change_time_ns, entry.change_time_ns),
                        ..entry
                    },
                );
                continue;
            }
            CarrierPlan::Append { lines, .. } => (lines, false),
            // A DSH carrier's committed offset is its physical length, so
            // `decide_dsh` never produces this plan.
            CarrierPlan::CompleteTail { .. } => (0, true),
            CarrierPlan::Rescan(reason) => {
                note_rescan_reason(reason);
                (0, true)
            }
        };
        // The decoder already has the whole bounded carrier. Verify the
        // committed prefix before skipping lines and stamp the same buffer,
        // with no second file read.
        let mut full_sha256 = String::new();
        let mut physical_len = 0;
        let mut prefix_matches = false;
        let log = match dsh::open_index_log(&session.path, &session.rel_path, &mut |bytes| {
            use crate::recall::hash::hex_lookup;
            use sha2::{Digest, Sha256};
            physical_len = bytes.len() as u64;
            let mut hasher = Sha256::new();
            let mut remainder = bytes;
            if let Some(entry) = recorded
                .as_ref()
                .filter(|old| start_line > 0 && old.size <= physical_len)
            {
                let (prefix, tail) = bytes.split_at(entry.size as usize);
                hasher.update(prefix);
                prefix_matches = hex_lookup(&hasher.clone().finalize()) == entry.full_sha256;
                remainder = tail;
            }
            hasher.update(remainder);
            full_sha256 = hex_lookup(&hasher.finalize());
        }) {
            Ok(log) => log,
            Err(_) => {
                corrupt_sessions += 1;
                discard_dsh_stamp(&mut writer, &mut watermark, &session.rel_dir)?;
                continue;
            }
        };
        if physical_len != size {
            return Err(BuildError::Failed("source_changed_during_build".into()));
        }
        if start_line > log.line_count() {
            // The file grew but lost lines (restored/rewritten prefix, or a
            // watermark written by a build that counted differently): the
            // recorded cursor is not a valid logical offset any more, so the
            // carrier is read again in full. Counted like every other rescan.
            if !must_rebuild {
                note_rescan_reason("dsh_line_regression");
            }
            start_line = 0;
            must_rebuild = true;
        }
        if start_line > 0 && !prefix_matches {
            note_rescan_reason("full_digest_mismatch");
            start_line = 0;
            must_rebuild = true;
        }
        // The session title is part of every unit's content digest, and it can
        // arrive after the messages it names (`session/title`). A rename must
        // therefore re-project the session, not relabel it: an in-place relabel
        // would leave the digests describing the old title.
        let scanned_meta = dsh::checked_meta(&log, &session.dir_name);
        if let Some((meta, _)) = &scanned_meta {
            if !must_rebuild
                && start_line > 0
                && dsh_title_changed(&tx, &session.rel_path, meta, redactor)
                    .map_err(|error| BuildError::Failed(error.to_string()))?
            {
                note_rescan_reason("dsh_title_changed");
                start_line = 0;
                must_rebuild = true;
            }
        }
        if must_rebuild && job.is_none() {
            if recorded
                .as_ref()
                .map(|entry| entry.file != session.rel_path)
                .unwrap_or(false)
            {
                generation_rebuilt = true;
            }
            writer
                .remove_rel_path(&session.rel_path)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            if let Some(entry) = &recorded {
                if entry.file != session.rel_path {
                    writer
                        .remove_rel_path(&entry.file)
                        .map_err(|error| BuildError::Failed(error.to_string()))?;
                }
            }
        }
        let Some((meta, invalid)) = scanned_meta else {
            unsupported_sessions += 1;
            match log.state {
                dsh::DshReadState::PartialTail => unclassified_tails += 1,
                dsh::DshReadState::Corrupt => corrupt_sessions += 1,
                dsh::DshReadState::Complete => {}
            }
            discard_dsh_stamp(&mut writer, &mut watermark, &session.rel_dir)?;
            continue;
        };
        let mut lines = 0u64;
        for line in log.lines() {
            lines += 1;
            if line.index < start_line {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
                continue;
            };
            let row_sha256 = sha256_hex(line.bytes);
            for unit in dsh_record_units(&session.rel_path, line.index, &value, &row_sha256, &meta)
            {
                writer.insert(&unit).map_err(|error| {
                    BuildError::Failed(format!("{}: {error}", session.rel_path))
                })?;
            }
        }
        if invalid == 0 && log.state == dsh::DshReadState::Complete {
            let (head_probe, anchor_probe) = fresh_probes(&session.path, size, None);
            watermark.files.insert(
                session.rel_dir.clone(),
                DshFile {
                    file: session.rel_path.clone(),
                    size,
                    mtime_ns,
                    lines,
                    head_probe,
                    anchor_probe,
                    file_identity: keep_identity(
                        identity.as_deref(),
                        recorded
                            .as_ref()
                            .map(|entry| entry.file_identity.as_str())
                            .unwrap_or(""),
                    ),
                    change_time_ns: keep_change_time(
                        change_time_ns,
                        recorded
                            .as_ref()
                            .map(|entry| entry.change_time_ns)
                            .unwrap_or(0),
                    ),
                    full_sha256,
                },
            );
        } else {
            // A prior complete stamp now describes a different projection.
            // Even restoring those exact bytes must reinsert any lost rows.
            watermark.files.remove(&session.rel_dir);
            pending.insert(
                session.rel_path.clone(),
                DshGap {
                    stamp: FileStamp {
                        size,
                        mtime_ns,
                        file_identity: identity.unwrap_or_default(),
                        change_time_ns,
                    },
                    partial_tail: invalid == 0 && log.state == dsh::DshReadState::PartialTail,
                },
            );
        }
    }
    // Pending projections have no complete watermark; remove their readable
    // rows on deletion or generation switch as well.
    for path in old_gaps.keys() {
        writer
            .remove_rel_path(path)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
    }
    let stale: Vec<String> = watermark
        .files
        .keys()
        .filter(|rel| !seen.contains(*rel))
        .cloned()
        .collect();
    for rel in stale {
        discard_dsh_stamp(&mut writer, &mut watermark, &rel)?;
    }

    drop(live_scan);
    // Archive fallback (stage-2 S5): a session whose carrier is gone from the
    // live root keeps its units, built from the committed logical ranges with
    // the same DSH projector and marked `origin = archive`. A failure degrades
    // the detail block, never the live build.
    writer.prune_private(true)?;
    let mut archive_report = super::fallback::Report::new();
    let mut archive_invalid = BTreeMap::new();
    if let Some(context) = fallback {
        let validate_registered = !records_checked
            || previous
                .as_ref()
                .and_then(|m| m.fallback.as_ref())
                .is_none();
        if let Some(old) = previous
            .as_ref()
            .filter(|_| !rebuild && !identity_changed && !validate_registered)
        {
            archive_invalid = dsh_archive_gaps(old)?;
        }
        archive_report = super::fallback::apply_dsh(
            context,
            source,
            &mut writer,
            validate_registered,
            &mut archive_invalid,
        )
        .map_err(|error| BuildError::Failed(format!("archive projection failed: {error}")))?;
    }
    writer.prune_private(false)?;

    let finalize = cost::phase("finalize");
    let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
        .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
    let rows = counts.rows;
    let mut meta = IndexMeta::new(source, Value::Null, redactor);
    meta.rows = rows;
    meta.built_at_ms = super::now_ms();
    meta.newest_unit_ts = counts.newest_unit_ts;
    meta.redacted_units = counts.redacted_units;
    meta.redacted_fields = counts.redacted_fields;
    meta.watermark = serde_json::to_value(&watermark).unwrap_or(Value::Null);
    let mut detail = json!({ "files": watermark.files.len() });
    if !archive_invalid.is_empty() {
        corrupt_sessions += archive_invalid.len() as u64;
        meta.watermark["dsh_archive_invalid"] = json!(archive_invalid);
    }
    dsh_gap_counts(&mut detail, &pending, unclassified_tails, corrupt_sessions);
    if let Some(count) = detail.get("corrupt_sessions") {
        meta.watermark["corrupt_sessions"] = count.clone();
    }
    meta.watermark["dsh_records_checked"] = json!(true);
    if !pending.is_empty() {
        meta.watermark["dsh_pending"] = json!(pending);
    }
    if let Some(context) = fallback {
        if context.available() && archive_report.reason.is_none() {
            context.record_inventory(&mut meta, archive_report.archive_only_sessions);
        }
    }
    if job.is_some() {
        migration::Job::preserve(&tx)?;
    }
    meta.store_for_source(source, &tx)
        .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    // After `meta` is rewritten (that write clears the table): the narrow-table
    // fingerprint the next open compares against.
    super::record_narrow_fingerprint(&tx)
        .map_err(|error| BuildError::Failed(format!("index fingerprint write failed: {error}")))?;
    // The finalize stage ends here: the commit and the report are not part of it.
    drop(finalize);
    let added = writer.added;
    let removed = writer.removed;
    let rebuilt = writer.rebuilt;
    let redacted_units = counts.redacted_units;
    let redacted_fields = counts.redacted_fields;
    if let Some(job) = job {
        job.seal(&tx)?;
    }
    if !config.still_current() {
        return Err(BuildError::Failed("configuration_changed".into()));
    }
    tx.commit()
        .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;

    if unsupported_sessions > 0 {
        detail["unsupported_sessions"] = json!(unsupported_sessions);
    }
    if let Some(context) = fallback {
        // Coverage is distinct from the registration proving which
        // authorized carrier supplied the independently readable rows.
        archive_report.disclose_dsh_gaps(&archive_invalid);
        detail["archive"] = context.detail(&archive_report, identity_reason);
    }
    Ok(Stats {
        rows,
        added,
        removed,
        rebuilt: rebuilt || generation_rebuilt,
        redacted_units,
        redacted_fields,
        reason: if rebuild { None } else { identity_reason },
        detail: Some(detail),
    })
}

// ---------------------------------------------------------------------------
// Carrier change classification (JSONL and DSH share one table)
// ---------------------------------------------------------------------------

/// What one index round does with one carrier. The decision table is the
/// `watermark` module documentation; both carriers use it, with the committed
/// offset of a JSONL file and the committed physical length of a DSH carrier
/// playing the same role for the anchor probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarrierPlan {
    /// Nothing changed. `fill` is set when the stored entry lacks a field this
    /// build writes (a watermark from before implementation-004a): the entry is
    /// completed from two windows, without reading the body or rescanning.
    Unchanged { fill: bool },
    /// The bytes are the same and only the timestamp moved: record the mtime,
    /// read nothing (`index.mtime_only_refresh`).
    MtimeOnly,
    /// Same length, same verified prefix, but the carrier ended in an
    /// uncommitted fragment last round and that fragment is now a complete line
    /// (the probes cannot see past the committed offset). Re-read **from the
    /// committed offset only** — the tail, never the file.
    CompleteTail { offset: u64, lines: u64 },
    /// The recorded prefix is verified: resume after it.
    Append { offset: u64, lines: u64 },
    /// Read the carrier in full; the reason names the counter.
    Rescan(&'static str),
}

/// The verdict of comparing the recorded probes with the file's prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probes {
    Match,
    /// Different bytes, or a window that could not be read. A prefix this build
    /// could not verify is never resumed on.
    Mismatch,
    /// The watermark predates the probes: nothing to compare, so the branch
    /// keeps its pre-004a behaviour.
    Absent,
}

fn compare_probes(
    path: &Path,
    head: &str,
    anchor: &str,
    offset: u64,
    opened: Option<&mut File>,
) -> Probes {
    if head.is_empty() || anchor.is_empty() {
        return Probes::Absent;
    }
    let probes = match opened {
        Some(file) => super::stamp::probes_from_file(file, offset),
        None => super::stamp::probes(path, offset),
    };
    match probes {
        Some((now_head, now_anchor)) if now_head == head && now_anchor == anchor => Probes::Match,
        _ => Probes::Mismatch,
    }
}

/// A different file at the same path (rotation, copy-then-rename, a tool that
/// writes a new file) is never an append and never a no-op. An identity that is
/// absent on either side carries no claim.
pub(super) fn identity_changed(stored: &str, current: Option<&str>) -> bool {
    !stored.is_empty() && current.map(|current| current != stored).unwrap_or(false)
}

/// The identity to store. A handle that cannot be queried right now must not
/// erase an identity that is still true: erasing it would silence the
/// replacement signal for every later round, so the recorded value is kept.
fn keep_identity(current: Option<&str>, recorded: &str) -> String {
    match current {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => recorded.to_string(),
    }
}

/// NTFS change time moved since the watermark was recorded. A same-size
/// in-place rewrite with preserved `mtime` advances NTFS `ChangeTime`, so
/// checking it routes the carrier to content probes instead of trusting
/// equal `size + mtime`.
pub(super) fn change_time_moved(stored: u128, current: u128) -> bool {
    stored != 0 && current != 0 && current != stored
}

fn keep_change_time(current: u128, recorded: u128) -> u128 {
    if current != 0 {
        current
    } else {
        recorded
    }
}

/// Does the stored entry lack a field this build writes?
fn entry_needs_fill(
    head: &str,
    anchor: &str,
    identity: &str,
    current_identity: Option<&str>,
    stored_change_time: u128,
    current_change_time: u128,
) -> bool {
    head.is_empty()
        || anchor.is_empty()
        || (identity.is_empty() && current_identity.is_some())
        || (stored_change_time == 0 && current_change_time != 0)
}

fn file_stamp_unchanged(stored: &FileStamp, current: &super::stamp::FileMetaStamp) -> bool {
    stored.size == current.size
        && stored.mtime_ns == current.mtime_ns
        && !identity_changed(&stored.file_identity, current.identity.as_deref())
        && !(stored.file_identity.is_empty() && current.identity.is_some())
        && !change_time_moved(stored.change_time_ns, current.change_time_ns)
        && !(stored.change_time_ns == 0 && current.change_time_ns != 0)
}

/// One JSONL carrier's plan for this round.
#[allow(clippy::too_many_arguments)]
fn decide_jsonl(
    recorded: Option<&JsonlFile>,
    size: u64,
    mtime_ns: u128,
    change_time_ns: u128,
    identity: Option<&str>,
    path: &Path,
    compressed: bool,
    mut opened: Option<&mut File>,
) -> CarrierPlan {
    let Some(entry) = recorded else {
        return CarrierPlan::Rescan("new_file");
    };
    if size < entry.size || size < entry.offset {
        return CarrierPlan::Rescan("size_regression");
    }
    if identity_changed(&entry.file_identity, identity) {
        return CarrierPlan::Rescan("file_identity_changed");
    }
    if size == entry.size {
        if mtime_ns == entry.mtime_ns && !change_time_moved(entry.change_time_ns, change_time_ns) {
            return CarrierPlan::Unchanged {
                fill: entry_needs_fill(
                    &entry.head_probe,
                    &entry.anchor_probe,
                    &entry.file_identity,
                    identity,
                    entry.change_time_ns,
                    change_time_ns,
                ),
            };
        }
        // Same size, new timestamp or NTFS change time: only the probes
        // separate "touched" from "rewritten in place". The probes never see
        // the middle of the file (`W1-F2`), so a same-length verdict also
        // needs the stored full-file digest to match — a missing or differing
        // digest is a rescan, and the rescan stores a fresh digest.
        return match compare_probes(
            path,
            &entry.head_probe,
            &entry.anchor_probe,
            entry.offset,
            opened.as_mut().map(|file| &mut **file),
        ) {
            // A round that stopped at a half-written final line left
            // `offset < size`: verify the committed prefix `0..entry.offset`
            // digest before taking `CompleteTail` so a middle-file edit can
            // never survive (`W1-F2`).
            Probes::Match if entry.offset < size => {
                match prefix_digest_matches(&entry.full_sha256, path, entry.offset, opened) {
                    FullDigestState::Verified => CarrierPlan::CompleteTail {
                        offset: entry.offset,
                        lines: entry.lines,
                    },
                    FullDigestState::Mismatch => CarrierPlan::Rescan("full_digest_mismatch"),
                    FullDigestState::Missing => CarrierPlan::Rescan("same_size_mtime_changed"),
                }
            }
            Probes::Match => match prefix_digest_matches(&entry.full_sha256, path, size, opened) {
                FullDigestState::Verified => CarrierPlan::MtimeOnly,
                FullDigestState::Mismatch => CarrierPlan::Rescan("full_digest_mismatch"),
                FullDigestState::Missing => CarrierPlan::Rescan("same_size_mtime_changed"),
            },
            Probes::Mismatch => CarrierPlan::Rescan("probe_mismatch"),
            Probes::Absent => CarrierPlan::Rescan("same_size_mtime_changed"),
        };
    }
    // A compressed carrier never appends: Codex decompresses to `.jsonl` first,
    // and then `dedupe_siblings` hands over the plain file (a different file
    // identity, so it rescans). Growth means the archive was rebuilt, and the
    // only safe answer is a full re-read of the decompressed stream.
    if compressed {
        return CarrierPlan::Rescan("compressed_grew");
    }
    // The file grew. A backwards timestamp still means "appended bytes are not
    // proven" (restored copy, clock skew, prefix rewrite): that branch is kept.
    if mtime_ns < entry.mtime_ns {
        return CarrierPlan::Rescan("mtime_regression");
    }
    match compare_probes(
        path,
        &entry.head_probe,
        &entry.anchor_probe,
        entry.offset,
        opened.as_mut().map(|file| &mut **file),
    ) {
        Probes::Mismatch => CarrierPlan::Rescan("probe_mismatch"),
        // Provisional. Before using the old cursor the scanner proves
        // the committed prefix and whole cut in the same sequential pass.
        Probes::Match | Probes::Absent => CarrierPlan::Append {
            offset: entry.offset,
            lines: entry.lines,
        },
    }
}

/// One DSH carrier's plan for this round. A different carrier name is a
/// generation switch (the session was rewritten by a newer DSH), which the
/// `file_identity_changed` counter already named before this batch.
fn decide_dsh(
    recorded: Option<&DshFile>,
    rel_path: &str,
    size: u64,
    mtime_ns: u128,
    change_time_ns: u128,
    identity: Option<&str>,
    path: &Path,
) -> CarrierPlan {
    let Some(entry) = recorded else {
        return CarrierPlan::Rescan("new_file");
    };
    if entry.file != rel_path {
        return CarrierPlan::Rescan("file_identity_changed");
    }
    if size < entry.size {
        return CarrierPlan::Rescan("size_regression");
    }
    if identity_changed(&entry.file_identity, identity) {
        return CarrierPlan::Rescan("file_identity_changed");
    }
    if size == entry.size {
        if mtime_ns == entry.mtime_ns && !change_time_moved(entry.change_time_ns, change_time_ns) {
            return CarrierPlan::Unchanged {
                fill: entry_needs_fill(
                    &entry.head_probe,
                    &entry.anchor_probe,
                    &entry.file_identity,
                    identity,
                    entry.change_time_ns,
                    change_time_ns,
                ),
            };
        }
        // A backwards timestamp at an unchanged length is the same case: the
        // probes decide, and equal bytes mean nothing was appended. The probes
        // never see the middle of the carrier (`W1-F2`), so `MtimeOnly` also
        // needs the stored full-file digest to match — a missing or differing
        // digest is a rescan, and the rescan stores a fresh digest.
        return match compare_probes(
            path,
            &entry.head_probe,
            &entry.anchor_probe,
            entry.size,
            None,
        ) {
            Probes::Match => match full_digest_matches(&entry.full_sha256, path) {
                FullDigestState::Verified => CarrierPlan::MtimeOnly,
                FullDigestState::Mismatch => CarrierPlan::Rescan("full_digest_mismatch"),
                FullDigestState::Missing => CarrierPlan::Rescan("same_size_mtime_changed"),
            },
            Probes::Mismatch => CarrierPlan::Rescan("probe_mismatch"),
            Probes::Absent => CarrierPlan::Rescan("same_size_mtime_changed"),
        };
    }
    if mtime_ns < entry.mtime_ns {
        return CarrierPlan::Rescan("mtime_regression");
    }
    match compare_probes(
        path,
        &entry.head_probe,
        &entry.anchor_probe,
        entry.size,
        None,
    ) {
        Probes::Mismatch => CarrierPlan::Rescan("probe_mismatch"),
        // Provisional until the decoder verifies the entire old byte prefix.
        Probes::Match | Probes::Absent => CarrierPlan::Append {
            offset: entry.size,
            lines: entry.lines,
        },
    }
}

/// Probes for the entry just written. A window that cannot be read leaves both
/// empty: the next round reads that as "absent" (the pre-004a rule) instead of
/// trusting bytes it could not verify.
fn fresh_probes(path: &Path, offset: u64, opened: Option<&mut File>) -> (String, String) {
    match opened {
        Some(file) => super::stamp::probes_from_file(file, offset).unwrap_or_default(),
        None => super::stamp::probes(path, offset).unwrap_or_default(),
    }
}

/// Whether the stored full-file digest of a watermark entry still matches the
/// bytes on disk (`W1-F2`). `Missing` covers both a watermark written before
/// the field existed and an unreadable file: neither ever clears a same-length
/// carrier as `MtimeOnly`.
/// Stream-hash the whole carrier without materializing it (`W1-F2`).
/// `None` when the file cannot be read: an undecidable carrier is never
/// cleared as `MtimeOnly`.
fn full_file_sha256(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut file = File::open(path).ok()?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(crate::recall::hash::hex_lookup(&hasher.finalize()))
}

/// Whether the stored full-file digest of a watermark entry still matches the
/// bytes on disk (`W1-F2`). `Missing` covers a watermark written before the
/// field existed; `Mismatch` covers a differing digest and an unreadable
/// file. Neither ever clears a same-length carrier as `MtimeOnly`.
enum FullDigestState {
    Verified,
    Mismatch,
    Missing,
}

/// Hash both boundaries in one read. Using a second, independent read
/// for the outer digest could bless an intervening rewrite of the middle.
/// A writer may continue beyond 'cut' without changing either proof.
fn carrier_proof(
    path: &Path,
    opened: Option<&mut File>,
    prefix: u64,
    cut: u64,
) -> Result<(String, String), BuildError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let unavailable = || BuildError::Failed("carrier prefix unavailable".into());
    let mut owned;
    let input = match opened {
        Some(file) => file,
        None => {
            owned = File::open(path).map_err(|_| unavailable())?;
            &mut owned
        }
    };
    input.seek(SeekFrom::Start(0)).map_err(|_| unavailable())?;
    let mut h = Sha256::new();
    if prefix > cut
        || std::io::copy(&mut std::io::Read::by_ref(input).take(prefix), &mut h).ok()
            != Some(prefix)
    {
        return Err(unavailable());
    }
    let before = crate::recall::hash::hex_lookup(&h.clone().finalize());
    let remain = cut - prefix;
    if std::io::copy(&mut std::io::Read::by_ref(input).take(remain), &mut h).ok() != Some(remain) {
        return Err(unavailable());
    }
    cost::counter("index.jsonl_proof_bytes", cut);
    Ok((before, crate::recall::hash::hex_lookup(&h.finalize())))
}

fn prefix_file_sha256(path: &Path, limit: u64) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut limited = file.take(limit);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = limited.read(&mut buf).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total = total.saturating_add(read as u64);
    }
    if total != limit {
        return None;
    }
    Some(crate::recall::hash::hex_lookup(&hasher.finalize()))
}

fn prefix_digest_matches(
    stored: &str,
    path: &Path,
    offset: u64,
    opened: Option<&mut File>,
) -> FullDigestState {
    if stored.is_empty() {
        return FullDigestState::Missing;
    }
    let current = match opened {
        Some(file) => migration::jsonl::opened_digest(file, offset),
        None => prefix_file_sha256(path, offset),
    };
    match current {
        Some(digest) if digest == stored => FullDigestState::Verified,
        _ => FullDigestState::Mismatch,
    }
}

fn full_digest_matches(stored: &str, path: &Path) -> FullDigestState {
    if stored.is_empty() {
        return FullDigestState::Missing;
    }
    match full_file_sha256(path) {
        Some(digest) if digest == stored => FullDigestState::Verified,
        _ => FullDigestState::Mismatch,
    }
}

fn file_stamp_from_file(file: &File) -> Option<(u64, u128)> {
    let metadata = file.metadata().ok()?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    Some((metadata.len(), mtime))
}

/// Does the index hold a different title for this carrier than the one the log
/// now names? `rel_path` is indexed in `doc_keys`, so this is one lookup plus one
/// row read; a session that has no rows yet is "unchanged" (nothing to fix).
fn dsh_title_changed(
    conn: &Connection,
    rel_path: &str,
    meta: &dsh::DshSessionMeta,
    redactor: &Redactor,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let stored: Option<String> = conn
        .query_row(
            "SELECT title FROM units WHERE rowid = \
             (SELECT rowid FROM doc_keys WHERE rel_path = ?1 LIMIT 1)",
            params![rel_path],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(stored) = stored else {
        return Ok(false);
    };
    let expected = if meta.title.is_empty() {
        meta.session_id.clone()
    } else {
        meta.title.clone()
    };
    let (expected, _) = redactor.redact(&expected);
    Ok(stored != expected.as_ref())
}

fn note_rescan_reason(reason: &'static str) {
    if cost::is_recording() {
        cost::counter(&format!("index.full_rescan.{reason}"), 1);
    }
}

/// Labels the index already holds, keyed by session. A JSONL append round only
/// sees the new tail; the label was written by an earlier round.
fn load_session_titles(conn: &Connection) -> rusqlite::Result<BTreeMap<String, String>> {
    let mut statement = conn.prepare(
        "SELECT session_id, title FROM sessions WHERE title IS NOT NULL AND title <> ''",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut titles = BTreeMap::new();
    for row in rows {
        let (session_id, title) = row?;
        titles.insert(session_id, title);
    }
    Ok(titles)
}

/// Persist labels observed by a build even when the carrier that carries them
/// produced no new unit.
///
/// An append-only rollout can gain a title record (`ai-title`, an AI title, a
/// DSH `session/title` event) without gaining a body row. A Codex thread title
/// can change in the state database while its rollout is byte-identical. In both
/// cases `Writer::insert` never runs, so the label would keep its old value.
/// This pass compares the small label map with `sessions` and writes only real
/// changes, preserving a no-change round's zero-write property.
fn refresh_session_labels(
    reprojected: &BTreeSet<String>,
    conn: &Connection,
    titles: &BTreeMap<String, String>,
    redactor: &Redactor,
) -> rusqlite::Result<u64> {
    let existing = load_session_titles(conn)?;
    // Reprojecting the live units already persisted their new title.
    // Count each affected session exactly once, including withdrawals.
    let mut changed = reprojected.len() as u64;
    for (session_id, title) in titles {
        let (title, _) = redactor.redact(title);
        let title = title.trim();
        if title.is_empty() || title == session_id {
            continue;
        }
        if existing.get(session_id).map(String::as_str) == Some(title) {
            continue;
        }
        conn.execute(
            "INSERT INTO sessions(session_id, title, session_kind) VALUES \
             (?1, ?2, COALESCE((SELECT session_kind FROM sessions WHERE session_id = ?1), 'interactive')) \
             ON CONFLICT(session_id) DO UPDATE SET title = excluded.title",
            params![session_id, title],
        )?;
        changed += u64::from(!reprojected.contains(session_id));
    }
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn build_jsonl(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    fallback: Option<&super::fallback::FallbackContext>,
    redactor: &Redactor,
    job: Option<&migration::Job>,
    cut: Option<&revision::JsonlCut>,
) -> Result<Stats, BuildError> {
    let live_scan = cost::phase("live_scan");
    let files = if let Some(cut) = cut {
        cut.selection()
    } else {
        match source.kind {
            SourceKind::Codex => codex_files(source)?,
            SourceKind::ClaudeCode => claude_code::transcript_files(Path::new(&source.root))
                .map_err(BuildError::Unavailable)?,
            SourceKind::Workbuddy => workbuddy::transcript_files(Path::new(&source.root))
                .map_err(BuildError::Unavailable)?,
            _ => return Err(BuildError::Unsupported("not a JSONL source".to_string())),
        }
    };
    // Unchanged fast path: every carrier is byte-identical to what the last
    // round indexed (stamp-verified, no probe reads), the archive registry has
    // nothing to do and the external Codex labels did not move. The round then
    // answers from the stored `meta` through a read-only connection — no write
    // transaction, no `meta` rewrite, no finalize pass, no fsync.
    if !rebuild && job.is_none() {
        if let Some(stats) = jsonl_unchanged_probe(source, index_path, &files, fallback, redactor)?
        {
            return Ok(stats);
        }
    }
    let mut conn = open_writable(index_path)
        .map_err(|error| BuildError::Failed(format!("index cannot be opened: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| BuildError::Failed(format!("index transaction failed: {error}")))?;
    let previous = if job.is_some() {
        None
    } else {
        IndexMeta::load(&tx)
            .map_err(|error| BuildError::Failed(format!("index meta unreadable: {error}")))?
    };
    let identity = fallback.as_ref().map(|context| context.identity());
    let identity_reason = rebuild_reason(previous.as_ref(), source, identity.as_ref(), redactor)
        .or_else(|| {
            previous
                .as_ref()
                .filter(|meta| !super::fallback::registry_valid(&tx, meta))
                .map(|_| "fallback_registry_incomplete")
        });
    let identity_changed = previous.is_none() || identity_reason.is_some();
    let mut watermark = if rebuild || identity_changed {
        JsonlWatermark::new()
    } else {
        previous
            .as_ref()
            .and_then(|meta| serde_json::from_value::<JsonlWatermark>(meta.watermark.clone()).ok())
            .unwrap_or_else(JsonlWatermark::new)
    };
    let mut writer = Writer::new(&tx, &source.source_id, redactor);
    writer.job = job;
    if rebuild || identity_changed {
        writer
            .reset()
            .map_err(|error| BuildError::Failed(format!("index clear failed: {error}")))?;
    }
    // Labels already indexed: an append round sees only the new tail, so a
    // title written in an earlier round has to come from the index, not from
    // the bytes this round reads.
    let mut titles = load_session_titles(&tx)
        .map_err(|error| BuildError::Failed(format!("session labels unreadable: {error}")))?;
    // Retired labels have their own authorization and are never defaults
    // for a reappearing live file, even when it has the same session id.
    for session in writer
        .archive_sessions()
        .map_err(|e| BuildError::Failed(e.to_string()))?
    {
        titles.remove(&session);
    }
    let mut relabel = BTreeSet::new();
    let mut relabeled_sessions = BTreeSet::new();
    if source.kind == SourceKind::Codex {
        // A changed or withdrawn external title affects the FTS row,
        // redaction counters, vector input, and the narrow label. Reproject
        // only its live carriers, even when their bytes have not changed.
        let labels = codex::load_titles(Path::new(&source.root), source);
        if !watermark.files.is_empty() {
            let mut changed = BTreeSet::new();
            // Older releases could update the label but leave the FTS body or
            // the vector input unchanged. The selection stamp covers access,
            // not title consistency. Repair only affected carriers, once.
            if previous
                .as_ref()
                .is_some_and(|meta| !certify::checked_titles(meta))
            {
                changed = certify::stale_labels(&tx)
                    .map_err(|e| BuildError::Failed(format!("verify stored titles: {e}")))?;
            }
            for (id, old) in &titles {
                if !labels.contains_key(id) && old != id {
                    changed.insert(id.clone());
                }
            }
            for (id, raw) in &labels {
                let short = crate::providers::utils::truncate_summary(
                    raw,
                    crate::providers::utils::TITLE_MAX_CHARS,
                );
                let (value, _) = redactor.redact(&short);
                if titles.get(id).map(String::as_str).unwrap_or(id.as_str()) != value.trim() {
                    changed.insert(id.clone());
                }
            }
            for id in changed {
                let paths = (|| -> rusqlite::Result<Vec<String>> {
                    let mut sel = tx.prepare(
                        "SELECT DISTINCT rel_path FROM doc_keys
                        WHERE session_id=?1 AND origin='live'",
                    )?;
                    let list = sel.query_map([&id], |row| row.get(0))?;
                    list.collect()
                })()
                .map_err(|e| BuildError::Failed(format!("title carriers: {e}")))?;
                // A relabel is also allowed to coincide with removal. Retain
                // the old watermark until the stale-file sweep sees it.
                if !paths.is_empty() {
                    relabeled_sessions.insert(id.clone());
                }
                relabel.extend(paths);
                tx.execute("DELETE FROM sessions WHERE session_id=?1", [&id])
                    .map_err(|e| BuildError::Failed(format!("title withdrawal: {e}")))?;
                titles.remove(&id);
            }
        }
        for (session_id, title) in labels {
            titles.insert(
                session_id,
                crate::providers::utils::truncate_summary(
                    &title,
                    crate::providers::utils::TITLE_MAX_CHARS,
                ),
            );
        }
    }

    // Membership set, not a list: the stale-file diff below is O(N), never O(N²).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut cursor =
        migration::jsonl::Cursor::begin(job, source, &files, &mut titles, &mut writer)?;
    let (completed, mut compressed_errors) = cursor
        .as_ref()
        .map(|c| c.restore_prefix(&mut watermark))
        .unwrap_or_default();
    // Older JSONL metadata may report skipped rows but not which file.
    // Only a carrier capable of holding such a row needs to be rechecked.
    let legacy_oversize = previous
        .as_ref()
        .is_some_and(|meta| meta.skipped_oversize > 0)
        && !watermark.files.values().any(|f| f.gaps.oversize > 0);
    let mut compressed_carriers = 0u64;
    let mut compressed_rows = 0u64;
    for (index, (rel_path, path)) in files.iter().enumerate() {
        seen.insert(rel_path.clone());
        let compressed = crate::codex_rollout_file::is_compressed(path);
        if compressed {
            compressed_carriers += 1;
        }
        if index < completed {
            if compressed {
                compressed_rows += watermark.files.get(rel_path).map_or(0, |entry| entry.lines);
            }
            continue;
        }
        let mut opened = if source.kind == SourceKind::Workbuddy {
            Some(
                workbuddy::open_carrier(Path::new(&source.root), rel_path)
                    .map_err(|e| BuildError::Failed(format!("{rel_path}: {e}")))?
                    .0,
            )
        } else {
            None
        };
        let stamped = if let Some(file) = opened.as_ref() {
            // WorkBuddy already holds a validated handle: all facts come from
            // it, with no second open.
            file_stamp_from_file(file).map(|(size, mtime_ns)| super::stamp::FileMetaStamp {
                size,
                mtime_ns,
                change_time_ns: super::stamp::file_change_time_from_file(file),
                identity: super::stamp::file_identity_from_file(file),
            })
        } else {
            super::stamp::file_stamp_full(path)
        };
        let meta_stamp = stamped.ok_or_else(|| {
            BuildError::Failed(format!("{rel_path}: carrier metadata unavailable"))
        })?;
        let size = meta_stamp.size;
        let mtime_ns = meta_stamp.mtime_ns;
        let change_time_ns = meta_stamp.change_time_ns;
        let identity = meta_stamp.identity;
        let recorded = if relabel.contains(rel_path)
            || (legacy_oversize && (compressed || size >= INDEX_LINE_LIMIT_BYTES as u64))
        {
            None
        } else {
            watermark.files.get(rel_path).cloned()
        };
        let (mut start_offset, mut start_line, mut must_rebuild) = match decide_jsonl(
            recorded.as_ref(),
            size,
            mtime_ns,
            change_time_ns,
            identity.as_deref(),
            path,
            compressed,
            opened.as_mut(),
        ) {
            CarrierPlan::Unchanged { fill: false } => continue,
            CarrierPlan::Unchanged { fill: true } => {
                // A watermark written before the probes existed: complete it from
                // two windows. No rescan, no counter — this is the upgrade round.
                if let Some(entry) = recorded {
                    let (head_probe, anchor_probe) =
                        fresh_probes(path, entry.offset, opened.as_mut());
                    watermark.files.insert(
                        rel_path.clone(),
                        JsonlFile {
                            head_probe,
                            anchor_probe,
                            file_identity: keep_identity(identity.as_deref(), &entry.file_identity),
                            change_time_ns: keep_change_time(change_time_ns, entry.change_time_ns),
                            ..entry
                        },
                    );
                }
                continue;
            }
            CarrierPlan::MtimeOnly => {
                let entry = recorded.expect("MtimeOnly requires a watermark");
                cost::counter("index.mtime_only_refresh", 1);
                watermark.files.insert(
                    rel_path.clone(),
                    JsonlFile {
                        mtime_ns,
                        file_identity: keep_identity(identity.as_deref(), &entry.file_identity),
                        change_time_ns: keep_change_time(change_time_ns, entry.change_time_ns),
                        ..entry
                    },
                );
                continue;
            }
            CarrierPlan::Append { offset, lines } => (offset, lines, false),
            CarrierPlan::CompleteTail { offset, lines } => {
                // The tail is read from the committed offset: proportional to the
                // fragment, never to the file.
                cost::counter("index.tail_completion", 1);
                (offset, lines, false)
            }
            CarrierPlan::Rescan(reason) => {
                note_rescan_reason(reason);
                (0, 0, true)
            }
        };
        let initial_bytes = if !compressed {
            let (prior, end) = carrier_proof(path, opened.as_mut(), start_offset, size)?;
            if !must_rebuild {
                cost::counter("index.jsonl_prefix_checked_bytes", start_offset);
                if recorded.as_ref().is_none_or(|e| e.full_sha256 != prior) {
                    note_rescan_reason("full_digest_mismatch");
                    (start_offset, start_line, must_rebuild) = (0, 0, true);
                }
            }
            Some(end)
        } else {
            None
        };
        if must_rebuild && job.is_none() {
            writer
                .remove_rel_path(rel_path)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
        }
        let marker = match source.kind {
            SourceKind::Codex => codex_session_marker(path),
            _ => None,
        };
        let (start_offset, start_line) = cursor
            .as_ref()
            .map(|cursor| cursor.position())
            .unwrap_or((start_offset, start_line));
        // An actively written rollout is a series of newline-delimited
        // commits. Use a bounded cut rather than following a writer to EOF.
        let scanned = scan_jsonl_file(
            size,
            source,
            rel_path,
            path,
            start_offset,
            start_line,
            marker.as_ref(),
            &mut writer,
            opened.as_mut(),
            &mut titles,
            cursor.as_mut(),
            &files,
        );
        let (offset, lines, mut gaps) = match scanned {
            Ok(value) => value,
            // A corrupt archive must not fail the whole source or leave half a
            // session in the index: drop what this carrier wrote, keep the rest,
            // and retry it next round.
            Err(BuildError::Failed(message))
                if compressed && message.starts_with("archive decoder:") =>
            {
                cost::counter("index.compressed_error", 1);
                writer
                    .remove_rel_path(rel_path)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
                compressed_errors += 1;
                if let Some(cursor) = &mut cursor {
                    cursor.complete(&writer, rel_path, None)?;
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let full_digest = if let Some(expected) = initial_bytes {
            let (committed, end) = carrier_proof(path, opened.as_mut(), offset, size)?;
            if end != expected {
                return Err(BuildError::Failed(
                    "source_prefix_changed_during_build".into(),
                ));
            }
            committed
        } else {
            prefix_file_sha256(path, offset)
                .ok_or_else(|| BuildError::Failed("archive prefix unavailable".into()))?
        };
        if !must_rebuild {
            if let Some(old) = &recorded {
                gaps.oversize = gaps.oversize.saturating_add(old.gaps.oversize);
                gaps.malformed |= old.gaps.malformed;
            }
        }
        if compressed {
            compressed_rows += lines;
        }
        let (head_probe, anchor_probe) = fresh_probes(path, offset, opened.as_mut());
        watermark.files.insert(
            rel_path.clone(),
            JsonlFile {
                gaps,
                size,
                mtime_ns,
                offset,
                lines,
                head_probe,
                anchor_probe,
                file_identity: keep_identity(
                    identity.as_deref(),
                    recorded
                        .as_ref()
                        .map(|entry| entry.file_identity.as_str())
                        .unwrap_or(""),
                ),
                change_time_ns: keep_change_time(
                    change_time_ns,
                    recorded
                        .as_ref()
                        .map(|entry| entry.change_time_ns)
                        .unwrap_or(0),
                ),
                full_sha256: full_digest,
            },
        );
        if let Some(cursor) = &mut cursor {
            cursor.complete(&writer, rel_path, watermark.files.get(rel_path))?;
        }
    }
    if let Some(cursor) = &mut cursor {
        cursor.finish(&writer)?;
    }
    let stale: Vec<String> = watermark
        .files
        .keys()
        .filter(|rel| !seen.contains(*rel))
        .cloned()
        .collect();
    for rel in stale {
        writer
            .remove_rel_path(&rel)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        watermark.files.remove(&rel);
    }

    drop(live_scan);
    // Archive fallback (stage-2 S5): sessions still in the evidence but gone
    // from the live source get units built from the rebuilt carrier bytes,
    // marked `origin = archive` in the same index. Failures degrade the detail
    // block, never the live build.
    writer.prune_private(true)?;
    let mut archive_report = super::fallback::Report::new();
    if let Some(context) = fallback {
        archive_report = super::fallback::apply_jsonl(context, source, &mut writer, &mut titles)
            .map_err(|error| BuildError::Failed(format!("archive projection failed: {error}")))?;
    }
    writer.prune_private(false)?;
    // Persist labels seen this round even when the carrier produced no unit
    // (a title-only append, or a Codex thread title in the external index).
    let labels_changed = refresh_session_labels(&relabeled_sessions, &tx, &titles, redactor)
        .map_err(|error| BuildError::Failed(format!("session labels refresh failed: {error}")))?;

    let finalize = cost::phase("finalize");
    let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
        .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
    let rows = counts.rows;
    let mut meta = IndexMeta::new(source, Value::Null, redactor);
    meta.rows = rows;
    meta.built_at_ms = super::now_ms();
    meta.newest_unit_ts = counts.newest_unit_ts;
    meta.skipped_oversize = watermark
        .files
        .values()
        .fold(0u64, |n, f| n.saturating_add(f.gaps.oversize));
    meta.redacted_units = counts.redacted_units;
    meta.redacted_fields = counts.redacted_fields;
    meta.watermark =
        serde_json::to_value(&watermark).map_err(|e| BuildError::Failed(e.to_string()))?;
    let damaged = watermark
        .files
        .values()
        .filter(|f| f.gaps.malformed)
        .count();
    if damaged > 0 {
        meta.watermark["corrupt_sessions"] = json!(damaged);
    }
    if source.kind == SourceKind::Codex {
        meta.watermark["codex_titles_checked"] = json!(1);
    }
    if let Some(context) = fallback {
        if context.available() && archive_report.reason.is_none() {
            context.record_inventory(&mut meta, archive_report.archive_only_sessions);
        }
    }
    if job.is_some() {
        migration::Job::preserve(&tx)?;
    }
    meta.store_for_source(source, &tx)
        .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    // After `meta` is rewritten (that write clears the table): the narrow-table
    // fingerprint the next open compares against.
    super::record_narrow_fingerprint(&tx)
        .map_err(|error| BuildError::Failed(format!("index fingerprint write failed: {error}")))?;
    // The finalize stage ends here: the commit and the report are not part of it.
    drop(finalize);
    let added = writer.added;
    let removed = writer.removed;
    let rebuilt = writer.rebuilt;
    let redacted_units = counts.redacted_units;
    let redacted_fields = counts.redacted_fields;
    if let Some(job) = job {
        job.seal(&tx)?;
    }
    if !config.still_current() {
        return Err(BuildError::Failed("configuration_changed".into()));
    }
    tx.commit()
        .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;

    let mut detail = json!({"committed":true, "files": watermark.files.len() });
    if labels_changed > 0 {
        detail["labels_changed"] = json!(labels_changed);
    }
    jsonl_gaps(&mut detail, &meta);
    // Codex compresses old rollouts to `.jsonl.zst`; without these counts a
    // migration silently shrinks the index and no report says why.
    if source.kind == SourceKind::Codex && compressed_carriers > 0 {
        detail["compressed_carriers"] = json!(compressed_carriers);
        detail["compressed_rows"] = json!(compressed_rows);
        if compressed_errors > 0 {
            detail["compressed_errors"] = json!(compressed_errors);
        }
    }
    if let Some(context) = fallback {
        detail["archive"] = context.detail(&archive_report, identity_reason);
    }
    Ok(Stats {
        rows,
        added,
        removed,
        rebuilt,
        redacted_units,
        redacted_fields,
        reason: if rebuild { None } else { identity_reason },
        detail: Some(detail),
    })
}

fn jsonl_gaps(detail: &mut Value, meta: &IndexMeta) {
    if meta.skipped_oversize > 0 {
        detail["skipped_oversize"] = json!(meta.skipped_oversize);
    }
    if meta.corrupt_sessions() > 0 {
        detail["corrupt_sessions"] = json!(meta.corrupt_sessions());
    }
}

/// `session_meta` facts of one Codex rollout: the session id and the run source
/// (`cli`, `exec`, `vscode`, …). Read from the first line only, so an appended
/// tail is still classified correctly.
pub(crate) struct CodexMarker {
    pub(crate) session_id: Option<String>,
    pub(crate) source: Option<String>,
    /// `session_meta.payload.cwd`: the recorded working directory.
    pub(crate) cwd: Option<String>,
}

fn codex_session_marker(path: &Path) -> Option<CodexMarker> {
    // Compressed carriers are decoded transparently; a raw read would treat the
    // zstd frame as JSON and lose the session id.
    let mut reader = crate::codex_rollout_file::open_reader(path).ok()?;
    codex_marker_from_reader(&mut reader)
}

/// `session_meta` facts from any reader positioned at the start of a rollout
/// (a live file, or archive evidence rebuilt into memory).
pub(crate) fn codex_marker_from_reader<R: std::io::BufRead>(reader: &mut R) -> Option<CodexMarker> {
    let mut buffer: Vec<u8> = Vec::new();
    let line = read_line_bounded(reader, &mut buffer, INDEX_LINE_LIMIT_BYTES, true).ok()?;
    if let BoundedLine::Line { .. } = line {
    } else {
        return None;
    }
    let value: Value = serde_json::from_slice(&buffer).ok()?;
    codex_marker_from_value(&value)
}

pub(crate) fn codex_marker_from_value(value: &Value) -> Option<CodexMarker> {
    if value.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let payload = value.get("payload")?;
    Some(CodexMarker {
        session_id: payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string),
        source: payload.get("source").map(source_marker),
        cwd: payload
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_jsonl_file(
    cut_size: u64,
    source: &SourceConfig,
    rel_path: &str,
    path: &Path,
    start_offset: u64,
    start_line: u64,
    marker: Option<&CodexMarker>,
    writer: &mut Writer<'_>,
    opened: Option<&mut File>,
    titles: &mut BTreeMap<String, String>,
    cursor: Option<&mut migration::jsonl::Cursor<'_>>,
    files: &[(String, PathBuf)],
) -> Result<(u64, u64, JsonlGaps), BuildError> {
    // A compressed carrier is immutable and has no seekable logical offset: read
    // it whole through the transparent decoder and record its *physical* size as
    // the offset, so the watermark's "complete" invariant (offset == size) holds
    // and probes keep comparing physical bytes.
    if crate::codex_rollout_file::is_compressed(path) {
        let size = std::fs::metadata(path)
            .map(|meta| meta.len())
            .map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?;
        let file =
            File::open(path).map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?;
        let mut reader = crate::codex_rollout_file::reader_from_file(path, file)
            .map_err(|e| BuildError::Failed(format!("archive decoder: {e}")))?;
        // A single zstd frame must decode its prefix, but no completed line
        // needs to be parsed, projected or committed a second time.
        if start_offset > 0 {
            let mut prefix = std::io::Read::take(&mut reader, start_offset);
            let decoded = std::io::copy(&mut prefix, &mut std::io::sink())
                .map_err(|e| BuildError::Failed(format!("archive decoder: {e}")))?;
            if decoded != start_offset {
                return Err(BuildError::Failed("compressed cursor beyond EOF".into()));
            }
            cost::counter("index.compressed_redecoded_bytes", decoded);
        }
        let scanned = scan_jsonl_stream(
            source,
            rel_path,
            reader,
            start_offset,
            start_line,
            marker,
            writer,
            ORIGIN_LIVE,
            None,
            titles,
            cursor,
            files,
            true,
        )?;
        crate::cost::counter("index.scan_bytes", size);
        return Ok((size, scanned.1, scanned.2));
    }
    let mut owned;
    let file: &mut File = match opened {
        Some(file) => file,
        None => {
            owned = if source.kind == SourceKind::Workbuddy {
                workbuddy::open_carrier(Path::new(&source.root), rel_path)
                    .map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?
                    .0
            } else {
                File::open(path)
                    .map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?
            };
            &mut owned
        }
    };
    // Stamps and digest checks advance an existing WorkBuddy handle.
    // Position even a full rescan explicitly, including offset zero.
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?;
    let reader = BufReader::with_capacity(
        256 * 1024,
        std::io::Read::take(file, cut_size.saturating_sub(start_offset)),
    );
    let scanned = scan_jsonl_stream(
        source,
        rel_path,
        reader,
        start_offset,
        start_line,
        marker,
        writer,
        ORIGIN_LIVE,
        None,
        titles,
        cursor,
        files,
        false,
    )?;
    // §A: carrier bytes this round consumed (a resume counts only the tail, a
    // full read counts the file). This is the platform-independent proof that a
    // refresh is proportional to the change.
    crate::cost::counter("index.scan_bytes", scanned.0.saturating_sub(start_offset));
    Ok(scanned)
}

/// Scan JSONL bytes from any reader (a live file, or archive evidence rebuilt
/// into memory). `origin` decides whether units are live rows or archive
/// fallback rows (the latter get the archive-fallback locator marker whose
/// `record_sha256` is the line's content address — the same digest
/// `state/records.json` indexes).
pub(crate) fn scan_jsonl_reader<R: std::io::BufRead>(
    source: &SourceConfig,
    rel_path: &str,
    reader: R,
    start_offset: u64,
    start_line: u64,
    marker: Option<&CodexMarker>,
    writer: &mut Writer<'_>,
    origin: &'static str,
    // Archive fallback only: when a carrier holds several session ids but
    // only some are wanted, units of the other sessions are skipped so a
    // carrier rebuild can never write rows for a session the live source
    // still serves (verifier B3).
    session_filter: Option<&BTreeSet<String>>,
    // `session_id` -> latest label seen (Codex: loaded from the thread index;
    // Claude/WorkBuddy: updated from label records while the carrier is read).
    titles: &mut BTreeMap<String, String>,
) -> Result<(u64, u64, JsonlGaps), BuildError> {
    scan_jsonl_stream(
        source,
        rel_path,
        reader,
        start_offset,
        start_line,
        marker,
        writer,
        origin,
        session_filter,
        titles,
        None,
        &[],
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_jsonl_stream<R: std::io::BufRead>(
    source: &SourceConfig,
    rel_path: &str,
    mut reader: R,
    start_offset: u64,
    start_line: u64,
    marker: Option<&CodexMarker>,
    writer: &mut Writer<'_>,
    origin: &'static str,
    session_filter: Option<&BTreeSet<String>>,
    titles: &mut BTreeMap<String, String>,
    mut cursor: Option<&mut migration::jsonl::Cursor<'_>>,
    files: &[(String, PathBuf)],
    compressed: bool,
) -> Result<(u64, u64, JsonlGaps), BuildError> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut offset = start_offset;
    let mut line_index = start_line;
    let mut gaps = cursor.as_ref().map(|c| c.gaps()).unwrap_or_default();
    // Claude Code writes a mid-turn prompt twice (attachment + ordinary user
    // record). The ordinary record wins; the attachment-derived unit is held
    // until the file is done because the duplicate may come later.
    let mut dedup = (source.kind == SourceKind::ClaudeCode).then(QueuedDedup::default);
    let mut held: Vec<(String, Unit)> = Vec::new();
    if let (Some(c), Some(queue)) = (&cursor, &mut dedup) {
        c.resume_queue(source, files, queue, &mut held)?;
    }
    loop {
        if let Some(c) = cursor.as_mut() {
            c.line(writer, offset, line_index, gaps)?;
        }
        buffer.clear();
        let line = read_line_bounded(&mut reader, &mut buffer, INDEX_LINE_LIMIT_BYTES, true)
            .map_err(|error| {
                if compressed
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::Other
                            | std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::InvalidData
                    )
                {
                    BuildError::Failed(format!("archive decoder: {error}"))
                } else {
                    BuildError::Failed(format!("{rel_path}: {error}"))
                }
            })?;
        let (consumed, terminated, too_long) = match line {
            BoundedLine::Eof => break,
            BoundedLine::Line {
                consumed,
                terminated,
                too_long,
            } => (consumed, terminated, too_long),
        };
        offset = offset.saturating_add(consumed);
        if !terminated {
            // A live append: the final fragment is not a record yet. The cursor
            // stays at the start of the fragment.
            offset = offset.saturating_sub(consumed);
            break;
        }
        let line_start = offset.saturating_sub(consumed);
        if too_long {
            gaps.oversize += 1;
            line_index += 1;
            continue;
        }
        while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
            buffer.pop();
        }
        if buffer.is_empty() {
            line_index += 1;
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&buffer) else {
            // The committed cursor advances, but a newline-terminated
            // parse failure must not turn into a healthy empty answer.
            gaps.malformed = true;
            line_index += 1;
            continue;
        };
        // The row digest is computed only for lines that project at least one
        // unit: on a mixed corpus most lines are status/meta records no unit
        // ever references. The value is the same hash as before, computed on
        // demand; the archive locator below reuses it.
        let mut row_sha256: Option<String> = None;
        // A label record is metadata: it updates the session's label and yields
        // no unit. Claude Code writes `ai-title`, WorkBuddy carries the label
        // on its session records.
        let observed_title: Option<(String, String)> = match source.kind {
            SourceKind::ClaudeCode => claude_code::record_title(&value).map(|(session, title)| {
                (
                    session
                        .or_else(|| claude_code::infer_session_id(rel_path))
                        .unwrap_or_default(),
                    title,
                )
            }),
            SourceKind::Workbuddy => workbuddy::session_title(&value).map(|title| {
                (
                    workbuddy::record_meta(&value)
                        .session_id
                        .or_else(|| workbuddy::infer_session_id(rel_path))
                        .unwrap_or_default(),
                    title,
                )
            }),
            _ => None,
        };
        if let Some((session_id, title)) = observed_title {
            if !session_id.is_empty() && session_filter.is_none_or(|set| set.contains(&session_id))
            {
                if let Some(c) = cursor.as_mut() {
                    c.label(&session_id, line_start);
                }
                titles.insert(
                    session_id,
                    crate::providers::utils::truncate_summary(
                        &title,
                        crate::providers::utils::TITLE_MAX_CHARS,
                    ),
                );
            }
        }
        let units = match source.kind {
            SourceKind::Codex => codex_record_units(
                rel_path,
                line_index,
                &value,
                row_sha256
                    .get_or_insert_with(|| sha256_hex(&buffer))
                    .as_str(),
                marker,
            ),
            SourceKind::Workbuddy => workbuddy_record_units(
                rel_path,
                line_index,
                &value,
                row_sha256
                    .get_or_insert_with(|| sha256_hex(&buffer))
                    .as_str(),
                Some((line_start, consumed)),
            ),
            _ => claude_record_units(
                rel_path,
                line_index,
                &value,
                row_sha256
                    .get_or_insert_with(|| sha256_hex(&buffer))
                    .as_str(),
            ),
        };
        for (ordinal, mut unit) in units.into_iter().enumerate() {
            if let Some(title) = titles.get(&unit.session_id) {
                if !title.is_empty() {
                    unit.title = title.clone();
                }
            }
            if origin != ORIGIN_LIVE {
                if let Some(filter) = session_filter {
                    if !filter.contains(&unit.session_id) {
                        continue;
                    }
                }
                unit.origin = origin;
                unit.locator.archive_fallback = Some(crate::recall::refs::ArchiveLocator::record(
                    row_sha256
                        .get_or_insert_with(|| sha256_hex(&buffer))
                        .as_str(),
                ));
            }
            let mut key = None;
            let verdict = match dedup.as_mut() {
                Some(dedup) => {
                    let ordinary_user_text = unit.role == ROLE_USER && unit.kind == UNIT_KIND_TEXT;
                    let pointer = unit.locator.pointer.as_deref();
                    if let Some(c) = cursor.as_mut() {
                        let queued =
                            pointer.is_some_and(crate::providers::claude::is_queued_prompt_pointer);
                        if (ordinary_user_text || queued) && !unit.text.trim().is_empty() {
                            let digest = sha256_hex(unit.text.trim().as_bytes());
                            if !queued {
                                c.user(digest.clone());
                            }
                            key = Some(digest);
                        }
                    }
                    dedup.observe(
                        pointer,
                        ordinary_user_text,
                        key.as_deref().unwrap_or(&unit.text),
                    )
                }
                None => QueuedVerdict::Keep,
            };
            match verdict {
                QueuedVerdict::Drop => continue,
                QueuedVerdict::Hold => {
                    if let Some(c) = cursor.as_mut() {
                        c.hold(line_start, line_index, ordinal, &unit.session_id);
                    }
                    held.push((key.unwrap_or_else(|| unit.text.trim().to_string()), unit));
                    continue;
                }
                QueuedVerdict::Keep => {}
            }
            writer
                .insert(&unit)
                .map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?;
        }
        line_index += 1;
    }
    // Release the held mid-turn prompts no ordinary user record duplicated.
    if let Some(dedup) = dedup.as_mut() {
        for (key, unit) in held.drain(..) {
            if !dedup.release(&key) {
                continue;
            }
            writer
                .insert(&unit)
                .map_err(|error| BuildError::Failed(format!("{rel_path}: {error}")))?;
        }
    }
    Ok((offset, line_index, gaps))
}

pub(crate) fn codex_files(source: &SourceConfig) -> Result<Vec<(String, PathBuf)>, BuildError> {
    let root = Path::new(&source.root);
    let storage = match source.storage.as_deref() {
        Some(value) => PathBuf::from(value),
        None => root.join("sessions"),
    };
    let paths = codex::rollout_inventory(&storage)
        .map_err(|e| BuildError::Unavailable(format!("codex storage cannot be enumerated: {e}")))?;
    let paths = crate::codex_rollout_file::dedupe_siblings(paths);
    let mut files = Vec::new();
    for path in paths {
        // A compressed carrier is indexed under its logical name, so the same
        // session keeps the same `hit_id` before and after Codex compresses it
        // (the retrieval path already reads `.jsonl.zst` the same way).
        let logical = crate::codex_rollout_file::logical_path(&path);
        let rel = rel_from_root(&source.root, &logical).ok_or_else(|| {
            BuildError::Failed("codex carrier cannot be mapped into the configured root".into())
        })?;
        if !rel.ends_with(".jsonl") {
            continue;
        }
        files.push((rel, path));
    }
    files.sort();
    Ok(files)
}

// ---------------------------------------------------------------------------
// Process documents (docs): one unit per heading chunk
// ---------------------------------------------------------------------------

/// Newest file-set change the index has not seen: a changed file, a file that
/// disappeared (its rows must be dropped) or an unreadable one.
fn files_stale_since(files: &[(String, PathBuf)], meta: &IndexMeta) -> Option<i64> {
    let watermark = serde_json::from_value::<FilesWatermark>(meta.watermark.clone()).ok()?;
    let current: Vec<&String> = files.iter().map(|(rel, _)| rel).collect();
    let mut newest: Option<i64> = if watermark
        .files
        .keys()
        .any(|rel| !current.iter().any(|seen| *seen == rel))
    {
        // A deletion makes the index stale even though no current file moved.
        Some(meta.built_at_ms)
    } else {
        None
    };
    for (rel, path) in files {
        let Some(current) = super::stamp::file_stamp_full(path) else {
            continue;
        };
        let changed = match watermark.files.get(rel) {
            None => true,
            Some(stamp) => !file_stamp_unchanged(stamp, &current),
        };
        if changed {
            newest = Some(
                newest
                    .unwrap_or(0)
                    .max((current.mtime_ns / 1_000_000) as i64),
            );
        }
    }
    newest
}

pub(crate) fn docs_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let files = crate::recall::docs::files(source).ok()?;
    files_stale_since(&files, meta)
}

pub(crate) fn memfiles_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let set = crate::recall::memfiles::expand(source).ok()?;
    files_stale_since(&set.files, meta)
}

pub(crate) fn host_instr_stale_since(source: &SourceConfig, meta: &IndexMeta) -> Option<i64> {
    let resolution = crate::recall::host_instr::resolve(source).ok()?;
    files_stale_since(&resolution.files, meta)
}

/// Whether an existing index covers exactly the file set the host
/// configuration names right now. A mismatch (file added or removed) means an
/// indexed `exact`/`hybrid` answer could name a file the configuration no
/// longer imports, so the caller must answer from the live scan instead.
pub(crate) fn host_instr_files_match(source: &SourceConfig, meta: &IndexMeta) -> bool {
    let Ok(watermark) = serde_json::from_value::<FilesWatermark>(meta.watermark.clone()) else {
        return false;
    };
    let Ok(resolution) = crate::recall::host_instr::resolve(source) else {
        return false;
    };
    let live: std::collections::BTreeSet<&str> = resolution
        .files
        .iter()
        .map(|(rel, _)| rel.as_str())
        .collect();
    let indexed: std::collections::BTreeSet<&str> =
        watermark.files.keys().map(String::as_str).collect();
    live == indexed
}

fn build_docs(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    redactor: &Redactor,
) -> Result<Stats, BuildError> {
    let files = crate::recall::docs::files(source)
        .map_err(|error| BuildError::Unavailable(error.to_string()))?;
    build_file_set(
        config, source, index_path, rebuild, files, None, None, true, redactor,
    )
}

fn build_memfiles(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    redactor: &Redactor,
) -> Result<Stats, BuildError> {
    let set = crate::recall::memfiles::expand(source)
        .map_err(|error| BuildError::Unavailable(error.to_string()))?;
    let expansion = Value::Object(set.detail());
    // An empty allow-list is still a successful build: it clears rows left by
    // files that disappeared, and the detail records the missing patterns.
    // A truncated walk is not authoritative, so existing rows are kept.
    let prune_stale = !set.walk_truncated;
    build_file_set(
        config,
        source,
        index_path,
        rebuild,
        set.files,
        Some(crate::recall::memfiles::MAX_FILE_BYTES),
        Some(expansion),
        prune_stale,
        redactor,
    )
}

fn build_host_instr(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    redactor: &Redactor,
) -> Result<Stats, BuildError> {
    let resolution = crate::recall::host_instr::resolve(source)
        .map_err(|error| BuildError::Unavailable(format!("{}: {}", error.code, error.message)))?;
    let expansion = Value::Object(resolution.detail());
    // An empty resolved set is still a successful build: it clears rows left
    // by files that disappeared. A missing key or an unreadable configuration
    // fails above, so an old index is not replaced by an empty one.
    build_file_set(
        config,
        source,
        index_path,
        rebuild,
        resolution.files,
        Some(crate::recall::memfiles::MAX_FILE_BYTES),
        Some(expansion),
        !resolution.walk_truncated,
        redactor,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_file_set(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    files: Vec<(String, PathBuf)>,
    max_file_bytes: Option<usize>,
    expansion: Option<Value>,
    prune_stale: bool,
    redactor: &Redactor,
) -> Result<Stats, BuildError> {
    // Unchanged fast path: every file matches its stored stamp, so the regular
    // round would read nothing and only rewrite meta; the probe answers
    // read-only instead.
    if !rebuild {
        if let Some(stats) = file_set_unchanged_probe(
            source,
            index_path,
            &files,
            expansion.as_ref(),
            prune_stale,
            redactor,
        )? {
            return Ok(stats);
        }
    }
    let mut conn = open_writable(index_path)
        .map_err(|error| BuildError::Failed(format!("index cannot be opened: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| BuildError::Failed(format!("index transaction failed: {error}")))?;
    let previous = IndexMeta::load(&tx)
        .map_err(|error| BuildError::Failed(format!("index meta unreadable: {error}")))?;
    let identity_reason = rebuild_reason(previous.as_ref(), source, None, redactor);
    let identity_changed = previous.is_none() || identity_reason.is_some();
    let mut watermark = if rebuild || identity_changed {
        FilesWatermark::new()
    } else {
        previous
            .as_ref()
            .and_then(|meta| serde_json::from_value::<FilesWatermark>(meta.watermark.clone()).ok())
            .unwrap_or_else(FilesWatermark::new)
    };
    let mut writer = Writer::new(&tx, &source.source_id, redactor);
    if rebuild || identity_changed {
        writer
            .reset()
            .map_err(|error| BuildError::Failed(format!("index clear failed: {error}")))?;
    }

    // Membership set, not a list: the stale-file diff below is O(N), never O(N²).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut skipped_unreadable = 0u64;
    let mut skipped_binary = 0u64;
    let mut truncated_files = 0u64;
    for (rel, path) in &files {
        seen.insert(rel.clone());
        let Some(current) = super::stamp::file_stamp_full(path) else {
            // The file vanished or cannot be stat'ed: its old rows must not
            // survive as a readable hit.
            skipped_unreadable += 1;
            writer
                .remove_rel_path(rel)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            watermark.files.remove(rel);
            continue;
        };
        let size = current.size;
        let mtime_ns = current.mtime_ns;
        let recorded = watermark.files.get(rel).cloned();
        let unchanged = !rebuild
            && !identity_changed
            && recorded
                .as_ref()
                .map(|stamp| file_stamp_unchanged(stamp, &current))
                .unwrap_or(false);
        if unchanged {
            continue;
        }
        let read = match max_file_bytes {
            Some(limit) => crate::recall::memfiles::read_limited(path, limit),
            None => std::fs::read(path).map(|bytes| (bytes, false)),
        };
        let (bytes, truncated) = match read {
            Ok(result) => result,
            Err(_) => {
                skipped_unreadable += 1;
                writer
                    .remove_rel_path(rel)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
                watermark.files.remove(rel);
                continue;
            }
        };
        if truncated {
            truncated_files += 1;
        }
        let next_stamp = FileStamp {
            size,
            mtime_ns,
            file_identity: keep_identity(
                current.identity.as_deref(),
                recorded
                    .as_ref()
                    .map(|stamp| stamp.file_identity.as_str())
                    .unwrap_or(""),
            ),
            change_time_ns: keep_change_time(
                current.change_time_ns,
                recorded
                    .as_ref()
                    .map(|stamp| stamp.change_time_ns)
                    .unwrap_or(0),
            ),
        };
        let Ok(body) = std::str::from_utf8(&bytes) else {
            // A binary carrier is not an error, but its previous text rows are
            // stale: drop them, then record the stamp so a steady state does
            // not re-read it every round.
            skipped_binary += 1;
            writer
                .remove_rel_path(rel)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            watermark.files.insert(rel.clone(), next_stamp);
            continue;
        };
        writer
            .remove_rel_path(rel)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        let file_title = crate::recall::docs::file_title(rel, body);
        let timestamp_ms = (mtime_ns / 1_000_000) as i64;
        for chunk in crate::recall::docs::chunks(body, &file_title) {
            let text = &body[chunk.start..chunk.end];
            let range = TextRange::from_span(body.as_bytes(), chunk.start, chunk.end);
            let mut locator = Locator::empty();
            locator.pointer = Some(format!("/chunk/{}", chunk.start));
            let unit = Unit {
                session_id: rel.clone(),
                session_kind: SESSION_KIND_UNKNOWN,
                title: chunk.title.clone(),
                rel_path: rel.clone(),
                locator,
                timestamp_ms,
                role: ROLE_DOC,
                kind: UNIT_KIND_TEXT,
                text: format!(
                    "{}
{}",
                    chunk.title, text
                ),
                range_len: (chunk.end - chunk.start) as u64,
                range_lines: range.line_end.saturating_sub(range.line_start),
                range_sha256: sha256_hex(text.as_bytes()),
                row_sha256: None,
                truncated: false,
                origin: ORIGIN_LIVE,
                ..Unit::default()
            };
            writer
                .insert(&unit)
                .map_err(|error| BuildError::Failed(format!("{rel}: {error}")))?;
        }
        watermark.files.insert(rel.clone(), next_stamp);
    }

    if prune_stale {
        let stale: Vec<String> = watermark
            .files
            .keys()
            .filter(|rel| !seen.contains(*rel))
            .cloned()
            .collect();
        for rel in stale {
            writer
                .remove_rel_path(&rel)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            watermark.files.remove(&rel);
        }
    }

    let finalize = cost::phase("finalize");
    let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
        .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
    let rows = counts.rows;
    let mut meta = IndexMeta::new(source, Value::Null, redactor);
    meta.rows = rows;
    meta.built_at_ms = super::now_ms();
    meta.watermark = serde_json::to_value(&watermark)
        .map_err(|error| BuildError::Failed(format!("watermark serialize failed: {error}")))?;
    meta.redacted_units = counts.redacted_units;
    meta.redacted_fields = counts.redacted_fields;
    meta.store_for_source(source, &tx)
        .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    super::record_narrow_fingerprint(&tx)
        .map_err(|error| BuildError::Failed(format!("index fingerprint write failed: {error}")))?;
    drop(finalize);
    let added = writer.added;
    let removed = writer.removed;
    let rebuilt = writer.rebuilt;
    let redacted_units = counts.redacted_units;
    let redacted_fields = counts.redacted_fields;
    if !config.still_current() {
        return Err(BuildError::Failed("configuration_changed".into()));
    }
    tx.commit()
        .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;

    let mut detail = json!({ "files": watermark.files.len() });
    if let Some(Value::Object(expansion)) = expansion {
        for (key, value) in expansion {
            if key != "files" {
                detail[&key] = value;
            }
        }
    }
    if skipped_unreadable > 0 {
        detail["skipped_unreadable"] = json!(skipped_unreadable);
    }
    if skipped_binary > 0 {
        detail["skipped_binary"] = json!(skipped_binary);
    }
    if truncated_files > 0 {
        detail["truncated_files"] = json!(truncated_files);
    }
    Ok(Stats {
        rows,
        added,
        removed,
        rebuilt,
        redacted_units,
        redacted_fields,
        reason: if rebuild { None } else { identity_reason },
        detail: Some(detail),
    })
}

pub(crate) fn codex_record_units(
    rel_path: &str,
    line_index: u64,
    value: &Value,
    row_sha256: &str,
    marker: Option<&CodexMarker>,
) -> Vec<Unit> {
    let RecordOutcome::Text(record) = project_record(value) else {
        return Vec::new();
    };
    if record.text.trim().is_empty() {
        return Vec::new();
    }
    let session_id = marker
        .and_then(|marker| marker.session_id.clone())
        .or_else(|| crate::providers::codex::infer_session_id_from_filename(Path::new(rel_path)))
        .unwrap_or_else(|| rel_path.to_string());
    let session_kind = codex_session_kind(marker.and_then(|marker| marker.source.as_deref()));
    let timestamp_ms = value
        .get("timestamp")
        .and_then(parse_timestamp_to_ms)
        .unwrap_or(0);
    let (kind, role) = codex_channel(value);
    let (text, truncated) = if kind == UNIT_KIND_TOOL_OUTPUT {
        truncate_chars(&record.text, TOOL_OUTPUT_MAX_CHARS)
    } else {
        (record.text.clone(), false)
    };
    vec![Unit {
        session_id: session_id.clone(),
        session_kind,
        title: session_id.clone(),
        rel_path: rel_path.to_string(),
        locator: Locator::codex(
            &session_id,
            record.message_id.as_deref(),
            line_index,
            &record.pointer,
        ),
        timestamp_ms,
        role,
        kind,
        text,
        range_len: record.text.len() as u64,
        range_lines: super::projection_line_end(&record.text),
        range_sha256: sha256_hex(record.text.as_bytes()),
        row_sha256: Some(row_sha256.to_string()),
        truncated,
        origin: ORIGIN_LIVE,
        ..Unit::default()
    }]
}

fn source_marker(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => compact_json(other),
    }
}

pub(crate) fn codex_channel(value: &Value) -> (&'static str, &'static str) {
    let top = value.get("type").and_then(Value::as_str).unwrap_or("");
    if top == "event_msg" {
        return (UNIT_KIND_TOOL_OUTPUT, ROLE_TOOL);
    }
    let payload = value.get("payload");
    let kind = payload
        .and_then(|payload| payload.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "message" => {
            let role = payload
                .and_then(|payload| payload.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if role == "assistant" {
                (UNIT_KIND_TEXT, ROLE_ASSISTANT)
            } else {
                (UNIT_KIND_TEXT, ROLE_USER)
            }
        }
        "function_call" | "custom_tool_call" | "local_shell_call" => {
            (UNIT_KIND_TOOL_INPUT, ROLE_ASSISTANT)
        }
        "function_call_output" | "custom_tool_call_output" => (UNIT_KIND_TOOL_OUTPUT, ROLE_TOOL),
        _ => (UNIT_KIND_TEXT, ROLE_ASSISTANT),
    }
}

pub(crate) fn claude_record_units(
    rel_path: &str,
    line_index: u64,
    value: &Value,
    row_sha256: &str,
) -> Vec<Unit> {
    let meta = claude_code::record_meta(value);
    let session_id = meta
        .session_id
        .clone()
        .or_else(|| claude_code::infer_session_id(rel_path))
        .unwrap_or_default();
    if session_id.is_empty() {
        return Vec::new();
    }
    let ClaudeRecordOutcome::Units(units) = claude_code::project_record(value) else {
        return Vec::new();
    };
    let session_kind = claude_session_kind(rel_path, meta.is_sidechain);
    let timestamp_ms = meta.timestamp_ms.unwrap_or(0);
    let mut out = Vec::new();
    for ClaudeUnit {
        pointer,
        text,
        role,
        kind,
    } in units
    {
        if text.trim().is_empty() {
            continue;
        }
        let (indexed, truncated) = if kind == UNIT_KIND_TOOL_OUTPUT {
            truncate_chars(&text, TOOL_OUTPUT_MAX_CHARS)
        } else {
            (text.clone(), false)
        };
        out.push(Unit {
            session_id: session_id.clone(),
            session_kind,
            title: session_id.clone(),
            rel_path: rel_path.to_string(),
            locator: Locator::codex(&session_id, meta.uuid.as_deref(), line_index, &pointer),
            timestamp_ms,
            role,
            kind,
            text: indexed,
            range_len: text.len() as u64,
            range_lines: super::projection_line_end(&text),
            range_sha256: sha256_hex(text.as_bytes()),
            row_sha256: Some(row_sha256.to_string()),
            truncated,
            origin: ORIGIN_LIVE,
            ..Unit::default()
        });
    }
    out
}

pub(crate) fn workbuddy_record_units(
    rel_path: &str,
    line_index: u64,
    value: &Value,
    row_sha256: &str,
    position: Option<(u64, u64)>,
) -> Vec<Unit> {
    let meta = workbuddy::record_meta(value);
    let session_id = meta
        .session_id
        .clone()
        .or_else(|| workbuddy::infer_session_id(rel_path))
        .unwrap_or_default();
    if session_id.is_empty() {
        return Vec::new();
    }
    let WorkbuddyRecordOutcome::Units(units) = workbuddy::project_record(value) else {
        return Vec::new();
    };
    let session_kind = crate::recall::fulltext::workbuddy_session_kind(rel_path);
    let timestamp_ms = meta.timestamp_ms.unwrap_or(0);
    let mut out = Vec::new();
    for WorkbuddyUnit {
        pointer,
        text,
        role,
        kind,
    } in units
    {
        if text.trim().is_empty() {
            continue;
        }
        let (indexed, truncated) = if kind == UNIT_KIND_TOOL_OUTPUT {
            truncate_chars(&text, TOOL_OUTPUT_MAX_CHARS)
        } else {
            (text.clone(), false)
        };
        let locator = match position {
            Some((offset, len)) => Locator::workbuddy(
                &session_id,
                meta.uuid.as_deref(),
                line_index,
                &pointer,
                offset,
                len,
            ),
            None => Locator::codex(&session_id, meta.uuid.as_deref(), line_index, &pointer),
        };
        out.push(Unit {
            session_id: session_id.clone(),
            session_kind,
            title: session_id.clone(),
            rel_path: rel_path.to_string(),
            locator,
            timestamp_ms,
            role,
            kind,
            text: indexed,
            range_len: text.len() as u64,
            range_lines: super::projection_line_end(&text),
            range_sha256: sha256_hex(text.as_bytes()),
            row_sha256: Some(row_sha256.to_string()),
            truncated,
            origin: ORIGIN_LIVE,
            ..Unit::default()
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Device notes (one markdown file = one unit)
// ---------------------------------------------------------------------------

fn build_files(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    redactor: &Redactor,
) -> Result<Stats, BuildError> {
    // Unchanged fast path (same shape as the file-set one).
    if !rebuild {
        if let Some(stats) = files_unchanged_probe(source, index_path, redactor)? {
            return Ok(stats);
        }
    }
    let root = Path::new(&source.root);
    let entries = std::fs::read_dir(root)
        .map_err(|error| BuildError::Unavailable(format!("device root cannot be read: {error}")))?;
    let mut conn = open_writable(index_path)
        .map_err(|error| BuildError::Failed(format!("index cannot be opened: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| BuildError::Failed(format!("index transaction failed: {error}")))?;
    let previous = IndexMeta::load(&tx)
        .map_err(|error| BuildError::Failed(format!("index meta unreadable: {error}")))?;
    let identity_reason = rebuild_reason(previous.as_ref(), source, None, redactor);
    let identity_changed = previous.is_none() || identity_reason.is_some();
    let mut watermark = if rebuild || identity_changed {
        FilesWatermark::new()
    } else {
        previous
            .as_ref()
            .and_then(|meta| serde_json::from_value::<FilesWatermark>(meta.watermark.clone()).ok())
            .unwrap_or_else(FilesWatermark::new)
    };
    let mut writer = Writer::new(&tx, &source.source_id, redactor);
    if rebuild || identity_changed {
        writer
            .reset()
            .map_err(|error| BuildError::Failed(format!("index clear failed: {error}")))?;
    }

    // Membership set, not a list: the stale-file diff below is O(N), never O(N²).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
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
        let Some(date) = admitted_note_date(&name) else {
            continue;
        };
        let path = entry.path();
        let Some(current) = super::stamp::file_stamp_full(&path) else {
            continue;
        };
        let size = current.size;
        let mtime_ns = current.mtime_ns;
        seen.insert(name.clone());
        let recorded = watermark.files.get(&name).cloned();
        let unchanged = !rebuild
            && !identity_changed
            && recorded
                .as_ref()
                .map(|stamp| file_stamp_unchanged(stamp, &current))
                .unwrap_or(false);
        if unchanged {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(body) = std::str::from_utf8(&bytes) else {
            continue;
        };
        writer
            .remove_rel_path(&name)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        let timestamp_ms = date
            .and_hms_opt(0, 0, 0)
            .map(|stamp| stamp.and_utc().timestamp_millis())
            .unwrap_or(0);
        let (meta, note_body) = crate::recall::device_meta::split(body);
        let title = crate::recall::device_meta::title(&meta, note_body, &name);
        let tags = crate::recall::device_meta::tags(&meta, note_body);
        // The summary and tags are indexed through the same text channel; the
        // tags are repeated once so a tag hit outranks an incidental body word.
        let tags_line = if tags.is_empty() {
            String::new()
        } else {
            format!("{}\n", tags.join(" "))
        };
        let summary = meta.summary.as_deref().unwrap_or("");
        let unit = Unit {
            session_id: name.clone(),
            session_kind: SESSION_KIND_UNKNOWN,
            title,
            rel_path: name.clone(),
            locator: Locator::empty(),
            timestamp_ms,
            role: ROLE_USER,
            kind: UNIT_KIND_TEXT,
            // Body first: a body term yields a body snippet. The frontmatter
            // *keys* are not indexed (every event has `status`, `schema`, …);
            // its summary and tags are, so they stay searchable.
            text: format!("{note_body}\n{name}\n{summary}\n{tags_line}"),
            range_len: body.len() as u64,
            range_lines: super::projection_line_end(body),
            range_sha256: sha256_hex(body.as_bytes()),
            row_sha256: None,
            truncated: false,
            origin: ORIGIN_LIVE,
            ..Unit::default()
        };
        writer
            .insert(&unit)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        watermark.files.insert(
            name,
            FileStamp {
                size,
                mtime_ns,
                file_identity: keep_identity(
                    current.identity.as_deref(),
                    recorded
                        .as_ref()
                        .map(|stamp| stamp.file_identity.as_str())
                        .unwrap_or(""),
                ),
                change_time_ns: keep_change_time(
                    current.change_time_ns,
                    recorded
                        .as_ref()
                        .map(|stamp| stamp.change_time_ns)
                        .unwrap_or(0),
                ),
            },
        );
    }
    let stale: Vec<String> = watermark
        .files
        .keys()
        .filter(|name| !seen.contains(*name))
        .cloned()
        .collect();
    for name in stale {
        writer
            .remove_rel_path(&name)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        watermark.files.remove(&name);
    }

    let finalize = cost::phase("finalize");
    let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
        .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
    let rows = counts.rows;
    let mut meta = IndexMeta::new(source, Value::Null, redactor);
    meta.rows = rows;
    meta.built_at_ms = super::now_ms();
    meta.newest_unit_ts = counts.newest_unit_ts;
    meta.redacted_units = counts.redacted_units;
    meta.redacted_fields = counts.redacted_fields;
    meta.watermark = serde_json::to_value(&watermark).unwrap_or(Value::Null);
    meta.store_for_source(source, &tx)
        .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    // After `meta` is rewritten (that write clears the table): the narrow-table
    // fingerprint the next open compares against.
    super::record_narrow_fingerprint(&tx)
        .map_err(|error| BuildError::Failed(format!("index fingerprint write failed: {error}")))?;
    // The finalize stage ends here: the commit and the report are not part of it.
    drop(finalize);
    let added = writer.added;
    let removed = writer.removed;
    let rebuilt = writer.rebuilt;
    let redacted_units = counts.redacted_units;
    let redacted_fields = counts.redacted_fields;
    if !config.still_current() {
        return Err(BuildError::Failed("configuration_changed".into()));
    }
    tx.commit()
        .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;

    Ok(Stats {
        rows,
        added,
        removed,
        rebuilt,
        redacted_units,
        redacted_fields,
        reason: if rebuild { None } else { identity_reason },
        detail: Some(json!({ "files": watermark.files.len() })),
    })
}

// ---------------------------------------------------------------------------
// Hermes notes (one SQLite `state.db`; codex-shaped locators)
// ---------------------------------------------------------------------------

/// The Hermes build: a whole-store pass whose increment is the **database and
/// WAL file stamps**. Hermes timestamps can regress (compaction re-inserts rows
/// with their original time), so the rowid clock the OpenCode build uses is not
/// a safe increment; a changed stamp re-reads the whole store, which stays cheap
/// for a personal agent's database.
///
/// One projected row (active=1 user/assistant content) = one unit, addressed
/// by `Locator::codex(session_id, Some(id), id, "/content")`.
fn build_hermes(
    config: &RecallConfig,
    source: &SourceConfig,
    index_path: &Path,
    rebuild: bool,
    redactor: &Redactor,
) -> Result<Stats, BuildError> {
    let db_path = source.db.clone().unwrap_or_default();
    if db_path.is_empty() {
        return Err(BuildError::Unavailable(
            "hermes source has no db path configured".to_string(),
        ));
    }
    let db_file = Path::new(&db_path);
    if !db_file.is_file() {
        return Err(BuildError::Unavailable(format!(
            "hermes db is not a file: {db_path}"
        )));
    }
    let stamp = HostStamp::read(db_file).ok_or_else(|| {
        BuildError::Unavailable(format!("hermes db cannot be stamped: {db_path}"))
    })?;
    // Unchanged fast path: the host db is byte-identical to what the last round
    // indexed, so the report is answered without opening the index writable —
    // one narrow aggregate pass instead of finalize, and zero write
    // transactions.
    if !rebuild {
        if let Some(stats) =
            hermes_unchanged_probe(source, index_path, db_path.as_str(), &stamp, redactor)?
        {
            return Ok(stats);
        }
    }
    let mut conn = open_writable(index_path)
        .map_err(|error| BuildError::Failed(format!("index cannot be opened: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| BuildError::Failed(format!("index transaction failed: {error}")))?;
    let previous = IndexMeta::load(&tx)
        .map_err(|error| BuildError::Failed(format!("index meta unreadable: {error}")))?;
    let identity_reason = rebuild_reason(previous.as_ref(), source, None, redactor).or_else(|| {
        previous
            .as_ref()
            .filter(|meta| !super::hermes_index_matches_db(&tx, source, meta))
            .map(|_| "source_db_mismatch")
    });
    let identity_changed = previous.is_none() || identity_reason.is_some();
    let previous_watermark: Option<SqliteWatermark> = previous
        .as_ref()
        .and_then(|meta| serde_json::from_value::<SqliteWatermark>(meta.watermark.clone()).ok());
    let stamp_unchanged = previous_watermark
        .as_ref()
        .map(|watermark| stamp.matches(watermark))
        .unwrap_or(false);
    if !rebuild && !identity_changed && stamp_unchanged {
        // Reached only when `hermes_unchanged_probe` declined (e.g., pending
        // narrow repair, out-of-sync `session_titles`, or `last_build_failed`).
        // Commit finalize + refreshed meta so the repair persists and
        // `last_build_failed` clears (`W1-F4`).
        let finalize = cost::phase("finalize");
        let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
            .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
        let rows = counts.rows;
        let mut meta = IndexMeta::new(source, Value::Null, redactor);
        meta.rows = rows;
        meta.built_at_ms = super::now_ms();
        meta.newest_unit_ts = counts.newest_unit_ts;
        meta.redacted_units = counts.redacted_units;
        meta.redacted_fields = counts.redacted_fields;
        meta.watermark = serde_json::to_value(SqliteWatermark {
            kind: "hermes".to_string(),
            ts_column: "last_activity_at".to_string(),
            rows: previous_watermark
                .as_ref()
                .map(|watermark| watermark.rows)
                .unwrap_or(0),
            max_ts: 0,
            generation: SCHEMA_HERMES_SQLITE_V1.to_string(),
            max_rowid: None,
            reconcile_cursor: None,
            reconcile_round: 0,
            reconcile_window: 0,
            db_stamp: Some(stamp.db),
            wal_stamp: stamp.wal,
            wal_salt: stamp.salt,
            db_header: stamp.db_header,
            shm_header: stamp.shm_header,
            quiet_rounds: 0,
            oversize_rows: Vec::new(),
            part_max_rowid: None,
            part_max_updated: 0,
        })
        .unwrap_or(Value::Null);
        meta.watermark["db_path_sha256"] = json!(sha256_hex(db_path.replace('\\', "/").as_bytes()));
        meta.store_for_source(source, &tx)
            .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
        super::record_narrow_fingerprint(&tx).map_err(|error| {
            BuildError::Failed(format!("index fingerprint write failed: {error}"))
        })?;
        drop(finalize);
        if !config.still_current() {
            return Err(BuildError::Failed("configuration_changed".into()));
        }
        tx.commit()
            .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;
        return Ok(Stats {
            rows,
            added: 0,
            removed: 0,
            rebuilt: false,
            redacted_units: counts.redacted_units,
            redacted_fields: counts.redacted_fields,
            reason: None,
            detail: Some(json!({ "unchanged": true, "db": db_path })),
        });
    }
    let mut writer = Writer::new(&tx, &source.source_id, redactor);
    let mut full_rebuild = rebuild || identity_changed;
    let readonly = hermes::open_db_legacy(source, Path::new(&source.root))
        .map_err(|error| BuildError::Unavailable(format!("hermes db cannot be opened: {error}")))?;
    let sessions = hermes::load_sessions(&readonly)
        .map_err(|error| BuildError::Failed(format!("hermes sessions query failed: {error}")))?;
    let mut sessions_scanned = 0u64;
    let mut messages_scanned = 0u64;

    // For incremental Hermes (`W1-F4`): verify that changes are strictly
    // append-only with respect to existing rows (no modified earlier message
    // digest, no out-of-order message ID below an existing message in the same
    // session, and no cleared/renamed title on an existing session). Whenever
    // any of those occur, fall back cleanly to `writer.reset()` + full rebuild
    // so `sessions`, `session_titles`, and every equal-timestamp tie are 100%
    // identical to a fresh rebuild. Query-time ties are broken by
    // source-derived columns (never `rowid`), so insertion order cannot
    // change page membership between an append round and a rebuild.
    let active_messages = if !full_rebuild {
        let messages = hermes::load_active_messages(&readonly).map_err(|error| {
            BuildError::Failed(format!("hermes messages query failed: {error}"))
        })?;
        let existing_keys: std::collections::HashMap<String, (i64, String, String)> = {
            let mut statement = tx
                .prepare(
                    "SELECT doc_key, rowid, digest, session_id FROM doc_keys WHERE origin = 'live'",
                )
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ),
                    ))
                })
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            rows.collect::<Result<_, _>>()
                .map_err(|error| BuildError::Failed(error.to_string()))?
        };
        let mut max_existing_id: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        for (doc_key, (_, _, session_id)) in &existing_keys {
            // `doc_key` embeds `Locator::codex(..., id as u64, ...)` (`"line":<id>`).
            if let Some(locator) = doc_key.split('\u{1f}').nth(2) {
                if let Ok(value) = serde_json::from_str::<Value>(locator) {
                    if let Some(id) = value.get("line").and_then(Value::as_i64) {
                        max_existing_id
                            .entry(session_id.clone())
                            .and_modify(|max| *max = (*max).max(id))
                            .or_insert(id);
                    }
                }
            }
        }
        let rel = session_rel_path(&db_path);
        let mut can_incremental = true;
        for message in &messages {
            let unit = hermes_unit(
                &message.session_id,
                &message.title,
                &rel,
                message.id,
                message.role,
                message.content.clone(),
                if message.timestamp_ms == 0 {
                    message.last_activity_ms.unwrap_or(0)
                } else {
                    message.timestamp_ms
                },
            );
            let locator_json = unit.locator.compact_json();
            let key = unit.doc_key_with(&source.source_id, &locator_json);
            if let Some((_, stored_digest, _)) = existing_keys.get(&key) {
                let (masked_title, _) = redactor.redact(&unit.title);
                let (masked_text, _) = redactor.redact(&unit.text);
                let digest = unit.doc_digest_with_locator(
                    &source.source_id,
                    &masked_text,
                    &masked_title,
                    &locator_json,
                );
                if stored_digest != &digest {
                    can_incremental = false;
                    break;
                }
            } else if let Some(&max_id) = max_existing_id.get(&message.session_id) {
                if message.id <= max_id {
                    can_incremental = false;
                    break;
                }
            }
        }
        if !can_incremental {
            full_rebuild = true;
            None
        } else {
            Some(messages)
        }
    } else {
        None
    };

    if full_rebuild {
        writer
            .reset()
            .map_err(|error| BuildError::Failed(format!("index clear failed: {error}")))?;
        // Full rebuild: the cleared tables are re-projected message by message
        // (the pre-existing walk, session by session in the sessions order).
        for session in &sessions {
            sessions_scanned += 1;
            let session_id = &session.id;
            let display_title = session.title.clone();
            let last_activity_ms = session.last_activity_ms.unwrap_or(0);
            let messages = hermes::load_messages(&readonly, session_id).map_err(|error| {
                BuildError::Failed(format!("hermes messages query failed: {error}"))
            })?;
            for message in messages {
                messages_scanned += 1;
                let unit = hermes_unit(
                    session_id,
                    &display_title,
                    &session_rel_path(&db_path),
                    message.id,
                    message.role,
                    message.content,
                    if message.timestamp_ms == 0 {
                        last_activity_ms
                    } else {
                        message.timestamp_ms
                    },
                );
                writer
                    .insert(&unit)
                    .map_err(|error| BuildError::Failed(error.to_string()))?;
            }
        }
    } else {
        // Incremental round (IDX-06): append-only inserts + stale removal.
        // The traversal order matches the full rebuild's session walk
        // (`hermes.rs`: newest activity first, session id, message id), and
        // query-time equal-timestamp ties are broken by source-derived
        // columns — so an append round and a rebuild produce the exact same
        // order and page membership (`W1-F4`).
        cost::counter("index.hermes_incremental_rounds", 1);
        let mut seen_doc_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut last_session: Option<String> = None;
        let messages = active_messages.unwrap_or_default();
        for message in messages {
            if last_session.as_deref() != Some(message.session_id.as_str()) {
                sessions_scanned += 1;
                last_session = Some(message.session_id.clone());
            }
            messages_scanned += 1;
            let display_title = message.title.clone();
            let unit = hermes_unit(
                &message.session_id,
                &display_title,
                &session_rel_path(&db_path),
                message.id,
                message.role,
                message.content,
                if message.timestamp_ms == 0 {
                    message.last_activity_ms.unwrap_or(0)
                } else {
                    message.timestamp_ms
                },
            );
            seen_doc_keys.insert(unit.doc_key(&source.source_id));
            writer
                .insert(&unit)
                .map_err(|error| BuildError::Failed(error.to_string()))?;
        }
        // Live rows the host no longer holds (deactivated, emptied or deleted
        // messages, and whole vanished sessions) go, exactly as a rebuild
        // would leave them.
        let stale = {
            let mut statement = tx
                .prepare("SELECT rowid, doc_key FROM doc_keys WHERE origin = 'live'")
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            let mut stale = Vec::new();
            for row in rows {
                let (rowid, key) = row.map_err(|error| BuildError::Failed(error.to_string()))?;
                if !seen_doc_keys.contains(&key) {
                    stale.push((rowid, key));
                }
            }
            stale
        };
        writer
            .remove_rows(stale)
            .map_err(|error| BuildError::Failed(error.to_string()))?;
        // Sessions whose live rows are all gone keep no label row, and any
        // session whose live title was cleared loses its label row too.
        tx.execute(
            "DELETE FROM sessions WHERE session_id NOT IN \
             (SELECT DISTINCT session_id FROM doc_keys)",
            [],
        )
        .map_err(|error| BuildError::Failed(error.to_string()))?;
        for session in &sessions {
            let has_label = session
                .title
                .as_deref()
                .map(|raw| {
                    let (redacted, _) = redactor.redact(raw);
                    let trimmed = redacted.trim();
                    !trimmed.is_empty() && trimmed != session.id
                })
                .unwrap_or(false);
            if !has_label {
                tx.execute(
                    "DELETE FROM sessions WHERE session_id = ?1",
                    params![session.id],
                )
                .map_err(|error| BuildError::Failed(error.to_string()))?;
            }
        }
    }
    let added = writer.added;

    let finalize = cost::phase("finalize");
    let counts = finish_counts(&tx, newest_floor(previous.as_ref()))
        .map_err(|error| BuildError::Failed(format!("index finalize failed: {error}")))?;
    let rows = counts.rows;
    let mut meta = IndexMeta::new(source, Value::Null, redactor);
    meta.rows = rows;
    meta.built_at_ms = super::now_ms();
    meta.newest_unit_ts = counts.newest_unit_ts;
    meta.redacted_units = counts.redacted_units;
    meta.redacted_fields = counts.redacted_fields;
    meta.watermark = serde_json::to_value(SqliteWatermark {
        kind: "hermes".to_string(),
        ts_column: "last_activity_at".to_string(),
        rows: previous_watermark
            .as_ref()
            .map(|watermark| watermark.rows)
            .unwrap_or(0),
        max_ts: 0,
        generation: SCHEMA_HERMES_SQLITE_V1.to_string(),
        max_rowid: None,
        reconcile_cursor: None,
        reconcile_round: 0,
        reconcile_window: 0,
        db_stamp: Some(stamp.db),
        wal_stamp: stamp.wal,
        wal_salt: stamp.salt,
        db_header: stamp.db_header,
        shm_header: stamp.shm_header,
        quiet_rounds: 0,
        oversize_rows: Vec::new(),
        part_max_rowid: None,
        part_max_updated: 0,
    })
    .unwrap_or(Value::Null);
    meta.watermark["db_path_sha256"] = json!(sha256_hex(db_path.replace('\\', "/").as_bytes()));
    meta.store_for_source(source, &tx)
        .map_err(|error| BuildError::Failed(format!("index meta write failed: {error}")))?;
    super::record_narrow_fingerprint(&tx)
        .map_err(|error| BuildError::Failed(format!("index fingerprint write failed: {error}")))?;
    drop(finalize);
    let removed = writer.removed;
    let rebuilt = writer.rebuilt;
    let redacted_units = counts.redacted_units;
    let redacted_fields = counts.redacted_fields;
    if !config.still_current() {
        return Err(BuildError::Failed("configuration_changed".into()));
    }
    tx.commit()
        .map_err(|error| BuildError::Failed(format!("index commit failed: {error}")))?;
    Ok(Stats {
        rows,
        added,
        removed,
        rebuilt,
        redacted_units,
        redacted_fields,
        reason: if rebuild { None } else { identity_reason },
        detail: Some(json!({
            "db": db_path,
            "sessions": sessions_scanned,
            "messages": messages_scanned,
        })),
    })
}

/// The DSH unchanged fast path: every carrier is `decide_dsh`-unchanged, the
/// relabel list is empty, the archive registry has nothing to do and no log was
/// opened. Unchanged gaps retain their previous warnings. The report answers
/// from the stored `meta` and the freshly listed inventory, read-only.
fn dsh_unchanged_probe(
    source: &SourceConfig,
    index_path: &Path,
    fallback: Option<&super::fallback::FallbackContext>,
    redactor: &Redactor,
) -> Result<Option<Stats>, BuildError> {
    let inventory = match dsh::inventory(Path::new(&source.root)) {
        Ok(inventory) => inventory,
        // The regular round owns the Unavailable report for a bad root.
        Err(_) => return Ok(None),
    };
    let Ok(conn) =
        Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Ok(None);
    };
    let Ok(Some(meta)) = IndexMeta::load(&conn) else {
        return Ok(None);
    };
    if meta.last_build_failed {
        return Ok(None);
    }
    let identity = fallback.map(|context| context.identity());
    if !super::fallback::registry_valid(&conn, &meta)
        || rebuild_reason(Some(&meta), source, identity.as_ref(), redactor).is_some()
    {
        return Ok(None);
    }
    if !dsh_records_checked(&meta) {
        return Ok(None);
    }
    let watermark: super::watermark::DshWatermark =
        match serde_json::from_value(meta.watermark.clone()) {
            Ok(watermark) => watermark,
            Err(_) => return Ok(None),
        };
    if super::narrow_repair_pending(&conn) {
        return Ok(None);
    }
    match super::narrow_relabel_paths(&conn) {
        Ok(relabelled) if relabelled.is_empty() => {}
        _ => return Ok(None),
    }
    if !session_titles_in_sync(&conn) {
        return Ok(None);
    }
    let gaps = dsh_gaps(&meta)?;
    let archive_invalid = dsh_archive_gaps(&meta)?;
    if meta.corrupt_sessions()
        != (archive_invalid.len() + gaps.values().filter(|g| !g.partial_tail).count()) as u64
    {
        // An unreadable carrier without a usable file stamp needs a fresh check.
        return Ok(None);
    }
    let mut matched_gaps = 0usize;
    // Per carrier: the exact `decide_dsh` unchanged verdict (size and mtime
    // equal, identity unchanged, no missing field to fill), with no log opened.
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for session in &inventory.sessions {
        let Some(meta_stamp) = super::stamp::file_stamp_full(&session.path) else {
            return Ok(None);
        };
        if let Some(gap) = gaps.get(&session.rel_path) {
            if !file_stamp_unchanged(&gap.stamp, &meta_stamp) {
                return Ok(None);
            }
            matched_gaps += 1;
            continue;
        }
        let Some(entry) = watermark.files.get(&session.rel_dir) else {
            return Ok(None);
        };
        let size = meta_stamp.size;
        let mtime_ns = meta_stamp.mtime_ns;
        let change_time_ns = meta_stamp.change_time_ns;
        let identity = meta_stamp.identity;
        let matches = entry.file == session.rel_path
            && size >= entry.size
            && size == entry.size
            && mtime_ns == entry.mtime_ns
            && !identity_changed(&entry.file_identity, identity.as_deref())
            && !change_time_moved(entry.change_time_ns, change_time_ns)
            && !entry_needs_fill(
                &entry.head_probe,
                &entry.anchor_probe,
                &entry.file_identity,
                identity.as_deref(),
                entry.change_time_ns,
                change_time_ns,
            );
        if !matches {
            return Ok(None);
        }
        seen.insert(session.rel_dir.as_str());
    }
    // A watermark entry whose carrier is gone means rows must be dropped.
    if watermark.files.len() != seen.len() || gaps.len() != matched_gaps {
        return Ok(None);
    }
    // Archive: registry synthesis, read-only.
    let archive_report = match fallback {
        None => {
            if meta.fallback.is_some() {
                return Ok(None);
            }
            None
        }
        Some(context) => {
            if !context.inventory_current(&meta) {
                return Ok(None);
            }
            let live_sessions = match opencode_probe_unit_backed(&conn) {
                Ok(live_sessions) => live_sessions,
                Err(_) => return Ok(None),
            };
            let mut report = match context.unchanged_report_dsh(&conn, &live_sessions) {
                Ok(Some(report)) => report,
                Ok(None) | Err(_) => return Ok(None),
            };
            let archive_count_matches = meta
                .fallback
                .as_ref()
                .map(|stored| stored.archive_only_sessions == report.archive_only_sessions)
                .unwrap_or(false);
            if context.available() && !archive_count_matches {
                return Ok(None);
            }
            report.disclose_dsh_gaps(&archive_invalid);
            Some((context, report))
        }
    };
    let _finalize = cost::phase("finalize");
    // The durable counters and narrow shape were committed together.
    // The unchanged probe has already validated the selection and shape.
    let (rows, redacted_units, redacted_fields) =
        (meta.rows, meta.redacted_units, meta.redacted_fields);
    let mut detail = json!({ "files": watermark.files.len() });
    dsh_gap_counts(&mut detail, &gaps, 0, archive_invalid.len() as u64);
    if !inventory.unsupported.is_empty() {
        detail["unsupported_sessions"] = json!(inventory.unsupported.len() as u64);
    }
    if let Some((context, report)) = &archive_report {
        detail["archive"] = context.detail(report, None);
    }
    Ok(Some(Stats {
        rows,
        added: 0,
        removed: 0,
        rebuilt: false,
        redacted_units,
        redacted_fields,
        reason: None,
        detail: Some(detail),
    }))
}

/// The file-set unchanged fast path (docs / memfiles / host_instr): every file
/// matches its `FileStamp` and the watermark holds no extra carrier, so the
/// regular round would read nothing (unchanged files skip their read, and an
/// unreadable or vanished file fails the stamp check here first). The report
/// answers read-only; the expansion keys are the caller's own configuration
/// detail, passed through unchanged.
fn file_set_unchanged_probe(
    source: &SourceConfig,
    index_path: &Path,
    files: &[(String, PathBuf)],
    expansion: Option<&Value>,
    prune_stale: bool,
    redactor: &Redactor,
) -> Result<Option<Stats>, BuildError> {
    let Ok(conn) =
        Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Ok(None);
    };
    let Ok(Some(meta)) = IndexMeta::load(&conn) else {
        return Ok(None);
    };
    if meta.last_build_failed {
        return Ok(None);
    }
    if rebuild_reason(Some(&meta), source, None, redactor).is_some() {
        return Ok(None);
    }
    let watermark: super::watermark::FilesWatermark =
        match serde_json::from_value(meta.watermark.clone()) {
            Ok(watermark) => watermark,
            Err(_) => return Ok(None),
        };
    if super::narrow_repair_pending(&conn) {
        return Ok(None);
    }
    if !session_titles_in_sync(&conn) {
        return Ok(None);
    }
    for (rel, path) in files {
        let Some(entry) = watermark.files.get(rel) else {
            return Ok(None);
        };
        let Some(current) = super::stamp::file_stamp_full(path) else {
            // A vanished or unreadable file drops rows in the regular round.
            return Ok(None);
        };
        if !file_stamp_unchanged(entry, &current) {
            return Ok(None);
        }
    }
    // A watermark entry whose file is gone means rows must be dropped (only
    // when the walk is authoritative; a truncated walk keeps existing rows).
    if prune_stale && watermark.files.len() != files.len() {
        return Ok(None);
    }
    let _finalize = cost::phase("finalize");
    // The durable counters and narrow shape were committed together.
    // The unchanged probe has already validated the selection and shape.
    let (rows, redacted_units, redacted_fields) =
        (meta.rows, meta.redacted_units, meta.redacted_fields);
    let mut detail =
        json!({ "files": if prune_stale { files.len() } else { watermark.files.len() } });
    if let Some(Value::Object(expansion)) = expansion {
        for (key, value) in expansion {
            if key != "files" {
                detail[&key.clone()] = value.clone();
            }
        }
    }
    Ok(Some(Stats {
        rows,
        added: 0,
        removed: 0,
        rebuilt: false,
        redacted_units,
        redacted_fields,
        reason: None,
        detail: Some(detail),
    }))
}

/// The rel path every hermes unit carries (the same slash-normalized string the
/// watermark's `db_path_sha256` fingerprints).
fn session_rel_path(db_path: &str) -> String {
    db_path.replace('\\', "/")
}

/// The device-file unchanged fast path: every listed file matches its
/// `FileStamp`, no watermark entry lost its file. A file that fails to stat or
/// read this round is not unchanged (the regular round treats it the same way).
fn files_unchanged_probe(
    source: &SourceConfig,
    index_path: &Path,
    redactor: &Redactor,
) -> Result<Option<Stats>, BuildError> {
    let entries = match std::fs::read_dir(Path::new(&source.root)) {
        Ok(entries) => entries,
        Err(_) => return Ok(None),
    };
    let Ok(conn) =
        Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Ok(None);
    };
    let Ok(Some(meta)) = IndexMeta::load(&conn) else {
        return Ok(None);
    };
    if meta.last_build_failed {
        return Ok(None);
    }
    if rebuild_reason(Some(&meta), source, None, redactor).is_some() {
        return Ok(None);
    }
    let watermark: super::watermark::FilesWatermark =
        match serde_json::from_value(meta.watermark.clone()) {
            Ok(watermark) => watermark,
            Err(_) => return Ok(None),
        };
    if super::narrow_repair_pending(&conn) {
        return Ok(None);
    }
    if !session_titles_in_sync(&conn) {
        return Ok(None);
    }
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            return Ok(None);
        };
        if file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            return Ok(None);
        };
        if admitted_note_date(&name).is_none() {
            continue;
        }
        let path = entry.path();
        let Some(current) = super::stamp::file_stamp_full(&path) else {
            return Ok(None);
        };
        let Some(stamp) = watermark.files.get(&name) else {
            return Ok(None);
        };
        if !file_stamp_unchanged(stamp, &current) {
            return Ok(None);
        }
        seen.insert(name);
    }
    if watermark.files.len() != seen.len() {
        return Ok(None);
    }
    let _finalize = cost::phase("finalize");
    // The durable counters and narrow shape were committed together.
    // The unchanged probe has already validated the selection and shape.
    let (rows, redacted_units, redacted_fields) =
        (meta.rows, meta.redacted_units, meta.redacted_fields);
    Ok(Some(Stats {
        rows,
        added: 0,
        removed: 0,
        rebuilt: false,
        redacted_units,
        redacted_fields,
        reason: None,
        detail: Some(json!({ "files": watermark.files.len() })),
    }))
}

/// The JSONL unchanged fast path (see [`opencode_unchanged_probe`] for the
/// shared shape). Every carrier is re-verified against its stored watermark
/// entry with the exact `decide_jsonl` "unchanged" criteria (`size`/`mtime`
/// equal, identity unchanged, no missing field to fill), the watermark holds no
/// carrier the file list lost, and — for Codex — the external thread titles
/// still match the stored labels, since they live outside the carriers.
#[allow(clippy::too_many_arguments)]
fn jsonl_unchanged_probe(
    source: &SourceConfig,
    index_path: &Path,
    files: &[(String, PathBuf)],
    fallback: Option<&super::fallback::FallbackContext>,
    redactor: &Redactor,
) -> Result<Option<Stats>, BuildError> {
    let Ok(conn) =
        Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Ok(None);
    };
    let Ok(Some(meta)) = IndexMeta::load(&conn) else {
        return Ok(None);
    };
    if meta.last_build_failed {
        return Ok(None);
    }
    if !super::fallback::registry_valid(&conn, &meta)
        || rebuild_reason(
            Some(&meta),
            source,
            fallback.map(|c| c.identity()).as_ref(),
            redactor,
        )
        .is_some()
    {
        return Ok(None);
    }
    let watermark: super::watermark::JsonlWatermark =
        match serde_json::from_value(meta.watermark.clone()) {
            Ok(watermark) => watermark,
            Err(_) => return Ok(None),
        };
    if super::narrow_repair_pending(&conn) {
        return Ok(None);
    }
    if !session_titles_in_sync(&conn) {
        return Ok(None);
    }
    // Per carrier: the exact `decide_jsonl` unchanged verdict.
    let mut compressed_carriers = 0u64;
    let mut compressed_rows = 0u64;
    for (rel_path, path) in files {
        let Some(entry) = watermark.files.get(rel_path) else {
            return Ok(None);
        };
        let compressed = crate::codex_rollout_file::is_compressed(path);
        let opened = if source.kind == SourceKind::Workbuddy {
            match workbuddy::open_carrier(Path::new(&source.root), rel_path) {
                Ok((file, _)) => Some(file),
                Err(_) => return Ok(None),
            }
        } else {
            None
        };
        let stamped = if let Some(file) = opened.as_ref() {
            file_stamp_from_file(file).map(|(size, mtime_ns)| super::stamp::FileMetaStamp {
                size,
                mtime_ns,
                change_time_ns: super::stamp::file_change_time_from_file(file),
                identity: super::stamp::file_identity_from_file(file),
            })
        } else {
            super::stamp::file_stamp_full(path)
        };
        let Some(meta_stamp) = stamped else {
            return Ok(None);
        };
        let size = meta_stamp.size;
        let mtime_ns = meta_stamp.mtime_ns;
        let change_time_ns = meta_stamp.change_time_ns;
        let identity = meta_stamp.identity;
        if size < entry.size || size < entry.offset {
            return Ok(None);
        }
        if identity_changed(&entry.file_identity, identity.as_deref()) {
            return Ok(None);
        }
        if size != entry.size
            || mtime_ns != entry.mtime_ns
            || change_time_moved(entry.change_time_ns, change_time_ns)
        {
            return Ok(None);
        }
        if entry_needs_fill(
            &entry.head_probe,
            &entry.anchor_probe,
            &entry.file_identity,
            identity.as_deref(),
            entry.change_time_ns,
            change_time_ns,
        ) {
            return Ok(None);
        }
        if compressed {
            compressed_carriers += 1;
            compressed_rows += entry.lines;
        }
    }
    // A watermark entry whose carrier is gone means rows must be dropped.
    if watermark.files.len() != files.len() {
        return Ok(None);
    }
    // Codex thread titles live outside the carriers; a change would make the
    // regular round's label refresh write. Compare exactly what it would write.
    if source.kind == SourceKind::Codex {
        if !certify::checked_titles(&meta) {
            return Ok(None);
        }
        let existing = match load_session_titles(&conn) {
            Ok(existing) => existing,
            Err(_) => return Ok(None),
        };
        let loaded = codex::load_titles(Path::new(&source.root), source);
        if existing.keys().any(|id| {
            !loaded.contains_key(id)
                && !conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM archive_sessions WHERE session_id=?1)",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )
                    .unwrap_or(false)
        }) {
            return Ok(None);
        }
        for (session_id, raw) in loaded {
            let truncated = crate::providers::utils::truncate_summary(
                &raw,
                crate::providers::utils::TITLE_MAX_CHARS,
            );
            let (redacted, _) = redactor.redact(&truncated);
            let title = redacted.trim();
            if title.is_empty() || title == session_id {
                if existing
                    .get(&session_id)
                    .is_some_and(|old| old != &session_id)
                {
                    return Ok(None);
                }
                continue;
            }
            if existing.get(&session_id).map(String::as_str) != Some(title) {
                return Ok(None);
            }
        }
    }
    // Archive: registry synthesis, read-only.
    let archive_report = match fallback {
        None => {
            if meta.fallback.is_some() {
                return Ok(None);
            }
            None
        }
        Some(context) => {
            if !context.inventory_current(&meta) {
                return Ok(None);
            }
            let live_sessions = match opencode_probe_unit_backed(&conn) {
                Ok(live_sessions) => live_sessions,
                Err(_) => return Ok(None),
            };
            let report = match context.unchanged_report_jsonl(&conn, source, &live_sessions) {
                Ok(Some(report)) => report,
                Ok(None) | Err(_) => return Ok(None),
            };
            let archive_count_matches = meta
                .fallback
                .as_ref()
                .map(|stored| stored.archive_only_sessions == report.archive_only_sessions)
                .unwrap_or(false);
            if context.available() && !archive_count_matches {
                return Ok(None);
            }
            Some((context, report))
        }
    };
    let _finalize = cost::phase("finalize");
    // The durable counters and narrow shape were committed together.
    // The unchanged probe has already validated the selection and shape.
    let (rows, redacted_units, redacted_fields) =
        (meta.rows, meta.redacted_units, meta.redacted_fields);
    // A skipped record remains a gap until its file is repaired or removed.
    let mut detail = json!({ "files": watermark.files.len() });
    jsonl_gaps(&mut detail, &meta);
    if source.kind == SourceKind::Codex && compressed_carriers > 0 {
        detail["compressed_carriers"] = json!(compressed_carriers);
        detail["compressed_rows"] = json!(compressed_rows);
    }
    if let Some((context, report)) = &archive_report {
        detail["archive"] = context.detail(report, None);
    }
    Ok(Some(Stats {
        rows,
        added: 0,
        removed: 0,
        rebuilt: false,
        redacted_units,
        redacted_fields,
        reason: None,
        detail: Some(detail),
    }))
}

/// One hermes message's unit (the projection both the rebuild walk and the
/// bulk incremental pass share — identical fields, identical digests).
fn hermes_unit(
    session_id: &str,
    display_title: &Option<String>,
    rel_path: &str,
    id: i64,
    role: &'static str,
    content: String,
    timestamp_ms: i64,
) -> Unit {
    Unit {
        session_id: session_id.to_string(),
        session_kind: SESSION_KIND_INTERACTIVE,
        title: display_title
            .clone()
            .unwrap_or_else(|| session_id.to_string()),
        rel_path: rel_path.to_string(),
        locator: Locator::codex(session_id, Some(&id.to_string()), id as u64, "/content"),
        timestamp_ms,
        role,
        kind: UNIT_KIND_TEXT,
        text: content.clone(),
        range_len: content.len() as u64,
        range_lines: super::projection_line_end(&content),
        range_sha256: sha256_hex(content.as_bytes()),
        row_sha256: Some(sha256_hex(format!("{}:{}", id, content).as_bytes())),
        truncated: false,
        origin: ORIGIN_LIVE,
        ..Unit::default()
    }
}

/// The hermes unchanged fast path: the host db is byte-identical (stamp), the
/// identity facts match and no narrow repair is pending. The report values come
/// from one narrow aggregate pass over `doc_keys`, read-only — the same numbers
/// the in-transaction unchanged path recomputed (and the redaction bookkeeping
/// it used to under-report as zero). `Ok(None)` = regular round.
fn hermes_unchanged_probe(
    source: &SourceConfig,
    index_path: &Path,
    db_path: &str,
    stamp: &HostStamp,
    redactor: &Redactor,
) -> Result<Option<Stats>, BuildError> {
    let Ok(conn) =
        Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Ok(None);
    };
    let Ok(Some(meta)) = IndexMeta::load(&conn) else {
        return Ok(None);
    };
    if meta.last_build_failed {
        return Ok(None);
    }
    if rebuild_reason(Some(&meta), source, None, redactor).is_some() {
        return Ok(None);
    }
    if !super::hermes_index_matches_db(&conn, source, &meta) {
        return Ok(None);
    }
    let watermark: SqliteWatermark = match serde_json::from_value(meta.watermark.clone()) {
        Ok(watermark) => watermark,
        Err(_) => return Ok(None),
    };
    if !stamp.matches(&watermark) {
        return Ok(None);
    }
    // A pending narrow repair must land through a writable round.
    if super::narrow_repair_pending(&conn) {
        return Ok(None);
    }
    // The label sync the finalize performs must have nothing to do either.
    if !session_titles_in_sync(&conn) {
        return Ok(None);
    }
    // One narrow pass answers rows and the redaction bookkeeping (the same
    // formulas `finish_counts` applies, without its label sync).
    let _finalize = cost::phase("finalize");
    // The durable counters and narrow shape were committed together.
    // The unchanged probe has already validated the selection and shape.
    let (rows, redacted_units, redacted_fields) =
        (meta.rows, meta.redacted_units, meta.redacted_fields);
    Ok(Some(Stats {
        rows,
        added: 0,
        removed: 0,
        rebuilt: false,
        redacted_units,
        redacted_fields,
        reason: None,
        detail: Some(json!({ "unchanged": true, "db": db_path })),
    }))
}

#[test]
fn opencode_live_prune_does_not_remove_archive_evidence() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE doc_keys(session_id TEXT,message_id TEXT,doc_key TEXT,origin TEXT);
        INSERT INTO doc_keys VALUES('s','m','evidence','archive');",
    )
    .unwrap();
    let redactor = Redactor::builtin();
    let mut writer = Writer::new(&conn, "oc", &redactor);
    assert_eq!(writer.prune_message("s", "m", &[]).unwrap(), 0);
    assert!(writer.archive_rows_present("s"));
}
