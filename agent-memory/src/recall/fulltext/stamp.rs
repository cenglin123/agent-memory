//! Cheap change signals for the JSONL / DSH index watermarks.
//!
//! Three independent facts about one carrier, each bounded by a constant, never
//! proportional to the file size:
//!
//! * **head probe** — sha256 of the first [`PROBE_WINDOW`] bytes of the indexed
//!   prefix;
//! * **anchor probe** — sha256 of the [`PROBE_WINDOW`] bytes ending at the
//!   committed offset;
//! * **file identity** — Windows volume serial number + file id
//!   (`GetFileInformationByHandle`), empty on another platform or when the call
//!   fails.
//!
//! They answer "is the recorded prefix still the file's prefix?" and "is this
//! still the same file at the same path?" without reading a body. Size and
//! timestamp stay the first signals; the probes are only consulted when those
//! two disagree, so an unchanged file costs two `stat` fields and no read.
//!
//! # Blind spot (declared, bounded)
//!
//! Detection is bounded verification, the same discipline `capture_jsonl`
//! documents: **the middle of a carrier is never probed — whatever the length**
//! (probing it would cost the file size on every round). A rewrite that keeps
//! the first `PROBE_WINDOW` bytes, the `PROBE_WINDOW` bytes ending at the
//! committed offset and the file identity is indistinguishable from an unchanged
//! file when it lands in the middle; at an equal length that is the whole blind
//! spot, and with growth the middle below the committed offset is equally
//! unprotected. The bytes **after** the committed offset are not covered by any
//! window either: an uncommitted trailing fragment is re-read only once its
//! mtime moves (see `fulltext::build::decide_jsonl`). The recovery path stays
//! `agent-memory index --rebuild`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::recall::hash::sha256_hex;

/// Probe window: the head of the prefix and the window ending at the committed
/// offset (8192 bytes, the same window `capture_jsonl` uses).
pub const PROBE_WINDOW: u64 = 8192;

/// `(head, anchor)` sha256 digests of the committed prefix `[0, offset)`.
///
/// `None` when the file cannot be read; the caller then treats the prefix as
/// unverified (it never resumes on bytes it could not check).
///
/// Both windows fit the stack buffer (`PROBE_WINDOW` is its size), and when the
/// committed prefix is one window or shorter the two windows are the same bytes,
/// so the anchor digest reuses the head digest instead of a second read.
pub fn probes(path: &Path, offset: u64) -> Option<(String, String)> {
    let mut file = File::open(path).ok()?;
    probes_with_window(&mut file, offset)
}

/// Same probes as [`probes`], read through an already validated handle.
pub fn probes_from_file(file: &mut File, offset: u64) -> Option<(String, String)> {
    probes_with_window(file, offset)
}

/// The shared probe body: `[0, window)` and `[offset - window, offset)`.
fn probes_with_window(file: &mut File, offset: u64) -> Option<(String, String)> {
    let window = offset.min(PROBE_WINDOW) as usize;
    let mut buffer = [0u8; PROBE_WINDOW as usize];
    file.seek(SeekFrom::Start(0)).ok()?;
    let filled = read_into(file, &mut buffer[..window]).ok()?;
    let head = sha256_hex(&buffer[..filled]);
    let anchor = if offset <= PROBE_WINDOW {
        // One window or less is committed: head and anchor cover the same
        // bytes, so one digest serves both.
        head.clone()
    } else {
        let filled = read_window_at(
            file,
            offset - PROBE_WINDOW,
            PROBE_WINDOW as usize,
            &mut buffer,
        )
        .ok()?;
        sha256_hex(&buffer[..filled])
    };
    crate::cost::counter("index.probe_reads", 1);
    crate::cost::counter(
        "index.probe_bytes",
        (PROBE_WINDOW.min(offset)).saturating_mul(2),
    );
    Some((head, anchor))
}

