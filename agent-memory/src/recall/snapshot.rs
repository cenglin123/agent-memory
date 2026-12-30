//! Observed-root snapshots for `side_effects[]` (§2.3).
//!
//! Only `stat`-level data is collected (`path + size + mtime`), never content.
//! A diff proves "something changed in this window"; it never claims who wrote
//! it. Known telemetry paths and source-body changes are contract violations.

use crate::recall::contract::{SideEffect, KNOWN_AB_PATHS};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Strict-snapshot ceilings: a copy above this is refused explicitly instead of
/// silently reading the original root.
pub const STRICT_SNAPSHOT_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub const STRICT_SNAPSHOT_MAX_ENTRIES: usize = 200_000;

static SNAPSHOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    entries: BTreeMap<String, (u64, u128)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub rel_path: String,
    pub kind: ChangeKind,
}

impl Snapshot {
    pub fn capture(root: &Path) -> Snapshot {
        let mut snapshot = Snapshot::default();
        collect(root, root, &mut snapshot.entries);
        snapshot
    }

    /// Whether one root-relative path was captured. Tests (and the window
    /// `diff`) read membership instead of the raw map.
    pub fn contains_key(&self, rel_path: &str) -> bool {
        self.entries.contains_key(rel_path)
    }

    /// All captured root-relative paths, in stable order.
    pub fn rel_paths(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }

    pub fn diff(&self, after: &Snapshot) -> Vec<Change> {
        let mut changes = Vec::new();
        for (path, meta) in &after.entries {
            match self.entries.get(path) {
                None => changes.push(Change {
                    rel_path: path.clone(),
                    kind: ChangeKind::Added,
                }),
                Some(previous) if previous != meta => {
                    // A zero-byte entry in the "before" snapshot is a file that
                    // was still being created (create+write is not atomic).
                    // It has no stable prior content, so it is reported as an
                    // addition, never as a mutation.
                    changes.push(Change {
                        rel_path: path.clone(),
                        kind: if previous.0 == 0 {
                            ChangeKind::Added
                        } else {
                            ChangeKind::Modified
                        },
                    });
                }
                Some(_) => {}
            }
        }
        for (path, meta) in &self.entries {
            // A zero-byte entry that vanished was never a stable carrier.
            if after.entries.contains_key(path) || meta.0 == 0 {
                continue;
            }
            changes.push(Change {
                rel_path: path.clone(),
                kind: ChangeKind::Removed,
            });
        }
        changes.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        changes
    }
}

/// `collect` never descends deeper than this. A cycle behind a reparse point
/// the OS still resolves must end in an explicit bound, not a stack overflow.
const MAX_COLLECT_DEPTH: usize = 64;

fn collect(root: &Path, current: &Path, entries: &mut BTreeMap<String, (u64, u128)>) {
    collect_at_depth(root, current, entries, 0);
}

