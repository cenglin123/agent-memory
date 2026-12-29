//! L5b: hybrid retrieval over one live source.
//!
//! Two branches answer the same query and are fused with reciprocal-rank
//! fusion (`k = 60`):
//!
//! * **lexical** — FTS5 `bm25` over the three body channels. Query terms of at
//!   least [`super::TRIGRAM_MIN_CHARS`] characters are OR-ed, so a natural
//!   question does not require every word to occur in one unit; shorter terms
//!   cannot use the trigram index and do not enter `MATCH`. A second, collapsed
//!   pass over the title channel adds one candidate per session whose label
//!   matches; those candidates rank after every body candidate.
//! * **semantic** — cosine between the query vector and the conversation units
//!   of [`super::vectors`]. Filters (source, `session_id`, `since`/`until`,
//!   `roles`, `kinds`, `session_kinds`) are applied in SQL before a candidate is
//!   produced, so a filtered-out session can never surface as a semantic hit.
//!
//! When the semantic branch is available the archive-relevance-v4 acceptance
//! gate is applied unchanged: a candidate survives on a strong cosine, on
//! sufficient lexical coverage, or on same-turn double support. Without the
//! semantic branch the gate is skipped and the lexical branch answers alone
//! (`detail.hybrid.semantic = "degraded"`).

use super::query::{source_tie_cmp, FallbackReason, SessionScope, TitleHit};
use super::row::{Row, ROW_COLUMNS};
use super::vectors::{Similarity, VectorCache};
use super::{parse_terms, IndexState, Order, Term};
use crate::recall::config::{SourceConfig, SourceKind};
use crate::recall::contract::{
    codes, status, INDEX_REASON_CORRUPT, RANK_BASIS_RRF, SCORE_KIND_RRF, UNIT_KIND_TEXT,
};
use crate::recall::providers::{SourceHit, SourceOutcome};
use crate::recall::semantic::embed::{SemanticQuery, SemanticState};
use crate::recall::semantic::index::{rrf_score, RRF_K};
use crate::recall::semantic::relevance::{
    ARCHIVE_RELEVANCE_VERSION, LEXICAL_ACCEPT_COVERAGE, LEXICAL_ACCEPT_DISTINCT,
    SEMANTIC_ACCEPT_SIMILARITY, SEMANTIC_MAX_CANDIDATES, SEMANTIC_SUPPORT_SIMILARITY,
    SEMANTIC_SUPPORT_UNITS, SEMANTIC_TURN_MAX_SIMILARITY,
};
use crate::recall::text::fold_ascii;
use rusqlite::{Connection, ToSql};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// Candidates kept per branch before fusion. RRF only needs the head of each
/// list; the window bounds both the `MATCH` set and the session dedupe.
pub const HYBRID_BRANCH_WINDOW: usize = 200;

/// Request filters. Every one is applied before a candidate is produced.
#[derive(Debug, Clone, Default)]
pub struct HybridFilters<'a> {
    pub session_id: Option<&'a str>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub roles: Option<&'a [String]>,
    pub kinds: Option<&'a [String]>,
    pub session_kinds: Option<&'a [String]>,
}

pub enum HybridSearch {
    Hits(Box<SourceOutcome>),
    /// The index cannot answer at all; the caller runs the legacy scan and
    /// reports this reason.
    Fallback(FallbackReason),
}

fn placeholder(values: &[Box<dyn ToSql>]) -> String {
    format!("?{}", values.len())
}

/// `AND`-joined filters over a table whose column prefix is `prefix`.
fn filter_sql(
    values: &mut Vec<Box<dyn ToSql>>,
    filters: &HybridFilters<'_>,
    prefix: &str,
    with_kind: bool,
) -> String {
    let mut sql = String::new();
    if let Some(since) = filters.since_ms {
        values.push(Box::new(since));
        sql.push_str(&format!(" AND {prefix}ts >= {}", placeholder(values)));
    }
    if let Some(until) = filters.until_ms {
        values.push(Box::new(until));
        sql.push_str(&format!(" AND {prefix}ts < {}", placeholder(values)));
    }
    if let Some(session_id) = filters.session_id {
        values.push(Box::new(session_id.to_string()));
        sql.push_str(&format!(
            " AND {prefix}session_id = {}",
            placeholder(values)
        ));
    }
    let mut lists: Vec<(&str, Option<&[String]>)> = vec![
        ("role", filters.roles),
        ("session_kind", filters.session_kinds),
    ];
    if with_kind {
        lists.push(("kind", filters.kinds));
    }
    for (column, list) in lists {
        let Some(list) = list else { continue };
        if list.is_empty() {
            continue;
        }
        let mut placeholders = Vec::new();
        for item in list {
            values.push(Box::new(item.clone()));
            placeholders.push(placeholder(values));
        }
        sql.push_str(&format!(
            " AND {prefix}{column} IN ({})",
            placeholders.join(", ")
        ));
    }
    sql
}

