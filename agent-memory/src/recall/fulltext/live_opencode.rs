//! Bound indexed presentation to a live OpenCode read view. An FTS generation
//! proves where to look, never that its text and session label still apply.

use super::{redact::Redactor, stamp};
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{codes, status, SCHEMA_SQLITE_V2};
use crate::recall::port::{reader::resolve_sqlite, sqlite_v2::V2Reader};
use crate::recall::providers::{SourceHit, SourceOutcome};
use std::path::Path;

/// A writer may freely change size and timestamps. Replacement or a link
/// appearing during the read is different: never deliver the previous handle.
pub(crate) fn identity(path: &Path) -> Option<String> {
    if crate::recall::host_instr::has_link_on_path(path) {
        return None;
    }
    let stamp = stamp::platform_file_stamp_full(path)?;
    stamp
        .meta
        .identity
        .or_else(|| stamp.unix_identity.map(|(dev, ino)| format!("{dev}:{ino}")))
}

fn matches(reader: &V2Reader, hit: &SourceHit, redact: &Redactor) -> bool {
    let Some(meta) = &hit.exact else { return true };
    let reference = &hit.hit;
    let Ok(units) = reader.current_units(&reference.locator, false) else {
        return false;
    };
    units.iter().any(|unit| {
        let (title, _) = redact.redact(&unit.title);
        let title = if title.is_empty() {
            &unit.session_id
        } else {
            title.as_ref()
        };
        unit.locator == reference.locator
            && unit.rel_path == reference.rel_path
            && unit.row_sha256 == reference.fingerprint.row_sha256
            && unit.range_sha256 == reference.fingerprint.range_sha256
            && unit.timestamp_ms == meta.timestamp_ms
            && unit.role == meta.role
            && unit.kind == meta.kind
            && unit.session_kind == meta.session_kind
            && title == hit.title
    })
}

/// One read-only connection per returned source page. The page, not the full
/// ranked list, bounds live message and part reads even on very broad queries.
pub(crate) fn validate_page(
    config: &RecallConfig,
    outcomes: &mut [SourceOutcome],
    page: &mut Vec<(usize, usize)>,
    redactor: &Redactor,
) {
    for (index, outcome) in outcomes.iter_mut().enumerate() {
        let Some(source) = config.source(&outcome.source_id) else {
            continue;
        };
        if source.kind != SourceKind::Opencode {
            continue;
        }
        let indexed_live =
            |&(i, rank): &(usize, usize)| i == index && outcome.hits[rank].exact.is_some();
        let candidates: Vec<_> = page.iter().filter(|p| indexed_live(p)).copied().collect();
        if candidates.is_empty() {
            continue;
        }
        let verified = check_candidates(source, outcome, &candidates, redactor);
        let dropped = candidates.len() - verified.len();
        if dropped == 0 {
            continue;
        }
        page.retain(|entry| !indexed_live(entry) || verified.contains(&entry.1));
        if matches!(outcome.status, status::OK | status::EMPTY) {
            outcome.status = status::PARTIAL;
            outcome.code = Some(codes::RECORD_SKIPPED);
        }
        let detail = outcome.detail.get_or_insert_with(|| serde_json::json!({}));
        detail["opencode_live_unverified"] = serde_json::json!(dropped);
    }
}

fn check_candidates(
    source: &SourceConfig,
    outcome: &SourceOutcome,
    candidates: &[(usize, usize)],
    redactor: &Redactor,
) -> std::collections::BTreeSet<usize> {
    let Some(view) = LiveView::open(source) else {
        return Default::default();
    };
    let mut verified = std::collections::BTreeSet::new();
    for &(_, rank) in candidates {
        let hit = &outcome.hits[rank];
        let eligible = if hit.hit.locator.archive_fallback.is_some() {
            hit.hit
                .locator
                .session_id
                .as_deref()
                .is_some_and(|id| view.missing(id))
        } else {
            matches(&view.reader, hit, redactor)
        };
        if eligible {
            verified.insert(rank);
        }
    }
    if !view.current() {
        verified.clear();
    }
    verified
}

/// A single source view reused across candidates, held only for this request.
pub(crate) struct LiveView {
    reader: V2Reader,
    path: std::path::PathBuf,
    before: String,
}

impl LiveView {
    pub(crate) fn open(source: &SourceConfig) -> Option<Self> {
        let path = super::freshness::opencode_db_path(source);
        let before = identity(&path)?;
        let Ok(Some(carrier)) =
            resolve_sqlite(Path::new(&source.root), &source.root, source.db.as_deref())
        else {
            return None;
        };
        if carrier.probe.generation != SCHEMA_SQLITE_V2 {
            return None;
        }
        let reader = V2Reader::from_connection(
            carrier.conn,
            &carrier.rel_path,
            carrier.probe.parent_id_available,
        )
        .ok()?;
        reader.begin_live_read().ok()?;

        Some(Self {
            reader,
            path,
            before,
        })
    }

    pub(crate) fn current(&self) -> bool {
        identity(&self.path).as_ref() == Some(&self.before)
    }

    /// Archive inventory and domain still authorize the original ref. An
    /// archive *fallback hit* additionally requires proven absence in V2.
    pub(crate) fn missing(&self, session: &str) -> bool {
        !session.is_empty() && matches!(self.reader.live_title(session), Ok(None))
    }

    pub(crate) fn title(&self, session: &str, redactor: &Redactor) -> Option<String> {
        self.reader
            .live_title(session)
            .ok()
            .flatten()
            .map(|title| redactor.redact(&title).0.into_owned())
    }

    /// The audit and lossy exporter use already masked bodies. Check the full
    /// projected channel, not a potentially truncated or redacted read window.
    pub(crate) fn verify_row(
        &self,
        row: &super::row::Row,
        redactor: &Redactor,
    ) -> Option<super::Unit> {
        let locator = row.locator_for(&SourceKind::Opencode);
        self.reader
            .current_units(&locator, false)
            .ok()?
            .into_iter()
            .find(|unit| {
                unit.locator == locator
                    && unit.session_id == row.session_id
                    && unit.rel_path == row.rel_path
                    && unit.timestamp_ms == row.ts
                    && unit.kind == row.kind
                    && unit.role == row.role
                    && unit.session_kind == row.session_kind
                    && unit.row_sha256 == row.row_sha256
                    && unit.range_sha256 == row.range_sha256
                    && redactor.redact(&unit.title).0 == row.title
                    && redactor.redact(&unit.text).0 == row.unit_text()
            })
    }
}
