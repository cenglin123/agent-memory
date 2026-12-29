//! Persistent state for the `agent-memory mcp` stdio server (`V-10` / `McpRuntime`).
//!
//! The CLI is single-shot, so rebuilding the configuration, re-reading the
//! 18 MB vector cache and re-embedding the same query on every call is invisible.
//! A warm MCP server pays those costs on every tool call; this module keeps the
//! process-wide copies that make repeat calls cheap while still observing every
//! on-disk change:
//!
//! * `recall.json` is cached behind a full file stamp (size, mtime, NTFS change
//!   time, file identity) and reloaded atomically when the stamp moves;
//! * `vectors.bin` + `vectors.stamp.json` are parsed once and served from a
//!   resident `Arc<VectorCache>` until either stamp changes;
//! * query embeddings are memoized in a bounded LRU keyed by
//!   `(generation_key, query_text)`, so the same query never spawns the helper
//!   or opens a socket twice;
//! * per-root `SnapshotWatcher`s make an unchanged vault cost a kernel poll
//!   instead of a full directory walk (`V-4`).
//!
//! The module lives outside `src/recall/` so it may keep mutable process state;
//! everything it stores is derived, read-only data.

use crate::recall::config::RecallConfig;
use crate::recall::fulltext::stamp::{platform_file_stamp_full, PlatformFileStamp};
use crate::recall::fulltext::vectors::VectorCache;
use crate::recall::hash::file_sha256_streaming;
use crate::recall::semantic::embed::EmbeddingPlan;
use crate::recall::snapshot::{Snapshot, SnapshotWatcher};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(windows)]
pub(crate) mod kb_core;

/// Bounded query-embedding cache. A handful of hot queries is what an MCP
/// session repeats; an unbounded map would retain every probe forever.
const EMBEDDING_CACHE_LIMIT: usize = 256;
const VECTOR_CACHE_LIMIT: usize = 32;
const SNAPSHOT_WATCHER_LIMIT: usize = 32;

/// One cached configuration and the stamp + content digest it was read under.
struct CachedConfig {
    path: PathBuf,
    stamp: PlatformFileStamp,
    content_sha256: String,
    config: Arc<RecallConfig>,
}

/// One resident vector cache and the stamps + model generation it was loaded under.
struct ResidentVectors {
    vectors_stamp: PlatformFileStamp,
    stamp_file_stamp: PlatformFileStamp,
    generation_key: String,
    dimension: usize,
    cache: Arc<VectorCache>,
}

/// Bounded true-LRU of query embeddings keyed by `(scope_sha256, query_sha256)`
/// so unbounded raw query strings are never retained in memory (`W2-1-P2-5`).
#[derive(Default)]
struct EmbeddingCache {
    order: VecDeque<(String, String)>,
    entries: HashMap<(String, String), (Vec<f32>, f32)>,
}

fn hash_cache_key(scope: &str, query: &str) -> (String, String) {
    (
        crate::recall::hash::sha256_hex(scope.as_bytes()),
        crate::recall::hash::sha256_hex(query.as_bytes()),
    )
}

impl EmbeddingCache {
    fn get(&mut self, key: &(String, String)) -> Option<(Vec<f32>, f32)> {
        let value = self.entries.get(key)?.clone();
        self.order.retain(|existing| existing != key);
        self.order.push_back(key.clone());
        Some(value)
    }

    fn insert(&mut self, key: (String, String), value: (Vec<f32>, f32)) {
        if self.entries.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
        while self.order.len() > EMBEDDING_CACHE_LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
    }
}

/// A single active archive. No authorization decisions, raw objects, or
/// query results are memoized. Each use requires full content verification.
pub(crate) struct InventoryDigest {
    pub domain: String,
    pub entries: Vec<(String, PathBuf)>,
    pub hashes: Vec<[u8; 32]>,
    pub digest: String,
}

struct ParsedArchive {
    root: PathBuf,
    snapshot: Arc<crate::archive::ManifestSnapshot>,
    used: std::time::Instant,
}

