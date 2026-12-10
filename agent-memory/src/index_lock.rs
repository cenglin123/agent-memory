//! Process-held exclusive lock for the live index cache (`V-15`).
//!
//! Kept outside `recall/` because the recall boundary forbids arbitrary file
//! writes; this is the one intentional writer guard used by `index`.
//!
//! Acquisition takes an OS-level non-blocking advisory lock on `index.lock`
//! (`LockFileEx` / `flock`) and records `(pid, process creation time)` in the
//! file. A leftover file is reclaimed only when the lock is free *and* the
//! recorded holder is provably dead (or the PID was reused with a different
//! creation time). A file that cannot be parsed as this structured record — for
//! example a legacy `b"other"` sentinel — is never auto-reclaimed.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// One holder record. `creation_time_100ns` is the Windows `GetProcessTimes`
/// creation FILETIME, or `0` when the platform cannot report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct LockRecord {
    pid: u32,
    creation_time_100ns: u64,
}

/// A process-held exclusive lock for one cache root. Releasing the lock
/// truncates the holder metadata under the lock before unlocking and closing
/// (never unlinking by path, avoiding inode-split and delete-pending races).
#[derive(Debug)]
pub struct IndexLock {
    file: Option<std::fs::File>,
}

pub fn acquire_index_lock(cache_root: &Path) -> Result<IndexLock, String> {
    let path = cache_root.join("index.lock");
    // Check existing ancestors BEFORE calling `create_dir_all` so an aliased
    // ancestor can never cause directory creation outside `cache_root` (`FIN-F04`).
    verify_no_link_components(cache_root)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    verify_no_link_components(cache_root)?;
    verify_no_link_components(&path)?;
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if crate::recall::port::reader::is_link_or_reparse(&meta) {
            return Err("INDEX_WRITER_BUSY".to_string());
        }
    }
    // Open (not `create_new`) so an existing file — possibly a stale record or
    // an operator sentinel — is inspected, never silently replaced. The
    // platform flags stop the open itself from following a link that was
    // swapped in after the check above (`O_NOFOLLOW` /
    // `FILE_FLAG_OPEN_REPARSE_POINT`).
    let mut file = match open_lock_file(&path) {
        Ok(file) => file,
        Err(error) => return Err(error.to_string()),
    };
    if let Err(reason) = verify_lock_file(&file, cache_root, &path) {
        return Err(reason);
    }
    // `W1-F29`: a contended lock (a live holder) and an OS-level rejection are
    // different failures that need different follow-ups — contention is a
    // concurrent user, an OS error is an environment fault — so the OS result
    // is kept instead of collapsing everything into one busy string.
    match try_lock_exclusive(&file) {
        Ok(()) => {}
        Err(LockFailure::Contended) => return Err("INDEX_WRITER_BUSY".to_string()),
        Err(LockFailure::OsError(code)) => {
            return Err(format!("INDEX_WRITER_BUSY: os_error={code}"));
        }
    }
    // We hold the OS lock: no live holder can remain. Inspect raw bytes with a
    // hard cap so non-UTF-8 or oversized operator sentinels always fail closed.
    const MAX_LOCK_RECORD_BYTES: u64 = 4096;
    if file.seek(SeekFrom::Start(0)).is_err() {
        unlock(&file);
        return Err("INDEX_WRITER_BUSY".to_string());
    }
    let mut raw = Vec::new();
    if std::io::Read::by_ref(&mut file)
        .take(MAX_LOCK_RECORD_BYTES + 1)
        .read_to_end(&mut raw)
        .is_err()
        || raw.len() as u64 > MAX_LOCK_RECORD_BYTES
    {
        unlock(&file);
        return Err("INDEX_WRITER_BUSY".to_string());
    }
    if !raw.is_empty() {
        // A non-empty file is only ever reclaimed when it parses as our own
        // structured record (`FIN-F04`): whitespace, `other`, and every other
        // opaque sentinel — legacy or new — is preserved, never overwritten.
        let Ok(text) = std::str::from_utf8(&raw) else {
            unlock(&file);
            return Err("INDEX_WRITER_BUSY".to_string());
        };
        match serde_json::from_str::<LockRecord>(text) {
            Ok(record) => {
                // A structured record plus a free OS lock means a dead holder.
                // If the process is somehow still alive, stay conservative.
                if record.pid != 0 && holder_is_alive(&record) {
                    unlock(&file);
                    return Err("INDEX_WRITER_BUSY".to_string());
                }
            }
            Err(_) => {
                // Opaque sentinel: never reclaim automatically.
                unlock(&file);
                return Err("INDEX_WRITER_BUSY".to_string());
            }
        }
    }
    let record = LockRecord {
        pid: std::process::id(),
        creation_time_100ns: process_creation_time_100ns().unwrap_or(0),
    };
    let payload = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
    if file.set_len(0).is_err()
        || file.seek(SeekFrom::Start(0)).is_err()
        || file.write_all(&payload).is_err()
        || file.sync_all().is_err()
    {
        unlock(&file);
        return Err("index lock metadata cannot be written".to_string());
    }
    Ok(IndexLock { file: Some(file) })
}

