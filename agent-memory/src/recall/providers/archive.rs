//! Archive provider (P1): read-only lexical recall over committed capture
//! records.
//!
//! # What is searched
//!
//! Only capture facts are read: committed manifests (`archive/manifests/`) and
//! immutable content-addressed objects (`archive/objects/<aa>/<bb>/<sha256>`).
//! This provider never captures, never writes a manifest, never calls
//! `capture_source` / `write_rollout` and never acquires the capture lock.
//!
//! Evidence selection mirrors the derived replay: a whole-file or compressed
//! source is represented by its **last** manifest (a full capture is a
//! replacement), every other source by the manifests of its **current capture
//! generation**. Superseded generations stay on disk but are not searched, so a
//! forced recapture cannot surface both copies as separate hits.
//!
//! # Identity
//!
//! `rel_path` is the real object address
//! (`archive/objects/<aa>/<bb>/<object sha256>`) and the locator carries only
//! `record_sha256` + the projection offset. `capture_id` and `generation` are
//! never part of `hit_id`, so the same content captured twice yields the same
//! `hit_id` and the same `range_sha256`. The projection is the **decoded**
//! record (`.jsonl.zst` objects store the decompressed bytes), so a plain and a
//! compressed carrier of the same content share one identity and one readback
//! baseline.
//!
//! # Access
//!
//! Only Archive records participate in the access-label predicate: a record is
//! readable iff its label set is non-empty and contains the effective domain.
//! Empty labels fail closed. A source whose every record is rejected reports
//! `unavailable` with `DOMAIN_DENIED` / `DOMAIN_UNREACHABLE`, never a healthy
//! empty result. Live sources (KB / device / OpenCode / Codex) are unaffected by
//! this predicate.

use crate::archive::{
    hex_sha256, AccessUnit, Archive, ArchiveError, Manifest, ManifestRecord,
    ATTACHMENT_SOURCE_KIND, AUTHORIZE_BATCH_MAX,
};
use crate::recall::budget::Budget;
use crate::recall::config::SourceConfig;
use crate::recall::contract::{
    codes, status, RANK_BASIS_LEXICAL_WINDOW, RANK_BASIS_SEMANTIC_BONUS, SCHEMA_ARCHIVE_RECORD_V1,
    SCORE_KIND_NONE, SCORE_KIND_SEMANTIC_BONUS, SOURCE_KIND_ARCHIVE,
};
use crate::recall::domain::{classify_access, AccessDecision};
use crate::recall::graph::{self, RelatedItem, SourceGraph};
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::providers::{rank_hits, SourceHit, SourceOutcome};
use crate::recall::refs::{hit_id, Fingerprint, HitRef, Locator};
use crate::recall::semantic::embed::{EmbeddingPlan, SemanticQuery, SemanticState};
use crate::recall::semantic::index::{self as semantic_index, SemanticIndex};
use crate::recall::semantic::units::{extract as extract_units, normalize_unit_text, unit_sha256};
use crate::recall::text::{fold_ascii, lexical_match, snippet};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

pub const OBJECTS_PREFIX: &str = "archive/objects";

/// Derived session-mapping states. `unmapped` is a first-class answer: an
/// unknown mapping is never guessed from the file name or the newest session.
pub const SESSION_MAPPING_OK: &str = "ok";
pub const SESSION_MAPPING_ABSENT: &str = "absent";
pub const SESSION_MAPPING_IDENTITY_MISMATCH: &str = "identity_mismatch";
pub const SESSION_MAPPING_UNREADABLE: &str = "unreadable";
/// The derived index is readable but its frozen access labels do not contain the
/// effective domain. A mapping (like a vector) from another domain is never used.
pub const SESSION_MAPPING_ACCESS_MISMATCH: &str = "access_mismatch";

/// `request > configuration > default`, resolved by the caller.
#[derive(Debug, Clone, Copy)]
pub struct DomainSelection<'a> {
    pub effective: &'a str,
    pub explicit: bool,
}

pub struct ArchiveRequest<'a> {
    pub source: &'a SourceConfig,
    pub terms: &'a [String],
    /// Original query text, used only to embed the query when a semantic
    /// generation is configured and valid.
    pub query: &'a str,
    pub budget: &'a Budget,
    pub snippet_bytes: usize,
    pub session_id: Option<&'a str>,
    pub domain: DomainSelection<'a>,
    pub read_root: &'a Path,
    /// `Some` when the configuration carries an embedding spec. `None` keeps the
    /// P1 lexical-only path byte-identical.
    pub embedding: Option<&'a EmbeddingPlan>,
    /// The request's shared embedding query. When present it is reused instead
    /// of embedding the query text again (one subprocess/HTTP call per request).
    pub semantic_query: Option<&'a SemanticQuery>,
    /// P4: `Some(1..=2)` asks for bounded `next`-edge expansion of every hit.
    /// `None` keeps the P3 response byte-identical (no `related` key at all).
    pub related_hops: Option<usize>,
}

use crate::recall::semantic::relevance::{
    ARCHIVE_RELEVANCE_VERSION, LEXICAL_ACCEPT_COVERAGE, LEXICAL_ACCEPT_DISTINCT, LEXICAL_BONUS,
    SCORE_FUSION, SEMANTIC_ACCEPT_SIMILARITY, SEMANTIC_MAX_CANDIDATES, SEMANTIC_SUPPORT_SIMILARITY,
    SEMANTIC_SUPPORT_UNITS, SEMANTIC_TURN_MAX_SIMILARITY, TURN_AGGREGATION_BONUS,
};

/// Lexical coverage of a hit (0–1). Single-term queries are either matched or not.
fn lexical_coverage(distinct_terms: usize, query_terms: usize) -> f64 {
    if query_terms == 0 {
        return 0.0;
    }
    (distinct_terms as f64 / query_terms as f64).clamp(0.0, 1.0)
}

fn lexical_accepts(distinct_terms: usize, query_terms: usize) -> bool {
    if query_terms <= 1 {
        return distinct_terms >= 1;
    }
    distinct_terms >= LEXICAL_ACCEPT_DISTINCT
        && lexical_coverage(distinct_terms, query_terms) >= LEXICAL_ACCEPT_COVERAGE
}

/// A rejected Archive provider open: the frozen `(status, code)` triple plus a
/// machine-readable reason.
#[derive(Debug, Clone)]
pub(crate) struct ArchiveFailure {
    pub status: &'static str,
    pub code: &'static str,
    pub reason: &'static str,
    pub message: String,
}

/// One committed capture record selected as evidence.
#[derive(Debug, Clone)]
pub(crate) struct Unit {
    /// Physical source path recorded by the collector (a capture fact).
    pub source: String,
    pub provider: String,
    pub captured_at_ms: i64,
    /// Capture that committed this record reference. It is the
    /// `RecordRef::capture_id` the content-verified record decision takes
    /// (`W1-F27`), never a guess from the source path.
    pub capture_id: String,
    pub record: ManifestRecord,
    pub carrier_size: Option<u64>,
    /// Ordering key inside one source: source byte offset, then record seq.
    pub order: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Bytes,
    Time,
}

// ---------------------------------------------------------------------------
// Open / read helpers shared with `memory_read`
// ---------------------------------------------------------------------------

pub(crate) fn open(read_root: &Path) -> Result<Archive, ArchiveFailure> {
    let archive = Archive::open(read_root).map_err(|error| match error {
        ArchiveError::NotInitialized(_) => ArchiveFailure {
            status: status::UNAVAILABLE,
            code: codes::SOURCE_ROOT_INVALID,
            reason: "archive_root_not_initialized",
            message: "archive root is not initialized (state/schema.json is missing)".to_string(),
        },
        other => ArchiveFailure {
            status: status::UNAVAILABLE,
            code: codes::DB_UNAVAILABLE,
            reason: "archive_root_unreadable",
            message: format!("archive root cannot be opened: {other}"),
        },
    })?;
    let schema = archive.schema().map_err(|error| ArchiveFailure {
        status: status::UNAVAILABLE,
        code: codes::SCHEMA_UNSUPPORTED,
        reason: "archive_schema_unreadable",
        message: format!("archive state/schema.json cannot be read: {error}"),
    })?;
    // Generation mismatch is explicit: an archive written by another schema or
    // derived model generation is not silently read with the current rules.
    if schema.schema_version != crate::archive::ARCHIVE_SCHEMA_VERSION {
        return Err(ArchiveFailure {
            status: status::UNAVAILABLE,
            code: codes::SCHEMA_UNSUPPORTED,
            reason: "archive_schema_generation_mismatch",
            message: format!(
                "archive schema_version {} is not supported (expected {})",
                schema.schema_version,
                crate::archive::ARCHIVE_SCHEMA_VERSION
            ),
        });
    }
    if schema.derived.model_version != crate::archive::DERIVED_MODEL_VERSION {
        return Err(ArchiveFailure {
            status: status::UNAVAILABLE,
            code: codes::SCHEMA_UNSUPPORTED,
            reason: "archive_derived_generation_mismatch",
            message: format!(
                "archive derived model_version {} is not supported (expected {})",
                schema.derived.model_version,
                crate::archive::DERIVED_MODEL_VERSION
            ),
        });
    }
    Ok(archive)
}

pub(crate) fn units(archive: &Archive) -> Result<Vec<Unit>, ArchiveError> {
    let manifests = archive.manifests()?;
    Ok(load_units(&manifests))
}