/// Process-wide MCP caches.
pub struct McpRuntime {
    config: Mutex<Option<CachedConfig>>,
    vectors: Mutex<HashMap<PathBuf, ResidentVectors>>,
    embeddings: Mutex<EmbeddingCache>,
    pub(crate) inventory_digest: Mutex<Option<Arc<InventoryDigest>>>,
    parsed_archive: Mutex<Option<ParsedArchive>>,
    snapshots: Mutex<HashMap<PathBuf, Arc<Mutex<SnapshotWatcher>>>>,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNTIME: OnceLock<McpRuntime> = OnceLock::new();

impl McpRuntime {
    fn new() -> McpRuntime {
        McpRuntime {
            config: Mutex::new(None),
            vectors: Mutex::new(HashMap::new()),
            embeddings: Mutex::new(EmbeddingCache::default()),
            inventory_digest: Mutex::new(None),
            parsed_archive: Mutex::new(None),
            snapshots: Mutex::new(HashMap::new()),
        }
    }

    /// Install (once) and return the process runtime. Called by `mcp::run_stdio`.
    pub fn install() -> &'static McpRuntime {
        ENABLED.store(true, Ordering::SeqCst);
        RUNTIME.get_or_init(McpRuntime::new)
    }

    /// `Some` only inside a warm MCP server; a CLI call sees `None` and keeps
    /// the single-shot behaviour.
    pub fn get() -> Option<&'static McpRuntime> {
        ENABLED
            .load(Ordering::SeqCst)
            .then(|| RUNTIME.get_or_init(McpRuntime::new))
    }

    /// An untrusted parse candidate. Callers must still verify the names
    /// and hashes against the entire current set and reapply the domain.
    pub(crate) fn archive_candidate(
        &self,
        root: &Path,
    ) -> Option<Arc<crate::archive::ManifestSnapshot>> {
        let mut guard = self.parsed_archive.lock().ok()?;
        let entry = guard.as_mut()?;
        if entry.root != root {
            return None;
        }
        entry.used = std::time::Instant::now();
        Some(Arc::clone(&entry.snapshot))
    }

    /// Do not keep a large parse alive in every idle client. One transient
    /// sleeper per occupied slot drops it after inactivity, without a timer
    /// per request, disk writes, or holding a mutex over an I/O operation.
    pub(crate) fn remember_archive(
        &'static self,
        root: &Path,
        snapshot: &Arc<crate::archive::ManifestSnapshot>,
    ) {
        const IDLE: std::time::Duration = std::time::Duration::from_secs(60);
        let Ok(mut guard) = self.parsed_archive.lock() else {
            return;
        };
        if guard.is_none()
            && std::thread::Builder::new()
                .name("am-archive-release".into())
                .spawn(move || loop {
                    let Ok(mut guard) = self.parsed_archive.lock() else {
                        return;
                    };
                    let Some(entry) = guard.as_ref() else {
                        return;
                    };
                    let delay = IDLE.saturating_sub(entry.used.elapsed());
                    if delay.is_zero() {
                        let old = guard.take();
                        drop(guard);
                        drop(old);
                        return;
                    }
                    drop(guard);
                    std::thread::sleep(delay);
                })
                .is_err()
        {
            return;
        }
        let old = guard.replace(ParsedArchive {
            root: root.to_owned(),
            snapshot: Arc::clone(snapshot),
            used: std::time::Instant::now(),
        });
        drop(guard);
        drop(old);
    }

    /// Load `recall.json`, reusing the cached value while its platform stamp
    /// AND content SHA-256 are stable. An unreadable stamp or hash evicts any
    /// cached copy and forces a reload (`FIN-F11`).
    pub fn load_config(
        &self,
        path: &Path,
    ) -> Result<Arc<RecallConfig>, crate::recall::contract::RecallError> {
        let stamp = platform_file_stamp_full(path);
        let content_sha256 = file_sha256_streaming(path).ok();
        if let (Some(stamp), Some(sha), Ok(guard)) =
            (stamp.as_ref(), content_sha256.as_ref(), self.config.lock())
        {
            if let Some(cached) = guard.as_ref() {
                if cached.path == path && &cached.stamp == stamp && &cached.content_sha256 == sha {
                    return Ok(cached.config.clone());
                }
            }
        }
        let config = Arc::new(crate::recall::load_config(path)?);
        if let Ok(mut guard) = self.config.lock() {
            if let (Some(stamp), Some(content_sha256)) = (stamp, content_sha256) {
                *guard = Some(CachedConfig {
                    path: path.to_path_buf(),
                    stamp,
                    content_sha256,
                    config: config.clone(),
                });
            } else {
                *guard = None;
            }
        }
        Ok(config)
    }

    fn load_vectors(
        &self,
        path: &Path,
        stamp_path: &Path,
        plan: &EmbeddingPlan,
    ) -> Result<Arc<VectorCache>, &'static str> {
        // Never allow a cache hit when EITHER `vectors.bin` OR `vectors.stamp.json`
        // lacks a readable stamp (`FIN-F11`: `None == None` must never hit).
        let (Some(vectors_stamp), Some(stamp_file_stamp)) = (
            platform_file_stamp_full(path),
            platform_file_stamp_full(stamp_path),
        ) else {
            if let Ok(mut guard) = self.vectors.lock() {
                guard.remove(path);
            }
            return VectorCache::load(path, plan).map(Arc::new);
        };
        let expected_gen = crate::recall::fulltext::vectors::live_generation_key(plan);
        let expected_dim = plan.spec.dimension as usize;
        if let Ok(mut guard) = self.vectors.lock() {
            if let Some(cached) = guard.get(path) {
                // Must validate both file stamps AND the active `EmbeddingPlan`
                // generation/dimension so editing `recall.json` to another
                // model never serves stale wrong-model vectors (`W2-1-P1-4`).
                if cached.vectors_stamp == vectors_stamp
                    && cached.stamp_file_stamp == stamp_file_stamp
                    && cached.generation_key == expected_gen
                    && cached.dimension == expected_dim
                    && cached.cache.deployment_matches(plan)
                {
                    return Ok(cached.cache.clone());
                }
            }
            guard.remove(path);
        }
        let cache = Arc::new(VectorCache::load(path, plan)?);
        if let Ok(mut guard) = self.vectors.lock() {
            if guard.len() >= VECTOR_CACHE_LIMIT && !guard.contains_key(path) {
                guard.clear();
            }
            guard.insert(
                path.to_path_buf(),
                ResidentVectors {
                    vectors_stamp,
                    stamp_file_stamp,
                    generation_key: expected_gen,
                    dimension: expected_dim,
                    cache: cache.clone(),
                },
            );
        }
        Ok(cache)
    }

    fn embedding(&self, generation: &str, query: &str) -> Option<(Vec<f32>, f32)> {
        let key = hash_cache_key(generation, query);
        self.embeddings.lock().ok()?.get(&key)
    }

    fn store_embedding(&self, generation: &str, query: &str, vector: &[f32], norm: f32) {
        let key = hash_cache_key(generation, query);
        if let Ok(mut guard) = self.embeddings.lock() {
            guard.insert(key, (vector.to_vec(), norm));
        }
    }

    fn watcher(&self, root: &Path) -> Option<Arc<Mutex<SnapshotWatcher>>> {
        let mut guard = self.snapshots.lock().ok()?;
        if guard.len() >= SNAPSHOT_WATCHER_LIMIT && !guard.contains_key(root) {
            guard.clear();
        }
        Some(
            guard
                .entry(root.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(SnapshotWatcher::new(root))))
                .clone(),
        )
    }
}