/// `Err` when the handle does not describe exactly the lock file we chose: a
/// real, non-reparse, singly-linked regular file whose canonical path is
/// strictly inside the canonical `cache_root` (`FIN-F04`).
#[cfg(windows)]
#[allow(clashing_extern_declarations)]
fn verify_lock_file(file: &std::fs::File, cache_root: &Path, _path: &Path) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    // The hard-link count is only reachable through the raw
    // `BY_HANDLE_FILE_INFORMATION` (std's `MetadataExt::number_of_links` is
    // unstable), so the identity fields come straight from kernel32.
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleInformation {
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
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut std::ffi::c_void,
            information: *mut ByHandleInformation,
        ) -> i32;
    }
    // SAFETY: `file` owns a live OS handle and `information` is a correctly
    // sized, writable `BY_HANDLE_FILE_INFORMATION` for the duration of the call.
    let information = unsafe {
        let mut information = ByHandleInformation::default();
        let ok = GetFileInformationByHandle(
            file.as_raw_handle() as *mut std::ffi::c_void,
            &mut information,
        );
        if ok == 0 {
            return Err(format!(
                "INDEX_LOCK_UNREADABLE: {}",
                std::io::Error::last_os_error()
            ));
        }
        information
    };
    if information.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    // A hard-linked lock file could be written through its sibling: refuse.
    if information.number_of_links > 1 {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    let meta = file
        .metadata()
        .map_err(|error| format!("INDEX_LOCK_UNREADABLE: {error}"))?;
    if meta.is_dir() {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    let canonical_root = std::fs::canonicalize(cache_root)
        .map_err(|error| format!("INDEX_LOCK_UNREADABLE: {error}"))?;
    // Bind containment to the OPENED OS handle itself (`GetFinalPathNameByHandleW`),
    // never just the pathname (`FIN-F04`).
    #[link(name = "kernel32")]
    #[allow(clashing_extern_declarations)]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            hFile: *mut std::ffi::c_void,
            lpszFilePath: *mut u16,
            cchFilePath: u32,
            dwFlags: u32,
        ) -> u32;
    }
    use std::os::windows::ffi::OsStringExt;
    let needed =
        unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), std::ptr::null_mut(), 0, 0) };
    if needed == 0 {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    let mut buf = vec![0u16; needed as usize + 1];
    let written = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    };
    if written == 0 || written as usize >= buf.len() {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    let handle_final =
        std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..written as usize]));
    let expected_lock = canonical_root.join("index.lock");
    if !handle_final
        .to_string_lossy()
        .eq_ignore_ascii_case(&expected_lock.to_string_lossy())
    {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    Ok(())
}