fn list_contains(list: Option<&[String]>, value: &str) -> bool {
    list.map(|items| items.iter().any(|item| item == value))
        .unwrap_or(false)
}

/// Maximum number of `MATCH` parts one query may carry. A long CJK question
/// produces one part per trigram; the cap keeps the expression and the `OR`
/// cost bounded.
pub const MAX_LEXICAL_PARTS: usize = 48;

/// Character-level CJK test: Han (all planes), kana, Hangul. Punctuation and
/// everything else is non-CJK, so it separates runs instead of joining them.
pub fn is_cjk(character: char) -> bool {
    // CJK punctuation (U+3000..=U+303F) is deliberately excluded: it separates
    // runs instead of extending them.
    matches!(character as u32,
        0x3400..=0x4DBF      // CJK unified ideographs extension A
        | 0x4E00..=0x9FFF    // CJK unified ideographs
        | 0xF900..=0xFAFF    // CJK compatibility ideographs
        | 0x3040..=0x309F    // hiragana
        | 0x30A0..=0x30FF    // katakana
        | 0x31F0..=0x31FF    // katakana phonetic extensions
        | 0xFF66..=0xFF9D    // halfwidth katakana
        | 0x1100..=0x11FF    // hangul jamo
        | 0x3130..=0x318F    // hangul compatibility jamo
        | 0xA960..=0xA97F    // hangul jamo extended-A
        | 0xAC00..=0xD7AF    // hangul syllables
        | 0x20000..=0x2FA1F) // CJK unified ideographs extensions B..
}

/// The lexical parts of one query, in first-appearance order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LexicalParts {
    pub parts: Vec<String>,
    /// Parts dropped by [`MAX_LEXICAL_PARTS`].
    pub truncated: usize,
}

/// Split query terms into `MATCH` parts.
///
/// A quoted phrase keeps its literal text (quotes mean "this exact string"). An
/// unquoted term is split into CJK and non-CJK runs: a CJK run of three or more
/// characters becomes its overlapping 3-character windows (trigram is what the
/// index stores, and a whole Chinese sentence never appears contiguously), while
/// a non-CJK run keeps the previous rule (one phrase, at least three chars).
pub fn lexical_parts(terms: &[Term]) -> LexicalParts {
    let mut parts: Vec<String> = Vec::new();
    let mut push = |part: String, parts: &mut Vec<String>| {
        if !parts.iter().any(|existing| existing == &part) {
            parts.push(part);
        }
    };
    for term in terms {
        if term.phrase {
            if term.is_long_enough() {
                push(term.text.clone(), &mut parts);
            }
            continue;
        }
        let mut run = String::new();
        let mut run_is_cjk = false;
        for character in term.text.chars() {
            let cjk = is_cjk(character);
            if !run.is_empty() && cjk != run_is_cjk {
                push_run(&run, run_is_cjk, &mut parts, &mut push);
                run.clear();
            }
            run_is_cjk = cjk;
            run.push(character);
        }
        if !run.is_empty() {
            push_run(&run, run_is_cjk, &mut parts, &mut push);
        }
    }
    let truncated = parts.len().saturating_sub(MAX_LEXICAL_PARTS);
    parts.truncate(MAX_LEXICAL_PARTS);
    LexicalParts { parts, truncated }
}

fn push_run(
    run: &str,
    is_cjk: bool,
    parts: &mut Vec<String>,
    push: &mut impl FnMut(String, &mut Vec<String>),
) {
    let characters: Vec<char> = run.chars().collect();
    if is_cjk {
        if characters.len() < 3 {
            return;
        }
        for window in characters.windows(3) {
            push(window.iter().collect(), parts);
        }
    } else if characters.len() >= 3 {
        push(run.to_string(), parts);
    }
}

/// The `OR`-ed `MATCH` expression used by the lexical branch.
fn or_expression(parts: &[String]) -> Option<String> {
    if parts.is_empty() {
        return None;
    }
    let quoted: Vec<String> = parts.iter().map(|part| super::fts_phrase(part)).collect();
    Some(quoted.join(" OR "))
}

/// The deterministic lexical window statement (`W1-F4`), exposed verbatim so
/// the plan pin (`bm25` evaluated exactly once) and the release latency
/// measurement (`W1-F30`) compile the same string the production branch runs.
pub fn lexical_window_sql(filter: &str) -> String {
    format!(
        "SELECT {ROW_COLUMNS}, bm25(units) AS score FROM units WHERE units MATCH ?1{filter} \
         ORDER BY score ASC, ts DESC, session_id ASC, rel_path ASC, locator ASC, kind ASC \
         LIMIT {HYBRID_BRANCH_WINDOW}"
    )
}

