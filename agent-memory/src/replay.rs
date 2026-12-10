//! Derived-model replay from the archive (P5).
//!
//! The unified Session/Message model is a **derived artifact**: it can always be
//! rebuilt from the immutable raw objects plus the committed capture manifests.
//! Replay never writes to `archive/` or `state/`; the capture facts stay exactly
//! as the collector recorded them.
//!
//! # Generation checkpoints
//!
//! Derived state lives under `<root>/derived/`:
//!
//! ```text
//! derived/state.json                                  checkpoint index
//! derived/generations/g<N>/sources/<key>.json          per-source artifact
//! ```
//!
//! A checkpoint is keyed by `(parserVersion, modelVersion, archiveSchemaVersion)`
//! and stores, per source, the capture generation / observation sequence, the
//! committed record count, the SHA-256 of the last input record, and the artifact
//! digest. Replay **reuses** an entry only when all of those still match the
//! archive; a changed source is re-parsed, an inconsistent checkpoint is
//! discarded (and reported). A new parser version therefore gets its own
//! generation and never mutates an older generation's artifacts.
//!
//! # Honest limitation
//!
//! Provider parsers are whole-source parsers, so a changed source is re-parsed in
//! full. "Resume" here means unchanged sources are **not re-read or re-parsed**;
//! it is not per-record incremental parsing. Source-level checkpoints are the
//! unit that is actually consistent with the parsers.
//!
//! # Fail-closed reading
//!
//! [`read_derived`] only serves an entry from a generation that is not
//! `rebuilding`, whose artifact hash matches, and whose frozen access labels
//! contain the requesting domain. Empty labels (missing permission mapping) and
//! interrupted rebuilds deny.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::archive::{
    hex_sha256, new_id, now_ms, Archive, ArchiveError, Manifest, ManifestRecord,
    ATTACHMENT_SOURCE_KIND,
};
use crate::capture_sqlite::{SqliteCaptureProfile, SqliteReplay};
use crate::model::SessionMessage;

pub const DERIVED_STATE_SCHEMA: &str = "agent-memory/derived-state@1";
pub const DERIVED_SOURCE_SCHEMA: &str = "agent-memory/derived-source@1";
pub const DERIVED_GENERATION_REBUILDING: &str = "rebuilding";
pub const DERIVED_GENERATION_COMPLETE: &str = "complete";
pub const DERIVED_GENERATION_PARTIAL: &str = "partial";

/// Parser/schema generation identity. A replay built with a different identity
/// must never reuse another identity's checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayIdentity {
    pub parser_version: String,
    pub model_version: u32,
    pub archive_schema_version: u32,
}

