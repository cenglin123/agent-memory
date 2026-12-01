//! Carrier-level observation for the Hermes live source (design D-1).
//!
//! The observed object is the SQLite carrier actually opened, not the whole
//! Hermes home: one `state.db` plus its `-wal`/`-shm`/`-journal` siblings.
//! Identity is proven on Windows by comparing three objects (O1 = configured
//! entry before open, O2 = the handle SQLite actually opened, O3 = the
//! configured entry re-resolved at the end) through `FileIdInfo`; Unix only
//! compares O1/O3 path metadata and is therefore **never** `verified`.

use crate::recall::config::SourceConfig;
use crate::recall::contract::{codes, DiagnosticEntry};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

// ---------------------------------------------------------------------------
// Probe primitives
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub len: u64,
    pub mtime_nanos: u128,
}

impl FileStat {
    fn of(metadata: &std::fs::Metadata) -> FileStat {
        FileStat {
            len: metadata.len(),
            mtime_nanos: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0),
        }
    }
}

/// File identity comparable across two independent probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileIdentity {
    /// Windows `FILE_ID_INFO`: volume serial + 128-bit file id.
    Win32 {
        volume_serial: u64,
        file_id: [u8; 16],
    },
    /// Unix `(st_dev, st_ino)`.
    Unix { dev: u64, ino: u64 },
}