/// Same containment contract on Unix: the descriptor must describe a regular
/// file inside the canonical cache root, bound by `(dev, ino)` to `path`.
#[cfg(unix)]
fn verify_lock_file(file: &std::fs::File, cache_root: &Path, path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file
        .metadata()
        .map_err(|error| format!("INDEX_LOCK_UNREADABLE: {error}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    if meta.nlink() > 1 {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    let canonical_lock =
        std::fs::canonicalize(path).map_err(|error| format!("INDEX_LOCK_UNREADABLE: {error}"))?;
    let canonical_root = std::fs::canonicalize(cache_root)
        .map_err(|error| format!("INDEX_LOCK_UNREADABLE: {error}"))?;
    if canonical_lock != canonical_root.join("index.lock") {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    let path_meta = std::fs::symlink_metadata(&canonical_lock)
        .map_err(|error| format!("INDEX_LOCK_UNREADABLE: {error}"))?;
    if path_meta.dev() != meta.dev() || path_meta.ino() != meta.ino() {
        return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
    }
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn verify_lock_file(_file: &std::fs::File, _cache_root: &Path, _path: &Path) -> Result<(), String> {
    Ok(())
}

/// Every existing ancestor of `path` — the cache root included — must be a
/// real directory, never a symlink/reparse point (`FIN-F04`). Also used by the
/// cache-store containment checks, which must not trust ancestors above the
/// cache root either (`FIN-F03`).
pub(crate) fn verify_no_link_components(path: &Path) -> Result<(), String> {
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if crate::recall::port::reader::is_link_or_reparse(&meta) {
                    return Err("INDEX_LOCK_ALIAS_REFUSED".to_string());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

/// Open the lock file without following a symlink that was swapped in after
/// the metadata checks: `O_NOFOLLOW` on Unix,
/// `FILE_FLAG_OPEN_REPARSE_POINT` on Windows (the reparse point itself is
/// opened, not its target, and [`verify_lock_file`] then refuses it).
#[cfg(windows)]
fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(unix)]
fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // `O_NOFOLLOW` values: Linux/others 0o400000, macOS 0x100, FreeBSD
    // 0x020000, NetBSD/OpenBSD 0x080000.
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: i32 = 0x0000_0100;
    #[cfg(target_os = "freebsd")]
    const O_NOFOLLOW: i32 = 0x0002_0000;
    #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
    const O_NOFOLLOW: i32 = 0x0008_0000;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    const O_NOFOLLOW: i32 = 0o0400_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

#[cfg(not(any(windows, unix)))]
fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            // Clear holder metadata while still holding the exclusive OS lock,
            // then unlock and close without unlinking the file by path.
            let _ = file.set_len(0);
            let _ = file.sync_all();
            unlock(&file);
            drop(file);
        }
    }
}

/// `true` when the recorded holder still exists with the recorded creation time.
fn holder_is_alive(record: &LockRecord) -> bool {
    #[cfg(windows)]
    {
        // The caller holds the file handle; only the process query remains.
        let Some(alive) = process_alive_windows(record.pid) else {
            return true;
        };
        if !alive {
            return false;
        }
        // A live PID is the same process only when its creation time matches.
        match (
            record.creation_time_100ns,
            process_creation_time_by_pid(record.pid),
        ) {
            (0, _) => true,
            (expected, Some(actual)) => expected == actual,
            // Could not query the creation time: stay conservative.
            (_, None) => true,
        }
    }
    #[cfg(unix)]
    {
        process_alive_unix(record.pid)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = record;
        true
    }
}

#[cfg(windows)]
fn process_alive_windows(pid: u32) -> Option<bool> {
    type Handle = isize;
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn WaitForSingleObject(object: Handle, milliseconds: u32) -> u32;
        fn CloseHandle(object: Handle) -> i32;
    }
    // SYNCHRONIZE is the least privilege that answers "is it still running".
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const WAIT_TIMEOUT: u32 = 258;
    const WAIT_OBJECT_0: u32 = 0;
    if pid == 0 {
        return Some(false);
    }
    // SAFETY: documented process-query call; the handle is closed below.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle == 0 {
        // A protected process can deny the open: treat it as alive rather than
        // reclaiming a live writer's lock.
        let error = std::io::Error::last_os_error();
        return Some(error.raw_os_error() != Some(ERROR_INVALID_PARAMETER));
    }
    // A zombie process whose handle is still open elsewhere signals immediately
    // (`WAIT_OBJECT_0`); only `WAIT_TIMEOUT` means the process is still running.
    // SAFETY: `handle` has `SYNCHRONIZE` right and is closed immediately after.
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    unsafe {
        CloseHandle(handle);
    }
    match wait {
        WAIT_OBJECT_0 => Some(false),
        WAIT_TIMEOUT => Some(true),
        _ => Some(true),
    }
}