fn collect_at_depth(
    root: &Path,
    current: &Path,
    entries: &mut BTreeMap<String, (u64, u128)>,
    depth: usize,
) {
    if depth > MAX_COLLECT_DEPTH {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(current) else {
        return;
    };
    for entry in read_dir.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        // `DirEntry::metadata` never traverses, so this is the link check:
        // symlinks and — on Windows — junctions/reparse points that
        // `file_type()` alone would let through (INV-R2).
        if crate::recall::port::reader::is_link_or_reparse(&metadata) {
            continue;
        }
        let path = entry.path();
        if metadata.is_dir() {
            collect_at_depth(root, &path, entries, depth + 1);
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        entries.insert(rel, (metadata.len(), mtime));
    }
}

/// Runtime artifacts that are allowed C-level window changes.
pub fn is_runtime_artifact(rel_path: &str) -> bool {
    let lowered = rel_path.to_ascii_lowercase();
    if lowered.ends_with("-wal") || lowered.ends_with("-shm") || lowered.ends_with("-journal") {
        return true;
    }
    lowered.split('/').any(|segment| segment == "__pycache__") || lowered.ends_with(".pyc")
}

pub fn is_known_ab_path(rel_path: &str) -> bool {
    KNOWN_AB_PATHS.contains(&rel_path)
}

/// Split a diff into reportable C-level entries and contract violations.
///
/// Attribution rule (§2.3): a change only proves "something changed in this
/// window". Runtime artifacts (`-wal`/`-shm`/`-journal`, `__pycache__`) are
/// expected. A brand-new path of unknown provenance is reported as a C-level
/// window change (`note = window_only`) without claiming a violation. A change
/// to a path that already existed when the window opened, or to a known A/B
/// telemetry path, is a contract violation: this tool only ever reads.
pub fn classify_changes(changes: &[Change]) -> (Vec<SideEffect>, Vec<String>) {
    let mut side_effects = Vec::new();
    let mut violations = Vec::new();
    for change in changes {
        side_effects.push(SideEffect::window_change(change.rel_path.clone()));
        if is_runtime_artifact(&change.rel_path) {
            continue;
        }
        if is_known_ab_path(&change.rel_path) {
            violations.push(change.rel_path.clone());
            continue;
        }
        match change.kind {
            // Unknown new file: provenance cannot be attributed to this tool.
            ChangeKind::Added => {}
            // A pre-existing source carrier changed or vanished while we held
            // a read-only handle.
            ChangeKind::Modified | ChangeKind::Removed => {
                violations.push(change.rel_path.clone());
            }
        }
    }
    (side_effects, violations)
}

#[derive(Debug, Default, Clone)]
pub struct Window {
    pub root: Option<PathBuf>,
    pub before: Snapshot,
}

impl Window {
    pub fn open(root: &Path) -> Self {
        // With an MCP runtime installed the before-snapshot comes from a
        // `ReadDirectoryChangesW` watcher (`V-4`); a CLIs single-shot call falls
        // back to the full capture.
        let before =
            crate::mcp_runtime::observe_before(root).unwrap_or_else(|| Snapshot::capture(root));
        Window {
            root: Some(root.to_path_buf()),
            before,
        }
    }

    /// Close the window and report C-level changes plus violations.
    pub fn close(&self) -> (Vec<SideEffect>, Vec<String>) {
        let Some(root) = &self.root else {
            return (Vec::new(), Vec::new());
        };
        let after =
            crate::mcp_runtime::observe_after(root).unwrap_or_else(|| Snapshot::capture(root));
        let changes = self.before.diff(&after);
        classify_changes(&changes)
    }
}

// ---------------------------------------------------------------------------
// Warm directory watcher (`V-4`)
// ---------------------------------------------------------------------------
//
// A warm MCP query must not walk a 5,000-file vault to learn that nothing
// changed. The watcher tracks the same `(path, size, mtime)` snapshot and asks
// the kernel whether *any* change happened since it was captured:
//
// * no event and a healthy watcher -> return the cached snapshot (no walk);
// * a change event -> re-capture the whole tree (so `KNOWN_AB_PATHS` detection
//   and `INV-R2` are never bypassed);
// * overflow / I/O error / unsupported volume -> fail closed to a full capture
//   and keep doing so until a watcher can be re-armed.
//
// Only kernel32 is used on Windows (`CreateFileW`, `ReadDirectoryChangesW`,
// `GetOverlappedResult`, `WaitForSingleObject`, `CreateEventW`, `CloseHandle`).

/// Dedicated-thread directory watcher (`V-4`).
///
/// On Windows, overlapped `ReadDirectoryChangesW` IRPs are bound to the issuing
/// thread and get cancelled with `ERROR_OPERATION_ABORTED` if issued on an
/// ephemeral `std::thread::scope` worker thread. Owning one long-lived watcher
/// thread per watched root eliminates thread-exit cancellation, guarantees the
/// watcher is always armed BEFORE `Snapshot::capture`, and keeps `observe_after`
/// authoritative against `KNOWN_AB_PATHS` (`W2-1-P1-12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirIdentity {
    #[cfg(windows)]
    Windows {
        volume_serial: u32,
        file_index_high: u32,
        file_index_low: u32,
    },
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
    #[cfg(not(any(windows, unix)))]
    Present,
}

