//! Evaluation pause marker (stage 7 §C rework).
//!
//! The module sits next to `recall` rather than inside `src/recall` on purpose:
//! recall is under a reverse tripwire that bans write entry points (`fs::write`,
//! `File::create`, `OpenOptions`) in that tree, and this marker is the one
//! intentional write. It is still recall-side state (it lives under the recall
//! cache root) and does not depend on `Archive`.
//!
//! A long `eval-recall` run must not race the scheduled index refresh: any
//! rebuild under it changes `coverage.indexed_at`/`rows`, which the corpus
//! fingerprint correctly reports as `corpus_changed`. The marker is the
//! cooperative half of that contract:
//!
//! * `eval-recall` creates `<cache_root>/locks/eval-pause.lock` exclusively
//!   (`create_new`, same shape as the archive named locks) and removes it in
//!   the guard's `Drop`, so an error path cannot leave it behind;
//! * `agent-memory index` sees an unexpired marker and skips every indexable
//!   source (`skipped_eval_in_progress`, exit 0) — the next refresh cycle
//!   catches up;
//! * a marker older than six hours (or unparseable) is treated as residue:
//!   `index` ignores it and discloses `stale_eval_pause` but never deletes it,
//!   while `eval-recall` replaces it and discloses the fact in the report.
//!
//! There is deliberately no PID liveness probe: Windows PID reuse makes it
//! unreliable, and the six-hour ceiling is enough for an abandoned marker.
//! Only the cache root marker is written; nothing else about the run changes.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const EVAL_PAUSE_FILENAME: &str = "eval-pause.lock";
/// A marker older than this is residue, not a live evaluation.
pub const EVAL_PAUSE_MAX_AGE_MS: i64 = 6 * 60 * 60 * 1000;

/// Bounded wait for the operation lock: normal holders keep it for the
/// microseconds of one inspect/remove/create.
const OP_LOCK_BUDGET_MS: u64 = 1_000;
#[cfg(unix)]
const OP_LOCK_BACKOFF_MS: u64 = 10;
static MARKER_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// What the marker says right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseState {
    Absent,
    Active {
        pid: String,
        acquired_at_unix_ms: i64,
    },
    Stale {
        /// `expired` or `unparseable` (the report uses `stale_eval_pause`).
        reason: &'static str,
        acquired_at_unix_ms: Option<i64>,
    },
    /// The marker exists but could not be read (permissions, a sharing race,
    /// a directory at the marker path, ...). This is NEVER confirmed residue:
    /// deleting on the strength of a failed read could take out a live
    /// evaluation, so the state fails closed and blocks indexing.
    Unreadable {
        error: String,
    },
}

impl PauseState {
    pub fn is_active(&self) -> bool {
        matches!(self, PauseState::Active { .. })
    }

    /// Whether a rebuild must be skipped fail-closed. `Unreadable` is a
    /// blocker: a transient read error on the marker must never let `index`
    /// rebuild underneath a possibly-active evaluation.
    pub fn blocks_index(&self) -> bool {
        matches!(
            self,
            PauseState::Active { .. } | PauseState::Unreadable { .. }
        )
    }
}

/// Wall-clock milliseconds; only used for the marker's age.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub fn marker_path(cache_root: &Path) -> PathBuf {
    cache_root.join("locks").join(EVAL_PAUSE_FILENAME)
}