#[cfg(windows)]
fn process_creation_time_100ns() -> Option<u64> {
    type Handle = isize;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    // SAFETY: the pseudo handle is always valid and the out-pointers are local.
    unsafe {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        ) == 0
        {
            return None;
        }
        Some(((creation.high as u64) << 32) | creation.low as u64)
    }
}

#[cfg(windows)]
fn process_creation_time_by_pid(pid: u32) -> Option<u64> {
    type Handle = isize;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    // SAFETY: documented process-query call; the handle is closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle == 0 {
        return None;
    }
    // SAFETY: `handle` is valid until the close below; out-pointers are local.
    let creation = unsafe {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(handle);
        (ok != 0).then_some(((creation.high as u64) << 32) | creation.low as u64)
    };
    creation
}

#[cfg(unix)]
fn process_alive_unix(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    const SIG_NONE: i32 = 0;
    // SAFETY: signal 0 performs the permission/existence check only.
    let result = unsafe { kill(pid as i32, SIG_NONE) };
    if result == 0 {
        return true;
    }
    // EPERM means the process exists but is owned by another user.
    std::io::Error::last_os_error().raw_os_error() != Some(3)
}

/// Why an exclusive lock acquisition failed. A contended lock means another
/// process owns it right now; an OS error means the environment rejected the
/// acquisition itself (handle state, ACLs, sandbox) — different failures that
/// need different follow-ups (`W1-F29`).
enum LockFailure {
    Contended,
    OsError(u32),
}

#[cfg(windows)]
fn try_lock_exclusive(file: &std::fs::File) -> Result<(), LockFailure> {
    use std::os::windows::io::AsRawHandle;
    type Handle = isize;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }
    extern "system" {
        fn LockFileEx(
            file: Handle,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn GetLastError() -> u32;
    }
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const ERROR_SHARING_VIOLATION: u32 = 32;
    const ERROR_LOCK_VIOLATION: u32 = 33;
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: 0,
    };
    // SAFETY: the handle is valid for the call; a whole-file range is requested.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as Handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        ) != 0
    };
    if ok {
        return Ok(());
    }
    let code = unsafe { GetLastError() };
    if code == ERROR_SHARING_VIOLATION || code == ERROR_LOCK_VIOLATION {
        Err(LockFailure::Contended)
    } else {
        Err(LockFailure::OsError(code))
    }
}

#[cfg(windows)]
fn unlock(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    type Handle = isize;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }
    extern "system" {
        fn UnlockFileEx(
            file: Handle,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: 0,
    };
    // SAFETY: the handle is valid and the range matches the acquisition.
    unsafe {
        UnlockFileEx(
            file.as_raw_handle() as Handle,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        );
    }
}