fn lexical_branch(
    conn: &Connection,
    parts: &[String],
    filters: &HybridFilters<'_>,
    scope: &SessionScope,
) -> rusqlite::Result<Vec<Row>> {
    let Some(expression) = or_expression(parts) else {
        return Ok(Vec::new());
    };
    let body_expression = expression.clone();
    let mut values: Vec<Box<dyn ToSql>> = vec![Box::new(body_expression)];
    let mut filter = filter_sql(&mut values, filters, "", true);
    scope.append_sql(&mut filter, &mut values, "");
    // Deterministic window *membership* wins over the FTS5 rank fast path:
    // `ORDER BY rank` alone decides which `HYBRID_BRANCH_WINDOW` rows come back,
    // and for equal bm25 scores FTS5 falls back to `rowid` — which an incremental
    // append assigns at the end while a full rebuild traverses sessions in
    // activity order, so the same corpus could select a different window
    // (`W1-F4`).
    //
    // This order and the exact channel's `Order::Relevance` order in `query.rs`
    // (`bm25(units) ASC, ts DESC, session_id DESC, rel_path DESC, locator DESC,
    // kind DESC`) are *both* deterministic total orders over the same
    // source-derived columns, but they are not the same order: the exact channel
    // sorts the trailing four columns `DESC`, this branch sorts them `ASC`.
    // "Unifying" the two would silently change the hybrid page order, so the two
    // directions stay deliberately separate.
    //
    // The cost is one sort over the matched rows, which `ORDER BY rank` answered
    // from the FTS5 accumulator instead. Restricting the match to the body
    // channels keeps title rows out of this window entirely, so a repeated
    // session label can never crowd body hits out of it.
    //
    // The totality rests on `(rel_path, locator, kind)` being unique per row:
    // `doc_keys.doc_key` is `TEXT PRIMARY KEY` and `source_id` is constant per
    // index. Nothing enforces that on the FTS5 `units` table itself, so a future
    // writer that inserted a `units` row without a matching `doc_keys` row would
    // reintroduce full ties — SQLite's sorter would then pick the boundary rows
    // in its own internal order and Rust's stable sort would not repair it.
    // `score` aliases `bm25(units)` in the SELECT list; ordering by the alias
    // instead of re-spelling `bm25(units)` keeps the sorter from evaluating
    // the function a second time over every matched row (the plan check in
    // `tests/recall_hybrid.rs` pins this).
    let sql = lexical_window_sql(&filter);
    let mut statement = conn.prepare(&sql)?;
    let params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
    let rows = statement.query_map(params.as_slice(), |row| {
        Ok((Row::from_query_row(row)?, row.get::<_, f64>(20)?))
    })?;
    let mut scored: Vec<(Row, f64)> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    scored.sort_by(|left, right| {
        left.1
            .partial_cmp(&right.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| source_tie_cmp(&left.0, &right.0))
    });
    Ok(scored.into_iter().map(|(row, _)| row).collect())
}

/// The label channel of a hybrid query: one candidate per session whose label
/// matches, ordered by the label table's own bm25.
fn title_branch(
    conn: &Connection,
    parts: &[String],
    terms: &[Term],
    filters: &HybridFilters<'_>,
    scope: &SessionScope,
) -> rusqlite::Result<Option<super::query::TitleChannel>> {
    let rep = super::query::RepFilters {
        scope,
        session_id: filters.session_id,
        since_ms: filters.since_ms,
        until_ms: filters.until_ms,
        roles: filters.roles,
        kinds: filters.kinds,
        session_kinds: filters.session_kinds,
        // The representative unit is the session's newest one; fusion decides
        // the page order, not this choice.
        order: Order::Relevance,
    };
    if parts.is_empty() {
        // Every term is shorter than the trigram minimum: the label FTS table
        // cannot answer, but the narrow per-session table can. Bound retention
        // to `HYBRID_BRANCH_WINDOW` (`FIN-F20`).
        return super::query::session_label_channel_bounded(
            conn,
            terms,
            &rep,
            HYBRID_BRANCH_WINDOW,
        )
        .map(Some);
    }
    let Some(expression) = or_expression(parts) else {
        return Ok(None);
    };
    let short: Vec<String> = terms
        .iter()
        .filter(|term| !term.is_long_enough())
        .map(|term| crate::recall::text::fold_ascii(&term.text))
        .collect();
    super::query::title_channel_bounded(conn, &expression, &rep, &short, HYBRID_BRANCH_WINDOW)
        .map(Some)
}

struct SemanticCandidate {
    rowid: i64,
    doc_key: String,
    session_id: String,
    message_id: Option<String>,
    similarity: f64,
}

type SemanticWindow = (
    Vec<SemanticCandidate>,
    u64,
    bool,
    BTreeMap<(String, String), Vec<f64>>,
);