/// Select the evidence units from one committed-manifest snapshot.
pub(crate) fn load_units(manifests: &[Manifest]) -> Vec<Unit> {
    let mut groups: BTreeMap<String, Vec<&Manifest>> = BTreeMap::new();
    for manifest in manifests {
        // Attachment manifests are attachment evidence units, not captures of a
        // session source; they are not part of the recall corpus.
        if manifest.source.kind == ATTACHMENT_SOURCE_KIND {
            continue;
        }
        groups
            .entry(manifest.source.path.clone())
            .or_default()
            .push(manifest);
    }

    let mut out: Vec<Unit> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (source, group) in groups {
        let last = *group.last().expect("non-empty group");
        let kind = last.source.kind.clone();
        let selected: Vec<&Manifest> = if kind == "whole_file" || kind == "compressed_jsonl_file" {
            vec![last]
        } else {
            let generation = group
                .iter()
                .map(|manifest| manifest.source.generation)
                .max()
                .unwrap_or(1);
            group
                .iter()
                .filter(|manifest| manifest.source.generation == generation)
                .copied()
                .collect()
        };
        let mut source_units: Vec<Unit> = Vec::new();
        for manifest in selected {
            for record in &manifest.records {
                // One record content is one corpus unit per physical source,
                // even when a later manifest re-references it.
                if !seen.insert((source.clone(), record.sha256.clone())) {
                    continue;
                }
                source_units.push(Unit {
                    source: source.clone(),
                    provider: manifest.provider.clone(),
                    captured_at_ms: manifest.captured_at_ms,
                    capture_id: manifest.capture_id.clone(),
                    record: record.clone(),
                    carrier_size: manifest
                        .objects
                        .iter()
                        .find(|o| o.sha256 == record.object)
                        .map(|o| o.bytes),
                    order: record.source_offset.unwrap_or(record.offset),
                });
            }
        }
        source_units.sort_by(|a, b| {
            a.order
                .cmp(&b.order)
                .then_with(|| a.record.seq.cmp(&b.record.seq))
        });
        out.extend(source_units);
    }
    out
}

/// Strictest per-object access intersection over **all** committed manifests.
///
/// This is the same predicate as `Archive::object_accessible` (a domain must
/// appear in every reference; an empty label set or an unreferenced object is
/// unreadable), computed once from the manifest snapshot a caller already holds
/// instead of re-listing the manifests for every object read.
pub(crate) fn object_access(manifests: &[Manifest]) -> BTreeMap<String, BTreeSet<String>> {
    intersect_objects(manifests.iter().flat_map(|manifest| &manifest.objects))
}

pub(crate) fn intersect_objects<'a>(
    objects: impl Iterator<Item = &'a crate::archive::ManifestObject>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut map: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();
    for object in objects {
        let entry = map.entry(object.sha256.clone()).or_insert_with(|| {
            if object.access.is_empty() {
                None
            } else {
                Some(object.access.iter().cloned().collect())
            }
        });
        // `or_insert_with` already consumed this reference for a new entry;
        // every later reference narrows the intersection.
        if let Some(existing) = entry.as_mut() {
            if object.access.is_empty() {
                *entry = None;
                continue;
            }
            existing.retain(|label| object.access.iter().any(|value| value == label));
            if existing.is_empty() {
                *entry = None;
            }
        }
    }
    map.into_iter()
        .filter_map(|(sha, labels)| labels.map(|labels| (sha, labels)))
        .collect()
}

/// `archive/objects/<aa>/<bb>/<sha256>` for a real content address.
pub(crate) fn object_rel_path(object_sha256: &str) -> Option<String> {
    if !is_sha256(object_sha256) {
        return None;
    }
    Some(format!(
        "{OBJECTS_PREFIX}/{}/{}/{}",
        &object_sha256[0..2],
        &object_sha256[2..4],
        object_sha256
    ))
}

/// Inverse of [`object_rel_path`]: only the exact real object address parses.
pub(crate) fn object_sha_from_rel_path(rel_path: &str) -> Option<String> {
    let rest = rel_path.strip_prefix(OBJECTS_PREFIX)?.strip_prefix('/')?;
    let mut parts = rest.split('/');
    let aa = parts.next()?;
    let bb = parts.next()?;
    let sha = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !is_sha256(sha) || aa != &sha[0..2] || bb != &sha[2..4] {
        return None;
    }
    Some(sha.to_string())
}

/// Searchable projection of one committed record: the **decoded** record bytes
/// as UTF-8 (a `.jsonl.zst` object already holds decompressed bytes) with
/// trailing CR/LF removed. `None` means the record is not projectedable (not
/// UTF-8, or blank) and is counted, never turned into an unreadable hit.
pub(crate) fn project_record(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// Bounded variant for callers that enforce their own per-request budget
/// (`MEDIUM 7` blind audit, round 2 — the readback cache admits entries
/// against its remaining budget instead of a fixed per-object maximum).
pub(crate) fn read_object_bounded(
    archive: &Archive,
    domain: &str,
    object_sha256: &str,
    max_decoded_bytes: u64,
) -> Result<Vec<u8>, ArchiveError> {
    archive
        .reader(domain)
        .read_object_bounded(object_sha256, Some(max_decoded_bytes))
}

pub(crate) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// ---------------------------------------------------------------------------
// Derived session mapping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SessionMap {
    pub status: &'static str,
    pub generation: Option<u64>,
    /// Source path -> derived session id. `None` is `unmapped` and is never
    /// replaced by a guess.
    pub by_source: BTreeMap<String, Option<String>>,
}

impl SessionMap {
    fn absent() -> Self {
        SessionMap {
            status: SESSION_MAPPING_ABSENT,
            generation: None,
            by_source: BTreeMap::new(),
        }
    }

    pub(crate) fn session_for(&self, source: &str) -> Option<&str> {
        if self.status != SESSION_MAPPING_OK {
            return None;
        }
        self.by_source.get(source)?.as_deref()
    }
}

/// Read the derived retrieval index of the current replay generation.
///
/// Session ownership is a derived fact: when the index was built by another
/// parser generation, another unit parser, another replay identity or with access
/// labels that do not contain the effective domain, the mapping is an explicit
/// mismatch (`identity_mismatch` / `access_mismatch`), not silently reused.
/// Unknown mappings stay `unmapped`.
#[allow(dead_code)]
pub(crate) fn session_map(read_root: &Path, domain: &str) -> SessionMap {
    match read_derived_state(read_root) {
        DerivedStateRead::Absent => SessionMap::absent(),
        DerivedStateRead::Unreadable => SessionMap {
            status: SESSION_MAPPING_UNREADABLE,
            generation: None,
            by_source: BTreeMap::new(),
        },
        DerivedStateRead::Parsed(state) => session_map_from_state(read_root, domain, &state),
    }
}

/// One read of `derived/state.json`, shared by the session map and the
/// semantic loader in a single Archive query.
pub(crate) enum DerivedStateRead {
    Absent,
    Unreadable,
    Parsed(Value),
}

pub(crate) fn read_derived_state(read_root: &Path) -> DerivedStateRead {
    match crate::replay::read_contained_regular_file(read_root, &["derived", "state.json"]) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(state) => DerivedStateRead::Parsed(state),
            Err(_) => DerivedStateRead::Unreadable,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DerivedStateRead::Absent,
        Err(_) => DerivedStateRead::Unreadable,
    }
}

/// [`session_map`] from an already-parsed `derived/state.json`, retrying once
/// from fresh disk state if a concurrent revision switch moved or superseded
/// `retrieval/index.json`.
pub(crate) fn session_map_from_state(read_root: &Path, domain: &str, state: &Value) -> SessionMap {
    session_map_from_state_inner(read_root, domain, state, true)
}

fn session_map_from_state_once(read_root: &Path, domain: &str, state: &Value) -> SessionMap {
    session_map_from_state_inner(read_root, domain, state, false)
}

fn read_derived_state_json(read_root: &Path) -> Option<Value> {
    match read_derived_state(read_root) {
        DerivedStateRead::Parsed(state) => Some(state),
        _ => None,
    }
}

