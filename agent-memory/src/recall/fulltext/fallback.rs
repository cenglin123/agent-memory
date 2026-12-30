//! Stage-2 S5 archive fallback: sessions that are gone from a live source keep
//! their units in that source's index, built from the committed evidence
//! ("live first, archive fills the gaps").
//!
//! # Rules
//!
//! * `index` for a live source looks up the archive source in the same
//!   configuration (`kind = "archive"`, enabled or not — the same rule
//!   `capture-all` uses for its runtime root). No archive source: the build is
//!   byte-for-byte the pre-S5 build.
//! * The archived-session inventory is derived from manifests and objects, one
//!   carrier group at a time, and cached under `<cache_root>/archive-inventory/`
//!   keyed by content fingerprints. The manifest set is parsed at most once per
//!   source build and that one snapshot serves the inventory and every carrier
//!   rebuild of the run; object decompression only runs for groups whose
//!   fingerprint is new.
//! * `wanted = archived sessions − live sessions`. Wanted sessions get units
//!   from the **existing** live-source projectors (the JSONL record scanners
//!   and the OpenCode V2 unit builder), marked `origin = archive`, written into
//!   the same `fts.sqlite`, and registered in `archive_sessions`.
//! * A session that reappears in the live source loses its archive rows
//!   (removal is origin-aware, so live rows of the same session survive) and
//!   the registry entry is dropped: one session, one set of rows.
//! * `memory_read` follows the `archive_fallback` locator marker: JSONL refs
//!   rebuild their carrier from the committed capture generation; OpenCode refs
//!   materialize the session's whitelisted V2 rows and reuse the live V2
//!   reader. Range/row fingerprint checks are the live ones. Readback never
//!   writes the cache root: a missing or stale SQLite row mirror is
//!   materialized into a temporary file that is removed afterwards.
//!
//! # Honest limits
//!
//! * Archive rows are refreshed only when a session is newly wanted, when its
//!   index rows vanished, or on a full rebuild. A wanted session's evidence is
//!   frozen (its live file is gone, or a compressed carrier that cannot grow),
//!   so skipping known-present sessions is safe.
//! * The SQLite row mirror reproduces the archived `session_v2` +
//!   `session_message` state per baseline generation and advances incrementally
//!   with committed delta batches; its size approaches the whitelisted V2
//!   payload of the source and is deletable.
//! * JSONL carriers are rebuilt from the current capture generation of their
//!   manifest group; a group with a gap in its committed byte ranges is skipped
//!   and counted, never guessed.

use super::build::{codex_marker_from_reader, codex_marker_from_value, scan_jsonl_reader, Writer};
use super::{FallbackMeta, ORIGIN_ARCHIVE};
use crate::archive::{Archive, Manifest};
use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{codes, RecallError, SCHEMA_DSH_JSONL, SCHEMA_SQLITE_V2};
use crate::recall::fulltext::build::FallbackIdentity;
use crate::recall::hash::sha256_hex;
use crate::recall::port::reader::rel_from_root;
use crate::recall::port::PartData;
use crate::recall::providers::archive::{self as archive_provider};
use crate::recall::providers::dsh;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Cache schema of the composed inventory (`current.json`).
pub const INVENTORY_SCHEMA: &str = "agent-memory/archive-inventory@1";

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// The archive runtime root configured next to the live sources (the same
/// selection rule `capture-all` uses: the first `kind = archive` source,
/// enabled or not).
pub fn configured_archive_root(config: &RecallConfig) -> Option<String> {
    config
        .sources
        .iter()
        .find(|source| source.kind == SourceKind::Archive)
        .map(|source| source.root.clone())
}

// ---------------------------------------------------------------------------
// Inventory (what is archived, per carrier group)
// ---------------------------------------------------------------------------

/// One archived physical carrier (a JSONL file or a SQLite source).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarrierGroup {
    /// Manifest `source.path` (the collector's stable source key).
    pub path: String,
    /// `claude` | `codex` | `opencode` (the manifest provider).
    pub provider: String,
    /// `jsonl_file` | `compressed_jsonl_file` | `sqlite` | `dsh_jsonl`.
    pub kind: String,
    /// DSH only: the carrier relative path inside the live root. The carrier
    /// file name changes on a format-generation switch while `path` (the
    /// session directory) stays stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier: Option<String>,
    /// Content fingerprint of the group's selected manifests: a changed group
    /// re-derives its session list, everything else is served from cache.
    pub fingerprint: String,
    /// Session ids the live builder would assign (same rules: record
    /// `sessionId` / first-line `session_meta` / `session_v2` rows).
    pub sessions: BTreeSet<String>,
    /// JSONL only: at least one record carried no session id of its own, so
    /// the live builder would fall back to the rel-path inference for those
    /// lines. The inferred id is resolved at apply time from the mapped rel.
    #[serde(default)]
    pub needs_infer: bool,
    /// SQLite only: baseline digest the session list was replayed from.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub baseline_digest: String,
    /// SQLite only: highest committed capture seq included.
    #[serde(default)]
    pub capture_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InventoryFile {
    schema: String,
    rule_version: String,
    fingerprint: String,
    generated_at_ms: i64,
    groups: Vec<CarrierGroup>,
}

/// Read ahead for large inventories without changing the on-disk serial
/// digest. At most six lanes, four queued prefixes per lane. Oversized files
/// are finished by the consumer using the very same handle. Never use file
/// length or timestamps to decide which bytes to hash.
struct ManifestPrefix {
    bytes: Vec<u8>,
    tail: Option<std::fs::File>,
    proof: Option<[u8; 32]>,
}

impl ManifestPrefix {
    fn read(path: &Path, prove: bool) -> std::io::Result<Self> {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        const LIMIT: u64 = 128 * 1024;
        let mut file = std::fs::File::open(path)?;
        let mut bytes = Vec::new();
        (&mut file).take(LIMIT).read_to_end(&mut bytes)?;
        let tail = (bytes.len() as u64 == LIMIT).then_some(file);
        let proof = (prove && tail.is_none()).then(|| Sha256::digest(&bytes).into());
        Ok(Self { bytes, tail, proof })
    }
}

fn read_inventory(
    entries: &[(String, PathBuf)],
    prove: bool,
    mut absorb: impl FnMut(&str, &[u8], Option<[u8; 32]>),
) -> Result<(), String> {
    use std::io::Read;
    let lanes = crate::parallel::worker_count(6);
    let failed =
        |path: &Path, e: std::io::Error| format!("manifest {} unreadable: {e}", path.display());
    if entries.len() < 128 || lanes == 1 {
        for (name, path) in entries {
            let bytes = std::fs::read(path).map_err(|e| failed(path, e))?;
            absorb(name, &bytes, None);
        }
        return Ok(());
    }
    std::thread::scope(|scope| {
        let mut readers = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            let (tx, rx) = std::sync::mpsc::sync_channel(4);
            let work = entries.iter().skip(lane).step_by(lanes);
            std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    for (_, path) in work {
                        if tx.send(ManifestPrefix::read(path, prove)).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| format!("manifest reader unavailable: {e}"))?;
            readers.push(rx);
        }
        // Always consume in the caller's order, including the first failure.
        // Dropping the receivers also releases blocked producers on an error.
        for (i, (name, path)) in entries.iter().enumerate() {
            let mut chunk = readers[i % lanes]
                .recv()
                .map_err(|_| "manifest reader stopped")?
                .map_err(|e| failed(path, e))?;
            if let Some(mut tail) = chunk.tail {
                tail.read_to_end(&mut chunk.bytes)
                    .map_err(|e| failed(path, e))?;
            }
            absorb(name, &chunk.bytes, chunk.proof);
        }
        Ok(())
    })
}

/// Manifest-set fingerprint: hashes the effective access domain together with
/// every committed manifest file's name and exact bytes (no JSON parsing), so
/// revising a manifest under its existing name or changing the access domain
/// always invalidates cached inventory and zero-write probes (`W1-F3`).
fn manifest_set_fingerprint(domain: &str, entries: &[(String, PathBuf)]) -> Result<String, String> {
    Ok(inventory_digests(domain, entries, false)?.0)
}

// This optional watermark is bound to the existing inventory fingerprint.
// Older builds ignore it. It is only emitted on a regular, successful index
// write, never by opening a cache or observing an old database at query time.
pub(super) const MANIFEST_PROOF: &str = "archive_manifest_set_sha256";

fn proof_eligible(count: usize) -> bool {
    (128..=16_384).contains(&count)
}

fn inventory_proof(
    domain: &str,
    fingerprint: &str,
    entries: &[(String, PathBuf)],
    hashes: &[[u8; 32]],
) -> String {
    use sha2::{Digest, Sha256};
    assert_eq!(entries.len(), hashes.len());
    let mut sha = Sha256::new();
    sha.update(b"fallback-manifest-set-v1\0");
    for value in [domain, fingerprint] {
        sha.update((value.len() as u64).to_le_bytes());
        sha.update(value.as_bytes());
    }
    sha.update((entries.len() as u64).to_le_bytes());
    for ((name, _), digest) in entries.iter().zip(hashes) {
        sha.update((name.len() as u64).to_le_bytes());
        sha.update(name.as_bytes());
        sha.update(digest);
    }
    crate::recall::hash::hex_lookup(&sha.finalize())
}

fn inventory_digests(
    domain: &str,
    entries: &[(String, PathBuf)],
    for_index: bool,
) -> Result<(String, Option<String>), String> {
    use crate::mcp_runtime::{InventoryDigest, McpRuntime};
    use sha2::{Digest, Sha256};
    let runtime = McpRuntime::get().filter(|_| (32..=16_384).contains(&entries.len()));
    let issue = for_index && proof_eligible(entries.len());
    let cached = runtime
        .filter(|_| !issue)
        .and_then(|r| r.inventory_digest.lock().ok()?.clone());
    if let Some(prior) = cached {
        if prior.domain == domain
            && prior.entries == entries
            && crate::archive::verify_contents(entries.len(), |i| {
                Some((entries[i].1.as_path(), &prior.hashes[i]))
            })
        {
            return Ok((prior.digest.clone(), None));
        }
    }

    // Keep the historical serial fingerprint on disk. The per-file proofs
    // come from the very same bytes, never a second (racy) read.
    let mut hashes = Vec::new();
    let mut hasher = Sha256::new();
    hasher.update(b"fallback-inventory-v3\0");
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    let need_hashes = issue || runtime.is_some();
    read_inventory(entries, need_hashes, |name, bytes, proof| {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        if need_hashes {
            hashes.push(proof.unwrap_or_else(|| Sha256::digest(bytes).into()));
        }
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
        hasher.update(b"\0");
    })?;
    let digest = crate::recall::hash::hex_lookup(&hasher.finalize());
    let proof = issue.then(|| inventory_proof(domain, &digest, entries, &hashes));
    if let Some(runtime) = runtime {
        if let Ok(mut slot) = runtime.inventory_digest.lock() {
            *slot = Some(Arc::new(InventoryDigest {
                domain: domain.to_owned(),
                entries: entries.to_vec(),
                hashes,
                digest: digest.clone(),
            }));
        }
    }
    Ok((digest, proof))
}

// No count, timestamp or cached byte substitutes for reading every manifest.
// Missing or incompatible watermarks take the original serial verification
// path. An actual I/O failure denies the projection for this request.
fn inventory_matches(
    domain: &str,
    entries: &[(String, PathBuf)],
    legacy: &str,
    proof: Option<&str>,
) -> bool {
    if let Some(stored) = proof.filter(|s| proof_eligible(entries.len()) && s.len() == 64) {
        let slots: Vec<_> = (0..entries.len()).map(|_| OnceLock::new()).collect();
        if !crate::archive::visit_contents(
            entries.len(),
            |i| Some((entries[i].1.as_path(), &slots[i])),
            |slot, digest| slot.set(digest).is_ok(),
        ) {
            return false;
        }
        let Some(hashes) = slots
            .into_iter()
            .map(OnceLock::into_inner)
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        if inventory_proof(domain, legacy, entries, &hashes) == stored {
            return true;
        }
    }
    manifest_set_fingerprint(domain, entries).is_ok_and(|current| current == legacy)
}

/// Rows and registration are published together. Never adopt the partial
/// contents of an interrupted/legacy projection under a new access stamp.
pub(super) fn registry_valid(conn: &rusqlite::Connection, meta: &super::IndexMeta) -> bool {
    let registered = meta.fallback.as_ref().is_some_and(|stored| {
        stored.archive_only_sessions > 0 && stored.rule_version == super::FALLBACK_RULE_VERSION
    });
    conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM doc_keys d WHERE d.origin='archive' AND
         (NOT ?1 OR NOT EXISTS(SELECT 1 FROM archive_sessions a
             WHERE a.session_id=d.session_id AND a.projected_units>0)))",
        [registered],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

/// Check the actual rows, including remnants of an interrupted or degraded
/// refresh. This path is read-only: do not populate inventory on a query.
pub(super) fn cached_access_current(
    conn: &rusqlite::Connection,
    config: &RecallConfig,
    meta: &super::IndexMeta,
    live_only: bool,
) -> bool {
    if !registry_valid(conn, meta) {
        return false;
    }
    // Automatic search always subtracts every registered archive session
    // before ranking. A projected v3 configuration has no archive authority.
    if live_only {
        return true;
    }
    match conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM doc_keys WHERE origin='archive')",
        [],
        |row| row.get::<_, bool>(0),
    ) {
        Ok(false) => return true,
        Ok(true) => {}
        Err(_) => return false,
    }
    let Some(stored) = &meta.fallback else {
        return false;
    };
    if stored.archive_only_sessions == 0
        || stored.rule_version != super::FALLBACK_RULE_VERSION
        || configured_archive_root(config).as_deref() != Some(stored.archive_root.as_str())
    {
        return false;
    }
    let Ok(archive) = archive_provider::open(Path::new(&stored.archive_root)) else {
        return false;
    };
    let Ok(entries) = archive.manifest_entries() else {
        return false;
    };
    let proof = (meta.schema_version == super::INDEX_SCHEMA_VERSION)
        .then(|| meta.watermark.get(MANIFEST_PROOF).and_then(Value::as_str))
        .flatten();
    inventory_matches(
        &config.domain,
        &entries,
        &stored.inventory_fingerprint,
        proof,
    )
}

/// Content and effective-access fingerprint of one carrier group's evidence.
///
/// Includes the effective access domain, every manifest's records/objects and
/// access labels, and each referenced object's global domain visibility under
/// strictest-intersection (`batch.access`), so narrowing access on any manifest
/// invalidates cached groups, mirrors, and `archive_sessions` registrations.
fn group_fingerprint(
    selected: &[&Manifest],
    all_group: &[&Manifest],
    batch: &EvidenceBatch<'_>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"fallback-group-v3\0");
    hasher.update(batch.domain.as_bytes());
    hasher.update(b"\0");
    let kind = selected
        .last()
        .map(|manifest| manifest.source.kind.as_str())
        .unwrap_or("");
    let covered: &[&Manifest] = if kind == "sqlite" {
        all_group
    } else {
        selected
    };
    for manifest in covered {
        hasher.update(manifest.capture_id.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(manifest.source.generation.to_le_bytes());
        hasher.update(manifest.source.range_start.to_le_bytes());
        hasher.update(manifest.source.carrier.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\x1f");
        hasher.update((manifest.records.len() as u64).to_le_bytes());
        for record in &manifest.records {
            hasher.update(record.sha256.as_bytes());
            hasher.update(b":");
            let mut access: Vec<&str> = record.access.iter().map(String::as_str).collect();
            access.sort_unstable();
            access.dedup();
            for label in access {
                hasher.update(label.as_bytes());
                hasher.update(b",");
            }
            hasher.update(b"\x1e");
        }
        hasher.update(b"\x1f");
        for object in &manifest.objects {
            hasher.update(object.sha256.as_bytes());
            hasher.update(b":");
            let mut access: Vec<&str> = object.access.iter().map(String::as_str).collect();
            access.sort_unstable();
            access.dedup();
            for label in access {
                hasher.update(label.as_bytes());
                hasher.update(b",");
            }
            let globally_visible = batch
                .access
                .get(&object.sha256)
                .map(|allowed| allowed.contains(batch.domain))
                .unwrap_or(false);
            hasher.update(if globally_visible { b"1" } else { b"0" });
            hasher.update(b"\x1e");
        }
        hasher.update(b"\n");
    }
    crate::recall::hash::hex_lookup(&hasher.finalize())
}

/// The evidence selection of the Archive provider, mirrored here: a whole-file
/// or compressed source is its **last** manifest, everything else its current
/// capture generation.
pub(crate) fn select_group_manifests<'a>(group: &[&'a Manifest]) -> Vec<&'a Manifest> {
    let Some(last) = group.last() else {
        return Vec::new();
    };
    if last.source.kind == "jsonl_file" || last.source.kind == "dsh_jsonl" {
        // Incremental carriers capture append ranges: the current generation.
        let generation = group
            .iter()
            .map(|manifest| manifest.source.generation)
            .max()
            .unwrap_or(1);
        return group
            .iter()
            .filter(|manifest| manifest.source.generation == generation)
            .copied()
            .collect();
    }
    // whole-file carriers (including compressed rollouts): a full capture
    // replaces the previous one.
    vec![*last]
}

// ---------------------------------------------------------------------------
// Batch evidence reader
// ---------------------------------------------------------------------------

enum EvidenceManifests {
    Complete(Arc<crate::archive::ManifestSnapshot>),
    Read(crate::archive::ReadView),
}

impl EvidenceManifests {
    fn as_slice(&self) -> &[Manifest] {
        match self {
            Self::Complete(full) => full.as_slice(),
            Self::Read(view) => &view.manifests,
        }
    }

    fn view(&self) -> Option<&crate::archive::ReadView> {
        match self {
            Self::Complete(_) => None,
            Self::Read(view) => Some(view),
        }
    }
}

