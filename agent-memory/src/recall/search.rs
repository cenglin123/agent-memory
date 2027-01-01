//! `memory_search`: request validation, source dispatch, merge, pagination,
//! status/error/warning assembly and exit-code derivation.

use crate::recall::budget::Budget;
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{
    codes, is_error_status, is_incomplete, search_exit_code, status, status_priority, ErrorEntry,
    RecallError, SideEffect, SourceStatus, WarningEntry, CONTRACT_VERSION,
    RESOLVED_MODE_KB_LEXICAL, SEARCH_MODE_AUTO, SEARCH_MODE_EXACT, SEARCH_MODE_HYBRID,
    SEARCH_MODE_LEGACY, SEARCH_REQUEST_KEY_GROUP_BY_SESSION, SEARCH_REQUEST_KEY_KINDS,
    SEARCH_REQUEST_KEY_MODE, SEARCH_REQUEST_KEY_ORDER, SEARCH_REQUEST_KEY_RELATED_HOPS,
    SEARCH_REQUEST_KEY_ROLES, SEARCH_REQUEST_KEY_SESSION_KINDS, SEARCH_REQUEST_KEY_SINCE,
    SEARCH_REQUEST_KEY_UNTIL, SHORT_TERMS_FALLBACK,
};
use crate::recall::fulltext::coverage::QueryCoverage;
use crate::recall::fulltext::hybrid::HybridFilters;
use crate::recall::fulltext::query::SessionScope;
use crate::recall::fulltext::{self, query::ExactFilters, Order};
use crate::recall::host_instr;
use crate::recall::memfiles;
use crate::recall::providers::{
    archive, claude_code, codex, device, docs, dsh, hermes, kb, opencode, workbuddy,
    DomainSelection, SourceHit, SourceOutcome,
};
use crate::recall::refs::{hit_id, HitRef};
use crate::recall::snapshot::StrictSnapshot;
use crate::recall::text::tokenize;
use serde::Serialize;
use serde_json::{Map, Value};
use std::path::Path;

/// Execution options shared by the CLI and the stdio MCP wrapper.
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchOptions {
    /// `--strict-snapshot`: read from a throwaway consistency copy of each
    /// source root instead of the originals.
    pub strict_snapshot: bool,
    /// Stage 7 §C: append the frozen `ask.py` time-decay triple to KB child
    /// calls. Only `eval-recall` sets it; the request contract and the ordinary
    /// `memory_search` path never carry it.
    pub eval_freeze_decay: bool,
}

const SEARCH_KEYS: [&str; 17] = [
    "query",
    "sources",
    "limit",
    "offset",
    "snippet_bytes",
    "budget",
    "session_id",
    "domain",
    SEARCH_REQUEST_KEY_RELATED_HOPS,
    SEARCH_REQUEST_KEY_MODE,
    SEARCH_REQUEST_KEY_SINCE,
    SEARCH_REQUEST_KEY_UNTIL,
    SEARCH_REQUEST_KEY_ROLES,
    SEARCH_REQUEST_KEY_KINDS,
    SEARCH_REQUEST_KEY_SESSION_KINDS,
    SEARCH_REQUEST_KEY_ORDER,
    SEARCH_REQUEST_KEY_GROUP_BY_SESSION,
];
const BUDGET_KEYS: [&str; 3] = [
    "max_bytes_per_source",
    "max_elapsed_ms_per_source",
    "kb_top_k",
];

/// Upper bound for `session_id`: OpenCode `ses_…` ids and Codex UUIDs are far
/// shorter, so anything longer is a caller mistake, not a real id.
const SESSION_ID_MAX_LEN: usize = 200;

/// `mode` selects the retrieval path.
///
/// * `Auto` — hybrid when the source has a readable index, otherwise the
///   pre-L3 scan (resolved per source; a source without a cache is unaffected).
/// * `Exact` — the live-source full-text index only (AND-ed terms).
/// * `Hybrid` — FTS5 bm25 OR conversation vectors, fused with RRF.
/// * `Legacy` — force the pre-L3 scan even when an index exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Auto,
    Exact,
    Hybrid,
    Legacy,
}

impl SearchMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SearchMode::Auto => SEARCH_MODE_AUTO,
            SearchMode::Exact => SEARCH_MODE_EXACT,
            SearchMode::Hybrid => SEARCH_MODE_HYBRID,
            SearchMode::Legacy => SEARCH_MODE_LEGACY,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub sources: Option<Vec<String>>,
    pub limit: usize,
    pub offset: usize,
    pub snippet_bytes: usize,
    pub budget: Budget,
    /// Exact session-id filter; applied after enumeration, before any body read.
    pub session_id: Option<String>,
    /// Request-layer access domain. `None` falls back to the configuration
    /// domain, then to `default`.
    pub domain: Option<String>,
    /// P4: opt-in bounded `next`-edge expansion of Archive hits (1–2 hops).
    /// `None` (the default) keeps the response identical to P3.
    pub related_hops: Option<usize>,
    /// L3 retrieval mode. `Auto` never emits an `exact` detail block.
    pub mode: SearchMode,
    /// Exact-only filters (RFC3339 UTC bounds, already converted to ms).
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub roles: Option<Vec<String>>,
    pub kinds: Option<Vec<String>>,
    pub session_kinds: Option<Vec<String>>,
    pub order: Order,
    pub group_by_session: bool,
    /// `order` or `group_by_session` was present in the request. The default
    /// mode uses it to resolve to exact (those two only exist there), so an
    /// explicit `order: "newest"` is not silently ignored.
    pub exact_hints: bool,
    /// Any of `since`/`until`/`roles`/`kinds`/`session_kinds` was present. Only
    /// the indexed paths honour them, so the default mode needs an index.
    pub has_index_filters: bool,
}

impl SearchRequest {
    pub fn parse(value: &Value) -> Result<SearchRequest, RecallError> {
        let map = value
            .as_object()
            .ok_or_else(|| invalid_type("request", "object"))?;
        reject_unknown(map, &SEARCH_KEYS, "", Some(map))?;

        let query = require(map, "query")?;
        let query = match query {
            Value::String(query) if !query.is_empty() => query.clone(),
            Value::String(_) => {
                return Err(RecallError::invalid(
                    "query",
                    "empty_query",
                    "query must not be empty",
                ))
            }
            _ => return Err(invalid_type("query", "string")),
        };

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
                    let id = item
                        .as_str()
                        .ok_or_else(|| invalid_type(&format!("sources[{index}]"), "string"))?;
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
                    ids.push(id.to_string());
                }
                Some(ids)
            }
            Some(_) => return Err(invalid_type("sources", "array")),
        };

        let limit = match map.get("limit") {
            None => 10,
            Some(value) => checked_integer(value, "limit", 1, 100)?,
        };
        let offset = match map.get("offset") {
            None => 0,
            Some(value) => match integer_in_range(value, 0, 10_000) {
                Some(offset) => offset,
                None => {
                    return Err(RecallError::new(
                        codes::INVALID_OFFSET,
                        "offset must be an integer in 0..10000",
                    )
                    .with_detail(serde_json::json!({ "path": "offset" })))
                }
            },
        };
        let snippet_bytes = match map.get("snippet_bytes") {
            None => 400,
            Some(value) => checked_integer(value, "snippet_bytes", 1, 8_192)?,
        };

        let budget = match map.get("budget") {
            None => Budget::default(),
            Some(Value::Object(inner)) => {
                reject_unknown(inner, &BUDGET_KEYS, "budget", Some(map))?;
                let max_bytes = match inner.get("max_bytes_per_source") {
                    None => Budget::default().max_bytes_per_source as u64,
                    Some(value) => {
                        checked_integer(value, "budget.max_bytes_per_source", 8_192, 1_073_741_824)?
                            as u64
                    }
                };
                let max_elapsed = match inner.get("max_elapsed_ms_per_source") {
                    None => Budget::default().max_elapsed_ms_per_source,
                    Some(value) => {
                        checked_integer(value, "budget.max_elapsed_ms_per_source", 4_000, 600_000)?
                            as u64
                    }
                };
                let kb_top_k = match inner.get("kb_top_k") {
                    None => Budget::default().kb_top_k,
                    Some(value) => checked_integer(value, "budget.kb_top_k", 1, 50)? as u32,
                };
                Budget {
                    max_bytes_per_source: max_bytes,
                    max_elapsed_ms_per_source: max_elapsed,
                    kb_top_k,
                    rows_cap: crate::recall::budget::DEFAULT_ROWS_CAP,
                }
            }
            Some(_) => {
                return Err(RecallError::invalid(
                    "budget",
                    "invalid_type",
                    "budget must be an object",
                ))
            }
        };

        let session_id = parse_session_id(map.get("session_id"))?;
        let domain = match map.get("domain") {
            None => None,
            Some(value) => Some(crate::recall::domain::parse_domain_value(value, "domain")?),
        };
        let related_hops = match map.get(SEARCH_REQUEST_KEY_RELATED_HOPS) {
            None => None,
            Some(value) => {
                let hops = checked_integer(
                    value,
                    SEARCH_REQUEST_KEY_RELATED_HOPS,
                    1,
                    crate::recall::graph::RELATED_MAX_HOPS as i64,
                )?;
                Some(hops)
            }
        };

        // L3: `mode` and the exact-only filters. A non-exact request that
        // carries any exact-only key is rejected instead of being silently
        // ignored, so a typo can never look like a working filter.
        let mode = match map.get(SEARCH_REQUEST_KEY_MODE) {
            None => SearchMode::Auto,
            Some(Value::String(value)) if value == SEARCH_MODE_AUTO => SearchMode::Auto,
            Some(Value::String(value)) if value == SEARCH_MODE_EXACT => SearchMode::Exact,
            Some(Value::String(value)) if value == SEARCH_MODE_HYBRID => SearchMode::Hybrid,
            Some(Value::String(value)) if value == SEARCH_MODE_LEGACY => SearchMode::Legacy,
            Some(_) => {
                let values = crate::call_surface::enum_values("memory_search", "mode");
                return Err(RecallError::invalid(
                    SEARCH_REQUEST_KEY_MODE,
                    "unsupported_mode",
                    crate::call_surface::enum_message("mode", &values),
                ));
            }
        };
        // Filters are meaningful on both indexed paths; `order` and
        // `group_by_session` belong to exact mode, whose candidate stream can
        // honour them. The default mode accepts both and resolves per source
        // (`order`/`group_by_session` force exact, filters need an index).
        let filter_keys = [
            SEARCH_REQUEST_KEY_SINCE,
            SEARCH_REQUEST_KEY_UNTIL,
            SEARCH_REQUEST_KEY_ROLES,
            SEARCH_REQUEST_KEY_KINDS,
            SEARCH_REQUEST_KEY_SESSION_KINDS,
        ];
        let exact_only_keys = [
            SEARCH_REQUEST_KEY_ORDER,
            SEARCH_REQUEST_KEY_GROUP_BY_SESSION,
        ];
        let has_index_filters = filter_keys.iter().any(|key| map.contains_key(*key));
        let exact_hints = exact_only_keys.iter().any(|key| map.contains_key(*key));
        match mode {
            SearchMode::Exact | SearchMode::Auto => {}
            SearchMode::Hybrid => {
                if let Some(key) = exact_only_keys.iter().find(|key| map.contains_key(**key)) {
                    let allowed: Vec<&str> = SEARCH_KEYS
                        .iter()
                        .copied()
                        .filter(|candidate| !exact_only_keys.contains(candidate))
                        .collect();
                    return Err(RecallError::invalid(
                        key,
                        "hybrid_fixed_order",
                        format!(
                            "{key} is not valid with mode \"hybrid\": hybrid orders by \
                             reciprocal-rank fusion and always groups by session; mode \"hybrid\" \
                             accepts: {}",
                            allowed.join(", ")
                        ),
                    ));
                }
            }
            SearchMode::Legacy => {
                let rejected = filter_keys
                    .iter()
                    .chain(exact_only_keys.iter())
                    .find(|key| map.contains_key(**key));
                if let Some(key) = rejected {
                    let allowed: Vec<&str> = SEARCH_KEYS
                        .iter()
                        .copied()
                        .filter(|candidate| {
                            !filter_keys.contains(candidate) && !exact_only_keys.contains(candidate)
                        })
                        .collect();
                    return Err(RecallError::invalid(
                        key,
                        "exact_only",
                        format!(
                            "{key} is not valid with mode \"legacy\": use the default mode \
                             (auto) or \"exact\"; mode \"legacy\" accepts: {}",
                            allowed.join(", ")
                        ),
                    ));
                }
            }
        }
        let since_ms =
            parse_rfc3339_ms(map.get(SEARCH_REQUEST_KEY_SINCE), SEARCH_REQUEST_KEY_SINCE)?;
        let until_ms =
            parse_rfc3339_ms(map.get(SEARCH_REQUEST_KEY_UNTIL), SEARCH_REQUEST_KEY_UNTIL)?;
        if let (Some(since), Some(until)) = (since_ms, until_ms) {
            if since >= until {
                return Err(RecallError::invalid(
                    SEARCH_REQUEST_KEY_UNTIL,
                    "empty_range",
                    "until must be strictly later than since",
                ));
            }
        }
        let roles = parse_enum_array(
            map.get(SEARCH_REQUEST_KEY_ROLES),
            SEARCH_REQUEST_KEY_ROLES,
            &crate::recall::contract::ALL_ROLES,
            "memory_search",
            "roles",
        )?;
        let kinds = parse_enum_array(
            map.get(SEARCH_REQUEST_KEY_KINDS),
            SEARCH_REQUEST_KEY_KINDS,
            &crate::recall::contract::ALL_UNIT_KINDS,
            "memory_search",
            "kinds",
        )?;
        let session_kinds = parse_enum_array(
            map.get(SEARCH_REQUEST_KEY_SESSION_KINDS),
            SEARCH_REQUEST_KEY_SESSION_KINDS,
            &crate::recall::contract::ALL_SESSION_KINDS,
            "memory_search",
            "session_kinds",
        )?;
        let order = match map.get(SEARCH_REQUEST_KEY_ORDER) {
            None => Order::Newest,
            Some(Value::String(value)) => Order::parse(value).ok_or_else(|| {
                let values = crate::call_surface::enum_values("memory_search", "order");
                RecallError::invalid(
                    SEARCH_REQUEST_KEY_ORDER,
                    "unsupported_order",
                    crate::call_surface::enum_message("order", &values),
                )
            })?,
            Some(_) => return Err(invalid_type(SEARCH_REQUEST_KEY_ORDER, "string")),
        };
        let group_by_session = match map.get(SEARCH_REQUEST_KEY_GROUP_BY_SESSION) {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(invalid_type(SEARCH_REQUEST_KEY_GROUP_BY_SESSION, "boolean")),
        };

        Ok(SearchRequest {
            query,
            sources,
            limit,
            offset,
            snippet_bytes,
            budget,
            session_id,
            domain,
            related_hops,
            mode,
            since_ms,
            until_ms,
            roles,
            kinds,
            session_kinds,
            order,
            group_by_session,
            exact_hints,
            has_index_filters,
        })
    }
}