#[cfg(windows)]
fn live_dir_identity(root: &Path) -> Option<DirIdentity> {
    use std::os::windows::ffi::OsStrExt;
    type Handle = isize;
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time_low: u32,
        creation_time_high: u32,
        last_access_time_low: u32,
        last_access_time_high: u32,
        last_write_time_low: u32,
        last_write_time_high: u32,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[allow(clashing_extern_declarations)]
    extern "system" {
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut core::ffi::c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn GetFileInformationByHandle(
            file: Handle,
            information: *mut ByHandleFileInformation,
        ) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }
    const SHARE_READ_WRITE_DELETE: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const INVALID_HANDLE_VALUE: Handle = -1;

    let wide: Vec<u16> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            SHARE_READ_WRITE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return None;
    }
    let mut info = ByHandleFileInformation::default();
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return None;
    }
    if info.volume_serial_number == 0 && info.file_index_high == 0 && info.file_index_low == 0 {
        return None;
    }
    Some(DirIdentity::Windows {
        volume_serial: info.volume_serial_number,
        file_index_high: info.file_index_high,
        file_index_low: info.file_index_low,
    })
}

#[cfg(unix)]
fn live_dir_identity(root: &Path) -> Option<DirIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(root).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some(DirIdentity::Unix {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

#[cfg(not(any(windows, unix)))]
fn live_dir_identity(root: &Path) -> Option<DirIdentity> {
    std::fs::metadata(root)
        .ok()
        .filter(|meta| meta.is_dir())
        .map(|_| DirIdentity::Present)
}

/// A request-local veto, never a substitute for content validation. Arm
/// and drain the existing overlapped watcher on the same calling thread.
/// Callers that cannot arm it must use an independent content check.
#[cfg(windows)]
pub(crate) struct ChangeVeto {
    handle: WatcherHandle,
    identity: DirIdentity,
}

#[cfg(windows)]
impl ChangeVeto {
    pub(crate) fn begin(path: &Path) -> Option<Self> {
        let handle = WatcherHandle::open(path);
        if !handle.armed() {
            return None;
        }
        let identity = handle.watched_identity()?;
        Some(Self { handle, identity })
    }

    pub(crate) fn clear(mut self, path: &Path) -> bool {
        live_dir_identity(path) == Some(self.identity) && self.handle.poll() == Ok(false)
    }
}

pub struct SnapshotWatcher {
    root: PathBuf,
    root_identity: Option<DirIdentity>,
    snapshot: Option<Snapshot>,
    worker: Option<WatcherWorker>,
}

enum WatcherCmd {
    /// Poll pending change notifications. Returns `Ok(changed)` or `Err(())`
    /// on overflow/error (caller must fail closed and re-arm).
    Poll(std::sync::mpsc::SyncSender<Result<bool, ()>>),
    /// Re-open and arm a fresh directory watcher BEFORE the caller captures,
    /// returning the identity of the watcher's OWN opened directory handle (`FIN-F10`).
    Rearm(std::sync::mpsc::SyncSender<Option<DirIdentity>>),
    /// Shut down the background thread cleanly (cancels overlapped I/O first).
    Stop,
}

struct WatcherWorker {
    tx: std::sync::mpsc::SyncSender<WatcherCmd>,
    join: Option<std::thread::JoinHandle<()>>,
    armed: bool,
    watched_identity: Option<DirIdentity>,
}

impl WatcherWorker {
    fn spawn(root: &Path) -> WatcherWorker {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WatcherCmd>(4);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Option<DirIdentity>>(1);
        let owned_root = root.to_path_buf();
        let join = std::thread::Builder::new()
            .name("am-snapshot-watcher".to_string())
            .spawn(move || {
                let mut handle = WatcherHandle::open(&owned_root);
                let _ = ready_tx.send(handle.watched_identity());
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WatcherCmd::Poll(reply) => {
                            let res = if handle.armed() {
                                handle.poll()
                            } else {
                                Err(())
                            };
                            let _ = reply.send(res);
                        }
                        WatcherCmd::Rearm(reply) => {
                            handle = WatcherHandle::open(&owned_root);
                            let _ = reply.send(handle.watched_identity());
                        }
                        WatcherCmd::Stop => break,
                    }
                }
                drop(handle);
            })
            .ok();
        let watched_identity = ready_rx.recv().ok().flatten();
        let armed = watched_identity.is_some();
        WatcherWorker {
            tx,
            join,
            armed,
            watched_identity,
        }
    }

    fn watched_identity(&self) -> Option<DirIdentity> {
        self.watched_identity
    }

    fn poll(&mut self) -> Result<bool, ()> {
        if !self.armed {
            return Err(());
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self.tx.send(WatcherCmd::Poll(reply_tx)).is_err() {
            self.armed = false;
            self.watched_identity = None;
            return Err(());
        }
        match reply_rx.recv() {
            Ok(Ok(changed)) => Ok(changed),
            Ok(Err(())) | Err(_) => {
                self.armed = false;
                self.watched_identity = None;
                Err(())
            }
        }
    }

    fn rearm(&mut self) -> bool {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self.tx.send(WatcherCmd::Rearm(reply_tx)).is_err() {
            self.armed = false;
            self.watched_identity = None;
            return false;
        }
        self.watched_identity = reply_rx.recv().ok().flatten();
        self.armed = self.watched_identity.is_some();
        self.armed
    }
}

impl Drop for WatcherWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WatcherCmd::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Stat the small fixed `KNOWN_AB_PATHS` list directly (<0.05 ms) and compare
/// against the cached snapshot so `observe_after` can never miss a contract
/// violation due to asynchronous kernel event delivery (`W2-1-P1-12`).
fn known_ab_paths_changed(root: &Path, cached: &Snapshot) -> bool {
    for rel in KNOWN_AB_PATHS {
        let full = root.join(rel);
        let live_meta = std::fs::symlink_metadata(&full)
            .ok()
            .filter(|meta| !meta.file_type().is_symlink() && meta.is_file())
            .map(|meta| {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (meta.len(), mtime)
            });
        let cached_meta = cached.entries.get(rel).copied();
        if live_meta != cached_meta {
            return true;
        }
    }
    false
}

impl SnapshotWatcher {
    pub fn new(root: &Path) -> SnapshotWatcher {
        SnapshotWatcher {
            root: root.to_path_buf(),
            root_identity: None,
            snapshot: None,
            worker: Some(WatcherWorker::spawn(root)),
        }
    }

    /// Snapshot at window open or idle poll. Reuses the cached snapshot while
    /// the dedicated watcher is healthy, the root directory identity still
    /// matches, and no change was reported; always arms a watcher BEFORE
    /// capturing so no event can slip through a capture-before-open window
    /// (`W2-1-P1-12`, `FIN-F10`).
    pub fn current(&mut self) -> Snapshot {
        self.observe(false)
    }

    /// Snapshot at window close: checks root directory identity, the dedicated
    /// watcher, AND direct stat of `KNOWN_AB_PATHS` so post-window contract
    /// violations are never missed (`W2-1-P1-12`, `FIN-F10`).
    pub fn observe_after(&mut self) -> Snapshot {
        self.observe(true)
    }

    fn capture_with_identity(&mut self) -> Snapshot {
        let watched_id = self
            .worker
            .as_ref()
            .and_then(WatcherWorker::watched_identity);
        let before_id = live_dir_identity(&self.root);
        let fresh = Snapshot::capture(&self.root);
        let after_id = live_dir_identity(&self.root);
        // Only authorize cached reuse when the watcher's OWN opened directory
        // handle matches the live directory before AND after capture (`FIN-F10`).
        if watched_id.is_some() && watched_id == before_id && before_id == after_id {
            self.root_identity = watched_id;
            self.snapshot = Some(fresh.clone());
        } else {
            self.root_identity = None;
            self.snapshot = None;
        }
        fresh
    }

    fn observe(&mut self, check_known_paths: bool) -> Snapshot {
        let live_id = live_dir_identity(&self.root);
        let identity_matches = live_id.is_some() && self.root_identity == live_id;
        if !identity_matches {
            // Root directory was replaced, recreated, or disappeared: drop the
            // cached snapshot and re-open the watcher on the new directory
            // BEFORE capturing (`FIN-F10`).
            self.snapshot = None;
            self.root_identity = None;
            if let Some(worker) = self.worker.as_mut() {
                worker.rearm();
            }
            return self.capture_with_identity();
        }
        if let Some(snapshot) = &self.snapshot {
            let worker_ok = self
                .worker
                .as_mut()
                .map(WatcherWorker::poll)
                .unwrap_or(Err(()));
            match worker_ok {
                Ok(false) => {
                    if !check_known_paths || !known_ab_paths_changed(&self.root, snapshot) {
                        return snapshot.clone();
                    }
                    // Known path changed before event surfaced: fall through to
                    // authoritative full capture.
                }
                Ok(true) => {
                    // Watcher already re-armed for subsequent events; capture
                    // the updated tree now.
                    return self.capture_with_identity();
                }
                Err(()) => {
                    // Fail closed: re-arm FIRST, THEN capture the whole tree so
                    // writes during capture are guaranteed to be observed.
                    if let Some(worker) = self.worker.as_mut() {
                        worker.rearm();
                    }
                    return self.capture_with_identity();
                }
            }
        }
        // First capture (or known-path fallback): ensure watcher is armed
        // BEFORE capturing the tree.
        if let Some(worker) = self.worker.as_mut() {
            if !worker.armed {
                worker.rearm();
            }
        }
        self.capture_with_identity()
    }
}

#[cfg(windows)]
struct WatcherHandle {
    directory: isize,
    event: isize,
    overlapped: Box<Overlapped>,
    buffer: Box<[u8]>,
    armed: bool,
    pending: bool,
}

#[cfg(windows)]
#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: isize,
}