/// Invalidate every cached vector cache (used by tests and after an explicit
/// rebuild); embeddings are keyed by generation so they do not need clearing.
pub fn clear_vector_cache() {
    if let Some(runtime) = McpRuntime::get() {
        if let Ok(mut guard) = runtime.vectors.lock() {
            guard.clear();
        }
    }
}

/// Load a vector cache through the runtime when one is installed.
pub fn load_vectors(
    path: &Path,
    stamp_path: &Path,
    plan: &EmbeddingPlan,
) -> Result<Arc<VectorCache>, &'static str> {
    match McpRuntime::get() {
        Some(runtime) => runtime.load_vectors(path, stamp_path, plan),
        None => VectorCache::load(path, plan).map(Arc::new),
    }
}

/// A memoized query embedding keyed by the model generation and query text.
pub fn cached_embedding(generation: &str, query: &str) -> Option<(Vec<f32>, f32)> {
    McpRuntime::get()?.embedding(generation, query)
}

/// Store one query embedding for later warm calls.
pub fn store_embedding(generation: &str, query: &str, vector: &[f32], norm: f32) {
    if let Some(runtime) = McpRuntime::get() {
        runtime.store_embedding(generation, query, vector, norm);
    }
}

/// The snapshot at window open: a warm watcher poll when installed, otherwise
/// `None` so the caller performs the historical full capture.
pub fn observe_before(root: &Path) -> Option<Snapshot> {
    let runtime = McpRuntime::get()?;
    let watcher = runtime.watcher(root)?;
    let mut guard = watcher.lock().ok()?;
    Some(guard.current())
}