impl ReplayIdentity {
    /// Default identity: this binary's parser version and the archive schema.
    pub fn current() -> Self {
        Self {
            parser_version: env!("CARGO_PKG_VERSION").to_string(),
            model_version: crate::archive::DERIVED_MODEL_VERSION,
            archive_schema_version: crate::archive::ARCHIVE_SCHEMA_VERSION,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivedSourceEntry {
    pub source: String,
    pub provider: String,
    pub kind: String,
    /// Stable artifact key (first 32 hex of the source SHA-256).
    pub key: String,
    /// Capture generation of the physical source (JSONL/whole-file) ...
    #[serde(default)]
    pub capture_generation: u64,
    /// ... or the observation sequence (SQLite evidence units).
    #[serde(default)]
    pub capture_seq: u64,
    /// `records` or `sqlite_observation`.
    pub input_kind: String,
    /// Records covered by this artifact (JSONL/whole-file).
    #[serde(default)]
    pub records: u64,
    /// SHA-256 of the last covered record (checkpoint boundary).
    #[serde(default)]
    pub record_boundary_sha: String,
    /// Digest of the materialized input object list (whole-file checkpoints).
    #[serde(default)]
    pub input_digest: String,
    /// Frozen reference-level access labels (empty = fail-closed).
    #[serde(default)]
    pub access: Vec<String>,
    pub messages: u64,
    pub sessions: u64,
    pub bytes: u64,
    /// Runtime-root-relative artifact path (`None` for empty/failed sources).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(default)]
    pub artifact_sha256: String,
    /// `ok` | `empty` | `parse_failed` | `unsupported`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub anomalies: Vec<String>,
    pub replayed_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivedGeneration {
    pub generation: u64,
    pub identity: ReplayIdentity,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// `complete` | `partial` | `rebuilding`
    pub status: String,
    #[serde(default)]
    pub sources: Vec<DerivedSourceEntry>,
    #[serde(default)]
    pub anomalies: Vec<String>,
    /// P1 retrieval skeleton (`derived/generations/g<N>/retrieval/`). This is a
    /// rebuildable artifact, never evidence: deleting it changes nothing except
    /// the derived layer, and a replay reproduces the same bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval: Option<RetrievalIndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivedState {
    pub schema: String,
    #[serde(default)]
    pub generations: Vec<DerivedGeneration>,
}

// ---------------------------------------------------------------------------
// Retrieval index skeleton (P1)
// ---------------------------------------------------------------------------
//
// The retrieval artifact lives under the *derived* generation, never beside the
// evidence: it carries the parser generation, the embedding identity (model id,
// dimension, normalization, backend) and the frozen access labels, so a model
// change forces a new generation instead of silently mixing vectors. P1 writes
// the skeleton only: unit identities and their derived location, no vectors and
// no event storage.

pub use crate::recall::semantic::index::{RETRIEVAL_INDEX_SCHEMA, RETRIEVAL_UNIT_PARSER};
pub const RETRIEVAL_GENERATOR_LEXICAL: &str = "lexical-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrievalGenerator {
    /// `lexical` (no embedding configured) or `embedding`.
    pub kind: String,
    /// `lexical-v1` or the frozen `embed-v1;model=…;dim=…;norm=…;backend=…`.
    pub generation_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Vector storage format of this generation (`int4`). Part of the
    /// generation metadata: changing it forces a full rebuild instead of mixing
    /// encodings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
}

impl RetrievalGenerator {
    pub fn lexical() -> Self {
        RetrievalGenerator {
            kind: "lexical".to_string(),
            generation_key: RETRIEVAL_GENERATOR_LEXICAL.to_string(),
            model_id: None,
            dimension: None,
            normalization: None,
            backend: None,
            quantization: None,
        }
    }

    pub fn embedding(spec: &crate::recall::semantic::model::EmbeddingModelSpec) -> Self {
        RetrievalGenerator {
            kind: "embedding".to_string(),
            generation_key: spec.generation_key(),
            model_id: Some(spec.model_id.clone()),
            dimension: Some(spec.dimension),
            normalization: Some(spec.normalization.as_str().to_string()),
            backend: Some(spec.backend.as_str().to_string()),
            quantization: Some(crate::recall::semantic::index::VECTORS_QUANTIZATION.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrievalIndexEntry {
    /// Runtime-root-relative artifact path.
    pub path: String,
    pub sha256: String,
    pub units: u64,
    pub generation_key: String,
    /// `mapped` when every indexed source has a derived session id.
    pub session_mapping: String,
    /// P3 vector artifact of the same generation. `None` for the lexical
    /// generator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectors: Option<RetrievalVectorEntry>,
    /// Binary unit table of the same generation (fixed-width hashes + small
    /// integer ids; keeps the size budget under short sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units_table: Option<RetrievalUnitEntry>,
    /// Relevance threshold generation used by search for this index.
    #[serde(default)]
    pub thresholds_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrievalUnitEntry {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub count: u64,
    pub schema: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrievalVectorEntry {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub dimension: u64,
    /// `int4` scalar quantization (two signed 4-bit values per byte, plus one
    /// f32 scale per unit: `4 + ceil(dimension / 2)` bytes).
    pub quantization: String,
    pub count: u64,
}

/// Outcome of the semantic half of a replay, reported next to the lexical
/// skeleton. A failure here is always a degradation: the lexical index is rebuilt
/// and search keeps working.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaySemanticStatus {
    /// `available` | `degraded` | `disabled`
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub backend: String,
    pub generation_key: String,
    pub dimension: u64,
    pub units: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalUnit {
    unit_sha256: String,
    unit_type: String,
    /// Artifact key of the source (first 32 hex of its path hash); `sources[]`
    /// maps it to the physical source and derived artifact.
    source_key: String,
    /// Committed record this unit was projected from (the readback anchor).
    record_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u64>,
    text_bytes: u64,
    /// 1-based conversational turn (user message + following records); 0 for
    /// records before the first user message.
    turn: u32,
    access: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalSource {
    source: String,
    artifact: String,
    units: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// `mapped` | `unmapped`
    session_mapping: String,
    access: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalVectors {
    path: String,
    sha256: String,
    bytes: u64,
    dimension: u64,
    quantization: &'static str,
    count: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalUnitsTable {
    path: String,
    sha256: String,
    bytes: u64,
    count: u64,
    schema: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalIndex {
    schema: &'static str,
    identity: ReplayIdentity,
    generator: RetrievalGenerator,
    unit_parser: &'static str,
    /// Relevance threshold generation that produced/accepts this index.
    thresholds_version: &'static str,
    /// Fusion identity when the semantic path is configured
    /// (`semantic_cosine_lexical_bonus`); absent for the lexical-only generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    score_fusion: Option<&'static str>,
    /// Bounded lexical weight used by the semantic-dominant fusion; absent for
    /// the lexical-only generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    lexical_bonus: Option<f64>,
    /// Strict intersection of every indexed source's access labels (empty =
    /// fail-closed).
    access: Vec<String>,
    sources: Vec<RetrievalSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vectors: Option<RetrievalVectors>,
    #[serde(rename = "unitsTable")]
    units_table: RetrievalUnitsTable,
    unit_count: u64,
    /// Total normalized unit text bytes (size-budget denominator).
    unit_text_bytes: u64,
}

fn retrieval_rel(storage_dir: &str) -> String {
    crate::recall::semantic::index::retrieval_index_rel_in(storage_dir)
}

/// Byte budget of the decoded-object cache during retrieval-index builds
/// (RPL-02). The old cache kept every distinct object of a build resident —
/// a 3.2 GB archive decoded 3.2 GB of RSS; the cache now evicts past 64 MiB
/// instead, and object reads stay O(reused bytes) for the grouped unit order.
const RETRIEVAL_OBJECT_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Byte-bounded LRU over decoded carrier objects.
///
/// Recency uses a clock-style queue: every hit stamps the entry, and an
/// eviction walk refreshes stamped entries to the back instead of dropping
/// them; a full walk without an eviction falls back to dropping the front
/// entry, so the cap always holds and the walk always terminates.
struct ObjectCache {
    map: std::collections::HashMap<String, (Vec<u8>, u64, u64)>,
    order: std::collections::VecDeque<String>,
    bytes: usize,
    cap: usize,
    tick: u64,
}

impl ObjectCache {
    fn new(cap: usize) -> Self {
        ObjectCache {
            map: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
            bytes: 0,
            cap,
            tick: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<&[u8]> {
        let Some((_, last_use, _)) = self.map.get_mut(key) else {
            return None;
        };
        self.tick += 1;
        *last_use = self.tick;
        Some(self.map.get(key).map(|(bytes, _, _)| bytes.as_slice())?)
    }

    fn put(&mut self, key: String, bytes: Vec<u8>) {
        if bytes.len() > self.cap {
            // A single object larger than the whole cache is used once and
            // dropped; caching it would evict everything else for nothing.
            return;
        }
        if let Some(slot) = self.map.get_mut(&key) {
            self.tick += 1;
            slot.1 = self.tick;
            return;
        }
        self.tick += 1;
        let size = bytes.len();
        self.map.insert(key.clone(), (bytes, self.tick, self.tick));
        self.order.push_back(key);
        self.bytes = self.bytes.saturating_add(size);
        let mut walked = 0usize;
        while self.bytes > self.cap {
            let Some(front) = self.order.pop_front() else {
                break;
            };
            let Some(entry) = self.map.get(&front) else {
                continue;
            };
            let (size, last_use, inserted) = (entry.0.len(), entry.1, entry.2);
            if last_use != inserted && walked <= self.order.len() {
                // Reused since insertion: still hot — move to the back and
                // keep looking for a colder entry.
                self.tick += 1;
                if let Some(slot) = self.map.get_mut(&front) {
                    slot.2 = slot.1;
                }
                self.order.push_back(front);
                walked += 1;
                continue;
            }
            self.map.remove(&front);
            self.bytes = self.bytes.saturating_sub(size);
        }
    }
}

/// Build (or rebuild) the retrieval index of one derived generation.
///
/// Units are projected from the **committed records** (not from the decoded
/// message model), so every vector keeps the exact record identity that
/// `memory_read` resolves. The document is a pure function of the archive, the
/// identity, the generator and the embedding plan: no timestamps, no generation
/// number, no capture ids. Two builds over the same inputs therefore produce
/// identical bytes, including after the whole `derived/` tree was deleted.
fn build_retrieval_index(
    archive: &Archive,
    storage_dir: &str,
    domain: &str,
    entries: &[DerivedSourceEntry],
    identity: &ReplayIdentity,
    generator: &RetrievalGenerator,
    embedding: Option<&crate::recall::semantic::embed::EmbeddingPlan>,
    staging: Option<&ReplayStaging>,
) -> Result<(RetrievalIndexEntry, Option<ReplaySemanticStatus>), ArchiveError> {
    let embedding = match (generator.kind.as_str(), embedding) {
        ("embedding", Some(plan)) => {
            if plan.generation_key() != generator.generation_key {
                return Err(ArchiveError::Embedding(format!(
                    "embedding plan {} does not match generator {}",
                    plan.generation_key(),
                    generator.generation_key
                )));
            }
            Some(plan)
        }
        ("embedding", None) => {
            return Err(ArchiveError::Embedding(
                "embedding_plan_missing".to_string(),
            ))
        }
        _ => None,
    };

    let mut ordered: Vec<&DerivedSourceEntry> = entries.iter().collect();
    ordered.sort_by(|a, b| a.source.cmp(&b.source));

    let mut sources: Vec<RetrievalSource> = Vec::new();
    let mut access_lists: Vec<&Vec<String>> = Vec::new();
    let mut by_source: BTreeMap<String, Option<String>> = BTreeMap::new();

    for entry in &ordered {
        let Some(artifact) = entry.artifact.as_deref() else {
            continue;
        };
        if entry.status != "ok" {
            continue;
        }
        // During a rebuild the just-staged artifact is read from staging; the
        // document still records the final archive-relative path.
        let path = staging
            .and_then(|view| view.read_path(artifact))
            .cloned()
            .unwrap_or_else(|| artifact_abs(archive, artifact));
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        // Minimal typed probe (RPL-02): the artifact DOM was parsed in full
        // only to read `sessions[0].sessionId`. A shape the typed probe does
        // not cover falls back to the DOM read, so every previously accepted
        // artifact is still accepted with the same session mapping.
        #[derive(serde::Deserialize)]
        struct ArtifactDocument {
            #[serde(default)]
            sessions: Vec<ArtifactSession>,
        }
        #[derive(serde::Deserialize)]
        struct ArtifactSession {
            #[serde(rename = "sessionId", default)]
            session_id: Option<String>,
        }
        let session_id = match serde_json::from_slice::<ArtifactDocument>(&raw) {
            Ok(document) => {
                if document.sessions.len() == 1 {
                    document.sessions[0]
                        .session_id
                        .clone()
                        .filter(|value| !value.is_empty())
                } else {
                    None
                }
            }
            Err(_) => {
                let document: Value = match serde_json::from_slice(&raw) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                let sessions = document
                    .get("sessions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if sessions.len() == 1 {
                    sessions[0]
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(|value| value.to_string())
                } else {
                    None
                }
            }
        };
        by_source.insert(entry.source.clone(), session_id.clone());
        let logical_dir = storage_dir.split('-').next().unwrap_or(storage_dir);
        let logical_artifact = artifact
            .strip_prefix(&format!("derived/generations/{storage_dir}/"))
            .map(|rest| format!("derived/generations/{logical_dir}/{rest}"))
            .unwrap_or_else(|| artifact.to_string());
        sources.push(RetrievalSource {
            source: entry.source.clone(),
            artifact: logical_artifact,
            units: 0,
            session_id: session_id.clone(),
            session_mapping: if session_id.is_some() {
                "mapped".to_string()
            } else {
                "unmapped".to_string()
            },
            access: entry.access.clone(),
        });
        access_lists.push(&entry.access);
    }

    // Evidence units in archive order (the same selection as the Archive
    // provider), projected per provider into message / tool-call / tool-result
    // units. Deduplication is per physical source: two sources that captured the
    // same content keep their own vectors (§3.5 "cross-source vectors are never
    // shared").
    //
    // Replay authorizes every object it materializes, so it runs on the
    // content-verified snapshot: one full verification per replay run instead of
    // a stamp-only snapshot whose access tags a writer could have changed
    // (`W1-F27`).
    let manifests = archive.manifests_verified_content()?;
    let evidence = crate::recall::providers::archive::load_units(&manifests);
    let mut units: Vec<RetrievalUnit> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    // Byte-bounded LRU (RPL-02): one decoded object stays resident while its
    // units are projected, then may be evicted; the build's peak memory is the
    // cap, not the archive. The access decision comes from the same snapshot
    // the units were loaded from, and the bytes still go through the verified
    // content-addressed read path.
    let mut object_cache = ObjectCache::new(RETRIEVAL_OBJECT_CACHE_BYTES);
    let mut turns: BTreeMap<String, u32> = BTreeMap::new();
    for unit in &evidence {
        if !by_source.contains_key(&unit.source) {
            continue;
        };
        let mut oversized: Option<Vec<u8>> = None;
        if object_cache.get(&unit.record.object).is_none() {
            manifests.check_object(&unit.record.object, domain)?;
            let bytes = archive.read_object_bytes(&unit.record.object)?;
            if bytes.len() > object_cache.cap {
                // Keep oversized objects in a local buffer for this record
                // without evicting the cache or panicking (`W1-F10`).
                oversized = Some(bytes);
            } else {
                object_cache.put(unit.record.object.clone(), bytes);
            }
        }
        let bytes: &[u8] = match oversized.as_deref() {
            Some(buf) => buf,
            None => match object_cache.get(&unit.record.object) {
                Some(buf) => buf,
                None => continue,
            },
        };
        let start = unit.record.offset as usize;
        let end = start.saturating_add(unit.record.len as usize);
        let Some(slice) = bytes.get(start..end) else {
            continue;
        };
        if hex_sha256(slice) != unit.record.sha256 {
            continue;
        }
        let Some(projection) = crate::recall::providers::archive::project_record(slice) else {
            continue;
        };
        // Turn index is per physical source and mirrors the evaluation contract:
        // a user message opens a turn, records before the first user message are
        // turn 0, and metadata never opens one.
        let turn = {
            let current = turns.entry(unit.source.clone()).or_insert(0);
            if crate::recall::semantic::units::is_user_turn_record(&unit.provider, &projection) {
                *current += 1;
            }
            *current
        };
        for piece in crate::recall::semantic::units::extract(&unit.provider, &projection) {
            let text = crate::recall::semantic::units::normalize_unit_text(&piece.text);
            if text.is_empty() {
                continue;
            }
            let unit_sha = crate::recall::semantic::units::unit_sha256(&text, &piece.unit_type);
            if !seen.insert((unit.source.clone(), unit_sha.clone())) {
                continue;
            }
            units.push(RetrievalUnit {
                unit_sha256: unit_sha,
                unit_type: piece.unit_type,
                source_key: source_key(&unit.source),
                record_sha256: unit.record.sha256.clone(),
                line: unit.record.source_line,
                text_bytes: text.len() as u64,
                turn,
                access: unit.record.access.clone(),
            });
            texts.push(text);
        }
    }

    let vectors = match embedding {
        Some(plan) if !texts.is_empty() => {
            let vectors = plan.embed_batch(&texts).map_err(|error| {
                ArchiveError::Embedding(format!(
                    "{}: {}",
                    error.reason,
                    error.detail.unwrap_or_default()
                ))
            })?;
            if vectors.len() != texts.len() {
                return Err(ArchiveError::Embedding(format!(
                    "embedding returned {} vectors for {} units",
                    vectors.len(),
                    texts.len()
                )));
            }
            let mut blob: Vec<u8> = Vec::new();
            for vector in &vectors {
                blob.extend_from_slice(&crate::recall::semantic::index::quantize_vector(vector));
            }
            let relative = crate::recall::semantic::index::vectors_rel_in(storage_dir);
            let path = staging
                .map(|view| view.write_path(&relative))
                .unwrap_or_else(|| artifact_abs(archive, &relative));
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| ArchiveError::Io(crate::error::AppError::io(parent, error)))?;
            }
            fs::write(&path, &blob)
                .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&path, error)))?;
            let logical_dir = storage_dir.split('-').next().unwrap_or(storage_dir);
            Some((
                relative,
                RetrievalVectors {
                    // Canonical logical path inside `index.json` keeps the
                    // retrieval artifact byte-identical across immutable
                    // revision directories (`g1` vs `g1-r2`) and across compact.
                    path: crate::recall::semantic::index::vectors_rel_in(logical_dir),
                    sha256: hex_sha256(&blob),
                    bytes: blob.len() as u64,
                    dimension: plan.spec.dimension,
                    quantization: crate::recall::semantic::index::VECTORS_QUANTIZATION,
                    count: vectors.len() as u64,
                },
            ))
        }
        _ => None,
    };

    // One pass over the projected units (RPL-02): the per-source tally used to
    // rescan every unit per source (O(S × U)).
    let mut unit_tally: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
    for unit in &units {
        *unit_tally.entry(unit.source_key.as_str()).or_insert(0) += 1;
    }
    for source in &mut sources {
        let key = source_key(&source.source);
        source.units = unit_tally.get(key.as_str()).copied().unwrap_or(0);
    }

    let rows: Vec<crate::recall::semantic::index::UnitRow> = units
        .iter()
        .map(|unit| crate::recall::semantic::index::UnitRow {
            unit_sha256: unit.unit_sha256.clone(),
            unit_type: unit.unit_type.clone(),
            source_key: unit.source_key.clone(),
            record_sha256: unit.record_sha256.clone(),
            line: unit.line,
            text_bytes: unit.text_bytes,
            turn: unit.turn,
            access: unit.access.clone(),
        })
        .collect();
    let table_bytes =
        crate::recall::semantic::index::encode_unit_table(&rows).map_err(ArchiveError::Corrupt)?;
    let table_relative = crate::recall::semantic::index::units_rel_in(storage_dir);
    let table_path = staging
        .map(|view| view.write_path(&table_relative))
        .unwrap_or_else(|| artifact_abs(archive, &table_relative));
    if let Some(parent) = table_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(parent, error)))?;
    }
    fs::write(&table_path, &table_bytes)
        .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&table_path, error)))?;
    let logical_dir = storage_dir.split('-').next().unwrap_or(storage_dir);
    let units_table = RetrievalUnitsTable {
        path: crate::recall::semantic::index::units_rel_in(logical_dir),
        sha256: hex_sha256(&table_bytes),
        bytes: table_bytes.len() as u64,
        count: units.len() as u64,
        schema: crate::recall::semantic::index::UNITS_SCHEMA,
    };

    let access = intersection(&access_lists);
    let session_mapping = if sources
        .iter()
        .all(|source| source.session_mapping == "mapped")
    {
        "mapped"
    } else {
        "unmapped"
    };
    let document = RetrievalIndex {
        schema: RETRIEVAL_INDEX_SCHEMA,
        identity: identity.clone(),
        generator: generator.clone(),
        unit_parser: RETRIEVAL_UNIT_PARSER,
        thresholds_version: crate::recall::semantic::relevance::ARCHIVE_RELEVANCE_VERSION,
        score_fusion: (generator.kind == "embedding")
            .then_some(crate::recall::semantic::relevance::SCORE_FUSION),
        lexical_bonus: (generator.kind == "embedding")
            .then_some(crate::recall::semantic::relevance::LEXICAL_BONUS),
        access,
        sources,
        vectors: vectors.as_ref().map(|(_, doc_vectors)| doc_vectors.clone()),
        units_table: units_table.clone(),
        unit_count: units.len() as u64,
        unit_text_bytes: rows.iter().map(|row| row.text_bytes).sum(),
    };
    let path = match staging {
        Some(view) => view.write_path(&retrieval_rel(storage_dir)),
        None => archive.root().join(retrieval_rel(storage_dir)),
    };
    // Compact JSON: the index is a machine artifact, and the size budget counts
    // its bytes against the indexed source text.
    let data =
        serde_json::to_vec(&document).map_err(|error| ArchiveError::Corrupt(error.to_string()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(parent, error)))?;
    }
    fs::write(&path, &data)
        .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&path, error)))?;
    let semantic = embedding.map(|plan| ReplaySemanticStatus {
        status: "available".to_string(),
        reason: None,
        backend: plan.backend().to_string(),
        generation_key: plan.generation_key(),
        dimension: plan.spec.dimension,
        units: document.unit_count,
        detail: None,
    });
    let entry_units = RetrievalUnitEntry {
        path: table_relative,
        sha256: units_table.sha256.clone(),
        bytes: units_table.bytes,
        count: units_table.count,
        schema: units_table.schema.to_string(),
    };
    let entry_vectors = vectors
        .as_ref()
        .map(|(physical_rel, vectors)| RetrievalVectorEntry {
            path: physical_rel.clone(),
            sha256: vectors.sha256.clone(),
            bytes: vectors.bytes,
            dimension: vectors.dimension,
            quantization: vectors.quantization.to_string(),
            count: vectors.count,
        });
    Ok((
        RetrievalIndexEntry {
            path: retrieval_rel(storage_dir),
            sha256: hex_sha256(&data),
            units: document.unit_count,
            generation_key: generator.generation_key.clone(),
            session_mapping: session_mapping.to_string(),
            vectors: entry_vectors,
            units_table: Some(entry_units),
            thresholds_version: crate::recall::semantic::relevance::ARCHIVE_RELEVANCE_VERSION
                .to_string(),
        },
        semantic,
    ))
}

impl Default for DerivedState {
    fn default() -> Self {
        Self {
            schema: DERIVED_STATE_SCHEMA.to_string(),
            generations: Vec::new(),
        }
    }
}

fn state_path(archive: &Archive) -> PathBuf {
    archive.root().join("derived").join("state.json")
}

pub fn load_state(archive: &Archive) -> Result<DerivedState, ArchiveError> {
    let path = state_path(archive);
    let raw = match read_contained_regular_file(archive.root(), &["derived", "state.json"]) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(DerivedState::default()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(ArchiveError::Corrupt(format!(
                "derived/state.json failed containment check: {error}"
            )));
        }
        Err(error) => return Err(ArchiveError::Io(crate::error::AppError::io(&path, error))),
    };
    let state: DerivedState = serde_json::from_slice(&raw)
        .map_err(|error| ArchiveError::Corrupt(format!("derived/state.json: {error}")))?;
    if state.schema != DERIVED_STATE_SCHEMA {
        return Err(ArchiveError::Corrupt(format!(
            "unsupported derived state schema {}",
            state.schema
        )));
    }
    Ok(state)
}

fn save_state(archive: &Archive, state: &DerivedState) -> Result<(), ArchiveError> {
    let path = state_path(archive);
    let data = serde_json::to_string_pretty(state)
        .map_err(|error| ArchiveError::Corrupt(error.to_string()))?;
    crate::config::atomic_write(&path, data.as_bytes())?;
    Ok(())
}

/// What coverage needs to know about the current parser generation.
#[derive(Debug, Clone)]
pub struct CheckpointSnapshot {
    pub generation: Option<u64>,
    pub status: String,
    /// Latest entry per source path.
    pub entries: BTreeMap<String, DerivedSourceEntry>,
    pub anomalies: Vec<String>,
}