#[cfg(windows)]
impl WatcherHandle {
    fn open(root: &Path) -> WatcherHandle {
        use std::os::windows::ffi::OsStrExt;
        type Handle = isize;
        extern "system" {
            fn CreateFileW(
                file_name: *const u16,
                desired_access: u32,
                share_mode: u32,
                security_attributes: *mut core::ffi::c_void,
                creation_disposition: u32,
                flags_and_attributes: u32,
                template_file: Handle,
            ) -> Handle;
            fn CreateEventW(
                attributes: *mut core::ffi::c_void,
                manual_reset: i32,
                initial_state: i32,
                name: *const u16,
            ) -> Handle;
            fn CloseHandle(object: Handle) -> i32;
        }
        const FILE_LIST_DIRECTORY: u32 = 0x0001;
        const SHARE_READ_WRITE_DELETE: u32 = 0x0007;
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        const INVALID_HANDLE_VALUE: Handle = -1;

        let wide: Vec<u16> = root
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
        let directory = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                SHARE_READ_WRITE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                0,
            )
        };
        if directory == INVALID_HANDLE_VALUE || directory == 0 {
            return WatcherHandle::disabled();
        }
        // SAFETY: unnamed manual-reset event; no attributes.
        let event = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if event == 0 {
            // SAFETY: the directory handle was opened above.
            unsafe {
                CloseHandle(directory);
            }
            return WatcherHandle::disabled();
        }
        let mut handle = WatcherHandle {
            directory,
            event,
            overlapped: Box::new(Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                event: 0,
            }),
            buffer: vec![0u8; 64 * 1024].into_boxed_slice(),
            armed: true,
            pending: false,
        };
        handle.arm();
        handle
    }

    fn disabled() -> WatcherHandle {
        WatcherHandle {
            directory: -1,
            event: 0,
            overlapped: Box::new(Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                event: 0,
            }),
            buffer: Vec::new().into_boxed_slice(),
            armed: false,
            pending: false,
        }
    }

    fn watched_identity(&self) -> Option<DirIdentity> {
        if !self.armed || self.directory == -1 || self.directory == 0 {
            return None;
        }
        #[cfg(windows)]
        {
            #[repr(C)]
            #[derive(Default)]
            struct FileTime {
                low: u32,
                high: u32,
            }
            #[repr(C)]
            #[derive(Default)]
            struct ByHandleFileInformation {
                file_attributes: u32,
                creation_time: FileTime,
                last_access_time: FileTime,
                last_write_time: FileTime,
                volume_serial_number: u32,
                file_size_high: u32,
                file_size_low: u32,
                number_of_links: u32,
                file_index_high: u32,
                file_index_low: u32,
            }
            #[link(name = "kernel32")]
            #[allow(clashing_extern_declarations)]
            extern "system" {
                fn GetFileInformationByHandle(
                    file: isize,
                    information: *mut ByHandleFileInformation,
                ) -> i32;
            }
            let mut info = ByHandleFileInformation::default();
            if unsafe { GetFileInformationByHandle(self.directory, &mut info) } == 0 {
                return None;
            }
            Some(DirIdentity::Windows {
                volume_serial: info.volume_serial_number,
                file_index_high: info.file_index_high,
                file_index_low: info.file_index_low,
            })
        }
    }

    fn armed(&self) -> bool {
        self.armed && self.directory != -1 && self.event != 0
    }

    fn arm(&mut self) {
        type Handle = isize;
        extern "system" {
            fn ResetEvent(event: Handle) -> i32;
            fn ReadDirectoryChangesW(
                directory: Handle,
                buffer: *mut core::ffi::c_void,
                buffer_length: u32,
                watch_subtree: i32,
                filter: u32,
                bytes_returned: *mut u32,
                overlapped: *mut Overlapped,
                completion: *mut core::ffi::c_void,
            ) -> i32;
        }
        const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
        const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
        const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
        const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
        const FILE_NOTIFY_CHANGE_CREATION: u32 = 0x0000_0040;
        // SAFETY: event/handle/overlapped/buffer all belong to this struct and
        // stay at a stable address (boxed) for the lifetime of the request.
        // Zero all OVERLAPPED fields before every new overlapped issue (Win32
        // contract, `W2-1-P2-8`).
        unsafe {
            ResetEvent(self.event);
            self.overlapped.internal = 0;
            self.overlapped.internal_high = 0;
            self.overlapped.offset = 0;
            self.overlapped.offset_high = 0;
            self.overlapped.event = self.event;
            let ok = ReadDirectoryChangesW(
                self.directory,
                self.buffer.as_mut_ptr() as *mut core::ffi::c_void,
                self.buffer.len() as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_CREATION,
                std::ptr::null_mut(),
                &mut *self.overlapped,
                std::ptr::null_mut(),
            );
            if ok == 0 {
                let error = std::io::Error::last_os_error();
                const ERROR_IO_PENDING: i32 = 997;
                if error.raw_os_error() == Some(ERROR_IO_PENDING) {
                    self.pending = true;
                } else {
                    self.armed = false;
                    self.pending = false;
                }
            } else {
                self.pending = true;
            }
        }
    }

    /// `Ok(true)` = a change happened, `Ok(false)` = no change, `Err` = the
    /// watcher overflowed or failed and the caller must fail closed.
    fn poll(&mut self) -> Result<bool, ()> {
        type Handle = isize;
        extern "system" {
            fn WaitForSingleObject(object: Handle, milliseconds: u32) -> u32;
            fn GetOverlappedResult(
                file: Handle,
                overlapped: *mut Overlapped,
                bytes_transferred: *mut u32,
                wait: i32,
            ) -> i32;
        }
        const WAIT_OBJECT_0: u32 = 0;
        const WAIT_TIMEOUT: u32 = 258;
        if !self.pending {
            self.armed = false;
            return Err(());
        }
        // SAFETY: event handle is live; the overlapped ownership is ours.
        let wait = unsafe { WaitForSingleObject(self.event, 0) };
        if wait == WAIT_TIMEOUT {
            return Ok(false);
        }
        if wait != WAIT_OBJECT_0 {
            self.armed = false;
            return Err(());
        }
        let mut transferred = 0u32;
        // SAFETY: the overlapped and directory handles are live.
        let ok = unsafe {
            GetOverlappedResult(self.directory, &mut *self.overlapped, &mut transferred, 1)
        };
        self.pending = false;
        if ok == 0 || transferred == 0 {
            // `ERROR_NOTIFY_ENUM_DIR` (buffer overflow) and any I/O failure are
            // fail-closed: the caller re-captures the whole tree.
            self.armed = false;
            return Err(());
        }
        // Re-arm for subsequent calls only after the completed event succeeded.
        self.arm();
        Ok(true)
    }
}