/// One committed-manifest snapshot for a run: every manifest is read and
/// parsed **at most once per source build**. The strictest per-object access
/// intersection is computed on the same pass, so N object reads cost one
/// manifest scan instead of N (the per-read handle re-scans all manifests for
/// every object - O(carriers x manifests) over a 4 000-carrier evidence store).
///
/// The snapshot is shared by the inventory derivation and by every carrier
/// rebuild of the run ([`FallbackContext::batch`]). Without that sharing, each
/// pending carrier re-parsed the whole manifest set, so a first round over K
/// carriers read `K x manifests` bytes.
///
/// Manifests are append-only and capture runs hold the single-writer lock, so
/// the snapshot is stable while the context lives; a reference committed mid-run
/// can only narrow access and is picked up by the next run.
pub(crate) struct EvidenceSnapshot {
    /// The archive's shared manifest snapshot (parsed once per change, never
    /// per object read).
    manifests: EvidenceManifests,
    /// Strictest per-object intersection of that snapshot: a **pre-filter** and
    /// a fingerprint input, never the authorization for a byte (`W1-F27`; see
    /// [`EvidenceBatch::check_access`]).
    access: BTreeMap<String, BTreeSet<String>>,
    sizes: BTreeMap<String, u64>,
}

impl EvidenceSnapshot {
    fn load(archive: &Archive, domain: &str) -> Result<EvidenceSnapshot, String> {
        let manifests = archive
            .manifests_verified_content()
            .map_err(|error| error.to_string())?;
        let mut access = archive_provider::object_access(&manifests);
        // Fallback reconstructs *whole* carriers. Only expose one when every
        // record in it is visible, including restrictions on duplicate records.
        // Only materialize exceptions for this request's domain. The ordinary
        // case (one owner and no restrictions) needs no per-record map.
        let denied: BTreeSet<&str> = manifests
            .iter()
            .flat_map(|m| &m.records)
            .filter(|r| !r.access.iter().any(|d| d == domain))
            .map(|r| r.sha256.as_str())
            .collect();
        if !denied.is_empty() {
            for record in manifests.iter().flat_map(|m| &m.records) {
                if denied.contains(record.sha256.as_str()) {
                    access.remove(&record.object);
                }
            }
        }
        let sizes = manifests
            .iter()
            .flat_map(|m| &m.objects)
            .map(|o| (o.sha256.clone(), o.bytes))
            .collect();
        Ok(EvidenceSnapshot {
            manifests: EvidenceManifests::Complete(manifests),
            access,
            sizes,
        })
    }

    fn for_read(
        archive: &Archive,
        domain: &str,
        possible: impl Fn(&str, &str, &str, Option<&str>) -> bool,
    ) -> Result<Self, String> {
        let Some(view) = archive
            .fallback_view(domain, possible)
            .map_err(|e| e.to_string())?
        else {
            return Self::load(archive, domain);
        };
        // The small view proved every record across the set carries the
        // same single label. Still intersect ALL object references.
        let access = archive_provider::intersect_objects(view.objects());
        let sizes = view
            .objects()
            .map(|o| (o.sha256.clone(), o.bytes))
            .collect();
        Ok(Self {
            manifests: EvidenceManifests::Read(view),
            access,
            sizes,
        })
    }
}

/// A reader over one [`EvidenceSnapshot`] and the archive that produced it.
pub(crate) struct EvidenceBatch<'a> {
    pub(crate) archive: &'a Archive,
    pub(crate) manifests: &'a [Manifest],
    view: Option<&'a crate::archive::ReadView>,
    access: &'a BTreeMap<String, BTreeSet<String>>,
    sizes: &'a BTreeMap<String, u64>,
    domain: &'a str,
}

impl<'a> EvidenceBatch<'a> {
    pub fn new(
        archive: &'a Archive,
        snapshot: &'a EvidenceSnapshot,
        domain: &'a str,
    ) -> EvidenceBatch<'a> {
        EvidenceBatch {
            archive,
            manifests: snapshot.manifests.as_slice(),
            view: snapshot.manifests.view(),
            access: &snapshot.access,
            sizes: &snapshot.sizes,
            domain,
        }
    }

    fn check_group(&self) -> Result<(), RecallError> {
        if let Some(view) = self.view {
            view.check(self.archive, self.domain, None)
                .map_err(|e| read_failed(e.to_string()))?;
        }
        Ok(())
    }

    /// The same fail-closed predicate as `ReadHandle::read_object` (strictest
    /// intersection over every committed reference; empty or unreferenced
    /// deny), evaluated against the snapshot.
    ///
    /// The snapshot's access map is a **pre-filter only** (`W1-F27`): it comes
    /// from a stamp-keyed parse, and every stamp field — size, mtime, creation
    /// time, NTFS change time, file index — can be restored by anyone who can
    /// write a manifest. A denial from the map is therefore final (fail-closed,
    /// no I/O), but an allow is not: the bytes are authorized by the archive's
    /// content-verified decision, which re-reads and re-hashes the manifests
    /// that decide it before a single byte is returned.
    fn check_access(&self, sha256: &str) -> Result<(), crate::archive::ArchiveError> {
        let Some(allowed) = self.access.get(sha256) else {
            return Err(crate::archive::ArchiveError::AccessDenied(format!(
                "object {sha256} has no committed reference (orphan or unknown; fail-closed)"
            )));
        };
        if !allowed.contains(self.domain) {
            return Err(crate::archive::ArchiveError::AccessDenied(format!(
                "object {sha256} is not visible to domain {:?}",
                self.domain
            )));
        }
        Ok(())
    }

    fn visit_sqlite<T: serde::de::DeserializeOwned>(
        &self,
        sha: &str,
        chunk: Option<&crate::archive::ManifestSqliteChunk>,
        mut visit: impl FnMut(T) -> Result<(), String>,
    ) -> Result<(), String> {
        let bytes = *self
            .sizes
            .get(sha)
            .ok_or("SQLite evidence has no committed object")?;
        let mut compressed = Carrier::stage(self, &[(sha, bytes)])?;
        crate::evidence::visit_evidence_lines(compressed.reader(), chunk, |raw| {
            let row = serde_json::from_slice(raw)
                .map_err(|e| format!("invalid SQLite evidence line: {e}"))?;
            visit(row)
        })
    }

    /// The committed manifests of one physical source path.
    pub fn manifests_for(&self, source: &str) -> Vec<&Manifest> {
        self.manifests
            .iter()
            .filter(|manifest| manifest.source.path == source)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

/// Everything one `index` run needs to apply the fallback for one live source.
pub struct FallbackContext {
    rule_version: &'static str,
    archive_root: String,
    domain: String,
    cache_root: Option<PathBuf>,
    fingerprint: String,
    manifest_proof: Option<String>,
    inventory: Option<InventoryFile>,
    archive: Option<Archive>,
    /// The manifest snapshot of this run, loaded on first need and reused by
    /// the inventory derivation and every carrier rebuild (one manifest parse
    /// per source build, never one per carrier).
    snapshot: OnceLock<Result<EvidenceSnapshot, String>>,
    /// Preparation failure (reported as `detail.archive.status = "failed"`).
    error: Option<String>,
    provider_errors: BTreeMap<String, String>,
}

impl FallbackContext {
    /// Prepare for an index run. `Err` only when no archive source is
    /// configured (the build then runs exactly as before); a configured but
    /// unusable archive returns a degraded context.
    pub fn prepare(config: &RecallConfig) -> Result<FallbackContext, String> {
        let Some(archive_root) = configured_archive_root(config) else {
            return Err("no archive source configured".to_string());
        };
        Ok(FallbackContext::open(
            archive_root,
            config.effective_domain(None),
            config.cache_root.clone().map(PathBuf::from),
        ))
    }

    /// A configured-but-unavailable archive: the live build proceeds, the
    /// detail block reports the failure.
    pub fn unavailable(error: String) -> FallbackContext {
        let mut context = FallbackContext::open(String::new(), String::new(), None);
        context.error = Some(error);
        context
    }

    fn open(archive_root: String, domain: String, cache_root: Option<PathBuf>) -> FallbackContext {
        let mut context = FallbackContext {
            rule_version: super::FALLBACK_RULE_VERSION,
            archive_root,
            domain,
            cache_root,
            fingerprint: String::new(),
            manifest_proof: None,
            inventory: None,
            archive: None,
            snapshot: OnceLock::new(),
            error: None,
            provider_errors: BTreeMap::new(),
        };
        context.load();
        context
    }

    fn load(&mut self) {
        if self.archive_root.is_empty() {
            return;
        }
        let opened = archive_provider::open(Path::new(&self.archive_root));
        let archive = match opened {
            Ok(archive) => archive,
            Err(failure) => {
                self.error = Some(failure.message);
                return;
            }
        };
        // Change detection hashes the effective access domain plus every
        // committed manifest's name and exact bytes (no JSON parsing), so
        // revised manifests or domain changes always invalidate cached state.
        let entries = match archive.manifest_entries() {
            Ok(entries) => entries,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        (self.fingerprint, self.manifest_proof) =
            match inventory_digests(&self.domain, &entries, true) {
                Ok(digests) => digests,
                Err(error) => {
                    self.error = Some(error);
                    return;
                }
            };
        self.archive = Some(archive);
        let derived = self.derive_inventory();
        match derived {
            Ok(inventory) => self.inventory = Some(inventory),
            Err(error) => self.error = Some(error),
        }
    }

    /// The run's manifest snapshot: parsed on first need, reused afterwards.
    fn manifest_snapshot(&self) -> Result<&EvidenceSnapshot, String> {
        let loaded = self.snapshot.get_or_init(|| {
            let archive = self
                .archive
                .as_ref()
                .ok_or_else(|| "archive unavailable".to_string())?;
            EvidenceSnapshot::load(archive, &self.domain)
        });
        loaded.as_ref().map_err(|error| error.clone())
    }

    /// A reader over this run's snapshot, for carrier rebuilds and mirrors.
    fn batch(&self) -> Result<EvidenceBatch<'_>, String> {
        let archive = self
            .archive
            .as_ref()
            .ok_or_else(|| "archive unavailable".to_string())?;
        let snapshot = self.manifest_snapshot()?;
        Ok(EvidenceBatch::new(archive, snapshot, &self.domain))
    }

    /// True when the fallback can read evidence right now.
    pub fn available(&self) -> bool {
        self.archive.is_some() && self.inventory.is_some() && self.error.is_none()
    }

    // A different fingerprint algorithm must not force a live-only
    // projection to be rebuilt solely because an empty archive is enabled.
    pub(super) fn verified_empty(&self) -> bool {
        self.available()
            && self.archive.as_ref().is_some_and(|archive| {
                archive.manifest_entries().is_ok_and(|entries| {
                    entries.is_empty()
                        && manifest_set_fingerprint(&self.domain, &entries)
                            .is_ok_and(|current| current == self.fingerprint)
                })
            })
    }

    pub fn identity(&self) -> FallbackIdentity {
        FallbackIdentity {
            rule_version: self.rule_version,
            archive_root: self.archive_root.clone(),
            inventory_fingerprint: self.fingerprint.clone(),
        }
    }

    /// A compatible pre-proof index is still readable. Its next writer
    /// must take the normal unchanged transaction once, instead of the
    /// read-only probe, to add a proof derived from the current bytes.
    pub(super) fn inventory_current(&self, meta: &super::IndexMeta) -> bool {
        let Some(stored) = &meta.fallback else {
            return false;
        };
        if stored.inventory_fingerprint != self.fingerprint {
            return false;
        }
        if stored.archive_only_sessions > 0 && meta.schema_version == super::INDEX_SCHEMA_VERSION {
            if let Some(proof) = &self.manifest_proof {
                return meta.watermark.get(MANIFEST_PROOF).and_then(Value::as_str)
                    == Some(proof.as_str());
            }
        }
        true
    }

    pub(super) fn record_inventory(&self, meta: &mut super::IndexMeta, sessions: u64) {
        meta.fallback = Some(self.meta(sessions));
        if let Some(watermark) = meta.watermark.as_object_mut() {
            watermark.remove(MANIFEST_PROOF);
            if sessions > 0 && meta.schema_version == super::INDEX_SCHEMA_VERSION {
                if let Some(proof) = &self.manifest_proof {
                    watermark.insert(MANIFEST_PROOF.into(), Value::String(proof.clone()));
                }
            }
        }
    }

    pub fn meta(&self, archive_only_sessions: u64) -> FallbackMeta {
        FallbackMeta {
            rule_version: self.rule_version.to_string(),
            inventory_fingerprint: self.fingerprint.clone(),
            archive_root: self.archive_root.clone(),
            archive_only_sessions,
        }
    }

    /// The `detail.archive` block of one source build.
    pub fn detail(&self, report: &Report, identity_reason: Option<&'static str>) -> Value {
        let empty_carriers: u64 = report.unretrievable.values().sum();
        let mut value = json!({
            "status": if self.available() && report.reason.is_none() { "ok" } else { "failed" },
            "rule_version": self.rule_version,
            "inventory_fingerprint": self.fingerprint,
            "archive_root": self.archive_root,
            "archive_only_sessions": report.archive_only_sessions,
            "added": report.added,
            "removed": report.removed,
            "carriers_skipped": report.carriers_skipped,
            "skipped_registered_empty": report.skipped_registered_empty,
            // Zero-row archive-only carriers are accounted, not errors: the
            // reason says why the projection is final for this evidence.
            "empty_carriers": empty_carriers,
            "unretrievable": report.unretrievable,
            "oversize_rows": report.gaps.oversize,
            "invalid_rows": report.gaps.invalid,
            // Sessions the live source still owns as metadata with no body:
            // present, empty, and never archive gaps.
            "live_metadata_only": report.live_metadata_only,
            // Invariant: 0 = no session is backed by both origins at once.
            "duplicate_sessions": report.duplicate_sessions,
        });
        if let Some(reason) = self.error.as_ref().or(report.reason.as_ref()) {
            value["reason"] = json!(reason);
        }
        if let Some(reason) = identity_reason {
            if reason.starts_with("fallback_") {
                value["rebuild_reason"] = json!(reason);
            }
        }
        value
    }

    // -- cache --------------------------------------------------------------

    /// A carrier failure blocks publication of its provider's incomplete
    /// registry. Global manifest or domain failures still block all providers.
    fn provider_error(&self, provider: &str) -> Option<String> {
        self.error
            .as_ref()
            .or_else(|| self.provider_errors.get(provider))
            .cloned()
    }

    /// The inventory of the current manifest set: the composed cache file when
    /// it is current, otherwise one derivation pass over this run's snapshot.

    fn derive_inventory(&mut self) -> Result<InventoryFile, String> {
        let cache_root = self.cache_root.as_deref();
        // The composed inventory file is keyed by the manifest-set fingerprint.
        if let Some(cached) = load_cached_inventory(cache_root, &self.fingerprint) {
            return Ok(cached);
        }
        // Derive: one manifest parse pass groups every physical source; object
        // reads go through the run's snapshot, whose access map is computed on
        // that same pass (rework 3: the per-read handle re-scans all manifests
        // per object, which made a 4 000-carrier cold build quadratic).
        let batch = self.batch()?;
        let mut by_source: BTreeMap<String, Vec<&Manifest>> = BTreeMap::new();
        for manifest in batch.manifests {
            if manifest.source.kind == crate::archive::ATTACHMENT_SOURCE_KIND {
                continue;
            }
            by_source
                .entry(manifest.source.path.clone())
                .or_default()
                .push(manifest);
        }
        let mut errors = BTreeMap::new();
        let mut groups: Vec<CarrierGroup> = Vec::new();
        for (path, group) in &by_source {
            let selected = select_group_manifests(group);
            // An inaccessible carrier is intentionally absent. An accessible one
            // that fails to load must be retried even if manifests are unchanged.
            if selected
                .iter()
                .flat_map(|manifest| &manifest.objects)
                .any(|object| {
                    !batch
                        .access
                        .get(&object.sha256)
                        .is_some_and(|labels| labels.contains(batch.domain))
                })
            {
                continue;
            }
            let group_fp = group_fingerprint(&selected, group, &batch);
            let provider = selected
                .last()
                .map(|manifest| manifest.provider.clone())
                .unwrap_or_default();
            let kind = selected
                .last()
                .map(|manifest| manifest.source.kind.clone())
                .unwrap_or_default();
            let carrier = selected
                .last()
                .and_then(|manifest| manifest.source.carrier.clone());
            if selected.iter().any(|m| m.provider != provider) {
                for manifest in &selected {
                    errors.insert(
                        manifest.provider.clone(),
                        "archive carrier has conflicting providers".into(),
                    );
                }
                continue;
            }
            if let Some(cached) =
                cached_group(cache_root, &group_fp, &provider, &kind, carrier.as_deref())
            {
                groups.push(cached);
                continue;
            }
            let extracted = match kind.as_str() {
                "sqlite" => extract_sqlite_group(&batch, path).map(
                    |(sessions, baseline_digest, capture_seq)| {
                        (sessions, false, baseline_digest, capture_seq)
                    },
                ),
                "jsonl_file" | "whole_file" | "compressed_jsonl_file" => {
                    extract_jsonl_group(&batch, &selected)
                        .map(|(sessions, needs_infer)| (sessions, needs_infer, String::new(), 0u64))
                }
                "dsh_jsonl" => extract_dsh_group(&batch, &selected)
                    .map(|sessions| (sessions, false, String::new(), 0u64)),
                _ => Err("unsupported evidence kind".into()),
            };
            match extracted {
                Ok((sessions, needs_infer, baseline_digest, capture_seq)) => {
                    let group = CarrierGroup {
                        path: path.clone(),
                        provider,
                        kind,
                        carrier,
                        fingerprint: group_fp,
                        sessions,
                        needs_infer,
                        baseline_digest,
                        capture_seq,
                    };
                    store_group(cache_root, &group);
                    groups.push(group);
                }
                Err(error) => {
                    errors.entry(provider.clone()).or_insert_with(|| {
                        format!("archive inventory incomplete ({provider}, {kind}): {error}")
                    });
                }
            }
        }
        let state = InventoryFile {
            schema: INVENTORY_SCHEMA.to_string(),
            rule_version: super::FALLBACK_RULE_VERSION.to_string(),
            fingerprint: self.fingerprint.clone(),
            generated_at_ms: super::now_ms(),
            groups,
        };
        if !errors.is_empty() {
            // The manifest set can stay identical after an object is restored.
            // Never persist a partial inventory or register the affected source.
            self.provider_errors = errors;
            return Ok(state);
        }
        if let Some(cache_root) = cache_root {
            if let Ok(encoded) = serde_json::to_vec_pretty(&state) {
                let _ = crate::cache_store::write_atomic(
                    cache_root,
                    &["archive-inventory", "current.json"],
                    &encoded,
                );
            }
            prune_session_cache(cache_root, &state);
        }
        Ok(state)
    }

    /// Groups of one provider (path order, deterministic).
    fn groups_for(&self, provider: &str) -> Vec<CarrierGroup> {
        self.inventory
            .as_ref()
            .map(|inventory| {
                inventory
                    .groups
                    .iter()
                    .filter(|group| group.provider == provider)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The composed inventory file, when it describes this exact evidence set.
fn load_cached_inventory(cache_root: Option<&Path>, fingerprint: &str) -> Option<InventoryFile> {
    let cache_root = cache_root?;
    let path = crate::cache_store::join_checked(cache_root, &["archive-inventory", "current.json"])
        .ok()?;
    let state: InventoryFile = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if state.fingerprint == fingerprint
        && state.rule_version == super::FALLBACK_RULE_VERSION
        && state.schema == INVENTORY_SCHEMA
    {
        Some(state)
    } else {
        None
    }
}

fn cached_group(
    cache_root: Option<&Path>,
    fingerprint: &str,
    provider: &str,
    kind: &str,
    carrier: Option<&str>,
) -> Option<CarrierGroup> {
    let cache_root = cache_root?;
    let name = format!("{fingerprint}.json");
    let path =
        crate::cache_store::join_checked(cache_root, &["archive-inventory", "sessions", &name])
            .ok()?;
    let cached: CarrierGroup = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if cached.fingerprint == fingerprint
        && cached.provider == provider
        && cached.kind == kind
        && cached.carrier.as_deref() == carrier
    {
        Some(cached)
    } else {
        None
    }
}

fn store_group(cache_root: Option<&Path>, group: &CarrierGroup) {
    let Some(cache_root) = cache_root else {
        return;
    };
    let Ok(encoded) = serde_json::to_vec(group) else {
        return;
    };
    let name = format!("{}.json", group.fingerprint);
    let _ = crate::cache_store::write_atomic(
        cache_root,
        &["archive-inventory", "sessions", &name],
        &encoded,
    );
}

fn prune_session_cache(cache_root: &Path, state: &InventoryFile) {
    let live: BTreeSet<String> = state
        .groups
        .iter()
        .map(|group| format!("{}.json", group.fingerprint))
        .collect();
    let Ok(entries) = std::fs::read_dir(cache_root.join("archive-inventory").join("sessions"))
    else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".json") && !live.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Session ids of one archived JSONL carrier: the ids the live builder would
/// assign (Claude: every record's `sessionId`; Codex: the first
/// `session_meta.payload.id`).
fn extract_jsonl_group(
    batch: &EvidenceBatch<'_>,
    selected: &[&Manifest],
) -> Result<(BTreeSet<String>, bool), String> {
    // Only Claude records may fall back to the rel-path inference; every
    // Codex response_item belongs to its session_meta marker session.
    let provider = selected
        .last()
        .map(|manifest| manifest.provider.clone())
        .unwrap_or_default();
    let mut staged = stage_jsonl(batch, selected)?;
    let mut sessions = BTreeSet::new();
    let mut needs_infer = false;
    let mut first = true;
    let mut cursor = staged.reader();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        let line = crate::recall::port::reader::read_line_bounded(
            &mut cursor,
            &mut buffer,
            super::build::INDEX_LINE_LIMIT_BYTES,
            false,
        )
        .map_err(|error| error.to_string())?;
        match line {
            crate::recall::port::reader::BoundedLine::Eof => break,
            crate::recall::port::reader::BoundedLine::Line { too_long, .. } => {
                if too_long {
                    return Err("archive JSONL record exceeds 64 MiB index line limit".into());
                }
            }
        }
        while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
            buffer.pop();
        }
        if buffer.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&buffer) else {
            continue;
        };
        if first {
            first = false;
            // Codex: the marker rule of the live builder.
            if let Some(marker) = codex_marker_from_value(&value) {
                if let Some(session_id) = marker.session_id {
                    sessions.insert(session_id);
                    continue;
                }
            }
        }
        // Claude: the per-record rule of the live builder. A record without
        // its own sessionId indexes under the rel-path inference, so the
        // inferred id joins the session set at apply time.
        match crate::recall::providers::claude_code::record_meta(&value).session_id {
            Some(session_id) => {
                sessions.insert(session_id);
            }
            None if provider == "claude" => needs_infer = true,
            None => {}
        }
    }
    Ok((sessions, needs_infer))
}

/// Session ids of one archived DSH carrier: the session header's `id`.
///
/// A DSH carrier is a decoded logical JSONL stream whose first complete line is
/// the session header. A carrier without a readable header contributes no
/// session (never a guess from the directory name).
fn extract_dsh_group(
    batch: &EvidenceBatch<'_>,
    selected: &[&Manifest],
) -> Result<BTreeSet<String>, String> {
    let mut staged = stage_jsonl(batch, selected)?;
    let mut sessions = BTreeSet::new();
    let mut cursor = staged.reader();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        let line = crate::recall::port::reader::read_line_bounded(
            &mut cursor,
            &mut buffer,
            super::build::INDEX_LINE_LIMIT_BYTES,
            false,
        )
        .map_err(|error| error.to_string())?;
        match line {
            crate::recall::port::reader::BoundedLine::Eof => break,
            crate::recall::port::reader::BoundedLine::Line { too_long, .. } => {
                if too_long {
                    return Err("archive JSONL record exceeds 64 MiB index line limit".into());
                }
            }
        }
        while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
            buffer.pop();
        }
        if buffer.is_empty() {
            continue;
        }
        if let Some(header) = dsh::parse_header(&buffer) {
            sessions.insert(header.session_id);
        }
        // Only the header identifies the session; later lines need not be read.
        break;
    }
    Ok(sessions)
}