fn session_map_from_state_inner(
    read_root: &Path,
    domain: &str,
    state: &Value,
    allow_retry: bool,
) -> SessionMap {
    let Some(generations) = state.get("generations").and_then(Value::as_array) else {
        return SessionMap::absent();
    };

    let Some(generation) = generations.iter().max_by_key(|generation| {
        generation
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }) else {
        return SessionMap::absent();
    };
    let number = generation.get("generation").and_then(Value::as_u64);
    // An interrupted rebuild denies reads; its mapping is not a current fact.
    if generation.get("status").and_then(Value::as_str) == Some("rebuilding") {
        return SessionMap {
            status: SESSION_MAPPING_UNREADABLE,
            generation: number,
            by_source: BTreeMap::new(),
        };
    }
    let current = crate::replay::ReplayIdentity::current();
    let identity_ok = generation
        .get("identity")
        .and_then(|identity| {
            serde_json::from_value::<crate::replay::ReplayIdentity>(identity.clone()).ok()
        })
        .map(|identity| identity == current)
        .unwrap_or(false);
    if !identity_ok {
        return SessionMap {
            status: SESSION_MAPPING_IDENTITY_MISMATCH,
            generation: number,
            by_source: BTreeMap::new(),
        };
    }
    let Some(number) = number else {
        return SessionMap::absent();
    };
    let index_relative = generation
        .get("retrieval")
        .and_then(|retrieval| retrieval.get("path"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| crate::recall::semantic::index::retrieval_index_rel(number));
    let expected_sha = crate::recall::semantic::index::generation_index_sha(generation);
    let Ok((storage_dir, segments)) =
        crate::recall::semantic::index::parse_derived_retrieval_segments(
            &index_relative,
            number,
            "retrieval/index.json",
        )
    else {
        return SessionMap {
            status: SESSION_MAPPING_UNREADABLE,
            generation: Some(number),
            by_source: BTreeMap::new(),
        };
    };
    let revised = crate::recall::semantic::index::is_revised_storage_dir(storage_dir, number);
    let raw = match crate::replay::read_contained_regular_file(read_root, &segments) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if allow_retry {
                if let Some(fresh_state) = read_derived_state_json(read_root) {
                    return session_map_from_state_once(read_root, domain, &fresh_state);
                }
            }
            return SessionMap {
                status: SESSION_MAPPING_ABSENT,
                generation: Some(number),
                by_source: BTreeMap::new(),
            };
        }
        Err(_) => {
            return SessionMap {
                status: SESSION_MAPPING_UNREADABLE,
                generation: Some(number),
                by_source: BTreeMap::new(),
            }
        }
    };
    let index: Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(_) => {
            return SessionMap {
                status: SESSION_MAPPING_UNREADABLE,
                generation: Some(number),
                by_source: BTreeMap::new(),
            }
        }
    };
    // N4: the mapping is only usable when the index itself was accepted for this
    // identity *and* access domain. `index.access` is the frozen strict
    // intersection of the indexed sources; empty labels fail closed.
    if index.get("schema").and_then(Value::as_str)
        != Some(crate::recall::semantic::index::RETRIEVAL_INDEX_SCHEMA)
        || index.get("unitParser").and_then(Value::as_str)
            != Some(crate::recall::semantic::index::RETRIEVAL_UNIT_PARSER)
    {
        return SessionMap {
            status: SESSION_MAPPING_IDENTITY_MISMATCH,
            generation: Some(number),
            by_source: BTreeMap::new(),
        };
    }
    let index_identity = index.get("identity").and_then(|identity| {
        serde_json::from_value::<crate::replay::ReplayIdentity>(identity.clone()).ok()
    });
    if index_identity.as_ref() != Some(&current) {
        return SessionMap {
            status: SESSION_MAPPING_IDENTITY_MISMATCH,
            generation: Some(number),
            by_source: BTreeMap::new(),
        };
    }
    let access: Vec<String> = index
        .get("access")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|value| value.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if access.is_empty() || !access.iter().any(|label| label == domain) {
        return SessionMap {
            status: SESSION_MAPPING_ACCESS_MISMATCH,
            generation: Some(number),
            by_source: BTreeMap::new(),
        };
    }
    // Require non-empty `retrieval.sha256` on revised generations (`g<N>-r<rev>`)
    // and whenever an explicit sha field is present (`F3`).
    let sha_ok = match expected_sha {
        Some(expected) if !expected.is_empty() => sha256_hex(&raw) == expected,
        Some(_) => false,
        None => !revised,
    };
    if !sha_ok {
        if allow_retry {
            if let Some(fresh_state) = read_derived_state_json(read_root) {
                return session_map_from_state_once(read_root, domain, &fresh_state);
            }
        }
        return SessionMap {
            status: SESSION_MAPPING_UNREADABLE,
            generation: Some(number),
            by_source: BTreeMap::new(),
        };
    }
    let mut by_source = BTreeMap::new();
    if let Some(sources) = index.get("sources").and_then(Value::as_array) {
        for source in sources {
            let Some(path) = source.get("source").and_then(Value::as_str) else {
                continue;
            };
            let session = source
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string());
            by_source.insert(path.to_string(), session);
        }
    }
    SessionMap {
        status: SESSION_MAPPING_OK,
        generation: Some(number),
        by_source,
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// A large object's complete hash must match before any single span can be
/// projected. Only a bounded record is read into memory. Each request can
/// stage at most 4 GiB total (including cache misses on previously seen keys).
pub(crate) struct Spool {
    file: std::fs::File,
    len: u64,
}

impl Spool {
    pub(crate) fn stage(
        archive: &Archive,
        domain: &str,
        sha: &str,
        len: u64,
        remaining: &mut u64,
    ) -> Result<Self, ArchiveError> {
        let limit = *remaining;
        *remaining = remaining
            .checked_sub(len)
            .ok_or(ArchiveError::LimitExceeded(limit))?;
        let mut file = crate::archive::private_spool()
            .map_err(|e| ArchiveError::Integrity(format!("archive staging: {e}")))?;
        archive
            .reader(domain)
            .stage_verified(sha, len, limit, &mut file, None)?;
        Ok(Self { file, len })
    }

    pub(crate) fn span(&self, record: &ManifestRecord) -> Result<Vec<u8>, ArchiveError> {
        use std::io::{Read, Seek};
        if record.len > crate::archive::MAX_OBJECT_DECODE_BYTES {
            return Err(ArchiveError::LimitExceeded(
                crate::archive::MAX_OBJECT_DECODE_BYTES,
            ));
        }
        if !record
            .offset
            .checked_add(record.len)
            .is_some_and(|end| end <= self.len)
        {
            return Err(ArchiveError::Integrity(
                "record range outside verified object".into(),
            ));
        }
        let mut span = vec![0; record.len as usize];
        let mut handle = &self.file;
        handle
            .seek(std::io::SeekFrom::Start(record.offset))
            .and_then(|_| handle.read_exact(&mut span))
            .map_err(|e| ArchiveError::Integrity(format!("archive staged span: {e}")))?;
        Ok(span)
    }
}

pub(crate) const MAX_STAGED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

enum ObjectLoad {
    Bytes(Vec<u8>),
    Staged(Spool),
    Oversize,
    Missing,
    Corrupt,
}

/// Byte-bounded LRU of decoded archive objects.
///
/// The former `BTreeMap` kept every object alive for the whole query; an
/// archive whose records span many large transcripts grew to gigabytes. The
/// cap keeps only the hottest 64 MiB: the recency order is a `(tick, key)`
/// index so a touch or eviction costs `O(log n)` instead of a scan.
const OBJECT_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Accounting charge for negative (`Missing` / `Corrupt`) cache entries so
/// negative lookups participate in LRU eviction and never grow unbounded.
const NEGATIVE_ENTRY_BYTES: usize = 128;

struct CachedObject {
    load: ObjectLoad,
    size: usize,
    tick: u64,
}

struct ObjectCache {
    cap: usize,
    used: usize,
    tick: u64,
    by_key: std::collections::HashMap<String, CachedObject>,
    by_tick: std::collections::BTreeMap<u64, String>,
}

impl Default for ObjectCache {
    fn default() -> Self {
        ObjectCache {
            cap: OBJECT_CACHE_BYTES,
            used: 0,
            tick: 0,
            by_key: std::collections::HashMap::new(),
            by_tick: std::collections::BTreeMap::new(),
        }
    }
}

impl ObjectCache {
    #[cfg(test)]
    fn with_cap(cap: usize) -> Self {
        ObjectCache {
            cap,
            ..ObjectCache::default()
        }
    }
    fn size_of(load: &ObjectLoad) -> usize {
        match load {
            ObjectLoad::Bytes(bytes) => bytes.len(),
            ObjectLoad::Staged(_) => OBJECT_CACHE_BYTES,
            ObjectLoad::Missing | ObjectLoad::Corrupt | ObjectLoad::Oversize => {
                NEGATIVE_ENTRY_BYTES
            }
        }
    }

    fn get(&mut self, key: &str) -> Option<&ObjectLoad> {
        let old = self.by_key.get(key)?.tick;
        self.by_tick.remove(&old);
        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.by_key.get_mut(key) {
            entry.tick = tick;
        }
        self.by_tick.insert(tick, key.to_string());
        self.by_key.get(key).map(|entry| &entry.load)
    }

    /// Insert an entry if it fits within `self.cap`; returns `Some(load)` back
    /// to the caller when an oversized payload exceeds `self.cap` so it stays
    /// transient for the current record and never violates the hard byte cap.
    fn insert(&mut self, key: String, load: ObjectLoad) -> Option<ObjectLoad> {
        let size = Self::size_of(&load);
        if size > self.cap {
            return Some(load);
        }
        self.tick += 1;
        let tick = self.tick;
        if let Some(previous) = self.by_key.remove(&key) {
            self.by_tick.remove(&previous.tick);
            self.used = self.used.saturating_sub(previous.size);
        }
        self.used = self.used.saturating_add(size);
        self.by_tick.insert(tick, key.clone());
        self.by_key.insert(key, CachedObject { load, size, tick });
        while self.used > self.cap {
            let Some((_, oldest)) = self.by_tick.pop_first() else {
                break;
            };
            if let Some(entry) = self.by_key.remove(&oldest) {
                self.used = self.used.saturating_sub(entry.size);
            }
        }
        None
    }
}

struct Counters {
    records: u64,
    searched: u64,
    denied: u64,
    unreachable: u64,
    missing: u64,
    corrupt: u64,
    oversize: u64,
    unprojectable: u64,
    unmapped: u64,
    /// Records whose access label mapping is missing (empty labels) or whose
    /// object has no readable committed reference. Fail-closed, and reported as
    /// an anomaly rather than as an ordinary out-of-scope record.
    labels_missing: u64,
    /// Records whose content-verified access gate could not be evaluated at
    /// all because the committed manifests are corrupt. Fail-closed (no byte is
    /// read) and reported as a store failure, never as a domain denial
    /// (`W1-F27`).
    gate_corrupt: u64,
    /// Records whose content-verified access gate could not be evaluated at all
    /// because the manifest evidence was unreadable (I/O, missing root). Same
    /// fail-closed handling as `gate_corrupt`, different diagnosis.
    gate_unavailable: u64,
}

impl Counters {
    fn new() -> Self {
        Counters {
            records: 0,
            searched: 0,
            denied: 0,
            unreachable: 0,
            missing: 0,
            corrupt: 0,
            oversize: 0,
            unprojectable: 0,
            unmapped: 0,
            labels_missing: 0,
            gate_corrupt: 0,
            gate_unavailable: 0,
        }
    }
}

struct SemanticRuntime {
    index: SemanticIndex,
    query: Vec<f32>,
    query_norm: f32,
    /// `hit_id` -> best unit of that record, with its source and turn.
    candidates: BTreeMap<String, SemanticCandidate>,
}

struct SemanticCandidate {
    similarity: f64,
    hit: SourceHit,
    source: String,
    turn: u32,
}

/// Machine-readable semantic state reported in `detail.semantic`.
struct SemanticReport {
    status: &'static str,
    reason: Option<String>,
    generation_key: String,
    generation: Option<u64>,
    dimension: usize,
    units: usize,
    candidates: usize,
    fused: bool,
}

/// Machine-readable state of the P4 related expansion.
struct RelatedReport {
    hops: usize,
    nodes: usize,
    denied: usize,
    sidechain: usize,
    truncated: usize,
}

/// One candidate inside the semantic-dominant fusion step.
struct FusedCandidate {
    hit: SourceHit,
    lexical_rank: Option<usize>,
    /// Lexical coverage (`distinct_terms / query_terms`), 0 without a lexical hit.
    coverage: f64,
    semantic_rank: Option<usize>,
    /// Record-level semantic cosine (0 when the record has no vector).
    similarity: f64,
    source: String,
    turn: u32,
    /// Bonus applied when several distinct units of the same turn were matched.
    turn_boost: f64,
}

/// Semantic-dominant score: the record cosine plus a bounded lexical bonus and
/// the tiny turn tie-break. Callers without a vector contribute `similarity=0`.
fn fused_score(similarity: f64, coverage: f64, turn_boost: f64) -> f64 {
    similarity + LEXICAL_BONUS * coverage + turn_boost
}

impl FusedCandidate {
    fn score(&self) -> f64 {
        // Round-4 fusion: the semantic cosine is the ranking source; lexical
        // coverage is a bounded bonus. A lexical branch can therefore never
        // outrank a clearly better semantic target just because it shares more
        // surface terms.
        fused_score(self.similarity, self.coverage, self.turn_boost)
    }
}

/// One archive record's read-back reference, built only for a record that
/// actually reached an emitted/branch-qualified candidate.
fn record_reference(
    source: &SourceConfig,
    root_sha: &str,
    rel_path: &str,
    record_sha: &str,
    projection: &str,
) -> HitRef {
    let projection_bytes = projection.as_bytes();
    HitRef {
        source_id: source.source_id.clone(),
        source_kind: SOURCE_KIND_ARCHIVE.to_string(),
        root_sha256: root_sha.to_string(),
        rel_path: rel_path.to_string(),
        schema_gen: SCHEMA_ARCHIVE_RECORD_V1.to_string(),
        locator: Locator::archive(record_sha, 0),
        fingerprint: Fingerprint {
            range_sha256: sha256_hex(projection_bytes),
            file_sha256: None,
            row_sha256: None,
        },
        text_range: TextRange::from_span(projection_bytes, 0, projection_bytes.len()),
    }
}

/// Lazily build a record's `(ref, hit_id)` once, for either branch.
fn ensure_qualified<'a>(
    qualified: &'a mut Option<(HitRef, String)>,
    build: impl FnOnce() -> HitRef,
) -> &'a (HitRef, String) {
    if qualified.is_none() {
        let reference = build();
        let id = hit_id(&reference);
        *qualified = Some((reference, id));
    }
    qualified.as_ref().expect("just qualified")
}