pub fn checkpoint_snapshot(archive: &Archive) -> Result<CheckpointSnapshot, ArchiveError> {
    let identity = ReplayIdentity::current();
    checkpoint_snapshot_for(archive, &identity)
}

pub fn checkpoint_snapshot_for(
    archive: &Archive,
    identity: &ReplayIdentity,
) -> Result<CheckpointSnapshot, ArchiveError> {
    let state = load_state(archive)?;
    let Some(generation) = state
        .generations
        .iter()
        .filter(|generation| &generation.identity == identity)
        .max_by_key(|generation| generation.generation)
    else {
        return Ok(CheckpointSnapshot {
            generation: None,
            status: "absent".to_string(),
            entries: BTreeMap::new(),
            anomalies: Vec::new(),
        });
    };
    let mut entries = BTreeMap::new();
    for entry in &generation.sources {
        entries.insert(entry.source.clone(), entry.clone());
    }
    let mut anomalies = generation.anomalies.clone();
    // Cheap consistency check: an `ok` checkpoint whose artifact disappeared is
    // not usable. Hash verification stays in `read_derived` (avoid reading every
    // artifact on every coverage call).
    for entry in entries.values_mut() {
        if entry.status == "ok" {
            let present = entry
                .artifact
                .as_deref()
                .map(|relative| artifact_abs(archive, relative).exists())
                .unwrap_or(false);
            if !present {
                anomalies.push(format!(
                    "derived artifact for {} is missing; checkpoint is inconsistent",
                    entry.source
                ));
                entry.status = "inconsistent".to_string();
            }
        }
    }
    if generation.status == DERIVED_GENERATION_REBUILDING {
        anomalies.push(format!(
            "derived generation {} was interrupted mid-rebuild; derived reads are denied until a replay completes",
            generation.generation
        ));
    }
    Ok(CheckpointSnapshot {
        generation: Some(generation.generation),
        status: generation.status.clone(),
        entries,
        anomalies,
    })
}

// ---------------------------------------------------------------------------
// Replay input inventory
// ---------------------------------------------------------------------------

struct SourceInput {
    source: String,
    provider: String,
    kind: String,
    generation: u64,
    capture_seq: u64,
    input_kind: String,
    records: Vec<ManifestRecord>,
    /// Bytes that must be materialized for the parser (JSONL/whole-file).
    stream_objects: Vec<(u64, String, String)>,
    /// Digest of the stream object list (whole-file checkpoints need it: such a
    /// capture has no per-record boundary).
    input_digest: String,
    access: Vec<String>,
}

fn stream_digest(objects: &[(u64, String, String)]) -> String {
    let mut canonical = Vec::new();
    for (offset, sha, role) in objects {
        canonical.extend_from_slice(offset.to_string().as_bytes());
        canonical.push(b':');
        canonical.extend_from_slice(sha.as_bytes());
        canonical.push(b':');
        canonical.extend_from_slice(role.as_bytes());
        canonical.push(b'\n');
    }
    hex_sha256(&canonical)
}

fn intersection(lists: &[&Vec<String>]) -> Vec<String> {
    let mut iter = lists.iter();
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    let mut out: BTreeSet<String> = first.iter().cloned().collect();
    for list in iter {
        let other: BTreeSet<String> = list.iter().cloned().collect();
        out = out.intersection(&other).cloned().collect();
    }
    out.into_iter().collect()
}

fn collect_inputs(archive: &Archive) -> Result<Vec<SourceInput>, ArchiveError> {
    let manifests = archive.manifests()?;
    let mut by_source: BTreeMap<String, Vec<&Manifest>> = BTreeMap::new();
    for manifest in manifests.iter() {
        if manifest.source.kind == ATTACHMENT_SOURCE_KIND {
            continue;
        }
        by_source
            .entry(manifest.source.path.clone())
            .or_default()
            .push(manifest);
    }
    let mut out = Vec::new();
    for (source, group) in by_source {
        let last = group.last().expect("non-empty group");
        let provider = last.provider.clone();
        let kind = last.source.kind.clone();
        if kind == "sqlite" {
            let sqlite = last.source.sqlite.as_ref();
            let mut access_lists: Vec<&Vec<String>> = Vec::new();
            for manifest in &group {
                for object in &manifest.objects {
                    access_lists.push(&object.access);
                }
            }
            let access = intersection(&access_lists);
            out.push(SourceInput {
                source,
                provider,
                kind,
                generation: last.source.generation,
                capture_seq: sqlite.map(|sqlite| sqlite.capture_seq).unwrap_or(0),
                input_kind: "sqlite_observation".to_string(),
                records: Vec::new(),
                stream_objects: Vec::new(),
                input_digest: String::new(),
                access,
            });
            continue;
        }
        if kind == "whole_file" || kind == "compressed_jsonl_file" {
            // Every full capture is a complete replacement; the latest manifest
            // is the current evidence for this physical source.
            let role = if kind == "compressed_jsonl_file" {
                "decoded"
            } else {
                "whole_file"
            };
            let object = last
                .objects
                .iter()
                .find(|object| object.role == role)
                .or_else(|| last.objects.first());
            let mut stream_objects = Vec::new();
            let mut access_lists: Vec<&Vec<String>> = Vec::new();
            if let Some(object) = object {
                stream_objects.push((
                    object.source_offset.unwrap_or(0),
                    object.sha256.clone(),
                    object.role.clone(),
                ));
            }
            for object in &last.objects {
                access_lists.push(&object.access);
            }
            let input_digest = stream_digest(&stream_objects);
            out.push(SourceInput {
                source,
                provider,
                kind,
                generation: last.source.generation.max(1),
                capture_seq: 0,
                input_kind: "records".to_string(),
                records: last.records.clone(),
                stream_objects,
                input_digest,
                access: intersection(&access_lists),
            });
            continue;
        }

        // JSONL incremental: the maximum capture generation is the current
        // evidence generation. Older generations stay readable but are not the
        // input of this replay.
        let max_generation = group
            .iter()
            .map(|manifest| manifest.source.generation)
            .max()
            .unwrap_or(1);
        let mut records: Vec<ManifestRecord> = Vec::new();
        let mut stream_objects: Vec<(u64, String, String)> = Vec::new();
        let mut access_lists: Vec<&Vec<String>> = Vec::new();
        for manifest in &group {
            if manifest.source.generation != max_generation {
                continue;
            }
            records.extend(manifest.records.iter().cloned());
            for object in &manifest.objects {
                if object.role == "whole_file" || object.role == "append_range" {
                    stream_objects.push((
                        object.source_offset.unwrap_or(manifest.source.range_start),
                        object.sha256.clone(),
                        object.role.clone(),
                    ));
                }
            }
            for record in &manifest.records {
                access_lists.push(&record.access);
            }
        }
        stream_objects.sort_by_key(|(offset, _, _)| *offset);
        stream_objects.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        let input_digest = stream_digest(&stream_objects);
        out.push(SourceInput {
            source,
            provider,
            kind,
            generation: max_generation,
            capture_seq: 0,
            input_kind: "records".to_string(),
            records,
            stream_objects,
            input_digest,
            access: intersection(&access_lists),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Artifacts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DerivedSession {
    session_id: String,
    messages: Vec<SessionMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DerivedArtifact {
    schema: String,
    source: String,
    provider: String,
    kind: String,
    identity: ReplayIdentity,
    capture_generation: u64,
    capture_seq: u64,
    input_kind: String,
    records: u64,
    record_boundary_sha: String,
    input_digest: String,
    access: Vec<String>,
    sessions: Vec<DerivedSession>,
}

pub fn source_key(source: &str) -> String {
    hex_sha256(source.as_bytes())[..32].to_string()
}

fn artifact_rel(storage_dir: &str, key: &str) -> String {
    format!("derived/generations/{storage_dir}/sources/{key}.json")
}

/// Re-point an artifact relative path from the previous immutable revision to
/// the new storage directory (no-op when they are the same or the path does
/// not carry the expected prefix).
fn rebase_artifact(relative: &str, previous: Option<&str>, storage_dir: &str) -> String {
    let Some(previous) = previous else {
        return relative.to_string();
    };
    if previous == storage_dir {
        return relative.to_string();
    }
    let prefix = format!("derived/generations/{previous}/");
    match relative.strip_prefix(&prefix) {
        Some(rest) => format!("derived/generations/{storage_dir}/{rest}"),
        None => relative.to_string(),
    }
}

/// The storage directory (`g1`, `g1-r2`, ...) a committed generation's
/// artifacts live under, parsed from any relative path it records.
fn generation_storage_dir(generation: &DerivedGeneration) -> Option<String> {
    let relative = generation
        .retrieval
        .as_ref()
        .map(|retrieval| retrieval.path.as_str())
        .or_else(|| {
            generation
                .sources
                .iter()
                .find_map(|entry| entry.artifact.as_deref())
        })?;
    let rest = relative.strip_prefix("derived/generations/")?;
    let dir = rest.split('/').next()?;
    if dir.is_empty() {
        None
    } else {
        Some(dir.to_string())
    }
}

/// Parse the monotonic revision number of a storage dir name (`g<N>` -> `1`,
/// `g<N>-r<rev>` -> `rev`).
fn parse_revision_number(dir: &str, generation: u64) -> Option<u64> {
    let base = format!("g{generation}");
    if dir == base {
        return Some(1);
    }
    let suffix = dir.strip_prefix(&format!("{base}-r"))?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u64>().ok().filter(|&rev| rev >= 2)
}

/// Strictly monotonic next revision directory `g<N>-r<rev>` (`rev >= 2`).
/// Even after older revisions (e.g. `r2`) have been pruned, the counter only
/// advances past `max(current_revision, max_existing_on_disk)` so a delayed
/// reader can NEVER open a newly allocated revision at a previously pruned path.
fn next_revision_storage_dir(
    generations_root: &Path,
    generation: u64,
    previous_storage_dir: Option<&str>,
) -> String {
    let mut highest = previous_storage_dir
        .and_then(|dir| parse_revision_number(dir, generation))
        .unwrap_or(1);
    if let Ok(entries) = fs::read_dir(generations_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(rev) = parse_revision_number(name, generation) {
                highest = highest.max(rev);
            }
        }
    }
    let mut revision = highest.saturating_add(1).max(2);
    loop {
        let candidate = format!("g{generation}-r{revision}");
        if !generations_root.join(&candidate).exists() {
            return candidate;
        }
        revision = revision.saturating_add(1);
    }
}

/// Read a regular file strictly contained below `root` along `relative_segments`,
/// refusing symlinks/junctions/reparse points on every traversed component and
/// binding the opened file handle back to `root` (`W1-F14`).
pub(crate) fn read_contained_regular_file(
    root: &Path,
    relative_segments: &[&str],
) -> io::Result<Vec<u8>> {
    use std::io::Read as _;

    if relative_segments.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty derived relative path",
        ));
    }
    let canonical_root = fs::canonicalize(root)?;
    let mut cur = root.to_path_buf();
    for (idx, seg) in relative_segments.iter().enumerate() {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || seg.contains('/')
            || seg.contains('\\')
            || seg.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe derived path component",
            ));
        }
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur)?;
        if crate::recall::port::reader::is_link_or_reparse(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "symlink or reparse point refused in derived path",
            ));
        }
        let is_leaf = idx + 1 == relative_segments.len();
        if !is_leaf && !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "non-directory component in derived path",
            ));
        }
        if is_leaf && !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "non-regular leaf in derived path",
            ));
        }
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        open_opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(0x20000); // O_NOFOLLOW
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(0x0100); // O_NOFOLLOW
    }
    let mut file = open_opts.open(&cur)?;
    let handle_meta = file.metadata()?;
    if crate::recall::port::reader::is_link_or_reparse(&handle_meta) || !handle_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "opened derived handle is not a regular non-link file",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetFinalPathNameByHandleW(
                hFile: *mut std::ffi::c_void,
                lpszFilePath: *mut u16,
                cchFilePath: u32,
                dwFlags: u32,
            ) -> u32;
        }
        let raw = file.as_raw_handle();
        let needed = unsafe { GetFinalPathNameByHandleW(raw, std::ptr::null_mut(), 0, 0) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u16; needed as usize + 1];
        let written =
            unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if written == 0 || written as usize >= buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot resolve final path of opened derived file",
            ));
        }
        let final_path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..written as usize]));
        if !final_path.starts_with(&canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "opened derived handle escapes archive root",
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let canonical_leaf = fs::canonicalize(&cur)?;
        if !canonical_leaf.starts_with(&canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "derived path escapes archive root",
            ));
        }
        let leaf_meta = fs::symlink_metadata(&canonical_leaf)?;
        if leaf_meta.dev() != handle_meta.dev() || leaf_meta.ino() != handle_meta.ino() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "derived file identity changed across open",
            ));
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Validate that a state-recorded artifact relative path stays strictly within
/// `<archive_root>/derived/generations/g<N>[-r<rev>]/...` with normal components only.
fn resolve_validated_artifact_path(
    archive: &Archive,
    generation: u64,
    relative: &str,
) -> Result<PathBuf, ArchiveError> {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return Err(ArchiveError::Corrupt(format!(
            "invalid derived artifact path {relative:?}"
        )));
    }
    let parts: Vec<&str> = relative.split('/').collect();
    if parts.len() < 4 || parts[0] != "derived" || parts[1] != "generations" {
        return Err(ArchiveError::Corrupt(format!(
            "derived artifact path escapes generations root: {relative:?}"
        )));
    }
    if parse_revision_number(parts[2], generation).is_none() {
        return Err(ArchiveError::Corrupt(format!(
            "derived artifact storage dir mismatch: {relative:?}"
        )));
    }
    let mut abs = archive.root().to_path_buf();
    for seg in parts {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ArchiveError::Corrupt(format!(
                "unsafe derived artifact path component: {relative:?}"
            )));
        }
        abs.push(seg);
    }
    Ok(abs)
}