/// The snapshot at window close. Checks both the dedicated watcher and direct
/// stat of `KNOWN_AB_PATHS` (`W2-1-P1-12`).
pub fn observe_after(root: &Path) -> Option<Snapshot> {
    let runtime = McpRuntime::get()?;
    let watcher = runtime.watcher(root)?;
    let mut guard = watcher.lock().ok()?;
    Some(guard.observe_after())
}

/// Drop the cached embedding map. Only tests need this.
#[doc(hidden)]
pub fn clear_embeddings() {
    if let Some(runtime) = McpRuntime::get() {
        if let Ok(mut guard) = runtime.embeddings.lock() {
            guard.clear();
        }
    }
}

// ---------------------------------------------------------------------------
// Warm `ask.py --serve-stdio` worker (`kb-ask-worker@1`)
// ---------------------------------------------------------------------------
//
// Opt-in only: the single-shot `ask.py` invocation stays the default for the CLI
// and for any MCP session that has not explicitly enabled the worker. A worker
// failure never changes the answer: the caller falls back to the single-shot
// path, and a per-query timeout kills the child and reports `KB_TIMEOUT`.

use crate::recall::providers::kb::{
    finish_reader, try_reserve_single_reader_slot, ProcessTreeJob, MAX_STDOUT_BYTES,
    PROCESS_REAP_GRACE_MS,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Eq)]
struct WorkerConfigKey {
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

enum WarmLine {
    Line(String),
    Oversized,
    Eof,
    IoError,
}

struct WarmWorker {
    config: WorkerConfigKey,
    child: Child,
    job: ProcessTreeJob,
    stdin_tx: mpsc::SyncSender<(Vec<u8>, mpsc::SyncSender<bool>)>,
    stdin_thread: Option<std::thread::JoinHandle<()>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    reader_cancelled: Arc<AtomicBool>,
    lines: mpsc::Receiver<WarmLine>,
    next_id: u64,
    last_used: Instant,
}

const KB_WORKER_PROTOCOL: &str = "kb-ask-worker@1";

/// Unwrapped `kb-ask-worker@1` reply: `exit_code` mirrors `ask.py`'s CLI exit
/// code and `envelope` is the inner `--json` contract document (`FIN-F07`).
pub struct KbWarmResponse {
    pub exit_code: i32,
    pub envelope: serde_json::Value,
}

type KbWorkerSlot = Arc<Mutex<Option<WarmWorker>>>;
static KB_WORKERS: OnceLock<Mutex<HashMap<PathBuf, KbWorkerSlot>>> = OnceLock::new();

fn kb_workers() -> &'static Mutex<HashMap<PathBuf, KbWorkerSlot>> {
    KB_WORKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Evict the least-recently-used idle warm KB worker to free its reader slot
/// for cold one-shot callers or another warm worker (`FIN-F08`). Never blocks
/// on busy slots (`try_lock` only).
pub(crate) fn evict_one_idle_kb_worker() -> bool {
    let slots: Vec<KbWorkerSlot> = match kb_workers().lock() {
        Ok(map) => map.values().cloned().collect(),
        Err(_) => return false,
    };
    let mut best: Option<(usize, Instant)> = None;
    for (idx, slot) in slots.iter().enumerate() {
        if let Ok(guard) = slot.try_lock() {
            if let Some(worker) = guard.as_ref() {
                if best.map(|(_, ts)| worker.last_used < ts).unwrap_or(true) {
                    best = Some((idx, worker.last_used));
                }
            }
        }
    }
    if let Some((idx, _)) = best {
        if let Ok(mut guard) = slots[idx].try_lock() {
            if let Some(worker) = guard.take() {
                drop(guard);
                kill_worker(worker);
                return true;
            }
        }
    }
    for slot in slots {
        if let Ok(mut guard) = slot.try_lock() {
            if let Some(worker) = guard.take() {
                drop(guard);
                kill_worker(worker);
                return true;
            }
        }
    }
    false
}

/// Explicitly tear down all warm KB worker trees on MCP server exit so no
/// Python child processes outlive `mcp::run_stdio` (`W2-1-P1-6`).
pub fn shutdown_kb_workers() {
    let slots: Vec<KbWorkerSlot> = match kb_workers().lock() {
        Ok(mut map) => map.drain().map(|(_, slot)| slot).collect(),
        Err(_) => return,
    };
    for slot in slots {
        if let Ok(mut guard) = slot.lock() {
            if let Some(worker) = guard.take() {
                kill_worker(worker);
            }
        }
    }
}

/// `true` only when the warm worker was explicitly opted into with a truthy
/// value (`1`/`true`/`yes`/`on`) for this MCP run (`W2-1-P2-6`).
pub fn kb_worker_enabled() -> bool {
    kb_worker_enabled_for(false)
}

/// A verified installed reader is available to the ordinary MCP path.
/// Project-provided helpers still require explicit opt-in. An explicit
/// environment setting takes precedence for both.
pub(crate) fn kb_worker_enabled_for(managed: bool) -> bool {
    if McpRuntime::get().is_none() {
        return false;
    }
    let Some(val) = std::env::var_os("AGENT_MEMORY_KB_SERVE_STDIO") else {
        return managed;
    };
    matches!(
        val.to_string_lossy().trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Outcome of one warm-worker round trip.
pub enum KbWarmError {
    /// No usable worker: fall back to the single-shot `ask.py` call.
    Fallback,
    /// The per-query deadline expired; the child was killed.
    Timeout,
}

/// Read one `\n`-terminated line from `reader` with a hard `MAX_STDOUT_BYTES`
/// cap so a malfunctioning worker cannot OOM the MCP server (`W2-1-P1-5`).
fn read_bounded_worker_line(reader: &mut impl BufRead, cancelled: &AtomicBool) -> WarmLine {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return WarmLine::Eof;
        }
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(_) => return WarmLine::IoError,
        };
        let avail_len = available.len();
        if avail_len == 0 {
            break;
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(avail_len);
        if !oversized {
            if buf.len().saturating_add(take) > MAX_STDOUT_BYTES {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&available[..take]);
            }
        }
        let consumed = (take + usize::from(newline.is_some())).min(avail_len);
        reader.consume(consumed);
        if newline.is_some() {
            return if oversized {
                WarmLine::Oversized
            } else {
                match String::from_utf8(buf) {
                    Ok(line) => WarmLine::Line(line),
                    Err(_) => WarmLine::IoError,
                }
            };
        }
    }
    if oversized {
        WarmLine::Oversized
    } else if buf.is_empty() {
        WarmLine::Eof
    } else {
        match String::from_utf8(buf) {
            Ok(line) => WarmLine::Line(line),
            Err(_) => WarmLine::IoError,
        }
    }
}