impl FileIdentity {
    pub fn to_json(&self) -> Value {
        match self {
            FileIdentity::Win32 {
                volume_serial,
                file_id,
            } => json!({
                "volume_serial": volume_serial,
                "file_id": hex(file_id),
            }),
            FileIdentity::Unix { dev, ino } => json!({
                "volume_serial": dev,
                "file_id": format!("{ino:016x}"),
            }),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One single-file probe. `absent` distinguishes "not there" from "there but
/// unreadable"; `identity_reason` is `None` only when the identity is proven
/// (`verified`). Unix always carries a reason, so it can never be `verified`.
#[derive(Debug, Clone)]
pub struct CarrierProbe {
    pub path: PathBuf,
    pub stat: Option<FileStat>,
    pub final_path: Option<PathBuf>,
    pub identity: Option<FileIdentity>,
    pub identity_reason: Option<&'static str>,
    pub absent: bool,
}

impl CarrierProbe {
    fn absent(path: PathBuf) -> Self {
        CarrierProbe {
            path,
            stat: None,
            final_path: None,
            identity: None,
            identity_reason: None,
            absent: true,
        }
    }

    pub fn verified(&self) -> bool {
        !self.absent && self.identity.is_some() && self.identity_reason.is_none()
    }

    /// Identity JSON for `detail.carrier.expected/observed`.
    pub fn to_json(&self) -> Value {
        if self.absent {
            return json!({"state": "absent"});
        }
        let mut map = Map::new();
        if let Some(identity) = &self.identity {
            if let Value::Object(fields) = identity.to_json() {
                for (key, value) in fields {
                    map.insert(key, value);
                }
            }
        }
        if let Some(final_path) = &self.final_path {
            map.insert(
                "final_path".into(),
                Value::String(final_path.to_string_lossy().replace('\\', "/")),
            );
        }
        if let Some(reason) = self.identity_reason {
            map.insert("identity".into(), Value::String("unknown".into()));
            map.insert("reason".into(), Value::String(reason.into()));
        } else if self.identity.is_some() {
            map.insert("identity".into(), Value::String("verified".into()));
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    NotFound,
    AccessDenied,
    Unsupported(&'static str),
    Io(String),
}

impl ProbeError {
    pub fn reason(&self) -> &'static str {
        match self {
            ProbeError::NotFound => "carrier_not_found",
            ProbeError::AccessDenied => "carrier_access_denied",
            ProbeError::Unsupported(_) => "identity_unsupported",
            ProbeError::Io(_) => "carrier_io_error",
        }
    }
}

// ---------------------------------------------------------------------------
// Windows FFI (read-only, borrowed SQLite handle for O2)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::{FileIdentity, ProbeError};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    pub(super) type Handle = isize;
    #[repr(C)]
    struct FileId128 {
        identifier: [u8; 16],
    }

    #[repr(C)]
    struct FileIdInfo {
        volume_serial: u64,
        file_id: FileId128,
    }

    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut c_void,
            creation: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetFileInformationByHandleEx(
            handle: Handle,
            class: i32,
            buffer: *mut c_void,
            len: u32,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            handle: *mut c_void,
            buffer: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
        fn GetLastError() -> u32;
    }

    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_ID_INFO_CLASS: i32 = 18;
    const VOLUME_NAME_GUID: u32 = 0x1;
    const GETFINALPATH_MAX_WCHARS: u32 = 32_767;

    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_NOT_SUPPORTED: u32 = 50;
    const ERROR_INVALID_PARAMETER: u32 = 87;

    pub(super) struct OwnedHandle(Handle);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    impl OwnedHandle {
        pub(super) fn raw(&self) -> Handle {
            self.0
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        value.push(0);
        value
    }

    fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    /// Open a read-only probe handle that *follows* the final component (no
    /// `FILE_FLAG_OPEN_REPARSE_POINT`). It is only used for
    /// `GetFinalPathNameByHandleW` / `FileIdInfo`; it deliberately allows
    /// delete sharing so the probe does not itself block a rename.
    pub(super) fn open_probe(path: &Path, directory: bool) -> Result<OwnedHandle, ProbeError> {
        let name = wide(path);
        let flags = if directory {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                if directory {
                    FILE_READ_ATTRIBUTES
                } else {
                    GENERIC_READ
                },
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                flags,
                0,
            )
        };
        if handle == -1isize || handle == 0 {
            return Err(match last_error() {
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => ProbeError::NotFound,
                ERROR_ACCESS_DENIED => ProbeError::AccessDenied,
                other => ProbeError::Io(format!("CreateFileW failed with {other}")),
            });
        }
        Ok(OwnedHandle(handle))
    }

    pub(super) fn is_reparse(metadata: &std::fs::Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    /// Final path in `VOLUME_NAME_GUID` form. It is deliberately **not**
    /// stripped: containment compares GUID-form paths on both sides (root and
    /// carrier), so a DOS-form canonical path must never be mixed in.
    pub(super) fn final_path_from_handle(handle: Handle) -> Result<PathBuf, ProbeError> {
        #[cfg(feature = "test-hooks")]
        if let Some(injection) = crate::recall::test_hooks::take_final_path_injection() {
            return Err(match injection {
                crate::recall::test_hooks::FinalPathInjection::AccessDenied => {
                    ProbeError::AccessDenied
                }
                crate::recall::test_hooks::FinalPathInjection::NotFound => ProbeError::NotFound,
                crate::recall::test_hooks::FinalPathInjection::Other => {
                    ProbeError::Io("injected final path failure".into())
                }
            });
        }
        unsafe {
            let raw = handle as *mut c_void;
            let needed = GetFinalPathNameByHandleW(raw, std::ptr::null_mut(), 0, VOLUME_NAME_GUID);
            if needed == 0 {
                return Err(path_error());
            }
            if needed > GETFINALPATH_MAX_WCHARS {
                return Err(ProbeError::Unsupported("final_path_too_long"));
            }
            let mut buffer = vec![0u16; needed as usize];
            let written =
                GetFinalPathNameByHandleW(raw, buffer.as_mut_ptr(), needed, VOLUME_NAME_GUID);
            if written == 0 {
                return Err(path_error());
            }
            if written > needed {
                return Err(ProbeError::Io(format!(
                    "GetFinalPathNameByHandleW wrote {written} > {needed}"
                )));
            }
            buffer.truncate(written as usize);
            Ok(PathBuf::from(String::from_utf16_lossy(&buffer)))
        }
    }

    fn path_error() -> ProbeError {
        match last_error() {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => ProbeError::NotFound,
            ERROR_ACCESS_DENIED => ProbeError::AccessDenied,
            ERROR_INVALID_HANDLE => ProbeError::Unsupported("win32_get_handle_null"),
            other => ProbeError::Io(format!("GetFinalPathNameByHandleW failed with {other}")),
        }
    }

    pub(super) fn file_identity(handle: Handle) -> Result<FileIdentity, ProbeError> {
        #[cfg(feature = "test-hooks")]
        if let Some(injection) = crate::recall::test_hooks::identity_injection() {
            return match injection {
                crate::recall::test_hooks::IdentityInjection::Unsupported(reason) => {
                    Err(ProbeError::Unsupported(reason))
                }
                crate::recall::test_hooks::IdentityInjection::AccessDenied => {
                    Err(ProbeError::AccessDenied)
                }
            };
        }

        let mut info = FileIdInfo {
            volume_serial: 0,
            file_id: FileId128 {
                identifier: [0u8; 16],
            },
        };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FILE_ID_INFO_CLASS,
                &mut info as *mut FileIdInfo as *mut c_void,
                std::mem::size_of::<FileIdInfo>() as u32,
            )
        };
        if ok == 0 {
            return Err(match last_error() {
                ERROR_ACCESS_DENIED => ProbeError::AccessDenied,
                ERROR_INVALID_HANDLE => ProbeError::Unsupported("win32_get_handle_null"),
                ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED => {
                    ProbeError::Unsupported("file_id_info_unsupported")
                }
                other => ProbeError::Unsupported(match other {
                    0 => "file_id_info_unsupported",
                    _ => "file_id_info_failed",
                }),
            });
        }
        Ok(FileIdentity::Win32 {
            volume_serial: info.volume_serial,
            file_id: info.file_id.identifier,
        })
    }
}

#[cfg(windows)]
fn is_reparse(metadata: &std::fs::Metadata) -> bool {
    win::is_reparse(metadata)
}

#[cfg(not(windows))]
fn is_reparse(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// Component-wise reparse resolution using metadata only (no target open).
/// `ParentDir` is applied to the *resolved* prefix, so a link whose target is
/// `../outside/state.db` normalizes before the containment test. A link target
/// is never allowed to reintroduce an unresolved `..`.
#[derive(Clone)]
enum Piece {
    Prefix(std::ffi::OsString),
    Root,
    Cur,
    Parent,
    Normal(std::ffi::OsString),
}

fn pieces(path: &Path) -> Vec<Piece> {
    path.components()
        .map(|component| match component {
            std::path::Component::Prefix(prefix) => Piece::Prefix(prefix.as_os_str().to_owned()),
            std::path::Component::RootDir => Piece::Root,
            std::path::Component::CurDir => Piece::Cur,
            std::path::Component::ParentDir => Piece::Parent,
            std::path::Component::Normal(name) => Piece::Normal(name.to_owned()),
        })
        .collect()
}

fn push_piece(resolved: &mut PathBuf, piece: &Piece) {
    match piece {
        Piece::Prefix(value) => resolved.push(value),
        Piece::Root => resolved.push(std::path::MAIN_SEPARATOR_STR),
        Piece::Cur => {}
        Piece::Parent => {
            // POSIX: `..` at the root stays at the root. For a relative path
            // that already climbed out, keep the parent component.
            if !resolved.pop() && !resolved.has_root() {
                resolved.push("..");
            }
        }
        Piece::Normal(name) => resolved.push(name),
    }
}

fn metadata_error(error: std::io::Error) -> ProbeError {
    match error.kind() {
        std::io::ErrorKind::NotFound => ProbeError::NotFound,
        std::io::ErrorKind::PermissionDenied => ProbeError::AccessDenied,
        _ => ProbeError::Io(error.to_string()),
    }
}

fn resolve_links(path: &Path) -> Result<PathBuf, ProbeError> {
    let mut resolved = PathBuf::new();
    let mut pending = pieces(path);
    pending.reverse();
    let mut hops = 0;
    while let Some(piece) = pending.pop() {
        push_piece(&mut resolved, &piece);
        // Only a real name can be a link; root/prefix/./.. need no stat.
        let is_name = matches!(piece, Piece::Normal(_));
        if !is_name || !resolved.is_absolute() {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(metadata_error(error)),
        };
        if is_reparse(&metadata) || metadata.file_type().is_symlink() {
            hops += 1;
            if hops > 40 {
                return Err(ProbeError::Unsupported("reparse_loop"));
            }
            let target = std::fs::read_link(&resolved).map_err(metadata_error)?;
            // Drop the link name; a relative target appends to its parent.
            resolved.pop();
            let mut target_pieces = pieces(&target);
            target_pieces.reverse();
            if target.is_absolute() {
                resolved = PathBuf::new();
            }
            pending.extend(target_pieces);
        }
    }
    Ok(resolved)
}

/// Resolve one path to its final component without opening the target file.
#[cfg(not(windows))]
fn final_path(path: &Path) -> Result<PathBuf, ProbeError> {
    #[cfg(feature = "test-hooks")]
    if crate::recall::test_hooks::root_probe_fail() {
        return Err(ProbeError::Unsupported("root_probe_injected"));
    }
    resolve_links(path)
}

/// Root containment form. On Windows this uses the GUID form produced by a
/// directory handle, so it compares directly with the carrier probes.
fn root_final_path(path: &Path) -> Result<PathBuf, ProbeError> {
    #[cfg(feature = "test-hooks")]
    if crate::recall::test_hooks::root_probe_fail() {
        return Err(ProbeError::Unsupported("root_probe_injected"));
    }
    #[cfg(windows)]
    {
        let handle = win::open_probe(path, true).map_err(|error| match error {
            ProbeError::NotFound => ProbeError::NotFound,
            ProbeError::AccessDenied => ProbeError::AccessDenied,
            _ => ProbeError::Unsupported("root_unverifiable"),
        })?;
        win::final_path_from_handle(handle.raw()).map_err(|error| match error {
            ProbeError::NotFound => ProbeError::NotFound,
            ProbeError::AccessDenied => ProbeError::AccessDenied,
            _ => ProbeError::Unsupported("root_unverifiable"),
        })
    }
    #[cfg(not(windows))]
    {
        resolve_links(path)
    }
}

/// Metadata-only final path in the same (DOS/absolute) spelling as
/// [`resolve_links`]. Used for auxiliary containment on every platform so the
/// pre-open check never opens the link target.
fn comparison_final_path(path: &Path) -> Result<PathBuf, ProbeError> {
    resolve_links(path)
}

/// Probe one regular file. Directory/devices/FIFOs are refused by the caller.
pub fn probe_carrier(path: &Path) -> Result<CarrierProbe, ProbeError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ProbeError::NotFound)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ProbeError::AccessDenied)
        }
        Err(error) => return Err(ProbeError::Io(error.to_string())),
    }
    // `metadata()` follows the final component; that is the carrier we mean.
    let target = match std::fs::metadata(path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ProbeError::NotFound)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ProbeError::AccessDenied)
        }
        Err(error) => return Err(ProbeError::Io(error.to_string())),
    };
    if !target.is_file() {
        return Err(ProbeError::Unsupported("carrier_not_a_file"));
    }
    let stat = FileStat::of(&target);

    #[cfg(windows)]
    {
        let handle = win::open_probe(path, false)?;
        let final_path = win::final_path_from_handle(handle.raw());
        if let Err(ProbeError::AccessDenied) = final_path {
            return Err(ProbeError::AccessDenied);
        }
        if let Err(ProbeError::NotFound) = final_path {
            return Err(ProbeError::NotFound);
        }
        let identity = win::file_identity(handle.raw());
        if let Err(ProbeError::AccessDenied) = identity {
            return Err(ProbeError::AccessDenied);
        }
        if let Err(ProbeError::NotFound) = identity {
            return Err(ProbeError::NotFound);
        }
        let (identity, identity_reason) = match identity {
            Ok(identity) => (Some(identity), None),
            Err(_) => (None, Some("identity_unsupported")),
        };
        let (final_path, path_reason) = match final_path {
            Ok(path) => (Some(path), None),
            Err(_) => (None, Some("final_path_unavailable")),
        };
        let identity_reason = identity_reason.or(path_reason);
        Ok(CarrierProbe {
            path: path.to_path_buf(),
            stat: Some(stat),
            final_path,
            identity,
            identity_reason,
            absent: false,
        })
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let resolved = final_path(path)?;
        Ok(CarrierProbe {
            path: path.to_path_buf(),
            stat: Some(stat),
            final_path: Some(resolved),
            identity: Some(FileIdentity::Unix {
                dev: target.dev(),
                ino: target.ino(),
            }),
            // Unix has no O2 binding evidence in this slice: never `verified`.
            identity_reason: Some("carrier_identity_unverified_unix"),
            absent: false,
        })
    }
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Carrier {
    pub configured_root: PathBuf,
    pub configured_db: PathBuf,
    pub resolved_db: PathBuf,
    pub rel: String,
    /// GUID-form final path of the configured root (Windows) / resolved path
    /// (Unix). O1/O2/O3 containment compares against this.
    pub root_final: PathBuf,
    /// Metadata-resolved root used for auxiliary containment on every platform.
    pub root_final_dos: PathBuf,
    pub busy_timeout_ms: u64,
    /// Test-only controlled long SQL (never set by a release configuration).
    pub long_sql: bool,
    /// Test-only cross-process barrier directory.
    pub test_barrier: Option<PathBuf>,
    pub baseline: CarrierProbe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarrierError {
    NotConfigured,
    NotFound,
    AccessDenied,
    NotAFile,
    OutsideRoot,
    RootUnverifiable,
    AuxOutsideRoot(String),
    AuxNotAFile(String),
    AuxUnreadable(String),
}

impl CarrierError {
    pub fn code(&self) -> &'static str {
        codes::DB_UNAVAILABLE
    }

    pub fn reason(&self) -> &'static str {
        match self {
            CarrierError::NotConfigured => "db_unconfigured",
            CarrierError::NotFound => "carrier_not_found",
            CarrierError::AccessDenied => "carrier_access_denied",
            CarrierError::NotAFile => "carrier_not_a_file",
            CarrierError::OutsideRoot => "carrier_outside_root",
            CarrierError::RootUnverifiable => "carrier_root_unverifiable",
            CarrierError::AuxOutsideRoot(_) => "aux_outside_root",
            CarrierError::AuxNotAFile(_) => "aux_not_a_file",
            CarrierError::AuxUnreadable(_) => "aux_unreadable",
        }
    }

    pub fn message(&self) -> String {
        match self {
            CarrierError::NotConfigured => "hermes source has no db path configured".into(),
            CarrierError::NotFound => "hermes db does not exist".into(),
            CarrierError::AccessDenied => "hermes db cannot be opened (access denied)".into(),
            CarrierError::NotAFile => "hermes db is not a regular file".into(),
            CarrierError::OutsideRoot => "hermes db resolves outside the configured root".into(),
            CarrierError::RootUnverifiable => {
                "hermes db root containment cannot be verified".into()
            }
            CarrierError::AuxOutsideRoot(rel) => {
                format!("hermes auxiliary file resolves outside the configured root: {rel}")
            }
            CarrierError::AuxNotAFile(rel) => {
                format!("hermes auxiliary path is not a regular file: {rel}")
            }
            CarrierError::AuxUnreadable(rel) => {
                format!("hermes auxiliary path cannot be inspected: {rel}")
            }
        }
    }

    /// The signal code: a resolve failure is a P1 carrier verdict expressed as
    /// `DB_UNAVAILABLE`; nothing here is a side-effect violation.
    pub fn signal_code(&self) -> &'static str {
        codes::DB_UNAVAILABLE
    }
}