/// Staging view for a rebuild. Everything a replay produces is written under a
/// `derived/tmp` root that mirrors the archive layout, and moved into the real
/// archive only after the whole build (artifacts, retrieval index, embedding
/// vectors) succeeded. A failure before the publish keeps the previous
/// generation's artifacts and `state.json` byte-for-byte intact — restoring
/// the state entry alone cannot protect a generation whose artifact files were
/// already overwritten in place.
struct ReplayStaging {
    /// Artifact relative path → staged file to read instead of the archive
    /// path (the rebuild re-reads what it just wrote).
    artifact_overrides: BTreeMap<String, PathBuf>,
    /// Staging root the outputs are written into, keeping the final relative
    /// paths in the produced documents.
    write_root: PathBuf,
}

impl ReplayStaging {
    /// The staged path a final archive-relative path is written to.
    fn write_path(&self, relative: &str) -> PathBuf {
        self.write_root
            .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    /// The file an artifact reference resolves to during the rebuild.
    fn read_path(&self, relative: &str) -> Option<&PathBuf> {
        self.artifact_overrides.get(relative)
    }
}

fn artifact_abs(archive: &Archive, relative: &str) -> PathBuf {
    archive
        .root()
        .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

fn artifact_digest(archive: &Archive, relative: &str) -> Option<String> {
    let path = artifact_abs(archive, relative);
    fs::read(path).ok().map(|bytes| hex_sha256(&bytes))
}

/// Serialize one source artifact — into the staging root when a rebuild is in
/// flight, so the previous generation's file stays untouched until the whole
/// build succeeded and the publish moves everything at once.
fn write_artifact(
    archive: &Archive,
    staging_root: Option<&Path>,
    storage_dir: &str,
    input: &SourceInput,
    identity: &ReplayIdentity,
    sessions: Vec<DerivedSession>,
) -> Result<(String, String, u64), ArchiveError> {
    let key = source_key(&input.source);
    let relative = artifact_rel(storage_dir, &key);
    let path = match staging_root {
        Some(root) => root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR)),
        None => artifact_abs(archive, &relative),
    };
    let artifact = DerivedArtifact {
        schema: DERIVED_SOURCE_SCHEMA.to_string(),
        source: input.source.clone(),
        provider: input.provider.clone(),
        kind: input.kind.clone(),
        identity: identity.clone(),
        capture_generation: input.generation,
        capture_seq: input.capture_seq,
        input_kind: input.input_kind.clone(),
        records: input.records.len() as u64,
        record_boundary_sha: input
            .records
            .last()
            .map(|record| record.sha256.clone())
            .unwrap_or_default(),
        input_digest: input.input_digest.clone(),
        access: input.access.clone(),
        sessions,
    };
    let data = serde_json::to_vec_pretty(&artifact)
        .map_err(|error| ArchiveError::Corrupt(error.to_string()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(parent, error)))?;
    }
    #[cfg(test)]
    replay_probe::enter(replay_probe::Point::StagedArtifactWrite, &path);
    fs::write(&path, &data)
        .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&path, error)))?;
    Ok((relative, hex_sha256(&data), data.len() as u64))
}

/// Read one artifact through its reference handle.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivedReadMeta {
    pub derived_ref: String,
    pub generation: u64,
    pub source: String,
    pub parser_version: String,
    pub model_version: u32,
    pub sha256: String,
    pub bytes: u64,
    pub access: Vec<String>,
    pub verified: bool,
}

pub fn read_derived(
    archive: &Archive,
    derived_ref: &str,
    domain: &str,
) -> Result<(Vec<u8>, DerivedReadMeta), ArchiveError> {
    if domain.is_empty() {
        return Err(ArchiveError::AccessDenied(
            "empty access domain (fail-closed)".to_string(),
        ));
    }
    let rest = derived_ref
        .strip_prefix("derived:")
        .ok_or_else(|| ArchiveError::NotFound(format!("derived ref {derived_ref}")))?;
    let (generation_raw, key) = rest
        .split_once(':')
        .ok_or_else(|| ArchiveError::NotFound(format!("derived ref {derived_ref}")))?;
    let generation_number: u64 = generation_raw
        .parse()
        .map_err(|_| ArchiveError::NotFound(format!("derived ref {derived_ref}")))?;
    if key.is_empty() {
        return Err(ArchiveError::NotFound(format!("derived ref {derived_ref}")));
    }
    // Retry once from fresh `derived/state.json` if a concurrent replay swept
    // an older revision between reading state and opening its artifact.
    for attempt in 0..2 {
        let state = load_state(archive)?;
        let generation = state
            .generations
            .iter()
            .find(|generation| generation.generation == generation_number)
            .ok_or_else(|| {
                ArchiveError::NotFound(format!("derived generation {generation_number}"))
            })?;
        if generation.status == DERIVED_GENERATION_REBUILDING {
            return Err(ArchiveError::AccessDenied(format!(
                "derived generation {generation_number} is rebuilding (fail-closed)"
            )));
        }
        let entry = generation
            .sources
            .iter()
            .find(|entry| entry.key == key && entry.status == "ok")
            .ok_or_else(|| {
                ArchiveError::NotFound(format!(
                    "derived entry {key} in generation {generation_number} is not readable"
                ))
            })?;
        if entry.access.is_empty() {
            return Err(ArchiveError::AccessDenied(format!(
                "derived entry {key} has no access mapping (fail-closed)"
            )));
        }
        if !entry.access.iter().any(|value| value == domain) {
            return Err(ArchiveError::AccessDenied(format!(
                "derived entry {key} is not visible to domain {domain:?}"
            )));
        }
        let relative = entry.artifact.as_deref().ok_or_else(|| {
            ArchiveError::NotFound(format!("derived entry {key} has no artifact"))
        })?;
        let abs = resolve_validated_artifact_path(archive, generation_number, relative)?;
        let segments: Vec<&str> = relative.split('/').collect();
        let bytes = match read_contained_regular_file(archive.root(), &segments) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound && attempt == 0 => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ArchiveError::NotFound(format!(
                    "derived artifact {relative}"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(ArchiveError::Corrupt(format!(
                    "derived artifact {relative} failed containment check: {error}"
                )));
            }
            Err(error) => {
                return Err(ArchiveError::Io(crate::error::AppError::io(&abs, error)));
            }
        };
        let actual = hex_sha256(&bytes);
        if actual != entry.artifact_sha256 {
            if attempt == 0 {
                continue;
            }
            return Err(ArchiveError::Integrity(format!(
                "derived artifact {relative} hashes to {actual}, checkpoint says {}",
                entry.artifact_sha256
            )));
        }
        let meta = DerivedReadMeta {
            derived_ref: format!("derived:{}:{}", generation_number, key),
            generation: generation_number,
            source: entry.source.clone(),
            parser_version: generation.identity.parser_version.clone(),
            model_version: generation.identity.model_version,
            sha256: actual,
            bytes: bytes.len() as u64,
            access: entry.access.clone(),
            verified: true,
        };
        return Ok((bytes, meta));
    }
    unreachable!()
}

// ---------------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaySourceReport {
    pub source: String,
    pub provider: String,
    pub kind: String,
    /// replayed | reused | empty | parse_failed | unsupported
    pub status: String,
    pub input_kind: String,
    pub records: u64,
    pub records_replayed: u64,
    pub capture_generation: u64,
    pub capture_seq: u64,
    pub messages: u64,
    pub sessions: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_ref: Option<String>,
    pub checkpoint_reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub anomalies: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayReport {
    pub ok: bool,
    /// `resumed` (same parser/model generation) or `new_generation`.
    pub mode: String,
    pub generation: u64,
    pub identity: ReplayIdentity,
    pub sources: Vec<ReplaySourceReport>,
    pub reused_sources: u64,
    pub replayed_sources: u64,
    pub failed_sources: u64,
    pub messages: u64,
    pub manifest_digest_before: String,
    pub manifest_digest_after: String,
    pub derived_state_path: String,
    /// P1/P3 retrieval artifact built for this generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval: Option<RetrievalIndexEntry>,
    /// P3 semantic half: available, degraded (explicit reason) or disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<ReplaySemanticStatus>,
    #[serde(default)]
    pub anomalies: Vec<String>,
}

/// Scratch directory for materialized sources. It lives under `derived/tmp/`
/// (never inside `archive/`) and is removed when replay ends.
struct Prepared {
    temp: PathBuf,
}

impl Prepared {
    fn new(archive: &Archive) -> Result<Self, ArchiveError> {
        let base = archive.root().join("derived").join("tmp");
        fs::create_dir_all(&base).map_err(|error| crate::error::AppError::io(&base, error))?;
        let temp = base.join(new_id("replay"));
        fs::create_dir_all(&temp).map_err(|error| crate::error::AppError::io(&temp, error))?;
        Ok(Self { temp })
    }

    fn path(&self, key: &str, extension: &str) -> PathBuf {
        self.temp.join(format!("{key}.{extension}"))
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp);
    }
}

fn manifest_digest(manifests: &[Manifest]) -> String {
    // Full committed-manifest bytes, not a selected projection: replay must not
    // change any capture fact (including access tags, locators and attachments).
    let bytes = serde_json::to_vec(manifests).unwrap_or_default();
    hex_sha256(&bytes)
}

fn parse_stream(provider: &str, path: &Path, source: &str) -> Result<Vec<DerivedSession>, String> {
    let text = path
        .to_str()
        .ok_or_else(|| "materialized path is not valid UTF-8".to_string())?;
    let messages = crate::load_messages(provider, text)?;
    let session_id = session_id_from_source(source);
    Ok(vec![DerivedSession {
        session_id,
        messages,
    }])
}

fn session_id_from_source(source: &str) -> String {
    let name = Path::new(source)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| source.to_string());
    name.trim_end_matches(".jsonl")
        .trim_end_matches(".jsonl.zst")
        .trim_end_matches(".json")
        .to_string()
}

fn replay_records(
    archive: &Archive,
    input: &SourceInput,
    domain: &str,
    prepared: &Prepared,
) -> Result<Vec<DerivedSession>, ArchiveError> {
    let key = source_key(&input.source);
    let mut bytes = Vec::new();
    for (_, sha, _) in &input.stream_objects {
        let chunk = archive.reader(domain).read_object(sha)?;
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() && !input.records.is_empty() {
        return Err(ArchiveError::Integrity(format!(
            "source {} has {} committed records but no object bytes",
            input.source,
            input.records.len()
        )));
    }
    let extension = if input.kind == "compressed_jsonl_file" {
        "jsonl"
    } else {
        Path::new(&input.source)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("json")
    };
    let path = prepared.path(&key, extension);
    fs::write(&path, &bytes)
        .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&path, error)))?;
    parse_stream(&input.provider, &path, &input.source)
        .map_err(|error| ArchiveError::Corrupt(format!("{}: {error}", input.source)))
}

// -- SQLite observation materialization --------------------------------------

fn sql_value(value: &Value) -> rusqlite::types::Value {
    match value {
        Value::Null => rusqlite::types::Value::Null,
        Value::Bool(flag) => rusqlite::types::Value::Integer(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                rusqlite::types::Value::Integer(integer)
            } else if let Some(float) = number.as_f64() {
                rusqlite::types::Value::Real(float)
            } else {
                rusqlite::types::Value::Null
            }
        }
        Value::String(text) => rusqlite::types::Value::Text(text.clone()),
        Value::Array(_) => rusqlite::types::Value::Text(value.to_string()),
        Value::Object(map) => {
            if let Some(hex) = map.get("blob_hex").and_then(Value::as_str) {
                match decode_hex(hex) {
                    Some(bytes) => rusqlite::types::Value::Blob(bytes),
                    None => rusqlite::types::Value::Null,
                }
            } else if let Some(hex) = map.get("invalid_utf8_hex").and_then(Value::as_str) {
                match decode_hex(hex) {
                    Some(bytes) => rusqlite::types::Value::Blob(bytes),
                    None => rusqlite::types::Value::Null,
                }
            } else {
                rusqlite::types::Value::Text(value.to_string())
            }
        }
    }
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(((high << 4) | low) as u8);
    }
    Some(out)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Materialize a readable SQLite database at one observation point.
///
/// The baseline's `CREATE TABLE` statements supply the schema (they are stored
/// in the committed manifest); the replayed row state supplies the row
/// contents. Inserts run with `PRAGMA foreign_keys = OFF` and in parent-first
/// table order, so a child row that appears before its parent in the delta
/// stream cannot fail the rebuild; `PRAGMA foreign_key_check` afterwards
/// reports (never fails) any residual violation. This is the observation-point
/// state, not a byte-level reconstruction of the live file (P3 never claims the
/// latter).
/// Pre-existing tests pin the OpenCode profile ordering; production resolves
/// the profile from the committed baseline evidence.
#[cfg(test)]
fn materialize_observation(
    replay: &SqliteReplay,
    ddl: &BTreeMap<String, String>,
    prepared: &Prepared,
    key: &str,
) -> Result<(PathBuf, Vec<String>), String> {
    materialize_observation_in(&SqliteCaptureProfile::OPENCODE, replay, ddl, prepared, key)
}