/// Session ids of one archived SQLite source: the `session_v2` rows at the
/// latest committed observation point. Only session-table evidence is
/// decompressed (the message payload stays unread until a session is wanted).
/// The session tables whose ids make up the archived inventory: V2 (the
/// generation the live index covers) plus V1 (sessions that were never
/// migrated and are invisible to the live builder).
const INVENTORY_SESSION_TABLES: [&str; 2] = ["session_v2", "session"];

/// Session ids of one archived SQLite source: every `session_v2` / `session`
/// row the evidence holds - the baseline rows **plus** every delta-touched id
/// under delete-keeping semantics (a committed delete stamps the deletion but
/// keeps the row content recoverable, so a session the user deleted in
/// OpenCode stays in the archived set). Only session-table evidence is
/// decompressed here; message payloads stay unread until a session is wanted.
fn extract_sqlite_group(
    batch: &EvidenceBatch<'_>,
    path: &str,
) -> Result<(BTreeSet<String>, String, u64), String> {
    let baselines = crate::evidence::sqlite_baselines_in(batch.manifests, path);
    let baseline = baselines
        .last()
        .ok_or_else(|| "no SQLite baseline committed".to_string())?;
    let mut sessions = BTreeSet::new();
    // Session tables are small: one chunk scan, ids only (streamed per chunk,
    // no row materialization).
    for chunk in &baseline.chunks {
        if !INVENTORY_SESSION_TABLES.contains(&chunk.table.as_str()) {
            continue;
        }
        batch.visit_sqlite::<crate::evidence::BaselineRowLine>(
            &chunk.sha256,
            Some(chunk),
            |line| {
                if let Some(id) = line.row.get("id").and_then(Value::as_str) {
                    sessions.insert(id.to_string());
                }
                Ok(())
            },
        )?;
    }
    let mut capture_seq = baseline.capture_seq;
    for meta in crate::evidence::sqlite_delta_batch_metas_in(batch.manifests, path) {
        if meta.baseline_generation != baseline.baseline_generation
            || meta.capture_seq <= baseline.capture_seq
        {
            continue;
        }
        batch.visit_sqlite::<crate::evidence::DeltaLine>(&meta.delta_object, None, |line| {
            if !INVENTORY_SESSION_TABLES.contains(&line.table.as_str()) {
                return Ok(());
            }
            if let Some(after) = line.after.as_ref() {
                if let Some(id) = after.get("id").and_then(Value::as_str) {
                    sessions.insert(id.to_string());
                    capture_seq = capture_seq.max(meta.capture_seq);
                    return Ok(());
                }
            }
            sessions.insert(row_id_from_key(&line.key));
            capture_seq = capture_seq.max(meta.capture_seq);
            Ok(())
        })?;
    }
    Ok((sessions, baseline.baseline_digest.clone(), capture_seq))
}

// ---------------------------------------------------------------------------
// JSONL carrier rebuild
// ---------------------------------------------------------------------------

// Only bounded scans may use this larger *stream* budget. Ordinary whole
// object readers retain MAX_OBJECT_DECODE_BYTES. Stage large carriers in
// anonymous, delete-on-close storage, never in a cache or evidence directory.
// The limit covers the sum of the selected generation (including append tails).
const MAX_CARRIER_BYTES: u64 = archive_provider::MAX_STAGED_BYTES;

fn evidence_error(error: crate::archive::ArchiveError) -> String {
    use crate::archive::ArchiveError as E;
    match error {
        E::AccessDenied(_) => "evidence access denied".into(),
        E::NotFound(_) => "evidence integrity: missing committed object".into(),
        E::Integrity(_) | E::Corrupt(_) => format!("evidence integrity: {error}"),
        _ => format!("evidence unavailable: {error}"),
    }
}

struct Carrier {
    data: Box<dyn ReadSeek>,
    len: u64,
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

impl Carrier {
    fn stage(batch: &EvidenceBatch<'_>, objects: &[(&str, u64)]) -> Result<Self, String> {
        let len = objects.iter().try_fold(0u64, |total, &(_, size)| {
            total
                .checked_add(size)
                .filter(|n| *n <= MAX_CARRIER_BYTES)
                .ok_or_else(|| {
                    format!("archive carrier exceeds streaming limit ({MAX_CARRIER_BYTES} bytes)")
                })
        })?;
        let mut data: Box<dyn ReadSeek> = if len <= crate::archive::MAX_OBJECT_DECODE_BYTES {
            let mut cursor = Cursor::new(Vec::with_capacity(len as usize));
            Self::append(batch, objects, &mut cursor)?;
            Box::new(cursor)
        } else {
            let mut file =
                crate::archive::private_spool().map_err(|e| format!("archive staging: {e}"))?;
            Self::append(batch, objects, &mut file)?;
            Box::new(file)
        };
        data.rewind().map_err(|e| e.to_string())?;
        Ok(Self { data, len })
    }

    fn append(
        batch: &EvidenceBatch<'_>,
        objects: &[(&str, u64)],
        out: &mut dyn std::io::Write,
    ) -> Result<(), String> {
        let reader = batch.archive.reader(batch.domain);
        for &(sha, size) in objects {
            batch.check_access(sha).map_err(evidence_error)?;
            reader
                .stage_verified(sha, size, MAX_CARRIER_BYTES, out, batch.view)
                .map_err(evidence_error)?;
        }
        Ok(())
    }

    fn reader(&mut self) -> BufReader<&mut dyn ReadSeek> {
        BufReader::with_capacity(crate::archive::OBJECT_CHUNK_BYTES, self.data.as_mut())
    }

    fn into_bytes(mut self) -> Result<Vec<u8>, String> {
        if self.len > crate::archive::MAX_OBJECT_DECODE_BYTES {
            return Err("archive whole-carrier materialization exceeds 64 MiB limit".into());
        }
        // The DSH parser and legacy Vec-returning API still require the whole
        // payload. Keep those callers under the original decode budget.
        let mut out = Vec::with_capacity(self.len as usize);
        self.data.read_to_end(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }
}

/// Reconstruct only committed, contiguous bytes. Compressed JSONL captures
/// already carry a decoded logical object alongside the original source.
fn stage_jsonl(batch: &EvidenceBatch<'_>, selected: &[&Manifest]) -> Result<Carrier, String> {
    if let Some(last) = selected
        .last()
        .filter(|m| m.source.kind == "compressed_jsonl_file")
    {
        let decoded = last
            .objects
            .iter()
            .find(|o| o.role == "decoded")
            .ok_or_else(|| "compressed carrier has no decoded object".to_string())?;
        return Carrier::stage(batch, &[(&decoded.sha256, decoded.bytes)]);
    }
    let mut ordered = selected.to_vec();
    ordered.sort_by_key(|manifest| manifest.source.range_start);
    let mut objects = Vec::new();
    let mut expected = 0u64;
    for manifest in ordered {
        if manifest.source.range_start != expected {
            return Err(format!(
                "committed archive byte ranges are not contiguous at offset {expected}"
            ));
        }
        let object = manifest
            .objects
            .first()
            .ok_or_else(|| "capture manifest has no object".to_string())?;
        expected = expected
            .checked_add(object.bytes)
            .ok_or("archive byte range overflow")?;
        objects.push((object.sha256.as_str(), object.bytes));
    }
    Carrier::stage(batch, &objects)
}

// ---------------------------------------------------------------------------
// Build-side application
// ---------------------------------------------------------------------------

/// One source's fallback application report (also the `detail.archive` input).
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub archive_only_sessions: u64,
    pub added: u64,
    pub removed: u64,
    pub carriers_skipped: u64,
    /// Archive-only sessions skipped this run because their registration says
    /// the current rule version projected zero rows for them (§D).
    pub skipped_registered_empty: u64,
    /// Registered archive-only sessions whose projection is empty, grouped by
    /// `unretrievable_reason` (`empty_carrier` when the carrier holds metadata
    /// but no retrievable body; an unlabelled legacy row reads as `unknown`
    /// until the in-place migration labels it).
    pub unretrievable: BTreeMap<String, u64>,
    /// Sessions that are still present in the live source as metadata only (no
    /// live units), so they are **not** gaps: the live source owns them with an
    /// empty body. Never projected from the archive.
    pub live_metadata_only: u64,
    /// Sessions the registry backed **and** the live scan already served with
    /// live rows, counted before this pass cleans them. 0 on a healthy index;
    /// a non-zero value is reported (and cleaned) instead of hidden.
    pub duplicate_sessions: u64,
    gaps: CoverageGaps,
    pub reason: Option<String>,
}

impl Report {
    pub fn new() -> Report {
        Report::default()
    }

    pub(super) fn disclose_dsh_gaps(&mut self, invalid: &BTreeMap<String, u64>) {
        self.gaps.invalid = invalid.values().fold(0u64, |n, x| n.saturating_add(*x));
        if self.gaps.invalid > 0 && self.reason.is_none() {
            self.reason = Some(format!(
                "archive DSH incomplete: {} invalid records",
                self.gaps.invalid
            ));
        }
    }
}

/// The registration reason of a zero-row archive projection: the carrier holds
/// the session metadata but no retrievable body (injected context, an encrypted
/// compaction, a session created and never used).
fn empty_carrier_reason(units: u64) -> Option<&'static str> {
    if units == 0 {
        Some(super::build::UNRETRIEVABLE_EMPTY_CARRIER)
    } else {
        None
    }
}

/// Sessions the registry backed that the live scan already served with live
/// rows, captured **before** cleanup. Live-first keeps this at 0; a non-zero
/// value is a dual-origin session the pass then cleans up (reported, never
/// silently ignored).
fn duplicate_origin_sessions(live: &BTreeSet<String>, registered_before: &BTreeSet<String>) -> u64 {
    registered_before.intersection(live).count() as u64
}

/// Fill the accounting fields every `apply_*` reports: the empty-carrier reason
/// tally and the duplicate-origin count observed at the start of the pass.
fn finish_report(
    writer: &Writer<'_>,
    report: &mut Report,
    live: &BTreeSet<String>,
    registered_before: &BTreeSet<String>,
) -> Result<(), String> {
    report.unretrievable = writer
        .archive_unretrievable_counts()
        .map_err(|error| error.to_string())?;
    report.duplicate_sessions = duplicate_origin_sessions(live, registered_before);
    Ok(())
}

/// What this run still has to do for one archive-only session (§D).
enum ArchiveWork {
    /// Project it from the evidence now: never registered, registered by an
    /// older rule version, or registered with rows that are gone.
    Pending,
    /// Registered by the current rule version with a **zero-row** projection:
    /// re-reading the carrier cannot produce rows, so the session is skipped
    /// and counted instead of being re-decompressed every run.
    SkippedEmpty,
    /// Registered by the current rule version and its rows are still present.
    Present,
}

/// Carrier-group fingerprint of one session: every group of this source that
/// holds the session, sorted, deduplicated, joined and hashed.
///
/// A zero-row registration is only valid for the exact evidence it read, so
/// the registry binds it to this value: a new capture of the session's carrier
/// changes its group fingerprint and forces the session through the projector
/// again. A session handled through one group hashes that one fingerprint
/// (`hex_sha256(fingerprint)`), which keeps the value stable across runs.
fn carrier_fingerprint_for(
    fingerprints: &BTreeMap<String, BTreeSet<String>>,
    session: &str,
) -> String {
    match fingerprints.get(session) {
        Some(groups) => {
            let joined = groups.iter().cloned().collect::<Vec<_>>().join("\n");
            crate::archive::hex_sha256(joined.as_bytes())
        }
        None => String::new(),
    }
}

/// Decide one session's work from the registration alone.
///
/// Rebuild when: not registered, `rule_version` is missing/old, the recorded
/// carrier fingerprint is missing or differs from the current one, or
/// `projected_units > 0` while the index no longer holds its archive rows.
/// Only a registration that matches **all three** facts and projected zero
/// rows is skipped. A full rebuild clears the registry (`Writer::reset`), so
/// those sessions are processed once again before being re-registered.
fn archive_work(
    writer: &Writer<'_>,
    session: &str,
    current_fingerprint: &str,
) -> Result<ArchiveWork, String> {
    let state = writer
        .archive_session_state(session)
        .map_err(|error| error.to_string())?;
    let Some(registration) = state else {
        return Ok(ArchiveWork::Pending);
    };
    if registration.rule_version.as_deref() != Some(super::FALLBACK_RULE_VERSION) {
        return Ok(ArchiveWork::Pending);
    }
    // A registration without, or with a different, carrier fingerprint was
    // written against other evidence: re-read it (the carrier may now hold
    // content the empty projection never saw).
    match registration.carrier_fingerprint.as_deref() {
        Some(recorded) if !recorded.is_empty() && recorded == current_fingerprint => {}
        _ => return Ok(ArchiveWork::Pending),
    }
    match registration.projected_units {
        Some(0) => Ok(ArchiveWork::SkippedEmpty),
        Some(_) if writer.archive_rows_present(session) => Ok(ArchiveWork::Present),
        // Rows vanished from the index: rebuild from the frozen evidence.
        Some(_) => Ok(ArchiveWork::Pending),
        // A registration written before the columns existed.
        None => Ok(ArchiveWork::Pending),
    }
}