pub const AUX_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// Root-relative fallback for a path that is lexically outside the configured
/// root. Never expose an absolute path in `aux[].rel` / diagnostics.
fn external_rel(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "state.db".to_string());
    format!("<external>/{name}")
}

/// Containment is decided on final paths, component-wise. Case differences
/// that survive resolution are refused (fail closed) rather than folded.
fn is_below(root: &Path, path: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn aux_precheck(
    carrier_db: &Path,
    root_final: &Path,
    configured_root: &Path,
) -> Result<(), CarrierError> {
    for suffix in AUX_SUFFIXES {
        let path = path_with_suffix(carrier_db, suffix);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(CarrierError::AccessDenied)
            }
            Err(_) => continue,
        };
        let rel = path
            .strip_prefix(configured_root)
            .map(|value| value.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| "state.db".to_string());
                format!("<external>/{name}")
            });
        if is_reparse(&metadata) || metadata.file_type().is_symlink() {
            match comparison_final_path(&path) {
                Ok(resolved) => {
                    if !is_below(root_final, &resolved) {
                        return Err(CarrierError::AuxOutsideRoot(rel));
                    }
                }
                Err(ProbeError::AccessDenied) => return Err(CarrierError::AccessDenied),
                Err(_) => return Err(CarrierError::AuxOutsideRoot(rel)),
            }
        }
        let followed = std::fs::metadata(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                CarrierError::AccessDenied
            } else {
                CarrierError::AuxNotAFile(rel.clone())
            }
        })?;
        if !followed.is_file() {
            return Err(CarrierError::AuxNotAFile(rel));
        }
    }
    Ok(())
}

/// The single entry point: configured root + configured db -> a carrier whose
/// resolved path is what SQLite opens.
pub fn resolve_carrier(source: &SourceConfig, read_root: &Path) -> Result<Carrier, CarrierError> {
    let Some(db) = source.db.as_deref() else {
        return Err(CarrierError::NotConfigured);
    };
    if db.trim().is_empty() {
        return Err(CarrierError::NotConfigured);
    }
    let configured_root = PathBuf::from(&source.root);
    let configured_db = PathBuf::from(db);
    if crate::recall::port::reader::rel_from_root(&source.root, &configured_db).is_none() {
        return Err(CarrierError::OutsideRoot);
    }
    // Live reads open the configured string. A strict copy is rejected before
    // this point (D1); if a caller still passes another read root, remap
    // explicitly and never fall back to the live database.
    let resolved_db = if read_root == configured_root.as_path() {
        configured_db.clone()
    } else {
        let Some(remapped) =
            crate::recall::read::remap_configured(read_root, &source.root, source.db.as_deref())
        else {
            return Err(CarrierError::OutsideRoot);
        };
        PathBuf::from(remapped)
    };
    let root_final = root_final_path(&configured_root).map_err(|error| match error {
        ProbeError::NotFound => CarrierError::NotFound,
        ProbeError::AccessDenied => CarrierError::AccessDenied,
        _ => CarrierError::RootUnverifiable,
    })?;
    let root_final_dos =
        resolve_links(&configured_root).map_err(|_| CarrierError::RootUnverifiable)?;
    let baseline = probe_carrier(&resolved_db).map_err(|error| match error {
        ProbeError::NotFound => CarrierError::NotFound,
        ProbeError::AccessDenied => CarrierError::AccessDenied,
        ProbeError::Unsupported("carrier_not_a_file") => CarrierError::NotAFile,
        ProbeError::Unsupported(_) => CarrierError::RootUnverifiable,
        ProbeError::Io(_) => CarrierError::RootUnverifiable,
    })?;
    if let Some(final_path) = &baseline.final_path {
        if !is_below(&root_final, final_path) {
            return Err(CarrierError::OutsideRoot);
        }
    } else {
        return Err(CarrierError::RootUnverifiable);
    }
    aux_precheck(&resolved_db, &root_final_dos, &configured_root)?;
    let rel = configured_db
        .strip_prefix(&configured_root)
        .map(|value| value.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| external_rel(&configured_db));
    Ok(Carrier {
        configured_root,
        configured_db,
        resolved_db,
        rel,
        root_final,
        root_final_dos,
        busy_timeout_ms: source.carrier.busy_timeout_ms,
        long_sql: source.carrier.test_long_sql,
        test_barrier: source.carrier.test_barrier.as_ref().map(PathBuf::from),
        baseline,
    })
}