fn materialize_observation_in(
    profile: &SqliteCaptureProfile,
    replay: &SqliteReplay,
    ddl: &BTreeMap<String, String>,
    prepared: &Prepared,
    key: &str,
) -> Result<(PathBuf, Vec<String>), String> {
    if ddl.is_empty() {
        return Err("baseline manifest exposes no table schema".to_string());
    }
    let out = prepared.path(key, "db");
    if out.exists() {
        let _ = fs::remove_file(&out);
    }
    let conn = rusqlite::Connection::open(&out).map_err(|error| format!("open output: {error}"))?;
    // Disposable scratch database (RPL-01): it is rebuilt from evidence on
    // every replay and is never a host source, so the durability knobs can all
    // trade safety for insert speed. `foreign_keys = OFF` keeps parent-first
    // insert order optional (the rebuild inserts parents first anyway and
    // reports residual violations through `foreign_key_check`).
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;\n\
         PRAGMA journal_mode = MEMORY;\n\
         PRAGMA synchronous = OFF;\n\
         PRAGMA temp_store = MEMORY;\n\
         PRAGMA cache_size = -65536;",
    )
    .map_err(|error| format!("disable foreign keys: {error}"))?;
    // Parent tables first (profile replay order: OpenCode materializes project
    // → session/session_v2 → message/session_message → part/todo), then any
    // remaining tables by name.
    let ordered_tables: Vec<&String> = {
        let mut tables: Vec<&String> = replay.tables.keys().collect();
        tables.sort_by_key(|table| {
            profile
                .replay_order
                .iter()
                .position(|known| known == table)
                .unwrap_or(usize::MAX)
        });
        tables
    };
    for table in &ordered_tables {
        let Some(create) = ddl.get(*table) else {
            continue;
        };
        conn.execute_batch(create)
            .map_err(|error| format!("create {table}: {error}"))?;
    }
    for (name, sql) in ddl {
        if replay.tables.contains_key(name) {
            continue;
        }
        // Schema without archived rows (e.g. an empty table) still materializes.
        let _ = conn.execute_batch(sql);
    }
    // One transaction for the whole materialization and one prepared statement
    // per table (RPL-01): per-row prepare calls re-parsed the INSERT for every
    // row and the implicit per-statement transactions fsync-paged per row.
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("begin transaction: {error}"))?;
    for table in &ordered_tables {
        let rows = match replay.tables.get(*table) {
            Some(rows) => rows,
            None => continue,
        };
        let prepared_sql = |columns: &[String]| -> String {
            let placeholders: Vec<String> = (1..=columns.len()).map(|i| format!("?{i}")).collect();
            format!(
                "INSERT OR REPLACE INTO {} ({}) VALUES ({})",
                quote_ident(table),
                columns
                    .iter()
                    .map(|column| quote_ident(column))
                    .collect::<Vec<_>>()
                    .join(", "),
                placeholders.join(", ")
            )
        };
        match replay
            .columns
            .get(*table)
            .filter(|columns| !columns.is_empty())
        {
            Some(columns) => {
                // Declared column order: one layout for the whole table, one
                // prepared statement, one execute per row.
                let mut statement = tx
                    .prepare(&prepared_sql(columns))
                    .map_err(|error| format!("prepare insert {table}: {error}"))?;
                for row in rows.values() {
                    let Some(object) = row.as_object() else {
                        continue;
                    };
                    let params: Vec<rusqlite::types::Value> = columns
                        .iter()
                        .map(|column| {
                            object
                                .get(column)
                                .map(sql_value)
                                .unwrap_or(rusqlite::types::Value::Null)
                        })
                        .collect();
                    statement
                        .execute(rusqlite::params_from_iter(params.iter()))
                        .map_err(|error| format!("insert into {table}: {error}"))?;
                }
            }
            None => {
                // No declared order (legacy evidence): the SQL followed each
                // row's own key order. Rows export with a consistent key set,
                // so one statement per distinct layout — compared by key-set
                // shape, never by a per-row clone of the key list.
                let mut layouts: Vec<(Vec<String>, rusqlite::Statement<'_>)> = Vec::new();
                for row in rows.values() {
                    let Some(object) = row.as_object() else {
                        continue;
                    };
                    let index = match layouts.iter().position(|(known, _)| {
                        known.len() == object.len()
                            && known.iter().all(|column| object.contains_key(column))
                    }) {
                        Some(index) => index,
                        None => {
                            let layout: Vec<String> = object.keys().cloned().collect();
                            let statement = tx
                                .prepare(&prepared_sql(&layout))
                                .map_err(|error| format!("prepare insert {table}: {error}"))?;
                            layouts.push((layout, statement));
                            layouts.len() - 1
                        }
                    };
                    let (layout, statement) = layouts.get_mut(index).expect("layout exists");
                    let params: Vec<rusqlite::types::Value> = layout
                        .iter()
                        .map(|column| {
                            object
                                .get(column)
                                .map(sql_value)
                                .unwrap_or(rusqlite::types::Value::Null)
                        })
                        .collect();
                    statement
                        .execute(rusqlite::params_from_iter(params.iter()))
                        .map_err(|error| format!("insert into {table}: {error}"))?;
                }
            }
        }
    }
    tx.commit()
        .map_err(|error| format!("commit materialization: {error}"))?;
    // Optional integrity report: violations are returned, never fatal.
    let mut violations = Vec::new();
    if let Ok(mut statement) = conn.prepare("PRAGMA foreign_key_check") {
        if let Ok(mut rows) = statement.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if let Ok(table) = row.get::<_, String>(0) {
                    violations.push(format!("foreign_key_check: {table}"));
                }
            }
        }
    }
    drop(conn);
    Ok((out, violations))
}

fn replay_sqlite(
    archive: &Archive,
    input: &SourceInput,
    domain: &str,
    prepared: &Prepared,
) -> Result<(Vec<DerivedSession>, Vec<String>), ArchiveError> {
    let replay = crate::capture_sqlite::replay_sqlite(archive, &input.source, None, domain)?;
    let baselines = crate::capture_sqlite::sqlite_baselines(archive, &input.source)?;
    let baseline = baselines
        .iter()
        .find(|baseline| baseline.capture_seq == replay.baseline_capture_seq)
        .ok_or_else(|| {
            ArchiveError::Integrity(format!(
                "SQLite replay for {} references missing baseline {}",
                input.source, replay.baseline_capture_seq
            ))
        })?;
    let key = source_key(&input.source);
    let (db, fk_violations) =
        materialize_observation_in(baseline.profile(), &replay, &baseline.ddl, prepared, &key)
            .map_err(|error| ArchiveError::Corrupt(format!("{}: {error}", input.source)))?;
    let mut session_ids: Vec<String> = Vec::new();
    let mut found_table = false;
    for table in ["session_v2", "session"] {
        if let Some(rows) = replay.tables.get(table) {
            found_table = true;
            session_ids.extend(
                rows.values()
                    .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_string)),
            );
        }
    }
    if !found_table {
        return Err(ArchiveError::Corrupt(format!(
            "{}: replayed observation has no session table",
            input.source
        )));
    }
    session_ids.sort();
    session_ids.dedup();
    let mut sessions = Vec::new();
    let mut anomalies = Vec::new();
    // foreign_key_check findings are reported (the rebuild itself is
    // foreign-key-safe), never silently swallowed.
    anomalies.extend(fk_violations);
    for session_id in session_ids {
        if !session_id.starts_with("ses_") {
            // The ported loader's SQLite reference contract requires an
            // OpenCode-style `ses_` id. Anything else is reported, never guessed.
            anomalies.push(format!(
                "session {session_id:?} does not use the ses_ id shape; not parseable by the ported loader"
            ));
            continue;
        }
        let source_ref = format!("sqlite:{}:{}", db.display(), session_id);
        match crate::providers::opencode::load_messages_sqlite(&source_ref) {
            Ok(messages) => sessions.push(DerivedSession {
                session_id,
                messages,
            }),
            Err(error) => {
                anomalies.push(format!("session {session_id}: {error}"));
            }
        }
    }
    Ok((sessions, anomalies))
}

// -- replay driver -----------------------------------------------------------

fn checkpoint_consistent(
    archive: &Archive,
    entry: &DerivedSourceEntry,
    input: &SourceInput,
    generation_status: &str,
) -> bool {
    if generation_status == DERIVED_GENERATION_REBUILDING || entry.status != "ok" {
        return false;
    }
    if entry.provider != input.provider || entry.kind != input.kind {
        return false;
    }
    if entry.input_kind != input.input_kind {
        return false;
    }
    if entry.input_kind == "sqlite_observation" {
        if entry.capture_seq != input.capture_seq {
            return false;
        }
    } else {
        let boundary = input
            .records
            .last()
            .map(|record| record.sha256.clone())
            .unwrap_or_default();
        if entry.capture_generation != input.generation
            || entry.records != input.records.len() as u64
            || entry.record_boundary_sha != boundary
            || entry.input_digest != input.input_digest
        {
            return false;
        }
    }
    let Some(relative) = entry.artifact.as_deref() else {
        return false;
    };
    artifact_digest(archive, relative)
        .map(|digest| digest == entry.artifact_sha256)
        .unwrap_or(false)
}

fn entry_messages(archive: &Archive, entry: &DerivedSourceEntry) -> Option<(u64, u64)> {
    let relative = entry.artifact.as_deref()?;
    let bytes = fs::read(artifact_abs(archive, relative)).ok()?;
    let artifact: DerivedArtifact = serde_json::from_slice(&bytes).ok()?;
    let messages: u64 = artifact
        .sessions
        .iter()
        .map(|session| session.messages.len() as u64)
        .sum();
    Some((messages, artifact.sessions.len() as u64))
}

/// Replay the archive into the derived layer.
///
/// `domain` is the access domain used for every object read (fail-closed). The
/// retrieval index is built with the lexical generator; an embedding generation
/// is produced by [`replay_with_plan`].
pub fn replay(
    archive: &Archive,
    identity: &ReplayIdentity,
    domain: &str,
) -> Result<ReplayReport, ArchiveError> {
    replay_with_generator(archive, identity, domain, &RetrievalGenerator::lexical())
}

/// Replay with an explicit generator. `embedding` is required when the generator
/// is an embedding generation (`ArchiveError::Embedding` otherwise); a lexical
/// generator never writes vectors.
pub fn replay_with_generator(
    archive: &Archive,
    identity: &ReplayIdentity,
    domain: &str,
    generator: &RetrievalGenerator,
) -> Result<ReplayReport, ArchiveError> {
    replay_inner(archive, identity, domain, generator, None)
}

/// Replay with the configured embedding plan: units are projected from the
/// committed records, embedded once, and written to the same derived generation
/// as the index. A model failure is an error here so the caller can decide to
/// rebuild lexically and report the degradation; it never corrupts the archive.
pub fn replay_with_plan(
    archive: &Archive,
    identity: &ReplayIdentity,
    domain: &str,
    plan: &crate::recall::semantic::embed::EmbeddingPlan,
) -> Result<ReplayReport, ArchiveError> {
    let generator = RetrievalGenerator::embedding(&plan.spec);
    replay_inner(archive, identity, domain, &generator, Some(plan))
}