#[cfg(windows)]
impl Drop for WatcherHandle {
    fn drop(&mut self) {
        type Handle = isize;
        extern "system" {
            fn CancelIoEx(file: Handle, overlapped: *mut Overlapped) -> i32;
            fn GetOverlappedResult(
                file: Handle,
                overlapped: *mut Overlapped,
                bytes_transferred: *mut u32,
                wait: i32,
            ) -> i32;
            fn CloseHandle(object: Handle) -> i32;
        }
        // SAFETY: Cancel any pending overlapped I/O and wait synchronously for
        // kernel completion via `GetOverlappedResult(..., TRUE)` BEFORE freeing
        // `self.overlapped` / `self.buffer` or closing handles.
        unsafe {
            if self.directory != -1 {
                if self.pending {
                    // Cancel any pending overlapped I/O and ALWAYS wait for
                    // kernel completion via `GetOverlappedResult(..., TRUE)`
                    // before dropping `self.overlapped` / `self.buffer` (even
                    // if `CancelIoEx` returns `ERROR_NOT_FOUND`, the IRP may
                    // still be completing concurrently).
                    let _ = CancelIoEx(self.directory, &mut *self.overlapped);
                    let mut transferred = 0u32;
                    let _ = GetOverlappedResult(
                        self.directory,
                        &mut *self.overlapped,
                        &mut transferred,
                        1,
                    );
                    self.pending = false;
                }
                CloseHandle(self.directory);
            }
            if self.event != 0 {
                CloseHandle(self.event);
            }
        }
    }
}