pub fn search(request: &ArchiveRequest<'_>) -> SourceOutcome {
    let source = request.source;
    let started = Instant::now();
    let archive = match open(request.read_root) {
        Ok(archive) => archive,
        Err(failure) => return failure_outcome(source, &failure),
    };
    let manifests = match archive.manifests() {
        Ok(manifests) => manifests,
        Err(error) => return archive_error_outcome(source, &error),
    };
    let units = load_units(&manifests);
    let access = object_access(&manifests);
    // One parse of `derived/state.json` for both the session map and the
    // semantic admission below.
    let derived_state = read_derived_state(request.read_root);
    let sessions = match &derived_state {
        DerivedStateRead::Parsed(state) => {
            session_map_from_state(request.read_root, request.domain.effective, state)
        }
        DerivedStateRead::Absent => SessionMap::absent(),
        DerivedStateRead::Unreadable => SessionMap {
            status: SESSION_MAPPING_UNREADABLE,
            generation: None,
            by_source: BTreeMap::new(),
        },
    };
    let mut counters = Counters::new();
    counters.records = units.len() as u64;

    // Semantic admission: the generation must match the configured identity and
    // the effective access domain before a single vector is read. A degradation
    // (missing index, another model, wrong domain, model unavailable) never
    // changes the lexical path.
    let mut semantic_runtime: Option<SemanticRuntime> = None;
    let mut semantic_report: Option<SemanticReport> = None;
    if let Some(plan) = request.embedding {
        let loaded = match &derived_state {
            DerivedStateRead::Parsed(state) => semantic_index::load_with_state(
                request.read_root,
                request.domain.effective,
                plan,
                state,
            ),
            _ => semantic_index::load(request.read_root, request.domain.effective, plan),
        };
        let mut report = SemanticReport {
            status: "degraded",
            reason: loaded.reason.clone(),
            generation_key: plan.generation_key(),
            generation: loaded.generation,
            dimension: loaded.dimension,
            units: loaded.units,
            candidates: 0,
            fused: false,
        };
        if loaded.available() {
            // Reuse the request's shared query vector when one was handed in;
            // the archive used to spawn a second embedding call for the same
            // text even though `memory_search` had already resolved it.
            match request.semantic_query.map(|query| query.state()) {
                Some(SemanticState::Ready { vector, norm }) => {
                    report.status = "available";
                    report.reason = None;
                    semantic_runtime = Some(SemanticRuntime {
                        index: loaded,
                        query: vector.clone(),
                        query_norm: *norm,
                        candidates: BTreeMap::new(),
                    });
                }
                Some(SemanticState::Unavailable(reason)) => {
                    report.reason = Some(reason.clone());
                }
                Some(SemanticState::NotConfigured) => {
                    report.reason = Some("embedding_not_configured".to_string());
                }
                None => match plan.embed_one(request.query) {
                    Ok(query) => {
                        let query_norm = semantic_index::vector_norm(&query);
                        report.status = "available";
                        report.reason = None;
                        semantic_runtime = Some(SemanticRuntime {
                            index: loaded,
                            query,
                            query_norm,
                            candidates: BTreeMap::new(),
                        });
                    }
                    Err(error) => report.reason = Some(error.reason),
                },
            }
        }
        semantic_report = Some(report);
    }

    // P4 report: present whenever the request asked for expansion, so an empty
    // Archive still answers explicitly instead of omitting the key.
    let mut related_report: Option<RelatedReport> =
        request.related_hops.map(|hops| RelatedReport {
            hops,
            nodes: 0,
            denied: 0,
            sidechain: 0,
            truncated: 0,
        });

    if units.is_empty() {
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::EMPTY,
            code: None,
            detail: Some(detail(
                &counters,
                &sessions,
                semantic_report.as_ref(),
                0,
                Some("archive_has_no_records"),
                None,
                related_report.as_ref(),
            )),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: None,
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }

    let root_sha = root_sha256(&source.root);
    let mut objects = ObjectCache::default();
    let mut remaining_spool = MAX_STAGED_BYTES;
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    let mut hits: Vec<SourceHit> = Vec::new();
    let mut turn_by_hit: BTreeMap<String, (String, u32)> = BTreeMap::new();
    let mut turns_by_source: BTreeMap<String, u32> = BTreeMap::new();
    let mut consumed = 0u64;
    let mut stop: Option<StopReason> = None;
    let mut gated_out = 0usize;
    // P4: `related` is opt-in. When it is off nothing below allocates, so the
    // response stays byte-identical to P3.
    let mut graphs: BTreeMap<String, SourceGraph> = BTreeMap::new();
    let mut projections: BTreeMap<usize, String> = BTreeMap::new();
    let mut hit_origin: BTreeMap<String, usize> = BTreeMap::new();

    // The scan runs in chunks: collect the units that survive the stamp-derived
    // pre-filters, take ONE content-verified access decision for the whole
    // chunk (object **and** record, `W1-F27`), and only then read objects.
    // Every pre-filter below can only remove a unit; nothing a stamp-keyed
    // snapshot says ever authorizes a byte.
    let mut cursor = 0usize;
    'scan: while cursor < units.len() {
        // -- phase 1: the survivors of this chunk ---------------------------
        let mut chunk: Vec<usize> = Vec::with_capacity(AUTHORIZE_BATCH_MAX);
        while cursor < units.len() && chunk.len() < AUTHORIZE_BATCH_MAX {
            let unit_index = cursor;
            cursor += 1;
            let unit = &units[unit_index];
            // Record-level predicate: an empty label set is a missing permission
            // mapping (fail-closed, reported as an anomaly), a non-empty set that
            // does not contain the effective domain is out of scope for this
            // domain.
            let object_labels = match access.get(&unit.record.object) {
                Some(labels) => labels,
                None => {
                    // The object has no readable committed reference: an orphan
                    // or an object whose references have no access mapping.
                    counters.labels_missing += 1;
                    continue;
                }
            };
            if unit.record.access.is_empty() {
                counters.labels_missing += 1;
                continue;
            }
            match classify_access(
                &unit.record.access,
                request.domain.effective,
                request.domain.explicit,
            ) {
                AccessDecision::Readable => {}
                AccessDecision::Denied(_) => {
                    counters.denied += 1;
                    continue;
                }
                AccessDecision::Unreachable(_) => {
                    counters.unreachable += 1;
                    continue;
                }
            }
            if !object_labels
                .iter()
                .any(|label| label == request.domain.effective)
            {
                // The shared object is referenced by another capture with a
                // stricter label set; the strictest intersection still denies it.
                counters.denied += 1;
                continue;
            }
            if let Some(wanted) = request.session_id {
                match sessions.session_for(&unit.source) {
                    Some(session) if session == wanted => {}
                    _ => {
                        // Unknown or different derived mapping: never guessed.
                        counters.unmapped += 1;
                        continue;
                    }
                }
            } else if sessions.session_for(&unit.source).is_none() {
                counters.unmapped += 1;
            }
            // Charge known record length BEFORE object I/O or decompression
            // (`W1-F15`), including missing/corrupt records so neither work nor
            // hits can overrun `max_bytes_per_source`.
            let next_consumed = consumed.saturating_add(unit.record.len);
            if next_consumed > request.budget.max_bytes_per_source {
                // Stop COLLECTING, not the round: the chunk collected so far is
                // still gated and emitted below, so hits already within budget
                // survive the stop (`W1-F15`). The check after phase 3 ends the
                // scan.
                stop = Some(StopReason::Bytes);
                break;
            }
            if started.elapsed().as_millis() as u64 >= request.budget.max_elapsed_ms_per_source {
                stop = Some(StopReason::Time);
                break;
            }
            consumed = next_consumed;
            chunk.push(unit_index);
            // Test seam: deterministic burn of the remaining budget between
            // two collected units (the time-stop test pins that the chunk
            // collected before the expiry still reaches emission, `W1-F33`).
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::run_hook("archive_collect_gap");
        }

        // -- phase 2: one content-verified gate for the whole chunk ----------
        //
        // The `access` map and the record labels above come from a stamp-keyed
        // snapshot, and every stamp field — size, mtime, creation time, NTFS
        // change time, file index — can be restored by anyone who can write a
        // manifest. The decision that authorizes these bytes therefore re-reads
        // and re-hashes the manifests that decide them, once for the chunk, and
        // covers the record as well as the object: a record revoked by an
        // in-place manifest edit is denied here exactly as `read_record` denies
        // it. A denied unit is dropped before any I/O, so neither its record nor
        // a snippet of it can reach a hit.
        let queries: Vec<AccessUnit<'_>> = chunk
            .iter()
            .map(|&index| {
                let unit = &units[index];
                AccessUnit {
                    object: &unit.record.object,
                    record: &unit.record.sha256,
                    capture_id: &unit.capture_id,
                    offset: unit.record.offset,
                    len: unit.record.len,
                }
            })
            .collect();
        // A gate failure is not a denial: an unreadable manifest directory or a
        // corrupt manifest must reach the operator as a store failure, never as
        // `DOMAIN_DENIED`. Every failing chunk is fail-closed — no byte is read.
        let mut denied_already_counted = false;
        // Test seam: deterministic burn of the remaining budget while the
        // content gate runs (the authorization-expiry test pins that the
        // gated chunk still reaches emission after the expiry, `W1-F35`).
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::run_hook("archive_authorize_gap");
        let decisions = match archive.authorize_units(&queries, request.domain.effective) {
            Ok(decisions) => decisions,
            Err(ArchiveError::AccessDenied(_)) => {
                denied_already_counted = true;
                counters.denied += queries.len() as u64;
                vec![false; queries.len()]
            }
            Err(ArchiveError::Integrity(_) | ArchiveError::Corrupt(_)) => {
                denied_already_counted = true;
                counters.gate_corrupt += queries.len() as u64;
                vec![false; queries.len()]
            }
            Err(_) => {
                denied_already_counted = true;
                counters.gate_unavailable += queries.len() as u64;
                vec![false; queries.len()]
            }
        };

        // -- phase 3: process the chunk in unit order ------------------------
        // The chunk is already content-authorized (`W1-F33`): its object reads
        // and its free lexical comparison always run to completion so the
        // completed work reaches emission even when the budget expired while
        // the chunk was being collected. Only the expensive semantic scoring
        // is withheld once the budget is gone (`W1-F15`). The budget checks
        // run at the TOP of the loop — before any `continue` — so a chunk
        // whose every unit is denied or undecodable still records the stop
        // and the scan ends after it (`W1-F35` audit round 3); the checks are
        // pure flag writes, the emission below is never skipped.
        for (position, &unit_index) in chunk.iter().enumerate() {
            if consumed > request.budget.max_bytes_per_source {
                stop = Some(StopReason::Bytes);
            }
            if started.elapsed().as_millis() as u64 >= request.budget.max_elapsed_ms_per_source {
                stop = Some(StopReason::Time);
            }
            if !decisions[position] {
                if !denied_already_counted {
                    counters.denied += 1;
                }
                continue;
            }
            let unit = &units[unit_index];
            let Some(rel_path) = object_rel_path(&unit.record.object) else {
                counters.corrupt += 1;
                continue;
            };
            // The whole-object limit also bounds each direct record; a larger
            // manifest carrier requires fully authenticated disk staging.
            const MAX_ARCHIVE_OBJECT_DECODE_BYTES: u64 = crate::archive::MAX_OBJECT_DECODE_BYTES;
            let mut transient_load: Option<ObjectLoad> = None;
            if objects.get(&unit.record.object).is_none() {
                // Test seam: deterministic burn of the remaining budget inside
                // the final unit's object read (the decode-failure test pins
                // that the chunk-tail accounting records the stop when the
                // read itself crosses the deadline, `W1-F40`).
                #[cfg(feature = "test-hooks")]
                crate::recall::test_hooks::run_hook("archive_decode_gap");
                let load = if let Some(len) = unit
                    .carrier_size
                    .filter(|n| *n > MAX_ARCHIVE_OBJECT_DECODE_BYTES)
                {
                    match Spool::stage(
                        &archive,
                        request.domain.effective,
                        &unit.record.object,
                        len,
                        &mut remaining_spool,
                    ) {
                        Ok(file) => ObjectLoad::Staged(file),
                        Err(ArchiveError::NotFound(_)) => ObjectLoad::Missing,
                        Err(ArchiveError::AccessDenied(_)) => {
                            counters.denied += 1;
                            continue;
                        }
                        Err(ArchiveError::LimitExceeded(_)) => ObjectLoad::Oversize,
                        Err(_) => ObjectLoad::Corrupt,
                    }
                } else {
                    match archive.read_object_bytes_bounded(
                        &unit.record.object,
                        Some(MAX_ARCHIVE_OBJECT_DECODE_BYTES),
                    ) {
                        Ok(bytes) => ObjectLoad::Bytes(bytes),
                        Err(ArchiveError::LimitExceeded(_)) => ObjectLoad::Oversize,
                        Err(ArchiveError::NotFound(_)) => ObjectLoad::Missing,
                        Err(_) => ObjectLoad::Corrupt,
                    }
                };
                transient_load = objects.insert(unit.record.object.clone(), load);
            }
            let load_ref = match transient_load.as_ref() {
                Some(load) => Some(load),
                None => objects.get(&unit.record.object),
            };
            let staged;
            let slice = match load_ref {
                Some(ObjectLoad::Staged(file)) => {
                    match file.span(&unit.record) {
                        Ok(bytes) => staged = bytes,
                        Err(ArchiveError::LimitExceeded(_)) => {
                            counters.oversize += 1;
                            continue;
                        }
                        Err(_) => {
                            counters.corrupt += 1;
                            continue;
                        }
                    }
                    staged.as_slice()
                }
                Some(ObjectLoad::Bytes(bytes)) => {
                    let start = unit.record.offset as usize;
                    let Some(end) = start
                        .checked_add(unit.record.len as usize)
                        .filter(|end| *end <= bytes.len())
                    else {
                        counters.corrupt += 1;
                        continue;
                    };
                    &bytes[start..end]
                }
                Some(ObjectLoad::Oversize) => {
                    counters.oversize += 1;
                    continue;
                }
                Some(ObjectLoad::Missing) => {
                    counters.missing += 1;
                    continue;
                }
                Some(ObjectLoad::Corrupt) | None => {
                    counters.corrupt += 1;
                    continue;
                }
            };
            if hex_sha256(slice) != unit.record.sha256 {
                counters.corrupt += 1;
                continue;
            }
            let Some(projection) = project_record(slice) else {
                counters.unprojectable += 1;
                continue;
            };
            // The record is decoded; the lexical comparison is free and every
            // unit of this chunk was authorized in phase 2, so the chunk's
            // lexical work completes regardless of the budget state
            // (`W1-F33`). Budget checks below gate only the expensive scoring.
            // `searched` counts records that reached the lexical comparison; an
            // unprojectable record is reported separately, never as "searched".
            counters.searched += 1;
            // Turn index for this record (per physical source). It mirrors the
            // evaluation contract and is used only as a ranking signal.
            let turn = {
                let current = turns_by_source.entry(unit.source.clone()).or_insert(0);
                if crate::recall::semantic::units::is_user_turn_record(&unit.provider, &projection)
                {
                    *current += 1;
                }
                *current
            };
            // P4 graph: built only when the request asked for `related`. Records that
            // are sidechain transcripts or that never project are not pushed, so the
            // missing unit index proves "no edge" instead of guessing one.
            if request.related_hops.is_some() {
                let graph_entry = graphs.entry(unit.source.clone()).or_default();
                if graph::is_subagent_session_record(&unit.provider, &projection) {
                    graph_entry.subagent = true;
                }
                if graph::is_sidechain_record(&unit.provider, &projection) {
                    graph_entry.note_sidechain(unit_index);
                } else {
                    // Metadata-only records (`session_meta`, `turn_context`, …) keep
                    // the chain contiguous but are never selected as nodes.
                    let evidence =
                        !crate::recall::semantic::units::extract(&unit.provider, &projection)
                            .is_empty();
                    graph_entry.push(unit_index, &unit.provider, &projection, evidence);
                    projections.insert(unit_index, projection.clone());
                }
            }
            // The ref carries a SHA-256 of the projection plus a hit id. Both are
            // built only when the record survives (a lexical match, or a semantic
            // candidate): most of a large archive's records match neither.
            let mut qualified: Option<(HitRef, String)> = None;
            let folded = fold_ascii(&projection);
            if let Some(found) = lexical_match(&folded, request.terms) {
                let (reference, id) = ensure_qualified(&mut qualified, || {
                    record_reference(
                        source,
                        &root_sha,
                        &rel_path,
                        &unit.record.sha256,
                        &projection,
                    )
                });
                if emitted.insert(id.clone()) {
                    hit_origin.insert(id.clone(), unit_index);
                    let (snippet_text, snippet_truncated) = snippet(
                        &projection,
                        found.first_byte,
                        found.first_term_len,
                        request.snippet_bytes,
                    );
                    turn_by_hit.insert(id.clone(), (unit.source.clone(), turn));
                    hits.push(SourceHit {
                        hit: reference.clone(),
                        title: title_for(unit),
                        snippet: snippet_text,
                        snippet_truncated,
                        score: None,
                        score_kind: SCORE_KIND_NONE,
                        rank_basis: RANK_BASIS_LEXICAL_WINDOW,
                        distinct_terms: found.distinct_terms,
                        first_byte: found.first_byte,
                        sort_time: unit.captured_at_ms,
                        sort_id: format!("{}:{}", unit.source, unit.record.sha256),
                        related: Vec::new(),
                        exact: None,
                        scan_meta: None,
                    });
                }
            }

            // Semantic candidates are generated only for records that already passed
            // the object/record access predicates and the session filter above. A
            // denied unit is therefore never scored, even if it is the most similar
            // vector in the generation.
            // Recheck both byte and elapsed-time budgets AFTER charging this record
            // and BEFORE running semantic vector scoring (`W1-F15`): even a single
            // final oversized record reports `BUDGET_BYTES` and no vector is ever
            // scored once a budget is gone. The chunk's free lexical pass — and
            // with it every already-authorized match — still completes so the
            // completed work reaches emission (`W1-F33`); the scan itself ends
            // after the chunk via the stop check at the bottom of the loop.
            if consumed > request.budget.max_bytes_per_source {
                stop = Some(StopReason::Bytes);
            }
            if started.elapsed().as_millis() as u64 >= request.budget.max_elapsed_ms_per_source {
                stop = Some(StopReason::Time);
            }
            if stop.is_none() {
                if let Some(runtime) = semantic_runtime.as_mut() {
                    let mut timed_out = false;
                    for piece in extract_units(&unit.provider, &projection) {
                        if started.elapsed().as_millis() as u64
                            >= request.budget.max_elapsed_ms_per_source
                        {
                            timed_out = true;
                            break;
                        }
                        let normalized = normalize_unit_text(&piece.text);
                        if normalized.is_empty() {
                            continue;
                        }
                        let sha = unit_sha256(&normalized, &piece.unit_type);
                        let Some(row) = runtime.index.row(&sha) else {
                            continue;
                        };
                        // Final clock check immediately before the vector math:
                        // the normalization and hashing above already cost time,
                        // so a piece that slid past the deadline inside this
                        // loop iteration must not reach `row.similarity`
                        // (`W1-F35` audit round 3).
                        if started.elapsed().as_millis() as u64
                            >= request.budget.max_elapsed_ms_per_source
                        {
                            timed_out = true;
                            break;
                        }
                        let similarity = row.similarity(&runtime.query, runtime.query_norm);
                        let (reference, id) = ensure_qualified(&mut qualified, || {
                            record_reference(
                                source,
                                &root_sha,
                                &rel_path,
                                &unit.record.sha256,
                                &projection,
                            )
                        });
                        if runtime
                            .candidates
                            .get(id)
                            .map(|candidate| candidate.similarity >= similarity)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let (snippet_text, snippet_truncated) =
                            snippet(&piece.text, 0, 0, request.snippet_bytes);
                        turn_by_hit.insert(id.clone(), (unit.source.clone(), turn));
                        hit_origin.insert(id.clone(), unit_index);
                        runtime.candidates.insert(
                            id.clone(),
                            SemanticCandidate {
                                similarity,
                                source: unit.source.clone(),
                                turn,
                                hit: SourceHit {
                                    hit: reference.clone(),
                                    title: title_for(unit),
                                    snippet: snippet_text,
                                    snippet_truncated,
                                    score: Some(similarity),
                                    score_kind: SCORE_KIND_SEMANTIC_BONUS,
                                    rank_basis: RANK_BASIS_SEMANTIC_BONUS,
                                    distinct_terms: 0,
                                    first_byte: 0,
                                    sort_time: unit.captured_at_ms,
                                    sort_id: format!("{}:{}", unit.source, unit.record.sha256),
                                    related: Vec::new(),
                                    exact: None,
                                    scan_meta: None,
                                },
                            },
                        );
                    }
                    if timed_out {
                        // The budget expired mid-scoring: scoring stops (`W1-F15`),
                        // the chunk's remaining free lexical work continues, and
                        // the scan ends after the chunk (`W1-F33`).
                        stop = Some(StopReason::Time);
                    }
                }
            }
        }
        // A stop recorded while collecting this chunk (byte budget or deadline)
        // ends the scan here: the chunk above was still gated and emitted, so
        // hits already within budget survive the stop (`W1-F15`). The budget
        // is re-accounted here REGARDLESS of how the final unit exited — a
        // decode failure (or any other `continue`) that spent the remaining
        // budget still records the stop before the scan can begin another
        // round (`W1-F38` audit round 4).
        if stop.is_none() {
            if consumed > request.budget.max_bytes_per_source {
                stop = Some(StopReason::Bytes);
            }
            if started.elapsed().as_millis() as u64 >= request.budget.max_elapsed_ms_per_source {
                stop = Some(StopReason::Time);
            }
        }
        if stop.is_some() {
            break 'scan;
        }
    }

    rank_hits(&mut hits);

    // Round-4 fusion: candidates are generated exactly as P1/round 1 (no
    // semantic floor, no lexical coverage gate). When the semantic path is
    // available the rank score is `semantic_cosine + LEXICAL_BONUS * coverage`
    // (plus the turn tie-break): semantic is the ranking source and lexical
    // evidence is bounded. A post-fusion gate only runs when the semantic path
    // is available, and it never changes the order of the surviving hits.
    let mut semantic_items: Vec<(String, f64, SourceHit, String, u32)> = Vec::new();
    let mut semantic_by_record: BTreeMap<String, f64> = BTreeMap::new();
    let mut semantic_by_turn: BTreeMap<(String, u32), Vec<f64>> = BTreeMap::new();
    if let Some(runtime) = semantic_runtime {
        for (id, candidate) in &runtime.candidates {
            semantic_by_record.insert(id.clone(), candidate.similarity);
            semantic_by_turn
                .entry((candidate.source.clone(), candidate.turn))
                .or_default()
                .push(candidate.similarity);
        }
        for (id, candidate) in runtime.candidates {
            semantic_items.push((
                id,
                candidate.similarity,
                candidate.hit,
                candidate.source,
                candidate.turn,
            ));
        }
        semantic_items.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.2.sort_id.cmp(&b.2.sort_id))
        });
        semantic_items.truncate(SEMANTIC_MAX_CANDIDATES);
        if let Some(report) = semantic_report.as_mut() {
            report.candidates = semantic_items.len();
            report.fused = true;
        }
        let mut entries: Vec<FusedCandidate> = Vec::new();
        let mut positions: BTreeMap<String, usize> = BTreeMap::new();
        let query_terms = request.terms.len().max(1);
        for (rank, hit) in hits.iter().enumerate() {
            let id = hit_id(&hit.hit);
            positions.insert(id.clone(), entries.len());
            let (source, turn) = turn_by_hit
                .get(&id)
                .cloned()
                .unwrap_or_else(|| (String::new(), 0));
            let coverage = lexical_coverage(hit.distinct_terms, query_terms);
            // A lexical hit may not be in the top-N semantic candidate list but
            // still has a vector: use its record cosine, and fall back to 0 only
            // when the record has no vector at all.
            let similarity = semantic_by_record.get(&id).copied().unwrap_or(0.0);
            entries.push(FusedCandidate {
                hit: hit.clone(),
                lexical_rank: Some(rank),
                coverage,
                semantic_rank: None,
                similarity,
                source,
                turn,
                turn_boost: 0.0,
            });
        }
        for (rank, (id, similarity, hit, source, turn)) in semantic_items.into_iter().enumerate() {
            match positions.get(&id) {
                Some(index) => {
                    entries[*index].semantic_rank = Some(rank);
                    entries[*index].similarity = similarity;
                }
                None => {
                    positions.insert(id, entries.len());
                    entries.push(FusedCandidate {
                        hit,
                        lexical_rank: None,
                        coverage: 0.0,
                        semantic_rank: Some(rank),
                        similarity,
                        source,
                        turn,
                        turn_boost: 0.0,
                    });
                }
            }
        }
        // Turn boost is a tie-break only: it changes the fused score of existing
        // candidates and never creates or removes one.
        let mut turn_counts: BTreeMap<(String, u32), usize> = BTreeMap::new();
        for entry in &entries {
            *turn_counts
                .entry((entry.source.clone(), entry.turn))
                .or_insert(0) += 1;
        }
        for entry in &mut entries {
            let count = turn_counts
                .get(&(entry.source.clone(), entry.turn))
                .copied()
                .unwrap_or(1);
            if count > 1 {
                entry.turn_boost = TURN_AGGREGATION_BONUS * ((count - 1).min(3) as f64);
            }
        }
        entries.sort_by(|a, b| {
            b.score()
                .partial_cmp(&a.score())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.lexical_rank.cmp(&b.lexical_rank))
                .then_with(|| a.semantic_rank.cmp(&b.semantic_rank))
                .then_with(|| a.hit.sort_id.cmp(&b.hit.sort_id))
        });
        hits = entries
            .into_iter()
            .map(|mut entry| {
                entry.hit.score = Some(entry.score());
                entry.hit.score_kind = SCORE_KIND_SEMANTIC_BONUS;
                entry.hit.rank_basis = RANK_BASIS_SEMANTIC_BONUS;
                if entry.lexical_rank.is_none() {
                    entry.hit.distinct_terms = 0;
                    entry.hit.first_byte = 0;
                }
                entry.hit
            })
            .collect();

        // Acceptance gate (semantic available only). Keep a hit when:
        // a) its record/turn has cosine >= 0.64;
        // b) lexical coverage >= 0.34 with >= 2 terms (single-term queries exempt);
        // c) its turn has >= 2 records >= 0.50 and turn max >= 0.60.
        // `retain` preserves the relative order of surviving hits.
        let before = hits.len();
        hits.retain(|hit| {
            let id = hit_id(&hit.hit);
            let (source, turn) = turn_by_hit
                .get(&id)
                .cloned()
                .unwrap_or_else(|| (String::new(), 0));
            let record_similarity = semantic_by_record.get(&id).copied().unwrap_or(f64::MIN);
            let turn_similarities = semantic_by_turn
                .get(&(source.clone(), turn))
                .cloned()
                .unwrap_or_default();
            let turn_max = turn_similarities.iter().copied().fold(f64::MIN, f64::max);
            let support = turn_similarities
                .iter()
                .filter(|similarity| **similarity >= SEMANTIC_SUPPORT_SIMILARITY)
                .count();
            let rule_a = record_similarity >= SEMANTIC_ACCEPT_SIMILARITY
                || turn_max >= SEMANTIC_ACCEPT_SIMILARITY;
            let rule_b = lexical_accepts(hit.distinct_terms, request.terms.len());
            let rule_c =
                support >= SEMANTIC_SUPPORT_UNITS && turn_max >= SEMANTIC_TURN_MAX_SIMILARITY;
            rule_a || rule_b || rule_c
        });
        gated_out = before.saturating_sub(hits.len());
    }

    // ---- P4: bounded `next`-edge expansion ---------------------------------
    //
    // Runs strictly after access filtering and after the acceptance gate. It is
    // additive: the main result order, scores, `gated_out` and `source_status`
    // are already fixed. A denied or invisible record is never a node, and a
    // subagent/sidechain source is never expanded at all; both are counted in
    // `detail.archive.related`.
    if let Some(report) = related_report.as_mut() {
        let hops = report.hops;
        let related_started = Instant::now();
        let mut per_source: BTreeMap<String, usize> = BTreeMap::new();
        for hit in &mut hits {
            let id = hit_id(&hit.hit);
            let Some(unit_index) = hit_origin.get(&id).copied() else {
                continue;
            };
            let Some(unit) = units.get(unit_index) else {
                continue;
            };
            let Some(source_graph) = graphs.get(&unit.source) else {
                report.denied += 1;
                continue;
            };
            let (nodes, counters) = source_graph.related_nodes(unit_index, hops);
            report.denied += counters.denied;
            report.sidechain += counters.sidechain;
            report.truncated += counters.truncated;
            let used = per_source.entry(unit.source.clone()).or_insert(0);
            for node in nodes {
                if *used >= graph::RELATED_NODES_PER_SOURCE
                    || related_started.elapsed().as_millis() as u64 >= graph::RELATED_MAX_ELAPSED_MS
                {
                    report.truncated += 1;
                    continue;
                }
                let Some(target) = units.get(node.unit) else {
                    report.denied += 1;
                    continue;
                };
                let Some(text) = projections.get(&node.unit) else {
                    report.denied += 1;
                    continue;
                };
                let Some(rel_path) = object_rel_path(&target.record.object) else {
                    report.denied += 1;
                    continue;
                };
                let bytes = text.as_bytes();
                let reference = HitRef {
                    source_id: source.source_id.clone(),
                    source_kind: SOURCE_KIND_ARCHIVE.to_string(),
                    root_sha256: root_sha.clone(),
                    rel_path,
                    schema_gen: SCHEMA_ARCHIVE_RECORD_V1.to_string(),
                    locator: Locator::archive(&target.record.sha256, 0),
                    fingerprint: Fingerprint {
                        range_sha256: sha256_hex(bytes),
                        file_sha256: None,
                        row_sha256: None,
                    },
                    text_range: TextRange::from_span(bytes, 0, bytes.len()),
                };
                hit.related.push(RelatedItem {
                    hit_id: hit_id(&reference),
                    title: title_for(target),
                    reference,
                    edge: graph::EDGE_NEXT,
                    direction: node.direction,
                    hops: node.hops,
                    turn: node.turn,
                });
                *used += 1;
                report.nodes += 1;
            }
        }
    }

    let mut reason: Option<&'static str> = None;
    let (status_value, code, message) = if counters.searched == 0
        && counters.gate_corrupt + counters.gate_unavailable > 0
    {
        // The evidence store could not answer the access question at all. A
        // denial would misdiagnose a corrupt or unreadable manifest set as a
        // domain problem (`W1-F27`).
        reason = Some("archive_access_gate_unreadable");
        let corrupt = counters.gate_corrupt > 0;
        (
            status::UNAVAILABLE,
            Some(if corrupt {
                codes::DB_CORRUPT
            } else {
                codes::DB_UNAVAILABLE
            }),
            Some(format!(
                "{} Archive record(s) could not be authorized: the committed manifests are {} (fail-closed)",
                counters.gate_corrupt + counters.gate_unavailable,
                if corrupt { "corrupt" } else { "unreadable" }
            )),
        )
    } else if counters.searched == 0 && counters.denied + counters.unreachable > 0 {
        reason = Some("archive_records_not_readable");
        let unreachable = counters.unreachable > 0;
        (
            status::UNAVAILABLE,
            Some(if unreachable {
                codes::DOMAIN_UNREACHABLE
            } else {
                codes::DOMAIN_DENIED
            }),
            Some(format!(
                "no Archive record is readable for domain {:?} (denied {}, unreachable {})",
                request.domain.effective, counters.denied, counters.unreachable
            )),
        )
    } else if counters.searched == 0 && counters.labels_missing > 0 {
        // Empty access labels are a missing permission mapping: fail closed and
        // report it instead of a healthy empty result.
        reason = Some("archive_access_labels_missing");
        (
            status::UNAVAILABLE,
            Some(codes::DOMAIN_DENIED),
            Some(format!(
                "{} Archive record(s) have no readable access mapping (fail-closed)",
                counters.labels_missing
            )),
        )
    } else if counters.missing + counters.corrupt + counters.oversize > 0 {
        reason = Some(if counters.corrupt > 0 {
            "archive_object_unreadable"
        } else if counters.missing > 0 {
            "archive_object_missing"
        } else {
            "archive_object_over_limit"
        });
        (
            if counters.searched > 0 {status::PARTIAL} else {status::UNAVAILABLE},
            Some(if counters.corrupt > 0 { codes::DB_CORRUPT } else if counters.missing > 0 {codes::DB_UNAVAILABLE} else {codes::BUDGET_BYTES}),
            Some(format!(
                "Archive coverage incomplete: {} missing, {} failed integrity checks, {} exceeded streaming or record limits",
                counters.missing, counters.corrupt, counters.oversize
            )),
        )
    } else if counters.unprojectable > 0 {
        reason = Some("archive_record_unprojectable");
        (
            status::PARTIAL,
            Some(codes::CONTENT_UNRESOLVED),
            Some(format!(
                "{} Archive record(s) have no UTF-8 text projection",
                counters.unprojectable
            )),
        )
    } else if counters.searched == 0 && counters.unmapped > 0 && request.session_id.is_some() {
        reason = Some("archive_session_unmapped");
        (
            status::EMPTY,
            None,
            Some(format!(
                "session_id {:?} matches no derived Archive session mapping (unmapped is never guessed)",
                request.session_id.unwrap_or_default()
            )),
        )
    } else if let Some(reason) = stop {
        (
            status::TRUNCATED,
            Some(match reason {
                StopReason::Bytes => codes::BUDGET_BYTES,
                StopReason::Time => codes::BUDGET_TIME,
            }),
            Some("archive source budget exhausted".to_string()),
        )
    } else if counters.labels_missing > 0 {
        // Some readable records were searched, but records without a permission
        // mapping exist: expose the anomaly instead of presenting a clean
        // result. Out-of-scope (other-domain) records are counted separately and
        // do not degrade a normal domain-scoped search.
        reason = Some("archive_access_labels_missing");
        (
            status::PARTIAL,
            Some(codes::RECORD_SKIPPED),
            Some(format!(
                "{} Archive record(s) have no readable access mapping (fail-closed)",
                counters.labels_missing
            )),
        )
    } else if counters.gate_corrupt + counters.gate_unavailable > 0 {
        // Records were searched, but some could not be authorized at all: the
        // result is partial, never a clean one.
        reason = Some("archive_access_gate_unreadable");
        (
            status::PARTIAL,
            Some(codes::RECORD_SKIPPED),
            Some(format!(
                "{} Archive record(s) could not be authorized: the committed manifests are unreadable or corrupt (fail-closed)",
                counters.gate_corrupt + counters.gate_unavailable
            )),
        )
    } else if hits.is_empty() {
        (status::EMPTY, None, None)
    } else {
        (status::OK, None, None)
    };

    let budget = stop.map(|reason| {
        let mut budget = Map::new();
        match reason {
            StopReason::Bytes => {
                budget.insert(
                    "reason".into(),
                    Value::String(codes::BUDGET_BYTES.to_string()),
                );
                budget.insert("consumed_bytes".into(), Value::from(consumed));
            }
            StopReason::Time => {
                budget.insert(
                    "reason".into(),
                    Value::String(codes::BUDGET_TIME.to_string()),
                );
                budget.insert(
                    "elapsed_ms".into(),
                    Value::from(started.elapsed().as_millis() as u64),
                );
            }
        }
        // A bounded archive scan is a coverage limit, not a failure: the same
        // numbers make the reached fraction explicit for any consumer.
        budget.insert("truncated".into(), Value::Bool(true));
        budget.insert("scanned_records".into(), Value::from(counters.searched));
        budget.insert("total_records".into(), Value::from(counters.records));
        Value::Object(budget)
    });

    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code,
        detail: Some(detail(
            &counters,
            &sessions,
            semantic_report.as_ref(),
            gated_out,
            reason,
            budget,
            related_report.as_ref(),
        )),
        hits,
        warnings: Vec::new(),
        error_message: message,
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