/// Read the marker without changing it.
///
/// A transient non-`NotFound` read error is retried briefly; one that persists
/// is [`PauseState::Unreadable`], never `Stale`: a failed read is not evidence
/// that the evaluation is gone.
pub fn inspect(cache_root: &Path, now_ms: i64) -> PauseState {
    let path = marker_path(cache_root);
    let mut last_error: Option<io::Error> = None;
    for attempt in 0..3u8 {
        match fs::read_to_string(&path) {
            Ok(text) => return parse_marker(&text, now_ms),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return PauseState::Absent,
            Err(error) => {
                last_error = Some(error);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
    PauseState::Unreadable {
        error: last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "the eval pause marker could not be read".to_string()),
    }
}

fn parse_marker(text: &str, now_ms: i64) -> PauseState {
    let mut pid = String::new();
    let mut acquired: Option<i64> = None;
    for token in text.split_whitespace() {
        if let Some(value) = token.strip_prefix("pid=") {
            pid = value.to_string();
        } else if let Some(value) = token.strip_prefix("acquired_at_unix_ms=") {
            acquired = value.parse::<i64>().ok();
        }
    }
    let Some(acquired_at_unix_ms) = acquired else {
        return PauseState::Stale {
            reason: "unparseable",
            acquired_at_unix_ms: None,
        };
    };
    // A clock that moved backwards must not turn a live marker into residue.
    let age = now_ms.saturating_sub(acquired_at_unix_ms);
    if age > EVAL_PAUSE_MAX_AGE_MS {
        return PauseState::Stale {
            reason: "expired",
            acquired_at_unix_ms: Some(acquired_at_unix_ms),
        };
    }
    PauseState::Active {
        pid,
        acquired_at_unix_ms,
    }
}

/// `Some(root)` when the configuration has a usable cache root, so callers can
/// distinguish "no cache to pause" from "marker absent".
pub fn configured_cache_root(config: &crate::recall::config::RecallConfig) -> Option<PathBuf> {
    crate::recall::fulltext::configured_cache_root(config).ok()
}

/// JSON disclosure for the `index` report.
pub fn report(cache_root: Option<&Path>, state: &PauseState) -> Value {
    let marker = cache_root
        .map(|root| marker_path(root).to_string_lossy().to_string())
        .unwrap_or_default();
    match state {
        PauseState::Absent => json!({ "status": "absent", "marker": marker }),
        PauseState::Active {
            pid,
            acquired_at_unix_ms,
        } => json!({
            "status": "active",
            "marker": marker,
            "reason": "eval_in_progress",
            "pid": pid,
            "acquired_at_unix_ms": acquired_at_unix_ms,
        }),
        PauseState::Stale {
            reason,
            acquired_at_unix_ms,
        } => json!({
            "status": "stale",
            "marker": marker,
            "reason": "stale_eval_pause",
            "detail": reason,
            "acquired_at_unix_ms": acquired_at_unix_ms,
        }),
        PauseState::Unreadable { error } => json!({
            "status": "unreadable",
            "marker": marker,
            "reason": "eval_pause_unreadable",
            "error": error,
        }),
    }
}

/// Add `PauseError::Contended` so a contended operation lock degrades the
/// acquire explicitly instead of guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseError {
    InProgress {
        pid: String,
        acquired_at_unix_ms: i64,
    },
    /// Another process holds the reclaim/replace critical section and did not
    /// release it within the bounded wait. The acquire fails loudly; the
    /// caller retries.
    Contended(String),
    Io(String),
}

/// Process-local exclusion table paired with the OS lock. Guarantees
/// non-reentrant mutual exclusion across threads (and even on the same thread
/// in tests) without relying on Win32 mutex re-entrancy semantics.
fn in_process_locks() -> &'static (Mutex<HashSet<String>>, Condvar) {
    static LOCKS: OnceLock<(Mutex<HashSet<String>>, Condvar)> = OnceLock::new();
    LOCKS.get_or_init(|| (Mutex::new(HashSet::new()), Condvar::new()))
}

#[derive(Debug)]
struct InProcessSlot {
    key: String,
}

impl Drop for InProcessSlot {
    fn drop(&mut self) {
        let (mutex, cvar) = in_process_locks();
        let mut held = mutex.lock().unwrap_or_else(|poison| poison.into_inner());
        held.remove(&self.key);
        cvar.notify_all();
    }
}

fn acquire_in_process_slot(key: &str, deadline: Instant) -> Result<InProcessSlot, PauseError> {
    let (mutex, cvar) = in_process_locks();
    let mut held = mutex.lock().unwrap_or_else(|poison| poison.into_inner());
    loop {
        if !held.contains(key) {
            held.insert(key.to_string());
            return Ok(InProcessSlot {
                key: key.to_string(),
            });
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(PauseError::Contended(format!(
                "another caller holds eval-pause op lock {key} (waited {OP_LOCK_BUDGET_MS} ms)"
            )));
        }
        let (guard, _) = cvar
            .wait_timeout(held, deadline.saturating_duration_since(now))
            .unwrap_or_else(|poison| poison.into_inner());
        held = guard;
    }
}