pub(crate) fn parse_rfc3339_ms(
    value: Option<&Value>,
    path: &str,
) -> Result<Option<i64>, RecallError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::String(text) = value else {
        return Err(invalid_type(path, "string"));
    };
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|stamp| Some(stamp.timestamp_millis()))
        .map_err(|_| {
            RecallError::invalid(
                path,
                "invalid_rfc3339",
                format!("{path} must be an RFC3339 UTC timestamp such as 2026-10-25T13:25:00Z"),
            )
        })
}

pub(crate) fn parse_enum_array(
    value: Option<&Value>,
    path: &str,
    allowed: &[&str],
    tool: &str,
    key: &str,
) -> Result<Option<Vec<String>>, RecallError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::Array(items) = value else {
        return Err(invalid_type(path, "array"));
    };
    if items.is_empty() {
        return Err(RecallError::invalid(
            path,
            "empty_array",
            format!("{path} must not be empty"),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::String(text) = item else {
            return Err(invalid_type(&format!("{path}[{index}]"), "string"));
        };
        if !allowed.contains(&text.as_str()) {
            let values = crate::call_surface::enum_values(tool, key);
            return Err(RecallError::invalid(
                &format!("{path}[{index}]"),
                "unsupported_value",
                crate::call_surface::enum_message(&format!("{path}[{index}]"), &values),
            ));
        }
        if out.iter().any(|existing| existing == text) {
            return Err(RecallError::invalid(
                &format!("{path}[{index}]"),
                "duplicate_value",
                format!("{path} must not repeat a value"),
            ));
        }
        out.push(text.clone());
    }
    Ok(Some(out))
}

impl SearchRequest {
    /// `request > configuration > default` for this request.
    pub fn effective_domain(&self, config: &RecallConfig) -> String {
        config.effective_domain(self.domain.as_deref())
    }

    pub fn domain_is_explicit(&self, config: &RecallConfig) -> bool {
        config.domain_is_explicit(self.domain.as_deref())
    }
}

/// `session_id` is matched exactly: the value is never trimmed or folded.
fn parse_session_id(value: Option<&Value>) -> Result<Option<String>, RecallError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::String(id) = value else {
        return Err(invalid_type("session_id", "string"));
    };
    if id.trim().is_empty() {
        return Err(RecallError::invalid(
            "session_id",
            "empty_value",
            "session_id must not be empty",
        ));
    }
    if id.chars().count() > SESSION_ID_MAX_LEN {
        return Err(RecallError::invalid(
            "session_id",
            "too_long",
            format!("session_id must be at most {SESSION_ID_MAX_LEN} characters"),
        ));
    }
    if id.chars().any(char::is_control) {
        return Err(RecallError::invalid(
            "session_id",
            "control_char",
            "session_id must not contain control characters",
        ));
    }
    Ok(Some(id.clone()))
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub hit_id: String,
    pub source_id: String,
    pub source_kind: String,
    pub title: String,
    pub snippet: String,
    pub snippet_truncated: bool,
    pub score: Option<f64>,
    pub score_kind: &'static str,
    pub rank_basis: &'static str,
    pub source_rank: usize,
    #[serde(rename = "ref")]
    pub reference: HitRef,
    /// P4: bounded `next`-edge neighbours (Archive only, only when the request
    /// asked for `related_hops`). Never part of ranking or gating.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<crate::recall::graph::RelatedItem>,
    /// L3 exact mode only: RFC3339 UTC time of the hit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// L3 exact mode only: `user|assistant|tool`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// L3 exact mode only: `text|tool_input|tool_output`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// L3 exact mode only: `interactive|worker|unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
    /// L3 exact mode + `group_by_session`, or the hybrid session dedupe: hits in
    /// the hit's session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_hits: Option<u64>,
    /// L5b hybrid only: `["lexical"]`, `["semantic"]` or both.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<String>>,
    /// Stage-2 S5: `live` / `archive`, present only when the answering index
    /// carries archive-fallback rows. Absent otherwise, so every pre-S5
    /// response is byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<&'static str>,
    /// Stage-2 S5 rework: RFC3339 UTC time the evidence recorded the session's
    /// deletion (OpenCode delete delta). Present only on archive-fallback hits
    /// of a deleted session; the content is the pre-deletion state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Pagination {
    pub sources_incomplete: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub contract_version: u32,
    pub results: Vec<SearchResult>,
    pub next_offset: Option<usize>,
    pub pagination: Pagination,
    pub source_status: Vec<SourceStatus>,
    pub errors: Vec<ErrorEntry>,
    pub warnings: Vec<WarningEntry>,
    pub side_effects: Vec<SideEffect>,
    #[serde(skip)]
    pub exit_code: i32,
}

impl SearchResponse {
    /// Request-level failure: the frozen envelope with exactly one error, no
    /// source status and no pagination state.
    pub fn request_failure(error: &RecallError) -> Self {
        SearchResponse {
            contract_version: CONTRACT_VERSION,
            results: Vec::new(),
            next_offset: None,
            pagination: Pagination {
                sources_incomplete: Vec::new(),
            },
            source_status: Vec::new(),
            errors: vec![ErrorEntry {
                code: error.code,
                message: error.message.clone(),
                source_id: None,
            }],
            warnings: Vec::new(),
            side_effects: Vec::new(),
            exit_code: error.exit_code(),
        }
    }
}

pub fn memory_search(config: &RecallConfig, request: &SearchRequest) -> SearchResponse {
    memory_search_with(config, request, &SearchOptions::default())
}

pub fn memory_search_with(
    config: &RecallConfig,
    request: &SearchRequest,
    options: &SearchOptions,
) -> SearchResponse {
    memory_search_with_path(config, request, options, None)
}

/// Like [`memory_search_with`], but with the configuration path that produced
/// `config`. It is used only to render the executable `agent-memory index
/// --config … --source …` hint; library callers may omit it.
pub fn memory_search_with_path(
    config: &RecallConfig,
    request: &SearchRequest,
    options: &SearchOptions,
    config_path: Option<&Path>,
) -> SearchResponse {
    memory_search_with_path_and_request(config, request, options, config_path, None)
}

/// Compatibility-preserving variant that also receives the original JSON
/// document, so an unknown-source hint can be a lossless rewrite. The
/// four-argument [`memory_search_with_path`] remains the public entry point.
pub fn memory_search_with_path_and_request(
    config: &RecallConfig,
    request: &SearchRequest,
    options: &SearchOptions,
    config_path: Option<&Path>,
    raw_request: Option<&Value>,
) -> SearchResponse {
    search_inner(config, request, options, config_path, raw_request, false)
}

/// Only called with the cwd-specific projection returned by automatic_config.
/// This is an internal entry point, never a caller-controlled request flag.
pub(crate) fn automatic_pointer_search(
    config: &RecallConfig,
    request: &SearchRequest,
) -> SearchResponse {
    search_inner(config, request, &SearchOptions::default(), None, None, true)
}