fn title_for(unit: &Unit) -> String {
    let name = Path::new(&unit.source)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| unit.source.clone());
    let provider = if unit.provider.is_empty() {
        "archive"
    } else {
        unit.provider.as_str()
    };
    match unit.record.source_line {
        Some(line) => format!("{provider} {name} line {line}"),
        None => format!("{provider} {name} record {}", unit.record.seq),
    }
}

fn detail(
    counters: &Counters,
    sessions: &SessionMap,
    semantic: Option<&SemanticReport>,
    gated_out: usize,
    reason: Option<&'static str>,
    budget: Option<Value>,
    related: Option<&RelatedReport>,
) -> Value {
    let mut archive = Map::new();
    archive.insert("records".into(), Value::from(counters.records));
    archive.insert("searched".into(), Value::from(counters.searched));
    archive.insert("denied".into(), Value::from(counters.denied));
    archive.insert("unreachable".into(), Value::from(counters.unreachable));
    archive.insert("unmapped".into(), Value::from(counters.unmapped));
    archive.insert(
        "thresholdsVersion".into(),
        Value::String(ARCHIVE_RELEVANCE_VERSION.to_string()),
    );
    archive.insert(
        "session_mapping".into(),
        Value::String(sessions.status.to_string()),
    );
    if let Some(generation) = sessions.generation {
        archive.insert("derived_generation".into(), Value::from(generation));
    }
    if counters.missing > 0 {
        archive.insert("missing_objects".into(), Value::from(counters.missing));
    }
    if counters.corrupt > 0 {
        archive.insert("corrupt_objects".into(), Value::from(counters.corrupt));
    }
    if counters.labels_missing > 0 {
        archive.insert(
            "labels_missing".into(),
            Value::from(counters.labels_missing),
        );
    }
    if counters.gate_corrupt > 0 {
        archive.insert(
            "access_gate_corrupt".into(),
            Value::from(counters.gate_corrupt),
        );
    }
    if counters.gate_unavailable > 0 {
        archive.insert(
            "access_gate_unavailable".into(),
            Value::from(counters.gate_unavailable),
        );
    }
    if gated_out > 0 {
        archive.insert("gated_out".into(), Value::from(gated_out));
    }

    if semantic.is_some() {
        archive.insert(
            "scoreFusion".into(),
            Value::String(SCORE_FUSION.to_string()),
        );
        archive.insert("lexicalBonus".into(), Value::from(LEXICAL_BONUS));
    }
    if let Some(related) = related {
        // Only present when the request asked for `related_hops`; the P3
        // response therefore keeps exactly its old key set.
        archive.insert("related".into(), related_detail(related));
    }
    let mut out = Map::new();
    if counters.oversize > 0 {
        archive.insert("oversize_records".into(), Value::from(counters.oversize));
    }
    out.insert("archive".into(), Value::Object(archive));
    if let Some(report) = semantic {
        let mut block = Map::new();
        block.insert("status".into(), Value::String(report.status.to_string()));
        if let Some(reason) = &report.reason {
            block.insert("reason".into(), Value::String(reason.clone()));
        }
        block.insert(
            "generationKey".into(),
            Value::String(report.generation_key.clone()),
        );
        if let Some(generation) = report.generation {
            block.insert("generation".into(), Value::from(generation));
        }
        block.insert("dimension".into(), Value::from(report.dimension));
        block.insert("units".into(), Value::from(report.units));
        block.insert("candidates".into(), Value::from(report.candidates));
        block.insert(
            "fusion".into(),
            Value::String(if report.fused { SCORE_FUSION } else { "none" }.to_string()),
        );
        block.insert(
            "scoreFusion".into(),
            Value::String(SCORE_FUSION.to_string()),
        );
        block.insert("lexicalBonus".into(), Value::from(LEXICAL_BONUS));
        block.insert(
            "thresholdsVersion".into(),
            Value::String(ARCHIVE_RELEVANCE_VERSION.to_string()),
        );
        block.insert(
            "thresholds".into(),
            serde_json::json!({
                "semanticAcceptSimilarity": SEMANTIC_ACCEPT_SIMILARITY,
                "semanticSupportSimilarity": SEMANTIC_SUPPORT_SIMILARITY,
                "semanticSupportUnits": SEMANTIC_SUPPORT_UNITS,
                "semanticTurnMaxSimilarity": SEMANTIC_TURN_MAX_SIMILARITY,
                "lexicalAcceptCoverage": LEXICAL_ACCEPT_COVERAGE,
                "lexicalAcceptDistinct": LEXICAL_ACCEPT_DISTINCT,
                "turnAggregationBonus": TURN_AGGREGATION_BONUS,
            }),
        );
        out.insert("semantic".into(), Value::Object(block));
    }
    if counters.unprojectable > 0 {
        out.insert(
            "CONTENT_UNRESOLVED".into(),
            Value::from(counters.unprojectable),
        );
    }
    if let Some(budget) = budget {
        out.insert("budget".into(), budget);
    }
    if let Some(reason) = reason {
        out.insert("reason".into(), Value::String(reason.to_string()));
    }
    Value::Object(out)
}