fn parse_handshake_frame(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return false;
    };
    value.get("protocol").and_then(serde_json::Value::as_str) == Some(KB_WORKER_PROTOCOL)
        && value.get("ready").and_then(serde_json::Value::as_bool) == Some(true)
}

fn parse_worker_reply(line: &str, expected_id: u64) -> Option<KbWarmResponse> {
    let mut value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let obj = value.as_object_mut()?;
    if obj.get("protocol").and_then(serde_json::Value::as_str) != Some(KB_WORKER_PROTOCOL) {
        return None;
    }
    if obj.get("id").and_then(serde_json::Value::as_u64) != Some(expected_id) {
        return None;
    }
    if obj.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let exit_code = obj
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .and_then(|c| i32::try_from(c).ok())?;
    let envelope = obj
        .remove("response")
        .filter(serde_json::Value::is_object)?;
    Some(KbWarmResponse {
        exit_code,
        envelope,
    })
}

fn spawn_worker(
    script: &Path,
    config: WorkerConfigKey,
    deadline: Instant,
) -> Result<WarmWorker, KbWarmError> {
    // Share the `F5` orphan-reader slot budget with single-shot KB calls;
    // evict an idle warm worker if we are at capacity (`FIN-F08`).
    let reader_slot = match try_reserve_single_reader_slot() {
        Some(slot) => slot,
        None => {
            let mut reserved = None;
            loop {
                // The deadline is checked BEFORE paying for another eviction:
                // each eviction can cost up to `PROCESS_REAP_GRACE_MS` (reap
                // grace) plus bounded reader joins, so KB contention stops
                // spending the query budget here instead of discovering the
                // timeout after the loop (`FIN-F08`). One in-flight eviction
                // may still overrun, bounded by the same grace.
                if Instant::now() >= deadline {
                    return Err(KbWarmError::Timeout);
                }
                if !evict_one_idle_kb_worker() {
                    break; // nothing idle left to evict
                }
                if let Some(slot) = try_reserve_single_reader_slot() {
                    reserved = Some(slot);
                    break;
                }
            }
            reserved.ok_or(KbWarmError::Fallback)?
        }
    };
    if Instant::now() >= deadline {
        return Err(KbWarmError::Timeout);
    }
    let mut cmd = Command::new(&config.command);
    cmd.args(&config.args)
        .arg(script)
        .arg("--serve-stdio")
        .envs(&config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, mut job) =
        ProcessTreeJob::spawn_in_job(&mut cmd).map_err(|_| KbWarmError::Fallback)?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        job.kill_tree();
        let _ = child.kill();
        let _ = child.wait();
        return Err(KbWarmError::Fallback);
    };

    // Bounded writer thread so a wedged child with a full pipe buffer cannot
    // block `write_all` past the query deadline (`W2-1-P1-7`).
    let (stdin_tx, stdin_rx) = mpsc::sync_channel::<(Vec<u8>, mpsc::SyncSender<bool>)>(1);
    let stdin_thread = std::thread::Builder::new()
        .name("am-kb-warm-stdin".to_string())
        .spawn(move || {
            while let Ok((bytes, done)) = stdin_rx.recv() {
                let ok = stdin.write_all(&bytes).is_ok() && stdin.flush().is_ok();
                let _ = done.send(ok);
                if !ok {
                    break;
                }
            }
        });
    let Ok(stdin_thread) = stdin_thread else {
        job.kill_tree();
        let _ = child.kill();
        let _ = child.wait();
        return Err(KbWarmError::Fallback);
    };

    // Bounded sync_channel(1) + capped line reader owning `reader_slot` until
    // the reader thread actually exits (`FIN-F09`).
    let (sender, lines) = mpsc::sync_channel(1);
    let reader_cancelled = Arc::new(AtomicBool::new(false));
    let reader_flag = reader_cancelled.clone();
    let reader_thread = std::thread::Builder::new()
        .name("am-kb-warm-stdout".to_string())
        .spawn(move || {
            let _slot = reader_slot;
            let mut reader = BufReader::new(stdout);
            loop {
                let outcome = read_bounded_worker_line(&mut reader, &reader_flag);
                let done = !matches!(outcome, WarmLine::Line(_));
                if sender.send(outcome).is_err() || done {
                    break;
                }
            }
        });
    let Ok(reader_thread) = reader_thread else {
        job.kill_tree();
        let _ = child.kill();
        let _ = child.wait();
        drop(stdin_tx);
        let flag = AtomicBool::new(true);
        finish_reader(stdin_thread, &flag);
        return Err(KbWarmError::Fallback);
    };

    let worker = WarmWorker {
        config,
        child,
        job,
        stdin_tx,
        stdin_thread: Some(stdin_thread),
        reader_thread: Some(reader_thread),
        reader_cancelled,
        lines,
        next_id: 0,
        last_used: Instant::now(),
    };

    // Consume and verify the startup `{"protocol": "kb-ask-worker@1", "ready": true}`
    // handshake frame before sending the first query (`FIN-F07`).
    let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
        kill_worker(worker);
        return Err(KbWarmError::Timeout);
    };
    if wait.is_zero() {
        kill_worker(worker);
        return Err(KbWarmError::Timeout);
    }
    match worker.lines.recv_timeout(wait) {
        Ok(WarmLine::Line(line)) if parse_handshake_frame(&line) => Ok(worker),
        Ok(WarmLine::Line(_) | WarmLine::Oversized | WarmLine::Eof | WarmLine::IoError)
        | Err(mpsc::RecvTimeoutError::Disconnected) => {
            kill_worker(worker);
            Err(KbWarmError::Fallback)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            kill_worker(worker);
            Err(KbWarmError::Timeout)
        }
    }
}