/// Read at most `buffer.len()` bytes from the current position, stopping at EOF
/// (the old `read_window` truncated at EOF and hashed what it got — preserved).
fn read_into(file: &mut File, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buffer.len() {
        let read = file.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// Read `[start, start + len)` into `buffer` (which must hold `len` bytes),
/// returning the bytes actually read (EOF truncates, as before).
fn read_window_at(
    file: &mut File,
    start: u64,
    len: usize,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    file.seek(SeekFrom::Start(start))?;
    read_into(file, &mut buffer[..len])
}

/// Windows file identity: `"<volume serial>:<file index high><file index low>"`,
/// or `None` on another platform and when the handle cannot be queried.
///
/// A replacement (rotation, copy-then-rename, a tool that writes a new file at
/// the same path) gets a new file index, so "same size, same mtime" stops
/// meaning "same file".
pub fn file_identity(path: &Path) -> Option<String> {
    if identity_is_unavailable() {
        return None;
    }
    identity_of(path)
}

/// Combined metadata stamp: size, last-write time, NTFS change time (0 off
/// Windows or when unavailable), and file identity (volume serial + file index).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMetaStamp {
    pub size: u64,
    pub mtime_ns: u128,
    pub change_time_ns: u128,
    pub identity: Option<String>,
}

/// Cross-platform metadata stamp with full OS file identity and change times for
/// warm MCP cache validation (`FIN-F11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformFileStamp {
    pub meta: FileMetaStamp,
    /// Unix `(st_dev, st_ino)` file identity; `None` off Unix.
    pub unix_identity: Option<(u64, u64)>,
    /// Unix `(st_ctime, st_ctime_nsec, st_mtime, st_mtime_nsec)` exact times.
    pub unix_times: Option<(i64, i64, i64, i64)>,
}

#[cfg(unix)]
fn unix_ctime_ns(metadata: &std::fs::Metadata) -> u128 {
    use std::os::unix::fs::MetadataExt;
    let sec = u128::try_from(metadata.ctime()).unwrap_or(0);
    let nsec = u128::try_from(metadata.ctime_nsec()).unwrap_or(0);
    sec.saturating_mul(1_000_000_000).saturating_add(nsec)
}

#[cfg(unix)]
fn unix_mtime_ns(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos())
        .unwrap_or(0)
}

