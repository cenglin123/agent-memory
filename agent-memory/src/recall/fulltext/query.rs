//! L3: exact retrieval over the live-source full-text index.
//!
//! A query is split on whitespace (double quotes group a phrase). Every term
//! must match the same unit (AND). Terms of at least [`TRIGRAM_MIN_CHARS`]
//! characters are handed to the FTS5 trigram `MATCH`; shorter terms cannot be
//! indexed by trigram, so they are verified as substrings on the candidates.
//! A query made only of short terms cannot use the index at all and falls back
//! to the existing scan (`short_terms_fallback`).
//!
//! Two channels answer one query:
//!
//! * **body** — `{text tool_input tool_output} : (…)`, every channel the pre-4
//!   index searched. This is the only channel that can produce more than one
//!   hit per session, and its scoring is byte-identical to the pre-label index
//!   (`bm25(units)` over the same 20 columns).
//! * **label** — `session_titles`, one FTS row per session. The channel keeps
//!   one representative unit per session *before* it reaches the result list: a
//!   session with hundreds of units can never flood the page, and a session the
//!   body channel already returned is not repeated. The label lives in its own
//!   table because an FTS5 row's bm25 is normalized by its total token count —
//!   a label inside the unit row would silently change body scores.
//!
//! Filters, ordering and `group_by_session` run on the candidate stream, so a
//! source never materialises more than [`CANDIDATE_WINDOW`] body rows plus the
//! best `offset + limit + 1` label hits of either title channel (one row per
//! session; the result page is cut only after both channels are merged, and
//! every qualifying session is still counted exactly).

use super::row::{Row, ROW_COLUMNS};

/// Column ordinal just past [`ROW_COLUMNS`] — where a trailing computed score
/// column lands (`bm25(units, …) AS score`).
const ROW_COLUMNS_COUNT: usize = 20;
use super::{
    column_expression, fts_phrase, match_expression, parse_terms, Order, Term, BODY_CHANNELS,
    CANDIDATE_WINDOW, TITLE_TABLE, TITLE_TABLE_BM25,
};
use crate::recall::config::{SourceConfig, SourceKind};
use crate::recall::contract::{
    codes, status, INDEX_REASON_CORRUPT, SCORE_KIND_BM25, SHORT_TERMS_FALLBACK,
};
use crate::recall::providers::{SourceHit, SourceOutcome};
use crate::recall::text::fold_ascii;
use rusqlite::{Connection, ToSql};
use serde_json::{json, Map, Value};

/// Exact-mode request filters.
#[derive(Debug, Clone)]
pub struct ExactFilters {
    pub session_id: Option<String>,
    /// Inclusive lower bound, milliseconds since the epoch.
    pub since_ms: Option<i64>,
    /// Exclusive upper bound, milliseconds since the epoch.
    pub until_ms: Option<i64>,
    pub roles: Option<Vec<String>>,
    pub kinds: Option<Vec<String>>,
    pub session_kinds: Option<Vec<String>>,
    pub order: Order,
    pub group_by_session: bool,
}

impl Default for ExactFilters {
    fn default() -> Self {
        ExactFilters {
            session_id: None,
            since_ms: None,
            until_ms: None,
            roles: None,
            kinds: None,
            session_kinds: None,
            order: Order::Newest,
            group_by_session: false,
        }
    }
}

impl ExactFilters {
    pub fn new() -> ExactFilters {
        ExactFilters::default()
    }
}

/// One exact query against one source.
pub enum ExactSearch {
    /// The index answered (possibly with zero hits).
    Hits(Box<SourceOutcome>),
    /// The index cannot answer; the caller runs the existing scan and reports
    /// this reason (`INDEX_MISSING` / `INDEX_STALE` / `INDEX_CORRUPT` /
    /// `short_terms_fallback`).
    Fallback(FallbackReason),
}

/// Old device indexes could admit non-direct names and invalid dates. Verify
/// only the bounded candidate prefix. If it is unsafe, refill from the scan
/// before pagination instead of dropping hits and leaving holes in the page.
pub(super) fn stale_device_page(
    source: &SourceConfig,
    hits: &[SourceHit],
) -> Option<FallbackReason> {
    (source.kind == SourceKind::Device
        && hits.iter().any(|hit| {
            crate::recall::providers::device::admitted_note_date(&hit.hit.rel_path).is_none()
        }))
    .then(|| FallbackReason::of(&super::IndexState::Stale("device_file_set_changed")))
}

/// Why exact mode had to scan. `code` is the status reason (`INDEX_*` /
/// `short_terms_fallback`); `detail` names the precise cause.
#[derive(Debug, Clone)]
pub struct FallbackReason {
    pub code: &'static str,
    pub detail: Option<String>,
    /// Title-channel hits answered from the narrow `sessions` table when the
    /// query has no trigram-sized body term (the body is then answered by the
    /// legacy scan). The caller merges these into the scan outcome; they are
    /// never a reason to skip the scan.
    pub title_hits: Vec<SourceHit>,
    /// Label sessions the short-term channel examined.
    pub title_sessions_scanned: u64,
    /// Label sessions the short-term channel represented (before page merge).
    pub title_sessions: u64,
    /// More labelled sessions qualified than the page prefix kept.
    pub title_sessions_clipped: bool,
    /// The label scan itself stopped at its safety cap.
    pub title_scan_clipped: bool,
}

impl FallbackReason {
    pub(crate) fn of(state: &super::IndexState) -> FallbackReason {
        FallbackReason {
            code: state.reason().unwrap_or(INDEX_REASON_CORRUPT),
            detail: state.detail().map(str::to_string),
            title_hits: Vec::new(),
            title_sessions_scanned: 0,
            title_sessions: 0,
            title_sessions_clipped: false,
            title_scan_clipped: false,
        }
    }

