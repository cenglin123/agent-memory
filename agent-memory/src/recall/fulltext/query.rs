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
//! source's labelled sessions (one row per session; the result page is cut only
//! after both channels are merged).

use super::row::{Row, ROW_COLUMNS};

/// Column ordinal just past [`ROW_COLUMNS`] — where a trailing computed score
/// column lands (`bm25(units, …) AS score`).
const ROW_COLUMNS_COUNT: usize = 20;
use super::{
    column_expression, fts_phrase, match_expression, open_for_query, parse_terms, IndexMeta, Order,
    Term, BODY_CHANNELS, CANDIDATE_WINDOW, TITLE_TABLE, TITLE_TABLE_BM25,
};
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{
    status, INDEX_REASON_CORRUPT, SCORE_KIND_BM25, SHORT_TERMS_FALLBACK, UNIT_KIND_TOOL_INPUT,
    UNIT_KIND_TOOL_OUTPUT,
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
    fn of(state: &super::IndexState) -> FallbackReason {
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

/// Run an exact query for `source`.
pub fn search(
    config: &RecallConfig,
    source: &SourceConfig,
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
    let (conn, _path, state) = open_for_query(config, source);
    if state != super::IndexState::Ready {
        return ExactSearch::Fallback(FallbackReason::of(&state));
    }
    // Archive fallback (stage-2 S5): only a fallback-armed index names `origin`
    // on its hits; every other index answers byte-identically as before.
    let mark_origin = IndexMeta::load(&conn)
        .ok()
        .flatten()
        .map(|meta| meta.fallback.is_some())
        .unwrap_or(false);
    let Some(expression) = match_expression(&terms) else {
        // Every term is shorter than the trigram minimum: the body must be
        // answered by the existing scan. The session-label store is narrow
        // enough to scan, so a name that exists only in a title still answers
        // here instead of being lost with the body.
        let rep = RepFilters {
            session_id: filters.session_id.as_deref(),
            since_ms: filters.since_ms,
            until_ms: filters.until_ms,
            roles: filters.roles.as_deref(),
            kinds: filters.kinds.as_deref(),
            session_kinds: filters.session_kinds.as_deref(),
            order: filters.order,
        };
        let title = match session_label_channel(&conn, &terms, &rep) {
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
        config,
        &conn,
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
        Ok(outcome) => ExactSearch::Hits(Box::new(outcome)),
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
    config: &RecallConfig,
    conn: &Connection,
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
    let body_values: Vec<Box<dyn ToSql>> = std::iter::once(Box::new(body_expression) as Box<dyn ToSql>)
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

    let (order_sql, score_sql) = match filters.order {
        Order::Newest => ("ts DESC, rowid ASC", "NULL"),
        Order::Oldest => ("ts ASC, rowid ASC", "NULL"),
        Order::Relevance => ("bm25(units) ASC, ts DESC, rowid ASC", "bm25(units)"),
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

    let mut body_hits: Vec<SourceHit> = Vec::new();
    let mut group_counts: std::collections::BTreeMap<String, u64> = Default::default();
    let mut seen_sessions: std::collections::BTreeSet<String> = Default::default();
    let mut considered = 0u64;
    let mut dropped_short = 0u64;
    let mut window_clipped = false;
    for row in rows {
        let (row, score) = row?;
        considered += 1;
        let unit_text = match row.kind.as_str() {
            UNIT_KIND_TOOL_INPUT => row.tool_input.clone(),
            UNIT_KIND_TOOL_OUTPUT => row.tool_output.clone(),
            _ => row.text.clone(),
        };
        let folded = fold_ascii(&unit_text);
        if !short.iter().all(|term| folded.contains(term.as_str())) {
            dropped_short += 1;
            continue;
        }
        if filters.group_by_session {
            *group_counts.entry(row.session_id.clone()).or_insert(0) += 1;
            if !seen_sessions.insert(row.session_id.clone()) {
                continue;
            }
        }
        let mut hit = row.into_hit(source, terms, snippet_bytes, mark_origin);
        if filters.order == Order::Relevance {
            hit.score = score;
            hit.score_kind = SCORE_KIND_BM25;
        }
        body_hits.push(hit);
    }
    // Only the first `needed` body rows can reach this page. The label channel
    // still has to see the page-sized body set so it can deduplicate against it.
    if body_hits.len() > needed {
        window_clipped = true;
    }
    body_hits.truncate(needed);
    let mut body_sessions: std::collections::BTreeSet<String> = body_hits
        .iter()
        .filter_map(|hit| hit.hit.locator.session_id.clone())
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
        session_id: filters.session_id.as_deref(),
        since_ms: filters.since_ms,
        until_ms: filters.until_ms,
        roles: filters.roles.as_deref(),
        kinds: filters.kinds.as_deref(),
        session_kinds: filters.session_kinds.as_deref(),
        order: filters.order,
    };
    let title = title_channel(conn, expression, &rep, &short)?;
    let mut title_hits: Vec<TitleHit> = title.hits;
    if filters.order != Order::Relevance {
        // The label channel keeps the request's time order so a page is not a
        // rank heap followed by a time heap.
        title_hits.sort_by(|left, right| match filters.order {
            Order::Oldest => left
                .row
                .ts
                .cmp(&right.row.ts)
                .then_with(|| left.row.rowid.cmp(&right.row.rowid)),
            _ => right
                .row
                .ts
                .cmp(&left.row.ts)
                .then_with(|| left.row.rowid.cmp(&right.row.rowid)),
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

    let mut kept = body_hits;
    kept.extend(title_added);
    if filters.order != Order::Relevance {
        kept.sort_by(|left, right| match filters.order {
            Order::Oldest => left
                .sort_time
                .cmp(&right.sort_time)
                .then_with(|| left.sort_id.cmp(&right.sort_id)),
            _ => right
                .sort_time
                .cmp(&left.sort_time)
                .then_with(|| left.sort_id.cmp(&right.sort_id)),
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
        detail.insert("title_sessions_scanned".into(), json!(title.matched_sessions));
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
    if let Ok(Some(meta)) = IndexMeta::load(conn) {
        if meta.skipped_oversize > 0 {
            detail.insert("skipped_oversize".into(), json!(meta.skipped_oversize));
        }
    }

    let status_value = if kept.is_empty() {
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
    if let Some(coverage) = super::coverage::source_coverage(config, source) {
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
        code: None,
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
    /// Sessions the channel returned a representative for.
    pub(crate) sessions: u64,
    /// Reserved for a future scan cap; the current channel scans every label
    /// row and bounds only the result list (`TITLE_SESSION_LIMIT`).
    pub(crate) scan_clipped: bool,
    /// Reserved for a future cap; the current channel returns every qualified
    /// session and lets the page merge decide the cut.
    pub(crate) sessions_clipped: bool,
}

/// The request filters that decide which unit represents a session.
///
/// A label hit points at a *session*, so every request filter has to be applied
/// when choosing the representative unit: `since`/`until` bound its timestamp,
/// `roles`/`kinds`/`session_kinds` the unit it comes from, and `order` which end
/// of the session is shown.
pub(crate) struct RepFilters<'a> {
    pub(crate) session_id: Option<&'a str>,
    pub(crate) since_ms: Option<i64>,
    pub(crate) until_ms: Option<i64>,
    pub(crate) roles: Option<&'a [String]>,
    pub(crate) kinds: Option<&'a [String]>,
    pub(crate) session_kinds: Option<&'a [String]>,
    pub(crate) order: Order,
}

/// Sessions whose label matches the query, one representative unit each.
///
/// The label table already holds exactly one row per session, so the channel is
/// deduplicated by construction: a session with hundreds of units contributes
/// one row here, and the representative unit is chosen from `doc_keys` (the
/// narrow table) rather than from the label row, so the returned ref reads back
/// like any other hit.
pub(crate) fn title_channel(
    conn: &Connection,
    expression: &str,
    rep: &RepFilters<'_>,
    short: &[String],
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
    sql.push_str(" ORDER BY rank");
    let mut hits: Vec<TitleHit> = Vec::new();
    let mut matched_sessions = 0u64;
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
            hits.push(TitleHit { row, score });
        }
    }
    let sessions = hits.len() as u64;
    Ok(TitleChannel {
        hits,
        matched_sessions,
        sessions,
        scan_clipped: false,
        sessions_clipped: false,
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
            sql.push_str(&format!(" AND session_kind IN ({})", placeholders.join(", ")));
        }
    }
    let mut hits = Vec::new();
    let mut scanned = 0u64;
    {
        let mut statement = conn.prepare(&sql)?;
        let params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut rows = statement.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            let session_id: String = row.get(0)?;
            let label: String = row.get(1)?;
            let folded = fold_ascii(&label);
            if !needles.iter().all(|needle| folded.contains(needle.as_str())) {
                continue;
            }
            scanned += 1;
            let Some(unit) = representative_unit(conn, &session_id, rep)? else {
                continue;
            };
            hits.push(TitleHit { row: unit, score: 0.0 });
        }
    }
    let sessions = hits.len() as u64;
    Ok(TitleChannel {
        hits,
        matched_sessions: scanned,
        sessions,
        scan_clipped: false,
        sessions_clipped: false,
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
    let order = match filters.order {
        Order::Oldest => "ts ASC, rowid ASC",
        _ => "ts DESC, rowid ASC",
    };
    // The role/session-kind check is applied to loaded rows, so a fixed
    // `LIMIT 64` before that check would silently lose a matching unit at
    // position 65. Page through `doc_keys` until one row satisfies every filter
    // or the session is exhausted.
    let mut offset = 0i64;
    loop {
        let page_sql = format!(
            "{sql} ORDER BY {order} LIMIT 64 OFFSET ?{}",
            values.len() + 1
        );
        let offset_value = offset;
        let mut params: Vec<&dyn ToSql> =
            values.iter().map(|value| value.as_ref()).collect();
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