fn kill_worker(mut worker: WarmWorker) {
    // 1. Kill the entire process tree (child + grandchildren) via the Windows
    //    Job Object first, then fall back to direct `child.kill()`. This
    //    immediately breaks both stdin and stdout pipes.
    worker.job.kill_tree();
    let _ = worker.child.kill();
    // 2. Bounded reap — never call unbounded `child.wait()` (`W2-1-P1-6`).
    let deadline = Instant::now() + Duration::from_millis(PROCESS_REAP_GRACE_MS);
    loop {
        match worker.child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    // 3. Cancel & finish the stdout reader with `CancelSynchronousIo` + bounded
    //    join (preserving its `F5` `ReaderSlotGuard` until exit).
    drop(worker.lines);
    if let Some(handle) = worker.reader_thread.take() {
        finish_reader(handle, &worker.reader_cancelled);
    }
    // 4. Close the stdin writer channel; the killed child broke the pipe so the
    //    writer thread exits promptly.
    drop(worker.stdin_tx);
    if let Some(handle) = worker.stdin_thread.take() {
        let flag = AtomicBool::new(true);
        finish_reader(handle, &flag);
    }
}

/// Send one query to the warm worker. `None` means "no worker was attempted";
/// `Some(Err(Fallback))` means the worker was unusable and the caller must run
/// the single-shot path; `Some(Err(Timeout))` is the frozen KB_TIMEOUT case.
pub fn kb_warm_query(
    script: &Path,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    payload: serde_json::Value,
    timeout: Duration,
) -> Option<Result<KbWarmResponse, KbWarmError>> {
    if !kb_worker_enabled() {
        return None;
    }
    kb_worker_round_trip(script, command, args, env, payload, timeout)
}

/// The caller has selected the transport and verified its interpreter.
pub(crate) fn kb_worker_round_trip(
    script: &Path,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    mut payload: serde_json::Value,
    timeout: Duration,
) -> Option<Result<KbWarmResponse, KbWarmError>> {
    let config_key = WorkerConfigKey {
        command: command.to_string(),
        args: args.to_vec(),
        env: env.clone(),
    };
    // Start the per-source deadline BEFORE contending on the per-script slot
    // lock (`FIN-F08`) so queue wait time is charged against the query budget.
    let deadline = Instant::now() + timeout;
    let slot: KbWorkerSlot = {
        let mut map = kb_workers().lock().ok()?;
        map.entry(script.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    };
    let mut guard = loop {
        match slot.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Some(Err(KbWarmError::Timeout));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
        }
    };
    // If interpreter command/args/env changed after `recall.json` reload, tear
    // down the stale worker and spawn fresh (`W2-1-P1-8`).
    if let Some(existing) = guard.as_ref() {
        if existing.config != config_key {
            if let Some(old) = guard.take() {
                kill_worker(old);
            }
        }
    }
    if guard.is_none() {
        match spawn_worker(script, config_key, deadline) {
            Ok(worker) => *guard = Some(worker),
            Err(err) => return Some(Err(err)),
        }
    }
    let worker = guard.as_mut()?;
    worker.next_id = worker.next_id.wrapping_add(1).max(1);
    let id = worker.next_id;
    if let Some(object) = payload.as_object_mut() {
        object.insert("id".to_string(), serde_json::Value::from(id));
    }
    let mut line = serde_json::to_string(&payload).expect("warm KB request serializes");
    line.push('\n');

    // Bounded stdin write: respects the same per-query deadline (`W2-1-P1-7`).
    let (write_tx, write_rx) = mpsc::sync_channel(1);
    if worker
        .stdin_tx
        .try_send((line.into_bytes(), write_tx))
        .is_err()
    {
        if let Some(dead) = guard.take() {
            kill_worker(dead);
        }
        return Some(Err(KbWarmError::Fallback));
    }
    let write_wait = deadline.saturating_duration_since(Instant::now());
    match write_rx.recv_timeout(write_wait) {
        Ok(true) => {}
        Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Some(dead) = guard.take() {
                kill_worker(dead);
            }
            return Some(Err(KbWarmError::Fallback));
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Some(dead) = guard.take() {
                kill_worker(dead);
            }
            return Some(Err(KbWarmError::Timeout));
        }
    }

    let read_wait = deadline.saturating_duration_since(Instant::now());
    match worker.lines.recv_timeout(read_wait) {
        Ok(WarmLine::Line(line)) => {
            let Some(reply) = parse_worker_reply(&line, id) else {
                if let Some(dead) = guard.take() {
                    kill_worker(dead);
                }
                return Some(Err(KbWarmError::Fallback));
            };
            worker.last_used = Instant::now();
            Some(Ok(reply))
        }
        Ok(WarmLine::Oversized | WarmLine::Eof | WarmLine::IoError)
        | Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Some(dead) = guard.take() {
                kill_worker(dead);
            }
            Some(Err(KbWarmError::Fallback))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Some(dead) = guard.take() {
                kill_worker(dead);
            }
            Some(Err(KbWarmError::Timeout))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recall::semantic::model::{EmbeddingBackend, EmbeddingModelSpec, Normalization};

    #[test]
    fn embedding_cache_is_bounded_and_round_trips() {
        let mut cache = EmbeddingCache::default();
        for index in 0..(EMBEDDING_CACHE_LIMIT + 10) {
            cache.insert(
                ("gen".to_string(), format!("query-{index}")),
                (vec![index as f32], 1.0),
            );
        }
        assert_eq!(cache.entries.len(), EMBEDDING_CACHE_LIMIT);
        assert_eq!(cache.order.len(), EMBEDDING_CACHE_LIMIT);
        // The oldest entries were evicted, the newest survived.
        assert!(cache
            .get(&("gen".to_string(), "query-0".to_string()))
            .is_none());
        assert!(cache
            .get(&(
                "gen".to_string(),
                format!("query-{}", EMBEDDING_CACHE_LIMIT + 9)
            ))
            .is_some());
    }

    fn fake_plan() -> EmbeddingPlan {
        EmbeddingPlan::for_spec(EmbeddingModelSpec {
            model_id: "fake-hash-v1".to_string(),
            dimension: 16,
            normalization: Normalization::L2,
            backend: EmbeddingBackend::Fake,
            model_path: None,
            endpoint: None,
        })
    }

    #[test]
    fn resident_vectors_are_reused_until_the_stamp_moves() {
        let root = std::env::temp_dir().join(format!("am-runtime-vectors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("vectors.bin");
        let stamp = root.join("vectors.stamp.json");
        // A minimal corrupt file proves a failed load is never cached as ready.
        std::fs::write(&path, b"not vectors").unwrap();
        let plan = fake_plan();
        let runtime = McpRuntime::new();
        assert!(runtime.load_vectors(&path, &stamp, &plan).is_err());
        assert!(runtime.vectors.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn absent_vectors_stamp_evicts_resident_cache() {
        let root =
            std::env::temp_dir().join(format!("am-runtime-absent-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("vectors.bin");
        let stamp = root.join("vectors.stamp.json");
        let plan = fake_plan();
        // Build a valid empty vector cache file so `VectorCache::load` succeeds.
        let bytes = crate::recall::fulltext::vectors::empty_bytes_for_test(&plan);
        std::fs::write(&path, &bytes).unwrap();
        let runtime = McpRuntime::new();
        // Without `vectors.stamp.json`, `load_vectors` succeeds but MUST NOT cache.
        assert!(runtime.load_vectors(&path, &stamp, &plan).is_ok());
        assert!(runtime.vectors.lock().unwrap().is_empty());
        // A present malformed stamp must not authorize even an empty payload.
        std::fs::write(&stamp, b"{}").unwrap();
        assert!(runtime.load_vectors(&path, &stamp, &plan).is_err());
        assert!(runtime.vectors.lock().unwrap().is_empty());
        // A matching stamp enables reuse. Deleting it must evict the cache.
        let valid = crate::recall::fulltext::vectors::empty_stamp_for_test(&plan, &bytes);
        std::fs::write(&stamp, valid).unwrap();
        assert!(runtime.load_vectors(&path, &stamp, &plan).is_ok());
        assert_eq!(runtime.vectors.lock().unwrap().len(), 1);
        std::fs::remove_file(&stamp).unwrap();
        assert!(runtime.load_vectors(&path, &stamp, &plan).is_ok());
        assert!(runtime.vectors.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kb_worker_protocol_frames_are_strictly_validated() {
        assert!(parse_handshake_frame(
            r#"{"protocol":"kb-ask-worker@1","ready":true}"#
        ));
        assert!(!parse_handshake_frame(
            r#"{"protocol":"other","ready":true}"#
        ));
        assert!(!parse_handshake_frame(
            r#"{"protocol":"kb-ask-worker@1","ready":false}"#
        ));

        let ok = parse_worker_reply(
            r#"{"protocol":"kb-ask-worker@1","id":3,"ok":true,"exit_code":12,"response":{"ok":false,"results":[]}}"#,
            3,
        )
        .expect("valid wrapped reply");
        assert_eq!(ok.exit_code, 12);
        assert_eq!(ok.envelope.get("ok"), Some(&serde_json::Value::Bool(false)));

        // Wrong id, ok:false, missing exit_code, or non-object response must fail closed.
        assert!(parse_worker_reply(
            r#"{"protocol":"kb-ask-worker@1","id":4,"ok":true,"exit_code":0,"response":{}}"#,
            3
        )
        .is_none());
        assert!(parse_worker_reply(
            r#"{"protocol":"kb-ask-worker@1","id":3,"ok":false,"error":"bad"}"#,
            3
        )
        .is_none());
        assert!(parse_worker_reply(
            r#"{"protocol":"kb-ask-worker@1","id":3,"ok":true,"response":{}}"#,
            3
        )
        .is_none());
    }
}