/// Split the not-live sessions of one carrier into work and skips. Skips are
/// collected by session id, so a session held by several carriers is counted
/// once by the caller.
fn partition_archive_work(
    writer: &Writer<'_>,
    sessions: &BTreeSet<String>,
    fingerprints: &BTreeMap<String, BTreeSet<String>>,
    skipped: &mut BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let mut pending = Vec::new();
    for session in sessions {
        let current = carrier_fingerprint_for(fingerprints, session);
        match archive_work(writer, session, &current)? {
            ArchiveWork::Pending => pending.push(session.clone()),
            ArchiveWork::SkippedEmpty => {
                skipped.insert(session.clone());
            }
            ArchiveWork::Present => {}
        }
    }
    Ok(pending)
}

/// Index the carrier-group fingerprints of every session of this source.
fn session_fingerprints<'a>(
    entries: impl IntoIterator<Item = (&'a CarrierGroup, &'a BTreeSet<String>)>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut by_session: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (group, sessions) in entries {
        for session in sessions {
            by_session.entry(session.clone()).or_default().insert(
                if group.provider == "opencode" {
                    // Invalidate legacy registrations (including false empty
                    // outcomes) exactly once, without rebuilding other hosts.
                    format!("v2-bounded-rows:{}", group.fingerprint)
                } else {
                    group.fingerprint.clone()
                },
            );
        }
    }
    by_session
}

/// rel path of an archived carrier inside the live source root (Codex
/// compressed carriers map to their logical `.jsonl` name — the same rel the
/// live builder would use once Codex decompresses them again).
fn carrier_rel(live_root: &str, carrier_path: &str, kind: &str) -> Option<String> {
    let path = Path::new(carrier_path);
    // A deleted carrier must not migrate into a newly selected directory
    // through a replacement junction (including its nearest existing parent).
    if crate::recall::host_instr::has_link_on_path(path) {
        return None;
    }
    let logical = if kind == "compressed_jsonl_file" {
        crate::codex_rollout_file::logical_path(path)
    } else {
        path.to_path_buf()
    };
    rel_from_root(live_root, &logical)
}

fn admitted_jsonl(source: &SourceConfig, group: &CarrierGroup) -> Option<String> {
    if source.kind == SourceKind::Codex {
        let storage = source
            .storage
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&source.root).join("sessions"));
        if crate::recall::host_instr::has_link_on_path(&storage)
            || crate::recall::host_instr::has_link_on_path(Path::new(&group.path))
        {
            return None;
        }
        rel_from_root(storage.to_str()?, Path::new(&group.path))?;
    }
    carrier_rel(&source.root, &group.path, &group.kind)
}

/// Rebuild one carrier group's bytes through the run's manifest snapshot.
fn stage_group(batch: &EvidenceBatch<'_>, group: &CarrierGroup) -> Result<Carrier, String> {
    let group_manifests = batch.manifests_for(&group.path);
    let selected = select_group_manifests(&group_manifests);
    stage_jsonl(batch, &selected)
}

// ---------------------------------------------------------------------------
// Unchanged-round reports (read-only probe path)
// ---------------------------------------------------------------------------

/// One wanted session's work, decided from raw registry rows. The exact
/// [`archive_work`] rule without a `Writer`: the unchanged probe opens the index
/// read-only and never builds one.
enum RawWork {
    Pending,
    SkippedEmpty,
    Present,
}

/// The registry row of one session, read from an arbitrary (read-only ok)
/// connection. Same columns [`Writer::archive_session_state`] answers.
fn raw_registration(
    conn: &rusqlite::Connection,
    session: &str,
) -> Result<Option<(Option<String>, Option<i64>, Option<String>)>, String> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT rule_version, projected_units, carrier_fingerprint \
         FROM archive_sessions WHERE session_id = ?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(|error| error.to_string())
}

/// The [`archive_work`] decision for one session, read from raw rows.
fn raw_archive_work(
    conn: &rusqlite::Connection,
    session: &str,
    current_fingerprint: &str,
) -> Result<RawWork, String> {
    let Some((rule_version, units, carrier_fingerprint)) = raw_registration(conn, session)? else {
        return Ok(RawWork::Pending);
    };
    if rule_version.as_deref() != Some(super::FALLBACK_RULE_VERSION) {
        return Ok(RawWork::Pending);
    }
    // A registration without, or with a different, carrier fingerprint was
    // written against other evidence: re-read it.
    match carrier_fingerprint.as_deref() {
        Some(recorded) if !recorded.is_empty() && recorded == current_fingerprint => {}
        _ => return Ok(RawWork::Pending),
    }
    // Same normalization `ArchiveRegistration::projected_units` applies.
    match units.map(|value| value.max(0)) {
        Some(0) => Ok(RawWork::SkippedEmpty),
        Some(_) => {
            let present: i64 = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM doc_keys WHERE session_id = ?1 AND origin = 'archive')",
                    [session],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if present != 0 {
                Ok(RawWork::Present)
            } else {
                Ok(RawWork::Pending)
            }
        }
        // A registration written before the columns existed.
        None => Ok(RawWork::Pending),
    }
}

/// Sessions the registry holds (`Writer::archive_sessions` against a raw
/// connection).
fn raw_archive_sessions(conn: &rusqlite::Connection) -> Result<BTreeSet<String>, String> {
    let mut statement = conn
        .prepare("SELECT session_id FROM archive_sessions")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    let mut out = BTreeSet::new();
    for row in rows {
        out.insert(row.map_err(|error| error.to_string())?);
    }
    Ok(out)
}

/// The zero-row registration tally (`Writer::archive_unretrievable_counts`
/// against a raw connection).
fn raw_unretrievable_counts(conn: &rusqlite::Connection) -> Result<BTreeMap<String, u64>, String> {
    let mut statement = conn
        .prepare(
            "SELECT COALESCE(unretrievable_reason, 'unknown'), COUNT(*) \
             FROM archive_sessions WHERE COALESCE(projected_units, 0) = 0 \
             GROUP BY 1",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })
        .map_err(|error| error.to_string())?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (reason, count) = row.map_err(|error| error.to_string())?;
        out.insert(reason, count);
    }
    Ok(out)
}

/// Decide a whole wanted set read-only. `Err(())` means the pass would have had
/// work to do (`Pending`) and the caller must run the normal, writable round.
fn raw_partition(
    conn: &rusqlite::Connection,
    sessions: &BTreeSet<String>,
    fingerprints: &BTreeMap<String, BTreeSet<String>>,
    skipped: &mut BTreeSet<String>,
) -> Result<(), ()> {
    for session in sessions {
        let current = carrier_fingerprint_for(fingerprints, session);
        match raw_archive_work(conn, session, &current).map_err(|_| ())? {
            RawWork::Pending => return Err(()),
            RawWork::SkippedEmpty => {
                skipped.insert(session.clone());
            }
            RawWork::Present => {}
        }
    }
    Ok(())
}

impl FallbackContext {
    /// The archive report an **unchanged** round produces, computed without a
    /// write transaction.
    ///
    /// `Ok(None)` means the pass would have had work to do (a registration to
    /// drop, a session to project) and the caller must run the normal round.
    /// Every other outcome is byte-for-byte what [`apply_opencode`] reports on
    /// an index it has nothing to change.
    pub fn unchanged_report_opencode(
        &self,
        conn: &rusqlite::Connection,
        source: &SourceConfig,
        live_sessions: &BTreeSet<String>,
        unit_backed: &BTreeSet<String>,
    ) -> Result<Option<Report>, String> {
        if let Some(reason) = self.provider_error("opencode") {
            let mut report = Report::new();
            report.reason = Some(reason);
            return Ok(Some(report));
        }
        let groups = self.groups_for("opencode");
        let db_path = match source.db.as_deref() {
            Some(value) => PathBuf::from(value),
            None => Path::new(&source.root).join("opencode.db"),
        };
        let Some(group) = select_sqlite_group(&groups, &db_path) else {
            let mut report = Report::new();
            report.carriers_skipped = groups.len() as u64;
            // No matching carrier is a valid empty fallback for this live source.
            return Ok(Some(report));
        };
        let wanted: BTreeSet<String> = group
            .sessions
            .iter()
            .filter(|session| !live_sessions.contains(*session))
            .cloned()
            .collect();
        let registered = raw_archive_sessions(conn)?;
        if registered.difference(&wanted).next().is_some() {
            // Registrations to drop: writes, so not an unchanged round.
            return Ok(None);
        }
        let fingerprints = session_fingerprints(std::iter::once((&group, &group.sessions)));
        let mut skipped = BTreeSet::new();
        if raw_partition(conn, &wanted, &fingerprints, &mut skipped).is_err() {
            // A session the registry does not fully cover: the writable round
            // would project it.
            return Ok(None);
        }
        let mut report = Report::new();
        report.skipped_registered_empty = skipped.len() as u64;
        report.live_metadata_only = live_sessions.difference(unit_backed).count() as u64;
        report.duplicate_sessions = registered.intersection(unit_backed).count() as u64;
        report.unretrievable = raw_unretrievable_counts(conn)?;
        report.archive_only_sessions = registered.len() as u64;
        Ok(Some(report))
    }

    /// [`FallbackContext::unchanged_report_opencode`] for the DSH carriers (see
    /// [`apply_dsh`] for the mapping it mirrors).
    pub fn unchanged_report_dsh(
        &self,
        conn: &rusqlite::Connection,
        live_sessions: &BTreeSet<String>,
    ) -> Result<Option<Report>, String> {
        if let Some(reason) = self.provider_error("dsh") {
            let mut report = Report::new();
            report.reason = Some(reason);
            return Ok(Some(report));
        }
        let mut report = Report::new();
        let mut carriers: Vec<(String, CarrierGroup, BTreeSet<String>)> = Vec::new();
        let mut wanted: BTreeSet<String> = BTreeSet::new();
        for group in self.groups_for("dsh") {
            // The generation carrier is a capture fact (`source.carrier`); a
            // group without one is not readable evidence.
            let Some(rel) = group.carrier.clone() else {
                report.carriers_skipped += 1;
                continue;
            };
            if group.sessions.is_empty() {
                report.carriers_skipped += 1;
                continue;
            }
            let missing: BTreeSet<String> = group
                .sessions
                .iter()
                .filter(|session| !live_sessions.contains(*session))
                .cloned()
                .collect();
            for session in &missing {
                wanted.insert(session.clone());
            }
            carriers.push((rel, group, missing));
        }
        let registered = raw_archive_sessions(conn)?;
        if registered.difference(&wanted).next().is_some() {
            return Ok(None);
        }
        let fingerprints = session_fingerprints(
            carriers
                .iter()
                .map(|(_, group, _)| (group, &group.sessions)),
        );
        let mut skipped = BTreeSet::new();
        for (_, _, missing) in &carriers {
            if raw_partition(conn, missing, &fingerprints, &mut skipped).is_err() {
                return Ok(None);
            }
        }
        report.skipped_registered_empty = skipped.len() as u64;
        report.duplicate_sessions = registered.intersection(live_sessions).count() as u64;
        report.unretrievable = raw_unretrievable_counts(conn)?;
        report.archive_only_sessions = registered.len() as u64;
        Ok(Some(report))
    }

    /// [`FallbackContext::unchanged_report_opencode`] for the Claude Code /
    /// Codex JSONL carriers: the same carrier mapping, fingerprinting and
    /// registry decisions [`apply_jsonl`] performs, read-only.
    pub fn unchanged_report_jsonl(
        &self,
        conn: &rusqlite::Connection,
        source: &SourceConfig,
        live_sessions: &BTreeSet<String>,
    ) -> Result<Option<Report>, String> {
        if let Some(reason) = self.provider_error(match source.kind {
            SourceKind::ClaudeCode => "claude",
            SourceKind::Codex => "codex",
            _ => "",
        }) {
            let mut report = Report::new();
            report.reason = Some(reason);
            return Ok(Some(report));
        }
        let provider = match source.kind {
            SourceKind::ClaudeCode => "claude",
            SourceKind::Codex => "codex",
            _ => return Ok(Some(Report::new())),
        };
        let mut report = Report::new();
        let mut carriers: Vec<(String, CarrierGroup, BTreeSet<String>, BTreeSet<String>)> =
            Vec::new();
        let mut wanted: BTreeSet<String> = BTreeSet::new();
        for group in self.groups_for(provider) {
            let Some(rel) = admitted_jsonl(source, &group) else {
                report.carriers_skipped += 1;
                continue;
            };
            if provider == "claude" && rel.split(['/', '\\']).last() == Some("journal.jsonl") {
                report.carriers_skipped += 1;
                continue;
            }
            let mut sessions = group.sessions.clone();
            if group.needs_infer {
                if let Some(inferred) =
                    crate::recall::providers::claude_code::infer_session_id(&rel)
                {
                    sessions.insert(inferred);
                }
            }
            if provider == "codex" && sessions.is_empty() {
                if let Some(inferred) =
                    crate::providers::codex::infer_session_id_from_filename(Path::new(&rel))
                {
                    sessions.insert(inferred);
                }
            }
            let missing: BTreeSet<String> = sessions
                .iter()
                .filter(|session| !live_sessions.contains(*session))
                .cloned()
                .collect();
            for session in &missing {
                wanted.insert(session.clone());
            }
            carriers.push((rel, group, missing, sessions));
        }
        let registered = raw_archive_sessions(conn)?;
        if registered.difference(&wanted).next().is_some() {
            return Ok(None);
        }
        let fingerprints = session_fingerprints(
            carriers
                .iter()
                .map(|(_, group, _, sessions)| (group, sessions)),
        );
        let mut skipped = BTreeSet::new();
        for (_, _, missing, _) in &carriers {
            if raw_partition(conn, missing, &fingerprints, &mut skipped).is_err() {
                return Ok(None);
            }
        }
        report.skipped_registered_empty = skipped.len() as u64;
        report.duplicate_sessions = registered.intersection(live_sessions).count() as u64;
        report.unretrievable = raw_unretrievable_counts(conn)?;
        report.archive_only_sessions = registered.len() as u64;
        Ok(Some(report))
    }
}

/// Apply the fallback for a Claude Code / Codex source after its live scan.
pub(super) fn apply_jsonl(
    context: &FallbackContext,
    source: &SourceConfig,
    writer: &mut Writer<'_>,
    titles: &mut BTreeMap<String, String>,
) -> Result<Report, String> {
    let mut report = Report::new();
    if let Some(reason) = context.provider_error(match source.kind {
        SourceKind::ClaudeCode => "claude",
        SourceKind::Codex => "codex",
        _ => "",
    }) {
        report.reason = Some(reason);
        return Ok(report);
    }
    let provider = match source.kind {
        SourceKind::ClaudeCode => "claude",
        SourceKind::Codex => "codex",
        _ => return Ok(report),
    };
    let live_sessions = writer.live_sessions().map_err(|error| error.to_string())?;
    let registered = writer
        .archive_sessions()
        .map_err(|error| error.to_string())?;

    // Map archived carrier groups onto this source's rel paths. The full
    // session set of every carrier is kept beside the missing subset: the
    // registry fingerprint is derived from the carriers that hold a session.
    let mut carriers: Vec<(String, CarrierGroup, BTreeSet<String>, BTreeSet<String>)> = Vec::new();
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for group in context.groups_for(provider) {
        let Some(rel) = admitted_jsonl(source, &group) else {
            report.carriers_skipped += 1;
            continue;
        };
        // The live builder never indexes a Claude journal; the fallback must
        // not resurrect one under its file-name "session id".
        if provider == "claude" && rel.split(['/', '\\']).last() == Some("journal.jsonl") {
            report.carriers_skipped += 1;
            continue;
        }
        let mut sessions = group.sessions.clone();
        if group.needs_infer {
            // Records without their own sessionId index under the rel-path
            // inference (the live Claude rule).
            if let Some(inferred) = crate::recall::providers::claude_code::infer_session_id(&rel) {
                sessions.insert(inferred);
            }
        }
        if provider == "codex" && sessions.is_empty() {
            // Live rule: the session_meta marker wins; the file-name inference
            // applies only when the carrier has no marker at all.
            if let Some(inferred) =
                crate::providers::codex::infer_session_id_from_filename(Path::new(&rel))
            {
                sessions.insert(inferred);
            }
        }
        let missing: BTreeSet<String> = sessions
            .iter()
            .filter(|session| !live_sessions.contains(*session))
            .cloned()
            .collect();
        for session in &missing {
            wanted.insert(session.clone());
        }
        carriers.push((rel, group, missing, sessions));
    }

    let fingerprints = session_fingerprints(
        carriers
            .iter()
            .map(|(_, group, _, sessions)| (group, sessions)),
    );

    // Drop registry entries whose session is live again (or gone entirely):
    // origin-aware removal never touches live rows of the same session.
    for session in registered.difference(&wanted) {
        writer
            .remove_archive_session(session)
            .map_err(|error| error.to_string())?;
        writer
            .forget_archive_session(session)
            .map_err(|error| error.to_string())?;
        report.removed += 1;
    }

    // Decide every carrier against the **same** registry snapshot before
    // anything is registered: a session whose id is held by several carriers
    // must be projected from all of them in this run (a zero-row carrier that
    // sorts first must not hide the real content of a later one).
    let mut pending_by_carrier: Vec<Vec<String>> = Vec::with_capacity(carriers.len());
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    for (_, _, missing, _) in &carriers {
        pending_by_carrier.push(partition_archive_work(
            writer,
            missing,
            &fingerprints,
            &mut skipped,
        )?);
    }
    report.skipped_registered_empty += skipped.len() as u64;

    // Clear previously projected archive rows for sessions whose evidence or
    // access fingerprint changed so stale rows from superseded manifests never
    // survive beside the refreshed projection (`W1-F3`).
    let mut cleared_pending: BTreeSet<String> = BTreeSet::new();
    for pending in &pending_by_carrier {
        for session in pending {
            if cleared_pending.insert(session.clone()) {
                writer
                    .remove_archive_session(session)
                    .map_err(|error| error.to_string())?;
            }
        }
    }

    // Rebuild carriers that still have wanted sessions without rows. A
    // wanted session's evidence is frozen, so known-present rows are reused
    // and a session registered with an empty projection is not re-read at all.
    // The manifest snapshot is loaded on the first rebuild of this run and
    // shared by all of them (one manifest parse, not one per carrier).
    let mut batch: Option<EvidenceBatch<'_>> = None;
    let mut projected: BTreeSet<String> = BTreeSet::new();
    for ((rel, group, _, _), pending) in carriers.iter().zip(pending_by_carrier) {
        if pending.is_empty() {
            continue;
        }
        projected.extend(pending.iter().cloned());
        if batch.is_none() {
            batch = Some(context.batch()?);
        }
        let batch = batch.as_ref().expect("snapshot loaded above");
        let mut staged = {
            let _rebuild = crate::cost::phase("archive_carrier_rebuild");
            stage_group(batch, group)?
        };
        let marker = if provider == "codex" {
            let marker = codex_marker_from_reader(&mut staged.reader());
            staged.data.rewind().map_err(|e| e.to_string())?;
            marker
        } else {
            None
        };
        // A carrier may hold several session ids; only the wanted ones get
        // archive rows — a carrier sibling the live source still serves must
        // never be duplicated here (verifier B3).
        let whitelist: BTreeSet<String> = pending.iter().cloned().collect();
        {
            let _projection = crate::cost::phase("archive_projection");
            scan_jsonl_reader(
                source,
                rel,
                staged.reader(),
                0,
                0,
                marker.as_ref(),
                writer,
                ORIGIN_ARCHIVE,
                Some(&whitelist),
                titles,
            )
            .map_err(|error| error.message())?;
        }
    }

    // Register each session once, with the units all of its carriers produced
    // (`added` counts sessions, not carriers).
    for session in &projected {
        let units = writer
            .archive_unit_count(session)
            .map_err(|error| error.to_string())?;
        let fingerprint = carrier_fingerprint_for(&fingerprints, session);
        writer
            .remember_archive_session(session, units, &fingerprint, empty_carrier_reason(units))
            .map_err(|error| error.to_string())?;
        report.added += 1;
    }

    finish_report(writer, &mut report, &live_sessions, &registered)?;
    report.archive_only_sessions = writer
        .archive_sessions()
        .map(|sessions| sessions.len() as u64)
        .unwrap_or(0);
    Ok(report)
}