    fn short_terms() -> FallbackReason {
        FallbackReason {
            code: SHORT_TERMS_FALLBACK,
            detail: None,
            title_hits: Vec::new(),
            title_sessions_scanned: 0,
            title_sessions: 0,
            title_sessions_clipped: false,
            title_scan_clipped: false,
        }
    }
}

/// Run an exact query for `source` on an already-opened index handle.
pub fn search(
    source: &SourceConfig,
    opened: &Result<super::OpenedIndex, super::IndexState>,
    embedding: Option<&crate::recall::semantic::embed::EmbeddingPlan>,
    query: &str,
    filters: &ExactFilters,
    limit: usize,
    offset: usize,
    snippet_bytes: usize,
) -> ExactSearch {
    search_with_coverage(
        source,
        opened,
        super::coverage::QueryCoverage::new(embedding, false),
        query,
        filters,
        limit,
        offset,
        snippet_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_with_coverage(
    source: &SourceConfig,
    opened: &Result<super::OpenedIndex, super::IndexState>,
    coverage: super::coverage::QueryCoverage<'_>,
    query: &str,
    filters: &ExactFilters,
    limit: usize,
    offset: usize,
    snippet_bytes: usize,
) -> ExactSearch {
    let terms = parse_terms(query);
    if terms.is_empty() {
        return ExactSearch::Fallback(FallbackReason::short_terms());
    }
    let opened = match opened {
        Ok(index) if index.state == super::IndexState::Ready => index,
        Ok(index) => return ExactSearch::Fallback(FallbackReason::of(&index.state)),
        Err(state) => return ExactSearch::Fallback(FallbackReason::of(state)),
    };
    let conn = &opened.conn;
    // Archive fallback (stage-2 S5): only a fallback-armed index names `origin`
    // on its hits; every other index answers byte-identically as before.
    let mark_origin = opened.meta.fallback.is_some();
    let Some(expression) = match_expression(&terms) else {
        // Every term is shorter than the trigram minimum: the body must be
        // answered by the existing scan. The session-label store is narrow
        // enough to scan, so a name that exists only in a title still answers
        // here instead of being lost with the body.
        let rep = RepFilters {
            scope: &SessionScope::Unrestricted,
            session_id: filters.session_id.as_deref(),
            since_ms: filters.since_ms,
            until_ms: filters.until_ms,
            roles: filters.roles.as_deref(),
            kinds: filters.kinds.as_deref(),
            session_kinds: filters.session_kinds.as_deref(),
            order: filters.order,
        };
        // Retain only what the page merge can consume: the caller merges these
        // into the scan outcome and cuts the page afterwards (`FIN-F20`).
        let needed = offset.saturating_add(limit).saturating_add(1);
        let title = match session_label_channel_bounded(&conn, &terms, &rep, needed) {
            Ok(title) => title,
            Err(error) => {
                // A broken label table must not turn the whole short query into
                // an empty answer: fall back to the scan and disclose the cause.
                return ExactSearch::Fallback(FallbackReason {
                    code: INDEX_REASON_CORRUPT,
                    detail: Some(format!("title_query_failed: {error}")),
                    title_hits: Vec::new(),
                    title_sessions_scanned: 0,
                    title_sessions: 0,
                    title_sessions_clipped: false,
                    title_scan_clipped: false,
                });
            }
        };
        let title_hits: Vec<SourceHit> = title
            .hits
            .into_iter()
            .map(|hit| hit.row.into_hit(source, &terms, snippet_bytes, mark_origin))
            .collect();
        if !opened.still_current(source) {
            return ExactSearch::Fallback(FallbackReason::of(&super::IndexState::Stale(
                "source_changed",
            )));
        }
        if let Some(reason) = stale_device_page(source, &title_hits) {
            return ExactSearch::Fallback(reason);
        }
        let mut reason = FallbackReason::short_terms();
        reason.title_hits = title_hits;
        reason.title_sessions_scanned = title.matched_sessions;
        reason.title_sessions = title.sessions;
        reason.title_sessions_clipped = title.sessions_clipped;
        reason.title_scan_clipped = title.scan_clipped;
        return ExactSearch::Fallback(reason);
    };
    let short: Vec<String> = terms
        .iter()
        .filter(|term| !term.is_long_enough())
        .map(|term| fold_ascii(&term.text))
        .collect();
    match run_query(
        opened,
        coverage,
        source,
        &expression,
        &terms,
        &short,
        filters,
        limit,
        offset,
        snippet_bytes,
        mark_origin,
    ) {
        Ok(_) if !opened.still_current(source) => ExactSearch::Fallback(FallbackReason::of(
            &super::IndexState::Stale("source_changed"),
        )),
        Ok(outcome) => match stale_device_page(source, &outcome.hits) {
            Some(reason) => ExactSearch::Fallback(reason),
            None => ExactSearch::Hits(Box::new(outcome)),
        },
        Err(error) => {
            // A read failure after opening (corrupt page, missing table, schema
            // drift) must not pretend the index answered.
            ExactSearch::Fallback(FallbackReason {
                code: INDEX_REASON_CORRUPT,
                detail: Some(format!("index_query_failed: {error}")),
                title_hits: Vec::new(),
                title_sessions_scanned: 0,
                title_sessions: 0,
                title_sessions_clipped: false,
                title_scan_clipped: false,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_query(
    opened: &super::OpenedIndex,
    coverage: super::coverage::QueryCoverage<'_>,
    source: &SourceConfig,
    expression: &str,
    terms: &[Term],
    short: &[String],
    filters: &ExactFilters,
    limit: usize,
    offset: usize,
    snippet_bytes: usize,
    mark_origin: bool,
) -> rusqlite::Result<SourceOutcome> {
    let conn = &opened.conn;
    let needed = offset.saturating_add(limit).saturating_add(1);
    let wants_full_window = !short.is_empty() || filters.group_by_session;
    let window = if wants_full_window {
        CANDIDATE_WINDOW
    } else {
        needed.min(CANDIDATE_WINDOW)
    };

    // Placeholders of one query are `?1` (the FTS5 expression) followed by the
    // request filters from `?2`. Both channels hand the same filter arguments to
    // their own statement, so the filter numbering is built once per query.
    let (filter_sql, body_filter_values) = filter_arguments(filters);
    let body_expression = column_expression(&BODY_CHANNELS, expression);
    let body_values: Vec<Box<dyn ToSql>> =
        std::iter::once(Box::new(body_expression) as Box<dyn ToSql>)
            .chain(body_filter_values)
            .collect();
    // Reasoning is indexed but hidden unless the caller names it explicitly,
    // across exact and hybrid lexical channels alike.
    let reasoning_excluded = filters.kinds.is_none();
    let mut where_sql = String::from("units MATCH ?1");
    if reasoning_excluded {
        where_sql.push_str(" AND kind <> 'reasoning'");
    }
    where_sql.push_str(&filter_sql);

    // Equal-timestamp ties are broken by source-derived columns only —
    // session identity, then within-session identity — never by `rowid`
    // (`W1-F4`): an incremental append assigns rowids at the end while a full
    // rebuild traverses sessions in activity order, so a `rowid` tie-break
    // would change page membership between the two. The columns are exactly
    // the stored `doc_key` composition (`source_id` is constant per index),
    // so both builds order ties identically.
    let (order_sql, score_sql) = match filters.order {
        Order::Newest => (
            "ts DESC, session_id DESC, rel_path DESC, locator DESC, kind DESC",
            "NULL",
        ),
        Order::Oldest => (
            "ts ASC, session_id ASC, rel_path ASC, locator ASC, kind ASC",
            "NULL",
        ),
        // The alias `score` keeps the sorter from evaluating `bm25(units)` a
        // second time over every matched row (same plan-check pin as the
        // hybrid window).
        Order::Relevance => (
            "score ASC, ts DESC, session_id DESC, rel_path DESC, locator DESC, kind DESC",
            "bm25(units)",
        ),
    };
    let sql = format!(
        "SELECT {ROW_COLUMNS}, {score_sql} AS score \
         FROM units WHERE {where_sql} ORDER BY {order_sql} LIMIT {window}"
    );

    let mut statement = conn.prepare(&sql)?;
    let params: Vec<&dyn ToSql> = body_values.iter().map(|value| value.as_ref()).collect();
    let rows = statement.query_map(params.as_slice(), |row| {
        Ok((
            Row::from_query_row(row)?,
            row.get::<_, Option<f64>>(ROW_COLUMNS_COUNT)?,
        ))
    })?;

    let mut body_rows: Vec<(Row, Option<f64>)> = Vec::new();
    let mut group_counts: std::collections::BTreeMap<String, u64> = Default::default();
    let mut seen_sessions: std::collections::BTreeSet<String> = Default::default();
    let mut considered = 0u64;
    let mut dropped_short = 0u64;
    let mut window_clipped = false;
    for row in rows {
        let (row, score) = row?;
        considered += 1;
        if !short.is_empty() {
            // The unfiltered case (`short` empty) skips both the fold and the
            // clone: every candidate already matched the trigram expression.
            let folded = fold_ascii(row.unit_text());
            if !short.iter().all(|term| folded.contains(term.as_str())) {
                dropped_short += 1;
                continue;
            }
        }
        if filters.group_by_session {
            *group_counts.entry(row.session_id.clone()).or_insert(0) += 1;
            if !seen_sessions.insert(row.session_id.clone()) {
                continue;
            }
        }
        // Retain at most `needed` winning rows so large candidate windows
        // never hold thousands of full message/tool bodies in memory (`W1-F13`),
        // while still scanning the full window for exact `group_counts` and
        // `window_clipped`.
        if body_rows.len() < needed {
            body_rows.push((row, score));
        } else {
            window_clipped = true;
        }
    }
    let mut body_sessions: std::collections::BTreeSet<String> = body_rows
        .iter()
        .filter_map(|(row, _)| row.locator_for(&source.kind).session_id)
        .collect();
    // The label channel deduplicates against exactly the body rows that can
    // reach this page, not against candidates the page cut discarded.
    seen_sessions = body_sessions.clone();

    // ---- label channel -----------------------------------------------------
    // One representative unit per matching session. Label candidates are merged
    // with the body candidates *before* the page is cut, so a title-only session
    // that is newer/older than the last page row is not lost to a body-only
    // `needed` window.
    let mut title_kept = 0u64;
    let rep = RepFilters {
        scope: &SessionScope::Unrestricted,
        session_id: filters.session_id.as_deref(),
        since_ms: filters.since_ms,
        until_ms: filters.until_ms,
        roles: filters.roles.as_deref(),
        kinds: filters.kinds.as_deref(),
        session_kinds: filters.session_kinds.as_deref(),
        order: filters.order,
    };
    let title = title_channel_bounded(conn, expression, &rep, &short, needed)?;
    let mut title_hits: Vec<TitleHit> = title.hits;
    if filters.order != Order::Relevance {
        // The label channel keeps the request's time order so a page is not a
        // rank heap followed by a time heap. Ties break by the same
        // source-derived columns as the SQL above (`W1-F4`).
        title_hits.sort_by(|left, right| {
            // `a` is the row that must rank first; every tie key mirrors it,
            // so `Newest` orders every column descending and `Oldest` every
            // column ascending.
            let (a, b) = match filters.order {
                Order::Oldest => (&left.row, &right.row),
                _ => (&right.row, &left.row),
            };
            a.ts.cmp(&b.ts)
                .then_with(|| a.session_id.cmp(&b.session_id))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.locator.cmp(&b.locator))
                .then_with(|| a.kind.cmp(&b.kind))
        });
    }
    let mut title_added: Vec<SourceHit> = Vec::new();
    for TitleHit { row, score } in title_hits {
        if body_sessions.contains(&row.session_id) || !seen_sessions.insert(row.session_id.clone())
        {
            continue;
        }
        if filters.group_by_session {
            *group_counts.entry(row.session_id.clone()).or_insert(0) += 1;
        }
        body_sessions.insert(row.session_id.clone());
        let mut hit = row.into_hit(source, terms, snippet_bytes, mark_origin);
        if filters.order == Order::Relevance {
            hit.score = Some(score);
            hit.score_kind = SCORE_KIND_BM25;
        }
        title_added.push(hit);
        title_kept += 1;
    }

    let body_hits: Vec<SourceHit> = body_rows
        .into_iter()
        .map(|(row, score)| {
            let mut hit = row.into_hit(source, terms, snippet_bytes, mark_origin);
            if filters.order == Order::Relevance {
                hit.score = score;
                hit.score_kind = SCORE_KIND_BM25;
            }
            hit
        })
        .collect();
    let mut kept = body_hits;
    kept.extend(title_added);
    if filters.order != Order::Relevance {
        // Ties after `sort_id` (`session_id:kind`) break by the stored
        // source-derived columns, so the page never depends on `rowid`
        // insertion order (`W1-F4`).
        kept.sort_by(|left, right| match filters.order {
            Order::Oldest => left
                .sort_time
                .cmp(&right.sort_time)
                .then_with(|| left.sort_id.cmp(&right.sort_id))
                .then_with(|| hit_source_tie_cmp(left, right)),
            _ => right
                .sort_time
                .cmp(&left.sort_time)
                .then_with(|| left.sort_id.cmp(&right.sort_id))
                .then_with(|| hit_source_tie_cmp(left, right)),
        });
    }
    if kept.len() > needed {
        window_clipped = true;
        kept.truncate(needed);
    }

    if filters.group_by_session {
        for hit in kept.iter_mut() {
            let session_id = hit.hit.locator.session_id.clone().unwrap_or_default();
            let count = group_counts.get(&session_id).copied().unwrap_or(0);
            if let Some(exact) = hit.exact.as_mut() {
                exact.session_hits = Some(count);
            }
        }
    }

    let mut detail = Map::new();
    detail.insert(
        "mode".into(),
        json!(if filters.group_by_session {
            "index_grouped"
        } else {
            "index"
        }),
    );
    detail.insert("order".into(), json!(filters.order.as_str()));
    detail.insert("candidates".into(), json!(considered));
    detail.insert("group_by_session".into(), json!(filters.group_by_session));
    if reasoning_excluded {
        detail.insert("reasoning_excluded".into(), json!(true));
    }
    detail.insert("short_terms".into(), json!(short.len()));
    if dropped_short > 0 {
        detail.insert("dropped_short_terms".into(), json!(dropped_short));
    }
    if window_clipped {
        detail.insert("candidate_window".into(), json!(window));
    }
    if title.matched_sessions > 0 {
        detail.insert(
            "title_sessions_scanned".into(),
            json!(title.matched_sessions),
        );
        detail.insert("title_sessions".into(), json!(title.sessions));
        detail.insert("title_hits".into(), json!(title_kept));
    }
    if title.scan_clipped {
        detail.insert("title_scan_clipped".into(), json!(true));
    }
    if title.sessions_clipped {
        detail.insert("title_sessions_clipped".into(), json!(true));
    }
    // Records dropped at build time because they exceeded the per-record
    // ceiling: the index is not a superset of the lexical scan for those.
    if opened.meta.skipped_oversize > 0 {
        detail.insert(
            "skipped_oversize".into(),
            json!(opened.meta.skipped_oversize),
        );
    }

    let damaged = opened.meta.corrupt_sessions();
    let status_value = if damaged > 0 {
        detail.insert("corrupt_sessions".into(), json!(damaged));
        status::PARTIAL
    } else if kept.is_empty() {
        status::EMPTY
    } else {
        status::OK
    };
    // Coverage/freshness of this index, next to the exact block: a caller that
    // gets zero hits needs to know whether the index is behind the source.
    let mut outer = Map::new();
    outer.insert("exact".into(), Value::Object(detail));
    outer.insert("resolved_mode".into(), json!("exact"));
    let mut warnings = Vec::new();
    if let Some(coverage) = coverage.with_open(source, opened) {
        if let Some(stale) = coverage
            .get("stale_kinds")
            .and_then(Value::as_array)
            .filter(|kinds| !kinds.is_empty())
        {
            let kinds: Vec<String> = stale
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            warnings.push(crate::recall::contract::WarningEntry::index_kind_stale(
                Some(source.source_id.clone()),
                kinds,
            ));
        }
        outer.insert("coverage".into(), coverage);
    }
    Ok(SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code: (damaged > 0).then_some(codes::RECORD_SKIPPED),
        detail: Some(Value::Object(outer)),
        hits: kept,
        warnings,
        error_message: None,
        side_effects: Vec::new(),
        violations: Vec::new(),
    })
}

/// Request filters as one ` AND …` fragment whose placeholders start at `?2`
/// (`?1` is the caller's FTS5 expression in both channels).
fn filter_arguments(filters: &ExactFilters) -> (String, Vec<Box<dyn ToSql>>) {
    let mut values: Vec<Box<dyn ToSql>> = Vec::new();
    let mut sql = String::new();
    if let Some(since) = filters.since_ms {
        let slot = values.len() + 2;
        values.push(Box::new(since));
        sql.push_str(&format!(" AND ts >= ?{slot}"));
    }
    if let Some(until) = filters.until_ms {
        let slot = values.len() + 2;
        values.push(Box::new(until));
        sql.push_str(&format!(" AND ts < ?{slot}"));
    }
    if let Some(session_id) = &filters.session_id {
        let slot = values.len() + 2;
        values.push(Box::new(session_id.clone()));
        sql.push_str(&format!(" AND session_id = ?{slot}"));
    }
    for (column, list) in [
        ("role", &filters.roles),
        ("kind", &filters.kinds),
        ("session_kind", &filters.session_kinds),
    ] {
        let Some(list) = list else { continue };
        if list.is_empty() {
            continue;
        }
        let mut placeholders = Vec::new();
        for item in list {
            let slot = values.len() + 2;
            values.push(Box::new(item.clone()));
            placeholders.push(format!("?{slot}"));
        }
        sql.push_str(&format!(" AND {column} IN ({})", placeholders.join(", ")));
    }
    (sql, values)
}

/// Source-derived comparison of two hits at equal `(sort_time, sort_id)`:
/// `rel_path` and the stored locator — the columns that compose `doc_key` —
/// never `rowid` (`W1-F4`).
fn hit_source_tie_cmp(left: &SourceHit, right: &SourceHit) -> std::cmp::Ordering {
    left.hit.rel_path.cmp(&right.hit.rel_path).then_with(|| {
        left.hit
            .locator
            .compact_json()
            .cmp(&right.hit.locator.compact_json())
    })
}

/// One label-channel hit: the unit that represents a session whose label
/// matched, plus that label's bm25 score.
pub(crate) struct TitleHit {
    pub(crate) row: Row,
    pub(crate) score: f64,
}

pub(crate) struct TitleChannel {
    pub(crate) hits: Vec<TitleHit>,
    /// Label rows read: one per candidate session, by construction.
    pub(crate) matched_sessions: u64,
    /// Sessions the channel found a representative for — every qualifying
    /// session, even when the retained `hits` were bounded (`FIN-F20`).
    pub(crate) sessions: u64,
    /// Reserved for a future scan cap; the current channel scans every label
    /// row and bounds only the result list.
    pub(crate) scan_clipped: bool,
    /// More sessions qualified than the retention bound kept (`FIN-F20`):
    /// the page merge only needs the best `offset + limit + 1` rows, so the
    /// bounded set still answers the same page.
    pub(crate) sessions_clipped: bool,
}

/// Automatic pointers may use live rows only. Bind the source-specific id
/// list as one JSON parameter so its size cannot exhaust SQL placeholders.
/// The list filters candidates before ranking. FTS5's document-frequency
/// statistics remain those of the shared index.
pub(crate) enum SessionScope {
    Unrestricted,
    Live,
    Approved(String),
}

impl SessionScope {
    pub(super) fn append_sql(
        &self,
        sql: &mut String,
        values: &mut Vec<Box<dyn ToSql>>,
        prefix: &str,
    ) {
        if matches!(self, Self::Unrestricted) {
            return;
        }
        sql.push_str(&format!(
            " AND {prefix}session_id NOT IN (SELECT session_id FROM archive_sessions)"
        ));
        if let Self::Approved(ids) = self {
            values.push(Box::new(ids.clone()));
            sql.push_str(&format!(
                " AND {prefix}session_id IN (SELECT value FROM json_each(?{}))",
                values.len()
            ));
        }
    }
}

/// The request filters that decide which unit represents a session.
///
/// A label hit points at a *session*, so every request filter has to be applied
/// when choosing the representative unit: `since`/`until` bound its timestamp,
/// `roles`/`kinds`/`session_kinds` the unit it comes from, and `order` which end
/// of the session is shown.
pub(crate) struct RepFilters<'a> {
    pub(crate) scope: &'a SessionScope,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) since_ms: Option<i64>,
    pub(crate) until_ms: Option<i64>,
    pub(crate) roles: Option<&'a [String]>,
    pub(crate) kinds: Option<&'a [String]>,
    pub(crate) session_kinds: Option<&'a [String]>,
    pub(crate) order: Order,
}

/// The canonical ascending key of one row for deterministic ordering and
/// bounded retention (`W1-F4` / `FIN-F20`): `ts`, then session identity, then
/// the stored `doc_key` composition (`rel_path`, `locator`, `kind`) — never
/// `rowid`, whose values depend on whether the index was appended to or
/// rebuilt.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CanonicalRowKey {
    ts: i64,
    session_id: String,
    rel_path: String,
    locator: String,
    kind: String,
}

impl CanonicalRowKey {
    fn of(row: &Row) -> CanonicalRowKey {
        CanonicalRowKey {
            ts: row.ts,
            session_id: row.session_id.clone(),
            rel_path: row.rel_path.clone(),
            locator: row.locator.clone().unwrap_or_default(),
            kind: row.kind.clone(),
        }
    }
}

/// Source-derived tie-break used by every hybrid ordering: newer `ts` first,
/// then session identity, then the stored `doc_key` composition — never
/// `rowid` (`W1-F4`).
pub(crate) fn source_tie_cmp(left: &Row, right: &Row) -> std::cmp::Ordering {
    right
        .ts
        .cmp(&left.ts)
        .then_with(|| left.session_id.cmp(&right.session_id))
        .then_with(|| left.rel_path.cmp(&right.rel_path))
        .then_with(|| left.locator.cmp(&right.locator))
        .then_with(|| left.kind.cmp(&right.kind))
}

/// bm25 scores in a total order (`f64` itself has none).
#[derive(Debug, Clone, PartialEq)]
struct RankScore(f64);
impl Eq for RankScore {}
impl Ord for RankScore {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}
impl PartialOrd for RankScore {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Retention ordering of one label row. **Greater is worse**, so the
/// collector's plain max-heap always evicts the worst retained row
/// (`FIN-F20` / `NEW-01`).
///
/// - `Oldest`: smaller `(ts, session_id, rel_path, locator, kind)` ranks better.
/// - `Newest`: larger `ts` ranks better; on equal `ts`, smaller `(session_id,
///   rel_path, locator, kind)` ranks better — matching the final merge
///   comparator (`right.sort_time.cmp(&left.sort_time).then(left.sort_id.cmp(&right.sort_id))`).
/// - `Relevance`: smaller (more negative) bm25 ranks better; ties break by
///   `Newest` order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct NewestRowKey {
    ts: std::cmp::Reverse<i64>,
    session_id: String,
    rel_path: String,
    locator: String,
    kind: String,
}

impl NewestRowKey {
    fn of(row: &Row) -> NewestRowKey {
        NewestRowKey {
            ts: std::cmp::Reverse(row.ts),
            session_id: row.session_id.clone(),
            rel_path: row.rel_path.clone(),
            locator: row.locator.clone().unwrap_or_default(),
            kind: row.kind.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RetentionKey {
    /// `Oldest`: smaller canonical keys rank better.
    Ascending(CanonicalRowKey),
    /// `Newest`: larger `ts` ranks better, equal `ts` breaks by ascending source key.
    Descending(NewestRowKey),
    /// Relevance: higher bm25 is worse; equal scores break in `Newest` order.
    Rank(RankScore, NewestRowKey),
}

fn retention_key(order: Order, score: f64, row: &Row) -> RetentionKey {
    match order {
        Order::Oldest => RetentionKey::Ascending(CanonicalRowKey::of(row)),
        Order::Newest => RetentionKey::Descending(NewestRowKey::of(row)),
        Order::Relevance => RetentionKey::Rank(RankScore(score), NewestRowKey::of(row)),
    }
}

/// One retained label hit. Only the key ranks: two hits with equal keys are
/// interchangeable for page membership, and the extraction below sorts them
/// deterministically.
struct RetainedTitle {
    key: RetentionKey,
    hit: TitleHit,
}

impl PartialEq for RetainedTitle {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for RetainedTitle {}
impl PartialOrd for RetainedTitle {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RetainedTitle {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

/// Bounded retention of label-channel hits (`FIN-F20`): at most `capacity`
/// of the best rows are kept — the current worst is evicted when the
/// capacity is exceeded — while every qualifying session is still counted.
/// The page merge only ever needs the best `offset + limit + 1` rows of a
/// channel, so the retained set yields the same page as an unbounded
/// collection (the body channel keeps the same bound, `W1-F13`).
struct TitleRetention {
    capacity: usize,
    heap: std::collections::BinaryHeap<RetainedTitle>,
    clipped: bool,
}

impl TitleRetention {
    fn new(capacity: usize) -> TitleRetention {
        TitleRetention {
            capacity: capacity.max(1),
            heap: std::collections::BinaryHeap::new(),
            clipped: false,
        }
    }

    fn offer(&mut self, key: RetentionKey, hit: TitleHit) {
        let payload = RetainedTitle { key, hit };
        if self.heap.len() < self.capacity {
            self.heap.push(payload);
            return;
        }
        // Full: the newcomer survives only when it is strictly better than
        // the current worst (the root; greater key = worse).
        let better = self
            .heap
            .peek()
            .is_some_and(|worst| worst.key > payload.key);
        if better {
            if let Some(mut worst) = self.heap.peek_mut() {
                *worst = payload;
            }
        }
        self.clipped = true;
    }

    /// The retained hits, best first (ascending key), plus whether any row
    /// was evicted.
    fn into_hits(self) -> (Vec<TitleHit>, bool) {
        let mut retained: Vec<RetainedTitle> = self.heap.into_vec();
        retained.sort_by(|left, right| left.key.cmp(&right.key));
        let clipped = self.clipped;
        (retained.into_iter().map(|item| item.hit).collect(), clipped)
    }
}

/// Sessions whose label matches the query, one representative unit each.
pub(crate) fn title_channel(
    conn: &Connection,
    expression: &str,
    rep: &RepFilters<'_>,
    short: &[String],
) -> rusqlite::Result<TitleChannel> {
    title_channel_bounded(conn, expression, rep, short, usize::MAX)
}

/// [`title_channel`] retaining at most `capacity` of the best rows while
/// still counting every qualifying session (`FIN-F20`).
pub(crate) fn title_channel_bounded(
    conn: &Connection,
    expression: &str,
    rep: &RepFilters<'_>,
    short: &[String],
    capacity: usize,
) -> rusqlite::Result<TitleChannel> {
    let mut sql = format!(
        "SELECT session_id, title, {TITLE_TABLE_BM25} AS score FROM {TITLE_TABLE} \
         WHERE {TITLE_TABLE} MATCH ?1"
    );
    let mut values: Vec<Box<dyn ToSql>> = vec![Box::new(expression.to_string())];
    if let Some(session_id) = rep.session_id {
        values.push(Box::new(session_id.to_string()));
        sql.push_str(&format!(" AND session_id = ?{}", values.len()));
    }
    rep.scope.append_sql(&mut sql, &mut values, "");
    // The FTS rank fast path sorts before SQLite evaluates non-FTS filters.
    // Scoped queries use the same bounded Rust retention order directly.
    if matches!(rep.scope, SessionScope::Unrestricted) {
        sql.push_str(" ORDER BY rank");
    }
    let mut retention = TitleRetention::new(capacity);
    let mut matched_sessions = 0u64;
    let mut qualified = 0u64;
    {
        let mut statement = conn.prepare(&sql)?;
        let params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut rows = statement.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            matched_sessions += 1;
            let session_id: String = row.get(0)?;
            let label: Option<String> = row.get(1)?;
            let score: f64 = row.get(2)?;
            if !short.is_empty() {
                // A short term cannot enter `MATCH`; it is verified on the same
                // label the channel speaks about.
                let folded = fold_ascii(label.as_deref().unwrap_or_default());
                if !short.iter().all(|term| folded.contains(term.as_str())) {
                    continue;
                }
            }
            let Some(row) = representative_unit(conn, &session_id, rep)? else {
                // A label match whose whole session fails the request filters
                // consumes no result slot: the page limit is applied after this
                // filter, not to the raw FTS row stream.
                continue;
            };
            qualified += 1;
            retention.offer(
                retention_key(rep.order, score, &row),
                TitleHit { row, score },
            );
        }
    }
    let (hits, clipped) = retention.into_hits();
    Ok(TitleChannel {
        hits,
        matched_sessions,
        sessions: qualified,
        scan_clipped: false,
        sessions_clipped: clipped,
    })
}

/// Title hits from the narrow `sessions` table.
///
/// The path is used when every query term is shorter than the trigram minimum:
/// the label index cannot answer such a query, but the one-row-per-session
/// label table can be scanned cheaply. The hit is still a real unit of the
/// session (its representative), so the returned ref reads back like any other
/// hit.
pub(crate) fn session_label_channel(
    conn: &Connection,
    terms: &[Term],
    rep: &RepFilters<'_>,
) -> rusqlite::Result<TitleChannel> {
    session_label_channel_bounded(conn, terms, rep, usize::MAX)
}

/// [`session_label_channel`] retaining at most `capacity` of the best rows
/// while still counting every qualifying session (`FIN-F20`).
pub(crate) fn session_label_channel_bounded(
    conn: &Connection,
    terms: &[Term],
    rep: &RepFilters<'_>,
    capacity: usize,
) -> rusqlite::Result<TitleChannel> {
    let needles: Vec<String> = terms.iter().map(|term| fold_ascii(&term.text)).collect();
    let mut sql = String::from(
        "SELECT session_id, title FROM sessions \
         WHERE title IS NOT NULL AND title <> ''",
    );
    let mut values: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(session_id) = rep.session_id {
        values.push(Box::new(session_id.to_string()));
        sql.push_str(&format!(" AND session_id = ?{}", values.len()));
    }
    if let Some(list) = rep.session_kinds {
        if !list.is_empty() {
            let mut placeholders = Vec::new();
            for item in list {
                values.push(Box::new(item.clone()));
                placeholders.push(format!("?{}", values.len()));
            }
            sql.push_str(&format!(
                " AND session_kind IN ({})",
                placeholders.join(", ")
            ));
        }
    }
    rep.scope.append_sql(&mut sql, &mut values, "");
    let mut retention = TitleRetention::new(capacity);
    let mut scanned = 0u64;
    let mut qualified = 0u64;
    {
        let mut statement = conn.prepare(&sql)?;
        let params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut rows = statement.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            let session_id: String = row.get(0)?;
            let label: String = row.get(1)?;
            let folded = fold_ascii(&label);
            if !needles
                .iter()
                .all(|needle| folded.contains(needle.as_str()))
            {
                continue;
            }
            scanned += 1;
            let Some(unit) = representative_unit(conn, &session_id, rep)? else {
                continue;
            };
            qualified += 1;
            retention.offer(
                retention_key(rep.order, 0.0, &unit),
                TitleHit {
                    row: unit,
                    score: 0.0,
                },
            );
        }
    }
    let (hits, clipped) = retention.into_hits();
    Ok(TitleChannel {
        hits,
        matched_sessions: scanned,
        sessions: qualified,
        scan_clipped: false,
        sessions_clipped: clipped,
    })
}

/// One readable unit of `session_id` that satisfies the request filters.
///
/// `doc_keys` is the narrow table: it can order by time without reading any
/// FTS5 body. The loaded row carries `role`/`session_kind`, which `doc_keys`
/// does not, so those two filters are checked after loading. A session whose
/// units all fail the filters contributes no hit.
fn representative_unit(
    conn: &Connection,
    session_id: &str,
    filters: &RepFilters<'_>,
) -> rusqlite::Result<Option<Row>> {
    let mut sql = String::from("SELECT rowid FROM doc_keys WHERE session_id = ?1");
    let mut values: Vec<Box<dyn ToSql>> = vec![Box::new(session_id.to_string())];
    if let Some(since) = filters.since_ms {
        values.push(Box::new(since));
        sql.push_str(&format!(" AND ts >= ?{}", values.len()));
    }
    if let Some(until) = filters.until_ms {
        values.push(Box::new(until));
        sql.push_str(&format!(" AND ts < ?{}", values.len()));
    }
    if filters.kinds.is_none() {
        sql.push_str(" AND kind <> 'reasoning'");
    }
    if let Some(list) = filters.kinds {
        if !list.is_empty() {
            let mut placeholders = Vec::new();
            for item in list {
                values.push(Box::new(item.clone()));
                placeholders.push(format!("?{}", values.len()));
            }
            sql.push_str(&format!(" AND kind IN ({})", placeholders.join(", ")));
        }
    }
    // Equal-timestamp ties break by `doc_key` — a source-derived column,
    // identical whichever order the rows were inserted in (`W1-F4`).
    let order = match filters.order {
        Order::Oldest => "ts ASC, doc_key ASC",
        _ => "ts DESC, doc_key ASC",
    };
    // `doc_keys` carries no `role`/`session_kind` column in schema v5. When the
    // request does not filter on either, the first row the SQL already orders
    // is the representative unless that `doc_keys` entry is orphaned (missing
    // from `units`), in which case we fall through to the paged scan within the
    // same read snapshot (`W1-F12`).
    let mut offset = 0i64;
    if filters.roles.is_none() && filters.session_kinds.is_none() {
        use rusqlite::OptionalExtension as _;
        let page_sql = format!("{sql} ORDER BY {order} LIMIT 1");
        let params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut statement = conn.prepare(&page_sql)?;
        let rowid: Option<i64> = statement
            .query_row(params.as_slice(), |row| row.get(0))
            .optional()?;
        let Some(rowid) = rowid else {
            return Ok(None);
        };
        if let Some(unit) = Row::load_by_rowids(conn, &[rowid])?.into_iter().next() {
            return Ok(Some(unit));
        }
        // Orphaned first `doc_keys` entry: continue with the paged scan.
        offset = 1;
    }
    // The role/session-kind check is applied to loaded rows, so a fixed
    // `LIMIT 64` before that check would silently lose a matching unit at
    // position 65. Page through `doc_keys` until one row satisfies every filter
    // or the session is exhausted.
    loop {
        let page_sql = format!(
            "{sql} ORDER BY {order} LIMIT 64 OFFSET ?{}",
            values.len() + 1
        );
        let offset_value = offset;
        let mut params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
        params.push(&offset_value);
        let mut statement = conn.prepare(&page_sql)?;
        let rows = statement.query_map(params.as_slice(), |row| row.get::<_, i64>(0))?;
        let rowids: Vec<i64> = rows.collect::<rusqlite::Result<Vec<i64>>>()?;
        if rowids.is_empty() {
            return Ok(None);
        }
        let loaded = Row::load_by_rowids(conn, &rowids)?;
        let mut by_rowid: std::collections::BTreeMap<i64, Row> =
            loaded.into_iter().map(|row| (row.rowid, row)).collect();
        for rowid in &rowids {
            let Some(unit) = by_rowid.remove(rowid) else {
                continue;
            };
            if let Some(roles) = filters.roles {
                if !roles.is_empty() && !roles.iter().any(|role| role == &unit.role) {
                    continue;
                }
            }
            if let Some(kinds) = filters.session_kinds {
                if !kinds.is_empty() && !kinds.iter().any(|kind| kind == &unit.session_kind) {
                    continue;
                }
            }
            return Ok(Some(unit));
        }
        if rowids.len() < 64 {
            return Ok(None);
        }
        offset += rowids.len() as i64;
    }
}

/// The schema generation a ref of this source must carry.
pub fn schema_gen_for(source: &SourceConfig) -> &'static str {
    match source.kind {
        SourceKind::Opencode => crate::recall::contract::SCHEMA_SQLITE_V2,
        SourceKind::Codex => crate::recall::contract::SCHEMA_CODEX_ROLLOUT_V1,
        SourceKind::ClaudeCode => crate::recall::contract::SCHEMA_CLAUDE_JSONL_V1,
        SourceKind::Workbuddy => crate::recall::contract::SCHEMA_WORKBUDDY_JSONL_V1,
        SourceKind::Dsh => crate::recall::contract::SCHEMA_DSH_JSONL,
        SourceKind::Hermes => crate::recall::contract::SCHEMA_HERMES_SQLITE_V1,
        SourceKind::Device => crate::recall::contract::SCHEMA_MD_V1,
        SourceKind::Docs => crate::recall::contract::SCHEMA_DOCS_MD_V1,
        SourceKind::Memfiles => crate::recall::contract::SCHEMA_MEMFILES_MD_V1,
        SourceKind::HostInstr => crate::recall::contract::SCHEMA_HOST_INSTR_MD_V1,
        SourceKind::Kb | SourceKind::Archive => crate::recall::contract::SCHEMA_MD_V1,
    }
}

/// Escape a query term for an FTS5 literal (exposed for tests).
pub fn quote(term: &str) -> String {
    fts_phrase(term)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(
            "CREATE TABLE doc_keys (rowid INTEGER PRIMARY KEY, session_id TEXT, ts INTEGER, kind TEXT, doc_key TEXT NOT NULL DEFAULT '');
             CREATE TABLE units (
                text TEXT, tool_input TEXT, tool_output TEXT, session_id TEXT, ts INTEGER,
                role TEXT, kind TEXT, session_kind TEXT, title TEXT, rel_path TEXT,
                message_id TEXT, record_index INTEGER, pointer TEXT, locator TEXT,
                range_len INTEGER, range_lines INTEGER, range_sha256 TEXT, row_sha256 TEXT,
                origin TEXT);",
        )
        .expect("schema");
        for rowid in 1..=70i64 {
            conn.execute(
                "INSERT INTO doc_keys (rowid, session_id, ts, kind) VALUES (?1, 's', ?2, 'text')",
                rusqlite::params![rowid, 1_000 + rowid],
            )
            .expect("doc key");
        }
        for (rowid, role) in [(70i64, "user"), (5i64, "assistant")] {
            conn.execute(
                "INSERT INTO units (rowid, text, tool_input, tool_output, session_id, ts, role,
                    kind, session_kind, title, rel_path, message_id, record_index, pointer,
                    locator, range_len, range_lines, range_sha256, row_sha256, origin)
                 VALUES (?1, 'body', '', '', 's', ?2, ?3, 'text', 'interactive', 'title',
                    'a.jsonl', 'm', 0, '/', NULL, 4, 0, 'x', NULL, 'live')",
                rusqlite::params![rowid, 1_000 + rowid, role],
            )
            .expect("unit");
        }
        conn
    }

    fn filters<'a>(
        roles: Option<&'a [String]>,
        session_kinds: Option<&'a [String]>,
    ) -> RepFilters<'a> {
        RepFilters {
            scope: &SessionScope::Unrestricted,
            session_id: Some("s"),
            since_ms: None,
            until_ms: None,
            roles,
            kinds: None,
            session_kinds,
            order: Order::Newest,
        }
    }

    #[test]
    fn unfiltered_representative_limit_one_matches_the_paged_role_scan() {
        let conn = fixture();
        // No role/session-kind filter: the newest row is the representative.
        let newest = representative_unit(&conn, "s", &filters(None, None))
            .expect("query")
            .expect("row");
        assert_eq!(newest.rowid, 70);

        // A role filter still pages past the first 64 doc_keys to find the
        // assistant unit at row 5 (the old exact behavior).
        let assistant = vec!["assistant".to_string()];
        let filtered = representative_unit(&conn, "s", &filters(Some(&assistant), None))
            .expect("query")
            .expect("row");
        assert_eq!(filtered.rowid, 5);

        // An empty role filter is a no-op and keeps the top row.
        let empty: Vec<String> = Vec::new();
        let with_empty = representative_unit(&conn, "s", &filters(Some(&empty), None))
            .expect("query")
            .expect("row");
        assert_eq!(with_empty.rowid, 70);
    }
}