/// Cross-process operation lock serializing the marker's whole lifecycle
/// (create, inspect, reclaim, replace, and release) without leaving any extra
/// file inside `cache_root` (preserving `eval-recall`'s zero-residue read-only
/// contract):
///
/// * Windows: kernel named mutex `Local\<key>` (`CreateMutexW` +
///   `WaitForSingleObject` + `ReleaseMutex` + `CloseHandle`, strictly
///   `kernel32.dll`, zero GUI DLL imports, INV-B3). If a holder dies, the
///   kernel grants `WAIT_ABANDONED` to the next waiter with zero stale files.
/// * Unix: `flock(LOCK_EX | LOCK_NB)` on a persistent lock file in
///   `std::env::temp_dir()` (outside `cache_root`, never unlinked).
///
/// Field drop order is load-bearing: `_os` releases the OS lock first, then
/// `_in_process` wakes any local waiter. `!Send` guarantees Win32
/// `ReleaseMutex` always runs on the acquiring thread.
#[derive(Debug)]
struct OpLockGuard {
    _os: os_op_lock::OsOpLock,
    _in_process: InProcessSlot,
    _not_send: PhantomData<*mut ()>,
}

#[cfg(windows)]
mod os_op_lock {
    use super::{PauseError, OP_LOCK_BUDGET_MS};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::time::Instant;

    type Handle = isize;

    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_ABANDONED: u32 = 0x0000_0080;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            security_attributes: *mut c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> Handle;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn ReleaseMutex(handle: Handle) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    #[derive(Debug)]
    pub(super) struct OsOpLock {
        handle: Handle,
    }

    impl Drop for OsOpLock {
        fn drop(&mut self) {
            // SAFETY: `self.handle` is a valid mutex handle owned by this
            // guard and acquired on this thread (`OpLockGuard` is `!Send`).
            unsafe {
                ReleaseMutex(self.handle);
                CloseHandle(self.handle);
            }
        }
    }

    pub(super) fn acquire(key: &str, deadline: Instant) -> Result<OsOpLock, PauseError> {
        let name = format!("Local\\{key}");
        let wide: Vec<u16> = std::ffi::OsStr::new(&name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, wide.as_ptr()) };
        if handle == 0 {
            let error = std::io::Error::last_os_error();
            return Err(PauseError::Io(format!(
                "cannot create eval-pause mutex {name}: {error}"
            )));
        }
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u32::MAX as u128) as u32;
        // SAFETY: `handle` is a live kernel mutex handle.
        let status = unsafe { WaitForSingleObject(handle, remaining_ms) };
        match status {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(OsOpLock { handle }),
            WAIT_TIMEOUT => {
                // SAFETY: `handle` was never acquired; closing it leaks nothing.
                unsafe {
                    CloseHandle(handle);
                }
                Err(PauseError::Contended(format!(
                    "another process holds {name} (waited {OP_LOCK_BUDGET_MS} ms)"
                )))
            }
            _ => {
                let error = std::io::Error::last_os_error();
                // SAFETY: `handle` is valid and unacquired.
                unsafe {
                    CloseHandle(handle);
                }
                Err(PauseError::Io(format!(
                    "cannot lock eval-pause mutex {name}: {error}"
                )))
            }
        }
    }
}

#[cfg(unix)]
mod os_op_lock {
    use super::{PauseError, OP_LOCK_BACKOFF_MS, OP_LOCK_BUDGET_MS};
    use std::fs::{File, OpenOptions};
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant};

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    #[derive(Debug)]
    pub(super) struct OsOpLock {
        file: File,
    }

    impl Drop for OsOpLock {
        fn drop(&mut self) {
            // SAFETY: `fd` is owned by `self.file`.
            unsafe {
                flock(self.file.as_raw_fd(), LOCK_UN);
            }
        }
    }

    fn is_contention(error: &std::io::Error) -> bool {
        matches!(error.raw_os_error(), Some(4) | Some(11) | Some(35))
    }

    pub(super) fn acquire(key: &str, deadline: Instant) -> Result<OsOpLock, PauseError> {
        let path = std::env::temp_dir().join(format!("{key}.op"));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&path)
            .map_err(|error| PauseError::Io(format!("cannot open {}: {error}", path.display())))?;
        loop {
            // SAFETY: `fd` is owned by `file`.
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                return Ok(OsOpLock { file });
            }
            let error = std::io::Error::last_os_error();
            if is_contention(&error) {
                if Instant::now() >= deadline {
                    return Err(PauseError::Contended(format!(
                        "another process holds {} (waited {OP_LOCK_BUDGET_MS} ms)",
                        path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(OP_LOCK_BACKOFF_MS));
            } else {
                return Err(PauseError::Io(format!(
                    "cannot lock {}: {error}",
                    path.display()
                )));
            }
        }
    }
}