fn replay_inner(
    archive: &Archive,
    identity: &ReplayIdentity,
    domain: &str,
    generator: &RetrievalGenerator,
    embedding: Option<&crate::recall::semantic::embed::EmbeddingPlan>,
) -> Result<ReplayReport, ArchiveError> {
    if domain.is_empty() {
        return Err(ArchiveError::AccessDenied(
            "empty access domain (fail-closed)".to_string(),
        ));
    }
    let _lock = archive.acquire_derived_lock()?;

    let manifests_before = archive.manifests()?;
    let manifest_digest_before = manifest_digest(&manifests_before);
    let inputs = collect_inputs(archive)?;
    let prepared = Prepared::new(archive)?;

    let mut state = load_state(archive)?;
    // A generation is reused only for the same parser identity **and** the same
    // retrieval generator key: switching the embedding model must allocate a new
    // generation instead of overwriting another model's vectors in place.
    let wanted_key = generator.generation_key.clone();
    let wanted_quantization = crate::recall::semantic::index::VECTORS_QUANTIZATION;
    let existing_index = state.generations.iter().position(|generation| {
        &generation.identity == identity
            && match generation.retrieval.as_ref() {
                Some(retrieval) => {
                    retrieval.generation_key == wanted_key
                        && (generator.kind != "embedding"
                            || retrieval
                                .vectors
                                .as_ref()
                                .map(|vectors| vectors.quantization == wanted_quantization)
                                .unwrap_or(false))
                }
                None => generator.kind == "lexical",
            }
    });
    let (generation_number, mode) = match existing_index {
        Some(index) => (state.generations[index].generation, "resumed"),
        None => (
            state
                .generations
                .iter()
                .map(|generation| generation.generation)
                .max()
                .unwrap_or(0)
                + 1,
            "new_generation",
        ),
    };
    let rebuilding_existing = existing_index.is_some();
    let previous_storage_dir =
        existing_index.and_then(|index| generation_storage_dir(&state.generations[index]));
    // Immutable revisioned storage: a brand-new generation keeps the canonical
    // `g<N>` layout (preserving `derived/generations/g1/...` for fresh builds),
    // while rebuilding an existing generation — or any residue already at
    // `g<N>` — writes a fresh `g<N>-r<rev>` directory and NEVER touches the
    // live one. The one commit point is the state write; a failure leaves the
    // old directory byte-for-byte intact with no rollback rename.
    let generations_root = archive.root().join("derived").join("generations");
    let canonical_storage_dir = format!("g{generation_number}");
    let storage_dir =
        if rebuilding_existing || generations_root.join(&canonical_storage_dir).exists() {
            next_revision_storage_dir(
                &generations_root,
                generation_number,
                previous_storage_dir.as_deref(),
            )
        } else {
            canonical_storage_dir
        };
    let now = now_ms();
    let mut generation = match existing_index {
        Some(index) => state.generations.remove(index),
        None => DerivedGeneration {
            generation: generation_number,
            identity: identity.clone(),
            created_at_ms: now,
            updated_at_ms: now,
            status: DERIVED_GENERATION_COMPLETE.to_string(),
            sources: Vec::new(),
            anomalies: Vec::new(),
            retrieval: None,
        },
    };
    // NO early `rebuilding` write: `derived/state.json` and the previous
    // generation's artifact files stay byte-for-byte untouched until the
    // whole build succeeded and the atomic generation-directory switch below
    // commits. The old pre-write made every staging failure look like an
    // interrupted rebuild (and left the marker behind); now a crash or a
    // staging failure anywhere before the commit point leaves readers serving
    // the last complete generation.
    let prior_status = generation.status.clone();

    let previous_entries: BTreeMap<String, DerivedSourceEntry> = generation
        .sources
        .iter()
        .map(|entry| (entry.source.clone(), entry.clone()))
        .collect();
    // Everything the rebuild produces lands in staging first; the previous
    // generation's artifact files (and retrieval files) are only replaced by
    // the publish step after the whole build succeeded.
    let staging_root = prepared.temp.join("publish");
    let mut staged_artifacts: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut new_entries: Vec<DerivedSourceEntry> = Vec::new();
    let mut reports: Vec<ReplaySourceReport> = Vec::new();
    let mut anomalies: Vec<String> = Vec::new();
    if prior_status == DERIVED_GENERATION_REBUILDING {
        anomalies.push(format!(
            "generation {generation_number} was left in rebuilding state by an interrupted run; entries were replayed from the archive instead of reused"
        ));
    }

    // Pass 1 — checkpoint reuse / empty / unsupported decisions, in input
    // order. These only read the archive, so the per-source entry and report
    // are parked in an index-keyed slot and emitted later in the same order.
    let mut slots: Vec<Option<(DerivedSourceEntry, ReplaySourceReport)>> =
        (0..inputs.len()).map(|_| None).collect();
    let mut per_input_anomalies: Vec<Vec<String>> = (0..inputs.len()).map(|_| Vec::new()).collect();
    let mut parse_indices: Vec<usize> = Vec::new();
    for (input_index, input) in inputs.iter().enumerate() {
        let key = source_key(&input.source);
        let previous = previous_entries.get(&input.source);
        if let Some(previous) = previous {
            if checkpoint_consistent(archive, previous, input, &prior_status) {
                let (messages, sessions) = entry_messages(archive, previous).unwrap_or((0, 0));
                slots[input_index] = Some((
                    previous.clone(),
                    ReplaySourceReport {
                        source: input.source.clone(),
                        provider: input.provider.clone(),
                        kind: input.kind.clone(),
                        status: "reused".to_string(),
                        input_kind: input.input_kind.clone(),
                        records: input.records.len() as u64,
                        records_replayed: 0,
                        capture_generation: input.generation,
                        capture_seq: input.capture_seq,
                        messages,
                        sessions,
                        artifact: previous.artifact.as_deref().map(|relative| {
                            rebase_artifact(relative, previous_storage_dir.as_deref(), &storage_dir)
                        }),
                        artifact_sha256: Some(previous.artifact_sha256.clone()),
                        derived_ref: Some(format!("derived:{generation_number}:{key}")),
                        checkpoint_reused: true,
                        error: None,
                        anomalies: previous.anomalies.clone(),
                    },
                ));
                continue;
            }
            if previous.status == "ok" {
                per_input_anomalies[input_index].push(format!(
                    "{}: checkpoint did not match the archive; replayed from raw objects",
                    input.source
                ));
            }
        }

        if input.input_kind == "records"
            && input.records.is_empty()
            && input.stream_objects.is_empty()
        {
            slots[input_index] = Some((
                DerivedSourceEntry {
                    source: input.source.clone(),
                    provider: input.provider.clone(),
                    kind: input.kind.clone(),
                    key: key.clone(),
                    capture_generation: input.generation,
                    capture_seq: 0,
                    input_kind: input.input_kind.clone(),
                    records: 0,
                    record_boundary_sha: String::new(),
                    input_digest: input.input_digest.clone(),
                    access: input.access.clone(),
                    messages: 0,
                    sessions: 0,
                    bytes: 0,
                    artifact: None,
                    artifact_sha256: String::new(),
                    status: "empty".to_string(),
                    error: None,
                    anomalies: Vec::new(),
                    replayed_at_ms: now_ms(),
                },
                ReplaySourceReport {
                    source: input.source.clone(),
                    provider: input.provider.clone(),
                    kind: input.kind.clone(),
                    status: "empty".to_string(),
                    input_kind: input.input_kind.clone(),
                    records: 0,
                    records_replayed: 0,
                    capture_generation: input.generation,
                    capture_seq: input.capture_seq,
                    messages: 0,
                    sessions: 0,
                    artifact: None,
                    artifact_sha256: None,
                    derived_ref: None,
                    checkpoint_reused: false,
                    error: None,
                    anomalies: Vec::new(),
                },
            ));
            continue;
        }

        if !crate::SUPPORTED_PROVIDERS.contains(&input.provider.as_str())
            || !matches!(
                input.kind.as_str(),
                "jsonl_file" | "whole_file" | "compressed_jsonl_file" | "sqlite"
            )
        {
            let error = format!(
                "unsupported provider/kind {:?}/{:?}; not in the P0 support matrix",
                input.provider, input.kind
            );
            per_input_anomalies[input_index].push(format!("{}: {error}", input.source));
            slots[input_index] = Some((
                DerivedSourceEntry {
                    source: input.source.clone(),
                    provider: input.provider.clone(),
                    kind: input.kind.clone(),
                    key: key.clone(),
                    capture_generation: input.generation,
                    capture_seq: input.capture_seq,
                    input_kind: input.input_kind.clone(),
                    records: input.records.len() as u64,
                    record_boundary_sha: input
                        .records
                        .last()
                        .map(|record| record.sha256.clone())
                        .unwrap_or_default(),
                    input_digest: input.input_digest.clone(),
                    access: input.access.clone(),
                    messages: 0,
                    sessions: 0,
                    bytes: 0,
                    artifact: None,
                    artifact_sha256: String::new(),
                    status: "unsupported".to_string(),
                    error: Some(error.clone()),
                    anomalies: Vec::new(),
                    replayed_at_ms: now_ms(),
                },
                ReplaySourceReport {
                    source: input.source.clone(),
                    provider: input.provider.clone(),
                    kind: input.kind.clone(),
                    status: "unsupported".to_string(),
                    input_kind: input.input_kind.clone(),
                    records: input.records.len() as u64,
                    records_replayed: 0,
                    capture_generation: input.generation,
                    capture_seq: input.capture_seq,
                    messages: 0,
                    sessions: 0,
                    artifact: None,
                    artifact_sha256: None,
                    derived_ref: None,
                    checkpoint_reused: false,
                    error: Some(error),
                    anomalies: Vec::new(),
                },
            ));
            continue;
        }

        parse_indices.push(input_index);
    }

    // Pass 2 — independent per-source parsing. Each source materializes its own
    // `<source_key>.*` scratch file inside the staging temp dir, so workers
    // never share a path; results come back in input order.
    let parse_inputs: Vec<&SourceInput> =
        parse_indices.iter().map(|&index| &inputs[index]).collect();
    let parsed: Vec<Result<(Vec<DerivedSession>, Vec<String>), String>> =
        crate::parallel::map_ordered(&parse_inputs, 8, |_, input| {
            match input.input_kind.as_str() {
                "sqlite_observation" => replay_sqlite(archive, input, domain, &prepared)
                    .map_err(|error| error.to_string()),
                _ => replay_records(archive, input, domain, &prepared)
                    .map_err(|error| error.to_string())
                    .map(|sessions| (sessions, Vec::new())),
            }
        });

    // Pass 3 — serialize artifact writes and entry/report assembly in the same
    // input order the serial loop used, so `derived/generations/*` and every
    // report vector are order-for-order identical.
    for (input_index, result) in parse_indices.iter().copied().zip(parsed) {
        let input = &inputs[input_index];
        let key = source_key(&input.source);
        match result {
            Ok((sessions, source_anomalies)) => {
                let (relative, sha, bytes) = write_artifact(
                    archive,
                    Some(&staging_root),
                    &storage_dir,
                    input,
                    identity,
                    sessions.clone(),
                )?;
                let staged_path =
                    staging_root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
                staged_artifacts.insert(relative.clone(), staged_path);
                let messages: u64 = sessions
                    .iter()
                    .map(|session| session.messages.len() as u64)
                    .sum();
                slots[input_index] = Some((
                    DerivedSourceEntry {
                        source: input.source.clone(),
                        provider: input.provider.clone(),
                        kind: input.kind.clone(),
                        key: key.clone(),
                        capture_generation: input.generation,
                        capture_seq: input.capture_seq,
                        input_kind: input.input_kind.clone(),
                        records: input.records.len() as u64,
                        record_boundary_sha: input
                            .records
                            .last()
                            .map(|record| record.sha256.clone())
                            .unwrap_or_default(),
                        input_digest: input.input_digest.clone(),
                        access: input.access.clone(),
                        messages,
                        sessions: sessions.len() as u64,
                        bytes,
                        artifact: Some(relative.clone()),
                        artifact_sha256: sha.clone(),
                        status: "ok".to_string(),
                        error: None,
                        anomalies: source_anomalies.clone(),
                        replayed_at_ms: now_ms(),
                    },
                    ReplaySourceReport {
                        source: input.source.clone(),
                        provider: input.provider.clone(),
                        kind: input.kind.clone(),
                        status: "replayed".to_string(),
                        input_kind: input.input_kind.clone(),
                        records: input.records.len() as u64,
                        records_replayed: input.records.len() as u64,
                        capture_generation: input.generation,
                        capture_seq: input.capture_seq,
                        messages,
                        sessions: sessions.len() as u64,
                        artifact: Some(relative),
                        artifact_sha256: Some(sha),
                        derived_ref: Some(format!("derived:{generation_number}:{key}")),
                        checkpoint_reused: false,
                        error: None,
                        anomalies: source_anomalies,
                    },
                ));
            }
            Err(error) => {
                per_input_anomalies[input_index]
                    .push(format!("{}: replay parse failed: {error}", input.source));
                slots[input_index] = Some((
                    DerivedSourceEntry {
                        source: input.source.clone(),
                        provider: input.provider.clone(),
                        kind: input.kind.clone(),
                        key: key.clone(),
                        capture_generation: input.generation,
                        capture_seq: input.capture_seq,
                        input_kind: input.input_kind.clone(),
                        records: input.records.len() as u64,
                        record_boundary_sha: input
                            .records
                            .last()
                            .map(|record| record.sha256.clone())
                            .unwrap_or_default(),
                        input_digest: input.input_digest.clone(),
                        access: input.access.clone(),
                        messages: 0,
                        sessions: 0,
                        bytes: 0,
                        artifact: None,
                        artifact_sha256: String::new(),
                        status: "parse_failed".to_string(),
                        error: Some(error.clone()),
                        anomalies: Vec::new(),
                        replayed_at_ms: now_ms(),
                    },
                    ReplaySourceReport {
                        source: input.source.clone(),
                        provider: input.provider.clone(),
                        kind: input.kind.clone(),
                        status: "parse_failed".to_string(),
                        input_kind: input.input_kind.clone(),
                        records: input.records.len() as u64,
                        records_replayed: input.records.len() as u64,
                        capture_generation: input.generation,
                        capture_seq: input.capture_seq,
                        messages: 0,
                        sessions: 0,
                        artifact: None,
                        artifact_sha256: None,
                        derived_ref: None,
                        checkpoint_reused: false,
                        error: Some(error),
                        anomalies: Vec::new(),
                    },
                ));
            }
        }
    }

    // Emit entries, reports and anomalies in input order (the serial loop's
    // exact order, including the within-source anomaly ordering).
    for input_index in 0..inputs.len() {
        if let Some((entry, report)) = slots[input_index].take() {
            new_entries.push(entry);
            reports.push(report);
        }
        anomalies.extend(per_input_anomalies[input_index].drain(..));
    }

    // Keep entries for sources that no longer exist in the archive (history is
    // not silently rewritten), but never count them as current coverage.
    for (source, entry) in &previous_entries {
        if !new_entries
            .iter()
            .any(|candidate| &candidate.source == source)
        {
            new_entries.push(entry.clone());
        }
    }

    generation.sources = new_entries;
    generation.status = if reports
        .iter()
        .any(|report| report.status == "parse_failed" || report.status == "unsupported")
    {
        DERIVED_GENERATION_PARTIAL.to_string()
    } else {
        DERIVED_GENERATION_COMPLETE.to_string()
    };
    generation.anomalies = anomalies.clone();
    // P1: rebuild the retrieval skeleton for this generation. It is derived and
    // purely rebuildable; failure here never touches evidence.
    //
    // The whole build runs against staging: the artifact reads go through the
    // staged files, and the index / units table / vectors land under `derived/
    // tmp` too. Nothing in the previous generation is replaced until the build
    // and the publish both succeeded, so a failure keeps the previous
    // generation byte-for-byte (state entry AND files).
    let mut staging = ReplayStaging {
        artifact_overrides: staged_artifacts,
        write_root: staging_root,
    };
    // Carried-over artifacts: reused checkpoints and history entries still
    // point at the previous (immutable) revision. Their recorded path is
    // rewritten to the new storage directory and the bytes are copied into
    // staging from the untouched live revision, so the retrieval index and the
    // committed state both reference the new revision and the new directory is
    // complete.
    let previous_prefix = previous_storage_dir
        .as_deref()
        .filter(|previous| *previous != storage_dir)
        .map(|previous| format!("derived/generations/{previous}/"));
    for entry in &mut generation.sources {
        let Some(relative) = entry.artifact.clone() else {
            continue;
        };
        if staging.artifact_overrides.contains_key(&relative) {
            // Already written under the new storage directory.
            continue;
        }
        let new_relative = match previous_prefix.as_deref() {
            Some(prefix) => match relative.strip_prefix(prefix) {
                Some(rest) => format!("derived/generations/{storage_dir}/{rest}"),
                None => relative.clone(),
            },
            None => relative.clone(),
        };
        let live = artifact_abs(archive, &relative);
        let staged = staging.write_path(&new_relative);
        if let Some(parent) = staged.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&live, error)))?;
        }
        fs::copy(&live, &staged)
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&live, error)))?;
        staging
            .artifact_overrides
            .insert(new_relative.clone(), staged);
        entry.artifact = Some(new_relative);
    }
    let (retrieval, semantic) = match build_retrieval_index(
        archive,
        &storage_dir,
        domain,
        &generation.sources,
        identity,
        generator,
        embedding,
        Some(&staging),
    ) {
        Ok(value) => value,
        Err(error) => {
            // No live file and no state byte was touched in this replay: the
            // previous generation keeps serving reads exactly as it was, so
            // there is nothing to restore. (The old code wrote a `rebuilding`
            // state first and repaired it here; the pre-write is gone.)
            return Err(error);
        }
    };
    // Publish: the staged files plus every carried-over artifact form the
    // complete new generation directory. Everything is verified and synced in
    // staging, then published under a fresh storage name and committed with
    // the single atomic `derived/state.json` write.
    #[cfg(test)]
    replay_probe::enter(
        replay_probe::Point::BeforeCommit,
        &staging.write_path(&retrieval.path),
    );
    let mut staged_artifacts = staging.artifact_overrides.clone();
    staged_artifacts.insert(retrieval.path.clone(), staging.write_path(&retrieval.path));
    if let Some(units_table) = retrieval.units_table.as_ref() {
        staged_artifacts.insert(
            units_table.path.clone(),
            staging.write_path(&units_table.path),
        );
    }
    if let Some(vectors) = retrieval.vectors.as_ref() {
        staged_artifacts.insert(vectors.path.clone(), staging.write_path(&vectors.path));
    }
    // Verify EVERY artifact the new state will reference, staged or copied:
    // the switch may only publish a generation whose bytes match the hashes
    // the state is about to carry.
    for entry in &generation.sources {
        let Some(relative) = entry.artifact.as_deref() else {
            continue;
        };
        let staged = staging.write_path(relative);
        let bytes = fs::read(&staged)
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&staged, error)))?;
        let digest = hex_sha256(&bytes);
        if digest != entry.artifact_sha256 {
            return Err(ArchiveError::Integrity(format!(
                "staged artifact {relative} hashes to {digest}, checkpoint says {}",
                entry.artifact_sha256
            )));
        }
    }
    for relative in [
        Some(retrieval.path.as_str()),
        retrieval
            .units_table
            .as_ref()
            .map(|table| table.path.as_str()),
        retrieval
            .vectors
            .as_ref()
            .map(|vectors| vectors.path.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        let staged = staging.write_path(relative);
        let bytes = fs::read(&staged).map_err(|error| {
            ArchiveError::Integrity(format!(
                "staged retrieval output {relative} is unreadable: {error}"
            ))
        })?;
        let digest = hex_sha256(&bytes);
        let expected = if relative == retrieval.path {
            retrieval.sha256.as_str()
        } else if retrieval
            .units_table
            .as_ref()
            .is_some_and(|table| table.path == relative)
        {
            retrieval
                .units_table
                .as_ref()
                .map(|table| table.sha256.as_str())
                .unwrap_or_default()
        } else {
            retrieval
                .vectors
                .as_ref()
                .map(|vectors| vectors.sha256.as_str())
                .unwrap_or_default()
        };
        if expected.is_empty() || digest != expected {
            return Err(ArchiveError::Integrity(format!(
                "staged retrieval output {relative} hashes to {digest}, expected {expected}"
            )));
        }
    }

    // Every byte the committed state will reference is fsynced before the one
    // atomic commit point, so a crash right after the state write cannot leave
    // a state that points at a short/unsynced new generation.
    let mut staged_files: BTreeSet<PathBuf> = BTreeSet::new();
    for entry in &generation.sources {
        if let Some(relative) = entry.artifact.as_deref() {
            staged_files.insert(staging.write_path(relative));
        }
    }
    for relative in [
        Some(retrieval.path.as_str()),
        retrieval
            .units_table
            .as_ref()
            .map(|table| table.path.as_str()),
        retrieval
            .vectors
            .as_ref()
            .map(|vectors| vectors.path.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        staged_files.insert(staging.write_path(relative));
    }
    for staged in staged_files {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staged)
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&staged, error)))?;
        file.sync_all()
            .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&staged, error)))?;
    }

    // ONE atomic commit point: publish the complete new storage directory
    // under a name that did not exist before (never renaming or mutating the
    // live revision), then write `derived/state.json`. Readers keep resolving
    // the old state to the old directory until this write lands; any failure
    // before or inside `save_state` merely removes the uncommitted new
    // revision. The previous generation directory was never touched, so there
    // is no rollback rename to fail.
    let staging_dir = staging
        .write_root
        .join("derived")
        .join("generations")
        .join(&storage_dir);
    if !staging_dir.is_dir() {
        return Err(ArchiveError::Integrity(format!(
            "the rebuilt generation directory {} is missing",
            staging_dir.display()
        )));
    }
    fs::create_dir_all(&generations_root)
        .map_err(|error| ArchiveError::Io(crate::error::AppError::io(&generations_root, error)))?;
    let new_storage_dir = generations_root.join(&storage_dir);
    if new_storage_dir.exists() {
        return Err(ArchiveError::Integrity(format!(
            "refusing to overwrite the existing generation directory {}",
            new_storage_dir.display()
        )));
    }
    if let Err(error) = fs::rename(&staging_dir, &new_storage_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(ArchiveError::Io(crate::error::AppError::io(
            &staging_dir,
            error,
        )));
    }

    generation.retrieval = Some(retrieval.clone());
    generation.updated_at_ms = now_ms();
    state.generations.push(generation);
    if let Err(error) = save_state(archive, &state) {
        // The commit never landed: remove only the uncommitted new revision.
        let _ = fs::remove_dir_all(&new_storage_dir);
        return Err(error);
    }
    // Committed: keep the immediately superseded revision on disk as a
    // one-revision grace window so any in-flight reader that loaded `state.json`
    // right before commit finishes cleanly; reap strictly older unreferenced
    // revisions of this logical generation so disk usage stays bounded.
    let gen_prefix = format!("g{generation_number}-r");
    let keep_previous = previous_storage_dir.as_deref();
    if let Ok(entries) = fs::read_dir(&generations_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let belongs_to_generation =
                name == format!("g{generation_number}") || name.starts_with(&gen_prefix);
            if belongs_to_generation
                && name != storage_dir
                && keep_previous.map(|prev| prev != name).unwrap_or(true)
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    let manifests_after = archive.manifests()?;
    let manifest_digest_after = manifest_digest(&manifests_after);
    let replayed_sources = reports
        .iter()
        .filter(|report| report.status == "replayed")
        .count() as u64;
    let reused_sources = reports
        .iter()
        .filter(|report| report.status == "reused")
        .count() as u64;
    let failed_sources = reports
        .iter()
        .filter(|report| report.status == "parse_failed" || report.status == "unsupported")
        .count() as u64;
    let messages = reports.iter().map(|report| report.messages).sum();
    Ok(ReplayReport {
        ok: failed_sources == 0 && manifest_digest_before == manifest_digest_after,
        mode: mode.to_string(),
        generation: generation_number,
        identity: identity.clone(),
        sources: reports,
        reused_sources,
        replayed_sources,
        failed_sources,
        messages,
        manifest_digest_before,
        manifest_digest_after,
        derived_state_path: state_path(archive).to_string_lossy().to_string(),
        retrieval: Some(retrieval),
        semantic,
        anomalies,
    })
}