/// Ranked conversation units, filtered before scoring.
fn semantic_branch(
    opened: &super::OpenedIndex,
    cache: &VectorCache,
    query: &[f32],
    query_norm: f32,
    filters: &HybridFilters<'_>,
    scope: &SessionScope,
) -> rusqlite::Result<SemanticWindow> {
    if filters
        .kinds
        .map(|kinds| !list_contains(Some(kinds), UNIT_KIND_TEXT))
        .unwrap_or(false)
    {
        // Nothing outside the text channel is embedded.
        return Ok((Vec::new(), 0, false, BTreeMap::new()));
    }
    let conn = &opened.conn;
    let mut values: Vec<Box<dyn ToSql>> = Vec::new();
    let mut filter = filter_sql(&mut values, filters, "c.", false);
    scope.append_sql(&mut filter, &mut values, "c.");
    // A user scope or a request filter must still run the restricted SQL
    // before scoring. Never apply the allow-list after the branch window.
    if matches!(scope, SessionScope::Unrestricted) && filter.is_empty() {
        if let Some((best, stale, eligible)) =
            super::vectors::top(opened, cache, query, query_norm, SEMANTIC_MAX_CANDIDATES)?
        {
            let mut head = Vec::with_capacity(best.len());
            let mut fetch = conn.prepare(
                "SELECT doc_key,text_sha256,session_id,message_id FROM conversation_units WHERE rowid=?1")?;
            for (rowid, order, similarity) in best {
                let (doc_key, text_sha256, session_id, message_id) =
                    fetch.query_row([rowid], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get(2)?,
                            row.get(3)?,
                        ))
                    })?;
                if !cache.matches_unit(&doc_key, &text_sha256, order) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                head.push(SemanticCandidate {
                    rowid,
                    doc_key,
                    session_id,
                    message_id,
                    similarity,
                });
            }
            return Ok(turn_scores(head, stale, eligible));
        }
    }
    let sql = format!(
        "SELECT c.rowid, c.doc_key, c.text_sha256, c.session_id, c.message_id \
         FROM conversation_units c WHERE 1 = 1{filter}"
    );
    let mut statement = conn.prepare(&sql)?;
    let params: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
    let rows = statement.query_map(params.as_slice(), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;

    let mut candidates: Vec<SemanticCandidate> = Vec::new();
    let mut stale = 0u64;
    let mut eligible = false;
    for row in rows {
        eligible = true;
        let (rowid, doc_key, text_sha256, session_id, message_id) = row?;
        let similarity = match cache.similarity(&doc_key, &text_sha256, query, query_norm) {
            Similarity::Value(value) => value,
            Similarity::Stale => {
                stale += 1;
                continue;
            }
            Similarity::Missing => continue,
        };
        candidates.push(SemanticCandidate {
            rowid,
            doc_key,
            session_id,
            message_id,
            similarity,
        });
    }
    candidates.sort_by(|left, right| {
        right
            .similarity
            .partial_cmp(&left.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.doc_key.cmp(&right.doc_key))
    });
    candidates.truncate(SEMANTIC_MAX_CANDIDATES);
    Ok(turn_scores(candidates, stale, eligible))
}

fn turn_scores(candidates: Vec<SemanticCandidate>, stale: u64, eligible: bool) -> SemanticWindow {
    let mut turn_sims: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    for candidate in &candidates {
        turn_sims
            .entry((
                candidate.session_id.clone(),
                candidate.message_id.clone().unwrap_or_default(),
            ))
            .or_default()
            .push(candidate.similarity);
    }
    (candidates, stale, eligible, turn_sims)
}

fn lexical_accepts(distinct_terms: usize, query_terms: usize) -> bool {
    if query_terms == 0 {
        return false;
    }
    if query_terms == 1 {
        return distinct_terms >= 1;
    }
    distinct_terms >= LEXICAL_ACCEPT_DISTINCT
        && (distinct_terms as f64 / query_terms as f64) >= LEXICAL_ACCEPT_COVERAGE
}

/// How many of the query's lexical parts occur in one unit. The parts are the
/// same ones handed to `MATCH` (CJK trigrams included), so the coverage gate and
/// the lexical branch speak about the same query.
fn distinct_terms(text: &str, folded_parts: &[String]) -> usize {
    let folded = fold_ascii(text);
    folded_parts
        .iter()
        .filter(|part| folded.contains(part.as_str()))
        .count()
}

struct Candidate {
    row: Row,
    lexical_rank: Option<usize>,
    semantic_rank: Option<usize>,
    similarity: f64,
    /// The candidate came from the title channel: its lexical evidence is the
    /// session label, not the unit body.
    from_title: bool,
}

impl Candidate {
    fn score(&self) -> f64 {
        rrf_score(self.lexical_rank, self.semantic_rank)
    }

    fn channels(&self) -> Vec<&'static str> {
        let mut channels = Vec::new();
        if self.lexical_rank.is_some() {
            channels.push(crate::recall::contract::HYBRID_CHANNEL_LEXICAL);
        }
        if self.semantic_rank.is_some() {
            channels.push(crate::recall::contract::HYBRID_CHANNEL_SEMANTIC);
        }
        channels
    }
}