/// Stable cross-process lock key derived from the canonical `locks/` directory
/// so aliases (junctions, relative spellings, differing Windows case) map to
/// the exact same kernel lock.
fn op_lock_key(locks_dir: &Path) -> String {
    let resolved = fs::canonicalize(locks_dir).unwrap_or_else(|_| locks_dir.to_path_buf());
    #[cfg(windows)]
    let normalized = resolved.to_string_lossy().to_ascii_lowercase();
    #[cfg(not(windows))]
    let normalized = resolved.to_string_lossy().into_owned();
    let digest = crate::recall::hash::sha256_hex(normalized.as_bytes());
    format!("am-eval-pause-{}", &digest[..32])
}

fn acquire_op_lock_by_key(key: &str) -> Result<OpLockGuard, PauseError> {
    let deadline = Instant::now() + Duration::from_millis(OP_LOCK_BUDGET_MS);
    let in_process = acquire_in_process_slot(key, deadline)?;
    let os = os_op_lock::acquire(key, deadline)?;
    Ok(OpLockGuard {
        _os: os,
        _in_process: in_process,
        _not_send: PhantomData,
    })
}

/// The live marker; deleting it is the only cleanup and happens exactly once.
#[derive(Debug)]
pub struct EvalPauseGuard {
    path: PathBuf,
    locks_dir: PathBuf,
    lock_key: String,
    /// Exact bytes this guard wrote; the marker is removed only while it still
    /// holds them, so a guard never deletes a marker another eval wrote after
    /// replacing this one as stale.
    content: String,
}

impl EvalPauseGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for EvalPauseGuard {
    fn drop(&mut self) {
        // Release under the same OS lock that serialized creation and reclaim.
        // A contended drop must touch NOTHING: reading or unlinking the marker
        // outside the critical section could delete a replacement another eval
        // wrote in the meantime. Contention means another process is inside its
        // inspect/reclaim window and will handle the marker itself; the content
        // check below stays the belt-and-suspenders safety net *inside* the
        // lock.
        let Ok(_op_lock) = acquire_op_lock_by_key(&self.lock_key) else {
            return;
        };
        if fs::read_to_string(&self.path)
            .map(|current| current == self.content)
            .unwrap_or(false)
        {
            let _ = fs::remove_file(&self.path);
        }
        // Only succeeds when the directory is empty (i.e. we created it for
        // this marker); an existing shared `locks/` stays untouched.
        let _ = fs::remove_dir(&self.locks_dir);
    }
}

#[derive(Debug)]
pub struct AcquiredPause {
    pub guard: Option<EvalPauseGuard>,
    /// A stale marker was replaced; the report discloses `stale_eval_pause`.
    pub stale_replaced: bool,
}

/// The reclaim decision's inspect: unlike [`inspect`], a marker that cannot
/// be READ (permissions, a sharing race, an IO error) is an error, never a
/// stale verdict. Only a successfully read marker whose content proves it
/// expired or unparseable is confirmed residue; a failed read must surface,
/// because deleting a marker on the strength of a failed read could take out
/// a live evaluation.
fn inspect_or_error(cache_root: &Path, now_ms: i64) -> Result<PauseState, PauseError> {
    let path = marker_path(cache_root);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(PauseState::Absent),
        Err(error) => {
            return Err(PauseError::Io(format!(
                "cannot read {}: {error}",
                path.display()
            )));
        }
    };
    Ok(parse_marker(&text, now_ms))
}