/// Apply the fallback for an OpenCode source after its live scan.
pub(super) fn apply_opencode(
    context: &FallbackContext,
    source: &SourceConfig,
    tx: &rusqlite::Transaction<'_>,
    writer: &mut Writer<'_>,
) -> Result<Report, String> {
    let mut report = Report::new();
    if let Some(reason) = context.provider_error("opencode") {
        report.reason = Some(reason);
        return Ok(report);
    }
    let live_sessions = writer
        .opencode_live_sessions()
        .map_err(|error| error.to_string())?;
    let registered = writer
        .archive_sessions()
        .map_err(|error| error.to_string())?;
    // The archived SQLite evidence this live database was captured from: the
    // group whose recorded path is this database, or the only one there is.
    let db_path = match source.db.as_deref() {
        Some(value) => PathBuf::from(value),
        None => Path::new(&source.root).join("opencode.db"),
    };
    let groups = context.groups_for("opencode");
    let Some(group) = select_sqlite_group(&groups, &db_path) else {
        for session in &registered {
            writer
                .remove_archive_session(session)
                .map_err(|error| error.to_string())?;
            writer
                .forget_archive_session(session)
                .map_err(|error| error.to_string())?;
            report.removed += 1;
        }
        report.carriers_skipped += groups.len() as u64;
        // No matching carrier is a valid empty fallback for this live source.
        return Ok(report);
    };
    let wanted: BTreeSet<String> = group
        .sessions
        .iter()
        .filter(|session| !live_sessions.contains(*session))
        .cloned()
        .collect();

    for session in registered.difference(&wanted) {
        writer
            .remove_archive_session(session)
            .map_err(|error| error.to_string())?;
        writer
            .forget_archive_session(session)
            .map_err(|error| error.to_string())?;
        report.removed += 1;
    }

    let fingerprints = session_fingerprints(std::iter::once((&group, &group.sessions)));
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    let pending = partition_archive_work(writer, &wanted, &fingerprints, &mut skipped)?;
    report.skipped_registered_empty += skipped.len() as u64;
    if !pending.is_empty() {
        let cache_root = context
            .cache_root
            .clone()
            .ok_or_else(|| "cache_root unavailable for the row mirror".to_string())?;
        let mirror = {
            let _rebuild = crate::cost::phase("archive_carrier_rebuild");
            ensure_row_mirror(context, &group, &cache_root, &wanted)?
        };
        let index = MirrorReader::open(&mirror).map_err(|error| error.to_string())?;
        for session in &pending {
            writer
                .remove_archive_session(session)
                .map_err(|error| error.to_string())?;
            let before = report.gaps.oversize + report.gaps.invalid;
            if !index.contains_session(session)? {
                // Unknown to the evidence (stale inventory): forget the entry
                // so the next inventory refresh decides again.
                writer
                    .forget_archive_session(session)
                    .map_err(|error| error.to_string())?;
                continue;
            }
            // A session present in both generations is indexed from V2 only
            // (V2 is what the live index covers; the V1 rows of a migrated
            // session are the same conversation).
            let added = {
                let _projection = crate::cost::phase("archive_projection");
                if index.has_v2_session(session)? {
                    index_session_rows(source, &index, session, tx, writer, &mut report.gaps)?
                } else {
                    index_v1_session_rows(source, &mirror, session, tx, writer)?
                }
            };
            report.added += added;
            if report.gaps.oversize + report.gaps.invalid != before {
                writer
                    .forget_archive_session(session)
                    .map_err(|e| e.to_string())?;
                continue;
            }
            let units = writer
                .archive_unit_count(session)
                .map_err(|error| error.to_string())?;
            let fingerprint = carrier_fingerprint_for(&fingerprints, session);
            writer
                .remember_archive_session(session, units, &fingerprint, empty_carrier_reason(units))
                .map_err(|error| error.to_string())?;
        }
    }
    if report.gaps.any() {
        report.reason = Some(report.gaps.summary());
    }

    // The live source still owns metadata-only sessions (session rows with no
    // body): the live scan keeps them in `sessions` with zero rows. They are not
    // archive gaps and are never projected. Count them against the unit-backed
    // live set (`live_sessions` above is the richer live set, which already
    // includes them).
    //
    // Both sets are the ones computed at the top of the pass: none of the work
    // above adds or removes a `live` row or a `sessions` row (archive rows and
    // registry entries only), so recomputing them was two identical scans.
    let live_named = live_sessions.clone();
    let unit_backed = writer.live_sessions().map_err(|error| error.to_string())?;
    report.live_metadata_only = live_named.difference(&unit_backed).count() as u64;

    finish_report(writer, &mut report, &unit_backed, &registered)?;
    report.archive_only_sessions = writer
        .archive_sessions()
        .map(|sessions| sessions.len() as u64)
        .unwrap_or(0);
    Ok(report)
}

/// Apply the fallback for a DSH source after its live scan.
///
/// The archived carrier is rebuilt from the committed logical ranges, decoded
/// as one logical stream and projected with the **live** DSH rules
/// (`dsh::project_event` via `build::dsh_record_units`), so an archived row and a
/// live row of the same event are identical apart from `origin` and the
/// archive-fallback locator marker.
pub(super) fn apply_dsh(
    context: &FallbackContext,
    source: &SourceConfig,
    writer: &mut Writer<'_>,
    validate_registered: bool,
    invalid: &mut BTreeMap<String, u64>,
) -> Result<Report, String> {
    let mut report = Report::new();
    if let Some(reason) = context.provider_error("dsh") {
        report.reason = Some(reason);
        return Ok(report);
    }
    let live_sessions = writer.live_sessions().map_err(|error| error.to_string())?;
    let registered = writer
        .archive_sessions()
        .map_err(|error| error.to_string())?;

    let mut carriers: Vec<(String, CarrierGroup, BTreeSet<String>)> = Vec::new();
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for group in context.groups_for("dsh") {
        if rel_from_root(&source.root, Path::new(&group.path)).is_none() {
            report.carriers_skipped += 1;
            continue;
        }
        // The generation carrier is a capture fact (`source.carrier`); a group
        // without one is not readable evidence and is never guessed from the
        // directory name.
        let Some(rel) = group.carrier.clone() else {
            report.carriers_skipped += 1;
            continue;
        };
        if group.sessions.is_empty() {
            report.carriers_skipped += 1;
            continue;
        }
        let missing: BTreeSet<String> = group
            .sessions
            .iter()
            .filter(|session| !live_sessions.contains(*session))
            .cloned()
            .collect();
        for session in &missing {
            wanted.insert(session.clone());
        }
        carriers.push((rel, group, missing));
    }

    for session in registered.difference(&wanted) {
        writer
            .remove_archive_session(session)
            .map_err(|error| error.to_string())?;
        writer
            .forget_archive_session(session)
            .map_err(|error| error.to_string())?;
        report.removed += 1;
    }

    let fingerprints = session_fingerprints(
        carriers
            .iter()
            .map(|(_, group, _)| (group, &group.sessions)),
    );
    // One manifest snapshot for every carrier rebuild of this run.
    let mut batch: Option<EvidenceBatch<'_>> = None;
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    // Keep a negative observation only while this exact archive carrier
    // is still selected, still needed, and its registration is current.
    let prior = std::mem::take(invalid);
    for (rel, group, missing) in &carriers {
        if missing.is_empty() {
            continue;
        }
        let pending = partition_archive_work(writer, missing, &fingerprints, &mut skipped)?;
        if pending.is_empty() && !validate_registered {
            if let Some(count) = prior.get(&group.fingerprint) {
                invalid.insert(group.fingerprint.clone(), *count);
            }
            continue;
        }
        for session in &pending {
            writer
                .remove_archive_session(session)
                .map_err(|error| error.to_string())?;
        }
        if batch.is_none() {
            batch = Some(context.batch()?);
        }
        let bytes = {
            let _rebuild = crate::cost::phase("archive_carrier_rebuild");
            stage_group(batch.as_ref().expect("snapshot loaded above"), group)?.into_bytes()?
        };
        let log = dsh::log_from_logical(rel, bytes);
        let dir_name = Path::new(rel)
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let Some((meta, bad)) = dsh::checked_meta(&log, &dir_name) else {
            report.carriers_skipped += 1;
            continue;
        };
        if bad > 0 && missing.contains(&meta.session_id) {
            invalid.insert(group.fingerprint.clone(), bad);
        }
        if pending.is_empty() {
            continue;
        }
        let whitelist: BTreeSet<String> = pending.iter().cloned().collect();
        if !whitelist.contains(&meta.session_id) {
            report.carriers_skipped += 1;
            continue;
        }
        let mut added = 0u64;
        let projection = crate::cost::phase("archive_projection");
        for line in log.lines() {
            let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
                continue;
            };
            let row_sha256 = sha256_hex(line.bytes);
            for mut unit in crate::recall::fulltext::build::dsh_record_units(
                rel,
                line.index,
                &value,
                &row_sha256,
                &meta,
            ) {
                if !whitelist.contains(&unit.session_id) {
                    continue;
                }
                unit.origin = ORIGIN_ARCHIVE;
                unit.locator.archive_fallback =
                    Some(crate::recall::refs::ArchiveLocator::record(&row_sha256));
                writer
                    .insert(&unit)
                    .map_err(|error| format!("{rel}: {error}"))?;
            }
        }
        drop(projection);
        for session in &pending {
            let units = writer
                .archive_unit_count(session)
                .map_err(|error| error.to_string())?;
            let fingerprint = carrier_fingerprint_for(&fingerprints, session);
            writer
                .remember_archive_session(session, units, &fingerprint, empty_carrier_reason(units))
                .map_err(|error| error.to_string())?;
            added += 1;
        }
        report.added += added;
    }
    report.skipped_registered_empty += skipped.len() as u64;

    finish_report(writer, &mut report, &live_sessions, &registered)?;
    report.archive_only_sessions = writer
        .archive_sessions()
        .map(|sessions| sessions.len() as u64)
        .unwrap_or(0);
    Ok(report)
}

fn source_path_matches(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.replace('\\', "/")
            .eq_ignore_ascii_case(&b.replace('\\', "/"))
    } else {
        a == b
    }
}

fn select_sqlite_group(groups: &[CarrierGroup], db_path: &Path) -> Option<CarrierGroup> {
    let mut candidates = groups
        .iter()
        .filter(|g| g.kind == "sqlite" && source_path_matches(&g.path, &db_path.to_string_lossy()));
    let found = candidates.next()?;
    candidates.next().is_none().then(|| found.clone())
}

// ---------------------------------------------------------------------------
// OpenCode row mirror (baseline-digest keyed materialization)
// ---------------------------------------------------------------------------

/// Read-only accessor over the row mirror of one baseline generation.
pub struct MirrorReader {
    conn: rusqlite::Connection,
}