#[cfg(not(windows))]
struct WatcherHandle {
    armed: bool,
}

#[cfg(not(windows))]
impl WatcherHandle {
    fn open(_root: &Path) -> WatcherHandle {
        WatcherHandle { armed: false }
    }

    fn watched_identity(&self) -> Option<DirIdentity> {
        if !self.armed || self.directory == -1 || self.directory == 0 {
            return None;
        }
        #[cfg(windows)]
        {
            #[repr(C)]
            #[derive(Default)]
            struct FileTime {
                low: u32,
                high: u32,
            }
            #[repr(C)]
            #[derive(Default)]
            struct ByHandleFileInformation {
                file_attributes: u32,
                creation_time: FileTime,
                last_access_time: FileTime,
                last_write_time: FileTime,
                volume_serial_number: u32,
                file_size_high: u32,
                file_size_low: u32,
                number_of_links: u32,
                file_index_high: u32,
                file_index_low: u32,
            }
            #[link(name = "kernel32")]
            #[allow(clashing_extern_declarations)]
            extern "system" {
                fn GetFileInformationByHandle(
                    file: isize,
                    information: *mut ByHandleFileInformation,
                ) -> i32;
            }
            let mut info = ByHandleFileInformation::default();
            if unsafe { GetFileInformationByHandle(self.directory, &mut info) } == 0 {
                return None;
            }
            Some(DirIdentity::Windows {
                volume_serial: info.volume_serial_number,
                file_index_high: info.file_index_high,
                file_index_low: info.file_index_low,
            })
        }
    }