/// Create the marker. No cache root (or a missing one) means there is no live
/// index to pause, so the run proceeds without a marker.
pub fn acquire(cache_root: Option<&Path>, now_ms: i64) -> Result<AcquiredPause, PauseError> {
    let Some(cache_root) = cache_root else {
        return Ok(AcquiredPause {
            guard: None,
            stale_replaced: false,
        });
    };
    if !cache_root.is_dir() {
        return Ok(AcquiredPause {
            guard: None,
            stale_replaced: false,
        });
    }
    let locks_dir = cache_root.join("locks");
    fs::create_dir_all(&locks_dir).map_err(|error| {
        PauseError::Io(format!(
            "cannot create the eval pause directory {}: {error}",
            locks_dir.display()
        ))
    })?;
    let path = locks_dir.join(EVAL_PAUSE_FILENAME);
    let lock_key = op_lock_key(&locks_dir);
    // The marker's WHOLE lifecycle — first create, inspect, stale reclaim and
    // replace — is serialized by ONE OS lock (`CreateMutexW` on Windows,
    // `flock` outside `cache_root` on Unix). Its release (the guard's drop)
    // takes the same lock, so no two processes can ever race the marker state
    // and zero auxiliary files are left inside `cache_root`.
    let _op_lock = acquire_op_lock_by_key(&lock_key)?;
    let mut stale_replaced = false;
    let content = match create_marker(&path, now_ms) {
        Ok(content) => content,
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            return Err(PauseError::Io(format!(
                "cannot create {}: {error}",
                path.display()
            )));
        }
        Err(_) => {
            // Someone else's marker exists. The authoritative decision
            // happens under the lock: an ACTIVE marker refuses; a marker that
            // was successfully READ as expired or unparseable is confirmed
            // residue and safely replaced.
            match inspect_or_error(cache_root, now_ms)? {
                PauseState::Active {
                    pid,
                    acquired_at_unix_ms,
                } => {
                    return Err(PauseError::InProgress {
                        pid,
                        acquired_at_unix_ms,
                    })
                }
                PauseState::Stale { .. } => {
                    fs::remove_file(&path).map_err(|error| {
                        PauseError::Io(format!(
                            "cannot replace the expired marker {}: {error}",
                            path.display()
                        ))
                    })?;
                    stale_replaced = true;
                }
                PauseState::Absent => {}
                // `inspect_or_error` surfaces unreadable markers as `Err`, so
                // this arm is unreachable; keep it fail-closed regardless.
                PauseState::Unreadable { error } => return Err(PauseError::Io(error)),
            }
            match create_marker(&path, now_ms) {
                Ok(content) => content,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(PauseError::InProgress {
                        pid: "unknown".to_string(),
                        acquired_at_unix_ms: 0,
                    })
                }
                Err(error) => {
                    return Err(PauseError::Io(format!(
                        "cannot replace {}: {error}",
                        path.display()
                    )))
                }
            }
        }
    };
    // The critical section ends before the guard is handed out: the marker
    // itself keeps the pause visible; the op lock only serializes its
    // creation, reclaim and release.
    drop(_op_lock);
    Ok(AcquiredPause {
        guard: Some(EvalPauseGuard {
            path,
            locks_dir,
            lock_key,
            content,
        }),
        stale_replaced,
    })
}