// ---------------------------------------------------------------------------
// Open / observations
// ---------------------------------------------------------------------------

/// Open the carrier read-only. No `NO_MUTEX`: the budget watchdog needs to
/// interrupt from another thread.
pub fn open_carrier(carrier: &Carrier) -> Result<Connection, rusqlite::Error> {
    #[cfg(feature = "test-hooks")]
    if crate::recall::test_hooks::take_fail_open() {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some("injected open failure".into()),
        ));
    }
    let conn = Connection::open_with_flags(
        &carrier.resolved_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(carrier.busy_timeout_ms))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}

/// O2: the identity of the file SQLite actually opened. `SQLITE_NOTFOUND` means
/// the pager has not opened `main` yet (or this VFS has no such opcode); it is
/// not evidence of a replacement.
pub fn probe_open_handle(conn: &Connection) -> Result<Option<CarrierProbe>, ProbeError> {
    #[cfg(not(windows))]
    {
        let _ = conn;
        Ok(None)
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const SQLITE_FCNTL_WIN32_GET_HANDLE: i32 = 29;
        let mut handle: win::Handle = 0;
        let db = unsafe { conn.handle() };
        let rc = unsafe {
            rusqlite::ffi::sqlite3_file_control(
                db,
                c"main".as_ptr(),
                SQLITE_FCNTL_WIN32_GET_HANDLE,
                &mut handle as *mut win::Handle as *mut c_void,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK || handle == 0 || handle == -1isize {
            return Ok(None);
        }
        let identity = win::file_identity(handle);
        let final_path = win::final_path_from_handle(handle);
        if let Err(ProbeError::AccessDenied) = final_path {
            return Err(ProbeError::AccessDenied);
        }
        match identity {
            Err(ProbeError::AccessDenied) => Err(ProbeError::AccessDenied),
            Err(ProbeError::NotFound) => Ok(None),
            Err(ProbeError::Unsupported(_)) | Err(ProbeError::Io(_)) => Ok(None),
            Ok(identity) => match final_path {
                Ok(path) => Ok(Some(CarrierProbe {
                    path: PathBuf::new(),
                    stat: None,
                    final_path: Some(path),
                    identity: Some(identity),
                    identity_reason: None,
                    absent: false,
                })),
                Err(ProbeError::NotFound) => Err(ProbeError::NotFound),
                // §2.6: a refused path query is ACCESS_DENIED, not "no O2".
                // Other path failures keep the identity but never verify.
                Err(_) => Ok(Some(CarrierProbe {
                    path: PathBuf::new(),
                    stat: None,
                    final_path: None,
                    identity: Some(identity),
                    identity_reason: Some("final_path_unavailable"),
                    absent: false,
                })),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuxState {
    Absent,
    Present,
    OutsideRoot,
    NotAFile,
    AccessDenied,
    Unreadable,
}

impl AuxState {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuxState::Absent => "absent",
            AuxState::Present => "present",
            AuxState::OutsideRoot => "outside_root",
            AuxState::NotAFile => "not_a_file",
            AuxState::AccessDenied => "access_denied",
            AuxState::Unreadable => "unreadable",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuxSnapshot {
    pub rel: String,
    pub state: AuxState,
    pub len: u64,
    pub mtime_nanos: u128,
}

#[derive(Debug, Clone)]
pub struct BeforeObservation {
    pub o2: Option<CarrierProbe>,
    pub o2_error: Option<ProbeError>,
    pub main: Option<FileStat>,
    pub aux: Vec<AuxSnapshot>,
    pub data_version: Option<i64>,
    /// Auxiliary paths that were reparse-outside-root or not regular files at
    /// the before sample. All of them enter the signal ledger.
    pub aux_violations: Vec<CarrierError>,
}

#[derive(Debug, Clone)]
pub struct WriterActivity {
    pub data_version_before: Option<i64>,
    pub data_version_after: Option<i64>,
    pub changed: bool,
    pub observed: Vec<&'static str>,
    pub aux_changed: Vec<String>,
}

pub struct AfterObservation {
    pub o3: CarrierProbe,
    pub main: Option<FileStat>,
    pub aux: Vec<AuxSnapshot>,
    pub writer: WriterActivity,
    pub aux_violations: Vec<CarrierError>,
    /// Main length/mtime moved with no commit and no auxiliary change.
    pub unexplained_main_change: bool,
}

fn read_data_version(conn: &Connection) -> Option<i64> {
    conn.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
        .ok()
}

fn aux_snapshot(carrier: &Carrier) -> (Vec<AuxSnapshot>, Vec<CarrierError>) {
    let mut snapshots = Vec::new();
    let mut violations = Vec::new();
    for suffix in AUX_SUFFIXES {
        let path = path_with_suffix(&carrier.resolved_db, suffix);
        let rel = format!("{}{suffix}", carrier.rel);
        #[cfg(feature = "test-hooks")]
        if crate::recall::test_hooks::take_aux_access_denied() {
            violations.push(CarrierError::AccessDenied);
            snapshots.push(AuxSnapshot {
                rel,
                state: AuxState::AccessDenied,
                len: 0,
                mtime_nanos: 0,
            });
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                snapshots.push(AuxSnapshot {
                    rel,
                    state: AuxState::Absent,
                    len: 0,
                    mtime_nanos: 0,
                });
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                violations.push(CarrierError::AccessDenied);
                snapshots.push(AuxSnapshot {
                    rel,
                    state: AuxState::AccessDenied,
                    len: 0,
                    mtime_nanos: 0,
                });
                continue;
            }
            Err(_) => {
                violations.push(CarrierError::AuxUnreadable(rel.clone()));
                snapshots.push(AuxSnapshot {
                    rel,
                    state: AuxState::Unreadable,
                    len: 0,
                    mtime_nanos: 0,
                });
                continue;
            }
        };
        if is_reparse(&metadata) || metadata.file_type().is_symlink() {
            match comparison_final_path(&path) {
                Ok(resolved) => {
                    if !is_below(&carrier.root_final_dos, &resolved) {
                        violations.push(CarrierError::AuxOutsideRoot(rel.clone()));
                        snapshots.push(AuxSnapshot {
                            rel,
                            state: AuxState::OutsideRoot,
                            len: 0,
                            mtime_nanos: 0,
                        });
                        continue;
                    }
                }
                Err(ProbeError::AccessDenied) => {
                    violations.push(CarrierError::AccessDenied);
                    snapshots.push(AuxSnapshot {
                        rel,
                        state: AuxState::AccessDenied,
                        len: 0,
                        mtime_nanos: 0,
                    });
                    continue;
                }
                Err(_) => {
                    violations.push(CarrierError::AuxOutsideRoot(rel.clone()));
                    snapshots.push(AuxSnapshot {
                        rel,
                        state: AuxState::OutsideRoot,
                        len: 0,
                        mtime_nanos: 0,
                    });
                    continue;
                }
            }
        }
        match std::fs::metadata(&path) {
            Ok(target) if target.is_file() => snapshots.push(AuxSnapshot {
                rel,
                state: AuxState::Present,
                len: target.len(),
                mtime_nanos: FileStat::of(&target).mtime_nanos,
            }),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                violations.push(CarrierError::AccessDenied);
                snapshots.push(AuxSnapshot {
                    rel,
                    state: AuxState::AccessDenied,
                    len: 0,
                    mtime_nanos: 0,
                });
            }
            _ => {
                violations.push(CarrierError::AuxNotAFile(rel.clone()));
                snapshots.push(AuxSnapshot {
                    rel,
                    state: AuxState::NotAFile,
                    len: 0,
                    mtime_nanos: 0,
                });
            }
        }
    }
    (snapshots, violations)
}

/// Diagnostic-only path state for E① (no O1 baseline). It runs the same
/// single-file probe and the same auxiliary metadata checks, but never yields a
/// verdict and never changes the primary.
pub fn diagnostic_path_state(source: &SourceConfig) -> Value {
    let mut map = Map::new();
    let Some(db) = source.db.as_deref() else {
        map.insert("state".into(), Value::String("unconfigured".into()));
        return Value::Object(map);
    };
    let db_path = PathBuf::from(db);
    match probe_carrier(&db_path) {
        Ok(probe) => {
            map.insert("main".into(), probe.to_json());
        }
        Err(error) => {
            map.insert(
                "main".into(),
                json!({"state": "unavailable", "reason": error.reason()}),
            );
        }
    }
    let root = PathBuf::from(&source.root);
    let root_dos = resolve_links(&root).unwrap_or_else(|_| root.clone());
    let rel = crate::recall::port::reader::rel_from_root(&source.root, &db_path)
        .unwrap_or_else(|| external_rel(&db_path));
    let synthetic = Carrier {
        configured_root: root,
        configured_db: db_path.clone(),
        resolved_db: db_path.clone(),
        rel,
        root_final: root_dos.clone(),
        root_final_dos: root_dos,
        busy_timeout_ms: 1000,
        long_sql: false,
        test_barrier: None,
        baseline: CarrierProbe::absent(db_path),
    };
    let (aux, violations) = aux_snapshot(&synthetic);
    map.insert(
        "aux".into(),
        Value::Array(
            aux.iter()
                .map(|entry| json!({"rel": entry.rel, "state": entry.state.as_str()}))
                .collect(),
        ),
    );
    map.insert(
        "aux_violations".into(),
        Value::Array(
            violations
                .iter()
                .map(|error| json!({"reason": error.reason(), "message": error.message()}))
                .collect(),
        ),
    );
    Value::Object(map)
}

pub fn observe_before(conn: &Connection, carrier: &Carrier) -> BeforeObservation {
    let main = std::fs::metadata(&carrier.resolved_db)
        .map(|metadata| FileStat::of(&metadata))
        .ok();
    let (o2, o2_error) = match probe_open_handle(conn) {
        Ok(probe) => (probe, None),
        Err(error) => (None, Some(error)),
    };
    let (aux, aux_violations) = aux_snapshot(carrier);
    BeforeObservation {
        o2,
        o2_error,
        main,
        aux,
        data_version: read_data_version(conn),
        aux_violations,
    }
}

/// Convert an O3 probe failure into a probe that cannot be mistaken for
/// "absent" or "replaced": only `NotFound` is `absent`; everything else leaves
/// the identity unknown and records why.
fn failed_probe(path: &Path, error: ProbeError) -> CarrierProbe {
    match error {
        ProbeError::NotFound => CarrierProbe::absent(path.to_path_buf()),
        ProbeError::AccessDenied => CarrierProbe {
            path: path.to_path_buf(),
            stat: None,
            final_path: None,
            identity: None,
            identity_reason: Some("carrier_access_denied"),
            absent: false,
        },
        ProbeError::Unsupported(reason) => CarrierProbe {
            path: path.to_path_buf(),
            stat: None,
            final_path: None,
            identity: None,
            identity_reason: Some(if reason == "carrier_not_a_file" {
                "carrier_not_a_file"
            } else {
                "identity_unsupported"
            }),
            absent: false,
        },
        ProbeError::Io(_) => CarrierProbe {
            path: path.to_path_buf(),
            stat: None,
            final_path: None,
            identity: None,
            identity_reason: Some("identity_unsupported"),
            absent: false,
        },
    }
}

pub fn observe_after(
    conn: &Connection,
    carrier: &Carrier,
    before: &BeforeObservation,
) -> AfterObservation {
    let o3 = probe_carrier(&carrier.configured_db)
        .unwrap_or_else(|error| failed_probe(&carrier.configured_db, error));
    #[cfg(feature = "test-hooks")]
    let o3 = if crate::recall::test_hooks::take_o3_access_denied() {
        failed_probe(&carrier.configured_db, ProbeError::AccessDenied)
    } else {
        o3
    };
    let main = std::fs::metadata(&carrier.resolved_db)
        .map(|metadata| FileStat::of(&metadata))
        .ok();
    let (aux, aux_violations) = aux_snapshot(carrier);
    let data_version_after = read_data_version(conn);
    let mut observed = Vec::new();
    let mut aux_changed = Vec::new();
    for (before, after) in before.aux.iter().zip(aux.iter()) {
        if before.state != after.state
            || before.len != after.len
            || before.mtime_nanos != after.mtime_nanos
        {
            aux_changed.push(after.rel.clone());
        }
    }
    if before.data_version != data_version_after {
        observed.push("commit");
    }
    if !aux_changed.is_empty() {
        let checkpoint = aux_changed
            .iter()
            .any(|rel| rel.ends_with("-wal") || rel.ends_with("-shm"));
        observed.push(if checkpoint { "checkpoint" } else { "aux" });
    }
    let main_changed = before.main != main;
    let unexplained_main_change =
        main_changed && aux_changed.is_empty() && before.data_version == data_version_after;
    AfterObservation {
        o3,
        main,
        aux,
        writer: WriterActivity {
            data_version_before: before.data_version,
            data_version_after,
            changed: before.data_version != data_version_after,
            observed,
            aux_changed,
        },
        aux_violations,
        unexplained_main_change,
    }
}

/// Open failed: still re-resolve the configured entry so "open failed + entry
/// repointed" is judged `replaced` (E②).
pub struct PathOnlyAfter {
    pub o3: CarrierProbe,
    pub aux: Vec<AuxSnapshot>,
    pub aux_violations: Vec<CarrierError>,
}

pub fn observe_after_path_only(carrier: &Carrier) -> PathOnlyAfter {
    let o3 = probe_carrier(&carrier.configured_db)
        .unwrap_or_else(|error| failed_probe(&carrier.configured_db, error));
    #[cfg(feature = "test-hooks")]
    let o3 = if crate::recall::test_hooks::take_o3_access_denied() {
        failed_probe(&carrier.configured_db, ProbeError::AccessDenied)
    } else {
        o3
    };
    let (aux, aux_violations) = aux_snapshot(carrier);
    PathOnlyAfter {
        o3,
        aux,
        aux_violations,
    }
}

// ---------------------------------------------------------------------------
// Identity verdict
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityVerdict {
    Verified,
    Unknown(&'static str),
    Replaced,
    Missing,
    OutsideRoot,
}

impl IdentityVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            IdentityVerdict::Verified => "verified",
            IdentityVerdict::Unknown(_) => "unknown",
            IdentityVerdict::Replaced => "replaced",
            IdentityVerdict::Missing => "missing",
            IdentityVerdict::OutsideRoot => "outside_root",
        }
    }

    pub fn reason(&self) -> &'static str {
        match self {
            IdentityVerdict::Verified => "carrier_verified",
            IdentityVerdict::Unknown(reason) => reason,
            IdentityVerdict::Replaced => "carrier_replaced",
            IdentityVerdict::Missing => "carrier_missing",
            IdentityVerdict::OutsideRoot => "carrier_outside_root",
        }
    }

    pub fn is_violation(&self) -> bool {
        matches!(
            self,
            IdentityVerdict::Replaced | IdentityVerdict::Missing | IdentityVerdict::OutsideRoot
        )
    }

    pub fn signal_code(&self) -> Option<&'static str> {
        if self.is_violation() {
            Some(codes::SIDE_EFFECT_VIOLATION)
        } else {
            None
        }
    }
}

fn identity_differs(o1: &CarrierProbe, other: &CarrierProbe) -> bool {
    // Only compare evidence both sides actually carry. A missing/one-sided
    // probe (identity capability absent, access denied, I/O error) degrades to
    // `unknown`; it must never be read as "the file was replaced".
    let identity_differs = match (&o1.identity, &other.identity) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    };
    let path_differs = match (&o1.final_path, &other.final_path) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    };
    identity_differs || path_differs
}