impl MirrorReader {
    pub fn open(path: &Path) -> Result<MirrorReader, String> {
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|error| error.to_string())?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        Ok(MirrorReader { conn })
    }

    /// True when either generation holds the session (V2 `session_v2` or V1
    /// `session`, including rows a committed delete kept).
    pub fn has_session(&self, session_id: &str) -> bool {
        self.contains_session(session_id).unwrap_or(false)
    }

    fn contains_session(&self, session_id: &str) -> Result<bool, String> {
        for table in ["session_v2", "session"] {
            let present: i64 = self
                .conn
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id = ?1)"),
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if present != 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// True when the V2 evidence holds the session (same-id rule: a migrated
    /// session is always indexed from V2, never from its V1 copy).
    pub fn v2_session_exists(&self, session_id: &str) -> bool {
        self.has_v2_session(session_id).unwrap_or(false)
    }

    fn has_v2_session(&self, session_id: &str) -> Result<bool, String> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id = ?1)",
                [session_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value != 0)
            .map_err(|e| e.to_string())
    }

    /// One V1 session row: `None` when the V1 evidence has no such session.
    pub fn v1_session(&self, session_id: &str) -> Result<Option<MirrorSessionInfo>, String> {
        Self::v1_session_info(&self.conn, session_id)
    }

    /// [`MirrorReader::v1_session`] over a caller-owned connection: the shared
    /// single-connection path of `index_v1_session_rows` (`FIN-F06`) reads the
    /// session info, the message roles and the part rows through one
    /// connection and one read transaction.
    pub fn v1_session_info(
        conn: &rusqlite::Connection,
        session_id: &str,
    ) -> Result<Option<MirrorSessionInfo>, String> {
        let info: Option<MirrorSessionInfo> = conn
            .query_row(
                "SELECT title, parent_id, deleted_at_ms FROM session WHERE id = ?1",
                [session_id],
                |row| {
                    Ok(MirrorSessionInfo {
                        title: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        parent_id: row.get(1)?,
                        deleted_at_ms: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        Ok(info)
    }

    /// Read only metadata. The ordered body is visited separately.
    fn session_header(&self, session_id: &str) -> Result<MirrorSession, String> {
        let (title, parent_id, deleted_at_ms): (Option<String>, Option<String>, i64) = self
            .conn
            .query_row(
                "SELECT title, parent_id, deleted_at_ms FROM session_v2 WHERE id = ?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|error| error.to_string())?;
        Ok(MirrorSession {
            title: title.unwrap_or_default(),
            parent_id,
            deleted_at_ms,
            rows: Vec::new(),
        })
    }

    fn visit_messages(
        &self,
        session_id: &str,
        gaps: &mut CoverageGaps,
        mut visit: impl FnMut(MirrorRow) -> Result<(), String>,
    ) -> Result<(), String> {
        // Byte length, including any embedded NUL, before copying data to Rust.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, seq, type, time_created, length(CAST(data AS BLOB)), \
             CASE WHEN length(CAST(data AS BLOB)) <= ?2 THEN data END \
             FROM session_message WHERE session_id=?1 ORDER BY seq, id",
            )
            .map_err(|e| e.to_string())?;
        let max = crate::recall::port::sqlite_v2::MAX_ROW_BYTES as i64;
        let mut rows = stmt
            .query(rusqlite::params![session_id, max])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            if row
                .get::<_, Option<i64>>(4)
                .map_err(|e| e.to_string())?
                .unwrap_or(0)
                > max
            {
                gaps.oversize += 1;
                continue;
            }
            let Ok(data) = row.get::<_, String>(5) else {
                gaps.invalid += 1;
                continue;
            };
            visit(MirrorRow {
                id: row.get(0).map_err(|e| e.to_string())?,
                session_id: session_id.to_string(),
                seq: row
                    .get::<_, Option<i64>>(1)
                    .map_err(|e| e.to_string())?
                    .unwrap_or(0),
                message_type: row
                    .get::<_, Option<String>>(2)
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default(),
                time_created: row
                    .get::<_, Option<i64>>(3)
                    .map_err(|e| e.to_string())?
                    .unwrap_or(0),
                row_sha256: sha256_hex(data.as_bytes()),
                data,
            })?;
        }
        Ok(())
    }

    /// Compatibility API for bounded callers. Indexing uses visit_messages.
    pub fn session(&self, session_id: &str) -> Result<MirrorSession, String> {
        let mut session = self.session_header(session_id)?;
        let mut gaps = CoverageGaps::default();
        let mut total = 0u64;
        self.visit_messages(session_id, &mut gaps, |row| {
            total = total.saturating_add(
                (row.data.len()
                    + row.id.len()
                    + row.message_type.len()
                    + row.session_id.len()
                    + std::mem::size_of::<MirrorRow>()) as u64,
            );
            if total > crate::archive::MAX_OBJECT_DECODE_BYTES {
                return Err("archive session collection exceeds memory limit".into());
            }
            session.rows.push(row);
            Ok(())
        })?;
        if gaps.any() {
            return Err(gaps.summary());
        }
        Ok(session)
    }
}

#[derive(Default, Clone, Debug)]
struct CoverageGaps {
    oversize: u64,
    invalid: u64,
}
impl CoverageGaps {
    fn any(&self) -> bool {
        self.oversize + self.invalid > 0
    }
    fn summary(&self) -> String {
        format!(
            "archive OpenCode incomplete: {} oversized, {} invalid message rows",
            self.oversize, self.invalid
        )
    }
}

/// Session-row facts shared by both generations.
pub struct MirrorSessionInfo {
    pub title: String,
    pub parent_id: Option<String>,
    /// `0` when the session still exists in the evidence state; the deleting
    /// delta's observation time when the user deleted it (content kept).
    pub deleted_at_ms: i64,
}

/// One wanted session's rows as the V2 index builder expects them.
pub struct MirrorSession {
    pub title: String,
    pub parent_id: Option<String>,
    pub deleted_at_ms: i64,
    pub rows: Vec<MirrorRow>,
}

#[derive(Debug, Clone)]
pub struct MirrorRow {
    pub id: String,
    pub session_id: String,
    pub seq: i64,
    pub time_created: i64,
    pub message_type: String,
    /// The `data` column verbatim (the JSON text SQLite holds).
    pub data: String,
    pub row_sha256: String,
}

/// Clean stale `.building.<pid>` staging files of the same baseline digest
/// (crash leftovers from earlier runs; verifier NB-5). Files owned by the
/// current process are left alone so sibling threads never delete each other's
/// active staging file.
fn clean_stale_staging(dir: &Path, digest: &str) {
    let prefix = format!("{digest}.building.");
    let own_prefix = format!("{digest}.building.{}.", std::process::id());
    let own_exact = format!("{digest}.building.{}", std::process::id());
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix) && !name.starts_with(&own_prefix) && name != own_exact {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Process-wide per-digest lock serializing concurrent `ensure_row_mirror`
/// builds/updates when parallel `index_all` workers share a SQLite baseline.
fn mirror_digest_lock(digest: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>> =
        OnceLock::new();
    let table = LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|poison| poison.into_inner());
    guard
        .entry(digest.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Ensure the row mirror covers exactly the **wanted sessions** (rework 3:
/// the mirror is on-demand). Lifecycle over one baseline generation:
///
/// * fresh build: baseline rows of the wanted sessions, then every delta of
///   the generation filtered to them (delete-keeping, so a deleted session
///   keeps its pre-deletion content and `deleted_at_ms`);
/// * growth: newly wanted sessions get their baseline rows extracted and the
///   full delta range applied - delta lines are content-complete (`before` /
///   `after` rows), so re-applying the already-applied range for known
///   sessions is idempotent;
/// * shrink: rows of sessions that left the wanted set are deleted;
/// * advance: pending deltas of the generation, filtered to the wanted set.
///
/// All statements run in one transaction on the mirror; returns the path.
fn ensure_row_mirror(
    context: &FallbackContext,
    group: &CarrierGroup,
    cache_root: &Path,
    wanted: &BTreeSet<String>,
) -> Result<PathBuf, String> {
    let dir = cache_root.join("archive-inventory").join("rows");
    let batch = context.batch()?;
    let baselines = crate::evidence::sqlite_baselines_in(batch.manifests, &group.path);
    // Prefer the generation the inventory was derived from; if evidence moved
    // on in between (a capture committed a newer baseline after `prepare`),
    // serve from the newest committed generation - the next inventory refresh
    // re-keys the mirror.
    let baseline = baselines
        .iter()
        .find(|baseline| baseline.baseline_digest == group.baseline_digest)
        .or_else(|| baselines.last())
        .ok_or_else(|| "mirror baseline is no longer committed".to_string())?;
    let digest = baseline.baseline_digest.clone();
    // `FIN-F06`: two builds with different `wanted_sessions` sets must never
    // share one mirror file — a smaller set would shrink or replace the
    // other's rows while it is still being read. The mirror (and the
    // per-key mutex) is keyed by the baseline digest AND a deterministic
    // digest of the wanted set: identical intent shares one immutable file,
    // different intents build fully independent ones.
    let wanted_hash = wanted_sessions_digest(wanted);
    let mirror_key = format!("{digest}-{wanted_hash}");
    let digest_lock = mirror_digest_lock(&mirror_key);
    let _mirror_guard = digest_lock
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    std::fs::create_dir_all(&dir).map_err(|error| format!("mirror dir: {error}"))?;
    clean_stale_staging(&dir, &mirror_key);
    let mirror = dir.join(format!("{mirror_key}.sqlite"));
    let max_seq = crate::evidence::sqlite_delta_batch_metas_in(batch.manifests, &group.path)
        .iter()
        .filter(|meta| meta.baseline_generation == baseline.baseline_generation)
        .map(|meta| meta.capture_seq)
        .max()
        .unwrap_or(baseline.capture_seq);

    let state = MirrorState::load(&mirror).filter(|stored| {
        stored.schema == MIRROR_SCHEMA_VERSION
            && stored.source_path == group.path
            && stored.baseline_digest == digest
            && stored.group_fingerprint == group.fingerprint
    });
    let known: BTreeSet<String> = state
        .as_ref()
        .map(|stored| stored.sessions.iter().cloned().collect())
        .unwrap_or_default();
    let new_sessions: BTreeSet<String> = wanted.difference(&known).cloned().collect();
    let gone: BTreeSet<String> = known.difference(wanted).cloned().collect();
    let pending_deltas = state
        .as_ref()
        .map(|state| state.last_capture_seq < max_seq)
        .unwrap_or(false);
    if let Some(stored) = &state {
        if new_sessions.is_empty() && gone.is_empty() && !pending_deltas {
            let _ = stored;
            return Ok(mirror);
        }
    } else if wanted.is_empty() {
        return Ok(mirror);
    }

    let run = |mirror: &Path, fresh: bool| -> Result<(), String> {
        let mut conn =
            rusqlite::Connection::open(mirror).map_err(|error| format!("mirror open: {error}"))?;
        if fresh {
            // Best effort: pragma failures only slow the rebuild down.
            let _ = tune_rebuildable_cache(&conn);
            conn.execute_batch(MIRROR_SCHEMA)
                .map_err(|error| error.to_string())?;
        }
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let extract: BTreeSet<String> = if fresh {
            wanted.clone()
        } else {
            new_sessions.clone()
        };
        if !extract.is_empty() {
            insert_baseline_session_rows(&batch, baseline, &tx, &extract)?;
        }
        let after = if fresh || !new_sessions.is_empty() {
            baseline.capture_seq
        } else {
            state
                .as_ref()
                .map(|state| state.last_capture_seq)
                .unwrap_or(baseline.capture_seq)
        };
        let capture_seq = apply_session_deltas(
            &batch,
            &group.path,
            &tx,
            wanted,
            baseline.baseline_generation,
            after,
            max_seq,
        )?;
        for session in &gone {
            for table in ["session_v2", "session"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE id = ?1"),
                    rusqlite::params![session],
                )
                .map_err(|error| error.to_string())?;
            }
            for table in ["session_message", "message", "part"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE session_id = ?1"),
                    rusqlite::params![session],
                )
                .map_err(|error| error.to_string())?;
            }
        }
        let sessions: Vec<String> = wanted.iter().cloned().collect();
        MirrorState {
            schema: MIRROR_SCHEMA_VERSION.to_string(),
            source_path: group.path.clone(),
            baseline_digest: digest.clone(),
            group_fingerprint: group.fingerprint.clone(),
            last_capture_seq: capture_seq.max(max_seq),
            sessions,
        }
        .store(&tx)?;
        tx.commit().map_err(|error| error.to_string())
    };

    // Never mutate an already-published mirror file in place while concurrent
    // readers may be projecting from it (`FIN-F06`): stage a copy into a unique
    // per-thread temporary file, apply the delta update there, and publish via
    // atomic rename (or return the staged immutable path if a Windows reader
    // temporarily holds the destination).
    use std::sync::atomic::{AtomicU64, Ordering};
    static MIRROR_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = MIRROR_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = dir.join(format!(
        "{}.building.{}.{seq}",
        mirror_key,
        std::process::id()
    ));
    // Reserve with create_new. A stale filename or a reparse point must
    // never turn a copy failure into writing through an existing path.
    let mut guard = StagingGuard::create(&staging)?;
    if state.is_some() && mirror.exists() {
        std::fs::copy(&mirror, &staging).map_err(|error| error.to_string())?;
        if let Err(error) = run(&staging, false) {
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
        if std::fs::rename(&staging, &mirror).is_ok() {
            guard.published = true;
            return Ok(mirror);
        }
        // A concurrent reader on Windows holds `mirror` open: leave `mirror`
        // intact for that reader and publish a unique generation file name.
        let gen_mirror = dir.join(format!(
            "{}.g{}.{seq}.sqlite",
            mirror_key,
            std::process::id()
        ));
        std::fs::rename(&staging, &gen_mirror).map_err(|error| {
            let _ = std::fs::remove_file(&staging);
            error.to_string()
        })?;
        guard.published = true;
        return Ok(gen_mirror);
    }
    run(&staging, true)?;
    std::fs::rename(&staging, &mirror).map_err(|error| format!("mirror rename: {error}"))?;
    guard.published = true;
    Ok(mirror)
}

struct StagingGuard {
    file: PathBuf,
    published: bool,
}

impl StagingGuard {
    fn create(path: &Path) -> Result<Self, String> {
        crate::archive::reserve_mirror_staging(path).map_err(|e| format!("mirror staging: {e}"))?;
        Ok(Self {
            file: path.to_owned(),
            published: false,
        })
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            if suffix.is_empty() && self.published {
                continue;
            }
            let mut path = self.file.as_os_str().to_os_string();
            path.push(suffix);
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("agent-memory: mirror staging cleanup: {e}");
                }
            }
        }
    }
}

/// Deterministic digest of the wanted-session set (`FIN-F06`). The set is a
/// sorted `BTreeSet`; ids are length-prefixed so a join cannot alias two
/// different set boundaries onto the same hash.
fn wanted_sessions_digest(wanted: &BTreeSet<String>) -> String {
    let mut canonical = String::with_capacity(wanted.iter().map(|id| id.len() + 24).sum());
    for session in wanted {
        canonical.push_str(&session.len().to_string());
        canonical.push('\u{1f}');
        canonical.push_str(session);
        canonical.push('\u{1e}');
    }
    sha256_hex(canonical.as_bytes())
}

/// Mirror layout version. A stored mirror with a different version is rebuilt
/// (the mirror is a deletable cache; there is no in-place migration).
pub const MIRROR_SCHEMA_VERSION: &str = "agent-memory/opencode-row-mirror@3";

/// The mirror reproduces the whitelisted OpenCode row state - V2
/// (`session_v2` / `session_message`) **and** V1 (`session` / `message` /
/// `part`, sessions that were never migrated to V2) - with delete-keeping
/// semantics: a committed delete stores the row's last content and stamps
/// `deleted_at_ms` (the delta's observation time); a later insert/update
/// clears the stamp. The extra column is invisible to the V1/V2 readers
/// (they select their known columns only).
const MIRROR_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS mirror_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_v2 (
    id TEXT PRIMARY KEY,
    title TEXT,
    directory TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    parent_id TEXT,
    deleted_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS session_message (
    id TEXT PRIMARY KEY,
    session_id TEXT,
    seq INTEGER,
    type TEXT,
    time_created INTEGER,
    data TEXT,
    deleted_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS session_message_session
    ON session_message(session_id, seq);
CREATE TABLE IF NOT EXISTS session (
    id TEXT PRIMARY KEY,
    parent_id TEXT,
    title TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    deleted_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS message (
    id TEXT PRIMARY KEY,
    session_id TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    data TEXT,
    deleted_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS part (
    id TEXT PRIMARY KEY,
    message_id TEXT,
    session_id TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    data TEXT,
    deleted_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS message_session ON message(session_id);
CREATE INDEX IF NOT EXISTS part_session ON part(session_id);
";

#[derive(Debug, Clone)]
struct MirrorState {
    schema: String,
    source_path: String,
    baseline_digest: String,
    group_fingerprint: String,
    last_capture_seq: u64,
    /// Sessions the mirror currently holds rows for.
    sessions: Vec<String>,
}

impl MirrorState {
    fn load(path: &Path) -> Option<MirrorState> {
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let get = |key: &str| -> Option<String> {
            conn.query_row(
                "SELECT value FROM mirror_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .ok()
        };
        Some(MirrorState {
            schema: get("schema")?,
            source_path: get("source_path")?,
            baseline_digest: get("baseline_digest")?,
            group_fingerprint: get("group_fingerprint").unwrap_or_default(),
            last_capture_seq: get("last_capture_seq")?.parse().ok()?,
            sessions: get("sessions")
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default(),
        })
    }

    /// True when this state describes the given source's current evidence
    /// (same layout, same baseline generation, no pending delta batch).
    fn is_current(&self, batch: &EvidenceBatch<'_>, source_path: &str) -> bool {
        if self.schema != MIRROR_SCHEMA_VERSION || self.source_path != source_path {
            return false;
        }
        let group = batch.manifests_for(source_path);
        if group.is_empty()
            || group.iter().any(|m| {
                m.objects
                    .iter()
                    .any(|o| batch.check_access(&o.sha256).is_err())
            })
        {
            return false;
        }
        if group_fingerprint(&select_group_manifests(&group), &group, batch)
            != self.group_fingerprint
        {
            return false;
        }
        let baselines = crate::evidence::sqlite_baselines_in(batch.manifests, source_path);
        let Some(baseline) = baselines.last() else {
            return false;
        };
        if baseline.baseline_digest != self.baseline_digest {
            return false;
        }
        let max_seq = crate::evidence::sqlite_delta_batch_metas_in(batch.manifests, source_path)
            .iter()
            .filter(|meta| meta.baseline_generation == baseline.baseline_generation)
            .map(|meta| meta.capture_seq)
            .max()
            .unwrap_or(baseline.capture_seq);
        self.last_capture_seq == max_seq
    }

    fn store(&self, conn: &rusqlite::Connection) -> Result<(), String> {
        conn.execute("DELETE FROM mirror_meta", [])
            .map_err(|error| error.to_string())?;
        let sessions = serde_json::to_string(&self.sessions).unwrap_or_else(|_| "[]".into());
        for (key, value) in [
            ("schema", self.schema.clone()),
            ("source_path", self.source_path.clone()),
            ("baseline_digest", self.baseline_digest.clone()),
            ("group_fingerprint", self.group_fingerprint.clone()),
            ("last_capture_seq", self.last_capture_seq.to_string()),
            ("sessions", sessions),
        ] {
            conn.execute(
                "INSERT INTO mirror_meta(key, value) VALUES (?1, ?2)",
                rusqlite::params![key, value],
            )
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn mirror_column(value: &Value, column: &str) -> rusqlite::types::Value {
    match value.get(column) {
        None | Some(Value::Null) => rusqlite::types::Value::Null,
        Some(Value::String(text)) => rusqlite::types::Value::Text(text.clone()),
        Some(Value::Number(number)) => {
            rusqlite::types::Value::Integer(number.as_i64().unwrap_or(0))
        }
        Some(other) => rusqlite::types::Value::Text(other.to_string()),
    }
}

/// Insert one row into a mirror table. `deleted_at_ms` is `0` for live rows
/// and the deleting delta's observation time for rows kept by a committed
/// delete.
fn insert_mirror_row(
    conn: &rusqlite::Connection,
    table: &str,
    columns: &[&str],
    row: &Value,
    deleted_at_ms: i64,
) -> Result<(), String> {
    let mut values: Vec<rusqlite::types::Value> = columns
        .iter()
        .map(|column| mirror_column(row, column))
        .collect();
    values.push(rusqlite::types::Value::Integer(deleted_at_ms));
    let placeholders: Vec<String> = (1..=values.len())
        .map(|index| format!("?{index}"))
        .collect();
    let column_list = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .chain(std::iter::once("\"deleted_at_ms\"".to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT OR REPLACE INTO {table} ({column_list}) VALUES ({})",
        placeholders.join(", ")
    );
    // The SQL is per-(table, columns) stable, so the cached statement survives
    // every row of one mirror build instead of being re-parsed per row.
    let mut statement = conn
        .prepare_cached(&sql)
        .map_err(|error| format!("insert {table}: {error}"))?;
    statement
        .execute(rusqlite::params_from_iter(values.iter()))
        .map_err(|error| format!("insert {table}: {error}"))?;
    Ok(())
}

const SESSION_V2_COLUMNS: [&str; 6] = [
    "id",
    "title",
    "directory",
    "time_created",
    "time_updated",
    "parent_id",
];
const SESSION_MESSAGE_COLUMNS: [&str; 6] =
    ["id", "session_id", "seq", "type", "time_created", "data"];
const V1_SESSION_COLUMNS: [&str; 5] = ["id", "parent_id", "title", "time_created", "time_updated"];
const V1_MESSAGE_COLUMNS: [&str; 5] = ["id", "session_id", "time_created", "time_updated", "data"];
const V1_PART_COLUMNS: [&str; 6] = [
    "id",
    "message_id",
    "session_id",
    "time_created",
    "time_updated",
    "data",
];

/// The session-bearing whitelist tables the mirror retains, in parent-first
/// insert order.
fn mirror_table_columns(table: &str) -> Option<&'static [&'static str]> {
    match table {
        "session_v2" => Some(SESSION_V2_COLUMNS.as_slice()),
        "session_message" => Some(SESSION_MESSAGE_COLUMNS.as_slice()),
        "session" => Some(V1_SESSION_COLUMNS.as_slice()),
        "message" => Some(V1_MESSAGE_COLUMNS.as_slice()),
        "part" => Some(V1_PART_COLUMNS.as_slice()),
        _ => None,
    }
}

/// Replay one SQLite evidence source into `conn` (which must already carry
/// [`MIRROR_SCHEMA`]) with **delete-keeping semantics**: a committed delete
/// stores the `before` row content and stamps `deleted_at_ms` (the delta's
/// observation time) instead of removing the row; a later insert/update
/// stores the new content and clears the stamp. Returns the final capture
/// seq. Only the session-bearing whitelist tables are decompressed and
/// retained; the nearest baseline is loaded from its chunks and the deltas of
/// its generation are applied in capture order (the unfiltered replay's
/// bookkeeping).
/// Apply one committed delta line under delete-keeping semantics: a delete
/// keeps the `before` row content and stamps `deleted_at_ms` (the delta's
/// observation time); insert/update stores the new content and clears the
/// stamp. A delete without a `before` image drops the row (nothing
/// recoverable).
fn apply_delta_line_keep_deletes(
    conn: &rusqlite::Connection,
    line: &crate::evidence::DeltaLine,
) -> Result<(), String> {
    let Some(columns) = mirror_table_columns(&line.table) else {
        return Ok(());
    };
    if line.op == "delete" {
        match line.before.as_ref() {
            Some(before) => {
                insert_mirror_row(conn, &line.table, columns, before, line.observed_at_ms)
            }
            None => {
                let id = row_id_from_key(&line.key);
                conn.execute(
                    &format!("DELETE FROM {} WHERE id = ?1", line.table),
                    rusqlite::params![id],
                )
                .map_err(|error| error.to_string())?;
                Ok(())
            }
        }
    } else if let Some(after) = line.after.as_ref() {
        insert_mirror_row(conn, &line.table, columns, after, 0)
    } else {
        Ok(())
    }
}

/// Tunes a freshly created mirror/temp database for bulk rebuild. The mirror
/// is a deletable, rebuildable cache: durability across a crash mid-rebuild
/// is worthless (the staging file is discarded and rebuilt), so the rollback
/// journal and fsyncs are switched off. ~1000x on bulk inserts (verifier B4).
fn tune_rebuildable_cache(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
        .map_err(|error| error.to_string())
}

/// Insert the baseline rows of the **wanted sessions only** (rework 3: the
/// mirror is on-demand). Child-table chunks are decompressed and filtered by
/// the row's `session_id`; session-table chunks by the row's `id`. Memory
/// stays at one chunk; the mirror only ever holds wanted sessions' rows.
fn insert_baseline_session_rows(
    batch: &EvidenceBatch<'_>,
    baseline: &crate::evidence::SqliteBaseline,
    conn: &rusqlite::Connection,
    wanted: &BTreeSet<String>,
) -> Result<(), String> {
    for chunk in &baseline.chunks {
        let Some(columns) = mirror_table_columns(&chunk.table) else {
            continue;
        };
        // Session tables (V2 `session_v2` and V1 `session`) key by `id`;
        // child tables link by `session_id`.
        let by_id = is_session_table(&chunk.table);
        batch.visit_sqlite::<crate::evidence::BaselineRowLine>(
            &chunk.sha256,
            Some(chunk),
            |line| {
                if row_matches_wanted(&line.row, by_id, wanted) {
                    insert_mirror_row(conn, &chunk.table, columns, &line.row, 0)?;
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

/// Apply the committed delta batches of one baseline generation in
/// `(after_capture_seq, upto_capture_seq]` under delete-keeping semantics,
/// filtered to the wanted sessions (session-table lines by key id; child-table
/// lines by the row's `session_id`). Lines are content-complete
/// (`before`/`after`), so re-applying an already-applied batch is idempotent -
/// the growth path reuses this to backfill newly wanted sessions from the
/// baseline capture seq without re-touching known sessions.
fn apply_session_deltas(
    batch: &EvidenceBatch<'_>,
    source_path: &str,
    conn: &rusqlite::Connection,
    wanted: &BTreeSet<String>,
    baseline_generation: u64,
    after_capture_seq: u64,
    upto_capture_seq: u64,
) -> Result<u64, String> {
    let mut capture_seq = after_capture_seq;
    for meta in crate::evidence::sqlite_delta_batch_metas_in(batch.manifests, source_path) {
        if meta.baseline_generation != baseline_generation
            || meta.capture_seq <= after_capture_seq
            || meta.capture_seq > upto_capture_seq
        {
            continue;
        }
        batch.visit_sqlite::<crate::evidence::DeltaLine>(&meta.delta_object, None, |line| {
            if !delta_line_matches_wanted(&line, wanted) {
                return Ok(());
            }
            apply_delta_line_keep_deletes(conn, &line)?;
            Ok(())
        })?;
        capture_seq = meta.capture_seq;
    }
    Ok(capture_seq)
}

fn is_session_table(table: &str) -> bool {
    matches!(table, "session_v2" | "session")
}

/// Does this row belong to a wanted session? `by_id`: session tables match
/// by `id` (the key); child tables by the row's `session_id` link column.
fn row_matches_wanted(row: &Value, by_id: bool, wanted: &BTreeSet<String>) -> bool {
    if by_id {
        row.get("id").and_then(Value::as_str)
    } else {
        row.get("session_id").and_then(Value::as_str)
    }
    .is_some_and(|id| wanted.contains(id))
}

/// Same filter for one committed delta line (delete lines carry their session
/// link in `before`; insert/update in `after`).
fn delta_line_matches_wanted(line: &crate::evidence::DeltaLine, wanted: &BTreeSet<String>) -> bool {
    if !mirror_table_columns(&line.table).is_some() {
        return false;
    }
    if is_session_table(&line.table) {
        return wanted.contains(&row_id_from_key(&line.key));
    }
    let row = line.after.as_ref().or(line.before.as_ref());
    match row {
        Some(row) => row
            .get("session_id")
            .and_then(Value::as_str)
            .is_some_and(|session| wanted.contains(session)),
        None => false,
    }
}

/// Delta-line keys are `pk:["<id>"]` (canonical primary-key JSON); the id is
/// the first JSON string inside the brackets.
fn row_id_from_key(key: &str) -> String {
    let inner = key
        .strip_prefix("pk:[")
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or("");
    let trimmed = inner.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(trimmed);
    unquoted.replace("\\\"", "\"").replace("\\\\", "\\")
}

fn opencode_rel_path(source: &SourceConfig) -> String {
    match source.db.as_deref() {
        Some(db) => rel_from_root(&source.root, Path::new(db)).unwrap_or_else(|| {
            Path::new(db)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        }),
        None => "opencode.db".to_string(),
    }
}

fn archive_locator(deleted_at_ms: i64) -> crate::recall::refs::ArchiveLocator {
    crate::recall::refs::ArchiveLocator {
        record_sha256: None,
        deleted_at_ms: if deleted_at_ms > 0 {
            Some(deleted_at_ms)
        } else {
            None
        },
    }
}

fn remember_session_row(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    title: &str,
    session_kind: &'static str,
) -> Result<(), String> {
    tx.execute(
        "INSERT OR REPLACE INTO sessions(session_id, title, session_kind) VALUES (?1, ?2, ?3)",
        rusqlite::params![session_id, title, session_kind],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Build units for one archived V2 session from the mirror and insert them as
/// archive rows (plus the `sessions` row). `deleted_at_ms > 0` marks a session
/// the user deleted in OpenCode: the rows were kept by the mirror's
/// delete-keeping replay and the deletion time rides on every hit.
fn index_session_rows(
    source: &SourceConfig,
    index: &MirrorReader,
    session_id: &str,
    tx: &rusqlite::Transaction<'_>,
    writer: &mut Writer<'_>,
    gaps: &mut CoverageGaps,
) -> Result<u64, String> {
    let mut added = 0u64;
    let session = index.session_header(session_id)?;
    let session_kind =
        super::opencode_session_kind(session.parent_id.as_deref(), Some(&session.title));
    let title = if session.title.is_empty() {
        session_id.to_string()
    } else {
        session.title.clone()
    };
    let (title, _) = writer.redactor().redact(&title);
    remember_session_row(tx, session_id, title.as_ref(), session_kind)?;
    let rel_path = opencode_rel_path(source);
    let marker = archive_locator(session.deleted_at_ms);
    let mut invalid = 0;
    index.visit_messages(session_id, gaps, |row| {
        let Ok(value) = serde_json::from_str::<Value>(&row.data) else {
            invalid += 1;
            return Ok(());
        };
        if !value.is_object() {
            invalid += 1;
            return Ok(());
        }
        let mut units = super::build::opencode_units(
            session_id,
            &row.id,
            &title,
            session_kind,
            &rel_path,
            row.time_created,
            &row.message_type,
            &row.row_sha256,
            &value,
            0,
            None,
            None,
        );
        if units.is_empty() {
            return Ok(());
        }
        for unit in &mut units {
            unit.origin = ORIGIN_ARCHIVE;
            unit.locator.archive_fallback = Some(marker.clone());
        }
        for unit in &units {
            writer.insert(unit).map_err(|error| error.to_string())?;
            added += 1;
        }
        Ok(())
    })?;
    gaps.invalid += invalid;
    Ok(added)
}

/// Build units for one archived **V1** session (`session`/`message`/`part` —
/// sessions that were never migrated to V2 and are invisible to the live V2
/// index). The part records come from the ported V1 reader (the scan/readback
/// provider), the role rule and the block projection are the existing
/// provider/OpenCode-row logic; the locator is the V1 shape
/// (`session_id` + `message_id` + `part_id`) that `memory_read` resolves back
/// through the same reader.
fn index_v1_session_rows(
    source: &SourceConfig,
    mirror_path: &Path,
    session_id: &str,
    tx: &rusqlite::Transaction<'_>,
    writer: &mut Writer<'_>,
) -> Result<u64, String> {
    // One mirror connection and one read transaction for the whole session
    // projection (`FIN-F06`): the session info, the message roles and the part
    // rows are three separate reads that must not straddle a mirror
    // replacement — a metadata pin cannot see an A→B→A swap between two
    // checks, and the missing-session early exit used to skip the re-check
    // entirely. A single `BEGIN DEFERRED` snapshot makes every read below see
    // one mirror generation by construction, so no generation re-check is
    // needed.
    let conn = crate::recall::port::probe::open_readonly(mirror_path)
        .map_err(|error| error.to_string())?;
    conn.execute_batch("BEGIN DEFERRED")
        .map_err(|error| format!("mirror read transaction failed: {error}"))?;
    // Every path below must end the read transaction before returning; the
    // connection drop is the fail-safe rollback.
    let outcome = build_v1_session_units(source, &conn, session_id, tx, writer);
    if let Err(error) = conn.execute_batch("ROLLBACK") {
        if outcome.is_ok() {
            return Err(format!("mirror read transaction rollback failed: {error}"));
        }
    }
    outcome
}

/// Read one V1 session's projection through the caller's (transaction-pinned)
/// mirror connection and insert its units into the index writer. All mirror
/// reads — session info, message roles, part rows — happen inside the caller's
/// read transaction (`FIN-F06`).
fn build_v1_session_units(
    source: &SourceConfig,
    conn: &rusqlite::Connection,
    session_id: &str,
    tx: &rusqlite::Transaction<'_>,
    writer: &mut Writer<'_>,
) -> Result<u64, String> {
    let mut added = 0u64;
    let Some(info) = MirrorReader::v1_session_info(conn, session_id)? else {
        return Ok(0);
    };
    crate::recall::port::probe::require_v1(conn).map_err(|error| error.to_string())?;
    let session_kind = super::opencode_session_kind(info.parent_id.as_deref(), Some(&info.title));
    let title = if info.title.is_empty() {
        session_id.to_string()
    } else {
        info.title.clone()
    };
    let (title, _) = writer.redactor().redact(&title);
    remember_session_row(tx, session_id, title.as_ref(), session_kind)?;
    let rel_path = opencode_rel_path(source);
    let marker = archive_locator(info.deleted_at_ms);

    // The provider's role rule (`message.data.role`, missing -> unknown).
    let roles = crate::providers::opencode::sqlite_v1_message_roles(conn, session_id)?;
    let reader = crate::recall::port::sqlite_v1::V1Reader::parts_for_session_on(
        conn,
        &rel_path,
        session_id,
        crate::recall::port::sqlite_v2::MAX_ROW_BYTES,
        &mut crate::recall::port::Health::default(),
    )
    .map_err(|error| error.to_string())?;
    for part in reader {
        let PartData::Block(block) = &part.data else {
            continue;
        };
        let role = match roles
            .get(part.locator.message_id.as_deref().unwrap_or_default())
            .map(String::as_str)
        {
            Some("user") => crate::recall::contract::ROLE_USER,
            _ => crate::recall::contract::ROLE_ASSISTANT,
        };
        let outcome = crate::recall::port::classify_part(&part.data);
        let mut units = super::build::opencode_block_units(
            session_id,
            &title,
            session_kind,
            &rel_path,
            part.time_created,
            role,
            &part.row_sha256,
            part.locator.clone(),
            block,
            outcome,
            match block.get("type").and_then(Value::as_str) {
                Some("tool") => "tool",
                Some("reasoning") => "reasoning",
                _ => "text",
            },
            0,
            "",
            0,
            None,
            None,
            None,
        );
        if units.is_empty() {
            continue;
        }
        for unit in &mut units {
            unit.origin = ORIGIN_ARCHIVE;
            unit.locator.archive_fallback = Some(marker.clone());
        }
        for unit in &units {
            writer.insert(unit).map_err(|error| error.to_string())?;
            added += 1;
        }
    }
    Ok(added)
}

// ---------------------------------------------------------------------------
// Read side (memory_read; never writes the cache root)
// ---------------------------------------------------------------------------

/// Opened evidence for fallback readback.
pub struct ReadEvidence {
    archive: Archive,
    domain: String,
    cache_root: Option<PathBuf>,
}

impl ReadEvidence {
    pub fn open(config: &RecallConfig) -> Result<ReadEvidence, RecallError> {
        let root = configured_archive_root(config).ok_or_else(|| {
            RecallError::new(
                codes::DB_UNAVAILABLE,
                "archive-fallback ref has no configured archive source (fallback_archive_missing)",
            )
        })?;
        let archive = archive_provider::open(Path::new(&root))
            .map_err(|failure| RecallError::new(failure.code, failure.message.clone()))?;
        Ok(ReadEvidence {
            archive,
            domain: config.effective_domain(None),
            cache_root: config.cache_root.clone().map(PathBuf::from),
        })
    }

    /// Find the committed carrier group matching `rel_path` inside the live
    /// root and rebuild its logical bytes. When `record_sha256` is given, the
    /// record must be committed in exactly that group (§3.2 carrier check).
    pub fn rebuild_jsonl_carrier(
        &self,
        live_root: &str,
        rel_path: &str,
        record_sha256: Option<&str>,
    ) -> Result<Vec<u8>, RecallError> {
        self.rebuild_typed_carrier(live_root, rel_path, record_sha256, None)?
            .into_bytes()
            .map_err(read_failed)
    }

    fn rebuild_typed_carrier(
        &self,
        live_root: &str,
        rel_path: &str,
        record_sha256: Option<&str>,
        provider: Option<&str>,
    ) -> Result<Carrier, RecallError> {
        let snapshot = if let Some(expected) = provider {
            EvidenceSnapshot::for_read(
                &self.archive,
                &self.domain,
                |actual, kind, path, carrier| {
                    // This can only reject a path the complete reader below
                    // would skip. Retain directory carriers and both possible
                    // spellings of a file across capture generations.
                    if kind == "dsh_jsonl"
                        && carrier.is_some_and(|s| source_path_matches(s, rel_path))
                    {
                        return true;
                    }
                    if actual != expected {
                        return false;
                    }
                    let possible = |p: &str| {
                        !crate::recall::port::reader::rel_from_strings(live_root, p)
                            .is_some_and(|name| !source_path_matches(&name, rel_path))
                    };
                    possible(path)
                        || possible(
                            &crate::codex_rollout_file::logical_path(Path::new(path))
                                .to_string_lossy(),
                        )
                },
            )
        } else {
            EvidenceSnapshot::load(&self.archive, &self.domain)
        }
        .map_err(read_failed)?;
        let mut by_source: BTreeMap<&str, Vec<&Manifest>> = BTreeMap::new();
        for manifest in snapshot.manifests.as_slice() {
            by_source
                .entry(manifest.source.path.as_str())
                .or_default()
                .push(manifest);
        }
        for (path, group) in &by_source {
            let kind = group
                .last()
                .map(|manifest| manifest.source.kind.clone())
                .unwrap_or_default();
            if !matches!(
                kind.as_str(),
                "jsonl_file" | "compressed_jsonl_file" | "whole_file" | "dsh_jsonl"
            ) {
                continue;
            }
            let selected = select_group_manifests(group);
            if provider.is_some_and(|expected| selected.iter().any(|m| m.provider != expected)) {
                continue;
            }
            // Reject unrelated spellings cheaply. Keep all link, canonical
            // spelling (including 8.3), exact path and record checks for a
            // possible match. The directory entry alone never admits a path.
            if kind != "dsh_jsonl" {
                let physical = Path::new(path);
                let logical = if kind == "compressed_jsonl_file" {
                    crate::codex_rollout_file::logical_path(physical)
                } else {
                    physical.to_path_buf()
                };
                if crate::recall::port::reader::rel_from_strings(
                    live_root,
                    &logical.to_string_lossy(),
                )
                .is_some_and(|name| !source_path_matches(&name, rel_path))
                {
                    continue;
                }
            }
            let rel = if kind == "dsh_jsonl" {
                if rel_from_root(live_root, Path::new(path)).is_none() {
                    continue;
                }
                // A DSH group's `path` is the session directory; the ref names
                // the generation carrier recorded by the capture, so the live
                // root's current location does not matter here.
                match group.last().and_then(|m| m.source.carrier.clone()) {
                    Some(carrier) => carrier,
                    None => continue,
                }
            } else {
                let Some(rel) = carrier_rel(live_root, path, &kind) else {
                    continue;
                };
                rel
            };
            if !source_path_matches(&rel, rel_path) {
                continue;
            }
            if let Some(record_sha) = record_sha256 {
                let present = selected.iter().any(|manifest| {
                    manifest
                        .records
                        .iter()
                        .any(|record| record.sha256 == record_sha)
                });
                if !present {
                    return Err(RecallError::new(
                        codes::REF_LOCATOR_MISSING,
                        "archive record is not committed in the carrier named by rel_path",
                    ));
                }
            }
            let batch = EvidenceBatch::new(&self.archive, &snapshot, &self.domain);
            let staged = stage_jsonl(&batch, &selected).map_err(read_failed)?;
            batch.check_group()?;
            return Ok(staged);
        }
        Err(RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "no archived carrier matches ref.rel_path",
        ))
    }

    /// Reuse a verified read-only mirror connection, or rebuild just the
    /// requested session in a private SQLite memory database. Never put raw
    /// fallback text into a named temporary database.
    fn evidence_db(
        &self,
        source: &SourceConfig,
        session_id: &str,
    ) -> Result<rusqlite::Connection, RecallError> {
        let configured = source
            .db
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&source.root).join("opencode.db"));
        let matches = |path: &str| source_path_matches(path, &configured.to_string_lossy());
        let snapshot =
            EvidenceSnapshot::for_read(&self.archive, &self.domain, |_, _, path, _| matches(path))
                .map_err(read_failed)?;
        let batch = EvidenceBatch::new(&self.archive, &snapshot, &self.domain);
        if let Some(cache_root) = &self.cache_root {
            let dir = cache_root.join("archive-inventory").join("rows");
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut paths: Vec<PathBuf> = entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("sqlite"))
                    .collect();
                paths.sort();
                for mirror in paths {
                    let Some(state) = MirrorState::load(&mirror) else {
                        continue;
                    };
                    if !matches(&state.source_path) || !state.is_current(&batch, &state.source_path)
                    {
                        continue;
                    }
                    let Ok(index) = MirrorReader::open(&mirror) else {
                        continue;
                    };
                    if index.contains_session(session_id).unwrap_or(false) {
                        batch.check_group()?;
                        return Ok(index.conn);
                    }
                }
            }
        }
        let sqlite_sources: BTreeSet<_> = batch
            .manifests
            .iter()
            .filter(|m| m.source.kind == "sqlite" && matches(&m.source.path))
            .map(|m| m.source.path.clone())
            .collect();
        for source_path in &sqlite_sources {
            if batch
                .manifests_for(source_path)
                .iter()
                .flat_map(|m| &m.objects)
                .any(|object| batch.check_access(&object.sha256).is_err())
            {
                return Err(RecallError::new(
                    codes::DOMAIN_DENIED,
                    "archive SQLite evidence denied",
                ));
            }
            let conn = private_session_connection().map_err(materialization_error)?;
            (|| {
                let baseline = crate::evidence::sqlite_baselines_in(batch.manifests, source_path)
                    .pop()
                    .ok_or_else(|| "no SQLite baseline committed".to_string())?;
                let wanted: BTreeSet<String> = [session_id.to_string()].into_iter().collect();
                insert_baseline_session_rows(&batch, &baseline, &conn, &wanted)?;
                let max_seq =
                    crate::evidence::sqlite_delta_batch_metas_in(batch.manifests, source_path)
                        .iter()
                        .filter(|m| m.baseline_generation == baseline.baseline_generation)
                        .map(|m| m.capture_seq)
                        .max()
                        .unwrap_or(baseline.capture_seq);
                if max_seq > baseline.capture_seq {
                    apply_session_deltas(
                        &batch,
                        source_path,
                        &conn,
                        &wanted,
                        baseline.baseline_generation,
                        baseline.capture_seq,
                        max_seq,
                    )?;
                }
                conn.execute_batch("PRAGMA query_only=ON")
                    .map_err(|e| e.to_string())
            })()
            .map_err(materialization_error)?;
            let index = MirrorReader { conn };
            if index
                .contains_session(session_id)
                .map_err(materialization_error)?
            {
                #[cfg(feature = "test-hooks")]
                crate::recall::test_hooks::run_hook("archive_private_session_ready");
                batch.check_group()?;
                return Ok(index.conn);
            }
        }
        Err(RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "session is not present in any archived SQLite source",
        ))
    }
}

fn materialization_error(message: String) -> RecallError {
    if message.starts_with("evidence access denied") {
        return RecallError::new(codes::DOMAIN_DENIED, "archive SQLite access denied");
    }
    if message.starts_with("evidence integrity")
        || message.contains("SQLite evidence")
        || message.contains("SQLite baseline")
        || message.contains("SQLite chunk")
    {
        return read_failed(format!("archive SQLite integrity: {message}"));
    }
    read_failed(format!(
        "archive SQLite materialization or storage: {message}"
    ))
}

fn read_failed(message: impl Into<String>) -> RecallError {
    RecallError::new(codes::REF_READ_FAILED, message.into())
}

/// Route an archive-fallback `memory_read` request into the evidence.
pub fn read_fallback(
    config: &RecallConfig,
    source: &SourceConfig,
    request: &crate::recall::read::ReadRequest,
) -> Result<crate::recall::read::ReadOutcome, RecallError> {
    let mut evidence = ReadEvidence::open(config)?;
    evidence.domain = request.effective_domain(config);
    // A racing edit can add a restriction in a previously unrelated
    // manifest, even if its size and write time are restored. Notifications
    // are an extra veto, never a reason to skip any content check.
    #[cfg(windows)]
    let directory = evidence.archive.root().join("archive").join("manifests");
    #[cfg(windows)]
    let watch = crate::recall::snapshot::ChangeVeto::begin(&directory);
    #[cfg(windows)]
    let before = if watch.is_none() {
        Some(
            evidence
                .archive
                .manifests_verified_content()
                .map_err(|e| read_failed(e.to_string()))?,
        )
    } else {
        None
    };
    let result = match source.kind {
        SourceKind::Opencode => evidence.read_opencode(source, request),
        SourceKind::Codex => evidence.read_codex(source, request),
        SourceKind::ClaudeCode => evidence.read_claude(source, request),
        SourceKind::Dsh => evidence.read_dsh(source, request),
        _ => Err(RecallError::new(
            codes::REF_SOURCE_MISMATCH,
            "archive-fallback refs exist only for opencode, codex, claude_code and dsh sources",
        )),
    }?;
    #[cfg(feature = "test-hooks")]
    crate::recall::test_hooks::run_hook("archive_fallback_before_delivery");
    #[cfg(windows)]
    {
        let clear = match (watch, before) {
            (Some(w), _) => w.clear(&directory),
            (None, Some(old)) => evidence
                .archive
                .manifests_verified_content()
                .is_ok_and(|current| Arc::ptr_eq(&old, &current)),
            _ => false,
        };
        if !clear {
            return Err(read_failed("archive changed during read; retry"));
        }
    }
    Ok(result)
}

impl ReadEvidence {
    fn read_opencode(
        &self,
        source: &SourceConfig,
        request: &crate::recall::read::ReadRequest,
    ) -> Result<crate::recall::read::ReadOutcome, RecallError> {
        let reference = &request.reference;
        if crate::recall::host_instr::has_link_on_path(&super::freshness::opencode_db_path(source))
            || reference.rel_path != opencode_rel_path(source)
        {
            return Err(read_failed(
                "archive reference is outside the current database",
            ));
        }
        if !matches!(
            reference.schema_gen.as_str(),
            SCHEMA_SQLITE_V2 | crate::recall::contract::SCHEMA_SQLITE_V1
        ) {
            return Err(RecallError::new(
                codes::REF_SOURCE_MISMATCH,
                "archive-fallback opencode refs use sqlite-v2 or sqlite-v1",
            ));
        }
        let session_id = reference
            .locator
            .session_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                RecallError::new(
                    codes::REF_LOCATOR_MISSING,
                    "fallback opencode locator requires a session_id",
                )
            })?;
        let conn = self.evidence_db(source, session_id)?;
        let port_error = |err: crate::recall::port::model::PortError| {
            RecallError::new(crate::recall::providers::port_code(&err), err.message())
        };
        let mut reader = match reference.schema_gen.as_str() {
            crate::recall::contract::SCHEMA_SQLITE_V1 => {
                crate::recall::port::probe::require_v1(&conn).map_err(port_error)?;
                crate::recall::port::reader::Reader::V1(
                    crate::recall::port::sqlite_v1::V1Reader::from_connection(
                        conn,
                        &reference.rel_path,
                    ),
                )
            }
            _ => {
                crate::recall::port::probe::require_v2(&conn).map_err(port_error)?;
                let parent_id_available =
                    crate::recall::port::probe::table_columns(&conn, "session_v2")
                        .map_err(|e| read_failed(format!("archive SQLite schema: {e}")))?
                        .is_some_and(|columns| columns.contains("parent_id"));
                let reader = crate::recall::port::sqlite_v2::V2Reader::from_connection(
                    conn,
                    &reference.rel_path,
                    parent_id_available,
                )
                .map_err(port_error)?;
                crate::recall::port::reader::Reader::V2(reader)
            }
        };
        crate::recall::read::read_parts_after_resolve(&mut reader, request)
    }

    fn read_codex(
        &self,
        source: &SourceConfig,
        request: &crate::recall::read::ReadRequest,
    ) -> Result<crate::recall::read::ReadOutcome, RecallError> {
        let reference = &request.reference;
        let storage = source
            .storage
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&source.root).join("sessions"));
        let carrier = Path::new(&source.root).join(&reference.rel_path);
        if crate::recall::host_instr::has_link_on_path(&storage)
            || crate::recall::host_instr::has_link_on_path(&carrier)
            || rel_from_root(&storage.to_string_lossy(), &carrier).is_none()
        {
            return Err(read_failed(
                "archive reference is outside the current storage",
            ));
        }
        let record_sha = reference
            .locator
            .archive_fallback
            .as_ref()
            .and_then(|archive| archive.record_sha256.clone());
        let bytes = self.rebuild_typed_carrier(
            &source.root,
            &reference.rel_path,
            record_sha.as_deref(),
            Some("codex"),
        )?;
        crate::recall::read::scan_codex_stream(BufReader::new(bytes.data), request)
    }

    fn read_claude(
        &self,
        source: &SourceConfig,
        request: &crate::recall::read::ReadRequest,
    ) -> Result<crate::recall::read::ReadOutcome, RecallError> {
        let reference = &request.reference;
        let record_sha = reference
            .locator
            .archive_fallback
            .as_ref()
            .and_then(|archive| archive.record_sha256.clone());
        let bytes = self.rebuild_typed_carrier(
            &source.root,
            &reference.rel_path,
            record_sha.as_deref(),
            Some("claude"),
        )?;
        crate::recall::read::scan_claude_stream(BufReader::new(bytes.data), request)
    }

    /// A DSH archive-fallback ref names a carrier relative path and a logical
    /// line; the committed logical ranges are re-spliced and the same DSH
    /// scanner runs over them.
    fn read_dsh(
        &self,
        source: &SourceConfig,
        request: &crate::recall::read::ReadRequest,
    ) -> Result<crate::recall::read::ReadOutcome, RecallError> {
        let reference = &request.reference;
        if reference.schema_gen != SCHEMA_DSH_JSONL {
            return Err(RecallError::new(
                codes::REF_SOURCE_MISMATCH,
                "archive-fallback dsh refs use dsh-jsonl",
            ));
        }
        let record_sha = reference
            .locator
            .archive_fallback
            .as_ref()
            .and_then(|archive| archive.record_sha256.clone());
        let bytes = self.rebuild_typed_carrier(
            &source.root,
            &reference.rel_path,
            record_sha.as_deref(),
            Some("dsh"),
        )?;
        let log = dsh::log_from_logical(
            &reference.rel_path,
            bytes.into_bytes().map_err(read_failed)?,
        );
        crate::recall::read::scan_dsh_log(&log, request)
    }
}

/// One session per read. Limit the database (including its indexes) to
/// 128 MiB. A larger session must use the normal indexed mirror; never
/// silently spill to the default temp directory or report a missing locator.
fn private_session_connection() -> Result<rusqlite::Connection, String> {
    let conn = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA page_size=4096; PRAGMA max_page_count=32768;
        PRAGMA temp_store=MEMORY; PRAGMA journal_mode=OFF;",
    )
    .map_err(|e| e.to_string())?;
    conn.execute_batch(MIRROR_SCHEMA)
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

#[cfg(test)]
mod archive_checkpoint_tests {
    use super::*;

    #[test]
    fn read_ahead_preserves_serial_proof_and_first_error() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let mut expected = Sha256::new();
        expected.update(b"fallback-inventory-v3\0lab\0");
        let mut files = Vec::new();
        let mut fixtures = Vec::new();
        let mut tail_fixture = None;
        for i in 0..143 {
            let name = format!("{i:04}.json");
            let mut fixture = tempfile::Builder::new()
                .prefix(&name)
                .tempfile_in(dir.path())
                .unwrap();
            let length = if i < 4 { 128 * 1024 + i - 1 } else { i };
            let body = vec![i as u8; length];
            std::io::Write::write_all(&mut fixture, &body).unwrap();
            let path = fixture.path().to_path_buf();
            let (handle, temp_path) = fixture.into_parts();
            if i == 2 {
                tail_fixture = Some(handle);
            }
            fixtures.push(Some(temp_path));
            expected.update(name.as_bytes());
            expected.update(b"\0");
            expected.update((length as u64).to_le_bytes());
            expected.update(&body);
            expected.update(b"\0");
            files.push((name, path));
        }
        assert_eq!(
            manifest_set_fingerprint("lab", &files).unwrap(),
            format!("{:x}", expected.finalize())
        );
        let mut seen = 0;
        read_inventory(&files, true, |name, bytes, proof| {
            assert_eq!(name, files[seen].0);
            assert_eq!(bytes, std::fs::read(&files[seen].1).unwrap());
            if let Some(digest) = proof {
                assert_eq!(digest[..], Sha256::digest(bytes)[..]);
            }
            seen += 1;
        })
        .unwrap();
        assert_eq!(seen, files.len());
        let (legacy, computed) = inventory_digests("lab", &files, true).unwrap();
        let proof = computed.as_deref().unwrap();
        assert_eq!(proof.len(), 64);
        let leaves = files
            .iter()
            .map(|(_, path)| Sha256::digest(std::fs::read(path).unwrap()).into())
            .collect::<Vec<_>>();
        assert_eq!(inventory_proof("lab", &legacy, &files, &leaves), proof);
        assert_eq!(manifest_set_fingerprint("lab", &files).unwrap(), legacy);
        let allows =
            |domain: &str, list: &[(String, PathBuf)], legacy: &str, supplied: Option<&str>| {
                inventory_matches(domain, list, legacy, supplied)
            };
        assert!(allows("lab", &files, &legacy, Some(proof)));
        assert!(allows("lab", &files, &legacy, None));
        assert!(allows("lab", &files, &legacy, Some("bad")));
        assert!(allows("lab", &files, &legacy, Some(&"0".repeat(64))));
        assert!(!allows("alt", &files, &legacy, Some(proof)));
        assert!(!allows("lab", &files, &"0".repeat(64), Some(proof)));
        assert!(!allows("lab", &files[1..], &legacy, Some(proof)));
        let mut swap = files.clone();
        swap.swap(0, 1);
        assert!(!allows("lab", &swap, &legacy, Some(proof)));
        swap.swap(0, 1);
        swap[1].0 = "renamed.json".into();
        assert!(!allows("lab", &swap, &legacy, Some(proof)));
        // The tail beyond the read-ahead limit is part of both proofs.
        let path = &files[2].1;
        let mut old = std::fs::read(path).unwrap();
        assert!(old.len() > 128 * 1024);
        let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
        *old.last_mut().unwrap() ^= 1;
        let mut tail = tail_fixture.unwrap();
        std::io::Seek::rewind(&mut tail).unwrap();
        std::io::Write::write_all(&mut tail, &old).unwrap();
        tail.set_modified(mtime).unwrap();
        drop(tail);
        assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), mtime);
        assert!(!allows("lab", &files, &legacy, Some(proof)));
        let (other, modified) = inventory_digests("lab", &files, true).unwrap();
        assert_ne!(other, legacy);
        assert_ne!(modified, computed);
        assert!(!allows("lab", &files, &legacy, modified.as_deref()));
        assert!(allows("lab", &files, &other, Some(proof)));
        for i in [3, 8] {
            fixtures[i].take().unwrap().close().unwrap();
        }
        assert!(!allows("lab", &files, &other, modified.as_deref()));
        assert!(manifest_set_fingerprint("lab", &files)
            .unwrap_err()
            .contains("0003.json"));
    }

    #[test]
    fn guarded_mirror_rows_distinguish_oversize_invalid_and_complete() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(MIRROR_SCHEMA).unwrap();
        conn.execute_batch(
            "INSERT INTO session_v2(id) VALUES ('s');
             INSERT INTO session_message(id,session_id,seq,data) VALUES
             ('small','s',1,'{}'),('invalid','s',2,NULL),('ok','s',4,'{}');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id,session_id,seq,data)
             VALUES('large','s',3,zeroblob(?1))",
            [crate::recall::port::sqlite_v2::MAX_ROW_BYTES as i64 + 1],
        )
        .unwrap();
        let index = MirrorReader { conn };
        let mut gaps = CoverageGaps::default();
        let mut seen = Vec::new();
        index
            .visit_messages("s", &mut gaps, |row| {
                seen.push(row.id);
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, ["small", "ok"]);
        assert_eq!((gaps.invalid, gaps.oversize), (1, 1));
        assert!(index.session("s").is_err());
        index
            .conn
            .execute(
                "DELETE FROM session_message WHERE id IN ('invalid','large')",
                [],
            )
            .unwrap();
        assert_eq!(index.session("s").unwrap().rows.len(), 2);
    }

    #[test]
    fn missing_source_and_staging_failure_leave_no_usable_generation() {
        assert!(select_group_manifests(&[]).is_empty());
        let temp = tempfile::tempdir().unwrap();
        let rows = temp.path().join("archive-inventory/rows");
        std::fs::create_dir_all(&rows).unwrap();
        let db = rows.join("synthetic.building.17.1");
        let output = rows.join("unrelated.sqlite");
        let _sink = rusqlite::Connection::open(&output).unwrap();
        let failed = || -> Result<(), String> {
            let _guard = StagingGuard::create(&db)?;
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(MIRROR_SCHEMA).unwrap();
            assert!(StagingGuard::create(&db).is_err());
            Err("synthetic interruption".into())
        };
        assert!(failed().is_err());
        assert!(output.exists());
        assert!(!db.exists());
        assert_eq!(std::fs::read_dir(&rows).unwrap().count(), 1);
    }

    #[test]
    fn private_session_has_no_persistent_filename_or_shared_rows() {
        let db = private_session_connection().unwrap();
        assert_eq!(
            db.query_row("PRAGMA temp_store", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("PRAGMA database_list", [], |r| r.get::<_, String>(2))
                .unwrap(),
            ""
        );
        db.execute_batch("INSERT INTO session_v2(id,title) VALUES ('s','synthetic');")
            .unwrap();
        let second = private_session_connection().unwrap();
        assert!(!MirrorReader { conn: second }.contains_session("s").unwrap());
        assert!(MirrorReader { conn: db }.contains_session("s").unwrap());
    }
}