fn create_marker(path: &Path, now_ms: i64) -> io::Result<String> {
    let content = format!(
        "pid={} acquired_at_unix_ms={}\n",
        std::process::id(),
        now_ms
    );
    // Stage fully synced bytes into a sibling temp file and publish via
    // `hard_link` so a lockless `inspect()` reader never observes a 0-byte
    // half-written marker, while keeping exact `AlreadyExists` semantics.
    let seq = MARKER_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{EVAL_PAUSE_FILENAME}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path
        .parent()
        .map(|parent| parent.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));
    let mut tmp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    if let Err(error) = tmp
        .write_all(content.as_bytes())
        .and_then(|()| tmp.sync_all())
    {
        drop(tmp);
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    drop(tmp);
    match fs::hard_link(&tmp_path, path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(content)
        }
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            // `hard_link` is unsupported here, but this function only runs
            // while the caller holds the op lock. Publish atomically with
            // `rename`: it never exposes a 0-byte half-written marker. An
            // existing entry keeps exact `AlreadyExists` semantics; any other
            // probe error propagates.
            let published = match fs::symlink_metadata(path) {
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the eval pause marker already exists",
                )),
                Err(meta_error) if meta_error.kind() == io::ErrorKind::NotFound => {
                    fs::rename(&tmp_path, path)
                }
                Err(meta_error) => Err(meta_error),
            };
            let _ = fs::remove_file(&tmp_path);
            published.map(|()| content)
        }
        Err(error) => {
            let _ = fs::remove_file(&tmp_path);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    #[test]
    fn an_absent_marker_is_not_active() {
        let directory = temp_root();
        assert_eq!(inspect(directory.path(), 1_000), PauseState::Absent);
    }

    #[test]
    fn an_unexpired_marker_is_active_and_an_old_one_is_stale() {
        let directory = temp_root();
        fs::create_dir_all(directory.path().join("locks")).expect("locks");
        let path = marker_path(directory.path());
        fs::write(&path, "pid=42 acquired_at_unix_ms=1000").expect("marker");
        assert_eq!(
            inspect(directory.path(), 1_000 + EVAL_PAUSE_MAX_AGE_MS),
            PauseState::Active {
                pid: "42".to_string(),
                acquired_at_unix_ms: 1_000
            }
        );
        assert_eq!(
            inspect(directory.path(), 1_000 + EVAL_PAUSE_MAX_AGE_MS + 1),
            PauseState::Stale {
                reason: "expired",
                acquired_at_unix_ms: Some(1_000)
            }
        );
        fs::write(&path, "not a marker").expect("marker");
        assert_eq!(
            inspect(directory.path(), 1_000),
            PauseState::Stale {
                reason: "unparseable",
                acquired_at_unix_ms: None
            }
        );
    }

    #[test]
    fn an_unreadable_marker_is_not_confirmed_stale_and_blocks_indexing() {
        let directory = temp_root();
        // A directory at the marker path makes every read fail with a
        // non-`NotFound` error: the state must be `Unreadable`, not `Stale`.
        fs::create_dir_all(marker_path(directory.path())).expect("marker as directory");
        let state = inspect(directory.path(), 1_000);
        assert!(
            matches!(state, PauseState::Unreadable { .. }),
            "an unreadable marker must not read as stale: {state:?}"
        );
        assert!(!state.is_active());
        assert!(state.blocks_index(), "index must skip fail-closed");
        let report = report(Some(directory.path()), &state);
        assert_eq!(report["status"], "unreadable");
        assert_eq!(report["reason"], "eval_pause_unreadable");
        assert!(report["error"].is_string());
    }

    /// A guard whose `Drop` loses the op lock to another caller must not read
    /// or unlink the marker outside the critical section: the other holder owns
    /// the marker state until it releases the lock.
    #[test]
    fn a_guard_drop_never_touches_the_marker_without_the_lock() {
        let directory = temp_root();
        let acquired = acquire(Some(directory.path()), 1_000).expect("acquire");
        let guard = acquired.guard.expect("guard");
        let path = guard.path().to_path_buf();
        let key = op_lock_key(&directory.path().join("locks"));
        let held = acquire_op_lock_by_key(&key).expect("hold op lock");
        drop(guard);
        assert!(
            path.is_file(),
            "a lockless drop must leave the marker untouched"
        );
        drop(held);
        // The marker still belongs to nobody now; acquire can replace it.
        let again = acquire(Some(directory.path()), 1_000).expect_err("live marker");
        assert!(matches!(again, PauseError::InProgress { .. }), "{again:?}");
    }

    #[test]
    fn acquire_refuses_a_live_marker_and_replaces_a_stale_one() {
        let directory = temp_root();
        fs::create_dir_all(directory.path().join("locks")).expect("locks");
        let path = marker_path(directory.path());
        fs::write(&path, "pid=1 acquired_at_unix_ms=1000").expect("marker");
        let refusal = acquire(Some(directory.path()), 2_000).expect_err("live marker");
        assert_eq!(
            refusal,
            PauseError::InProgress {
                pid: "1".to_string(),
                acquired_at_unix_ms: 1_000
            }
        );
        assert!(path.is_file(), "a refused acquire never deletes the marker");

        let stale = acquire(Some(directory.path()), 1_000 + EVAL_PAUSE_MAX_AGE_MS + 1)
            .expect("stale marker is replaced");
        assert!(stale.stale_replaced);
        assert!(path.is_file());
        let text = fs::read_to_string(&path).expect("marker");
        assert!(text.contains(&format!("pid={}", std::process::id())));
        drop(stale.guard);
        assert!(!path.exists(), "the guard removes the marker");
        // No auxiliary op-lock file is created inside `cache_root`, so once
        // the marker is removed the empty `locks/` directory disappears too.
        let locks_dir = directory.path().join("locks");
        assert!(
            !locks_dir.exists(),
            "empty locks dir is removed cleanly with zero residue files"
        );
    }

    #[test]
    fn no_cache_root_means_no_marker() {
        let acquired = acquire(None, 1_000).expect("no cache root is fine");
        assert!(acquired.guard.is_none());
        assert!(!acquired.stale_replaced);
        let missing = temp_root();
        let acquired = acquire(Some(&missing.path().join("absent")), 1_000).expect("missing");
        assert!(acquired.guard.is_none());
    }

    /// An unusable marker path (here: the marker name is a directory) is
    /// surfaced as an `Io` error, never silently swallowed into an empty
    /// "acquired" pause.
    #[test]
    fn an_unwritable_marker_path_is_an_io_error() {
        let directory = temp_root();
        fs::create_dir_all(directory.path().join("locks").join(EVAL_PAUSE_FILENAME))
            .expect("marker as directory");
        let error = acquire(Some(directory.path()), 1_000).expect_err("unwritable marker path");
        assert!(
            matches!(error, PauseError::Io(_)),
            "a write failure must surface: {error:?}"
        );
    }

    /// A marker stamped in the future (a clock that moved backwards on the
    /// other writer) reads as live at decision time: acquire refuses with
    /// the other writer's pid and never deletes or overwrites the marker.
    #[test]
    fn a_future_timestamped_marker_is_live_and_never_deleted() {
        let directory = temp_root();
        fs::create_dir_all(directory.path().join("locks")).expect("locks");
        let path = marker_path(directory.path());
        fs::write(&path, "pid=2 acquired_at_unix_ms=9999999999").expect("live marker");
        let now_ms = 1_000 + EVAL_PAUSE_MAX_AGE_MS + 1;
        match acquire(Some(directory.path()), now_ms) {
            Err(PauseError::InProgress { pid, .. }) => {
                assert_eq!(pid, "2", "the live marker's pid is reported");
            }
            other => panic!("a live marker must win the race, got {other:?}"),
        }
        assert!(path.is_file(), "the live marker survives");
        assert_eq!(
            fs::read_to_string(&path).expect("marker"),
            "pid=2 acquired_at_unix_ms=9999999999",
            "the live marker was not overwritten"
        );
    }

    #[test]
    fn a_guard_leaves_a_marker_it_did_not_write() {
        let directory = temp_root();
        let acquired = acquire(Some(directory.path()), 1_000).expect("acquire");
        let guard = acquired.guard.expect("guard");
        let path = guard.path().to_path_buf();
        // Another eval replaced this marker as stale; it now owns the file.
        fs::write(
            &path,
            "pid=999999 acquired_at_unix_ms=2000
",
        )
        .expect("rewrite");
        drop(guard);
        assert!(path.exists(), "a foreign marker must survive the old guard");
    }

    /// The reclaim critical section is exclusive: while the OS lock is held, a
    /// second acquire fails loudly (`Contended`) within a bounded wait instead
    /// of racing the inspect/reclaim/recreate sequence; after release the next
    /// acquire proceeds immediately, and zero residue files are left inside
    /// `cache_root`.
    #[test]
    fn the_reclaim_critical_section_serializes_across_processes() {
        let directory = temp_root();
        let locks = directory.path().join("locks");
        fs::create_dir_all(&locks).expect("locks");
        let key = op_lock_key(&locks);

        // Hold the OS op lock while another caller tries to reclaim a stale
        // marker. Must surface as bounded `Contended`.
        let held = acquire_op_lock_by_key(&key).expect("first holder");
        let path = marker_path(directory.path());
        let stale_now = 1_000 + EVAL_PAUSE_MAX_AGE_MS + 1;
        fs::write(&path, "pid=1 acquired_at_unix_ms=1000").expect("stale marker");
        let started = std::time::Instant::now();
        let blocked = acquire(Some(directory.path()), stale_now).expect_err("contended");
        assert!(
            matches!(blocked, PauseError::Contended(_)),
            "a held op lock must surface as contended, got {blocked:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the contention wait stays bounded, took {:?}",
            started.elapsed()
        );
        drop(held);

        // After release, acquire succeeds immediately and replaces the stale
        // marker; dropping the guard leaves zero files in `cache_root`.
        let acquired = acquire(Some(directory.path()), stale_now).expect("acquire after release");
        assert!(acquired.guard.is_some());
        assert!(acquired.stale_replaced);
        drop(acquired.guard);
        assert!(
            !locks.exists(),
            "zero residue files remain inside cache_root after release"
        );

        // Verify the underlying OS kernel lock itself (bypassing the in-process
        // slot) enforces cross-thread/cross-process exclusion with bounded wait.
        let os_key = format!("{key}-os-direct");
        let os_held = os_op_lock::acquire(
            &os_key,
            Instant::now() + Duration::from_millis(OP_LOCK_BUDGET_MS),
        )
        .expect("os lock held on main thread");
        let contender_key = os_key.clone();
        let contender = std::thread::spawn(move || {
            os_op_lock::acquire(&contender_key, Instant::now() + Duration::from_millis(120))
        })
        .join()
        .expect("contender thread");
        assert!(
            matches!(contender, Err(PauseError::Contended(_))),
            "underlying OS lock must reject concurrent waiter: {contender:?}"
        );
        drop(os_held);
        let after = os_op_lock::acquire(
            &os_key,
            Instant::now() + Duration::from_millis(OP_LOCK_BUDGET_MS),
        );
        assert!(after.is_ok(), "OS lock acquirable immediately after drop");
    }

    /// Eight concurrent acquirers race on one expired marker. The OS file
    /// lock serializes the whole inspect → reclaim → replace window, so
    /// exactly one replaces it; every other contestant is refused against the
    /// live REPLACEMENT — none of them ever deletes it (the old create-and-
    /// timestamp design let the second reclaimer delete the first's
    /// replacement).
    #[test]
    fn concurrent_acquires_replace_once_and_never_delete_the_winning_replacement() {
        let directory = temp_root();
        fs::create_dir_all(directory.path().join("locks")).expect("locks");
        let path = marker_path(directory.path());
        let stale_now = 1_000 + EVAL_PAUSE_MAX_AGE_MS + 1;
        fs::write(&path, "pid=1 acquired_at_unix_ms=1000").expect("stale marker");

        let threads = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let root = directory.path().to_path_buf();
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                let root = root.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    acquire(Some(&root), stale_now)
                })
            })
            .collect();
        let mut kept: Vec<AcquiredPause> = Vec::new();
        let mut replaced = 0;
        let mut refused = 0;
        for handle in handles {
            match handle.join().expect("thread") {
                Ok(acquired) => {
                    assert!(
                        acquired.stale_replaced && acquired.guard.is_some(),
                        "a success on a stale marker is always a replacement"
                    );
                    replaced += 1;
                    // The guard stays alive so the winner's marker stays live
                    // for the remaining contestants to be refused against.
                    kept.push(acquired);
                }
                Err(PauseError::InProgress { .. }) => refused += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(
            replaced, 1,
            "exactly one acquirer replaces the stale marker"
        );
        assert_eq!(
            replaced + refused,
            threads,
            "every refused acquirer saw a live marker, never a deleted replacement"
        );
        // The final marker on disk is the winner's, intact.
        let text = fs::read_to_string(&path).expect("the winner's marker is on disk");
        assert!(
            text.contains(&format!("acquired_at_unix_ms={stale_now}")),
            "the live marker was replaced once, with the winner's stamp: {text}"
        );
        // And the release is clean: the last guard removes the marker.
        drop(kept);
        assert!(!path.exists(), "the winner's guard removes its marker");
    }
}