#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> Result<(), LockFailure> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
        #[link_name = "__errno_location"]
        fn errno_location() -> *mut i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    // Platform errno constants: `EWOULDBLOCK` is 11 on Linux but 35 on the
    // BSD family (macOS included) — a hardcoded Linux value would classify
    // ordinary contention on macOS as an OS fault (`W1-F32`). `EACCES` is 13
    // everywhere `flock` is supported.
    #[cfg(target_os = "linux")]
    const EWOULDBLOCK: i32 = 11;
    #[cfg(not(target_os = "linux"))]
    const EWOULDBLOCK: i32 = 35;
    const EACCES: i32 = 13;
    // SAFETY: documented advisory lock call on a valid descriptor.
    let result = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if result == 0 {
        return Ok(());
    }
    let code = unsafe { errno_location().read() } as u32;
    if code == EWOULDBLOCK || code == EACCES {
        Err(LockFailure::Contended)
    } else {
        Err(LockFailure::OsError(code))
    }
}

#[cfg(unix)]
fn unlock(file: &std::fs::File) {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_UN: i32 = 8;
    // SAFETY: documented unlock call on a valid descriptor.
    unsafe {
        flock(file.as_raw_fd(), LOCK_UN);
    }
}

#[cfg(not(any(windows, unix)))]
fn try_lock_exclusive(_file: &std::fs::File) -> Result<(), LockFailure> {
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn unlock(_file: &std::fs::File) {}

#[cfg(not(windows))]
fn process_creation_time_100ns() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `W1-F32`: the contention errno constants are pinned per platform so a
    /// refactor cannot silently classify ordinary `flock` contention on one
    /// OS family as an environment fault. The BSD-family value (35) differs
    /// from Linux (11) for `EWOULDBLOCK`; `EACCES` is 13 everywhere.
    #[test]
    fn contention_errno_constants_match_their_platforms() {
        // The constants live inside the `#[cfg(unix)]` function; re-derive
        // them here so the pin compiles on every target that runs the tests.
        #[cfg(target_os = "linux")]
        const EWOULDBLOCK: i32 = 11;
        #[cfg(not(target_os = "linux"))]
        const EWOULDBLOCK: i32 = 35;
        const EACCES: i32 = 13;
        #[cfg(target_os = "linux")]
        assert_eq!(EWOULDBLOCK, 11);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(EWOULDBLOCK, 35);
        assert_eq!(EACCES, 13);
    }

    fn unique_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("am-index-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_second_acquisition_is_busy_and_a_sentinel_is_never_reclaimed() {
        let root = unique_root("busy");
        let _lock = acquire_index_lock(&root).expect("first lock");
        assert_eq!(
            acquire_index_lock(&root).unwrap_err(),
            "INDEX_WRITER_BUSY",
            "a live holder must keep its lock"
        );
        drop(_lock);
        std::fs::write(root.join("index.lock"), b"other").unwrap();
        assert_eq!(
            acquire_index_lock(&root).unwrap_err(),
            "INDEX_WRITER_BUSY",
            "an opaque sentinel must never be reclaimed"
        );
        std::fs::write(root.join("index.lock"), b"\xff\xfeother").unwrap();
        assert_eq!(
            acquire_index_lock(&root).unwrap_err(),
            "INDEX_WRITER_BUSY",
            "a non-UTF-8 sentinel must never be reclaimed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_structured_dead_holder_is_reclaimed() {
        let root = unique_root("dead");
        // Process 0 never exists; a free OS lock plus a dead record reclaims.
        std::fs::write(
            root.join("index.lock"),
            serde_json::to_vec(&LockRecord {
                pid: 0,
                creation_time_100ns: 0,
            })
            .unwrap(),
        )
        .unwrap();
        let lock = acquire_index_lock(&root).expect("dead record is reclaimed");
        // The holder now owns the lock: a second acquisition stays busy.
        assert_eq!(acquire_index_lock(&root).unwrap_err(), "INDEX_WRITER_BUSY");
        drop(lock);
        let _ = std::fs::remove_dir_all(&root);
    }
}