#[cfg(test)]
mod replay_probe {
    //! Deterministic injection points for the replay commit-boundary tests.
    //!
    //! Test builds only: `#[cfg(test)]` keeps the module (and its call sites)
    //! out of release binaries, so production code has no branch here (same
    //! pattern as `archive::ledger_probe`). The staged-write failure the
    //! commit-boundary tests need is a path a racing thread cannot hit
    //! reliably — the hook plants the obstruction at the exact path.
    use std::path::Path;
    use std::sync::{Arc, Mutex, OnceLock};

    /// Where a test may inject.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Point {
        /// Just before a staged source artifact is written; the payload is
        /// the staged destination path.
        StagedArtifactWrite,
        /// Just before the staged outputs are hash-verified and committed;
        /// the payload is the staged retrieval index path.
        BeforeCommit,
    }

    type Hook = Arc<dyn Fn(Point, &Path) + Send + Sync + 'static>;

    fn slot() -> &'static Mutex<Option<Hook>> {
        static HOOK: OnceLock<Mutex<Option<Hook>>> = OnceLock::new();
        HOOK.get_or_init(|| Mutex::new(None))
    }

    /// Install the hook that runs at every [`Point`].
    pub(crate) fn set(hook: Hook) {
        if let Ok(mut slot) = slot().lock() {
            *slot = Some(hook);
        }
    }

    /// Remove the installed hook.
    pub(crate) fn clear() {
        if let Ok(mut slot) = slot().lock() {
            *slot = None;
        }
    }

    /// Run the installed hook, if any.
    pub(crate) fn enter(point: Point, path: &Path) {
        let hook = slot().lock().ok().and_then(|slot| slot.clone());
        if let Some(hook) = hook {
            hook(point, path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::capture_source;

    #[test]
    fn source_keys_are_stable_and_bounded() {
        let key = source_key("C:/synthetic/rollout-1.jsonl");
        assert_eq!(key.len(), 32);
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(key, source_key("C:/synthetic/rollout-1.jsonl"));
        assert_ne!(key, source_key("C:/synthetic/rollout-2.jsonl"));
    }

    #[test]
    fn hex_marker_decoding_is_strict() {
        assert_eq!(decode_hex("00ff10"), Some(vec![0x00, 0xff, 0x10]));
        assert_eq!(decode_hex("0"), None);
        assert_eq!(decode_hex("zz"), None);
    }

    #[test]
    fn object_cache_evicts_past_the_byte_cap_and_respects_recency() {
        // RPL-02: the decoded-object cache must stay inside its byte budget
        // (the unbounded map used to grow with the whole archive), and a
        // recently reused object must outlive an older untouched one.
        let mut cache = ObjectCache::new(250);
        cache.put("a".to_string(), vec![0u8; 100]);
        cache.put("b".to_string(), vec![0u8; 100]);
        assert!(cache.get("a").is_some(), "a is cached");
        // Touching `a` refreshes it; inserting `c` must evict `b`, not `a`.
        assert!(cache.get("a").is_some());
        cache.put("c".to_string(), vec![0u8; 100]);
        assert!(cache.get("a").is_some(), "recently used object survives");
        assert!(cache.get("b").is_none(), "cold object evicted");
        assert!(cache.get("c").is_some(), "the newest object is cached");
        // An object larger than the whole cache is never cached.
        for round in 0..10 {
            cache.put(format!("big{round}"), vec![0u8; 1_000]);
        }
        assert!(cache.get("big0").is_none(), "oversized object not cached");
        // Everything resident stays under the cap.
        let mut resident = 0usize;
        for key in ["a", "b", "c"] {
            if cache.map.contains_key(key) {
                resident += cache.map[key].0.len();
            }
        }
        assert!(resident <= 250, "resident bytes {resident} exceed the cap");
    }

    /// P5 defect regression (stage-2 S1): a V2 database with real foreign keys
    /// whose delta lines list child rows before parent rows must still
    /// materialize. The rebuild runs with `PRAGMA foreign_keys = OFF` and
    /// parent-first insert order, and `foreign_key_check` stays clean.
    #[test]
    fn sqlite_materialization_is_foreign_key_safe() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive = crate::archive::Archive::init(temp.path()).expect("archive");
        let db = temp.path().join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&db).expect("open fixture");
            conn.execute_batch(
                r#"
                CREATE TABLE session_v2 (
                    id TEXT PRIMARY KEY, title TEXT, directory TEXT,
                    time_created INTEGER, time_updated INTEGER
                );
                CREATE TABLE session_message (
                    id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT,
                    FOREIGN KEY (session_id) REFERENCES session_v2(id) ON DELETE CASCADE
                );
                INSERT INTO session_v2 VALUES ('ses_1', 'one', 'C:/w', 1, 2);
                INSERT INTO session_message VALUES
                    ('sm_1', 'ses_1', 1, 'user', 10, 10, '{"text":"hello"}');
                "#,
            )
            .expect("fixture schema");
        }
        let report = capture_source(&archive, &db, "opencode", "default", None).expect("capture");
        assert!(report.ok, "{report:?}");
        let evidence_source = report.source.clone();
        // One observation window touches parent and child; the committed delta
        // line order is (table, key), which puts the child row
        // (session_message) before its parent (session_v2) — exactly the
        // out-of-order stream that broke the P5 materialization.
        {
            let conn = rusqlite::Connection::open(&db).expect("reopen");
            conn.execute_batch(
                "INSERT INTO session_v2 VALUES
                     ('ses_2', 'two', 'C:/w', 2, 20);
                 INSERT INTO session_message VALUES
                     ('sm_2', 'ses_2', 1, 'user', 20, 20, '{\"text\":\"after-parent\"}');",
            )
            .expect("parent and child insert");
        }
        let delta = capture_source(&archive, &db, "opencode", "default", None).expect("delta");
        assert_eq!(delta.change, "delta", "{delta:?}");
        let replay =
            crate::capture_sqlite::replay_sqlite(&archive, &evidence_source, None, "default")
                .expect("replay");
        let batches = crate::capture_sqlite::sqlite_deltas(&archive, &evidence_source, "default")
            .expect("deltas");
        let lines = &batches[0].lines;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].table, "session_message", "child line first");
        assert_eq!(lines[1].table, "session_v2");

        let baselines =
            crate::capture_sqlite::sqlite_baselines(&archive, &evidence_source).expect("baselines");
        assert!(!baselines[0].ddl.is_empty());
        let prepared = Prepared::new(&archive).expect("prepared");
        let (materialized, violations) = materialize_observation(
            &replay,
            &baselines[0].ddl,
            &prepared,
            &source_key(&replay.source),
        )
        .expect("materialize");
        assert!(
            violations.is_empty(),
            "foreign_key_check must be clean: {violations:?}"
        );
        let conn = rusqlite::Connection::open(&materialized).expect("open materialized");
        let sessions: i64 = conn
            .query_row("SELECT count(*) FROM session_v2", [], |row| row.get(0))
            .expect("session count");
        let messages: i64 = conn
            .query_row("SELECT count(*) FROM session_message", [], |row| row.get(0))
            .expect("message count");
        assert_eq!(sessions, 2);
        assert_eq!(messages, 2);
    }

    /// Every file under `root`, as `relative path → bytes` (forward-slash
    /// relative names, directories recursed).
    fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).expect("read dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                let relative = format!("{prefix}{}", entry.file_name().to_string_lossy());
                if path.is_dir() {
                    walk(&path, &format!("{relative}/"), out);
                } else {
                    out.insert(relative, fs::read(&path).expect("read file"));
                }
            }
        }
        if root.is_dir() {
            walk(root, "", &mut out);
        }
        out
    }

    /// The replay probe hook is process-wide; tests that install one must not
    /// race each other or the tamper/staged-write injections overwrite the
    /// other's hook and the assertions become flaky.
    static PROBE_HOOK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn replay_fixture() -> (tempfile::TempDir, crate::archive::Archive, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive = crate::archive::Archive::init(temp.path()).expect("archive");
        let db = temp.path().join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&db).expect("open fixture");
            conn.execute_batch(
                r#"
                CREATE TABLE session_v2 (
                    id TEXT PRIMARY KEY, title TEXT, directory TEXT,
                    time_created INTEGER, time_updated INTEGER
                );
                CREATE TABLE session_message (
                    id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT
                );
                INSERT INTO session_v2 VALUES ('ses_1', 'one', 'C:/w', 1, 2);
                INSERT INTO session_message VALUES
                    ('sm_1', 'ses_1', 1, 'user', 10, 10, '{"text":"hello"}');
                "#,
            )
            .expect("fixture schema");
        }
        let capture = capture_source(&archive, &db, "opencode", "default", None).expect("capture");
        assert!(capture.ok, "{capture:?}");
        (temp, archive, db)
    }

    fn add_second_observation(db: &Path) {
        let conn = rusqlite::Connection::open(db).expect("reopen fixture");
        conn.execute_batch(
            "INSERT INTO session_v2 VALUES
                 ('ses_2', 'two', 'C:/w', 2, 20);
             INSERT INTO session_message VALUES
                 ('sm_2', 'ses_2', 1, 'user', 20, 20, '{\"text\":\"second\"}');",
        )
        .expect("second observation");
    }

    fn switch_residue(generations_root: &Path) -> Vec<String> {
        match fs::read_dir(generations_root) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .filter(|name| name.contains(".stage-") || name.contains(".prev-"))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn assert_no_staging_leftovers(temp: &Path) {
        let tmp = temp.join("derived").join("tmp");
        if tmp.is_dir() {
            let leftovers: Vec<_> = fs::read_dir(&tmp)
                .expect("tmp dir")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect();
            assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
        }
    }

    /// F3, first commit boundary: a replay that dies on a staged write (`?`
    /// out of `write_artifact`) must leave `derived/state.json` and the
    /// previous generation's directory byte-for-byte intact. The old flow
    /// wrote a `rebuilding` state BEFORE the build, so this failure left a
    /// live-looking generation marked unreadable.
    #[test]
    fn a_replay_failing_on_a_staged_write_keeps_the_previous_generation_byte_for_byte() {
        let _hook_lock = PROBE_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (temp, archive, db) = replay_fixture();
        let identity = ReplayIdentity::current();
        let first = replay(&archive, &identity, "default").expect("first replay");
        assert_eq!(first.generation, 1, "{first:?}");

        let generations_root = temp.path().join("derived").join("generations");
        let live_before = snapshot_tree(&generations_root.join("g1"));
        assert!(
            live_before
                .iter()
                .any(|(name, _)| name.contains("sources/")),
            "the fixture must produce source artifacts: {:?}",
            live_before.keys().collect::<Vec<_>>()
        );
        let state_path = temp.path().join("derived").join("state.json");
        let state_before = fs::read(&state_path).expect("state bytes");

        add_second_observation(&db);
        let delta = capture_source(&archive, &db, "opencode", "default", None).expect("delta");
        assert_eq!(delta.change, "delta", "{delta:?}");

        // The hook turns the staged artifact path into a directory, so the
        // staging `fs::write` fails and the replay exits through the `?`.
        struct ProbeGuard;
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                replay_probe::clear();
            }
        }
        let root_for_hook = temp.path().to_path_buf();
        replay_probe::set(std::sync::Arc::new(move |_point, staged_path| {
            if staged_path.starts_with(&root_for_hook) {
                let _ = fs::create_dir_all(staged_path);
            }
        }));
        let _guard = ProbeGuard;
        let failed = replay(&archive, &identity, "default");
        drop(_guard);
        assert!(
            failed.is_err(),
            "the staged write must fail loudly: {failed:?}"
        );

        // state.json was never rewritten and g1 was never touched.
        assert_eq!(
            state_before,
            fs::read(&state_path).expect("state bytes after the failure"),
            "derived/state.json must be byte-for-byte unchanged"
        );
        let live_after = snapshot_tree(&generations_root.join("g1"));
        assert_eq!(
            live_before, live_after,
            "the live generation directory must be byte-for-byte unchanged"
        );
        assert!(
            switch_residue(&generations_root).is_empty(),
            "a pre-commit failure leaves no switch residue"
        );
        assert_no_staging_leftovers(temp.path());

        // Without the obstruction the rebuild succeeds and resumes g1.
        let second = replay(&archive, &identity, "default").expect("replay after the failure");
        assert_eq!(second.generation, 1, "{second:?}");
    }

    /// F3 commit boundary: when the final `save_state` fails, no rollback
    /// rename is needed — the uncommitted `g1-r2` revision is removed and the
    /// previous `g1` directory plus `state.json` stay byte-for-byte intact.
    #[test]
    fn a_replay_failing_at_the_state_commit_rolls_the_directory_switch_back() {
        let (temp, archive, db) = replay_fixture();
        let identity = ReplayIdentity::current();
        let first = replay(&archive, &identity, "default").expect("first replay");
        assert_eq!(first.generation, 1, "{first:?}");

        let generations_root = temp.path().join("derived").join("generations");
        let live_before = snapshot_tree(&generations_root.join("g1"));
        let state_path = temp.path().join("derived").join("state.json");
        let state_before = fs::read(&state_path).expect("state bytes");

        add_second_observation(&db);
        let delta = capture_source(&archive, &db, "opencode", "default", None).expect("delta");
        assert_eq!(delta.change, "delta", "{delta:?}");

        // Block exactly the state commit, not the reads or the new-revision
        // publish: Windows — an open handle without FILE_SHARE_DELETE makes the
        // rename-onto fail while reads keep working; Unix — a read-only
        // `derived/` blocks the tmp file while `tmp/` and `generations/` stay
        // writable for the staging and the revision publish.
        #[cfg(windows)]
        let blocker = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x1;
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ)
                    .open(&state_path)
                    .expect("hold the state file open"),
            )
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let derived = temp.path().join("derived");
            let mut perms = fs::metadata(&derived).expect("derived").permissions();
            perms.set_mode(0o555);
            fs::set_permissions(&derived, perms).expect("lock derived");
            for dir in ["tmp", "generations"] {
                let path = derived.join(dir);
                let mut perms = fs::metadata(&path).expect(dir).permissions();
                perms.set_mode(0o777);
                fs::set_permissions(&path, perms).expect("keep writable");
            }
        }

        let failed = replay(&archive, &identity, "default");
        assert!(
            failed.is_err(),
            "the blocked state commit must fail loudly: {failed:?}"
        );

        // No rollback rename was needed: the failed commit removes only the
        // uncommitted revision, so both state.json and g1 are byte-for-byte
        // unchanged and no revision residue is left behind.
        assert_eq!(
            state_before,
            fs::read(&state_path).expect("state bytes after the failed commit"),
            "derived/state.json must be byte-for-byte unchanged"
        );
        let live_after = snapshot_tree(&generations_root.join("g1"));
        assert_eq!(
            live_before, live_after,
            "the live generation directory must be byte-for-byte unchanged"
        );
        assert!(
            !generations_root.join("g1-r2").exists(),
            "the uncommitted revision is removed"
        );
        assert!(
            switch_residue(&generations_root).is_empty(),
            "the failed commit leaves no stage/prev directories: {:?}",
            switch_residue(&generations_root)
        );

        // Release the block: the same replay now commits and resumes g1.
        #[cfg(windows)]
        drop(blocker);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let derived = temp.path().join("derived");
            let mut perms = fs::metadata(&derived).expect("derived").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&derived, perms).expect("unlock derived");
        }
        let second = replay(&archive, &identity, "default").expect("replay after the rollback");
        assert_eq!(second.generation, 1, "{second:?}");
        assert!(second.ok, "{second:?}");
    }

    /// F3 success path: rebuilding the existing logical generation writes an
    /// immutable `g1-r2` revision, commits it with ONE state write, deletes the
    /// superseded `g1` only after the commit, and every reader (read_derived,
    /// the semantic index resolver, the archive session map) follows the new
    /// path from `state.json`.
    #[test]
    fn a_successful_rebuild_switches_to_an_immutable_revision_and_cleans_up_the_old_one() {
        let (temp, archive, db) = replay_fixture();
        let identity = ReplayIdentity::current();
        let first = replay(&archive, &identity, "default").expect("first replay");
        assert_eq!(first.generation, 1, "{first:?}");
        let first_retrieval = first.retrieval.as_ref().expect("first retrieval");
        assert!(
            first_retrieval.path.contains("/g1/"),
            "a fresh build keeps the canonical g1 layout: {}",
            first_retrieval.path
        );

        add_second_observation(&db);
        let delta = capture_source(&archive, &db, "opencode", "default", None).expect("delta");
        assert_eq!(delta.change, "delta", "{delta:?}");

        let second = replay(&archive, &identity, "default").expect("rebuild");
        assert_eq!(second.generation, 1, "{second:?}");
        assert!(second.ok, "{second:?}");
        let rebuilt = second.retrieval.as_ref().expect("rebuilt retrieval");
        assert!(
            rebuilt.path.contains("/g1-r2/"),
            "a rebuild writes a fresh immutable revision: {}",
            rebuilt.path
        );

        let generations_root = temp.path().join("derived").join("generations");
        assert!(
            generations_root.join("g1").is_dir(),
            "the immediately superseded revision stays for in-flight readers"
        );
        assert!(
            generations_root.join("g1-r2").is_dir(),
            "the committed revision stays"
        );

        let state = load_state(&archive).expect("state");
        let generation = state
            .generations
            .iter()
            .find(|generation| generation.generation == 1)
            .expect("generation 1");
        assert_eq!(
            generation.retrieval.as_ref().expect("retrieval").path,
            rebuilt.path,
            "state.json references the new revision"
        );
        for entry in &generation.sources {
            if let Some(artifact) = entry.artifact.as_deref() {
                assert!(
                    artifact.contains("/g1-r2/"),
                    "every source artifact follows the new revision: {artifact}"
                );
            }
        }
        for entry in generation
            .sources
            .iter()
            .filter(|entry| entry.status == "ok")
        {
            let (bytes, meta) =
                read_derived(&archive, &format!("derived:1:{}", entry.key), "default")
                    .expect("read_derived after rebuild");
            assert_eq!(hex_sha256(&bytes), meta.sha256);
        }
        let (number, index) = crate::recall::semantic::index::read_current_index(temp.path())
            .expect("current index")
            .expect("a current index");
        assert_eq!(number, 1);
        assert_eq!(
            index.get("schema").and_then(Value::as_str),
            Some(crate::recall::semantic::index::RETRIEVAL_INDEX_SCHEMA)
        );
        let map = crate::recall::providers::archive::session_map(temp.path(), "default");
        assert_eq!(map.generation, Some(1));
        assert!(
            !map.by_source.is_empty(),
            "the archive session map reads the rebuilt index: {map:?}"
        );

        // A second rebuild allocates `g1-r3`, retains `g1-r2` for in-flight
        // readers, and reaps the strictly older `g1`.
        let third = replay(&archive, &identity, "default").expect("third replay");
        let third_retrieval = third.retrieval.as_ref().expect("third retrieval");
        assert!(
            third_retrieval.path.contains("/g1-r3/"),
            "the next rebuild takes the next free revision: {}",
            third_retrieval.path
        );
        assert!(!generations_root.join("g1").exists());
        assert!(generations_root.join("g1-r2").is_dir());
        assert!(generations_root.join("g1-r3").is_dir());
    }

    /// F3 tamper guard: a staged retrieval output mutated after it was written
    /// but before the commit fails the read-back hash verification; the prior
    /// `g1` directory and `state.json` stay byte-for-byte intact and the
    /// uncommitted revision is cleaned up.
    #[test]
    fn a_tampered_staged_retrieval_output_fails_before_the_commit() {
        let _hook_lock = PROBE_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (temp, archive, db) = replay_fixture();
        let identity = ReplayIdentity::current();
        let first = replay(&archive, &identity, "default").expect("first replay");
        assert_eq!(first.generation, 1, "{first:?}");

        let generations_root = temp.path().join("derived").join("generations");
        let live_before = snapshot_tree(&generations_root.join("g1"));
        let state_path = temp.path().join("derived").join("state.json");
        let state_before = fs::read(&state_path).expect("state bytes");

        add_second_observation(&db);
        let delta = capture_source(&archive, &db, "opencode", "default", None).expect("delta");
        assert_eq!(delta.change, "delta", "{delta:?}");

        struct ProbeGuard;
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                replay_probe::clear();
            }
        }
        let root_for_hook = temp.path().to_path_buf();
        replay_probe::set(std::sync::Arc::new(move |point, staged_path| {
            if point == replay_probe::Point::BeforeCommit && staged_path.starts_with(&root_for_hook)
            {
                fs::write(staged_path, b"tampered bytes").expect("tamper staged index");
            }
        }));
        let _guard = ProbeGuard;
        let failed = replay(&archive, &identity, "default");
        drop(_guard);
        let error = failed.expect_err("a tampered staged output must fail verification");
        assert!(
            error.to_string().contains("hash"),
            "the failure must be the hash verification: {error}"
        );

        assert_eq!(
            state_before,
            fs::read(&state_path).expect("state bytes after tamper"),
            "derived/state.json must be byte-for-byte unchanged"
        );
        assert_eq!(
            live_before,
            snapshot_tree(&generations_root.join("g1")),
            "the live g1 revision must be byte-for-byte unchanged"
        );
        assert!(
            !generations_root.join("g1-r2").exists(),
            "the uncommitted revision is removed"
        );
        assert_no_staging_leftovers(temp.path());
    }
}