/// Stamp (`size`, `mtime_ns`), change time, and Windows file identity from
/// **one** metadata-only handle.
pub fn file_stamp_full(path: &Path) -> Option<FileMetaStamp> {
    #[cfg(windows)]
    {
        if identity_is_unavailable() {
            return crate::recall::fulltext::file_stamp(path).map(|(size, mtime_ns)| {
                FileMetaStamp {
                    size,
                    mtime_ns,
                    change_time_ns: 0,
                    identity: None,
                }
            });
        }
        match identity_with_full_stamp(path) {
            Some(result) => Some(result),
            None => {
                crate::recall::fulltext::file_stamp(path).map(|(size, mtime_ns)| FileMetaStamp {
                    size,
                    mtime_ns,
                    change_time_ns: 0,
                    identity: None,
                })
            }
        }
    }
    #[cfg(unix)]
    {
        let metadata = std::fs::metadata(path).ok()?;
        Some(FileMetaStamp {
            size: metadata.len(),
            mtime_ns: unix_mtime_ns(&metadata),
            change_time_ns: unix_ctime_ns(&metadata),
            identity: None,
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        crate::recall::fulltext::file_stamp(path).map(|(size, mtime_ns)| FileMetaStamp {
            size,
            mtime_ns,
            change_time_ns: 0,
            identity: None,
        })
    }
}

/// Platform-complete stamp for warm MCP caches (`FIN-F11`):
/// - Windows: `(dwVolumeSerialNumber, nFileIndexHigh, nFileIndexLow, ftLastWriteTime, ChangeTime, size)`
/// - Unix: `(st_dev, st_ino, st_ctime, st_ctime_nsec, st_mtime, st_mtime_nsec, st_size)`
pub fn platform_file_stamp_full(path: &Path) -> Option<PlatformFileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        let meta = FileMetaStamp {
            size: metadata.len(),
            mtime_ns: unix_mtime_ns(&metadata),
            change_time_ns: unix_ctime_ns(&metadata),
            identity: None,
        };
        Some(PlatformFileStamp {
            meta,
            unix_identity: Some((metadata.dev(), metadata.ino())),
            unix_times: Some((
                metadata.ctime(),
                metadata.ctime_nsec(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            )),
        })
    }
    #[cfg(not(unix))]
    {
        let meta = file_stamp_full(path)?;
        Some(PlatformFileStamp {
            meta,
            unix_identity: None,
            unix_times: None,
        })
    }
}

/// Stamp (`size`, `mtime_ns`) and file identity from **one** metadata-only
/// handle.
///
/// The handle is opened with `desired_access = 0`: the kernel answers the
/// `GetFileInformationByHandle` query without a data read, so a virus scanner
/// never sees a `GENERIC_READ` open on every carrier of every round. The
/// returned stamp equals [`crate::recall::fulltext::file_stamp`]'s (same
/// last-write FILETIME), and the identity equals [`file_identity`]'s, including
/// the `None` semantics on failure. When the handle cannot be opened at all the
/// metadata-only fallback answers, so a stat-able file never looks missing —
/// the caller-visible difference from calling the two functions separately is
/// only the number of kernel opens.
pub fn file_stamp_identity(path: &Path) -> Option<((u64, u128), Option<String>)> {
    let meta = file_stamp_full(path)?;
    Some(((meta.size, meta.mtime_ns), meta.identity))
}

/// Same identity as [`file_identity`], queried from an already validated
/// handle. This is the WorkBuddy path: no second path-based open.
#[cfg(windows)]
#[allow(clashing_extern_declarations)]
pub fn file_identity_from_file(file: &File) -> Option<String> {
    if identity_is_unavailable() {
        return None;
    }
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
    extern "system" {
        fn GetFileInformationByHandle(
            file: Handle,
            information: *mut ByHandleFileInformation,
        ) -> i32;
    }
    use std::os::windows::io::AsRawHandle;
    let handle = file.as_raw_handle() as Handle;
    let mut information = ByHandleFileInformation::default();
    let ok = unsafe { GetFileInformationByHandle(handle, &mut information) };
    if ok == 0 {
        return None;
    }
    if information.volume_serial_number == 0
        && information.file_index_high == 0
        && information.file_index_low == 0
    {
        return None;
    }
    Some(format!(
        "{:08x}:{:08x}{:08x}",
        information.volume_serial_number, information.file_index_high, information.file_index_low
    ))
}

#[cfg(not(windows))]
pub fn file_identity_from_file(_file: &File) -> Option<String> {
    None
}

thread_local! {
    /// Test seam: pretend the handle query failed on this thread. Production
    /// never sets it.
    static IDENTITY_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn identity_is_unavailable() -> bool {
    IDENTITY_UNAVAILABLE.with(|flag| flag.get())
}

/// Install (or clear) the test seam that makes [`file_identity`] answer `None` on
/// the current thread, as a transient handle failure or an unsupported
/// filesystem would. A single failing round must never erase an identity that
/// was already recorded.
pub fn set_identity_unavailable(unavailable: bool) {
    IDENTITY_UNAVAILABLE.with(|flag| flag.set(unavailable));
}

#[cfg(windows)]
#[allow(clashing_extern_declarations)]
pub fn file_change_time_from_file(file: &File) -> u128 {
    use std::os::windows::io::AsRawHandle;
    query_change_time_handle(file.as_raw_handle() as isize)
}

#[cfg(unix)]
pub fn file_change_time_from_file(file: &File) -> u128 {
    file.metadata()
        .ok()
        .map(|metadata| unix_ctime_ns(&metadata))
        .unwrap_or(0)
}

#[cfg(not(any(windows, unix)))]
pub fn file_change_time_from_file(_file: &File) -> u128 {
    0
}

#[cfg(windows)]
#[allow(clashing_extern_declarations)]
fn query_change_time_handle(handle: isize) -> u128 {
    #[repr(C)]
    #[derive(Default)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
        _pad: u32,
    }
    extern "system" {
        fn GetFileInformationByHandleEx(
            file: isize,
            info_class: i32,
            info: *mut core::ffi::c_void,
            buffer_size: u32,
        ) -> i32;
    }
    const FILE_BASIC_INFO: i32 = 0;
    const FILETIME_TICKS_TO_UNIX_100NS: u64 = 116_444_736_000_000_000;
    let mut basic = FileBasicInfo::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FILE_BASIC_INFO,
            &mut basic as *mut FileBasicInfo as *mut core::ffi::c_void,
            std::mem::size_of::<FileBasicInfo>() as u32,
        )
    };
    if ok == 0 || basic.change_time <= 0 {
        return 0;
    }
    u128::from((basic.change_time as u64).saturating_sub(FILETIME_TICKS_TO_UNIX_100NS)) * 100
}