fn related_detail(report: &RelatedReport) -> Value {
    let mut block = Map::new();
    block.insert("edge".into(), Value::String(graph::EDGE_NEXT.to_string()));
    block.insert("hops".into(), Value::from(report.hops as u64));
    block.insert("nodes".into(), Value::from(report.nodes as u64));
    block.insert("denied".into(), Value::from(report.denied as u64));
    block.insert("sidechain".into(), Value::from(report.sidechain as u64));
    block.insert("truncated".into(), Value::from(report.truncated as u64));
    block.insert(
        "limits".into(),
        serde_json::json!({
            "maxHops": graph::RELATED_MAX_HOPS,
            "maxNodesPerHit": graph::RELATED_NODES_PER_HIT,
            "maxNodesPerSource": graph::RELATED_NODES_PER_SOURCE,
            "maxElapsedMs": graph::RELATED_MAX_ELAPSED_MS,
        }),
    );
    Value::Object(block)
}

fn failure_outcome(source: &SourceConfig, failure: &ArchiveFailure) -> SourceOutcome {
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: failure.status,
        code: Some(failure.code),
        detail: Some(serde_json::json!({ "reason": failure.reason })),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(failure.message.clone()),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

fn archive_error_outcome(source: &SourceConfig, error: &ArchiveError) -> SourceOutcome {
    let code = match error {
        ArchiveError::AccessDenied(_) => codes::DOMAIN_DENIED,
        ArchiveError::NotFound(_) => codes::DB_UNAVAILABLE,
        ArchiveError::Integrity(_) | ArchiveError::Corrupt(_) => codes::DB_CORRUPT,
        _ => codes::DB_UNAVAILABLE,
    };
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: crate::recall::contract::status_for_code(code),
        code: Some(code),
        detail: Some(serde_json::json!({ "reason": "archive_unreadable" })),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(error.to_string()),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_addresses_round_trip_and_reject_escapes() {
        let sha = "ab".repeat(32);
        let rel = object_rel_path(&sha).expect("valid address");
        assert_eq!(rel, format!("archive/objects/ab/ab/{sha}"));
        assert_eq!(object_sha_from_rel_path(&rel), Some(sha.clone()));
        for bad in [
            "archive/objects/aa/bb/cc",
            "archive/objects/ab/ab/../x",
            "objects/ab/ab/x",
            "archive/objects/ab/ab",
            "archive/objects/ab/cd/x",
            "",
        ] {
            assert!(object_sha_from_rel_path(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn projection_is_the_decoded_record_and_never_a_guess() {
        assert_eq!(
            project_record(b"{\"text\":\"needle\"}\n"),
            Some("{\"text\":\"needle\"}".to_string())
        );
        assert_eq!(project_record(b"   \n"), None);
        assert_eq!(project_record(&[0xff, 0xfe]), None);
    }

    #[test]
    fn semantic_cosine_dominates_the_bounded_lexical_bonus() {
        // A cross-lingual semantic target (~0.7) can never be outranked by a
        // lexical-only candidate, whatever its coverage, because the bonus is
        // bounded by LEXICAL_BONUS (at most 0.2 in the calibration grid).
        let semantic = fused_score(0.70, 0.0, 0.0);
        let lexical_only = fused_score(0.0, 1.0, 0.0);
        assert!(semantic > lexical_only, "{semantic} vs {lexical_only}");
        assert!(LEXICAL_BONUS <= 0.2);
        // When semantic similarity is equal, coverage can only add the bonus.
        let plain = fused_score(0.50, 0.0, 0.0);
        let covered = fused_score(0.50, 1.0, 0.0);
        assert!(covered >= plain);
        assert!((covered - plain - LEXICAL_BONUS).abs() < 1e-12);
        // The turn aggregation bonus stays a tie-break, far below a cosine step.
        let boosted = fused_score(0.50, 0.0, TURN_AGGREGATION_BONUS * 3.0);
        assert!((boosted - plain - 0.003).abs() < 1e-12);
        assert!(TURN_AGGREGATION_BONUS * 3.0 < 0.01);
    }

    #[test]
    fn lexical_acceptance_rule_matches_the_gate_boundaries() {
        // One-term query: any matched term is enough.
        assert!(lexical_accepts(1, 1));
        assert!(!lexical_accepts(0, 1));
        // Multi-term: >= 2 terms and >= 34% coverage.
        assert!(!lexical_accepts(1, 8));
        assert!(!lexical_accepts(2, 10));
        assert!(lexical_accepts(4, 10));
        assert!(lexical_accepts(2, 2));
    }

    #[test]
    fn locator_carries_only_record_and_projection_offset() {
        let locator = Locator::archive("ab", 0);
        assert_eq!(
            locator.compact_json(),
            "{\"record_sha256\":\"ab\",\"projection_offset\":0}"
        );
        assert!(!locator.compact_json().contains("capture"));
    }

    #[test]
    fn object_cache_respects_hard_byte_cap_and_bounds_negative_entries() {
        let mut cache = ObjectCache::with_cap(100);
        assert!(cache
            .insert("a".to_string(), ObjectLoad::Bytes(vec![0u8; 40]))
            .is_none());
        assert!(cache
            .insert("b".to_string(), ObjectLoad::Bytes(vec![1u8; 40]))
            .is_none());
        assert!(cache.get("a").is_some());
        assert!(cache.get("b").is_some());
        // 120 > 100: the least recently used ("a", touched before "b") leaves.
        assert!(cache
            .insert("c".to_string(), ObjectLoad::Bytes(vec![2u8; 40]))
            .is_none());
        assert!(cache.get("a").is_none(), "LRU entry must be evicted");
        assert!(cache.get("b").is_some());
        assert!(cache.get("c").is_some());
        assert!(cache.used <= 100);
        // An oversized payload stays outside the cache instead of exceeding cap.
        let mut cache = ObjectCache::with_cap(256);
        let returned = cache.insert("huge".to_string(), ObjectLoad::Bytes(vec![3u8; 300]));
        assert!(matches!(returned, Some(ObjectLoad::Bytes(ref b)) if b.len() == 300));
        assert!(cache.get("huge").is_none());
        assert_eq!(cache.used, 0);
        // Negative entries are charged and evicted when exceeding the cap.
        assert!(cache
            .insert("m1".to_string(), ObjectLoad::Missing)
            .is_none());
        assert!(cache
            .insert("m2".to_string(), ObjectLoad::Corrupt)
            .is_none());
        assert!(cache
            .insert("m3".to_string(), ObjectLoad::Missing)
            .is_none());
        assert!(cache.used <= 256);
        assert!(
            cache.get("m1").is_none(),
            "oldest negative entry must evict"
        );
    }
}