fn probe_outside(root: &Path, probe: &CarrierProbe) -> bool {
    probe
        .final_path
        .as_ref()
        .map(|path| !is_below(root, path))
        .unwrap_or(false)
}

/// Windows verdict: O1↔O2 and O2↔O3 must both agree, and O1↔O3 must agree.
#[cfg(windows)]
pub fn adjudicate(
    o1: &CarrierProbe,
    o2: Option<&CarrierProbe>,
    o3: &CarrierProbe,
    root_final: &Path,
) -> IdentityVerdict {
    if probe_outside(root_final, o1)
        || o2
            .map(|probe| probe_outside(root_final, probe))
            .unwrap_or(false)
        || probe_outside(root_final, o3)
    {
        return IdentityVerdict::OutsideRoot;
    }
    if o3.absent || o1.absent {
        return IdentityVerdict::Missing;
    }
    if let Some(o2) = o2 {
        if identity_differs(o1, o2) {
            return IdentityVerdict::Replaced;
        }
        if identity_differs(o2, o3) {
            return IdentityVerdict::Replaced;
        }
    }
    if identity_differs(o1, o3) {
        return IdentityVerdict::Replaced;
    }
    if !o1.verified() || !o3.verified() {
        return IdentityVerdict::Unknown(
            o1.identity_reason
                .or(o3.identity_reason)
                .unwrap_or("identity_unsupported"),
        );
    }
    match o2 {
        Some(o2) if o2.verified() => IdentityVerdict::Verified,
        _ => IdentityVerdict::Unknown("identity_unsupported"),
    }
}