#[cfg(windows)]
#[allow(clashing_extern_declarations)]
fn identity_of(path: &Path) -> Option<String> {
    identity_with_full_stamp(path).and_then(|meta| meta.identity)
}

/// One `CreateFileW` handle with `desired_access = 0` answers the file
/// identity, size, last-write time, and NTFS change time: callers that need all
/// four pay one metadata-only kernel open.
#[cfg(windows)]
#[allow(clashing_extern_declarations)]
fn identity_with_full_stamp(path: &Path) -> Option<FileMetaStamp> {
    use std::os::windows::ffi::OsStrExt;

    // Hand-written declarations: the crate takes no extra dependency for
    // `kernel32` calls (std already links `kernel32`).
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

    /// Metadata-only access: no data read is requested, so a scanner never has
    /// reason to open the file's content behind this call.
    const NO_DESIRED_ACCESS: u32 = 0;
    const SHARE_READ_WRITE_DELETE: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    // Required for directories, harmless for files; keeps the helper usable for
    // any path the caller has.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const INVALID_HANDLE_VALUE: Handle = -1;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; the
    // security attributes are absent (null) and the template handle is unused
    // for OPEN_EXISTING, so the only contract is the documented argument types.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            NO_DESIRED_ACCESS,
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
    let mut information = ByHandleFileInformation::default();
    // SAFETY: `handle` is a handle this function opened and `information` is a
    // valid, writable `BY_HANDLE_FILE_INFORMATION` buffer.
    let ok = unsafe { GetFileInformationByHandle(handle, &mut information) };
    let change_time_ns = if ok != 0 {
        query_change_time_handle(handle)
    } else {
        0
    };
    // SAFETY: the handle is owned by this call and closed exactly once.
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    // Same conversion `std::fs::metadata` performs for `modified()` (the 1601
    // epoch offset in 100 ns ticks, scaled to nanoseconds), so the stamp a
    // watermark compares is unchanged.
    const FILETIME_TICKS_TO_UNIX_100NS: u64 = 116_444_736_000_000_000;
    let last_write_100ns = ((information.last_write_time_high as u64) << 32)
        | (information.last_write_time_low as u64);
    let mtime_ns = u128::from(last_write_100ns.saturating_sub(FILETIME_TICKS_TO_UNIX_100NS)) * 100;
    let size = ((information.file_size_high as u64) << 32) | (information.file_size_low as u64);
    let identity = if information.volume_serial_number == 0
        && information.file_index_high == 0
        && information.file_index_low == 0
    {
        // The API answers "not supported" this way (some filesystems and network
        // shares): an all-zero identity is not a claim, so the caller falls back
        // to size + timestamp and never rescan on it.
        None
    } else {
        Some(format!(
            "{:08x}:{:08x}{:08x}",
            information.volume_serial_number,
            information.file_index_high,
            information.file_index_low
        ))
    };
    Some(FileMetaStamp {
        size,
        mtime_ns,
        change_time_ns,
        identity,
    })
}

#[cfg(not(windows))]
fn identity_of(_path: &Path) -> Option<String> {
    // Documented fallback: size + timestamp only (the pre-004a behaviour).
    None
}