/// Run one hybrid query against one source on an already-opened index handle.
#[allow(clippy::too_many_arguments)]
pub fn search(
    source: &SourceConfig,
    opened: &Result<super::OpenedIndex, IndexState>,
    query: &str,
    filters: &HybridFilters<'_>,
    limit: usize,
    offset: usize,
    snippet_bytes: usize,
    semantic_query: &SemanticQuery,
) -> HybridSearch {
    search_with_coverage(
        source,
        opened,
        query,
        filters,
        limit,
        offset,
        snippet_bytes,
        semantic_query,
        super::coverage::QueryCoverage::new(semantic_query.plan(), false),
        &SessionScope::Unrestricted,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_with_coverage(
    source: &SourceConfig,
    opened: &Result<super::OpenedIndex, IndexState>,
    query: &str,
    filters: &HybridFilters<'_>,
    limit: usize,
    offset: usize,
    snippet_bytes: usize,
    semantic_query: &SemanticQuery,
    coverage: super::coverage::QueryCoverage<'_>,
    scope: &SessionScope,
) -> HybridSearch {
    let terms = parse_terms(query);
    let lexical = lexical_parts(&terms);
    // A docs chunk has no semantic branch and the trigram index needs three
    // characters: a two-character CJK query would otherwise return "nothing
    // found" with no reason. Fall back to the scan, which matches substrings.
    if matches!(
        source.kind,
        SourceKind::Docs | SourceKind::Memfiles | SourceKind::HostInstr
    ) && lexical.parts.is_empty()
    {
        return HybridSearch::Fallback(FallbackReason {
            code: crate::recall::contract::SHORT_TERMS_FALLBACK,
            detail: None,
            title_hits: Vec::new(),
            title_sessions_scanned: 0,
            title_sessions: 0,
            title_sessions_clipped: false,
            title_scan_clipped: false,
        });
    }
    let opened = match opened {
        Ok(index) if index.state == IndexState::Ready => index,
        Ok(index) => return HybridSearch::Fallback(FallbackReason::of(&index.state)),
        Err(state) => return HybridSearch::Fallback(FallbackReason::of(state)),
    };
    let conn = &opened.conn;
    let meta = Some(opened.meta.clone());

    let lexical_rows = match lexical_branch(conn, &lexical.parts, filters, scope) {
        Ok(rows) => rows,
        Err(error) => {
            return HybridSearch::Fallback(FallbackReason {
                code: INDEX_REASON_CORRUPT,
                detail: Some(format!("index_query_failed: {error}")),
                title_hits: Vec::new(),
                title_sessions_scanned: 0,
                title_sessions: 0,
                title_sessions_clipped: false,
                title_scan_clipped: false,
            })
        }
    };
    let lexical_count = lexical_rows.len();
    let title = match title_branch(conn, &lexical.parts, &terms, filters, scope) {
        Ok(channel) => channel,
        Err(error) => {
            return HybridSearch::Fallback(FallbackReason {
                code: INDEX_REASON_CORRUPT,
                detail: Some(format!("index_query_failed: {error}")),
                title_hits: Vec::new(),
                title_sessions_scanned: 0,
                title_sessions: 0,
                title_sessions_clipped: false,
                title_scan_clipped: false,
            })
        }
    };

    // ---- semantic branch ---------------------------------------------------
    let plan = semantic_query.plan();
    let mut semantic_reason: Option<String> = None;
    let mut semantic_rows: Vec<SemanticCandidate> = Vec::new();
    let mut turn_sims: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    let mut stale_vectors = 0u64;
    let mut semantic_available = false;
    match plan {
        None => semantic_reason = Some("embedding_not_configured".to_string()),
        Some(plan) => {
            let cache_root = Some(opened.cache_root.clone());
            if let Some(cache_root) = cache_root {
                let path = super::vectors_path(&cache_root, &source.source_id);
                let stamp_path = super::vectors_stamp_path(&cache_root, &source.source_id);
                // A previous generation can still be on disk while a refresh
                // is incomplete. Never advertise it as current coverage.
                let available = match super::vectors::incomplete(&cache_root, &source.source_id) {
                    Some(reason) => Err(reason),
                    None => crate::mcp_runtime::load_vectors(&path, &stamp_path, plan),
                };
                match available {
                    Err(reason) => semantic_reason = Some(reason.to_string()),
                    Ok(cache) => match semantic_query.state() {
                        SemanticState::NotConfigured => {
                            semantic_reason = Some("embedding_not_configured".to_string())
                        }
                        SemanticState::Unavailable(reason) => {
                            semantic_reason = Some(reason.clone())
                        }
                        SemanticState::Ready { vector, norm } => {
                            match semantic_branch(opened, &cache, vector, *norm, filters, scope) {
                                Ok((rows, stale, true, _)) if rows.is_empty() => {
                                    // An unusable cache must not gate out lexical candidates.
                                    stale_vectors = stale;
                                    semantic_reason = Some("vectors_missing".to_string());
                                }
                                Ok((rows, stale, _, turns)) => {
                                    semantic_rows = rows;
                                    turn_sims = turns;
                                    stale_vectors = stale;
                                    semantic_available = true;
                                }
                                Err(error) => {
                                    semantic_reason = Some(format!("index_query_failed: {error}"))
                                }
                            }
                        }
                    },
                }
            }
        }
    }
    let semantic_count = semantic_rows.len();

    // ---- fuse --------------------------------------------------------------
    let mut candidates: BTreeMap<i64, Candidate> = BTreeMap::new();
    let mut lexical_sessions: std::collections::BTreeSet<String> = Default::default();
    let mut lexical_rank = 0usize;
    for row in lexical_rows.into_iter() {
        let rowid = row.rowid;
        lexical_sessions.insert(row.session_id.clone());
        candidates.insert(
            rowid,
            Candidate {
                row,
                lexical_rank: Some(lexical_rank),
                semantic_rank: None,
                similarity: 0.0,
                from_title: false,
            },
        );
        lexical_rank += 1;
    }
    // Title candidates join the lexical branch *after* every body candidate:
    // their ranks are larger, so their reciprocal-rank contribution is smaller,
    // and a session the body branch already found is not repeated.
    let mut title_sessions = 0u64;
    let mut title_sessions_scanned = 0u64;
    let mut title_sessions_clipped = false;
    let mut title_scan_clipped = false;
    if let Some(channel) = title {
        title_sessions_scanned = channel.matched_sessions;
        title_sessions_clipped = channel.sessions_clipped;
        title_scan_clipped = channel.scan_clipped;
        for TitleHit { row, score: _ } in channel.hits {
            if lexical_sessions.contains(&row.session_id) || candidates.contains_key(&row.rowid) {
                continue;
            }
            let rowid = row.rowid;
            lexical_sessions.insert(row.session_id.clone());
            candidates.insert(
                rowid,
                Candidate {
                    row,
                    lexical_rank: Some(lexical_rank),
                    semantic_rank: None,
                    similarity: 0.0,
                    from_title: true,
                },
            );
            lexical_rank += 1;
            title_sessions += 1;
        }
    }
    let mut similarity_by_rowid: BTreeMap<i64, f64> = BTreeMap::new();
    let mut ranks: BTreeMap<i64, usize> = BTreeMap::new();
    let mut missing: Vec<i64> = Vec::new();
    for (rank, candidate) in semantic_rows.into_iter().enumerate() {
        similarity_by_rowid.insert(candidate.rowid, candidate.similarity);
        match candidates.get_mut(&candidate.rowid) {
            Some(existing) => {
                existing.semantic_rank = Some(rank);
                existing.similarity = candidate.similarity;
            }
            None => {
                ranks.insert(candidate.rowid, rank);
                missing.push(candidate.rowid);
            }
        }
    }
    if !missing.is_empty() {
        match Row::load_by_rowids(conn, &missing) {
            Ok(rows) => {
                for row in rows {
                    let rowid = row.rowid;
                    candidates.insert(
                        rowid,
                        Candidate {
                            similarity: similarity_by_rowid.get(&rowid).copied().unwrap_or(0.0),
                            row,
                            lexical_rank: None,
                            semantic_rank: ranks.get(&rowid).copied(),
                            from_title: false,
                        },
                    );
                }
            }
            Err(error) => {
                semantic_available = false;
                semantic_reason = Some(format!("index_query_failed: {error}"));
            }
        }
    }

    let before_gate = candidates.len();
    if semantic_available {
        let query_terms = lexical.parts.len();
        // Fold the query parts once; the gate used to re-fold every part for
        // every candidate.
        let folded_parts: Vec<String> = lexical.parts.iter().map(|part| fold_ascii(part)).collect();
        candidates.retain(|_rowid, candidate| {
            let turn = (
                candidate.row.session_id.clone(),
                candidate.row.message_id.clone().unwrap_or_default(),
            );
            let turn_values = turn_sims.get(&turn).cloned().unwrap_or_default();
            let turn_max = turn_values.iter().copied().fold(f64::MIN, f64::max);
            let support = turn_values
                .iter()
                .filter(|similarity| **similarity >= SEMANTIC_SUPPORT_SIMILARITY)
                .count();
            let rule_a = candidate.similarity >= SEMANTIC_ACCEPT_SIMILARITY
                || turn_max >= SEMANTIC_ACCEPT_SIMILARITY;
            // Acceptance speaks about the channel that produced the candidate: a
            // title candidate is accepted on its label's coverage, a body
            // candidate on its body's.
            let evidence: &str = if candidate.from_title {
                &candidate.row.title
            } else {
                candidate.row.unit_text()
            };
            let rule_b = (candidate.from_title && lexical.parts.is_empty())
                || lexical_accepts(distinct_terms(evidence, &folded_parts), query_terms);
            let rule_c =
                support >= SEMANTIC_SUPPORT_UNITS && turn_max >= SEMANTIC_TURN_MAX_SIMILARITY;
            rule_a || rule_b || rule_c
        });
    }
    let gated_out = before_gate.saturating_sub(candidates.len());

    let mut ordered: Vec<Candidate> = candidates.into_values().collect();
    let by_fusion = |left: &Candidate, right: &Candidate| {
        right
            .score()
            .partial_cmp(&left.score())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| source_tie_cmp(&left.row, &right.row))
    };
    ordered.sort_by(by_fusion);

    // One hit per session: the best fused candidate represents its session and
    // carries how many candidates that session contributed.
    let mut session_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut kept: Vec<Candidate> = Vec::new();
    if matches!(
        source.kind,
        SourceKind::Docs | SourceKind::Memfiles | SourceKind::HostInstr
    ) {
        // One docs/memfiles file holds many chunks; collapsing by "session"
        // would make every chunk but the best unreachable.
        kept = ordered;
    } else {
        let mut positions: BTreeMap<String, usize> = BTreeMap::new();
        let needle = fold_ascii(query.trim());
        for candidate in ordered {
            let session_id = candidate.row.session_id.clone();
            *session_counts.entry(session_id.clone()).or_insert(0) += 1;
            if let Some(&pos) = positions.get(&session_id) {
                // A literal receipt tied with a semantic-only turn would be
                // inaccessible after folding. Resolve only that session tie;
                // keep fusion scores, thresholds and cross-session ordering.
                let current = &kept[pos];
                if current.lexical_rank.is_none()
                    && candidate.lexical_rank.is_some()
                    && !candidate.from_title
                    && candidate.score() == current.score()
                    && !needle.is_empty()
                    && fold_ascii(candidate.row.unit_text()).contains(&needle)
                {
                    kept[pos] = candidate;
                }
            } else {
                positions.insert(session_id, kept.len());
                kept.push(candidate);
            }
        }
        kept.sort_by(by_fusion);
    }
    let session_total = kept.len();
    // Pagination is applied once, in the final cross-source merge. A source
    // must return its prefix up to `offset + limit` (+1 for the next-page
    // check), never skip its own `offset` a second time.
    let needed = offset.saturating_add(limit).saturating_add(1);
    let page: Vec<Candidate> = kept.into_iter().take(needed).collect();
    let hits: Vec<SourceHit> = page
        .into_iter()
        .map(|candidate| {
            let score = candidate.score();
            let channels = candidate.channels();
            let session_id = candidate.row.session_id.clone();
            let mut hit = candidate.row.into_hit(
                source,
                &terms,
                snippet_bytes,
                meta.as_ref()
                    .map(|meta| meta.fallback.is_some())
                    .unwrap_or(false),
            );
            hit.score = Some(score);
            hit.score_kind = SCORE_KIND_RRF;
            hit.rank_basis = RANK_BASIS_RRF;
            if let Some(exact) = hit.exact.as_mut() {
                exact.session_hits = Some(session_counts.get(&session_id).copied().unwrap_or(0));
                exact.channels = Some(channels);
            }
            hit
        })
        .collect();

    if let Some(reason) = super::query::stale_device_page(source, &hits) {
        return HybridSearch::Fallback(reason);
    }
    let mut detail = Map::new();
    detail.insert("mode".into(), json!("hybrid"));
    detail.insert(
        "semantic".into(),
        json!(if semantic_available {
            "available"
        } else {
            "degraded"
        }),
    );
    if let Some(reason) = semantic_reason {
        detail.insert("reason".into(), Value::String(reason));
    }
    detail.insert("thresholdsVersion".into(), json!(ARCHIVE_RELEVANCE_VERSION));
    detail.insert("fusion".into(), json!("rrf"));
    detail.insert("rrf_k".into(), json!(RRF_K as u64));
    detail.insert("lexical_candidates".into(), json!(lexical_count));
    if title_sessions_scanned > 0 || title_sessions > 0 {
        detail.insert(
            "title_sessions_scanned".into(),
            json!(title_sessions_scanned),
        );
        detail.insert("title_sessions".into(), json!(title_sessions));
    }
    if title_sessions > 0 {
        detail.insert("title_candidates".into(), json!(title_sessions));
    }
    if title_sessions_clipped {
        detail.insert("title_sessions_clipped".into(), json!(true));
    }
    if title_scan_clipped {
        detail.insert("title_scan_clipped".into(), json!(true));
    }
    if lexical.truncated > 0 {
        detail.insert("lexical_terms_truncated".into(), json!(lexical.truncated));
    }
    detail.insert("semantic_candidates".into(), json!(semantic_count));
    detail.insert("gated_out".into(), json!(gated_out));
    detail.insert("sessions".into(), json!(session_total));
    if stale_vectors > 0 {
        detail.insert("stale_vectors".into(), json!(stale_vectors));
    }
    if let Some(meta) = meta.as_ref() {
        if meta.skipped_oversize > 0 {
            detail.insert("skipped_oversize".into(), json!(meta.skipped_oversize));
        }
    }

    let damaged = opened.meta.corrupt_sessions();
    let status_value = if damaged > 0 {
        detail.insert("corrupt_sessions".into(), json!(damaged));
        status::PARTIAL
    } else if hits.is_empty() {
        status::EMPTY
    } else {
        status::OK
    };
    // Coverage/freshness of this index, next to the hybrid block.
    let mut outer = Map::new();
    outer.insert("hybrid".into(), Value::Object(detail));
    outer.insert("resolved_mode".into(), json!("hybrid"));
    // Automatic pointers do not need source-wide counts or live file probes.
    if matches!(scope, SessionScope::Unrestricted) {
        if let Some(coverage) = coverage.with_open(source, opened) {
            outer.insert("coverage".into(), coverage);
        }
    }
    if !opened.still_current(source) {
        return HybridSearch::Fallback(FallbackReason::of(&IndexState::Stale("source_changed")));
    }
    HybridSearch::Hits(Box::new(SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code: (damaged > 0).then_some(codes::RECORD_SKIPPED),
        detail: Some(Value::Object(outer)),
        hits,
        warnings: Vec::new(),
        error_message: None,
        side_effects: Vec::new(),
        violations: Vec::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recall::fulltext::parse_terms;

    #[test]
    fn data_version_distinguishes_interleaved_commits_from_rollbacks() {
        use crate::recall::fulltext::data_version;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("CREATE TABLE t(value); INSERT INTO t VALUES (1)")
            .unwrap();
        let reader =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let generation = data_version(&reader).unwrap();
        writer
            .execute_batch("BEGIN; UPDATE t SET value=2; ROLLBACK;")
            .unwrap();
        assert_eq!(data_version(&reader), Some(generation));
        writer.execute_batch("UPDATE t SET value=3;").unwrap();
        assert_ne!(data_version(&reader).unwrap(), generation);
    }

    fn parts(query: &str) -> Vec<String> {
        lexical_parts(&parse_terms(query)).parts
    }

    #[test]
    fn cjk_classification_covers_han_kana_and_hangul() {
        assert!(is_cjk('缓'));
        assert!(is_cjk('あ'));
        assert!(is_cjk('キ'));
        assert!(is_cjk('한'));
        assert!(!is_cjk('，'));
        assert!(!is_cjk('。'));
        assert!(!is_cjk(' '));
        assert!(!is_cjk('a'));
        assert!(!is_cjk('-'));
    }

    #[test]
    fn a_chinese_phrase_becomes_overlapping_trigrams() {
        assert_eq!(parts("缓存失效"), vec!["缓存失", "存失效"]);
        // Terms are split independently: a 2-character neighbour contributes
        // nothing and does not join the previous run.
        assert_eq!(parts("缓存失效 排查"), vec!["缓存失", "存失效"]);
    }

    #[test]
    fn cjk_runs_shorter_than_three_characters_do_not_enter_match() {
        assert!(parts("缓存").is_empty());
        assert!(parts("失效").is_empty());
        assert!(parts("缓存 失效").is_empty());
        // ...but they do not swallow a longer neighbour either.
        assert_eq!(
            parts("缓存 第二阶段的结论"),
            vec!["第二阶", "二阶段", "阶段的", "段的结", "的结论"]
        );
    }

    #[test]
    fn mixed_scripts_keep_ascii_runs_and_split_the_cjk_part() {
        let value = parts("agent-memory 的索引为什么变慢");
        assert_eq!(value[0], "agent-memory");
        assert!(value.contains(&"的索引".to_string()));
        assert!(value.contains(&"索引为".to_string()));
        assert!(value.contains(&"么变慢".to_string()));
        // ASCII-only terms keep the old rule: one phrase, at least 3 chars.
        assert_eq!(parts("PrependPath=1 py3 ab"), vec!["PrependPath=1", "py3"]);
    }

    #[test]
    fn kana_and_hangul_are_split_like_han() {
        assert_eq!(parts("キャッシュ"), vec!["キャッ", "ャッシ", "ッシュ"]);
        assert!(parts("カー").is_empty());
        assert_eq!(parts("캐시가느려"), vec!["캐시가", "시가느", "가느려"]);
    }

    #[test]
    fn quotes_keep_the_literal_phrase() {
        assert_eq!(parts("\"缓存 失效\""), vec!["缓存 失效"]);
        assert!(parts("\"缓存\"").is_empty());
    }

    #[test]
    fn duplicate_parts_are_dropped_and_the_cap_reports_truncation() {
        let repeated = parts("缓存失效缓存失效");
        assert_eq!(repeated, vec!["缓存失", "存失效", "失效缓", "效缓存"]);
        assert!(lexical_parts(&parse_terms("缓存失效缓存失效")).truncated == 0);

        let long: String = (0u32..60)
            .map(|index| char::from_u32(0x4E00 + index).unwrap())
            .collect();
        let split = lexical_parts(&parse_terms(&long));
        assert_eq!(split.parts.len(), MAX_LEXICAL_PARTS);
        assert_eq!(split.truncated, 58 - MAX_LEXICAL_PARTS);
    }
}