/// Unix verdict: path metadata only, and never `verified`.
#[cfg(not(windows))]
pub fn adjudicate(
    o1: &CarrierProbe,
    _o2: Option<&CarrierProbe>,
    o3: &CarrierProbe,
    root_final: &Path,
) -> IdentityVerdict {
    if probe_outside(root_final, o1) || probe_outside(root_final, o3) {
        return IdentityVerdict::OutsideRoot;
    }
    if o3.absent || o1.absent {
        return IdentityVerdict::Missing;
    }
    if o3.identity_reason == Some("carrier_access_denied") {
        return IdentityVerdict::Unknown("carrier_access_denied");
    }
    if identity_differs(o1, o3) {
        return IdentityVerdict::Replaced;
    }
    IdentityVerdict::Unknown("carrier_identity_unverified_unix")
}

/// The single terminal classifier used by search, readback and the cache
/// health check. It folds O1/O2/O3 containment, O2's `ACCESS_DENIED`, every
/// auxiliary violation and the unexplained main change into the ledger, then
/// returns one verdict. No caller re-implements this list.
pub struct Classification {
    pub verdict: IdentityVerdict,
    pub signals: Vec<Signal>,
}

pub struct ClassifyInput<'a> {
    pub carrier: &'a Carrier,
    pub o2: Option<&'a CarrierProbe>,
    pub o2_error: Option<&'a ProbeError>,
    pub o3: &'a CarrierProbe,
    pub aux_violations: &'a [CarrierError],
    pub unexplained_main_change: bool,
}

pub fn classify(input: ClassifyInput<'_>) -> Classification {
    let mut signals = Vec::new();
    if let Some(error) = input.o2_error {
        match error {
            ProbeError::AccessDenied => signals.push(Signal::identity(
                codes::DB_UNAVAILABLE,
                "carrier_access_denied",
                "the SQLite handle refused the identity query",
                true,
            )),
            ProbeError::NotFound => signals.push(Signal::identity(
                codes::DB_UNAVAILABLE,
                "carrier_not_found",
                "the SQLite main database vanished",
                true,
            )),
            _ => signals.push(Signal::identity(
                "CARRIER_IDENTITY_UNAVAILABLE",
                "identity_unsupported",
                "the SQLite handle identity is unavailable",
                false,
            )),
        }
    }
    for violation in input.aux_violations {
        signals.push(carrier_error_signal(violation));
    }
    if input.unexplained_main_change {
        signals.push(Signal::identity(
            "CARRIER_UNEXPLAINED_CHANGE",
            "carrier_unexplained_change",
            "main database changed without an observed commit or auxiliary change",
            false,
        ));
    }
    // O3's own refusal is independent evidence even when O1/O2 already proved
    // a replacement or an outside-root path; never drop it from the ledger.
    if input.o3.identity_reason == Some("carrier_access_denied") {
        signals.push(Signal::identity(
            codes::DB_UNAVAILABLE,
            "carrier_access_denied",
            "the ending probe could not query the carrier identity",
            true,
        ));
    }
    let verdict = adjudicate(
        &input.carrier.baseline,
        input.o2,
        input.o3,
        &input.carrier.root_final,
    );
    if let Some(signal) = identity_unknown_signal(&verdict) {
        signals.push(signal);
    }
    Classification { verdict, signals }
}

// ---------------------------------------------------------------------------
// Signal ledger
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SignalClass {
    Structural,
    CarrierIdentity,
    Database,
    RefFreshness,
    Budget,
    Index,
}

impl SignalClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            SignalClass::Structural => "structural",
            SignalClass::CarrierIdentity => "identity",
            SignalClass::Database => "database",
            SignalClass::RefFreshness => "ref",
            SignalClass::Budget => "budget",
            SignalClass::Index => "index",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Signal {
    pub class: SignalClass,
    pub code: &'static str,
    pub reason: Option<&'static str>,
    pub message: String,
    pub detail: Option<Value>,
    pub target: Option<String>,
    pub blocking: bool,
    pub suppressed: u32,
}

impl Signal {
    pub fn identity(
        code: &'static str,
        reason: &'static str,
        message: impl Into<String>,
        blocking: bool,
    ) -> Signal {
        Signal {
            class: SignalClass::CarrierIdentity,
            code,
            reason: Some(reason),
            message: message.into(),
            detail: Some(json!({ "reason": reason, "blocking": blocking })),
            target: None,
            blocking,
            suppressed: 0,
        }
    }

    pub fn database(
        code: &'static str,
        reason: Option<&'static str>,
        message: impl Into<String>,
    ) -> Signal {
        Signal {
            class: SignalClass::Database,
            code,
            reason,
            message: message.into(),
            detail: reason.map(|reason| json!({ "reason": reason })),
            target: None,
            blocking: true,
            suppressed: 0,
        }
    }

    pub fn ref_freshness(
        code: &'static str,
        reason: &'static str,
        message: impl Into<String>,
    ) -> Signal {
        Signal {
            class: SignalClass::RefFreshness,
            code,
            reason: Some(reason),
            message: message.into(),
            detail: Some(json!({ "reason": reason })),
            target: None,
            blocking: true,
            suppressed: 0,
        }
    }

    pub fn budget(code: &'static str, reason: &'static str) -> Signal {
        Signal {
            class: SignalClass::Budget,
            code,
            reason: Some(reason),
            message: format!("source budget reached ({reason})"),
            detail: Some(json!({ "reason": reason })),
            target: None,
            blocking: false,
            suppressed: 0,
        }
    }