fn search_inner(
    config: &RecallConfig,
    request: &SearchRequest,
    options: &SearchOptions,
    config_path: Option<&Path>,
    raw_request: Option<&Value>,
    automatic: bool,
) -> SearchResponse {
    // Source selection is authorized by the current settings, even when a
    // caller keeps a loaded config or revokes it during a provider request.
    let changed = || {
        SearchResponse::request_failure(&RecallError::new(
            codes::SOURCE_NOT_CONFIGURED,
            "source configuration changed or is unavailable, reload before querying",
        ))
    };
    if !config.still_current() {
        return changed();
    }
    let result = search_config_snapshot(
        config,
        request,
        options,
        config_path,
        raw_request,
        automatic,
    );
    if config.still_current() {
        result
    } else {
        changed()
    }
}

fn search_config_snapshot(
    config: &RecallConfig,
    request: &SearchRequest,
    options: &SearchOptions,
    config_path: Option<&Path>,
    raw_request: Option<&Value>,
    automatic: bool,
) -> SearchResponse {
    let terms = tokenize(&request.query);
    if terms.is_empty() {
        return SearchResponse::request_failure(&RecallError::invalid(
            "query",
            "no_lexical_terms",
            "query contains no lexical term (at least one ASCII run of 2+ characters or one CJK character is required)",
        ));
    }

    let requested: Vec<String> = match &request.sources {
        Some(ids) => ids.clone(),
        None => config.enabled_sources(),
    };

    // One embedding plan per request: the query is embedded at most once inside
    // the Archive provider, and only when a valid semantic generation exists.
    let embedding = crate::recall::semantic::EmbeddingPlan::from_config(config);
    // Sources share one query vector: each source's semantic branch depends on
    // the query alone, so a second embedding would repeat an identical helper
    // run (the live path spawns a Python helper per embedding).
    let semantic_query =
        crate::recall::semantic::SemanticQuery::new(embedding.clone(), &request.query);
    let effective_domain = config.effective_domain(request.domain.as_deref());
    let domain = DomainSelection {
        effective: &effective_domain,
        explicit: config.domain_is_explicit(request.domain.as_deref()),
    };
    // Sources are independent and each pays one index read, one vector-cache
    // read and one FTS query: run them side by side on a bounded worker pool
    // (capped at 4 workers) so fan-out never overwhelms KB reader slots
    // (`FIN-F08`), while `map_ordered` keeps outcomes in request order.
    let terms: &[String] = &terms;
    let (mut outcomes, device_pages): (Vec<_>, Vec<_>) =
        crate::parallel::map_ordered(&requested, 4, |_index, source_id| {
            match config.source(source_id) {
                Some(source) if source.enabled => run_source(
                    config,
                    source,
                    terms,
                    request,
                    options,
                    domain,
                    embedding.as_ref(),
                    &semantic_query,
                    config_path,
                    automatic,
                ),
                _ => (SourceOutcome::unconfigured(source_id), None),
            }
        })
        .into_iter()
        .unzip();
    let configured_sources = config.enabled_sources();
    // A retry that keeps only the ids this configuration actually enables.
    let mut corrected_sources: Vec<String> = match &request.sources {
        Some(ids) => ids
            .iter()
            .filter(|id| {
                config
                    .source(id)
                    .map(|source| source.enabled)
                    .unwrap_or(false)
            })
            .cloned()
            .collect(),
        None => configured_sources.clone(),
    };
    if corrected_sources.is_empty() {
        corrected_sources = configured_sources.clone();
    }
    // The corrected request is a lossless rewrite of the original document:
    // only the offending `sources` value changes. Filters, order, limit,
    // session_id and any key the parser preserved stay byte-for-byte.
    let corrected = raw_request
        .map(|raw| {
            let mut corrected = raw.clone();
            if let Some(object) = corrected.as_object_mut() {
                object.insert(
                    "sources".into(),
                    serde_json::json!(corrected_sources.clone()),
                );
            }
            corrected
        })
        .or_else(|| {
            (!corrected_sources.is_empty()).then(|| {
                serde_json::json!({
                    "query": request.query,
                    "sources": corrected_sources.clone(),
                })
            })
        });
    for outcome in &mut outcomes {
        if outcome.code == Some(codes::SOURCE_NOT_CONFIGURED) {
            outcome.error_message = Some(crate::call_surface::unknown_source_message(
                Some(&outcome.source_id),
                &configured_sources,
                "sources",
                corrected.as_ref(),
            ));
        }
    }

    // Merge order: `source_order`, then request order for ids outside it.
    let mut merge_order: Vec<usize> = (0..outcomes.len()).collect();
    merge_order.sort_by_key(|index| {
        (
            config
                .source_order_index(&requested[*index])
                .unwrap_or(usize::MAX),
            *index,
        )
    });

    let mut merged: Vec<(usize, usize)> = Vec::new(); // (outcome index, rank)
    let mut rank = 0usize;
    loop {
        let mut pushed = false;
        for index in &merge_order {
            if rank < outcomes[*index].hits.len() {
                merged.push((*index, rank));
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
        rank += 1;
    }
    // Exact mode orders by time across sources: timestamps are comparable,
    // while BM25 scores are per-corpus and stay in the round-robin merge.
    // `auto` can resolve to exact per source; the global order must use that
    // effective mode, not the literal request mode. Only sources that actually
    // produced a hit may influence the order: a healthy empty source (or an
    // unknown/error source with no hits) must not turn a time order back into
    // round-robin.
    let hit_sources: Vec<&SourceOutcome> = outcomes
        .iter()
        .filter(|outcome| !outcome.hits.is_empty())
        .collect();
    let all_hit_sources_exact = !hit_sources.is_empty()
        && hit_sources.iter().all(|outcome| {
            outcome
                .detail
                .as_ref()
                .and_then(|detail| detail.get("resolved_mode"))
                .and_then(Value::as_str)
                == Some("exact")
        });
    if request.order != Order::Relevance
        && (request.mode == SearchMode::Exact || all_hit_sources_exact)
    {
        let newest_first = request.order == Order::Newest;
        merged.sort_by(|a, b| {
            let left = outcomes[a.0].hits[a.1].sort_time;
            let right = outcomes[b.0].hits[b.1].sort_time;
            let primary = if newest_first {
                right.cmp(&left)
            } else {
                left.cmp(&right)
            };
            primary
                .then_with(|| {
                    config
                        .source_order_index(&requested[a.0])
                        .unwrap_or(usize::MAX)
                        .cmp(
                            &config
                                .source_order_index(&requested[b.0])
                                .unwrap_or(usize::MAX),
                        )
                })
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
    }
    let total = merged.len();
    let mut page: Vec<(usize, usize)> = merged
        .iter()
        .skip(request.offset)
        .take(request.limit)
        .copied()
        .collect();

    // Only returned indexed notes need a status check. Scans already used
    // the same bytes for presentation and retrieval inside their read root.
    for (index, pending) in device_pages.into_iter().enumerate() {
        if let Some(pending) = pending {
            let ranks: Vec<_> = page
                .iter()
                .filter_map(|&(i, rank)| (i == index).then_some(rank))
                .collect();
            if let Some(source) = config.source(&requested[index]) {
                pending.finish(source, &mut outcomes[index], &ranks);
            }
        }
    }

    let results: Vec<SearchResult> = {
        // A snippet, title or related label is shown to the caller; mask every
        // one of them, for the index path and every scan/fallback path alike.
        let redactor = crate::recall::fulltext::redact::Redactor::from_config(config)
            .unwrap_or_else(|_| crate::recall::fulltext::redact::Redactor::builtin());
        super::fulltext::live_opencode::validate_page(config, &mut outcomes, &mut page, &redactor);
        page.iter()
            .map(|(index, rank)| build_result(&outcomes[*index], *rank, &redactor))
            .collect()
    };

    // Source status array: status priority, then source_order, then request
    // order for ids that are not in `source_order`.
    let mut status_order: Vec<usize> = (0..outcomes.len()).collect();
    status_order.sort_by_key(|index| {
        let outcome = &outcomes[*index];
        (
            status_priority(outcome.exit_status()),
            config
                .source_order_index(&requested[*index])
                .unwrap_or(usize::MAX),
            *index,
        )
    });
    let source_status: Vec<SourceStatus> = status_order
        .iter()
        .map(|index| {
            let outcome = &outcomes[*index];
            let mut entry = outcome.source_status();
            // Configuration context: why this source is (or is not) indexed.
            // It is independent of the runtime status and stays out of
            // `detail.reason`, which reports a transient failure.
            if let Some(reason) = config
                .source(&outcome.source_id)
                .and_then(|source| source.reason.as_deref())
            {
                entry = entry.with_reason(reason);
            }
            entry
        })
        .collect();

    let errors: Vec<ErrorEntry> = status_order
        .iter()
        .filter_map(|index| {
            let outcome = &outcomes[*index];
            let status = outcome.exit_status();
            if !is_error_status(status) {
                return None;
            }
            Some(ErrorEntry {
                code: outcome.effective_code().unwrap_or(codes::INVALID_REQUEST),
                message: outcome
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("source {status}")),
                source_id: Some(outcome.source_id.clone()),
            })
        })
        .collect();

    let sources_incomplete: Vec<String> = source_status
        .iter()
        .filter(|entry| is_incomplete(entry.status))
        .map(|entry| entry.source_id.clone())
        .collect();

    let all_healthy = outcomes
        .iter()
        .all(|outcome| matches!(outcome.exit_status(), status::OK | status::EMPTY));
    let next_offset =
        if !results.is_empty() && all_healthy && request.offset + results.len() < total {
            Some(request.offset + results.len())
        } else {
            None
        };

    let mut side_effects = Vec::new();
    for outcome in &outcomes {
        side_effects.extend(outcome.side_effects.iter().cloned());
    }

    let mut warnings = config.unsupported_source_warnings("search");
    warnings.extend(config.unsupported_key_warnings("search"));
    for outcome in &outcomes {
        warnings.extend(outcome.warnings.iter().cloned());
    }

    let statuses: Vec<&str> = outcomes
        .iter()
        .map(|outcome| outcome.exit_status())
        .collect();
    let exit_code = search_exit_code(!results.is_empty(), &statuses);

    SearchResponse {
        contract_version: CONTRACT_VERSION,
        results,
        next_offset,
        pagination: Pagination { sources_incomplete },
        source_status,
        errors,
        warnings,
        side_effects,
        exit_code,
    }
}

fn empty_pointer_source(source: &SourceConfig) -> SourceOutcome {
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status::EMPTY,
        code: None,
        detail: None,
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: None,
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_source(
    config: &RecallConfig,
    source: &SourceConfig,
    terms: &[String],
    request: &SearchRequest,
    options: &SearchOptions,
    domain: DomainSelection<'_>,
    embedding: Option<&crate::recall::semantic::EmbeddingPlan>,
    semantic_query: &crate::recall::semantic::SemanticQuery,
    config_path: Option<&Path>,
    automatic: bool,
) -> (SourceOutcome, Option<device::IndexedPage>) {
    // Search providers build display snippets from full source text; the
    // active redactor lets `text::snippet` check the chosen window against the
    // credential spans of that full text.
    let _redaction = crate::recall::fulltext::redact::activate_for_thread(config);
    let started = std::time::Instant::now();
    let mut outcome = run_source_inner(
        config,
        source,
        terms,
        request,
        options,
        domain,
        embedding,
        semantic_query,
        config_path,
        automatic,
    );
    let pending = (source.kind == SourceKind::Device
        && outcome
            .hits
            .first()
            .is_some_and(|hit| hit.scan_meta.is_none()))
    .then(|| {
        device::IndexedPage::prepare(
            source,
            &mut outcome,
            &request.budget,
            started,
            options.strict_snapshot,
        )
    });
    (outcome, pending)
}

#[allow(clippy::too_many_arguments)]
fn run_source_inner(
    config: &RecallConfig,
    source: &SourceConfig,
    terms: &[String],
    request: &SearchRequest,
    options: &SearchOptions,
    domain: DomainSelection<'_>,
    embedding: Option<&crate::recall::semantic::EmbeddingPlan>,
    semantic_query: &crate::recall::semantic::SemanticQuery,
    config_path: Option<&Path>,
    automatic: bool,
) -> SourceOutcome {
    if options.strict_snapshot && source.kind == SourceKind::Memfiles {
        // Readback refuses a memfiles snapshot (the root can be a shared config
        // directory); the index branch must refuse it too, or a hit would be
        // returned that `memory_read --strict-snapshot` cannot open.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_memfiles_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "--strict-snapshot is not supported for memfiles sources".to_string(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if options.strict_snapshot && source.kind == SourceKind::HostInstr {
        // The source root is the host configuration directory; copying it
        // would clone unrelated host configuration and credentials.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_host_instr_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "--strict-snapshot is not supported for host_instr sources".to_string(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if options.strict_snapshot && source.kind == SourceKind::Hermes {
        // D1: refuse *before* `effective_mode`. Resolving the mode would open
        // the index cache (`index_ready`) and the exact/hybrid branches would
        // open the live database for their health check.
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::run_hook("strict_d1_hook");
        return hermes::strict_d1_outcome(source);
    }
    if source.kind == SourceKind::Memfiles {
        // A missing/unreadable allow-list must not be answered from a stale
        // index. Expanding here also keeps the build report and the search
        // response on the same "unavailable" verdict.
        match memfiles::expand(source) {
            Ok(set) if set.is_empty() => {
                return memfiles_unavailable(source, Some(&set), None);
            }
            Err(error) => return memfiles_unavailable(source, None, Some(error)),
            Ok(_) => {}
        }
    }
    // The live resolution is kept for `host_instr`: its status code must say
    // whether the host is unconfigured or the configuration points at missing
    // files, and a stale index never answers that question.
    let host_instr_live = if source.kind == SourceKind::HostInstr {
        match host_instr::resolve(source) {
            Ok(resolution) if resolution.is_empty() => {
                return host_instr_unavailable(
                    source,
                    Some(&resolution),
                    None,
                    host_instr::CODE_NO_FILES,
                );
            }
            Err(error) => return host_instr_unavailable(source, None, Some(&error), error.code),
            Ok(resolution) => Some(resolution),
        }
    } else {
        None
    };
    // Resolve explicit `legacy` mode before touching `fts.sqlite` so a locked
    // cache never imposes a busy-wait on an explicit legacy scan (`W1-F20`).
    // A cached fallback projection is authorized for the build domain only.
    // Match an explicit request domain on every subsequent index lookup too.
    let selected;
    let config = if domain.effective == config.domain {
        config
    } else {
        selected = RecallConfig {
            domain: domain.effective.to_string(),
            ..config.clone()
        };
        &selected
    };
    let explicit_legacy = request.mode == SearchMode::Legacy;
    let opened: Option<Result<fulltext::OpenedIndex, fulltext::IndexState>> =
        if source.kind.is_indexable() && !explicit_legacy {
            Some(fulltext::open_for_scoped_query(config, source, automatic))
        } else {
            None
        };
    let index_ready = matches!(
        &opened,
        Some(Ok(index)) if index.state == fulltext::IndexState::Ready
    );
    if automatic && (request.mode != SearchMode::Hybrid || !index_ready) {
        return empty_pointer_source(source);
    }
    let coverage = QueryCoverage::new(embedding, options.strict_snapshot);
    let resolution = effective_mode(source, request, index_ready);
    let mode = resolution.mode;
    let mut hermes_health: Option<Value> = None;
    if source.kind == SourceKind::Hermes && matches!(mode, SearchMode::Exact | SearchMode::Hybrid) {
        // A cache hit only promises "the live carrier looked healthy when this
        // answer was served" (§7.2). Refuse the hit when it does not.
        match hermes::source_health(source, Path::new(&source.root)) {
            Ok(health) => hermes_health = Some(health.detail),
            Err(outcome) => return outcome,
        }
    }
    // A `host_instr` index is a snapshot of the file list derived from the
    // host configuration. If the configuration now names a different set (a
    // file was added or removed), an exact/hybrid answer could return a hit
    // whose ref no longer resolves. Answer from the live scan and report the
    // staleness instead of serving that dead hit.
    let host_instr_stale_index = host_instr_live.is_some()
        && match &opened {
            Some(Ok(index)) if index.state == fulltext::IndexState::Ready => {
                !fulltext::build::host_instr_files_match(source, &index.meta)
            }
            _ => false,
        };
    let mut fallback: Option<fulltext::query::FallbackReason> =
        host_instr_stale_index.then(|| fulltext::query::FallbackReason {
            code: crate::recall::contract::INDEX_REASON_STALE,
            detail: Some("host_instr_file_set_changed".to_string()),
            title_hits: Vec::new(),
            title_sessions_scanned: 0,
            title_sessions: 0,
            title_sessions_clipped: false,
            title_scan_clipped: false,
        });
    let mut hybrid_fallback: Option<fulltext::query::FallbackReason> =
        host_instr_stale_index.then(|| fulltext::query::FallbackReason {
            code: crate::recall::contract::INDEX_REASON_STALE,
            detail: Some("host_instr_file_set_changed".to_string()),
            title_hits: Vec::new(),
            title_sessions_scanned: 0,
            title_sessions: 0,
            title_sessions_clipped: false,
            title_scan_clipped: false,
        });
    let mut verification_term = None;
    if mode == SearchMode::Exact
        && source.kind.is_indexable()
        && !resolution.index_required
        && fallback.is_none()
    {
        let filters = ExactFilters {
            session_id: request.session_id.clone(),
            since_ms: request.since_ms,
            until_ms: request.until_ms,
            roles: request.roles.clone(),
            kinds: request.kinds.clone(),
            session_kinds: request.session_kinds.clone(),
            order: request.order,
            group_by_session: request.group_by_session,
        };
        match fulltext::query::search_with_coverage(
            source,
            opened
                .as_ref()
                .expect("an indexable source always has an opened handle"),
            coverage,
            &request.query,
            &filters,
            request.limit,
            request.offset,
            request.snippet_bytes,
        ) {
            fulltext::query::ExactSearch::Hits(outcome) => {
                let mut outcome = *outcome;
                // A scoped verification must not certify an obsolete session.
                // Only retry the literal user-body case supported by live scans.
                if !automatic
                    && (matches!(outcome.status, status::OK | status::EMPTY)
                        || (outcome.status == status::PARTIAL
                            && outcome.code == Some(codes::RECORD_SKIPPED)))
                    && request.mode == SearchMode::Exact
                    && request.session_id.is_some()
                    && !request.group_by_session
                    && request.order == Order::Newest
                    && request
                        .roles
                        .as_deref()
                        .is_some_and(|roles| roles == ["user"])
                    && request.kinds.is_none()
                    && request.session_kinds.is_none()
                    && request.since_ms.is_none()
                    && request.until_ms.is_none()
                    && request.query.chars().all(char::is_alphanumeric)
                    // A live body scan cannot replace the title channel.
                    && outcome.detail.as_ref().is_some_and(|v| v.pointer("/exact/title_sessions_scanned").is_none())
                    && matches!(
                        source.kind,
                        SourceKind::Codex
                            | SourceKind::ClaudeCode
                            | SourceKind::Dsh
                            | SourceKind::Opencode
                            | SourceKind::Hermes
                            | SourceKind::Workbuddy
                    )
                    && outcome
                        .detail
                        .as_ref()
                        .and_then(|v| v.pointer("/coverage/stale_since"))
                        .is_some_and(Value::is_string)
                {
                    // Legacy tokenization adds CJK bigrams. Retain the exact
                    // literal so shared fragments cannot create extra hits.
                    verification_term = Some([crate::recall::text::fold_ascii(&request.query)]);
                    fallback = Some(fulltext::query::FallbackReason::of(
                        &fulltext::IndexState::Stale("source_changed"),
                    ));
                } else {
                    attach_carrier_health(&mut outcome, hermes_health.as_ref());
                    return match &host_instr_live {
                        Some(resolution) => attach_host_instr_detail(outcome, resolution),
                        None => outcome,
                    };
                }
            }
            fulltext::query::ExactSearch::Fallback(reason) => fallback = Some(reason),
        }
    }
    if mode == SearchMode::Hybrid
        && source.kind.is_indexable()
        && !resolution.index_required
        && hybrid_fallback.is_none()
    {
        // The index is keyed by the configured source identity, exactly like
        // exact mode: `--strict-snapshot` does not change which cache answers.
        // Only the scan fallback reads the snapshot copy.
        let filters = HybridFilters {
            session_id: request.session_id.as_deref(),
            since_ms: request.since_ms,
            until_ms: request.until_ms,
            roles: request.roles.as_deref(),
            kinds: request.kinds.as_deref(),
            session_kinds: request.session_kinds.as_deref(),
        };
        let scope = if automatic {
            match super::recent::automatic_session_ids(config, &source.source_id) {
                Some(ids) if ids.is_empty() => return empty_pointer_source(source),
                Some(ids) => SessionScope::Approved(serde_json::json!(ids).to_string()),
                None => SessionScope::Live,
            }
        } else {
            SessionScope::Unrestricted
        };
        match fulltext::hybrid::search_with_coverage(
            source,
            opened
                .as_ref()
                .expect("an indexable source always has an opened handle"),
            &request.query,
            &filters,
            request.limit,
            request.offset,
            request.snippet_bytes,
            semantic_query,
            coverage,
            &scope,
        ) {
            fulltext::hybrid::HybridSearch::Hits(outcome) => {
                let mut outcome = *outcome;
                attach_carrier_health(&mut outcome, hermes_health.as_ref());
                return match &host_instr_live {
                    Some(resolution) => attach_host_instr_detail(outcome, resolution),
                    None => outcome,
                };
            }
            fulltext::hybrid::HybridSearch::Fallback(reason) => hybrid_fallback = Some(reason),
        }
    }
    // Legacy scans have neither session authorization nor dual-channel hits.
    if automatic {
        return empty_pointer_source(source);
    }
    let terms = verification_term
        .as_ref()
        .map_or(terms, |one| one.as_slice());
    let mut outcome = scan_source(
        config,
        source,
        terms,
        request,
        options,
        domain,
        embedding,
        Some(semantic_query),
    );
    let mut resolved = mode.as_str();
    if resolution.index_required {
        // The default mode needed the index for the filters/order the request
        // carried; this source has none. Answer from the scan, say why. The
        // scan still has to obey the parsed filters.
        let short_query = is_short_term_query(request);
        apply_short_term_filters(
            &mut outcome,
            request,
            short_query,
            source.kind == SourceKind::Hermes,
            source.kind == SourceKind::Device,
        );
        annotate_index_required(
            config,
            source,
            &mut outcome,
            mode,
            config_path,
            opened.as_ref(),
            coverage,
        );
    } else {
        match mode {
            SearchMode::Exact => match fallback {
                Some(reason) => {
                    // Filters must run on the scan hits *before* title hits are
                    // merged: otherwise a body hit for the same session can
                    // suppress the title representative and then be removed by
                    // its role/kind, losing a hit both channels could keep.
                    let short_query = is_short_term_query(request);
                    let filter = apply_short_term_filters(
                        &mut outcome,
                        request,
                        short_query,
                        source.kind == SourceKind::Hermes,
                        source.kind == SourceKind::Device,
                    );
                    let title_hits =
                        merge_title_hits(&mut outcome, reason.title_hits.clone(), request);
                    annotate_exact_fallback(
                        config,
                        source,
                        &mut outcome,
                        reason,
                        title_hits,
                        filter,
                        opened.as_ref(),
                        coverage,
                    )
                }
                None => {
                    // S5.1: KB answers an explicit exact request through its
                    // own lexical entry point (`ask.py --bm25` + the Rust-side
                    // whole-term filter). Only the `session_filter_not_
                    // applicable` corner — where no retrieval happens at all —
                    // keeps the previous direct marking.
                    if source.kind == SourceKind::Kb && request.session_id.is_none() {
                        annotate_exact_kb_lexical(&mut outcome);
                        resolved = RESOLVED_MODE_KB_LEXICAL;
                    } else {
                        annotate_exact_direct(&mut outcome);
                    }
                }
            },
            SearchMode::Hybrid => match hybrid_fallback {
                Some(reason) => {
                    let short_query = is_short_term_query(request);
                    let filter = apply_short_term_filters(
                        &mut outcome,
                        request,
                        short_query,
                        source.kind == SourceKind::Hermes,
                        source.kind == SourceKind::Device,
                    );
                    let title_hits =
                        merge_title_hits(&mut outcome, reason.title_hits.clone(), request);
                    annotate_hybrid_fallback(
                        config,
                        source,
                        &mut outcome,
                        reason,
                        title_hits,
                        filter,
                        opened.as_ref(),
                        coverage,
                    )
                }
                None => annotate_hybrid_direct(&mut outcome),
            },
            _ => {}
        }
    }
    mark_resolved_mode(&mut outcome, resolved);
    match &host_instr_live {
        Some(resolution) => attach_host_instr_detail(outcome, resolution),
        None => outcome,
    }
}

/// Attach a cache hit's live-carrier evidence (`detail.carrier` with
/// `cache:"unverified"` + `health:"ok"`). Never overwrites the index block.
fn attach_carrier_health(outcome: &mut SourceOutcome, health: Option<&Value>) {
    let Some(health) = health else {
        return;
    };
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    detail.insert("carrier".into(), health.clone());
    outcome.detail = Some(Value::Object(detail));
}

/// Merge the live host-instruction resolution into an indexed outcome so
/// `source_status[].detail` shows the current file count and missing patterns,
/// not only what the last index round saw.
fn attach_host_instr_detail(
    mut outcome: SourceOutcome,
    resolution: &host_instr::Resolution,
) -> SourceOutcome {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    for (key, value) in resolution.detail() {
        detail.insert(key, value);
    }
    outcome.detail = Some(Value::Object(detail));
    outcome
}

/// Record which path answered this source. The indexed paths write it inside
/// their own success blocks; this covers the scan and its fallbacks. `resolved`
/// is the frozen `resolved_mode` value (`exact`/`hybrid`/`legacy`/`kb_lexical`).
fn mark_resolved_mode(outcome: &mut SourceOutcome, resolved: &str) {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    detail.insert("resolved_mode".into(), Value::String(resolved.to_string()));
    outcome.detail = Some(Value::Object(detail));
}

/// The default mode asked for something only the index can do (filters or
/// ordering) and this source has no readable index: the scan answers, the
/// source is `degraded` with `INDEX_REQUIRED`, and the hint says what to run.
fn annotate_index_required(
    config: &RecallConfig,
    source: &SourceConfig,
    outcome: &mut SourceOutcome,
    mode: SearchMode,
    config_path: Option<&Path>,
    opened: Option<&Result<fulltext::OpenedIndex, fulltext::IndexState>>,
    coverage: QueryCoverage<'_>,
) {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let key = if mode == SearchMode::Exact {
        "exact"
    } else {
        "hybrid"
    };
    // One builder owns the wording and the exact argv (including `--config`),
    // so copying the hint is directly executable.
    let index =
        crate::call_surface::index_required_hint(config_path, &source.source_id, source.index);
    let mut block = serde_json::json!({
        "mode": "scan_fallback",
        "reason": crate::recall::contract::INDEX_REQUIRED,
        "hint": index.hint,
        "command_args": index.command_args,
        "command_sh": index.command_sh,
    });
    if let Some(command) = index.command {
        block["command"] = serde_json::json!(command);
    }
    if let Some(command_ps) = index.command_ps {
        block["command_ps"] = serde_json::json!(command_ps);
    }
    if let Some(command_pwsh) = index.command_pwsh {
        block["command_pwsh"] = serde_json::json!(command_pwsh);
    }
    if let Some(note) = index.note {
        block["command_note"] = serde_json::json!(note);
    }
    if mode != SearchMode::Exact {
        block["semantic"] = Value::String("degraded".to_string());
    }
    // A stale or unreadable index is the same remedy but a different cause:
    // keep the precise one next to the generic reason.
    let cause = match opened {
        Some(Ok(index)) => index.state.detail(),
        Some(Err(state)) => state.detail(),
        None => None,
    };
    if let Some(cause) = cause {
        block["cause"] = Value::String(cause.to_string());
    }
    detail.insert(key.into(), block);
    // Do not overwrite a carrier/database primary reason (design §5.5).
    if !detail.contains_key("reason") {
        detail.insert(
            "reason".into(),
            Value::String(crate::recall::contract::INDEX_REQUIRED.to_string()),
        );
    }
    attach_coverage(&mut detail, config, source, opened, coverage);
    outcome.detail = Some(Value::Object(detail));
    if outcome.code.is_none() {
        outcome.code = Some(crate::recall::contract::INDEX_REQUIRED);
    }
    outcome.status = fulltext::fallback_status(outcome.status, false);
}

/// One source's resolved retrieval path.
#[derive(Debug, Clone, Copy)]
struct Resolution {
    mode: SearchMode,
    /// The default mode needs the index for what was asked (filters or
    /// ordering) and this source has none: answer from the scan, degraded.
    index_required: bool,
}

/// Resolve the mode per source.
///
/// * explicit `exact` / `hybrid` / `legacy` — unchanged.
/// * `auto` with `order`/`group_by_session` — exact (only exact can honour
///   them); without an index the source is `INDEX_REQUIRED`.
/// * `auto` with filters — hybrid; without an index the source is
///   `INDEX_REQUIRED`, because the scan cannot apply the filters.
/// * `auto` with neither — hybrid when the index is readable, otherwise the
///   legacy scan, so an environment without a cache keeps its old behavior.
fn effective_mode(source: &SourceConfig, request: &SearchRequest, ready: bool) -> Resolution {
    if request.mode != SearchMode::Auto {
        return Resolution {
            mode: request.mode,
            index_required: false,
        };
    }
    if !source.kind.is_indexable() {
        // KB keeps ask.py and Archive keeps its generations: no index exists.
        return Resolution {
            mode: SearchMode::Legacy,
            index_required: false,
        };
    }
    if request.exact_hints {
        return Resolution {
            mode: SearchMode::Exact,
            index_required: !ready,
        };
    }
    if request.has_index_filters {
        return Resolution {
            mode: SearchMode::Hybrid,
            index_required: !ready,
        };
    }
    Resolution {
        mode: if ready {
            SearchMode::Hybrid
        } else {
            SearchMode::Legacy
        },
        // A docs/memfiles source without its index is degraded with
        // INDEX_REQUIRED, never silently empty.
        index_required: matches!(
            source.kind,
            SourceKind::Docs | SourceKind::Memfiles | SourceKind::HostInstr
        ) && !ready,
    }
}

/// Exact mode could not use this source's index: the scan answered instead.
/// The degradation is explicit (`status = degraded` + `INDEX_*`), never silent.
///
/// Merge title-channel hits into a scan outcome.
///
/// The scan answers the body for a short-term query; the title hits come from
/// the index's narrow label table. A session the scan already returned keeps
/// its body hit (the label adds no second row), and the merged list follows the
/// request's ordering. Returns how many label hits were appended.
fn merge_title_hits(
    outcome: &mut SourceOutcome,
    title_hits: Vec<SourceHit>,
    request: &SearchRequest,
) -> u64 {
    if title_hits.is_empty() {
        return 0;
    }
    let mut sessions: std::collections::BTreeSet<String> = outcome
        .hits
        .iter()
        .filter_map(|hit| hit.hit.locator.session_id.clone())
        .collect();
    let mut merged = std::mem::take(&mut outcome.hits);
    let before = merged.len();
    for hit in title_hits {
        let Some(session_id) = hit.hit.locator.session_id.clone() else {
            continue;
        };
        if !sessions.insert(session_id) {
            continue;
        }
        merged.push(hit);
    }
    match request.order {
        Order::Newest => merged.sort_by(|left, right| {
            right
                .sort_time
                .cmp(&left.sort_time)
                .then_with(|| left.sort_id.cmp(&right.sort_id))
        }),
        Order::Oldest => merged.sort_by(|left, right| {
            left.sort_time
                .cmp(&right.sort_time)
                .then_with(|| left.sort_id.cmp(&right.sort_id))
        }),
        // The scan's body order is the lexical-window rank; title hits are a
        // supporting signal and stay after it.
        Order::Relevance => {}
    }
    let added = merged.len().saturating_sub(before) as u64;
    outcome.hits = merged;
    added
}

/// Every parsed term is shorter than the trigram minimum. The index cannot
/// answer the body, so the scan fallback is used even when the index is missing
/// or corrupt; the same filters still have to apply in all three states.
fn is_short_term_query(request: &SearchRequest) -> bool {
    let terms = fulltext::parse_terms(&request.query);
    !terms.is_empty() && terms.iter().all(|term| !term.is_long_enough())
}

#[derive(Default)]
struct ShortTermFilter {
    /// Hits the scan returned that the request filters excluded.
    removed: u64,
    /// The scan could not prove a role/kind/session-kind filter for at least
    /// one hit; those hits were discarded rather than returned unfiltered.
    unfiltered: bool,
    /// The query was all-short; used only to name the refusal reason.
    short_query: bool,
}

/// Apply the request filters the legacy scan does not receive.
///
/// `since`/`until` are checked on the hit's `sort_time` (milliseconds), which
/// every provider sets. A body hit must prove every requested metadata
/// filter through source facts or provider-side filtering. Unprovable hits
/// are discarded with a coverage warning. The label channel prefilters its
/// representatives independently.
fn apply_short_term_filters(
    outcome: &mut SourceOutcome,
    request: &SearchRequest,
    short_query: bool,
    metadata_provable: bool,
    sort_time_seconds: bool,
) -> ShortTermFilter {
    let has_metadata_filter = [
        request.roles.as_ref(),
        request.kinds.as_ref(),
        request.session_kinds.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|list| !list.is_empty());
    let mut removed = 0u64;
    let mut unfiltered = false;
    // Device notes use a date at midnight in seconds; every conversation
    // provider stores milliseconds. The caller knows the unit, so no value
    // heuristic can misread an early millisecond timestamp as seconds.
    let as_ms = |ts: i64| {
        if sort_time_seconds {
            ts.saturating_mul(1000)
        } else {
            ts
        }
    };
    outcome.hits.retain(|hit| {
        // DSH directory aliases and WorkBuddy file hints are not row IDs. Indexed requests
        // scope by the session header ID, including when the scan takes over.
        if matches!(
            hit.hit.source_kind.as_str(),
            crate::recall::contract::SOURCE_KIND_DSH
                | crate::recall::contract::SOURCE_KIND_WORKBUDDY
        ) && request
            .session_id
            .as_deref()
            .is_some_and(|id| hit.hit.locator.session_id.as_deref() != Some(id))
        {
            removed += 1;
            return false;
        }
        if has_metadata_filter && !metadata_provable {
            if let Some(meta) = &hit.scan_meta {
                let mut unknown = false;
                if let Some(roles) = request.roles.as_ref().filter(|roles| !roles.is_empty()) {
                    if meta.role.is_empty() {
                        unknown = true;
                    } else if !roles.iter().any(|role| role == meta.role) {
                        removed += 1;
                        return false;
                    }
                }
                if let Some(kinds) = request.kinds.as_ref().filter(|kinds| !kinds.is_empty()) {
                    if meta.kind.is_empty() {
                        unknown = true;
                    } else if !kinds.iter().any(|kind| kind == meta.kind) {
                        removed += 1;
                        return false;
                    }
                }
                if let Some(kinds) = request
                    .session_kinds
                    .as_ref()
                    .filter(|kinds| !kinds.is_empty())
                {
                    if meta.session_kind.is_empty() {
                        unknown = true;
                    } else if !kinds.iter().any(|kind| kind == meta.session_kind) {
                        removed += 1;
                        return false;
                    }
                }
                if unknown {
                    removed += 1;
                    unfiltered = true;
                    return false;
                }
            } else if hit.exact.is_none() {
                // A scan hit with neither source-record metadata nor a title
                // representative cannot prove the filters: refuse it rather
                // than return a hit that may violate them.
                removed += 1;
                unfiltered = true;
                return false;
            }
        }
        let ts = as_ms(hit.sort_time);
        if let Some(since) = request.since_ms {
            if ts <= 0 || ts < since {
                removed += 1;
                return false;
            }
        }
        if let Some(until) = request.until_ms {
            if ts <= 0 || ts >= until {
                removed += 1;
                return false;
            }
        }
        true
    });
    ShortTermFilter {
        removed,
        unfiltered,
        short_query,
    }
}

fn annotate_exact_fallback(
    config: &RecallConfig,
    source: &SourceConfig,
    outcome: &mut SourceOutcome,
    reason: fulltext::query::FallbackReason,
    title_hits: u64,
    filter: ShortTermFilter,
    opened: Option<&Result<fulltext::OpenedIndex, fulltext::IndexState>>,
    coverage: QueryCoverage<'_>,
) {
    let short_terms = reason.code == SHORT_TERMS_FALLBACK;
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut block = serde_json::json!({ "mode": "scan_fallback", "reason": reason.code });
    if let Some(cause) = reason.detail {
        block["cause"] = Value::String(cause);
    }
    if title_hits > 0 {
        // The scan answered the body; these rows came from the narrow session
        // label table (a term shorter than the trigram minimum). Without this
        // key a caller cannot tell the page was extended by the label channel.
        block["title_hits"] = Value::from(title_hits);
        if outcome.status == status::EMPTY {
            // The body scan found nothing but the label channel added a real
            // hit: `empty` with a result row would contradict the page.
            outcome.status = status::OK;
        }
    }
    if reason.title_sessions_scanned > 0 {
        block["title_sessions_scanned"] = Value::from(reason.title_sessions_scanned);
        block["title_sessions"] = Value::from(reason.title_sessions);
    }
    if reason.title_sessions_clipped {
        block["title_sessions_clipped"] = Value::Bool(true);
    }
    if reason.title_scan_clipped {
        block["title_scan_clipped"] = Value::Bool(true);
    }
    if filter.removed > 0 {
        block["filtered_out"] = Value::from(filter.removed);
    }
    let unfiltered_reason = if filter.short_query {
        "short_terms_unfiltered"
    } else {
        "long_terms_unfiltered"
    };
    if filter.unfiltered {
        // A scan body hit cannot be proved against roles/kinds/session kinds;
        // returning it would silently violate the request. Other verified
        // body hits and filtered label representatives may survive.
        block["reason"] = Value::String(unfiltered_reason.to_string());
        block["unfiltered"] = Value::Bool(true);
        block["hint"] = Value::String(if filter.short_query {
            "the legacy scan cannot prove role/kind filters for a term shorter than 3 \
             characters; use a term of at least 3 characters or remove those filters"
                .to_string()
        } else {
            "the legacy scan cannot prove role/kind filters without a readable index; \
             rebuild the index or remove those filters"
                .to_string()
        });
        outcome.error_message = Some(if filter.short_query {
            "short keyword fallback cannot apply role/kind filters; no unfiltered hit is \
             returned; rewrite the query with a term of at least 3 characters or remove the \
             role/kind filters"
                .to_string()
        } else {
            "long keyword fallback cannot apply role/kind filters without a readable index; \
             no unfiltered hit is returned; rebuild the index or remove the role/kind filters"
                .to_string()
        });
        // `partial`/`truncated` are coverage states owned by the scan; this
        // filter may narrow the page but must not erase that coverage signal.
        if outcome.status == status::OK || outcome.status == status::EMPTY {
            outcome.status = status::DEGRADED;
        }
    }
    if outcome.hits.is_empty() && outcome.status == status::OK {
        outcome.status = status::EMPTY;
    }
    detail.insert("exact".into(), block);
    if filter.unfiltered {
        detail.insert(
            "reason".into(),
            Value::String(unfiltered_reason.to_string()),
        );
    } else if !detail.contains_key("reason") {
        detail.insert("reason".into(), Value::String(reason.code.to_string()));
    }
    attach_coverage(&mut detail, config, source, opened, coverage);
    outcome.detail = Some(Value::Object(detail));
    if reason.code == crate::recall::contract::INDEX_REASON_STALE && outcome.code.is_none() {
        outcome.code = Some(crate::recall::contract::INDEX_REASON_STALE);
    }
    outcome.status = fulltext::fallback_status(outcome.status, short_terms);
}

/// Hybrid could not use this source's index: the scan answered instead (the
/// index is missing, stale or unreadable). Explicit, never silent.
fn annotate_hybrid_fallback(
    config: &RecallConfig,
    source: &SourceConfig,
    outcome: &mut SourceOutcome,
    reason: fulltext::query::FallbackReason,
    title_hits: u64,
    filter: ShortTermFilter,
    opened: Option<&Result<fulltext::OpenedIndex, fulltext::IndexState>>,
    coverage: QueryCoverage<'_>,
) {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut block = serde_json::json!({
        "mode": "scan_fallback",
        "semantic": "degraded",
        "reason": reason.code,
    });
    if let Some(cause) = reason.detail {
        block["cause"] = Value::String(cause);
    }
    if title_hits > 0 {
        block["title_hits"] = Value::from(title_hits);
        if outcome.status == status::EMPTY {
            outcome.status = status::OK;
        }
    }
    if reason.title_sessions_scanned > 0 {
        block["title_sessions_scanned"] = Value::from(reason.title_sessions_scanned);
        block["title_sessions"] = Value::from(reason.title_sessions);
    }
    if reason.title_sessions_clipped {
        block["title_sessions_clipped"] = Value::Bool(true);
    }
    if reason.title_scan_clipped {
        block["title_scan_clipped"] = Value::Bool(true);
    }
    if filter.removed > 0 {
        block["filtered_out"] = Value::from(filter.removed);
    }
    let unfiltered_reason = if filter.short_query {
        "short_terms_unfiltered"
    } else {
        "long_terms_unfiltered"
    };
    if filter.unfiltered {
        block["reason"] = Value::String(unfiltered_reason.to_string());
        block["unfiltered"] = Value::Bool(true);
        block["hint"] = Value::String(if filter.short_query {
            "the legacy scan cannot prove role/kind filters for a term shorter than 3 \
             characters; use a term of at least 3 characters or remove those filters"
                .to_string()
        } else {
            "the legacy scan cannot prove role/kind filters without a readable index; \
             rebuild the index or remove those filters"
                .to_string()
        });
        outcome.error_message = Some(if filter.short_query {
            "short keyword fallback cannot apply role/kind filters; no unfiltered hit is \
             returned; rewrite the query with a term of at least 3 characters or remove the \
             role/kind filters"
                .to_string()
        } else {
            "long keyword fallback cannot apply role/kind filters without a readable index; \
             no unfiltered hit is returned; rebuild the index or remove the role/kind filters"
                .to_string()
        });
        if outcome.status == status::OK || outcome.status == status::EMPTY {
            outcome.status = status::DEGRADED;
        }
    }
    if outcome.hits.is_empty() && outcome.status == status::OK {
        outcome.status = status::EMPTY;
    }
    detail.insert("hybrid".into(), block);
    if filter.unfiltered {
        detail.insert(
            "reason".into(),
            Value::String(unfiltered_reason.to_string()),
        );
    } else if !detail.contains_key("reason") {
        detail.insert("reason".into(), Value::String(reason.code.to_string()));
    }
    attach_coverage(&mut detail, config, source, opened, coverage);
    outcome.detail = Some(Value::Object(detail));
    if reason.code == crate::recall::contract::INDEX_REASON_STALE && outcome.code.is_none() {
        outcome.code = Some(crate::recall::contract::INDEX_REASON_STALE);
    }
    outcome.status = fulltext::fallback_status(outcome.status, false);
}

/// KB and Archive keep their own path in hybrid mode; nothing is indexed.
fn annotate_hybrid_direct(outcome: &mut SourceOutcome) {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    detail.insert(
        "hybrid".into(),
        serde_json::json!({
            "mode": "direct",
            "semantic": "not_applicable",
            "reason": "not_indexed",
        }),
    );
    outcome.detail = Some(Value::Object(detail));
}

/// Attach the index coverage to a fallback detail: the index is still readable
/// (that is exactly the case a caller needs to see: how old it is).
///
/// The scan providers write their own `detail.coverage`
/// (`scanned_sessions`/`total_sessions`/`session_filter`). A fallback answer came
/// from the scan, so the two blocks are merged instead of one replacing the
/// other; field names do not collide (`rows`/`sessions` are index-side,
/// `total_sessions` is scan-side).
fn attach_coverage(
    detail: &mut Map<String, Value>,
    config: &RecallConfig,
    source: &SourceConfig,
    opened: Option<&Result<fulltext::OpenedIndex, fulltext::IndexState>>,
    coverage: QueryCoverage<'_>,
) {
    let coverage = match opened {
        Some(Ok(index)) => coverage.with_open(source, index),
        Some(Err(_)) => None,
        None => fulltext::open_for_query_handle(config, source)
            .ok()
            .and_then(|index| coverage.with_open(source, &index)),
    };
    let Some(coverage) = coverage else {
        return;
    };
    match (detail.get_mut("coverage"), coverage) {
        (Some(Value::Object(existing)), Value::Object(index_fields)) => {
            for (key, value) in index_fields {
                existing.insert(key, value);
            }
        }
        (_, coverage) => {
            detail.insert("coverage".into(), coverage);
        }
    }
}

/// Archive keeps its own path in exact mode; nothing is indexed. (KB answers
/// an explicit exact request through `kb_lexical` instead, since S5.1.)
fn annotate_exact_direct(outcome: &mut SourceOutcome) {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    detail.insert(
        "exact".into(),
        serde_json::json!({ "mode": "direct", "reason": "not_indexed" }),
    );
    outcome.detail = Some(Value::Object(detail));
}

/// S5.1: an explicit exact request on KB was answered by the KB's own lexical
/// entry point (`ask.py --bm25`) with the Rust-side whole-term filter. This is
/// neither the indexed exact path nor a scan fallback; `kb_lexical` names the
/// resolved path and is never a request `mode` value.
fn annotate_exact_kb_lexical(outcome: &mut SourceOutcome) {
    let mut detail = match outcome.detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    detail.insert(
        "exact".into(),
        serde_json::json!({ "mode": "kb_lexical", "reason": "not_indexed" }),
    );
    outcome.detail = Some(Value::Object(detail));
}

#[allow(clippy::too_many_arguments)]
fn scan_source(
    config: &RecallConfig,
    source: &SourceConfig,
    terms: &[String],
    request: &SearchRequest,
    options: &SearchOptions,
    domain: DomainSelection<'_>,
    embedding: Option<&crate::recall::semantic::EmbeddingPlan>,
    semantic_query: Option<&crate::recall::semantic::SemanticQuery>,
) -> SourceOutcome {
    if options.strict_snapshot && source.kind == SourceKind::Kb && kb::refuse_strict_snapshot() {
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(
                serde_json::json!({"reason":"strict_snapshot_unsupported_for_managed_kb"}),
            ),
            hits: Vec::new(),
            warnings: Vec::new(),
            side_effects: Vec::new(),
            violations: Vec::new(),
            error_message: Some(
                "Strict snapshots cannot copy a managed knowledge base. Use its read-only reader."
                    .into(),
            ),
        };
    }
    if source.kind == SourceKind::Archive {
        if options.strict_snapshot {
            // Copying an archive root would duplicate every immutable object
            // for a read-only query and still race the collector. Refuse
            // explicitly and copy nothing.
            return SourceOutcome {
                source_id: source.source_id.clone(),
                status: status::UNAVAILABLE,
                code: Some(codes::DB_UNAVAILABLE),
                detail: Some(serde_json::json!({
                    "reason": "strict_snapshot_unsupported_for_archive_root",
                })),
                hits: Vec::new(),
                warnings: Vec::new(),
                error_message: Some(
                    "--strict-snapshot is not supported for archive sources".to_string(),
                ),
                side_effects: Vec::new(),
                violations: Vec::new(),
            };
        }
        return archive::search(&archive::ArchiveRequest {
            source,
            terms,
            query: &request.query,
            budget: &request.budget,
            snippet_bytes: request.snippet_bytes,
            session_id: request.session_id.as_deref(),
            domain,
            read_root: Path::new(&source.root),
            embedding,
            semantic_query,
            related_hops: request.related_hops,
        });
    }
    if !options.strict_snapshot {
        return dispatch(
            config,
            source,
            terms,
            request,
            Path::new(&source.root),
            // D observes the Hermes carrier only; the whole home is never
            // walked (KB/Device/Docs keep their tree window).
            source.kind != SourceKind::Hermes,
            domain,
            embedding,
            semantic_query,
            options,
        );
    }
    if source.kind == SourceKind::Codex {
        // A Codex home also holds `auth.json`, logs and a live append tree:
        // copying it would clone credentials and blow the snapshot ceilings.
        // Refuse explicitly and copy nothing.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_codex_home",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some("--strict-snapshot is not supported for codex sources".to_string()),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if source.kind == SourceKind::ClaudeCode {
        // Claude Code transcripts are live append files; copying a projects
        // tree would freeze a half-written line into the snapshot.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_claude_code_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "--strict-snapshot is not supported for claude_code sources".to_string(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if source.kind == SourceKind::Dsh {
        // DSH session logs are live frame-append files; a copy could freeze a
        // torn frame into the snapshot.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_dsh_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some("--strict-snapshot is not supported for dsh sources".to_string()),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if source.kind == SourceKind::Workbuddy {
        // WorkBuddy transcripts are live append files; copying the projects
        // tree could freeze a half-written line into the snapshot.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_workbuddy_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "--strict-snapshot is not supported for workbuddy sources".to_string(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if source.kind == SourceKind::Memfiles {
        // A memfiles root is a common ancestor (`~/.config`); copying it would
        // clone unrelated configuration. The scan reads only allow-listed files.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_memfiles_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "--strict-snapshot is not supported for memfiles sources".to_string(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    if source.kind == SourceKind::HostInstr {
        // The host configuration directory also holds credentials; the scan
        // reads only the configuration and the files it names.
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNAVAILABLE,
            code: Some(codes::DB_UNAVAILABLE),
            detail: Some(serde_json::json!({
                "reason": "strict_snapshot_unsupported_for_host_instr_root",
            })),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "--strict-snapshot is not supported for host_instr sources".to_string(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }
    let snapshot = match StrictSnapshot::create(Path::new(&source.root)) {
        Ok(snapshot) => snapshot,
        Err(reason) => {
            let mut detail = Map::new();
            detail.insert(
                "reason".into(),
                Value::String("strict_snapshot_unavailable".to_string()),
            );
            return SourceOutcome {
                source_id: source.source_id.clone(),
                status: status::UNAVAILABLE,
                code: Some(codes::DB_UNAVAILABLE),
                detail: Some(Value::Object(detail)),
                hits: Vec::new(),
                warnings: Vec::new(),
                error_message: Some(format!(
                    "--strict-snapshot could not copy the source root: {reason}"
                )),
                side_effects: Vec::new(),
                violations: Vec::new(),
            };
        }
    };
    // Originals are never opened: no observed-root window is reported.
    dispatch(
        config,
        source,
        terms,
        request,
        snapshot.path(),
        false,
        domain,
        embedding,
        semantic_query,
        options,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    config: &RecallConfig,
    source: &SourceConfig,
    terms: &[String],
    request: &SearchRequest,
    read_root: &Path,
    observe_root: bool,
    domain: DomainSelection<'_>,
    embedding: Option<&crate::recall::semantic::EmbeddingPlan>,
    semantic_query: Option<&crate::recall::semantic::SemanticQuery>,
    options: &SearchOptions,
) -> SourceOutcome {
    match source.kind {
        SourceKind::Archive => archive::search(&archive::ArchiveRequest {
            source,
            terms,
            query: &request.query,
            budget: &request.budget,
            snippet_bytes: request.snippet_bytes,
            session_id: request.session_id.as_deref(),
            domain,
            read_root,
            embedding,
            semantic_query,
            related_hops: request.related_hops,
        }),
        SourceKind::Opencode => opencode::search_at(
            source,
            terms,
            &request.budget,
            request.snippet_bytes,
            request.session_id.as_deref(),
            read_root,
            observe_root,
        ),
        SourceKind::Codex => codex::search_at(
            source,
            terms,
            &request.budget,
            request.snippet_bytes,
            request.session_id.as_deref(),
            read_root,
        ),
        SourceKind::ClaudeCode => claude_code::search_at(
            source,
            terms,
            &request.budget,
            request.snippet_bytes,
            request.session_id.as_deref(),
            read_root,
        ),
        SourceKind::Dsh => dsh::search_at(
            source,
            terms,
            &request.budget,
            request.snippet_bytes,
            request.session_id.as_deref(),
            read_root,
        ),
        SourceKind::Workbuddy => workbuddy::search_rows(
            source,
            terms,
            &request.budget,
            request.snippet_bytes,
            request.session_id.as_deref(),
            read_root,
            request.mode == SearchMode::Exact,
        ),
        SourceKind::Docs => {
            if request.session_id.is_some() {
                return session_filter_not_applicable(source);
            }
            docs::search(&docs::DocsRequest {
                source,
                terms,
                budget: &request.budget,
                snippet_bytes: request.snippet_bytes,
                read_root,
                observe_root,
                files: None,
                max_file_bytes: None,
                file_set: None,
                file_detail: None,
            })
        }
        SourceKind::Memfiles => {
            if request.session_id.is_some() {
                return session_filter_not_applicable(source);
            }
            let set = match memfiles::expand(source) {
                Ok(set) if !set.is_empty() => set,
                Ok(set) => return memfiles_unavailable(source, Some(&set), None),
                Err(error) => return memfiles_unavailable(source, None, Some(error)),
            };
            // A memfiles root is a shared directory such as `~/.config`; other
            // host writes there are normal, so no observed-root window.
            docs::search(&docs::DocsRequest {
                source,
                terms,
                budget: &request.budget,
                snippet_bytes: request.snippet_bytes,
                read_root,
                observe_root: false,
                files: Some(&set.files),
                max_file_bytes: Some(memfiles::MAX_FILE_BYTES),
                file_set: Some(&set),
                file_detail: None,
            })
        }
        SourceKind::HostInstr => {
            if request.session_id.is_some() {
                return session_filter_not_applicable(source);
            }
            let resolution = match host_instr::resolve(source) {
                Ok(resolution) if !resolution.is_empty() => resolution,
                Ok(resolution) => {
                    return host_instr_unavailable(
                        source,
                        Some(&resolution),
                        None,
                        host_instr::CODE_NO_FILES,
                    )
                }
                Err(error) => {
                    return host_instr_unavailable(source, None, Some(&error), error.code)
                }
            };
            // The configuration directory is shared with other host writes, so
            // no observed-root window is opened.
            let detail = resolution.detail();
            docs::search(&docs::DocsRequest {
                source,
                terms,
                budget: &request.budget,
                snippet_bytes: request.snippet_bytes,
                read_root,
                observe_root: false,
                files: Some(&resolution.files),
                max_file_bytes: Some(memfiles::MAX_FILE_BYTES),
                file_set: None,
                file_detail: Some(&detail),
            })
        }
        SourceKind::Hermes => hermes::search_at(
            source,
            terms,
            &request.budget,
            request.snippet_bytes,
            hermes::ScanFilters {
                session_id: request.session_id.as_deref(),
                since_ms: request.since_ms,
                until_ms: request.until_ms,
                roles: request.roles.as_deref(),
                kinds: request.kinds.as_deref(),
                session_kinds: request.session_kinds.as_deref(),
            },
            read_root,
            observe_root,
        ),
        SourceKind::Kb | SourceKind::Device => {
            if request.session_id.is_some() {
                return session_filter_not_applicable(source);
            }
            match source.kind {
                SourceKind::Kb => kb::search(&kb::KbRequest {
                    source,
                    interpreter: &config.interpreter.kb,
                    query: &request.query,
                    budget: &request.budget,
                    snippet_bytes: request.snippet_bytes,
                    read_root,
                    observe_root,
                    // S5.1: only an explicit `mode:"exact"` turns into
                    // `--bm25` + whole-term filtering; default/auto, hybrid
                    // and legacy keep the dense/hybrid child call.
                    exact_terms: if request.mode == SearchMode::Exact {
                        Some(terms)
                    } else {
                        None
                    },
                    // Stage 7 §C: frozen time decay belongs to the eval path
                    // only; ordinary searches keep the child's own clock.
                    frozen_decay: if options.eval_freeze_decay {
                        Some(crate::recall::contract::KB_EVAL_FROZEN_DECAY)
                    } else {
                        None
                    },
                }),
                _ => device::search(&device::DeviceRequest {
                    source,
                    terms,
                    budget: &request.budget,
                    snippet_bytes: request.snippet_bytes,
                    read_root,
                    observe_root,
                }),
            }
        }
    }
}

/// A non-session source cannot satisfy a `session_id` filter. It reports
/// `empty` (exit 0) with a machine-readable reason instead of `unsupported`,
/// which would turn every normal filtered query into a degraded exit code.
fn session_filter_not_applicable(source: &SourceConfig) -> SourceOutcome {
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status::EMPTY,
        code: None,
        detail: Some(serde_json::json!({
            "reason": "session_filter_not_applicable",
        })),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: None,
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

/// The explicit file allow-list currently yields nothing readable. The source
/// is `unavailable` (never a silent empty result) and every other source keeps
/// answering.
fn memfiles_unavailable(
    source: &SourceConfig,
    set: Option<&memfiles::FileSet>,
    error: Option<std::io::Error>,
) -> SourceOutcome {
    let mut detail = match set {
        Some(set) => {
            let mut detail = set.detail();
            detail.insert(
                "reason".into(),
                Value::String("no_files_matched".to_string()),
            );
            detail
        }
        None => {
            let mut detail = Map::new();
            detail.insert(
                "reason".into(),
                Value::String("allow_list_unreadable".to_string()),
            );
            detail
        }
    };
    if let Some(error) = &error {
        detail.insert("io_error".into(), Value::String(error.kind().to_string()));
    }
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status::UNAVAILABLE,
        code: Some(codes::SOURCE_ROOT_INVALID),
        detail: Some(Value::Object(detail)),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(match error {
            Some(error) => format!("memfiles allow-list cannot be read: {error}"),
            None => "memfiles allow-list matched no readable file".to_string(),
        }),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

/// The host configuration cannot name a readable file set. `code` separates
/// "not configured", "key missing/invalid", "configured but all files missing"
/// and "host not implemented"; every other source keeps answering.
fn host_instr_unavailable(
    source: &SourceConfig,
    resolution: Option<&host_instr::Resolution>,
    error: Option<&host_instr::ResolveError>,
    code: &'static str,
) -> SourceOutcome {
    let mut detail = match (resolution, error) {
        (Some(resolution), _) => resolution.detail(),
        (None, Some(error)) => error.detail.clone(),
        (None, None) => Map::new(),
    };
    if !detail.contains_key("host") {
        detail.insert(
            "host".into(),
            Value::String(
                source
                    .host
                    .clone()
                    .unwrap_or_else(|| host_instr::HOST_OPENCODE.to_string()),
            ),
        );
    }
    if !detail.contains_key("config_file") {
        let name = source
            .config_path
            .as_deref()
            .map(std::path::Path::new)
            .and_then(std::path::Path::file_name)
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        detail.insert("config_file".into(), Value::String(name));
    }
    detail.insert(
        "reason".into(),
        Value::String(
            match code {
                host_instr::CODE_CONFIG_NOT_FOUND => "config_not_found",
                host_instr::CODE_CONFIG_UNREADABLE => "config_unreadable",
                host_instr::CODE_CONFIG_PARSE_ERROR => "config_parse_error",
                host_instr::CODE_KEY_MISSING => "key_missing",
                host_instr::CODE_KEY_INVALID => "key_invalid",
                host_instr::CODE_UNSUPPORTED_HOST => "unsupported_host",
                host_instr::CODE_PATTERN_INVALID => "pattern_invalid",
                _ => "no_files",
            }
            .to_string(),
        ),
    );
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status::UNAVAILABLE,
        code: Some(code),
        detail: Some(Value::Object(detail)),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(match error {
            Some(error) => format!("host_instr configuration: {}", error.message),
            None => "host_instr configuration names no readable file".to_string(),
        }),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

fn build_result(
    outcome: &SourceOutcome,
    rank: usize,
    redactor: &crate::recall::fulltext::redact::Redactor,
) -> SearchResult {
    let hit: &SourceHit = &outcome.hits[rank];
    let (title, _) = redactor.redact(&hit.title);
    let (snippet, _) = redactor.redact(&hit.snippet);
    let related: Vec<crate::recall::graph::RelatedItem> = hit
        .related
        .iter()
        .map(|item| {
            let mut item = item.clone();
            item.title = redactor.redact(&item.title).0.into_owned();
            item
        })
        .collect();
    let (timestamp, role, kind, session_kind, session_hits, channels, origin) = match &hit.exact {
        Some(exact) => (
            timestamp_label(exact.timestamp_ms),
            Some(exact.role.clone()),
            Some(exact.kind.clone()),
            Some(exact.session_kind.clone()),
            exact.session_hits,
            exact
                .channels
                .as_ref()
                .map(|channels| channels.iter().map(|c| c.to_string()).collect()),
            exact.origin,
        ),
        None => {
            // A proven body match can replace the title representative.
            // Keep its source facts visible on exact scans without claiming
            // indexed channels.
            let facts = hit.scan_meta.as_ref().filter(|_| {
                outcome.detail.as_ref().is_some_and(|detail| {
                    detail.get("resolved_mode").and_then(Value::as_str) == Some("exact")
                })
            });
            let known = |value: &str| (!value.is_empty()).then(|| value.to_owned());
            // Only these body scanners store the original record time in
            // milliseconds (zero if absent). Other adapters may rank by file,
            // session or document time, which cannot date a conversation turn.
            let event_time = match hit.hit.source_kind.as_str() {
                crate::recall::contract::SOURCE_KIND_DSH
                | crate::recall::contract::SOURCE_KIND_CODEX
                | crate::recall::contract::SOURCE_KIND_CLAUDE_CODE
                    if facts.is_some_and(|m| !m.role.is_empty() && !m.kind.is_empty()) =>
                {
                    timestamp_label(hit.sort_time)
                }
                _ => None,
            };
            (
                event_time,
                facts.and_then(|m| known(m.role)),
                facts.and_then(|m| known(m.kind)),
                facts.and_then(|m| known(m.session_kind)),
                None,
                None,
                None,
            )
        }
    };
    let deleted_at = hit
        .hit
        .locator
        .archive_fallback
        .as_ref()
        .and_then(|archive| archive.deleted_at_ms)
        .and_then(timestamp_label);
    SearchResult {
        hit_id: hit_id(&hit.hit),
        source_id: hit.hit.source_id.clone(),
        source_kind: hit.hit.source_kind.clone(),
        title: title.into_owned(),
        snippet: snippet.into_owned(),
        snippet_truncated: hit.snippet_truncated,
        score: hit.score,
        score_kind: hit.score_kind,
        rank_basis: hit.rank_basis,
        source_rank: rank + 1,
        reference: hit.hit.clone(),
        related,
        timestamp,
        role,
        kind,
        session_kind,
        session_hits,
        channels,
        origin,
        deleted_at,
    }
}

/// Milliseconds since the epoch as an RFC3339 UTC string; `None` for "unknown".
fn timestamp_label(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|stamp| stamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

pub(crate) fn reject_unknown(
    map: &Map<String, Value>,
    allowed: &[&str],
    parent: &str,
    root: Option<&Map<String, Value>>,
) -> Result<(), RecallError> {
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        let path = if parent.is_empty() {
            key.clone()
        } else {
            format!("{parent}.{key}")
        };
        let corrected = root.map(|root| corrected_request(root, parent, key));
        return Err(RecallError::invalid(
            &path,
            "unknown_key",
            crate::call_surface::unknown_key_message(&path, allowed, corrected.as_deref()),
        ));
    }
    Ok(())
}

/// The request with the offending key removed, so the caller can retry a
/// literal JSON document instead of translating a key list by hand.
fn corrected_request(root: &Map<String, Value>, parent: &str, key: &str) -> String {
    let mut corrected = root.clone();
    if parent.is_empty() {
        corrected.remove(key);
    } else if let Some(Value::Object(inner)) = corrected.get_mut(parent) {
        inner.remove(key);
    }
    Value::Object(corrected).to_string()
}

fn require<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Value, RecallError> {
    map.get(key).ok_or_else(|| {
        RecallError::invalid(
            key,
            "missing_key",
            crate::call_surface::required_key_message(key),
        )
    })
}

pub(crate) fn invalid_type(path: &str, expected: &str) -> RecallError {
    RecallError::invalid(path, "invalid_type", format!("{path} must be {expected}"))
}

fn integer_in_range(value: &Value, min: i64, max: i64) -> Option<usize> {
    let number = value.as_i64()?;
    if number < min || number > max {
        return None;
    }
    usize::try_from(number).ok()
}

pub(crate) fn checked_integer(
    value: &Value,
    path: &str,
    min: i64,
    max: i64,
) -> Result<usize, RecallError> {
    integer_in_range(value, min, max).ok_or_else(|| {
        RecallError::invalid(
            path,
            "out_of_range",
            format!("{path} must be an integer in {min}..={max}"),
        )
    })
}