    fn armed(&self) -> bool {
        false
    }

    fn poll(&mut self) -> Result<bool, ()> {
        Err(())
    }
}

/// A throwaway consistency copy of one source root (`--strict-snapshot`).
///
/// The original root is never opened; adapters read from [`path`]. The copy is
/// removed on drop and never appears in `side_effects[]` (§2.3): the originals
/// were not read in this window.
pub struct StrictSnapshot {
    dir: PathBuf,
    root: PathBuf,
}

impl StrictSnapshot {
    pub fn create(source_root: &Path) -> Result<StrictSnapshot, String> {
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::increment("copy");
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let sequence = SNAPSHOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agent-memory-strict-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        let root = dir.join("root");
        if let Err(err) = std::fs::create_dir_all(&root) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(format!(
                "strict snapshot directory cannot be created: {err}"
            ));
        }
        let mut budget = CopyBudget::default();
        if let Err(err) = copy_tree(source_root, &root, &mut budget) {
            // A half-copied tree is worse than none: remove it (no Drop runs
            // when construction fails).
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }
        Ok(StrictSnapshot { dir, root })
    }

    pub fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for StrictSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Default)]
struct CopyBudget {
    bytes: u64,
    entries: usize,
}

fn copy_tree(source: &Path, target: &Path, budget: &mut CopyBudget) -> Result<(), String> {
    let entries = std::fs::read_dir(source)
        .map_err(|err| format!("strict snapshot cannot list {}: {err}", source.display()))?;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        budget.entries += 1;
        if budget.entries > STRICT_SNAPSHOT_MAX_ENTRIES {
            return Err("strict snapshot exceeds its entry ceiling".to_string());
        }
        let from = entry.path();
        let to = target.join(entry.file_name());
        if file_type.is_dir() {
            std::fs::create_dir_all(&to)
                .map_err(|err| format!("strict snapshot cannot create {}: {err}", to.display()))?;
            copy_tree(&from, &to, budget)?;
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|err| format!("strict snapshot cannot stat {}: {err}", from.display()))?;
        budget.bytes += metadata.len();
        if budget.bytes > STRICT_SNAPSHOT_MAX_BYTES {
            return Err("strict snapshot exceeds its byte ceiling".to_string());
        }
        std::fs::copy(&from, &to)
            .map_err(|err| format!("strict snapshot cannot copy {}: {err}", from.display()))?;
    }
    Ok(())
}