    /// §5.2 same-class order. The Database sub-order puts `tx_not_released`
    /// first as the explicit exception documented in the design.
    pub fn order(&self) -> u8 {
        match self.class {
            SignalClass::Structural => match self.code {
                codes::REF_SOURCE_MISMATCH => 0,
                codes::REF_ROOT_MISMATCH => 1,
                codes::REF_LOCATOR_MISSING => 2,
                _ => 9,
            },
            SignalClass::CarrierIdentity => match self.reason {
                Some("carrier_outside_root") | Some("aux_outside_root") => 0,
                Some("carrier_missing") | Some("aux_not_a_file") => 1,
                Some("carrier_replaced") => 2,
                Some("carrier_access_denied") => 3,
                Some("carrier_not_found") => 4,
                _ => 5,
            },
            SignalClass::Database => match (self.code, self.reason) {
                (codes::DB_UNAVAILABLE, Some("tx_not_released")) => 0,
                (codes::DB_CORRUPT, _) => 1,
                (codes::DB_LOCKED, _) => 2,
                _ => 3,
            },
            SignalClass::RefFreshness => match self.code {
                codes::REF_LOCATOR_MISSING => 0,
                codes::REF_OUT_OF_RANGE => 1,
                codes::REF_STALE => 2,
                _ => 3,
            },
            SignalClass::Budget => match self.code {
                codes::BUDGET_ROWS => 0,
                codes::BUDGET_BYTES => 1,
                _ => 2,
            },
            SignalClass::Index => 0,
        }
    }

    fn key(
        &self,
    ) -> (
        &'static str,
        &'static str,
        Option<&'static str>,
        Option<&str>,
    ) {
        (
            self.class.as_str(),
            self.code,
            self.reason,
            self.target.as_deref(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterSampling {
    Released,
    InTransaction,
}

impl AfterSampling {
    pub fn as_str(&self) -> &'static str {
        match self {
            AfterSampling::Released => "released",
            AfterSampling::InTransaction => "in_transaction",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SignalSet {
    signals: Vec<Signal>,
    after_sampling: AfterSampling,
}

impl Default for SignalSet {
    fn default() -> Self {
        SignalSet {
            signals: Vec::new(),
            after_sampling: AfterSampling::Released,
        }
    }
}

impl SignalSet {
    pub fn from_signals(signals: Vec<Signal>) -> Self {
        SignalSet {
            signals,
            after_sampling: AfterSampling::Released,
        }
    }

    pub fn push(&mut self, signal: Signal) {
        self.signals.push(signal);
    }

    pub fn extend(&mut self, other: SignalSet) {
        self.signals.extend(other.signals);
        if other.after_sampling == AfterSampling::InTransaction {
            self.after_sampling = AfterSampling::InTransaction;
        }
    }

    pub fn mark_after_sampling(&mut self, after: AfterSampling) {
        self.after_sampling = after;
    }

    pub fn after_sampling(&self) -> AfterSampling {
        self.after_sampling
    }

    pub fn is_empty(&self) -> bool {
        self.signals.is_empty()
    }

    pub fn all(&self) -> &[Signal] {
        &self.signals
    }

    pub fn primary_index(&self) -> Option<usize> {
        // §4.2/§5.2: when `tx_not_released` is present, only a *confirmed*
        // identity violation (replaced/missing/outside_root, i.e. the
        // SIDE_EFFECT_VIOLATION signal) may outrank it. An unverified identity,
        // `identity_strict` derived DB_UNAVAILABLE, or the Unix unverified
        // signal must never steal the contract-level primary.
        if let Some(tx) = self.signals.iter().position(|signal| {
            signal.class == SignalClass::Database
                && signal.code == codes::DB_UNAVAILABLE
                && signal.reason == Some("tx_not_released")
        }) {
            if !self.confirmed_identity_violation() {
                return Some(tx);
            }
        }
        let mut best: Option<(usize, (u8, u8))> = None;
        for (index, signal) in self.signals.iter().enumerate() {
            // Only failures drive status/code. Budget stops are the one
            // non-blocking class that must still become the primary (P4);
            // `CARRIER_IDENTITY_UNAVAILABLE` / index notes stay signals.
            if !signal.blocking && signal.class != SignalClass::Budget {
                continue;
            }
            let key = (signal.class as u8, signal.order());
            match best {
                Some((_, current)) if current <= key => {}
                _ => best = Some((index, key)),
            }
        }
        best.map(|(index, _)| index)
    }

    /// A confirmed replacement/missing/outside-root verdict. Only this may
    /// outrank `tx_not_released`.
    pub fn confirmed_identity_violation(&self) -> bool {
        self.signals.iter().any(|signal| {
            signal.class == SignalClass::CarrierIdentity
                && signal.blocking
                && signal.code == codes::SIDE_EFFECT_VIOLATION
        })
    }

    pub fn primary(&self) -> Option<&Signal> {
        self.primary_index().map(|index| &self.signals[index])
    }

    pub fn has_identity_violation(&self) -> bool {
        self.signals
            .iter()
            .any(|signal| signal.class == SignalClass::CarrierIdentity && signal.blocking)
    }

    pub fn tx_not_released(&self) -> Option<&Signal> {
        self.signals.iter().find(|signal| {
            signal.class == SignalClass::Database
                && signal.code == codes::DB_UNAVAILABLE
                && signal.reason == Some("tx_not_released")
        })
    }

    /// Deduplicate by `(class, code, reason, target)` keeping the earliest and
    /// folding later copies into `suppressed`.
    pub fn dedup(&self) -> Vec<Signal> {
        let mut kept: Vec<Signal> = Vec::new();
        for signal in &self.signals {
            let key = signal.key();
            if let Some(existing) = kept.iter_mut().find(|candidate| candidate.key() == key) {
                existing.suppressed += 1;
            } else {
                kept.push(signal.clone());
            }
        }
        kept
    }

    /// Secondary diagnostics for the readback path: at most `max` entries, at
    /// least one per present class, and every dropped entry is accounted for in
    /// a `suppressed` counter so `sum(suppressed) + len == all secondaries`.
    pub fn diagnostics(&self, max: usize) -> Vec<DiagnosticEntry> {
        let primary = self.primary_index();
        let secondaries: Vec<Signal> = self
            .signals
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != primary)
            // `diagnostics[]` carries failed secondary signals only. Carrier
            // internal notes (identity unknown, unexplained change) and budget
            // stops stay in `detail.carrier.signals[]`.
            .filter(|(_, signal)| signal.blocking)
            .map(|(_, signal)| signal.clone())
            .collect();
        if secondaries.is_empty() {
            return Vec::new();
        }
        // First dedupe, then reserve one representative per class.
        let deduped = {
            let set = SignalSet {
                signals: secondaries,
                after_sampling: self.after_sampling,
            };
            set.dedup()
        };
        let total: usize = deduped
            .iter()
            .map(|signal| 1 + signal.suppressed as usize)
            .sum();
        if total <= max {
            return deduped
                .into_iter()
                .map(|signal| DiagnosticEntry {
                    code: signal.code,
                    message: signal.message,
                    detail: signal.detail,
                    suppressed: signal.suppressed,
                })
                .collect();
        }
        let mut kept: Vec<Signal> = Vec::new();
        let mut kept_keys = Vec::new();
        for class in [
            SignalClass::Structural,
            SignalClass::CarrierIdentity,
            SignalClass::Database,
            SignalClass::RefFreshness,
            SignalClass::Budget,
            SignalClass::Index,
        ] {
            let mut candidates: Vec<&Signal> = deduped
                .iter()
                .filter(|signal| signal.class == class)
                .collect();
            candidates.sort_by_key(|signal| signal.order());
            if let Some(first) = candidates.first() {
                kept.push((*first).clone());
                kept_keys.push(first.key());
            }
        }
        for signal in &deduped {
            if kept.len() >= max {
                break;
            }
            if !kept_keys.contains(&signal.key()) {
                kept.push(signal.clone());
                kept_keys.push(signal.key());
            }
        }
        let mut dropped_by_class = [0u32; 6];
        for signal in &deduped {
            if !kept_keys.contains(&signal.key()) {
                // A dropped representative stands for itself *and* every
                // duplicate folded into it.
                dropped_by_class[signal.class as usize] += 1 + signal.suppressed;
            }
        }
        for (class, dropped) in dropped_by_class.iter().enumerate() {
            if *dropped == 0 {
                continue;
            }
            if let Some(entry) = kept
                .iter_mut()
                .find(|signal| signal.class as usize == class)
            {
                entry.suppressed += *dropped;
            }
        }
        kept.into_iter()
            .map(|signal| DiagnosticEntry {
                code: signal.code,
                message: signal.message,
                detail: signal.detail,
                suppressed: signal.suppressed,
            })
            .collect()
    }

    /// `detail.carrier.signals[]` — every distinct signal, including the
    /// primary identity/database verdict, ordered by §5.2 priority.
    pub fn detail_signals(&self) -> Vec<Value> {
        let mut deduped = self.dedup();
        deduped.sort_by_key(|signal| (signal.class as u8, signal.order()));
        deduped
            .into_iter()
            .map(|signal| {
                let mut entry = Map::new();
                entry.insert("class".into(), Value::String(signal.class.as_str().into()));
                entry.insert("code".into(), Value::String(signal.code.into()));
                if let Some(reason) = signal.reason {
                    entry.insert("reason".into(), Value::String(reason.into()));
                }
                entry.insert("message".into(), Value::String(signal.message));
                entry.insert("blocking".into(), Value::Bool(signal.blocking));
                if signal.suppressed > 0 {
                    entry.insert("suppressed".into(), Value::from(signal.suppressed));
                }
                Value::Object(entry)
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// detail.carrier assembly
// ---------------------------------------------------------------------------

pub struct CarrierEvidence<'a> {
    pub carrier: Option<&'a Carrier>,
    pub verdict: Option<&'a IdentityVerdict>,
    pub o2: Option<&'a CarrierProbe>,
    pub observed: Option<&'a CarrierProbe>,
    pub writer: Option<&'a WriterActivity>,
    pub after: Option<&'a AfterObservation>,
    pub aux: Option<&'a [AuxSnapshot]>,
}

impl<'a> CarrierEvidence<'a> {
    pub fn new() -> Self {
        CarrierEvidence {
            carrier: None,
            verdict: None,
            o2: None,
            observed: None,
            writer: None,
            after: None,
            aux: None,
        }
    }
}

impl Default for CarrierEvidence<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the frozen `detail.carrier` object (search, health, readback).
pub fn carrier_detail(signals: &SignalSet, evidence: &CarrierEvidence<'_>) -> Value {
    let mut detail = Map::new();
    let verdict = evidence
        .verdict
        .cloned()
        .unwrap_or(IdentityVerdict::Unknown("identity_unsupported"));
    detail.insert("identity".into(), Value::String(verdict.as_str().into()));
    if let Some(carrier) = evidence.carrier {
        detail.insert("carrier".into(), Value::String(carrier.rel.clone()));
        detail.insert("expected".into(), carrier.baseline.to_json());
    }
    detail.insert("signals".into(), Value::Array(signals.detail_signals()));
    if let Some(observed) = evidence.observed {
        detail.insert("observed".into(), observed.to_json());
    } else if let Some(after) = evidence.after {
        detail.insert("observed".into(), after.o3.to_json());
    }
    if let Some(writer) = evidence.writer {
        detail.insert(
            "writer_activity".into(),
            json!({
                "data_version": {
                    "before": writer.data_version_before,
                    "after": writer.data_version_after,
                },
                "changed": writer.changed,
                "observed": writer.observed,
            }),
        );
    } else if let Some(after) = evidence.after {
        detail.insert(
            "writer_activity".into(),
            json!({
                "data_version": {
                    "before": after.writer.data_version_before,
                    "after": after.writer.data_version_after,
                },
                "changed": after.writer.changed,
                "observed": after.writer.observed,
            }),
        );
    }
    detail.insert(
        "after_sampling".into(),
        Value::String(signals.after_sampling().as_str().into()),
    );
    let aux = evidence
        .aux
        .or_else(|| evidence.after.map(|after| after.aux.as_slice()));
    if let Some(aux) = aux {
        let changed = evidence
            .writer
            .or_else(|| evidence.after.map(|after| &after.writer));
        detail.insert(
            "aux".into(),
            Value::Array(
                aux.iter()
                    .map(|entry| {
                        let was_changed = changed
                            .map(|writer| writer.aux_changed.iter().any(|rel| rel == &entry.rel))
                            .unwrap_or(false);
                        json!({
                            "rel": entry.rel,
                            "state": if was_changed {
                                "changed"
                            } else {
                                entry.state.as_str()
                            },
                        })
                    })
                    .collect(),
            ),
        );
    }
    Value::Object(detail)
}

/// `C`-level `side_effects[]` entries for auxiliary files that changed. The
/// identity verdict is evidence; auxiliary files are only concurrent signals.
pub fn aux_side_effects(
    before: &BeforeObservation,
    after: &AfterObservation,
) -> Vec<crate::recall::contract::SideEffect> {
    let mut effects = Vec::new();
    for (before, after) in before.aux.iter().zip(after.aux.iter()) {
        if before.state != after.state
            || before.len != after.len
            || before.mtime_nanos != after.mtime_nanos
        {
            effects.push(crate::recall::contract::SideEffect::window_change(
                after.rel.clone(),
            ));
        }
    }
    effects
}

/// Identity signal for a verdict that is not a violation.
pub fn identity_unknown_signal(verdict: &IdentityVerdict) -> Option<Signal> {
    match verdict {
        IdentityVerdict::Verified => None,
        IdentityVerdict::Unknown(reason) => {
            let blocking = *reason == "carrier_access_denied";
            Some(Signal::identity(
                if blocking {
                    codes::DB_UNAVAILABLE
                } else {
                    "CARRIER_IDENTITY_UNAVAILABLE"
                },
                reason,
                format!("carrier identity is unknown ({reason})"),
                blocking,
            ))
        }
        IdentityVerdict::Replaced | IdentityVerdict::Missing | IdentityVerdict::OutsideRoot => {
            Some(Signal::identity(
                codes::SIDE_EFFECT_VIOLATION,
                verdict.reason(),
                format!("carrier identity violation: {}", verdict.as_str()),
                true,
            ))
        }
    }
}

/// `identity_strict: true` turns an unverifiable identity into a P1 failure.
pub fn strict_identity_signal(verdict: &IdentityVerdict) -> Option<Signal> {
    match verdict {
        IdentityVerdict::Unknown(reason) => Some(Signal::identity(
            codes::DB_UNAVAILABLE,
            reason,
            format!("carrier identity cannot be verified ({reason})"),
            true,
        )),
        _ => None,
    }
}

/// The `tx_not_released` contract failure (P2 sub-order head).
pub fn tx_not_released_signal() -> Signal {
    Signal::database(
        codes::DB_UNAVAILABLE,
        Some("tx_not_released"),
        "read transaction could not be released",
    )
}

/// Map a `CarrierError` (resolve/aux failure) to a P1 signal. `rel` is only
/// used for auxiliary errors, whose target is a root-relative path.
pub fn carrier_error_signal(error: &CarrierError) -> Signal {
    let mut signal = Signal::identity(error.signal_code(), error.reason(), error.message(), true);
    if let CarrierError::AuxOutsideRoot(rel) | CarrierError::AuxNotAFile(rel) = error {
        signal.target = Some(rel.clone());
    }
    signal
}

/// `probe_carrier` failure on O3 is not itself a replacement; it only leaves
/// the identity unknown, unless the path vanished (handled by the caller as
/// `absent`).
pub fn compare_optional(a: Option<&CarrierProbe>, b: Option<&CarrierProbe>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => {
            if a.identity == b.identity && a.final_path == b.final_path {
                Ordering::Equal
            } else {
                Ordering::Greater
            }
        }
    }
}
