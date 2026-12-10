//! Stage 3B: read-only verifier for Task Context Files (`agent-memory audit-tcf`).
//!
//! `audit-tcf` validates one or more TCF files under an explicit `--tcf-root`
//! (the protected `.am-context` root) against workspace source files referenced
//! via `file:<rel>[#L<start>[-L<end>]]`, optionally checking exact matches
//! against active `rejected` knowledge candidates in `--learning-root`.
//!
//! # Guarantees
//!
//! - Strictly read-only: never modifies TCF files, source files or `learning.db`.
//! - Parent-handle relative no-follow opening (Windows `NtCreateFile` relative to
//!   `RootDirectory` with `FILE_OPEN_REPARSE_POINT`; Unix `openat` with
//!   `O_NOFOLLOW` / `O_DIRECTORY` / `O_NONBLOCK`), real handle-bound identity &
//!   containment checks, nested `.am-context` rejection, `input_tcf_ids`
//!   rejection and strict `nlink == 1` enforcement.
//! - Real-time 4 MiB per-file and 64 MiB cumulative source read budget with
//!   failed-identity caching and zero per-slice token cache amplification.
//! - Dedicated 6-class token extraction (`Date > Version > NumberWithUnit >
//!   Count > Identifier > BareNumber`) over true full-string NFKC projection,
//!   evaluated independently per reference (never concatenating across refs).
//! - Single-snapshot read-only anti-rebirth query (`SQLITE_OPEN_READ_ONLY` +
//!   `PRAGMA query_only=ON` + `BEGIN DEFERRED`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(unix)]
use std::ffi::CStr;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use regex::Regex;
use rusqlite::{ffi, Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;
use unicode_normalization::char::{canonical_combining_class, compose, decompose_compatible};

use crate::archive::hex_sha256;
use crate::learning::inject::marker_classes;
use crate::learning::model::forbidden_codepoint_class;
use crate::learning::qualify::{
    load_active_rejected_claims, normalize_for_rejection, ActiveRejectedClaim, RejectedMatch,
    STATE_REJECTED,
};
use crate::learning::store::{DB_FILE, DB_SCHEMA_VERSION};

// ---------------------------------------------------------------------------
// Constants & machine error codes
// ---------------------------------------------------------------------------

pub const COMMAND_NAME: &str = "audit-tcf";
pub const SCHEMA_VERSION: u32 = 1;
pub const VERIFIES_SCOPE: &str = "entity_grounding_only";

pub const MAX_TCF_INPUTS: usize = 64;
pub const MAX_REFS_PER_FACT: usize = 8;
pub const SOFT_BUDGET_BYTES: usize = 12 * 1024;
pub const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOTAL_SOURCE_BYTES: usize = 64 * 1024 * 1024;

// Closed set of exit-2 stderr machine codes (§2.5).
pub const ERR_INVALID_USAGE: &str = "INVALID_USAGE";
pub const ERR_WORKSPACE_INSIDE_TCF_ROOT: &str = "WORKSPACE_INSIDE_TCF_ROOT";
pub const ERR_TCF_INVALID_LAYOUT: &str = "TCF_INVALID_LAYOUT";
pub const ERR_TCF_INVALID_STRUCTURE: &str = "TCF_INVALID_STRUCTURE";
pub const ERR_TCF_IDENTITY_MISMATCH: &str = "TCF_IDENTITY_MISMATCH";
pub const ERR_TCF_DUPLICATE_SECTION: &str = "TCF_DUPLICATE_SECTION";
pub const ERR_TCF_UNCLOSED_FENCE: &str = "TCF_UNCLOSED_FENCE";
pub const ERR_LEARNING_DB_ERROR: &str = "LEARNING_DB_ERROR";
/// A transient `SQLITE_BUSY`/`SQLITE_LOCKED` while reading the learning
/// database: classified as its own retryable code instead of being folded into
/// a fatal `LEARNING_DB_ERROR`.
pub const ERR_LEARNING_LOCKED: &str = "LEARNING_LOCKED";
pub const ERR_IO_ERROR: &str = "IO_ERROR";

// Fact-level and ref-level error codes (exit 1).
pub const REASON_UNREFERENCED_FACT: &str = "unreferenced_fact";
pub const REASON_INVALID_REF_SYNTAX: &str = "invalid_ref_syntax";
pub const REASON_UNSUPPORTED_REF_KIND: &str = "unsupported_ref_kind";
pub const REASON_UNRESOLVABLE_REF: &str = "unresolvable_ref";
pub const REASON_WORKSPACE_NOT_SUPPLIED: &str = "workspace_not_supplied";
pub const REASON_REF_SELF_ATTESTATION: &str = "ref_self_attestation";
pub const REASON_REF_MULTI_HARDLINK_REJECTED: &str = "ref_multi_hardlink_rejected";
pub const REASON_PATH_ESCAPE: &str = "path_escape";
pub const REASON_FILE_NOT_FOUND: &str = "file_not_found";
pub const REASON_FILE_UNREADABLE: &str = "file_unreadable";
pub const REASON_REF_TOO_LARGE: &str = "ref_too_large";
pub const REASON_REF_BINARY_OR_NON_UTF8: &str = "ref_binary_or_non_utf8";
pub const REASON_SOURCE_BUDGET_EXCEEDED: &str = "source_budget_exceeded";
pub const REASON_LINE_RANGE_OUT_OF_BOUNDS: &str = "line_range_out_of_bounds";
pub const REASON_ZERO_EXTRACTED_ITEMS: &str = "zero_extracted_items";
pub const REASON_ITEMS_UNGROUNDED: &str = "items_ungrounded";
pub const REASON_REJECTED_CLAIM_MATCH: &str = "rejected_claim_match";

const AM_CONTEXT_DIR: &str = ".am-context";

const ALLOWED_ROLES: [&str; 3] = ["orchestrator", "worker", "reviewer"];

const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

const ASCII_UNITS: [&str; 28] = [
    "bytes", "byte", "kib", "mib", "gib", "tib", "kb", "mb", "gb", "tb", "ms", "sec", "secs",
    "second", "seconds", "min", "mins", "minute", "minutes", "hour", "hours", "hr", "hrs", "day",
    "days", "px", "chars", "lines",
];

/// Longest-first Chinese counting quantifiers (§2.3 item 4).
const COUNT_QUANTIFIERS: [&str; 8] = ["方面", "个", "项", "条", "类", "点", "步", "种"];

// ---------------------------------------------------------------------------
// Public options, error & report types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct TcfAuditOptions {
    pub tcf_paths: Vec<PathBuf>,
    pub tcf_root: PathBuf,
    pub workspace: Option<PathBuf>,
    pub learning_root: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TcfError {
    pub code: &'static str,
    pub message: String,
}

impl TcfError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_usage(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_USAGE, message)
    }
}

impl std::fmt::Display for TcfError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for TcfError {}

#[derive(Debug, Clone, Serialize)]
pub struct TcfUngroundedItem {
    pub kind: &'static str,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TcfRefReport {
    pub raw: String,
    pub kind: &'static str,
    pub status: &'static str,
    pub error_code: Option<&'static str>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TcfFactReport {
    pub line: usize,
    pub claim: String,
    pub status: &'static str,
    pub failure_reasons: Vec<&'static str>,
    pub refs: Vec<TcfRefReport>,
    pub items_checked: usize,
    pub ungrounded_items: Vec<TcfUngroundedItem>,
    pub rejected_matches: Vec<RejectedMatch>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TcfWarning {
    pub kind: &'static str,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TcfFileReport {
    pub path: String,
    pub tcf_sha256: String,
    pub task_id: String,
    pub actor_id: String,
    pub role: String,
    pub bytes: usize,
    pub facts: Vec<TcfFactReport>,
    pub warnings: Vec<TcfWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TcfReport {
    pub ok: bool,
    pub command: &'static str,
    pub schema_version: u32,
    pub verifies: &'static str,
    pub generated_at: String,
    pub elapsed_ms: u64,
    pub files_checked: usize,
    pub facts_checked: usize,
    pub facts_passed: usize,
    pub facts_failed: usize,
    pub unreferenced_facts: usize,
    pub zero_extracted_facts: usize,
    pub rejected_exact_facts: usize,
    pub refs_checked: usize,
    pub refs_failed: usize,
    pub items_checked: usize,
    pub items_ungrounded: usize,
    pub files: Vec<TcfFileReport>,
    pub cost: crate::cost::Cost,
}

impl TcfReport {
    pub fn exit_code(&self) -> u8 {
        if self.ok {
            0
        } else {
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Strict CLI parsing (§2.1)
// ---------------------------------------------------------------------------

fn require_flag_value<'a>(
    args: &'a [String],
    index: usize,
    flag: &str,
) -> Result<&'a str, TcfError> {
    let value = args
        .get(index + 1)
        .ok_or_else(|| TcfError::invalid_usage(format!("{flag} requires a value")))?;
    if value.is_empty() {
        return Err(TcfError::invalid_usage(format!(
            "{flag} value must not be empty"
        )));
    }
    if value.starts_with('-') {
        return Err(TcfError::invalid_usage(format!(
            "{flag} requires a value, got option-like token {value:?}"
        )));
    }
    Ok(value.as_str())
}

/// Parse `audit-tcf` arguments against the strict whitelist (§2.1).
pub fn parse_cli_args(args: &[String]) -> Result<TcfAuditOptions, TcfError> {
    let mut tcf_paths: Vec<PathBuf> = Vec::new();
    let mut tcf_root: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut learning_root: Option<PathBuf> = None;
    let mut saw_json = false;

    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        match token {
            "--tcf" => {
                let value = require_flag_value(args, i, "--tcf")?;
                tcf_paths.push(PathBuf::from(value));
                i += 2;
            }
            "--tcf-root" => {
                if tcf_root.is_some() {
                    return Err(TcfError::invalid_usage(
                        "--tcf-root may only be specified once",
                    ));
                }
                let value = require_flag_value(args, i, "--tcf-root")?;
                tcf_root = Some(PathBuf::from(value));
                i += 2;
            }
            "--workspace" => {
                if workspace.is_some() {
                    return Err(TcfError::invalid_usage(
                        "--workspace may only be specified once",
                    ));
                }
                let value = require_flag_value(args, i, "--workspace")?;
                workspace = Some(PathBuf::from(value));
                i += 2;
            }
            "--learning-root" => {
                if learning_root.is_some() {
                    return Err(TcfError::invalid_usage(
                        "--learning-root may only be specified once",
                    ));
                }
                let value = require_flag_value(args, i, "--learning-root")?;
                learning_root = Some(PathBuf::from(value));
                i += 2;
            }
            "--json" => {
                if saw_json {
                    return Err(TcfError::invalid_usage("--json may only be specified once"));
                }
                saw_json = true;
                i += 1;
            }
            other => {
                return Err(TcfError::invalid_usage(format!(
                    "unknown or unexpected argument {other:?}"
                )));
            }
        }
    }

    if tcf_paths.is_empty() {
        return Err(TcfError::invalid_usage(
            "audit-tcf requires at least one --tcf <path>",
        ));
    }
    if tcf_paths.len() > MAX_TCF_INPUTS {
        return Err(TcfError::invalid_usage(format!(
            "audit-tcf accepts at most {MAX_TCF_INPUTS} --tcf inputs, got {}",
            tcf_paths.len()
        )));
    }
    let tcf_root =
        tcf_root.ok_or_else(|| TcfError::invalid_usage("audit-tcf requires --tcf-root <dir>"))?;

    Ok(TcfAuditOptions {
        tcf_paths,
        tcf_root,
        workspace,
        learning_root,
    })
}

// ---------------------------------------------------------------------------
// OS handle-bound opening, parent-handle traversal & identity checks (§2.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum FileIdentity {
    #[cfg(windows)]
    Windows {
        volume_serial: u64,
        file_id_128: [u8; 16],
    },
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
}

struct OpenedFile {
    file: File,
    final_path: PathBuf,
    identity: FileIdentity,
    nlink: u64,
}

#[derive(Debug)]
enum OpenHandleError {
    NotFound,
    PathEscape(String),
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawHandleInspection {
    file_id: FileIdentity,
    nlink: u64,
    final_path: PathBuf,
    mtime_token: Option<(i64, u32)>,
}

fn check_evidence_nlink(nlink: u64) -> Result<(), &'static str> {
    match nlink {
        1 => Ok(()),
        0 => Err(REASON_PATH_ESCAPE),
        _ => Err(REASON_REF_MULTI_HARDLINK_REJECTED),
    }
}

/// Zero-extend a native `statfs.f_type` word to `u64` (prevents 32-bit sign
/// extension of high-bit Linux magic numbers such as Btrfs `0x9123_683e` or
/// EROFS `0xe0f5_e1e2`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_statfs_magic_from_raw(raw: usize) -> u64 {
    raw as u64
}

/// Zero-extend a 32-bit signed `statfs.f_type` value (C `long` on 32-bit
/// Linux) to `u64` without sign extension.
#[cfg_attr(not(test), allow(dead_code))]
fn linux_statfs_magic_from_raw32(raw: i32) -> u64 {
    u64::from(raw as u32)
}

/// Linux `fstatfs::f_type` allowlist for local/regular filesystems whose
/// `st_size` reliably reflects readable byte length.
///
/// Includes `OVERLAYFS_SUPER_MAGIC` (`0x794c_7630`), the standard Linux
/// container filesystem for `/tmp` and workspaces (the Linux kernel prohibits
/// procfs/sysfs layers in overlayfs mounts). Strictly excludes FUSE, procfs,
/// sysfs, debugfs, tracefs, network, and unknown filesystems.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_trusted_linux_fs_magic(f_type: u64) -> bool {
    matches!(
        f_type,
        0x0000_ef53 // EXT2 / EXT3 / EXT4
            | 0x5846_5342 // XFS
            | 0x9123_683e // BTRFS
            | 0x794c_7630 // OVERLAYFS_SUPER_MAGIC
            | 0x0102_1994 // TMPFS
            | 0x8584_58f6 // RAMFS
            | 0x2fc1_2fc1 // ZFS
            | 0xf2f5_2010 // F2FS
            | 0x3153_464a // JFS
            | 0x5265_4973 // REISERFS
            | 0x0000_4d44 // MSDOS / VFAT
            | 0x2011_bab0 // EXFAT
            | 0x7366_746e // NTFS3
            | 0x5346_544e // NTFS_SB
            | 0x0000_482b // HFSPLUS
            | 0xe0f5_e1e2 // EROFS
            | 0x7371_7368 // SQUASHFS
            | 0xca45_1a4e // BCACHEFS
            | 0x0000_3434 // NILFS
    )
}

#[cfg(windows)]
mod platform {
    use super::{
        strip_root_segments, FileIdentity, OpenHandleError, OpenedFile, RawHandleInspection,
        TcfError, ERR_INVALID_USAGE, ERR_TCF_INVALID_LAYOUT,
    };
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr;

    type Handle = isize;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct ByHandleFileInformation {
        attributes: u32,
        creation: FileTime,
        access: FileTime,
        write: FileTime,
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    const FILE_ID_INFO_CLASS: i32 = 18;

    /// At or above this many characters a plain Win32 path stops working, so
    /// the `\\?\` extended-length prefix must survive any stripping.
    const MAX_PATH_STRIPPABLE_CHARS: usize = 248;

    #[repr(C)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: Handle,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[repr(C)]
    struct IoStatusBlock {
        status_or_ptr: usize,
        information: usize,
    }

    #[link(name = "kernel32")]
    #[allow(clashing_extern_declarations)]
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
        fn GetFileType(handle: Handle) -> u32;
        fn GetFileInformationByHandle(handle: Handle, info: *mut ByHandleFileInformation) -> i32;
        fn GetFileInformationByHandleEx(
            file: Handle,
            info_class: i32,
            buffer: *mut c_void,
            buffer_size: u32,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            handle: *mut c_void,
            buffer: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
        fn GetVolumeInformationByHandleW(
            file: Handle,
            volume_name_buffer: *mut u16,
            volume_name_size: u32,
            volume_serial_number: *mut u32,
            maximum_component_length: *mut u32,
            file_system_flags: *mut u32,
            file_system_name_buffer: *mut u16,
            file_system_name_size: u32,
        ) -> i32;
        fn GetLastError() -> u32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtCreateFile(
            file_handle: *mut Handle,
            desired_access: u32,
            object_attributes: *mut ObjectAttributes,
            io_status_block: *mut IoStatusBlock,
            allocation_size: *mut i64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *mut c_void,
            ea_length: u32,
        ) -> i32;
    }

    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_TRAVERSE: u32 = 0x0000_0020;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_GENERIC_READ: u32 = 0x0012_0089;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_TYPE_DISK: u32 = 1;
    const VOLUME_NAME_DOS: u32 = 0x0;
    const VOLUME_NAME_GUID: u32 = 0x1;
    const GETFINALPATH_MAX_WCHARS: u32 = 32_767;
    const INVALID_HANDLE: Handle = -1;

    // NT native constants for NtCreateFile relative to an open directory handle.
    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    const FILE_OPEN: u32 = 0x0000_0001;
    const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
    const STATUS_OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
    const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
    const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;

    pub(super) struct OwnedDirHandle(Handle);

    impl OwnedDirHandle {
        pub(super) fn raw(&self) -> Handle {
            self.0
        }
    }

    impl Drop for OwnedDirHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn wide_nul(path: &Path) -> Vec<u16> {
        let mut out: Vec<u16> = path.as_os_str().encode_wide().collect();
        out.push(0);
        out
    }

    pub(super) struct ShmPinHandle(Handle);

    impl Drop for ShmPinHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// Pin an existing, regular, non-reparse `-shm` file with `OPEN_EXISTING`
    /// and SQLite's own share mode (`FILE_SHARE_READ | FILE_SHARE_WRITE`,
    /// omitting `FILE_SHARE_DELETE`). While this handle is held across
    /// SQLite's `xShmMap`, NTFS forbids deleting or renaming the `-shm` file,
    /// guaranteeing that SQLite 3.54.1's `winHandleOpen(..., OPEN_ALWAYS)` can
    /// ONLY open the pre-existing `-shm` read-only and can NEVER create a new
    /// `-shm` file on disk (`FIN-F14`).
    pub(super) fn pin_existing_readonly_shm(wide_path: &[u16]) -> Option<ShmPinHandle> {
        let handle = unsafe {
            CreateFileW(
                wide_path.as_ptr(),
                FILE_GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                0,
            )
        };
        if handle == 0 || handle == INVALID_HANDLE {
            return None;
        }
        let pin = ShmPinHandle(handle);
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return None;
        }
        let mut info = ByHandleFileInformation::default();
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return None;
        }
        if info.attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return None;
        }
        Some(pin)
    }

    pub(super) fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub(super) fn has_trusted_metadata_size(file: &File) -> bool {
        let handle = file.as_raw_handle() as Handle;
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return false;
        }
        let mut fs_buf = [0u16; 64];
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        if ok == 0 {
            return false;
        }
        let nul = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
        let fs_name = String::from_utf16_lossy(&fs_buf[..nul]);
        matches!(
            fs_name.to_ascii_uppercase().as_str(),
            "NTFS" | "REFS" | "FAT" | "FAT32" | "EXFAT"
        )
    }

    /// Resolve collision-free 128-bit Windows file identity via
    /// `GetFileInformationByHandleEx(FileIdInfo)`. Strictly fails closed on
    /// error — never falls back to 64-bit `BY_HANDLE_FILE_INFORMATION` indices
    /// (which Microsoft documents can collide on ReFS).
    fn handle_file_id_128(handle: Handle) -> Result<FileIdentity, OpenHandleError> {
        let mut info = FileIdInfo {
            volume_serial_number: 0,
            file_id: [0u8; 16],
        };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FILE_ID_INFO_CLASS,
                (&mut info as *mut FileIdInfo).cast::<c_void>(),
                std::mem::size_of::<FileIdInfo>() as u32,
            )
        };
        if ok == 0 {
            return Err(OpenHandleError::Io(format!(
                "GetFileInformationByHandleEx(FileIdInfo) failed with Win32 error {}",
                unsafe { GetLastError() }
            )));
        }
        Ok(FileIdentity::Windows {
            volume_serial: info.volume_serial_number,
            file_id_128: info.file_id,
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn file_identity_of(file: &File) -> Option<FileIdentity> {
        handle_file_id_128(file.as_raw_handle() as Handle).ok()
    }

    pub(super) fn inspect_raw_win32_handle(
        raw_handle: Handle,
    ) -> Result<RawHandleInspection, OpenHandleError> {
        let file_id = handle_file_id_128(raw_handle)?;
        let info = handle_info(raw_handle)?;
        let nlink = u64::from(info.links);
        let final_path = strip_dos_verbatim(final_path_by_handle_with_flags(
            raw_handle,
            VOLUME_NAME_DOS,
        )?);
        let mtime_token = Some((i64::from(info.write.high), info.write.low));
        Ok(RawHandleInspection {
            file_id,
            nlink,
            final_path,
            mtime_token,
        })
    }

    fn strip_dos_verbatim(raw: PathBuf) -> PathBuf {
        let text = raw.to_string_lossy();
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{unc}"))
        } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
            // Extended-length form is load-bearing near the MAX_PATH ceiling:
            // a `learning.db` at 248+ characters cannot be re-opened, stat'ed
            // or compared once the `\\?\` prefix is gone, so it stays.
            if stripped.chars().count() >= MAX_PATH_STRIPPABLE_CHARS {
                raw
            } else {
                PathBuf::from(stripped)
            }
        } else {
            raw
        }
    }

    #[cfg(test)]
    mod verbatim_path_tests {
        use super::*;

        #[test]
        fn short_verbatim_paths_are_still_stripped() {
            assert_eq!(
                strip_dos_verbatim(PathBuf::from(r"\\?\C:\x\learning.db")),
                PathBuf::from(r"C:\x\learning.db")
            );
            assert_eq!(
                strip_dos_verbatim(PathBuf::from(r"C:\x\learning.db")),
                PathBuf::from(r"C:\x\learning.db")
            );
        }

        #[test]
        fn paths_at_the_max_path_ceiling_keep_the_verbatim_prefix() {
            // Exactly 248 stripped characters: the ceiling where the plain
            // form stops working.
            let stripped = format!(r"C:\{}", "segment".repeat(35));
            assert_eq!(stripped.chars().count(), MAX_PATH_STRIPPABLE_CHARS);
            let raw = PathBuf::from(format!(r"\\?\{stripped}"));
            assert_eq!(strip_dos_verbatim(raw.clone()), raw);

            // Well past the ceiling the prefix must survive untouched.
            let deep = format!(r"C:\{}", "segment".repeat(60));
            let raw = PathBuf::from(format!(r"\\?\{deep}"));
            assert_eq!(strip_dos_verbatim(raw.clone()), raw);
        }
    }

    fn handle_info(handle: Handle) -> Result<ByHandleFileInformation, OpenHandleError> {
        let mut info = ByHandleFileInformation {
            attributes: 0,
            creation: FileTime { low: 0, high: 0 },
            access: FileTime { low: 0, high: 0 },
            write: FileTime { low: 0, high: 0 },
            volume: 0,
            size_high: 0,
            size_low: 0,
            links: 0,
            index_high: 0,
            index_low: 0,
        };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(OpenHandleError::Io(format!(
                "GetFileInformationByHandle failed (win32={code})"
            )));
        }
        Ok(info)
    }

    fn final_path_by_handle_with_flags(
        handle: Handle,
        flags: u32,
    ) -> Result<PathBuf, OpenHandleError> {
        unsafe {
            let raw = handle as *mut c_void;
            let needed = GetFinalPathNameByHandleW(raw, std::ptr::null_mut(), 0, flags);
            if needed == 0 {
                return Err(OpenHandleError::Io(format!(
                    "GetFinalPathNameByHandleW failed (err={})",
                    GetLastError()
                )));
            }
            if needed > GETFINALPATH_MAX_WCHARS {
                return Err(OpenHandleError::PathEscape("final path too long".into()));
            }
            let mut buffer = vec![0u16; needed as usize];
            let written = GetFinalPathNameByHandleW(raw, buffer.as_mut_ptr(), needed, flags);
            if written == 0 || written > needed {
                return Err(OpenHandleError::Io(format!(
                    "GetFinalPathNameByHandleW failed (written={written}, err={})",
                    GetLastError()
                )));
            }
            buffer.truncate(written as usize);
            Ok(PathBuf::from(String::from_utf16_lossy(&buffer)))
        }
    }

    fn final_path_by_handle(handle: Handle) -> Result<PathBuf, OpenHandleError> {
        final_path_by_handle_with_flags(handle, VOLUME_NAME_GUID)
    }

    pub(super) fn open_root_dir_handle(
        path: &Path,
        reject_reparse: bool,
        flag: &str,
    ) -> Result<(OwnedDirHandle, PathBuf), TcfError> {
        let name = wide_nul(path);
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if reject_reparse {
            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
        }
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                flags,
                0,
            )
        };
        if handle == INVALID_HANDLE || handle == 0 {
            let err = unsafe { GetLastError() };
            return Err(TcfError::new(
                ERR_INVALID_USAGE,
                format!(
                    "cannot open {flag} directory {} for handle inspection (win32={err})",
                    path.display()
                ),
            ));
        }
        let owned = OwnedDirHandle(handle);
        let info = handle_info(owned.raw()).map_err(|error| {
            TcfError::new(
                ERR_INVALID_USAGE,
                format!(
                    "cannot inspect {flag} directory {}: {error:?}",
                    path.display()
                ),
            )
        })?;
        if reject_reparse && (info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0) {
            return Err(TcfError::new(
                ERR_TCF_INVALID_LAYOUT,
                format!(
                    "{flag} {} must not be a symlink or Windows reparse point",
                    path.display()
                ),
            ));
        }
        if info.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(TcfError::new(
                ERR_INVALID_USAGE,
                format!("{flag} {} is not a directory", path.display()),
            ));
        }
        let final_path = final_path_by_handle(owned.raw()).map_err(|error| {
            TcfError::new(
                ERR_INVALID_USAGE,
                format!(
                    "cannot resolve final path of {flag} {}: {error:?}",
                    path.display()
                ),
            )
        })?;
        Ok((owned, final_path))
    }

    fn nt_open_relative(
        parent_handle: Handle,
        segment: &str,
        desired_access: u32,
        create_options: u32,
    ) -> Result<Handle, OpenHandleError> {
        let utf16: Vec<u16> = segment.encode_utf16().collect();
        let byte_len = utf16.len().checked_mul(2).ok_or_else(|| {
            OpenHandleError::PathEscape("path segment UTF-16 length overflow".into())
        })?;
        if byte_len == 0 || byte_len > usize::from(u16::MAX) {
            return Err(OpenHandleError::PathEscape(
                "invalid path segment length".into(),
            ));
        }
        let unicode_name = UnicodeString {
            length: byte_len as u16,
            maximum_length: byte_len as u16,
            buffer: utf16.as_ptr(),
        };
        let mut obj_attrs = ObjectAttributes {
            length: std::mem::size_of::<ObjectAttributes>() as u32,
            root_directory: parent_handle,
            object_name: &unicode_name,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut io_status = IoStatusBlock {
            status_or_ptr: 0,
            information: 0,
        };
        let mut handle: Handle = 0;
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                desired_access,
                &mut obj_attrs,
                &mut io_status,
                std::ptr::null_mut(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_OPEN,
                create_options,
                std::ptr::null_mut(),
                0,
            )
        };
        if status < 0 {
            let code = status as u32;
            return Err(match code {
                STATUS_OBJECT_NAME_NOT_FOUND
                | STATUS_OBJECT_PATH_NOT_FOUND
                | STATUS_NOT_A_DIRECTORY => OpenHandleError::NotFound,
                STATUS_FILE_IS_A_DIRECTORY => {
                    OpenHandleError::PathEscape("target is a directory, not a regular file".into())
                }
                other => {
                    OpenHandleError::Io(format!("NtCreateFile failed (ntstatus=0x{other:08x})"))
                }
            });
        }
        if handle == 0 || handle == INVALID_HANDLE {
            return Err(OpenHandleError::Io(
                "NtCreateFile returned null handle".into(),
            ));
        }
        Ok(handle)
    }

    pub(super) fn open_relative_under_root(
        root_handle: &OwnedDirHandle,
        root_final: &Path,
        segments: &[String],
    ) -> Result<OpenedFile, OpenHandleError> {
        if segments.is_empty() {
            return Err(OpenHandleError::PathEscape("empty relative path".into()));
        }
        let mut held_dir: Option<OwnedDirHandle> = None;
        let mut parent_final = root_final.to_path_buf();

        for seg in &segments[..segments.len() - 1] {
            let parent_raw = held_dir
                .as_ref()
                .map_or_else(|| root_handle.raw(), OwnedDirHandle::raw);
            let dir_raw = nt_open_relative(
                parent_raw,
                seg,
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            )?;
            let dir_owned = OwnedDirHandle(dir_raw);
            let info = handle_info(dir_owned.raw())?;
            if info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(OpenHandleError::PathEscape(format!(
                    "reparse point encountered at segment {seg:?}"
                )));
            }
            if info.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                return Err(OpenHandleError::NotFound);
            }
            let dir_final = final_path_by_handle(dir_owned.raw())?;
            match strip_root_segments(&parent_final, &dir_final) {
                Some(step) if step.len() == 1 => {}
                _ => {
                    return Err(OpenHandleError::PathEscape(format!(
                        "directory segment {seg:?} resolved outside parent handle"
                    )));
                }
            }
            parent_final = dir_final;
            held_dir = Some(dir_owned);
        }

        let last = segments.last().expect("non-empty checked above");
        let parent_raw = held_dir
            .as_ref()
            .map_or_else(|| root_handle.raw(), OwnedDirHandle::raw);
        let file_raw = nt_open_relative(
            parent_raw,
            last,
            FILE_GENERIC_READ,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        )?;
        let file = unsafe { File::from_raw_handle(file_raw as *mut c_void) };
        let handle = file.as_raw_handle() as Handle;

        let file_type = unsafe { GetFileType(handle) };
        if file_type != FILE_TYPE_DISK {
            return Err(OpenHandleError::PathEscape(format!(
                "non-disk file type {file_type}"
            )));
        }

        let info = handle_info(handle)?;
        if info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(OpenHandleError::PathEscape(
                "target is a Windows reparse point".into(),
            ));
        }
        if info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(OpenHandleError::PathEscape(
                "target is a directory, not a regular file".into(),
            ));
        }
        let final_path = final_path_by_handle(handle)?;
        match strip_root_segments(&parent_final, &final_path) {
            Some(step) if step.len() == 1 => {}
            _ => {
                return Err(OpenHandleError::PathEscape(
                    "opened file resolved outside parent directory handle".into(),
                ));
            }
        }
        let identity = handle_file_id_128(handle)?;
        Ok(OpenedFile {
            file,
            final_path,
            identity,
            nlink: u64::from(info.links),
        })
    }
}

#[cfg(unix)]
mod platform {
    use super::{
        FileIdentity, OpenHandleError, OpenedFile, TcfError, ERR_INVALID_USAGE, ERR_IO_ERROR,
        ERR_TCF_INVALID_LAYOUT,
    };
    #[cfg(target_os = "macos")]
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
    use std::path::{Path, PathBuf};

    pub(super) const O_RDONLY: i32 = 0;
    pub(super) const O_ACCMODE: i32 = 0x3;

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    pub(super) const O_NONBLOCK: i32 = 0x0004;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    pub(super) const O_CREAT: i32 = 0x0200;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    pub(super) const O_TRUNC: i32 = 0x0400;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    pub(super) const O_NOFOLLOW: i32 = 0x0100;
    #[cfg(target_os = "macos")]
    const O_DIRECTORY: i32 = 0x0010_0000;
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    const O_DIRECTORY: i32 = 0x0002_0000;
    #[cfg(target_os = "netbsd")]
    const O_DIRECTORY: i32 = 0x0020_0000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: i32 = 0x0100_0000;
    #[cfg(target_os = "freebsd")]
    const O_CLOEXEC: i32 = 0x0010_0000;
    #[cfg(target_os = "openbsd")]
    const O_CLOEXEC: i32 = 0x0001_0000;
    #[cfg(target_os = "netbsd")]
    const O_CLOEXEC: i32 = 0x0040_0000;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    const ELOOP: i32 = 62;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    const ENOTDIR: i32 = 20;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    const EISDIR: i32 = 21;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    const ENOENT: i32 = 2;

    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    pub(super) const O_CREAT: i32 = 0x0100;
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    pub(super) const O_CREAT: i32 = 0x0200;
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    pub(super) const O_CREAT: i32 = 0o100;

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    pub(super) const O_TRUNC: i32 = 0x0400;
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "sparc", target_arch = "sparc64"))
    ))]
    pub(super) const O_TRUNC: i32 = 0o1000;

    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    pub(super) const O_NONBLOCK: i32 = 0x0080;
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    pub(super) const O_NONBLOCK: i32 = 0x4000;
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    pub(super) const O_NONBLOCK: i32 = 0o4000;

    #[cfg(target_os = "linux")]
    const O_CLOEXEC: i32 = 0o2000000;
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    const O_DIRECTORY: i32 = 0o40000;
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    const O_DIRECTORY: i32 = 0o200000;
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    pub(super) const O_NOFOLLOW: i32 = 0o100000;
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    pub(super) const O_NOFOLLOW: i32 = 0o400000;
    #[cfg(target_os = "linux")]
    const ELOOP: i32 = 40;
    #[cfg(target_os = "linux")]
    const ENOTDIR: i32 = 20;
    #[cfg(target_os = "linux")]
    const EISDIR: i32 = 21;
    #[cfg(target_os = "linux")]
    const ENOENT: i32 = 2;

    #[cfg(target_os = "macos")]
    const F_GETPATH: i32 = 50;

    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct LinuxStatFs {
        /// `unsigned long` / `long` word (`usize` matches C `long` size and
        /// alignment on both 32-bit and 64-bit Linux while always zero-extending).
        f_type: usize,
        _pad: [u8; 256],
    }

    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct MacOsStatFs {
        f_bsize: u32,
        f_iosize: i32,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_fsid: [i32; 2],
        f_owner: u32,
        f_type: u32,
        f_flags: u32,
        f_fssubtype: u32,
        f_fstypename: [u8; 16],
        f_mntonname: [u8; 1024],
        f_mntfromname: [u8; 1024],
        f_flags_ext: u32,
        f_reserved: [u32; 7],
    }

    extern "C" {
        fn open(path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
        fn openat(dirfd: i32, path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
        fn readlinkat(
            dirfd: i32,
            path: *const std::ffi::c_char,
            buf: *mut u8,
            bufsiz: usize,
        ) -> isize;
        fn close(fd: i32) -> i32;
        #[cfg(target_os = "macos")]
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        #[cfg(target_os = "linux")]
        fn fstatfs(fd: i32, buf: *mut LinuxStatFs) -> i32;
        #[cfg(target_os = "macos")]
        #[cfg_attr(target_arch = "x86_64", link_name = "fstatfs$INODE64")]
        fn fstatfs(fd: i32, buf: *mut MacOsStatFs) -> i32;
    }

    pub(super) struct OwnedDirHandle(RawFd);

    impl OwnedDirHandle {
        pub(super) fn raw(&self) -> RawFd {
            self.0
        }
    }

    impl Drop for OwnedDirHandle {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    close(self.0);
                }
            }
        }
    }

    pub(super) unsafe fn close_raw_fd(fd: RawFd) {
        let _ = close(fd);
    }

    pub(super) fn is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
        false
    }

    pub(super) fn has_trusted_metadata_size(file: &File) -> bool {
        #[cfg(target_os = "linux")]
        {
            let mut st = LinuxStatFs {
                f_type: 0,
                _pad: [0u8; 256],
            };
            let rc = unsafe { fstatfs(file.as_raw_fd(), &mut st) };
            if rc != 0 {
                return false;
            }
            super::is_trusted_linux_fs_magic(super::linux_statfs_magic_from_raw(st.f_type))
        }
        #[cfg(target_os = "macos")]
        {
            let mut st: MacOsStatFs = unsafe { std::mem::zeroed() };
            let rc = unsafe { fstatfs(file.as_raw_fd(), &mut st) };
            if rc != 0 {
                return false;
            }
            let nul = st
                .f_fstypename
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(st.f_fstypename.len());
            let Ok(fs_name) = std::str::from_utf8(&st.f_fstypename[..nul]) else {
                return false;
            };
            matches!(
                fs_name.to_ascii_lowercase().as_str(),
                "apfs" | "hfs" | "msdos" | "exfat" | "ufs"
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = file;
            false
        }
    }

    /// Inspect an OS file descriptor borrowed from SQLite's `"unix"` VFS
    /// without ever closing it (`ManuallyDrop` preserves POSIX `fcntl` locks).
    pub(super) fn inspect_borrowed_unix_fd(
        fd: RawFd,
    ) -> Result<super::RawHandleInspection, String> {
        let borrowed = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        let meta = borrowed
            .metadata()
            .map_err(|error| format!("fstat(sqlite_fd) failed: {error}"))?;
        if !meta.is_file() {
            return Err("SQLite main DB fd is not a regular file".into());
        }
        let file_id = FileIdentity::Unix {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        let nlink = meta.nlink();
        let mtime_token = Some((meta.mtime(), meta.mtime_nsec() as u32));
        let final_path = fd_final_path(fd)
            .map_err(|error| format!("fd_final_path(sqlite_fd) failed: {error:?}"))?;
        Ok(super::RawHandleInspection {
            file_id,
            nlink,
            final_path,
            mtime_token,
        })
    }

    #[cfg(target_os = "linux")]
    fn fd_metadata(fd: RawFd) -> std::io::Result<std::fs::Metadata> {
        let borrowed = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        borrowed.metadata()
    }

    /// Detect whether `(parent_fd, c_name)` is a symbolic link (`S_IFLNK`)
    /// relative to the already-open parent directory fd, without following it.
    ///
    /// Uses POSIX `readlinkat` rather than a hand-rolled `struct stat` so the
    /// ABI is identical across every Unix OS/architecture without needing
    /// `libc`: `readlinkat` succeeds (`>= 0`) iff the entry is a symlink (even
    /// if dangling) and fails with `EINVAL` for non-symlinks / `ENOENT` if
    /// absent.
    fn is_symlink_at(parent_fd: RawFd, c_name: &CString) -> bool {
        let mut probe = [0u8; 1];
        let rc = unsafe { readlinkat(parent_fd, c_name.as_ptr(), probe.as_mut_ptr(), probe.len()) };
        rc >= 0
    }

    /// Resolve the real canonical path of an already-open file descriptor.
    ///
    /// Strictly fail-closed: never falls back to a caller-joined path string.
    /// On Linux, deleted handles are detected via `fstat(fd)` `st_nlink == 0`
    /// rather than matching a literal `" (deleted)"` filename suffix.
    fn fd_final_path(fd: RawFd) -> Result<PathBuf, OpenHandleError> {
        #[cfg(target_os = "linux")]
        {
            let link = fs::read_link(format!("/proc/self/fd/{fd}"))
                .map_err(|error| OpenHandleError::Io(format!("/proc/self/fd/{fd}: {error}")))?;
            let meta = fd_metadata(fd)
                .map_err(|error| OpenHandleError::Io(format!("fstat(fd={fd}): {error}")))?;
            if meta.nlink() == 0 {
                return Err(OpenHandleError::PathEscape(
                    "opened handle refers to an unlinked/deleted inode (st_nlink == 0)".into(),
                ));
            }
            Ok(link)
        }
        #[cfg(target_os = "macos")]
        {
            let mut buf = vec![0u8; 4096];
            let rc = unsafe { fcntl(fd, F_GETPATH, buf.as_mut_ptr()) };
            if rc < 0 {
                return Err(OpenHandleError::Io(
                    std::io::Error::last_os_error().to_string(),
                ));
            }
            let Some(nul) = buf.iter().position(|b| *b == 0) else {
                return Err(OpenHandleError::Io(
                    "fcntl(F_GETPATH) returned unterminated path".into(),
                ));
            };
            let cstr = CStr::from_bytes_with_nul(&buf[..=nul])
                .map_err(|error| OpenHandleError::Io(error.to_string()))?;
            let path = PathBuf::from(cstr.to_string_lossy().into_owned());
            if path.as_os_str().is_empty() {
                return Err(OpenHandleError::Io(
                    "fcntl(F_GETPATH) returned empty path".into(),
                ));
            }
            Ok(path)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = fd;
            Err(OpenHandleError::Io(
                "handle-bound final path verification is unsupported on this Unix platform".into(),
            ))
        }
    }

    pub(super) fn open_root_dir_handle(
        path: &Path,
        reject_reparse: bool,
        flag: &str,
    ) -> Result<(OwnedDirHandle, PathBuf), TcfError> {
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            TcfError::new(
                ERR_INVALID_USAGE,
                format!("{flag} path contains interior NUL byte"),
            )
        })?;
        let mut flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
        if reject_reparse {
            flags |= O_NOFOLLOW;
        }
        let fd = unsafe { open(c_path.as_ptr(), flags) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if reject_reparse
                && (err.raw_os_error() == Some(ELOOP)
                    || fs::symlink_metadata(path)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false))
            {
                return Err(TcfError::new(
                    ERR_TCF_INVALID_LAYOUT,
                    format!("{flag} {} must not be a symbolic link", path.display()),
                ));
            }
            return Err(TcfError::new(
                ERR_INVALID_USAGE,
                format!("cannot open {flag} directory {}: {err}", path.display()),
            ));
        }
        let owned = OwnedDirHandle(fd);
        let final_path = fd_final_path(owned.raw()).map_err(|error| {
            TcfError::new(
                ERR_IO_ERROR,
                format!(
                    "cannot verify handle final path for {flag} {}: {error:?}",
                    path.display()
                ),
            )
        })?;
        Ok((owned, final_path))
    }

    pub(super) fn open_relative_under_root(
        root_handle: &OwnedDirHandle,
        _root_final: &Path,
        segments: &[String],
    ) -> Result<OpenedFile, OpenHandleError> {
        if segments.is_empty() {
            return Err(OpenHandleError::PathEscape("empty relative path".into()));
        }
        let mut held_dir: Option<OwnedDirHandle> = None;

        for seg in &segments[..segments.len() - 1] {
            let c_seg = CString::new(seg.as_bytes())
                .map_err(|_| OpenHandleError::PathEscape("segment contains NUL".into()))?;
            let parent_fd = held_dir
                .as_ref()
                .map_or_else(|| root_handle.raw(), OwnedDirHandle::raw);
            let next_fd = unsafe {
                openat(
                    parent_fd,
                    c_seg.as_ptr(),
                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
                )
            };
            if next_fd < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ELOOP) || is_symlink_at(parent_fd, &c_seg) {
                    return Err(OpenHandleError::PathEscape(format!(
                        "symlink encountered at {seg:?}"
                    )));
                }
                return Err(match err.raw_os_error() {
                    Some(ENOENT) | Some(ENOTDIR) => OpenHandleError::NotFound,
                    _ => OpenHandleError::Io(err.to_string()),
                });
            }
            held_dir = Some(OwnedDirHandle(next_fd));
        }

        let last = segments.last().expect("non-empty checked above");
        let c_last = CString::new(last.as_bytes())
            .map_err(|_| OpenHandleError::PathEscape("filename contains NUL".into()))?;
        let parent_fd = held_dir
            .as_ref()
            .map_or_else(|| root_handle.raw(), OwnedDirHandle::raw);
        let fd = unsafe {
            openat(
                parent_fd,
                c_last.as_ptr(),
                O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ELOOP) || is_symlink_at(parent_fd, &c_last) {
                return Err(OpenHandleError::PathEscape(
                    "target is a symbolic link".into(),
                ));
            }
            return Err(match err.raw_os_error() {
                Some(ENOENT) | Some(ENOTDIR) => OpenHandleError::NotFound,
                Some(EISDIR) => {
                    OpenHandleError::PathEscape("target is a directory, not a regular file".into())
                }
                _ => OpenHandleError::Io(err.to_string()),
            });
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file
            .metadata()
            .map_err(|error| OpenHandleError::Io(error.to_string()))?;
        if !meta.is_file() {
            return Err(OpenHandleError::PathEscape(
                "target is not a regular file".into(),
            ));
        }
        let final_path = fd_final_path(file.as_raw_fd())?;
        Ok(OpenedFile {
            file,
            final_path,
            identity: FileIdentity::Unix {
                dev: meta.dev(),
                ino: meta.ino(),
            },
            nlink: meta.nlink(),
        })
    }
}

struct CanonicalRoot {
    /// Path returned by `fs::canonicalize`.
    canon_path: PathBuf,
    /// Handle-resolved final path (Windows `VOLUME_NAME_GUID` / Unix fd path).
    final_path: PathBuf,
    /// Open directory handle kept for parent-relative `openat`/`NtCreateFile`.
    dir_handle: platform::OwnedDirHandle,
}

/// Reject CLI path forms (`..`, `/.`, trailing separator) on `--tcf-root` and
/// `--tcf` using strictly platform-native separators: on Unix only `/` is a
/// separator (literal `\` is a valid filename character); on Windows both `/`
/// and `\` are separators.
fn validate_cli_path_no_deref_bypass_for_platform(
    raw: &str,
    flag: &str,
    err_code: &'static str,
    is_windows: bool,
) -> Result<(), TcfError> {
    let is_sep = |c: char| c == '/' || (is_windows && c == '\\');
    for seg in raw.split(is_sep) {
        if seg == ".." {
            return Err(TcfError::new(
                err_code,
                format!("{flag} {raw} must not contain `..` segments"),
            ));
        }
    }
    let mut prev_was_sep = false;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if prev_was_sep && ch == '.' {
            match chars.peek().copied() {
                None => {
                    return Err(TcfError::new(
                        err_code,
                        format!("{flag} {raw} must not contain `/.` segments"),
                    ));
                }
                Some(next) if is_sep(next) => {
                    return Err(TcfError::new(
                        err_code,
                        format!("{flag} {raw} must not contain `/.` segments"),
                    ));
                }
                _ => {}
            }
        }
        prev_was_sep = is_sep(ch);
    }
    if raw.chars().next_back().is_some_and(is_sep) {
        return Err(TcfError::new(
            err_code,
            format!("{flag} {raw} must not end with a trailing path separator"),
        ));
    }
    Ok(())
}

fn validate_cli_path_no_deref_bypass(
    path: &Path,
    flag: &str,
    err_code: &'static str,
) -> Result<(), TcfError> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(TcfError::new(
            err_code,
            format!("{flag} {} must not contain `..` segments", path.display()),
        ));
    }
    validate_cli_path_no_deref_bypass_for_platform(
        &path.to_string_lossy(),
        flag,
        err_code,
        cfg!(windows),
    )
}

fn open_tcf_root(path: &Path) -> Result<CanonicalRoot, TcfError> {
    validate_cli_path_no_deref_bypass(path, "--tcf-root", ERR_TCF_INVALID_LAYOUT)?;
    let sym_meta = fs::symlink_metadata(path).map_err(|error| {
        TcfError::invalid_usage(format!(
            "--tcf-root {} is not accessible: {error}",
            path.display()
        ))
    })?;
    if sym_meta.file_type().is_symlink() || platform::is_reparse_point(&sym_meta) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_LAYOUT,
            format!(
                "--tcf-root {} must not be a symlink or reparse point",
                path.display()
            ),
        ));
    }
    if !sym_meta.is_dir() {
        return Err(TcfError::invalid_usage(format!(
            "--tcf-root {} is not a directory",
            path.display()
        )));
    }
    let (dir_handle, final_path) = platform::open_root_dir_handle(path, true, "--tcf-root")?;
    let canon_path = fs::canonicalize(path).map_err(|error| {
        TcfError::invalid_usage(format!(
            "--tcf-root {} cannot be canonicalized: {error}",
            path.display()
        ))
    })?;
    let final_name_ok = final_path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(AM_CONTEXT_DIR));
    let canon_name_ok = canon_path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(AM_CONTEXT_DIR));
    if !final_name_ok || !canon_name_ok {
        return Err(TcfError::new(
            ERR_TCF_INVALID_LAYOUT,
            format!(
                "--tcf-root {} must be a `{AM_CONTEXT_DIR}` directory",
                path.display()
            ),
        ));
    }
    Ok(CanonicalRoot {
        canon_path,
        final_path,
        dir_handle,
    })
}

fn open_workspace_root(path: &Path) -> Result<CanonicalRoot, TcfError> {
    let meta = fs::metadata(path).map_err(|error| {
        TcfError::invalid_usage(format!(
            "--workspace {} is not an accessible directory: {error}",
            path.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(TcfError::invalid_usage(format!(
            "--workspace {} is not a directory",
            path.display()
        )));
    }
    let canon_path = fs::canonicalize(path).map_err(|error| {
        TcfError::invalid_usage(format!(
            "--workspace {} cannot be canonicalized: {error}",
            path.display()
        ))
    })?;
    let (dir_handle, final_path) =
        platform::open_root_dir_handle(&canon_path, false, "--workspace")?;
    Ok(CanonicalRoot {
        canon_path,
        final_path,
        dir_handle,
    })
}

fn component_eq(left: &Component<'_>, right: &Component<'_>) -> bool {
    #[cfg(windows)]
    {
        match (left, right) {
            (Component::Prefix(a), Component::Prefix(b)) => a
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
            (Component::RootDir, Component::RootDir) => true,
            (Component::Normal(a), Component::Normal(b)) => a
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy()),
            _ => left == right,
        }
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// If `child` equals `root` or lies underneath `root`, return the remaining
/// `Component::Normal` segments of `child` relative to `root` preserving exact
/// on-disk casing from `child`.
fn strip_root_segments(root: &Path, child: &Path) -> Option<Vec<String>> {
    let root_comps: Vec<Component<'_>> = root.components().collect();
    let child_comps: Vec<Component<'_>> = child.components().collect();
    if child_comps.len() < root_comps.len() {
        return None;
    }
    for (r, c) in root_comps.iter().zip(child_comps.iter()) {
        if !component_eq(r, c) {
            return None;
        }
    }
    let mut rest = Vec::with_capacity(child_comps.len() - root_comps.len());
    for comp in &child_comps[root_comps.len()..] {
        match comp {
            Component::Normal(part) => rest.push(part.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    Some(rest)
}

fn is_same_or_under(root: &Path, child: &Path) -> bool {
    strip_root_segments(root, child).is_some()
}

fn has_am_context_segment(path: &Path) -> bool {
    path.components().any(|comp| match comp {
        Component::Normal(seg) => seg.to_string_lossy().eq_ignore_ascii_case(AM_CONTEXT_DIR),
        _ => false,
    })
}

fn walk_and_open_under_root(
    root: &CanonicalRoot,
    segments: &[String],
) -> Result<OpenedFile, OpenHandleError> {
    platform::open_relative_under_root(&root.dir_handle, &root.final_path, segments)
}

// ---------------------------------------------------------------------------
// Identifier & layout validation (§1.1)
// ---------------------------------------------------------------------------

fn is_windows_reserved_name(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment);
    let lower = base.to_ascii_lowercase();
    WINDOWS_RESERVED_NAMES.contains(&lower.as_str())
}

/// Unified restricted identifier grammar (§1.1):
/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$`, no `..`, no trailing `.`, no Windows
/// reserved device name.
pub fn is_valid_tcf_id(value: &str) -> bool {
    if value.is_empty() || value.len() > 96 {
        return false;
    }
    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return false;
    }
    if value.contains("..") || value.ends_with('.') {
        return false;
    }
    if is_windows_reserved_name(value) {
        return false;
    }
    true
}

fn clean_no_parent_dir(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => return None,
            Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

fn strip_windows_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix("\\\\?\\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

struct TcfLayout {
    /// Segments under `--tcf-root` (length 2 or 3).
    segments: Vec<String>,
    /// Canonical POSIX relative display path (`<task_id>/main.tcf.md` or
    /// `<task_id>/actors/<actor_id>.tcf.md`).
    rel_display: String,
    expected_task_id: String,
    expected_actor_id: Option<String>,
}

fn parse_layout_segments(segments: &[String], display_ref: &Path) -> Result<TcfLayout, TcfError> {
    match segments {
        [dir_task_id, file_name] if file_name == "main.tcf.md" => {
            if !is_valid_tcf_id(dir_task_id) {
                return Err(TcfError::new(
                    ERR_TCF_INVALID_LAYOUT,
                    format!("invalid task_id segment {dir_task_id:?} in --tcf layout"),
                ));
            }
            Ok(TcfLayout {
                rel_display: format!("{dir_task_id}/main.tcf.md"),
                expected_task_id: dir_task_id.clone(),
                expected_actor_id: None,
                segments: segments.to_vec(),
            })
        }
        [dir_task_id, actors_dir, file_name] if actors_dir == "actors" => {
            let Some(file_actor_id) = file_name.strip_suffix(".tcf.md") else {
                return Err(TcfError::new(
                    ERR_TCF_INVALID_LAYOUT,
                    format!(
                        "--tcf {} must match <task_id>/main.tcf.md or \
                         <task_id>/actors/<actor_id>.tcf.md",
                        display_ref.display()
                    ),
                ));
            };
            if !is_valid_tcf_id(dir_task_id) || !is_valid_tcf_id(file_actor_id) {
                return Err(TcfError::new(
                    ERR_TCF_INVALID_LAYOUT,
                    format!(
                        "invalid task_id/actor_id segments ({dir_task_id:?}, {file_actor_id:?}) \
                         in --tcf layout"
                    ),
                ));
            }
            Ok(TcfLayout {
                rel_display: format!("{dir_task_id}/actors/{file_actor_id}.tcf.md"),
                expected_task_id: dir_task_id.clone(),
                expected_actor_id: Some(file_actor_id.to_string()),
                segments: segments.to_vec(),
            })
        }
        _ => Err(TcfError::new(
            ERR_TCF_INVALID_LAYOUT,
            format!(
                "--tcf {} must match <task_id>/main.tcf.md or \
                 <task_id>/actors/<actor_id>.tcf.md under --tcf-root",
                display_ref.display()
            ),
        )),
    }
}

fn resolve_tcf_layout(
    raw_tcf: &Path,
    raw_tcf_root: &Path,
    tcf_root: &CanonicalRoot,
) -> Result<TcfLayout, TcfError> {
    validate_cli_path_no_deref_bypass(raw_tcf, "--tcf", ERR_TCF_INVALID_LAYOUT)?;
    let cwd = std::env::current_dir()
        .map_err(|error| TcfError::new(ERR_IO_ERROR, format!("current_dir: {error}")))?;
    let joined_tcf = if raw_tcf.is_absolute() {
        raw_tcf.to_path_buf()
    } else {
        cwd.join(raw_tcf)
    };
    let abs_tcf = clean_no_parent_dir(&joined_tcf).ok_or_else(|| {
        TcfError::new(
            ERR_TCF_INVALID_LAYOUT,
            format!("--tcf {} must not contain `..` segments", raw_tcf.display()),
        )
    })?;
    let joined_root = if raw_tcf_root.is_absolute() {
        raw_tcf_root.to_path_buf()
    } else {
        cwd.join(raw_tcf_root)
    };
    let abs_root = clean_no_parent_dir(&joined_root).ok_or_else(|| {
        TcfError::new(
            ERR_TCF_INVALID_LAYOUT,
            format!(
                "--tcf-root {} must not contain `..` segments",
                raw_tcf_root.display()
            ),
        )
    })?;
    let canon_plain = strip_windows_verbatim(&tcf_root.canon_path);

    let rel_segments = strip_root_segments(&abs_root, &abs_tcf)
        .or_else(|| strip_root_segments(&tcf_root.canon_path, &abs_tcf))
        .or_else(|| strip_root_segments(&canon_plain, &abs_tcf))
        .or_else(|| {
            // Fallback for 8.3 short paths or symlinked ancestors *above*
            // `--tcf-root` (e.g., `/var` -> `/private/var`): check depth 2 or 3
            // ancestor canonical match without canonicalizing inside `tcf_root`.
            let mut comps: Vec<String> = Vec::new();
            let mut ancestor = abs_tcf.as_path();
            for depth in 1..=3 {
                let name = ancestor.file_name()?.to_string_lossy().into_owned();
                comps.push(name);
                ancestor = ancestor.parent()?;
                if depth >= 2 {
                    if let Ok(canon_anc) = fs::canonicalize(ancestor) {
                        if canon_anc == tcf_root.canon_path {
                            comps.reverse();
                            return Some(comps);
                        }
                    }
                }
            }
            None
        })
        .ok_or_else(|| {
            TcfError::new(
                ERR_TCF_INVALID_LAYOUT,
                format!(
                    "--tcf {} does not reside under --tcf-root {}",
                    raw_tcf.display(),
                    raw_tcf_root.display()
                ),
            )
        })?;

    parse_layout_segments(&rel_segments, raw_tcf)
}

// ---------------------------------------------------------------------------
// Frozen TCF grammar parser (§1.2)
// ---------------------------------------------------------------------------

struct ParsedFrontmatter {
    task_id: String,
    actor_id: String,
    role: String,
    #[allow(dead_code)]
    updated_at: String,
}

struct ParsedFactLine {
    line: usize,
    claim: String,
    /// Raw `<inner>` strings inside `[ref:<inner>]`, in left-to-right order.
    raw_inners: Vec<String>,
}

struct ParsedTcf {
    frontmatter: ParsedFrontmatter,
    facts: Vec<ParsedFactLine>,
}

fn check_line_chars(line: &str, line_no: usize, allow_tab: bool) -> Result<(), TcfError> {
    for ch in line.chars() {
        if allow_tab && ch == '\t' {
            continue;
        }
        if let Some(class) = forbidden_codepoint_class(ch) {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!(
                    "line {line_no} contains forbidden Unicode class {class} (U+{:04X})",
                    ch as u32
                ),
            ));
        }
    }
    Ok(())
}

fn check_no_trailing_space(line: &str, line_no: usize) -> Result<(), TcfError> {
    if line.ends_with(' ') {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("line {line_no} has a forbidden trailing ASCII space"),
        ));
    }
    Ok(())
}

fn parse_fence_open(line: &str) -> Option<(char, usize)> {
    let bytes = line.as_bytes();
    let mut spaces = 0usize;
    while spaces < bytes.len() && bytes[spaces] == b' ' {
        spaces += 1;
    }
    if spaces > 3 || spaces >= bytes.len() {
        return None;
    }
    let ch = bytes[spaces];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let mut count = 0usize;
    while spaces + count < bytes.len() && bytes[spaces + count] == ch {
        count += 1;
    }
    if count < 3 {
        return None;
    }
    let info = &line[spaces + count..];
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch as char, count))
}

fn is_fence_close(line: &str, fence_ch: char, fence_len: usize) -> bool {
    let bytes = line.as_bytes();
    let mut spaces = 0usize;
    while spaces < bytes.len() && bytes[spaces] == b' ' {
        spaces += 1;
    }
    if spaces > 3 || spaces >= bytes.len() {
        return false;
    }
    let target = fence_ch as u8;
    let mut count = 0usize;
    while spaces + count < bytes.len() && bytes[spaces + count] == target {
        count += 1;
    }
    if count < fence_len {
        return false;
    }
    bytes[spaces + count..].iter().all(|b| *b == b' ')
}

fn is_any_fence_line(line: &str) -> bool {
    parse_fence_open(line).is_some() || is_fence_close(line, '`', 3) || is_fence_close(line, '~', 3)
}

fn split_lf_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed.split('\n').collect()
}

fn parse_tcf_bytes(bytes: &[u8], real_layout: &TcfLayout) -> Result<(String, ParsedTcf), TcfError> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("TCF exceeds maximum size of {MAX_FILE_BYTES} bytes"),
        ));
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "TCF must be UTF-8 without BOM",
        ));
    }
    if bytes.contains(&0x00) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "TCF must not contain NUL bytes",
        ));
    }
    if bytes.contains(&0x0D) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "TCF must use LF line endings (CR / CRLF forbidden)",
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|error| {
            TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("TCF is not valid UTF-8: {error}"),
            )
        })?
        .to_string();

    let lines = split_lf_lines(&text);
    if lines.is_empty() || lines[0] != "---" {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "TCF must start with exact frontmatter opening line `---`",
        ));
    }

    let mut close_idx = None;
    for (idx, line) in lines.iter().enumerate().skip(1) {
        let line_no = idx + 1;
        check_line_chars(line, line_no, false)?;
        check_no_trailing_space(line, line_no)?;
        if *line == "---" {
            close_idx = Some(idx);
            break;
        }
    }
    let close_idx = close_idx.ok_or_else(|| {
        TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "TCF frontmatter is missing closing `---` line",
        )
    })?;

    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    for (idx, line) in lines[1..close_idx].iter().enumerate() {
        let line_no = idx + 2;
        let Some((key, value)) = line.split_once(": ") else {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("frontmatter line {line_no} must have exact `<key>: <value>` format"),
            ));
        };
        if key.is_empty()
            || key.starts_with(' ')
            || key.ends_with(' ')
            || value.is_empty()
            || value.starts_with(' ')
            || value.ends_with(' ')
        {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("frontmatter line {line_no} has invalid spacing"),
            ));
        }
        if !matches!(
            key,
            "tcf_version" | "task_id" | "actor_id" | "role" | "updated_at"
        ) {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("unknown frontmatter key {key:?} on line {line_no}"),
            ));
        }
        if fields.insert(key, value).is_some() {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("duplicate frontmatter key {key:?} on line {line_no}"),
            ));
        }
    }

    if fields.len() != 5 {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "frontmatter must contain exactly 5 keys: tcf_version, task_id, actor_id, role, \
             updated_at",
        ));
    }

    let tcf_version = fields["tcf_version"];
    if tcf_version != "1" {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("tcf_version must be exact \"1\", got {tcf_version:?}"),
        ));
    }
    let task_id = fields["task_id"];
    if !is_valid_tcf_id(task_id) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("frontmatter task_id {task_id:?} violates restricted identifier rules"),
        ));
    }
    let actor_id = fields["actor_id"];
    if !is_valid_tcf_id(actor_id) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("frontmatter actor_id {actor_id:?} violates restricted identifier rules"),
        ));
    }
    let role = fields["role"];
    if !ALLOWED_ROLES.contains(&role) {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("frontmatter role must be one of {ALLOWED_ROLES:?}, got {role:?}"),
        ));
    }
    let updated_at = fields["updated_at"];
    DateTime::parse_from_rfc3339(updated_at).map_err(|error| {
        TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("frontmatter updated_at {updated_at:?} is not RFC 3339: {error}"),
        )
    })?;

    // Path-identity consistency against the REAL handle-resolved on-disk path (§1.2 rule 2).
    if task_id != real_layout.expected_task_id {
        return Err(TcfError::new(
            ERR_TCF_IDENTITY_MISMATCH,
            format!(
                "frontmatter task_id {task_id:?} does not match on-disk layout task_id {:?}",
                real_layout.expected_task_id
            ),
        ));
    }
    if let Some(expected_actor) = real_layout.expected_actor_id.as_deref() {
        if actor_id != expected_actor {
            return Err(TcfError::new(
                ERR_TCF_IDENTITY_MISMATCH,
                format!(
                    "frontmatter actor_id {actor_id:?} does not match on-disk actor filename \
                     {expected_actor:?}"
                ),
            ));
        }
    }

    // Section ordering: only 0-byte empty lines allowed between closing `---`
    // and exact `## Verified Facts`.
    let mut idx = close_idx + 1;
    while idx < lines.len() && lines[idx].is_empty() {
        idx += 1;
    }
    if idx >= lines.len() {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            "missing required `## Verified Facts` section",
        ));
    }
    check_line_chars(lines[idx], idx + 1, false)?;
    check_no_trailing_space(lines[idx], idx + 1)?;
    if lines[idx] != "## Verified Facts" {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!(
                "expected exact `## Verified Facts` heading on line {}, got {:?}",
                idx + 1,
                lines[idx]
            ),
        ));
    }
    idx += 1;

    // Parse `## Verified Facts` until EOF or exact `## Working Ledger`.
    // Per §1.2.3, ANY `## ` line inside `## Verified Facts` other than the
    // single following `## Working Ledger` (including another `## Verified Facts`)
    // is `TCF_INVALID_STRUCTURE`.
    let mut facts = Vec::new();
    let mut saw_working_ledger = false;
    while idx < lines.len() {
        let line_no = idx + 1;
        let line = lines[idx];
        check_line_chars(line, line_no, false)?;
        check_no_trailing_space(line, line_no)?;
        if line == "## Working Ledger" {
            saw_working_ledger = true;
            idx += 1;
            break;
        }
        if is_any_fence_line(line) {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("fenced code block forbidden inside `## Verified Facts` (line {line_no})"),
            ));
        }
        if line.starts_with("## ") {
            return Err(TcfError::new(
                ERR_TCF_INVALID_STRUCTURE,
                format!("unexpected heading {line:?} inside `## Verified Facts` (line {line_no})"),
            ));
        }
        if line.is_empty() {
            idx += 1;
            continue;
        }
        facts.push(parse_verified_fact_line(line, line_no)?);
        idx += 1;
    }

    // Parse optional `## Working Ledger` with fence awareness.
    // Outside fences, only EXACT `## Verified Facts` or `## Working Ledger`
    // (no trailing-space trimming) triggers `TCF_DUPLICATE_SECTION`.
    if saw_working_ledger {
        let mut open_fence: Option<(char, usize)> = None;
        while idx < lines.len() {
            let line_no = idx + 1;
            let line = lines[idx];
            check_line_chars(line, line_no, true)?;
            if let Some((fence_ch, fence_len)) = open_fence {
                if is_fence_close(line, fence_ch, fence_len) {
                    open_fence = None;
                }
            } else if let Some(fence) = parse_fence_open(line) {
                open_fence = Some(fence);
            } else if line == "## Verified Facts" || line == "## Working Ledger" {
                return Err(TcfError::new(
                    ERR_TCF_DUPLICATE_SECTION,
                    format!("duplicate section heading {line:?} on line {line_no}"),
                ));
            }
            idx += 1;
        }
        if open_fence.is_some() {
            return Err(TcfError::new(
                ERR_TCF_UNCLOSED_FENCE,
                "unclosed fenced code block in `## Working Ledger`",
            ));
        }
    }

    let parsed = ParsedTcf {
        frontmatter: ParsedFrontmatter {
            task_id: task_id.to_string(),
            actor_id: actor_id.to_string(),
            role: role.to_string(),
            updated_at: updated_at.to_string(),
        },
        facts,
    };
    Ok((text, parsed))
}

fn parse_verified_fact_line(line: &str, line_no: usize) -> Result<ParsedFactLine, TcfError> {
    let Some(body) = line.strip_prefix("- ") else {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("non-empty line {line_no} in `## Verified Facts` must start with `- `"),
        ));
    };
    if body.is_empty() || body.starts_with(' ') {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("line {line_no} has empty body or extra leading space after `- `"),
        ));
    }

    let mut rem = body;
    let mut reversed_inners: Vec<String> = Vec::new();
    while rem.ends_with(']') {
        let before_close = &rem[..rem.len() - 1];
        let Some(open_pos) = before_close.rfind('[') else {
            break;
        };
        if open_pos == 0 || rem.as_bytes()[open_pos - 1] != b' ' {
            break;
        }
        let inside = &before_close[open_pos + 1..];
        let Some(inner) = inside.strip_prefix("ref:") else {
            break;
        };
        if inner.contains(']') || inner.contains('[') {
            break;
        }
        reversed_inners.push(inner.to_string());
        rem = &rem[..open_pos - 1];
    }

    if rem.is_empty() || rem.ends_with(' ') {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("line {line_no} has empty claim text or trailing space before `[ref:`"),
        ));
    }
    if rem.contains("[ref:") {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!("line {line_no} contains malformed, unclosed, or mid-line `[ref:`"),
        ));
    }
    if reversed_inners.len() > MAX_REFS_PER_FACT {
        return Err(TcfError::new(
            ERR_TCF_INVALID_STRUCTURE,
            format!(
                "line {line_no} has {} refs (maximum {MAX_REFS_PER_FACT})",
                reversed_inners.len()
            ),
        ));
    }
    reversed_inners.reverse();
    Ok(ParsedFactLine {
        line: line_no,
        claim: rem.to_string(),
        raw_inners: reversed_inners,
    })
}

// ---------------------------------------------------------------------------
// Reference syntax parser (§1.3)
// ---------------------------------------------------------------------------

enum ParsedRef {
    File {
        raw: String,
        segments: Vec<String>,
        line_start: Option<u32>,
        line_end: Option<u32>,
    },
    Error {
        raw: String,
        kind: &'static str,
        error_code: &'static str,
        line_start: Option<u32>,
        line_end: Option<u32>,
    },
}

fn parse_pos_u32_no_leading_zero(raw: &str) -> Option<u32> {
    if raw.is_empty() {
        return None;
    }
    let bytes = raw.as_bytes();
    if !(b'1'..=b'9').contains(&bytes[0]) {
        return None;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn parse_line_spec(spec: &str) -> Option<(u32, u32)> {
    let rest = spec.strip_prefix('L')?;
    if let Some((start_str, end_part)) = rest.split_once('-') {
        let end_str = end_part.strip_prefix('L')?;
        let start = parse_pos_u32_no_leading_zero(start_str)?;
        let end = parse_pos_u32_no_leading_zero(end_str)?;
        if start > end {
            return None;
        }
        Some((start, end))
    } else {
        let line = parse_pos_u32_no_leading_zero(rest)?;
        Some((line, line))
    }
}

fn parse_ref_inner(inner: &str) -> ParsedRef {
    let raw = inner.strip_prefix(' ').unwrap_or(inner).to_string();
    if !inner.starts_with(' ') || raw.is_empty() || raw.starts_with(' ') || raw.ends_with(' ') {
        return ParsedRef::Error {
            raw,
            kind: "unknown",
            error_code: REASON_INVALID_REF_SYNTAX,
            line_start: None,
            line_end: None,
        };
    }
    let Some(payload) = raw.strip_prefix("file:") else {
        return ParsedRef::Error {
            raw,
            kind: "unknown",
            error_code: REASON_UNSUPPORTED_REF_KIND,
            line_start: None,
            line_end: None,
        };
    };

    let (rel, line_spec) = match payload.split_once('#') {
        Some((left, right)) => (left, Some(right)),
        None => (payload, None),
    };

    if rel.is_empty()
        || rel.contains('\\')
        || rel.contains('#')
        || rel.chars().any(|ch| {
            matches!(ch, ':' | '?' | '*' | '"' | '<' | '>' | '|' | '\0')
                || ch.is_control()
                || forbidden_codepoint_class(ch).is_some()
        })
    {
        return ParsedRef::Error {
            raw,
            kind: "file",
            error_code: REASON_INVALID_REF_SYNTAX,
            line_start: None,
            line_end: None,
        };
    }

    let mut segments = Vec::new();
    let mut has_am_context = false;
    for seg in rel.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.ends_with('.')
            || seg.ends_with(' ')
            || is_windows_reserved_name(seg)
        {
            return ParsedRef::Error {
                raw,
                kind: "file",
                error_code: REASON_INVALID_REF_SYNTAX,
                line_start: None,
                line_end: None,
            };
        }
        if seg.eq_ignore_ascii_case(AM_CONTEXT_DIR) {
            has_am_context = true;
        }
        segments.push(seg.to_string());
    }

    let (line_start, line_end) = match line_spec {
        Some(spec) => match parse_line_spec(spec) {
            Some((s, e)) => (Some(s), Some(e)),
            None => {
                return ParsedRef::Error {
                    raw,
                    kind: "file",
                    error_code: REASON_INVALID_REF_SYNTAX,
                    line_start: None,
                    line_end: None,
                };
            }
        },
        None => (None, None),
    };

    if has_am_context {
        return ParsedRef::Error {
            raw,
            kind: "file",
            error_code: REASON_REF_SELF_ATTESTATION,
            line_start,
            line_end,
        };
    }

    ParsedRef::File {
        raw,
        segments,
        line_start,
        line_end,
    }
}

// ---------------------------------------------------------------------------
// TCF-dedicated 6-class token extraction & boundary matching (§2.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TcfTokenKey {
    Date {
        year: Option<u32>,
        month: u8,
        day: u8,
    },
    Version(String),
    NumberWithUnit {
        negative: bool,
        number: String,
        unit: String,
    },
    Count {
        number: String,
        quantifier: String,
    },
    Identifier(String),
    BareNumber {
        negative: bool,
        number: String,
    },
}

#[derive(Debug, Clone)]
struct ExtractedToken {
    kind: &'static str,
    text: String,
    key: TcfTokenKey,
}

#[derive(Debug, Clone)]
struct CandidateSpan {
    start: usize,
    end: usize,
    priority: u8,
    kind: &'static str,
    key: TcfTokenKey,
}

#[derive(Clone, Copy)]
struct NormChar {
    ch: char,
    ccc: u8,
    orig_start: usize,
    orig_end: usize,
}

/// Exact UAX #15 linear-time O(N) NFKC projection with character-level original
/// byte spans, built directly on `Cargo.lock`-pinned
/// `unicode_normalization::char::{decompose_compatible, compose,
/// canonical_combining_class}`.
///
/// 1. O(N) compatibility decomposition carrying each source char's `[start, end)`.
/// 2. Stable canonical ordering of each contiguous `ccc > 0` run by `ccc`.
/// 3. O(N) canonical composition merging `[min(orig_start), max(orig_end)]`.
struct NfkcProjection {
    text: String,
    /// Per-byte original span; `None` means the input was pure ASCII, so the
    /// projection is the identity and no table has to be built.
    spans: Option<Vec<(usize, usize)>>,
}

impl NfkcProjection {
    fn new(original: &str) -> Self {
        // NFKC is the identity on pure ASCII, and ASCII bytes map 1:1. Skip the
        // decomposition walk and the per-byte span table entirely.
        if original.is_ascii() {
            return Self {
                text: original.to_string(),
                spans: None,
            };
        }
        // Step 1: O(N) compatibility decomposition (NFKD stage 1).
        let mut decomp: Vec<NormChar> = Vec::with_capacity(original.len());
        for (orig_start, ch) in original.char_indices() {
            let orig_end = orig_start + ch.len_utf8();
            decompose_compatible(ch, |d| {
                decomp.push(NormChar {
                    ch: d,
                    ccc: canonical_combining_class(d),
                    orig_start,
                    orig_end,
                });
            });
        }

        // Step 2: stable canonical ordering on contiguous `ccc > 0` runs.
        let mut i = 0usize;
        while i < decomp.len() {
            if decomp[i].ccc == 0 {
                i += 1;
                continue;
            }
            let run_start = i;
            while i < decomp.len() && decomp[i].ccc != 0 {
                i += 1;
            }
            decomp[run_start..i].sort_by_key(|item| item.ccc);
        }

        // Step 3: O(N) canonical composition (UAX #15 D117).
        let mut composed: Vec<NormChar> = Vec::with_capacity(decomp.len());
        let mut last_starter_idx: Option<usize> = None;
        let mut last_ccc: u8 = 0;

        for item in decomp {
            let unblocked = last_ccc == 0 || last_ccc < item.ccc;
            if let Some(starter_idx) = last_starter_idx {
                if unblocked {
                    if let Some(c) = compose(composed[starter_idx].ch, item.ch) {
                        composed[starter_idx].ch = c;
                        composed[starter_idx].orig_start =
                            composed[starter_idx].orig_start.min(item.orig_start);
                        composed[starter_idx].orig_end =
                            composed[starter_idx].orig_end.max(item.orig_end);
                        continue;
                    }
                }
            }
            if item.ccc == 0 {
                last_starter_idx = Some(composed.len());
                last_ccc = 0;
            } else {
                last_ccc = item.ccc;
            }
            composed.push(item);
        }

        // Step 4: materialize UTF-8 text and per-byte original spans.
        let mut text = String::with_capacity(original.len());
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(original.len());
        let mut utf8_buf = [0u8; 4];
        for item in composed {
            let encoded = item.ch.encode_utf8(&mut utf8_buf);
            text.push_str(encoded);
            spans.extend(std::iter::repeat_n(
                (item.orig_start, item.orig_end),
                encoded.len(),
            ));
        }

        Self {
            text,
            spans: Some(spans),
        }
    }

    /// The original byte offset of one normalized byte.
    fn original_start(&self, normalized_byte: usize) -> usize {
        match self.spans.as_deref() {
            None => normalized_byte.min(self.text.len()),
            Some(spans) => spans
                .get(normalized_byte)
                .map(|(start, _)| *start)
                .unwrap_or(normalized_byte),
        }
    }

    fn original_slice<'a>(&'a self, original: &'a str, start: usize, end: usize) -> &'a str {
        if start >= end || end > self.text.len() {
            return "";
        }
        let Some(spans) = self.spans.as_deref() else {
            // Identity projection.
            if original.is_char_boundary(start) && original.is_char_boundary(end) {
                return &original[start..end];
            }
            return &self.text[start..end];
        };
        let orig_s = spans.get(start).map(|(value, _)| *value);
        let orig_e = spans.get(end - 1).map(|(_, value)| *value);
        if let (Some(s), Some(e)) = (orig_s, orig_e) {
            if s < e && original.is_char_boundary(s) && original.is_char_boundary(e) {
                let slice = &original[s..e];
                if !slice.is_empty() {
                    return slice;
                }
            }
        }
        &self.text[start..end]
    }
}

fn prev_char(text: &str, byte_idx: usize) -> Option<char> {
    text[..byte_idx].chars().next_back()
}

fn next_char(text: &str, byte_idx: usize) -> Option<char> {
    text[byte_idx..].chars().next()
}

fn is_unary_minus_allowed(left: Option<char>) -> bool {
    !matches!(left, Some(ch) if ch.is_ascii_alphanumeric() || matches!(ch, '_' | ')' | ']'))
}

fn is_num_unit_left_forbidden(left: Option<char>) -> bool {
    matches!(
        left,
        Some(ch) if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '+' | '-' | '\u{2212}')
    )
}

fn is_bare_or_count_left_forbidden(left: Option<char>) -> bool {
    matches!(
        left,
        Some(ch) if ch.is_ascii_digit() || matches!(ch, '.' | '+' | '-' | '\u{2212}')
    )
}

fn is_version_boundary_forbidden(ch: Option<char>) -> bool {
    matches!(
        ch,
        Some(c) if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
    )
}

fn starts_with_supported_unit_or_quantifier(rest: &str) -> bool {
    let after_space = rest.strip_prefix(' ').unwrap_or(rest);
    if COUNT_QUANTIFIERS.iter().any(|q| after_space.starts_with(q)) {
        return true;
    }
    let alpha_len = after_space
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if alpha_len > 0 {
        let word = &after_space[..alpha_len];
        if ASCII_UNITS
            .iter()
            .any(|unit| unit.eq_ignore_ascii_case(word))
        {
            let right = next_char(after_space, alpha_len);
            if !is_ident_boundary_forbidden(right) {
                return true;
            }
        }
    }
    false
}

fn is_ident_boundary_forbidden(ch: Option<char>) -> bool {
    matches!(ch, Some(c) if c.is_ascii_alphanumeric() || c == '_')
}

/// Read exactly count ASCII digits at start; None if any byte is not a
/// digit or the slice is short.
fn parse_fixed_digits(bytes: &[u8], start: usize, count: usize) -> Option<u32> {
    let end = start.checked_add(count)?;
    let slice = bytes.get(start..end)?;
    let mut value = 0u32;
    for byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

/// Read one or two ASCII digits (greedy: two when available).
fn parse_short_digits(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let first = *bytes.get(start)?;
    if !first.is_ascii_digit() {
        return None;
    }
    let mut value = u32::from(first - b'0');
    let mut length = 1usize;
    if let Some(second) = bytes.get(start + 1) {
        if second.is_ascii_digit() {
            value = value * 10 + u32::from(second - b'0');
            length = 2;
        }
    }
    Some((value, length))
}

fn bytes_at(bytes: &[u8], start: usize, needle: &[u8]) -> bool {
    bytes
        .get(start..start.saturating_add(needle.len()))
        .is_some_and(|slice| slice == needle)
}

const YEAR_SEPARATORS: [u8; 3] = *b"-/.";
const CJK_NEN: &[u8] = "年".as_bytes();
const CJK_GATSU: &[u8] = "月".as_bytes();
const CJK_NICHI: &[u8] = "日".as_bytes();

/// YYYY[-/.]M[-/.]D, returning (end, year, month, day).
fn parse_date_ymd_bytes(bytes: &[u8], start: usize) -> Option<(usize, u32, u32, u32)> {
    let year = parse_fixed_digits(bytes, start, 4)?;
    let separator = *bytes.get(start + 4)?;
    if !YEAR_SEPARATORS.contains(&separator) {
        return None;
    }
    let (month, month_len) = parse_short_digits(bytes, start + 5)?;
    let second = *bytes.get(start + 5 + month_len)?;
    if !YEAR_SEPARATORS.contains(&second) {
        return None;
    }
    let (day, day_len) = parse_short_digits(bytes, start + 6 + month_len)?;
    Some((start + 6 + month_len + day_len, year, month, day))
}

/// YYYY年M月D日, returning (end, year, month, day).
fn parse_date_cjk_bytes(bytes: &[u8], start: usize) -> Option<(usize, u32, u32, u32)> {
    let year = parse_fixed_digits(bytes, start, 4)?;
    let nen = start + 4;
    if !bytes_at(bytes, nen, CJK_NEN) {
        return None;
    }
    let month_start = nen + CJK_NEN.len();
    let (month, month_len) = parse_short_digits(bytes, month_start)?;
    let gatsu = month_start + month_len;
    if !bytes_at(bytes, gatsu, CJK_GATSU) {
        return None;
    }
    let day_start = gatsu + CJK_GATSU.len();
    let (day, day_len) = parse_short_digits(bytes, day_start)?;
    let nichi = day_start + day_len;
    if !bytes_at(bytes, nichi, CJK_NICHI) {
        return None;
    }
    Some((nichi + CJK_NICHI.len(), year, month, day))
}

/// M月D日 (no year), returning (end, month, day).
fn parse_date_md_bytes(bytes: &[u8], start: usize) -> Option<(usize, u32, u32)> {
    let (month, month_len) = parse_short_digits(bytes, start)?;
    let gatsu = start + month_len;
    if !bytes_at(bytes, gatsu, CJK_GATSU) {
        return None;
    }
    let day_start = gatsu + CJK_GATSU.len();
    let (day, day_len) = parse_short_digits(bytes, day_start)?;
    let nichi = day_start + day_len;
    if !bytes_at(bytes, nichi, CJK_NICHI) {
        return None;
    }
    Some((nichi + CJK_NICHI.len(), month, day))
}

fn version_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)v\d+(?:\.\d+)+").expect("version regex"))
}

fn is_ident_run_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

/// Every date candidate starting at a digit-run start.
///
/// The three formerly anchored regexes (`YYYY[-/.]M[-/.]D`, `YYYY年M月D日`,
/// `M月D日`) are parsed from bytes with the same greedy 1–2 digit reads, the
/// same "next byte must not be a digit" guard and the same `NaiveDate`
/// validity rule.
fn date_candidates_at(bytes: &[u8], i: usize) -> Vec<CandidateSpan> {
    let mut out = Vec::new();
    if let Some((end, year, month, day)) = parse_date_ymd_bytes(bytes, i) {
        if !bytes.get(end).is_some_and(u8::is_ascii_digit)
            && NaiveDate::from_ymd_opt(year as i32, month, day).is_some()
        {
            out.push(CandidateSpan {
                start: i,
                end,
                priority: 1,
                kind: "date",
                key: TcfTokenKey::Date {
                    year: Some(year),
                    month: month as u8,
                    day: day as u8,
                },
            });
        }
    }
    if let Some((end, year, month, day)) = parse_date_cjk_bytes(bytes, i) {
        if !bytes.get(end).is_some_and(u8::is_ascii_digit)
            && NaiveDate::from_ymd_opt(year as i32, month, day).is_some()
        {
            out.push(CandidateSpan {
                start: i,
                end,
                priority: 1,
                kind: "date",
                key: TcfTokenKey::Date {
                    year: Some(year),
                    month: month as u8,
                    day: day as u8,
                },
            });
        }
    }
    if let Some((end, month, day)) = parse_date_md_bytes(bytes, i) {
        if !bytes.get(end).is_some_and(u8::is_ascii_digit)
            && NaiveDate::from_ymd_opt(2024, month, day).is_some()
        {
            out.push(CandidateSpan {
                start: i,
                end,
                priority: 1,
                kind: "date",
                key: TcfTokenKey::Date {
                    year: None,
                    month: month as u8,
                    day: day as u8,
                },
            });
        }
    }
    out
}

fn number_core_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?:[0-9]{1,3}(?:[,，][0-9]{3})+|[0-9]+)(?:\.[0-9]+)?")
            .expect("number core regex")
    })
}

/// One selected token in normalized-text coordinates.
struct TokenSpan {
    start: usize,
    end: usize,
    kind: &'static str,
    key: TcfTokenKey,
}

fn extract_tcf_tokens(original: &str) -> Vec<ExtractedToken> {
    let proj = NfkcProjection::new(original);
    extract_tcf_spans(&proj.text)
        .into_iter()
        .map(|span| ExtractedToken {
            kind: span.kind,
            text: proj
                .original_slice(original, span.start, span.end)
                .to_string(),
            key: span.key,
        })
        .collect()
}

/// The key-only form of [xtract_tcf_tokens] for source files: no
/// ExtractedToken.text allocation, plus the 1-based line of each token.
fn extract_tcf_token_keys(original: &str) -> Vec<(TcfTokenKey, u32)> {
    let proj = NfkcProjection::new(original);
    // Line boundaries of the original text, ascending.
    let newlines: Vec<usize> = original
        .bytes()
        .enumerate()
        .filter_map(|(index, byte)| (byte == b'\n').then_some(index))
        .collect();
    extract_tcf_spans(&proj.text)
        .into_iter()
        .map(|span| {
            let original_byte = proj.original_start(span.start);
            let line = newlines.partition_point(|position| *position < original_byte) + 1;
            (span.key, line as u32)
        })
        .collect()
}

/// Whether a window edge is a synthetic cut whose both sides are token
/// characters: a token touching that edge may be a prefix or suffix of a real
/// token that continues outside the window (`W1-F24`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WindowEdges {
    start_cut: bool,
    end_cut: bool,
}

fn extract_tcf_spans(s: &str) -> Vec<TokenSpan> {
    extract_tcf_spans_bounded(s, WindowEdges::default())
}

/// [`extract_tcf_spans`] over a sliding window whose edges may be synthetic.
/// A token that starts at a synthetic start cut or ends at a synthetic end cut
/// cannot be proven complete inside the window — e.g. `v1.2.3` cut after `v1.2`
/// would fabricate a version key that the original text never contains — so it
/// is refused (`W1-F24`). Real text boundaries (line starts/ends) never carry
/// the cut flags and keep every token.
fn extract_tcf_spans_bounded(s: &str, edges: WindowEdges) -> Vec<TokenSpan> {
    let bytes = s.as_bytes();
    let mut candidates: Vec<CandidateSpan> = Vec::new();

    // Priority 1: Date — test every ASCII digit-run start so overlapping starts
    // like `2026-12-2026-1-2` and mixed separators like `2026-12/4` are never missed.
    for i in 0..bytes.len() {
        if !bytes[i].is_ascii_digit() {
            continue;
        }
        if i > 0 && bytes[i - 1].is_ascii_digit() {
            continue;
        }
        // Pure-byte date parsing: the three formerly anchored regexes are
        // replaced by direct digit/separator reads (same `{1,2}` greediness,
        // same next-digit guard, same NaiveDate validity rule).
        candidates.extend(date_candidates_at(bytes, i));
    }

    // Priority 2: Version
    for m in version_regex().find_iter(s) {
        if is_version_boundary_forbidden(prev_char(s, m.start()))
            || is_version_boundary_forbidden(next_char(s, m.end()))
        {
            continue;
        }
        candidates.push(CandidateSpan {
            start: m.start(),
            end: m.end(),
            priority: 2,
            kind: "version",
            key: TcfTokenKey::Version(m.as_str().to_ascii_lowercase()),
        });
    }

    // Priority 5: Pre-scan maximal contiguous runs of `[A-Za-z0-9_.\-]` in O(N)
    // WITHOUT collapsing each run to a single candidate upfront. During overlap
    // resolution below, we lazily advance each run's start cursor in lockstep
    // with the greedy `cursor` so an earlier non-Identifier winner (e.g.
    // `2026/12/4` inside `2026/12/4-mod.rs`) still exposes valid inner starts
    // (`mod.rs`), while preserving strict O(N) time and O(N) space.
    struct IdentRun {
        end: usize,
        last_alpha: usize,
        last_special: Option<usize>,
        last_upper: Option<usize>,
        next_scan: usize,
    }

    fn next_ident_span_in_run(
        s: &str,
        bytes: &[u8],
        run: &mut IdentRun,
        min_start: usize,
    ) -> Option<(usize, usize)> {
        if run.next_scan < min_start {
            run.next_scan = min_start;
        }
        while run.next_scan < run.end {
            let p = run.next_scan;
            if run.end - p < 3 {
                run.next_scan = run.end;
                return None;
            }
            if !bytes[p].is_ascii_alphanumeric() || is_ident_boundary_forbidden(prev_char(s, p)) {
                run.next_scan += 1;
                continue;
            }
            let has_alpha = run.last_alpha >= p;
            let has_special = run.last_special.is_some_and(|idx| idx >= p);
            let has_internal_upper = run.last_upper.is_some_and(|idx| idx > p);
            if has_alpha && (has_special || has_internal_upper) {
                return Some((p, run.end));
            }
            run.next_scan += 1;
        }
        None
    }

    let mut ident_runs: Vec<IdentRun> = Vec::new();
    let mut scan = 0usize;
    while scan < bytes.len() {
        if !is_ident_run_byte(bytes[scan]) {
            scan += 1;
            continue;
        }
        let run_start = scan;
        let mut last_alpha: Option<usize> = None;
        let mut last_special: Option<usize> = None;
        let mut last_upper: Option<usize> = None;
        while scan < bytes.len() && is_ident_run_byte(bytes[scan]) {
            let b = bytes[scan];
            if b.is_ascii_alphabetic() {
                last_alpha = Some(scan);
                if b.is_ascii_uppercase() {
                    last_upper = Some(scan);
                }
            } else {
                last_special = Some(scan);
            }
            scan += 1;
        }
        let run_end = scan;
        if is_ident_boundary_forbidden(next_char(s, run_end)) {
            continue;
        }
        if let Some(alpha_pos) = last_alpha {
            if run_end - run_start >= 3 {
                ident_runs.push(IdentRun {
                    end: run_end,
                    last_alpha: alpha_pos,
                    last_special,
                    last_upper,
                    next_scan: run_start,
                });
            }
        }
    }

    // Priority 3 (NumberWithUnit), Priority 4 (Count), Priority 6 (BareNumber)
    for m in number_core_regex().find_iter(s) {
        let core_raw = m.as_str();
        // Thousands separators are the only rewrite; most numbers are already
        // clean and stay borrowed.
        let core_clean: std::borrow::Cow<'_, str> = if core_raw.contains([',', '，']) {
            std::borrow::Cow::Owned(core_raw.replace([',', '，'], ""))
        } else {
            std::borrow::Cow::Borrowed(core_raw)
        };
        let has_dot = core_raw.contains('.');

        // Determine optional unary minus.
        let (signed_start, negative, sign_rejected) = match prev_char(s, m.start()) {
            Some(sign_ch @ ('-' | '\u{2212}')) => {
                let sign_pos = m.start() - sign_ch.len_utf8();
                if is_unary_minus_allowed(prev_char(s, sign_pos)) {
                    (sign_pos, true, false)
                } else {
                    (m.start(), false, true)
                }
            }
            _ => (m.start(), false, false),
        };

        // Priority 3: NumberWithUnit
        if !sign_rejected && !is_num_unit_left_forbidden(prev_char(s, signed_start)) {
            let rest = &s[m.end()..];
            let mut matched_symbol = false;
            for sym in ["%", "‰", "万", "亿"] {
                if rest.starts_with(sym) {
                    let end = m.end() + sym.len();
                    let right = next_char(s, end);
                    let right_bad = matches!(
                        right,
                        Some(c) if c.is_ascii_digit() || matches!(c, '%' | '‰' | '万' | '亿')
                    );
                    if !right_bad {
                        candidates.push(CandidateSpan {
                            start: signed_start,
                            end,
                            priority: 3,
                            kind: "number_with_unit",
                            key: TcfTokenKey::NumberWithUnit {
                                negative,
                                number: core_clean.as_ref().to_string(),
                                unit: sym.to_string(),
                            },
                        });
                    }
                    matched_symbol = true;
                    break;
                }
            }
            if !matched_symbol {
                let (space_len, after_space) = match rest.strip_prefix(' ') {
                    Some(stripped) => (1usize, stripped),
                    None => (0usize, rest),
                };
                let alpha_len = after_space
                    .bytes()
                    .take_while(u8::is_ascii_alphabetic)
                    .count();
                if alpha_len > 0 {
                    let word = &after_space[..alpha_len];
                    if ASCII_UNITS
                        .iter()
                        .any(|unit| unit.eq_ignore_ascii_case(word))
                    {
                        let unit_lower = word.to_ascii_lowercase();
                        let end = m.end() + space_len + alpha_len;
                        let right = next_char(s, end);
                        if !is_ident_boundary_forbidden(right) {
                            candidates.push(CandidateSpan {
                                start: signed_start,
                                end,
                                priority: 3,
                                kind: "number_with_unit",
                                key: TcfTokenKey::NumberWithUnit {
                                    negative,
                                    number: core_clean.as_ref().to_string(),
                                    unit: unit_lower,
                                },
                            });
                        }
                    }
                }
            }
        }

        // Priority 4: Count (unsigned integer + optional single space + CJK quantifier)
        if !negative && !has_dot && !is_bare_or_count_left_forbidden(prev_char(s, m.start())) {
            let rest = &s[m.end()..];
            let (space_len, after_space) = match rest.strip_prefix(' ') {
                Some(stripped) => (1usize, stripped),
                None => (0usize, rest),
            };
            for q in COUNT_QUANTIFIERS {
                if after_space.starts_with(q) {
                    let end = m.end() + space_len + q.len();
                    candidates.push(CandidateSpan {
                        start: m.start(),
                        end,
                        priority: 4,
                        kind: "count",
                        key: TcfTokenKey::Count {
                            number: core_clean.as_ref().to_string(),
                            quantifier: q.to_string(),
                        },
                    });
                    break;
                }
            }
        }

        // Priority 6: BareNumber (strictly uses its own §2.3.6 boundaries:
        // left not `[0-9.+-−]`, right not `[0-9]` / `.[0-9]` / `%` / `‰` / `万` / `亿` /
        // optional single space + supported ASCII unit or fixed CJK quantifier).
        if !sign_rejected && !is_bare_or_count_left_forbidden(prev_char(s, signed_start)) {
            let rest = &s[m.end()..];
            let right = next_char(s, m.end());
            let right_is_dot_digit =
                rest.starts_with('.') && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
            let right_bad = right_is_dot_digit
                || starts_with_supported_unit_or_quantifier(rest)
                || matches!(
                    right,
                    Some(c) if c.is_ascii_digit() || matches!(c, '%' | '‰' | '万' | '亿')
                );
            if !right_bad {
                candidates.push(CandidateSpan {
                    start: signed_start,
                    end: m.end(),
                    priority: 6,
                    kind: "bare_number",
                    key: TcfTokenKey::BareNumber {
                        negative,
                        number: core_clean.into_owned(),
                    },
                });
            }
        }
    }

    // Unique overlap resolution: two-stream greedy merge over
    // (a) sorted non-Identifier candidates and (b) disjoint maximal Identifier
    // runs whose start position advances lazily with `cursor`, comparing by
    // (start ASC, len DESC, priority ASC).
    //
    // `W1-F24`: candidates touching a synthetic cut edge are dropped BEFORE
    // resolution — otherwise a long identifier run that reaches the edge would
    // beat the inner real token (e.g. the run `v1.2.3bbb…` suppressing
    // `v1.2.3`) and then be discarded, losing both.
    let touches_cut = |start: usize, end: usize| {
        if (start == 0 && edges.start_cut) || (end == s.len() && edges.end_cut) {
            return true;
        }
        // `W1-F24` (audit round 2): a digit run that ends right before a
        // trailing group separator (`1,` at the window tail) or unit space
        // (`7 ` at the window tail) is the truncated prefix of a token whose
        // continuation lives in the next window. The edge poison from
        // `token_may_continue` must reach that fragment even though the
        // fragment itself does not touch the edge byte.
        if edges.end_cut && end == s.len() - 1 {
            let bytes = s.as_bytes();
            let tail = bytes[end];
            if (tail == b',' || tail == b' ') && bytes.get(end - 1).is_some_and(u8::is_ascii_digit)
            {
                return true;
            }
        }
        false
    };
    if edges.start_cut || edges.end_cut {
        candidates.retain(|cand| !touches_cut(cand.start, cand.end));
    }
    candidates.sort_by(|left, right| {
        left.start
            .cmp(&right.start)
            .then_with(|| (right.end - right.start).cmp(&(left.end - left.start)))
            .then_with(|| left.priority.cmp(&right.priority))
    });

    let mut selected = Vec::new();
    let mut cursor = 0usize;
    let mut cand_idx = 0usize;
    let mut run_idx = 0usize;

    loop {
        while cand_idx < candidates.len() && candidates[cand_idx].start < cursor {
            cand_idx += 1;
        }
        let next_ident = loop {
            if run_idx >= ident_runs.len() {
                break None;
            }
            if ident_runs[run_idx].end <= cursor {
                run_idx += 1;
                continue;
            }
            if let Some(span) = next_ident_span_in_run(s, bytes, &mut ident_runs[run_idx], cursor) {
                if touches_cut(span.0, span.1) {
                    // `W1-F24`: the run's span reaches a synthetic cut edge,
                    // so the identifier it would produce is a fragment of a
                    // token that continues outside the window. Every span of
                    // this run ends at the run end, so an end-cut abandons the
                    // whole run; a start-cut only poisons the first start, so
                    // the scan advances past it and inner starts stay live.
                    if span.1 == s.len() && edges.end_cut {
                        run_idx += 1;
                    } else {
                        ident_runs[run_idx].next_scan = span.0 + 1;
                    }
                    continue;
                }
                break Some(span);
            }
            run_idx += 1;
        };

        let next_cand = candidates.get(cand_idx);
        match (next_cand, next_ident) {
            (None, None) => break,
            (Some(cand), None) => {
                cursor = cand.end;
                selected.push(TokenSpan {
                    start: cand.start,
                    end: cand.end,
                    kind: cand.kind,
                    key: cand.key.clone(),
                });
                cand_idx += 1;
            }
            (None, Some((id_start, id_end))) => {
                cursor = id_end;
                selected.push(TokenSpan {
                    start: id_start,
                    end: id_end,
                    kind: "identifier",
                    key: TcfTokenKey::Identifier(s[id_start..id_end].to_ascii_lowercase()),
                });
                run_idx += 1;
            }
            (Some(cand), Some((id_start, id_end))) => {
                let ord = cand
                    .start
                    .cmp(&id_start)
                    .then_with(|| (id_end - id_start).cmp(&(cand.end - cand.start)))
                    .then_with(|| cand.priority.cmp(&5u8));
                if ord.is_le() {
                    cursor = cand.end;
                    selected.push(TokenSpan {
                        start: cand.start,
                        end: cand.end,
                        kind: cand.kind,
                        key: cand.key.clone(),
                    });
                    cand_idx += 1;
                } else {
                    cursor = id_end;
                    selected.push(TokenSpan {
                        start: id_start,
                        end: id_end,
                        kind: "identifier",
                        key: TcfTokenKey::Identifier(s[id_start..id_end].to_ascii_lowercase()),
                    });
                    run_idx += 1;
                }
            }
        }
    }
    selected
}

// ---------------------------------------------------------------------------
// Source file cache & real-time 64 MiB read budget (§1.3 & §2.2.3)
// ---------------------------------------------------------------------------

#[cfg(test)]
fn split_source_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    body.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

trait SizedRead: Read {
    fn current_len(&self) -> std::io::Result<u64>;
    /// Returns `true` ONLY when the open handle backs an allowlisted local
    /// filesystem whose `st_size` reliably equals its readable byte length
    /// (excluding virtual, FUSE, network, and unknown filesystems).
    fn has_trusted_metadata_size(&self) -> bool;
}

impl SizedRead for File {
    fn current_len(&self) -> std::io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn has_trusted_metadata_size(&self) -> bool {
        platform::has_trusted_metadata_size(self)
    }
}

/// The parsed source file: its text, its str::lines() line count and the
/// lazily built token → line index (omitted when building/retaining it would
/// exceed the cache's token-index memory budget; `W1-F24`).
struct CachedText {
    text: String,
    line_count: usize,
    tokens: Option<TokenLines>,
    token_index_skipped: bool,
}

/// Hard ceiling on total retained + construction memory for `TokenLines`
/// indexes across one `SourceCache` (`W1-F24`).
const MAX_TOKEN_INDEX_BYTES: usize = 16 * 1024 * 1024;

fn token_key_heap_bytes(key: &TcfTokenKey) -> usize {
    match key {
        TcfTokenKey::Date { .. } => 0,
        TcfTokenKey::Version(s) | TcfTokenKey::Identifier(s) => s.capacity(),
        TcfTokenKey::NumberWithUnit { number, unit, .. } => number.capacity() + unit.capacity(),
        TcfTokenKey::Count { number, quantifier } => number.capacity() + quantifier.capacity(),
        TcfTokenKey::BareNumber { number, .. } => number.capacity(),
    }
}

/// Return the largest UTF-8 char boundary `<= idx` within `s`.
fn floor_char_boundary_str(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Return the smallest UTF-8 char boundary `>= idx` within `s`.
fn ceil_char_boundary_str(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

/// Return a valid UTF-8 suffix of `s` of at most `max_bytes` bytes.
fn tail_overlap_slice(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let start = ceil_char_boundary_str(s, s.len().saturating_sub(max_bytes));
    &s[start..]
}

/// Visit `text` in bounded windows of at most `window_bytes` bytes (with
/// `overlap_bytes` byte overlap across both line and mega-line splits so no
/// TCF token is ever cut in half and temporary `NfkcProjection` allocations
/// stay strictly O(`window_bytes`) even on multi-megabyte single lines;
/// True when a token that ends at byte `pos - 1` could continue past `pos`
/// per the token grammar: identifier runs (alnum, `.`, `-`, `_`), grouped
/// numbers (`1,234` — the comma looks like a clean delimiter), or a number
/// followed by an optional space and a unit or quantifier word (`7 ms` — the
/// space looks clean too). A window edge with this property cannot prove that
/// a token touching it is complete, so the bounded extractor refuses such
/// tokens and the overlapping next window still sees the whole token
/// (`W1-F24`).
fn token_may_continue(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return false;
    }
    let Some(&last) = bytes.get(pos - 1) else {
        return false;
    };
    let Some(&next) = bytes.get(pos) else {
        return false;
    };
    let ident = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
    if ident(last) && ident(next) {
        return true;
    }
    // `1,|234`: a comma between digits is a grouping separator, not an edge.
    if last == b',' && next.is_ascii_digit() && pos >= 2 && bytes[pos - 2].is_ascii_digit() {
        return true;
    }
    // `7 |ms`: the unit or quantifier word continues across the space.
    if last == b' ' && next.is_ascii_alphanumeric() && pos >= 2 && bytes[pos - 2].is_ascii_digit() {
        return true;
    }
    // `1|,234`: the number continues and the grouping comma lives in the
    // next window (`W1-F24` audit round 3 — the digit at the boundary byte).
    if last.is_ascii_digit() && next == b',' {
        return true;
    }
    // `7| ms`: the number ends here and the unit (with its leading space)
    // lives in the next window.
    if last.is_ascii_digit() && next == b' ' {
        return true;
    }
    false
}

/// `W1-F24`). `callback` receives `(window_text, first_line_1based, edges)` —
/// the edges flag synthetic cut boundaries whose both sides are token
/// characters, so the extractor can refuse tokens that cannot be proven
/// complete inside the window — and returns `true` to continue or `false` to
/// stop early.
fn for_each_bounded_tcf_window(
    text: &str,
    start_line: u32,
    window_bytes: usize,
    overlap_bytes: usize,
    mut callback: impl FnMut(&str, u32, WindowEdges) -> bool,
) {
    let mut window = String::with_capacity(window_bytes.min(text.len()) + overlap_bytes + 64);
    let mut window_first_line = start_line;
    let mut cur_line = start_line;
    let mut prev_tail = String::new();

    for line in text.split_inclusive('\n') {
        if line.len() > window_bytes {
            // Flush any accumulated lines before streaming the oversized line.
            if !window.is_empty() {
                if !callback(&window, window_first_line, WindowEdges::default()) {
                    return;
                }
                window.clear();
            }
            // Stream the single oversized line in overlapping UTF-8 chunks of
            // at most `window_bytes` bytes (`W1-F24`), snapping cut boundaries
            // to non-token delimiters so artificial window edges can never
            // manufacture a prefix token like `v1.2` out of `v1.2.3`.
            let is_cut_delimiter = |b: u8| {
                b.is_ascii_whitespace()
                    || matches!(
                        b,
                        b',' | b';' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'"' | b'\'' | b'|'
                    )
            };
            // The stride floor no longer exists: every pull-back is bounded by
            // `overlap_bytes` with a one-byte forward-progress floor, so a
            // delimiter snapped inside a token can never push the next window
            // past the stranded token (`W1-F41`).
            let mut pos = 0usize;
            while pos < line.len() {
                // A window edge that a token may cross (`W1-F24`): the token
                // grammar continues across identifier runs, grouped numbers
                // (`1,234` — the comma looks like a clean delimiter) and
                // number-with-unit pairs (`7 ms` — the space looks clean
                // too). Tokens touching such an edge are refused by the
                // extractor, and the overlapping next window still sees the
                // complete token.
                let start_cut = pos > 0 && token_may_continue(line.as_bytes(), pos);
                let raw_end = floor_char_boundary_str(line, pos.saturating_add(window_bytes));
                let mut end = if raw_end < line.len() {
                    // Search backward within `overlap_bytes` for a clean token
                    // boundary so no identifier/version/date is split in two.
                    let search_start = raw_end.saturating_sub(overlap_bytes).max(pos);
                    line.as_bytes()[search_start..raw_end]
                        .iter()
                        .rposition(|&b| is_cut_delimiter(b))
                        .map(|rel| search_start + rel + 1)
                        .unwrap_or(raw_end)
                } else {
                    raw_end
                };
                if end <= pos {
                    end = line[pos..]
                        .chars()
                        .next()
                        .map(|c| pos + c.len_utf8())
                        .unwrap_or(line.len());
                }
                let end_cut = end < line.len() && token_may_continue(line.as_bytes(), end);
                if !callback(
                    &line[pos..end],
                    cur_line,
                    WindowEdges { start_cut, end_cut },
                ) {
                    return;
                }
                if end >= line.len() {
                    break;
                }
                let next_pos = if end < raw_end && !token_may_continue(line.as_bytes(), end) {
                    // Clean delimiter cut with no token continuing across it:
                    // start the next window right at `end` with zero
                    // artificial split.
                    end
                } else {
                    // Either the cut is a hard one or the delimiter sits
                    // inside a token that continues across it (`1,` snapped,
                    // `7 ` snapped — `W1-F24` audit round 3): the next window
                    // must carry the overlap so the complete token appears in
                    // one window instead of being lost between two clean-cut
                    // halves. The pull-back is bounded by the overlap itself —
                    // NOT by the stride floor, which would push the next
                    // window past the stranded token (a comma snapped at the
                    // first lookback byte would leave the token split between
                    // the two halves, `W1-F39` audit round 4) — with a
                    // one-byte floor so the scan always advances.
                    ceil_char_boundary_str(
                        line,
                        end.saturating_sub(overlap_bytes).max(pos.saturating_add(1)),
                    )
                };
                pos = if next_pos > pos { next_pos } else { end };
            }
            prev_tail.clear();
            prev_tail.push_str(tail_overlap_slice(line, overlap_bytes));
            cur_line = cur_line.saturating_add(1);
            window_first_line = cur_line;
            continue;
        }
        if !window.is_empty() && window.len() + line.len() > window_bytes {
            if !callback(&window, window_first_line, WindowEdges::default()) {
                return;
            }
            window.clear();
            if !prev_tail.is_empty() {
                window.push_str(&prev_tail);
                window_first_line = cur_line.saturating_sub(1).max(start_line);
            } else {
                window_first_line = cur_line;
            }
        }
        if window.is_empty() {
            window_first_line = cur_line;
        }
        window.push_str(line);
        prev_tail.clear();
        prev_tail.push_str(tail_overlap_slice(line, overlap_bytes));
        cur_line = cur_line.saturating_add(1);
    }
    if !window.is_empty() {
        let _ = callback(&window, window_first_line, WindowEdges::default());
    }
}

/// Token → sorted, deduped 1-based line numbers of one source file. Built once
/// per file (never per #Lstart-Lend slice) while total index memory stays
/// within `SourceCache::token_index_budget` (`W1-F24`).
struct TokenLines {
    lines: HashMap<TcfTokenKey, Vec<u32>>,
}

impl TokenLines {
    #[cfg(test)]
    fn build(text: &str) -> Self {
        Self::try_build(text, usize::MAX)
            .expect("unbounded build")
            .0
    }

    /// Build the token line index while strictly enforcing `max_bytes` on both
    /// temporary construction windows (O(16 KiB)) and retained allocations
    /// (`W1-F24`). Returns `None` if retaining the index would exceed `max_bytes`.
    fn try_build(text: &str, max_bytes: usize) -> Option<(Self, usize)> {
        const BUILD_WINDOW_BYTES: usize = 16 * 1024;
        const BUILD_OVERLAP_BYTES: usize = 512;
        if max_bytes == 0 {
            return None;
        }
        let mut lines: HashMap<TcfTokenKey, Vec<u32>> = HashMap::new();
        let entry_overhead = std::mem::size_of::<(TcfTokenKey, Vec<u32>)>() + 32;
        let mut used_bytes = 0usize;
        let mut exceeded = false;
        for_each_bounded_tcf_window(
            text,
            1,
            BUILD_WINDOW_BYTES,
            BUILD_OVERLAP_BYTES,
            |chunk, chunk_start_line, edges| {
                let proj = NfkcProjection::new(chunk);
                let newlines: Vec<usize> = chunk
                    .bytes()
                    .enumerate()
                    .filter_map(|(index, byte)| (byte == b'\n').then_some(index))
                    .collect();
                for span in extract_tcf_spans_bounded(&proj.text, edges) {
                    let original_byte = proj.original_start(span.start);
                    let line_offset =
                        newlines.partition_point(|position| *position < original_byte);
                    let line = chunk_start_line.saturating_add(line_offset as u32);
                    let key = span.key;
                    if let Some(vec) = lines.get_mut(&key) {
                        if vec.last().copied() == Some(line) {
                            continue;
                        }
                        let old_cap = vec.capacity();
                        vec.push(line);
                        let new_cap = vec.capacity();
                        if new_cap > old_cap {
                            used_bytes = used_bytes
                                .saturating_add((new_cap - old_cap) * std::mem::size_of::<u32>());
                        }
                    } else {
                        let key_bytes = entry_overhead + token_key_heap_bytes(&key);
                        let mut vec = Vec::with_capacity(1);
                        vec.push(line);
                        used_bytes = used_bytes
                            .saturating_add(key_bytes)
                            .saturating_add(vec.capacity() * std::mem::size_of::<u32>());
                        lines.insert(key, vec);
                    }
                    if used_bytes > max_bytes {
                        exceeded = true;
                        return false;
                    }
                }
                true
            },
        );
        if exceeded {
            return None;
        }
        for numbers in lines.values_mut() {
            if !numbers.is_sorted() {
                numbers.sort_unstable();
            }
            numbers.dedup();
        }
        Some((Self { lines }, used_bytes))
    }

    fn contains(&self, key: &TcfTokenKey) -> bool {
        self.lines.contains_key(key)
    }

    /// key occurs on a line in [start, end] (1-based, inclusive).
    fn contains_in_range(&self, key: &TcfTokenKey, start: u32, end: u32) -> bool {
        let Some(numbers) = self.lines.get(key) else {
            return false;
        };
        let index = numbers.partition_point(|line| *line < start);
        numbers.get(index).is_some_and(|line| *line <= end)
    }

    /// Whole-file grounding of one claim token. A `Count` token is also
    /// grounded by an unsigned bare number of the same value (the original
    /// `token_grounded_in_ref` rule: the quantifier word is not evidence by
    /// itself).
    fn grounded(&self, key: &TcfTokenKey) -> bool {
        match key {
            TcfTokenKey::Count { number, .. } => {
                self.contains(key)
                    || self.lines.contains_key(&TcfTokenKey::BareNumber {
                        negative: false,
                        number: number.clone(),
                    })
            }
            other => self.contains(other),
        }
    }

    /// Line-range form of [`TokenLines::grounded`].
    fn grounded_in_range(&self, key: &TcfTokenKey, start: u32, end: u32) -> bool {
        match key {
            TcfTokenKey::Count { number, .. } => {
                self.contains_in_range(key, start, end)
                    || self.contains_in_range(
                        &TcfTokenKey::BareNumber {
                            negative: false,
                            number: number.clone(),
                        },
                        start,
                        end,
                    )
            }
            other => self.contains_in_range(other, start, end),
        }
    }
}

/// str::lines() count of a text (the unit the #Lstart-Lend bounds address).
fn line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let newlines = text.bytes().filter(|byte| *byte == b'\n').count();
    if text.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

enum CachedSource {
    Text(Box<CachedText>),
    Failed(&'static str),
}

struct SourceCache {
    files: HashMap<FileIdentity, CachedSource>,
    total_bytes_read: usize,
    budget_cap: usize,
    single_file_cap: usize,
    token_index_bytes: usize,
    token_index_budget: usize,
}

impl SourceCache {
    fn new() -> Self {
        Self::with_limits(MAX_FILE_BYTES, MAX_TOTAL_SOURCE_BYTES)
    }

    fn with_limits(single_file_cap: usize, budget_cap: usize) -> Self {
        Self {
            files: HashMap::new(),
            total_bytes_read: 0,
            budget_cap,
            single_file_cap,
            token_index_bytes: 0,
            token_index_budget: budget_cap.min(MAX_TOKEN_INDEX_BYTES),
        }
    }

    /// Read from `reader` under both `single_file_cap` and the live cumulative
    /// `budget_cap`, charging every successful `read()` chunk immediately.
    ///
    /// - Only when `reader.has_trusted_metadata_size()` is `true` may `st_size`
    ///   short-circuit before reading (`> single_file_cap`, `> remaining`, or
    ///   `0` bytes at `remaining == 0`) or certify EOF on an exact cap hit.
    /// - When `has_trusted_metadata_size()` is `false` (virtual/FUSE/unknown
    ///   FS), `st_size` is NEVER trusted: `remaining == 0` fails closed with
    ///   `source_budget_exceeded`, while `remaining > 0` reads bounded bytes
    ///   until true EOF (`Ok(0)`), failing closed if the cap is reached first.
    fn read_bounded(
        &mut self,
        id: FileIdentity,
        reader: &mut dyn SizedRead,
    ) -> Result<&str, &'static str> {
        if !self.files.contains_key(&id) {
            let trusted_size = reader.has_trusted_metadata_size();
            let remaining = self.budget_cap.saturating_sub(self.total_bytes_read);

            let initial_cap = if trusted_size {
                let Ok(file_size) = reader.current_len() else {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_FILE_UNREADABLE));
                    return Err(REASON_FILE_UNREADABLE);
                };
                if file_size > self.single_file_cap as u64 {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_REF_TOO_LARGE));
                    return Err(REASON_REF_TOO_LARGE);
                }
                if file_size == 0 && remaining == 0 {
                    self.files.insert(
                        id,
                        CachedSource::Text(Box::new(CachedText {
                            text: String::new(),
                            line_count: 0,
                            tokens: None,
                            token_index_skipped: false,
                        })),
                    );
                    return match self.files.get(&id).expect("cached above") {
                        CachedSource::Text(text) => Ok(text.text.as_str()),
                        CachedSource::Failed(code) => Err(*code),
                    };
                }
                if remaining == 0 || file_size > remaining as u64 {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_SOURCE_BUDGET_EXCEEDED));
                    return Err(REASON_SOURCE_BUDGET_EXCEEDED);
                }
                file_size as usize
            } else {
                if remaining == 0 {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_SOURCE_BUDGET_EXCEEDED));
                    return Err(REASON_SOURCE_BUDGET_EXCEEDED);
                }
                remaining.min(self.single_file_cap).min(64 * 1024)
            };

            let mut bytes = Vec::with_capacity(initial_cap);
            let mut scratch = [0u8; 64 * 1024];
            let mut hit_eof = false;
            loop {
                let rem_file = self.single_file_cap.saturating_sub(bytes.len());
                let rem_total = self.budget_cap.saturating_sub(self.total_bytes_read);
                let want = scratch.len().min(rem_file).min(rem_total);
                if want == 0 {
                    break;
                }
                match reader.read(&mut scratch[..want]) {
                    Ok(0) => {
                        hit_eof = true;
                        break;
                    }
                    Ok(n) => {
                        self.total_bytes_read = self.total_bytes_read.saturating_add(n);
                        bytes.extend_from_slice(&scratch[..n]);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        self.files
                            .insert(id, CachedSource::Failed(REASON_FILE_UNREADABLE));
                        return Err(REASON_FILE_UNREADABLE);
                    }
                }
            }

            if !hit_eof
                && bytes.len() == self.single_file_cap
                && self.total_bytes_read < self.budget_cap
            {
                // Single-file cap reached while cumulative budget still has
                // headroom: perform a 1-byte EOF probe so an exact 4 MiB file
                // on an untrusted FS (e.g. OverlayFS/FUSE) succeeds while
                // 4 MiB + 1 B fails closed with `ref_too_large` (strictly
                // keeping `total_bytes_read <= budget_cap`).
                let mut probe = [0u8; 1];
                loop {
                    match reader.read(&mut probe) {
                        Ok(0) => {
                            hit_eof = true;
                            break;
                        }
                        Ok(n) => {
                            self.total_bytes_read = self.total_bytes_read.saturating_add(n);
                            self.files
                                .insert(id, CachedSource::Failed(REASON_REF_TOO_LARGE));
                            return Err(REASON_REF_TOO_LARGE);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            self.files
                                .insert(id, CachedSource::Failed(REASON_FILE_UNREADABLE));
                            return Err(REASON_FILE_UNREADABLE);
                        }
                    }
                }
            }

            if !hit_eof {
                if !trusted_size {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_SOURCE_BUDGET_EXCEEDED));
                    return Err(REASON_SOURCE_BUDGET_EXCEEDED);
                }
                let Ok(actual_len) = reader.current_len() else {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_FILE_UNREADABLE));
                    return Err(REASON_FILE_UNREADABLE);
                };
                if actual_len > self.single_file_cap as u64 {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_REF_TOO_LARGE));
                    return Err(REASON_REF_TOO_LARGE);
                }
                if actual_len > bytes.len() as u64 {
                    self.files
                        .insert(id, CachedSource::Failed(REASON_SOURCE_BUDGET_EXCEEDED));
                    return Err(REASON_SOURCE_BUDGET_EXCEEDED);
                }
            }

            if bytes.contains(&0x00) {
                self.files
                    .insert(id, CachedSource::Failed(REASON_REF_BINARY_OR_NON_UTF8));
                return Err(REASON_REF_BINARY_OR_NON_UTF8);
            }
            let Ok(text) = String::from_utf8(bytes) else {
                self.files
                    .insert(id, CachedSource::Failed(REASON_REF_BINARY_OR_NON_UTF8));
                return Err(REASON_REF_BINARY_OR_NON_UTF8);
            };
            self.files.insert(
                id,
                CachedSource::Text(Box::new(CachedText {
                    line_count: line_count(&text),
                    text,
                    tokens: None,
                    token_index_skipped: false,
                })),
            );
        }

        match self.files.get(&id).expect("cached above") {
            CachedSource::Text(text) => Ok(text.text.as_str()),
            CachedSource::Failed(code) => Err(*code),
        }
    }

    fn load_source(
        &mut self,
        workspace: &CanonicalRoot,
        protected_roots: &[PathBuf],
        input_tcf_ids: &BTreeSet<FileIdentity>,
        segments: &[String],
    ) -> Result<FileIdentity, &'static str> {
        let mut opened =
            walk_and_open_under_root(workspace, segments).map_err(|error| match error {
                OpenHandleError::NotFound => REASON_FILE_NOT_FOUND,
                OpenHandleError::PathEscape(_) => REASON_PATH_ESCAPE,
                OpenHandleError::Io(_) => REASON_FILE_UNREADABLE,
            })?;

        // Check handle-bound final path containment against protected roots &
        // nested `.am-context` segments (§2.2.3).
        if protected_roots
            .iter()
            .any(|protected| is_same_or_under(protected, &opened.final_path))
        {
            return Err(REASON_REF_SELF_ATTESTATION);
        }
        let Some(rel_final_segments) =
            strip_root_segments(&workspace.final_path, &opened.final_path)
        else {
            return Err(REASON_PATH_ESCAPE);
        };
        if rel_final_segments
            .iter()
            .any(|seg| seg.eq_ignore_ascii_case(AM_CONTEXT_DIR))
        {
            return Err(REASON_REF_SELF_ATTESTATION);
        }
        if input_tcf_ids.contains(&opened.identity) {
            return Err(REASON_REF_SELF_ATTESTATION);
        }
        check_evidence_nlink(opened.nlink)?;

        let identity = opened.identity;
        self.read_bounded(identity, &mut opened.file)?;
        Ok(identity)
    }

    /// The line count of a cached source file.
    fn cached_line_count(&self, id: FileIdentity) -> usize {
        match self.files.get(&id) {
            Some(CachedSource::Text(text)) => text.line_count,
            _ => 0,
        }
    }

    /// Check `claim_tokens` against a cached source file (whole file or
    /// 1-based inclusive `[start, end]` line range). Uses the cached
    /// `TokenLines` index while total index memory fits inside
    /// `self.token_index_budget`, and falls back to an exact bounded
    /// sliding-window scan with O(claim_tokens) memory when exhausted (`W1-F24`).
    fn ground_tokens(
        &mut self,
        id: FileIdentity,
        range: Option<(u32, u32)>,
        claim_tokens: &[ExtractedToken],
        grounded: &mut [bool],
    ) {
        let remaining_budget = self
            .token_index_budget
            .saturating_sub(self.token_index_bytes);
        let entry = self.files.get_mut(&id).expect("source was just loaded");
        let CachedSource::Text(text) = entry else {
            unreachable!("a failed source never reaches token grounding")
        };
        if text.tokens.is_none() && !text.token_index_skipped {
            if let Some((built, bytes)) = TokenLines::try_build(&text.text, remaining_budget) {
                text.tokens = Some(built);
                self.token_index_bytes = self.token_index_bytes.saturating_add(bytes);
            } else {
                text.token_index_skipped = true;
            }
        }
        if let Some(tokens) = text.tokens.as_ref() {
            for (token, is_hit) in claim_tokens.iter().zip(grounded.iter_mut()) {
                if *is_hit {
                    continue;
                }
                let found = match range {
                    Some((start, end)) => tokens.grounded_in_range(&token.key, start, end),
                    None => tokens.grounded(&token.key),
                };
                if found {
                    *is_hit = true;
                }
            }
            return;
        }
        // Bounded fallback: scan the target slice in ~64 KiB line-aligned
        // windows (1-line overlap so multi-line count/unit expressions stay
        // exact) without retaining any posting map.
        fallback_ground_tokens(&text.text, range, claim_tokens, grounded);
    }
}

fn fallback_ground_tokens(
    text: &str,
    range: Option<(u32, u32)>,
    claim_tokens: &[ExtractedToken],
    grounded: &mut [bool],
) {
    const WINDOW_BYTES: usize = 16 * 1024;
    const OVERLAP_BYTES: usize = 512;
    let slice: &str = match range {
        None => text,
        Some((start, end)) => {
            let mut line_no = 1u32;
            let mut byte_start = None;
            let mut byte_end = text.len();
            let mut pos = 0usize;
            for line in text.split_inclusive('\n') {
                if line_no == start {
                    byte_start = Some(pos);
                }
                pos += line.len();
                if line_no == end {
                    byte_end = pos;
                    break;
                }
                line_no = line_no.saturating_add(1);
            }
            match byte_start {
                Some(s) if s <= byte_end => &text[s..byte_end],
                _ => return,
            }
        }
    };
    for_each_bounded_tcf_window(slice, 1, WINDOW_BYTES, OVERLAP_BYTES, |buf, _, edges| {
        if buf.is_empty() || grounded.iter().all(|hit| *hit) {
            return false;
        }
        let proj = NfkcProjection::new(buf);
        for span in extract_tcf_spans_bounded(&proj.text, edges) {
            for (token, is_hit) in claim_tokens.iter().zip(grounded.iter_mut()) {
                if *is_hit {
                    continue;
                }
                let matched = match &token.key {
                    TcfTokenKey::Count { number, .. } => {
                        span.key == token.key
                            || matches!(
                                &span.key,
                                TcfTokenKey::BareNumber {
                                    negative: false,
                                    number: n
                                } if n == number
                            )
                    }
                    other => &span.key == other,
                };
                if matched {
                    *is_hit = true;
                }
            }
        }
        !grounded.iter().all(|hit| *hit)
    });
}

// ---------------------------------------------------------------------------
// Single-snapshot read-only anti-rebirth loader (§2.4)
// ---------------------------------------------------------------------------

const VFS_RO_NOCREATE_NAME: &str = "tcf_ro_nocreate";
const VFS_RO_LOCKED_IMMUTABLE_NAME: &str = "tcf_ro_locked_immutable";

/// Read-only SQLite VFS shims:
/// - `tcf_ro_nocreate`: synchronized live WAL / rollback-journal reads via
///   SQLite's default OS VFS + `?readonly_shm=1`, forbidding file creation,
///   writes, deletes, or `-shm` extension/deletion.
/// - `tcf_ro_locked_immutable`: wraps SQLite's default OS VFS (zero extra
///   `std::fs::File::open`/`close` on Unix, preserving same-process POSIX
///   `fcntl` locks via SQLite's `unixInodeInfo`), acquires and holds a real
///   `SQLITE_LOCK_SHARED` on `MAIN_DB` from `xOpen` until `xClose`, and sets
///   `SQLITE_IOCAP_IMMUTABLE` so offline WAL snapshots are read without
///   touching `-wal`/`-shm` while preventing concurrent `sqlite3WalClose`
///   from unlinking `-shm`.
mod sqlite_ro_vfs {
    use super::*;
    use std::ptr;

    const FCNTL_TCF_INSPECT_MAIN_HANDLE: c_int = 0x5443_4601;
    const FCNTL_TCF_SAMPLE_MAIN_SNAPSHOT: c_int = 0x5443_4602;

    #[cfg(unix)]
    type UnixOpenFn = unsafe extern "C" fn(*const c_char, c_int, c_int) -> c_int;

    #[cfg(unix)]
    static ORIG_UNIX_OPEN: std::sync::atomic::AtomicPtr<c_void> =
        std::sync::atomic::AtomicPtr::new(ptr::null_mut());

    #[cfg(unix)]
    static UNIX_OPEN_HOOK_INSTALLED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    #[cfg(unix)]
    static TCF_RO_OPEN_DEPTH: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    #[cfg(all(unix, test))]
    thread_local! {
        static TEST_NC_SHM_MAP_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static TEST_UNIX_OPEN_NON_FILE_REJECTS: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    #[cfg(all(unix, test))]
    pub(super) fn reset_thread_test_counters() {
        TEST_NC_SHM_MAP_CALLS.with(|c| c.set(0));
        TEST_UNIX_OPEN_NON_FILE_REJECTS.with(|c| c.set(0));
    }

    #[cfg(all(unix, test))]
    pub(super) fn read_thread_test_counters() -> (usize, usize) {
        let shm_calls = TEST_NC_SHM_MAP_CALLS.with(std::cell::Cell::get);
        let rejects = TEST_UNIX_OPEN_NON_FILE_REJECTS.with(std::cell::Cell::get);
        (shm_calls, rejects)
    }

    #[cfg(all(unix, test))]
    pub(super) fn is_unix_open_hook_installed() -> bool {
        UNIX_OPEN_HOOK_INSTALLED.load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(unix)]
    thread_local! {
        static IN_TCF_RO_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(unix)]
    struct TcfRoOpenGuard(bool);

    #[cfg(unix)]
    impl TcfRoOpenGuard {
        fn enter() -> Self {
            TCF_RO_OPEN_DEPTH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let prev = IN_TCF_RO_OPEN.with(|flag| {
                let old = flag.get();
                flag.set(true);
                old
            });
            Self(prev)
        }
    }

    #[cfg(unix)]
    impl Drop for TcfRoOpenGuard {
        fn drop(&mut self) {
            IN_TCF_RO_OPEN.with(|flag| flag.set(self.0));
            TCF_RO_OPEN_DEPTH.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Thread-local Unix `open` syscall hook installed ONCE before `main()` via
    /// the static process initializer (`tcf_install_unix_open_hook_at_init`) so
    /// SQLite's global `aSyscall` table is NEVER mutated at runtime.
    ///
    /// - Fast path: when `TCF_RO_OPEN_DEPTH == 0`, passes straight through to
    ///   `orig_open` without touching Rust TLS (safe during early C constructors
    ///   and zero overhead for non-TCF SQLite calls).
    /// - Non-TCF threads and SQLite's `/dev/null` guard pass straight through.
    /// - During `nc_vfs_open` / `nc_shm_map` / `li_vfs_open`, forces
    ///   `O_RDONLY | O_NONBLOCK | O_NOFOLLOW` without `O_CREAT | O_TRUNC` so a
    ///   writer-less FIFO (`learning.db` or `learning.db-shm`) can never block,
    ///   and rejects non-regular files on the opened fd via `ManuallyDrop`
    ///   (never closing any regular file fd, preserving POSIX `fcntl` locks).
    #[cfg(unix)]
    unsafe extern "C" fn tcf_unix_open_hook(
        path: *const c_char,
        flags: c_int,
        mode: c_int,
    ) -> c_int {
        let orig_ptr = ORIG_UNIX_OPEN.load(std::sync::atomic::Ordering::Acquire);
        if orig_ptr.is_null() {
            return -1;
        }
        let orig_open = std::mem::transmute::<*mut c_void, UnixOpenFn>(orig_ptr);
        if TCF_RO_OPEN_DEPTH.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return orig_open(path, flags, mode);
        }
        if !IN_TCF_RO_OPEN.with(std::cell::Cell::get) || path.is_null() {
            return orig_open(path, flags, mode);
        }
        if CStr::from_ptr(path).to_bytes() == b"/dev/null" {
            return orig_open(path, flags, mode);
        }
        let safe_flags = (flags & !(platform::O_CREAT | platform::O_TRUNC | platform::O_ACCMODE))
            | platform::O_RDONLY
            | platform::O_NONBLOCK
            | platform::O_NOFOLLOW;
        let fd = orig_open(path, safe_flags, mode);
        if fd < 0 {
            return fd;
        }
        let is_regular = {
            use std::os::unix::io::FromRawFd;
            let borrowed = std::mem::ManuallyDrop::new(File::from_raw_fd(fd));
            borrowed
                .metadata()
                .map(|meta| meta.is_file())
                .unwrap_or(false)
        };
        if !is_regular {
            #[cfg(test)]
            TEST_UNIX_OPEN_NON_FILE_REJECTS.with(|c| c.set(c.get() + 1));
            // Closing a FIFO/device/socket/dir fd never affects POSIX `fcntl`
            // locks on any regular database file.
            platform::close_raw_fd(fd);
            // Portably set `errno = ENOENT` so SQLite's `robust_open` loop
            // never sees a stale `EINTR` and retries forever.
            let _ = orig_open(c"".as_ptr(), platform::O_RDONLY, 0);
            return -1;
        }
        fd
    }

    /// Defense-in-depth serializer for idempotent Unix hook installation.
    #[cfg(unix)]
    static UNIX_OPEN_HOOK_INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Idempotently install `tcf_unix_open_hook` onto SQLite's `"unix"` VFS.
    ///
    /// # Safety
    /// Mutates SQLite's process-global `"unix"` VFS syscall table (`aSyscall`).
    /// The caller MUST guarantee that no concurrent SQLite activity exists
    /// anywhere in the process for the entire duration of this call (including
    /// `sqlite3_initialize`, `sqlite3_config`, opening or using any SQLite
    /// connection, or reading/writing SQLite's syscall table), and must invoke
    /// this only during single-threaded startup of an isolated `audit-tcf`
    /// process (or the `cfg(test)` unit-test runner's pre-main initializer).
    #[cfg(unix)]
    pub(super) unsafe fn init_unix_open_hook_once() -> Result<(), TcfError> {
        let _guard = UNIX_OPEN_HOOK_INIT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if UNIX_OPEN_HOOK_INSTALLED.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let init_rc = ffi::sqlite3_initialize();
        if init_rc != ffi::SQLITE_OK {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!("sqlite3_initialize() failed (rc={init_rc})"),
            ));
        }
        let base_vfs = ffi::sqlite3_vfs_find(c"unix".as_ptr());
        if base_vfs.is_null() {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                "SQLite \"unix\" VFS not found; cannot install non-blocking open guard",
            ));
        }
        let (Some(get_sc), Some(set_sc)) = ((*base_vfs).xGetSystemCall, (*base_vfs).xSetSystemCall)
        else {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                "SQLite \"unix\" VFS missing xGetSystemCall/xSetSystemCall",
            ));
        };
        let Some(orig_raw) = get_sc(base_vfs, c"open".as_ptr()) else {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                "SQLite \"unix\" VFS xGetSystemCall(\"open\") returned null",
            ));
        };
        ORIG_UNIX_OPEN.store(
            orig_raw as *mut c_void,
            std::sync::atomic::Ordering::Release,
        );
        let hook_raw =
            std::mem::transmute::<UnixOpenFn, unsafe extern "C" fn()>(tcf_unix_open_hook);
        let rc_sc = set_sc(base_vfs, c"open".as_ptr(), Some(hook_raw));
        if rc_sc != ffi::SQLITE_OK {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!("SQLite \"unix\" VFS xSetSystemCall(\"open\") failed (rc={rc_sc})"),
            ));
        }
        UNIX_OPEN_HOOK_INSTALLED.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    // Only compiled into the `cargo test --lib` unit-test runner binary (never
    // into `libagent_memory.rlib` linked by production binaries, `tests/*.rs`,
    // or external library hosts) so parallel lib unit tests run race-free.
    #[cfg(all(unix, test))]
    unsafe extern "C" fn tcf_install_unix_open_hook_for_unit_tests() {
        // SAFETY: Runs inside the dynamic loader's pre-main static initializer
        // section before `main()` starts, so the process is strictly
        // single-threaded with zero concurrent SQLite activity.
        let _ = init_unix_open_hook_once();
    }

    #[cfg(all(unix, test))]
    #[used]
    #[cfg_attr(
        any(target_os = "macos", target_os = "ios"),
        link_section = "__DATA,__mod_init_func"
    )]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "ios")),
        link_section = ".init_array"
    )]
    static TCF_UNIX_OPEN_HOOK_TEST_INIT: unsafe extern "C" fn() =
        tcf_install_unix_open_hook_for_unit_tests;

    pub(super) type MainHandleInspection = RawHandleInspection;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct MainSnapshotSample {
        pub(super) handle: MainHandleInspection,
        pub(super) file_size: i64,
        pub(super) header_len: usize,
        pub(super) header: [u8; 100],
    }

    unsafe fn inspect_base_sqlite_file(
        base_vfs: *mut ffi::sqlite3_vfs,
        inner: *mut ffi::sqlite3_file,
        inner_methods: *const ffi::sqlite3_io_methods,
    ) -> Result<MainHandleInspection, String> {
        if inner.is_null() || inner_methods.is_null() {
            return Err("SQLite inner file handle is null".into());
        }
        #[cfg(windows)]
        {
            let _ = base_vfs;
            let Some(fc) = (*inner_methods).xFileControl else {
                return Err("SQLite base VFS missing xFileControl".into());
            };
            let mut raw_handle: *mut c_void = ptr::null_mut();
            let rc = fc(
                inner,
                ffi::SQLITE_FCNTL_WIN32_GET_HANDLE,
                (&mut raw_handle as *mut *mut c_void).cast::<c_void>(),
            );
            if rc != ffi::SQLITE_OK || raw_handle.is_null() {
                return Err(format!("SQLITE_FCNTL_WIN32_GET_HANDLE failed (rc={rc})"));
            }
            platform::inspect_raw_win32_handle(raw_handle as isize)
                .map_err(|error| format!("failed to inspect SQLite Win32 handle: {error:?}"))
        }
        #[cfg(unix)]
        {
            // Bundled libsqlite3-sys 0.28.0 (SQLite 3.45.x) `struct unixFile`
            // layout (stable since SQLite 3.7):
            //   sqlite3_io_methods const *pMethod;
            //   sqlite3_vfs *pVfs;
            //   unixInodeInfo *pInode;
            //   int h;
            #[repr(C)]
            struct UnixFilePrefix {
                p_method: *const ffi::sqlite3_io_methods,
                p_vfs: *const ffi::sqlite3_vfs,
                p_inode: *const c_void,
                h: c_int,
            }

            if base_vfs.is_null()
                || (*base_vfs).zName.is_null()
                || CStr::from_ptr((*base_vfs).zName).to_bytes() != b"unix"
                || ((*base_vfs).szOsFile as usize) < std::mem::size_of::<UnixFilePrefix>()
            {
                return Err(
                    "SQLite default VFS is not \"unix\"; cannot verify underlying fd".into(),
                );
            }
            let prefix = &*(inner as *const UnixFilePrefix);
            if prefix.p_method != inner_methods || prefix.p_vfs != base_vfs || prefix.h < 0 {
                return Err("SQLite unixFile prefix mismatch; cannot verify underlying fd".into());
            }
            platform::inspect_borrowed_unix_fd(prefix.h)
        }
    }

    unsafe fn sample_base_sqlite_snapshot(
        base_vfs: *mut ffi::sqlite3_vfs,
        inner: *mut ffi::sqlite3_file,
        inner_methods: *const ffi::sqlite3_io_methods,
    ) -> Result<MainSnapshotSample, String> {
        let handle = inspect_base_sqlite_file(base_vfs, inner, inner_methods)?;
        let Some(x_file_size) = (*inner_methods).xFileSize else {
            return Err("SQLite base VFS missing xFileSize".into());
        };
        let mut file_size: ffi::sqlite3_int64 = -1;
        let size_rc = x_file_size(inner, &mut file_size);
        if size_rc != ffi::SQLITE_OK || file_size < 0 {
            return Err(format!("SQLite base xFileSize failed (rc={size_rc})"));
        }
        let header_len = (file_size as usize).min(100);
        let mut header = [0u8; 100];
        if header_len > 0 {
            let Some(x_read) = (*inner_methods).xRead else {
                return Err("SQLite base VFS missing xRead".into());
            };
            let read_rc = x_read(
                inner,
                header.as_mut_ptr().cast::<c_void>(),
                header_len as c_int,
                0,
            );
            if read_rc != ffi::SQLITE_OK {
                return Err(format!("SQLite base xRead(header) failed (rc={read_rc})"));
            }
        }
        Ok(MainSnapshotSample {
            handle,
            file_size,
            header_len,
            header,
        })
    }

    unsafe fn handle_tcf_file_control(
        base_vfs: *mut ffi::sqlite3_vfs,
        inner: *mut ffi::sqlite3_file,
        inner_methods: *const ffi::sqlite3_io_methods,
        op: c_int,
        p_arg: *mut c_void,
    ) -> Option<c_int> {
        if op == FCNTL_TCF_INSPECT_MAIN_HANDLE {
            if p_arg.is_null() {
                return Some(ffi::SQLITE_MISUSE);
            }
            let slot = &mut *(p_arg as *mut Option<Result<MainHandleInspection, String>>);
            *slot = Some(inspect_base_sqlite_file(base_vfs, inner, inner_methods));
            return Some(ffi::SQLITE_OK);
        }
        if op == FCNTL_TCF_SAMPLE_MAIN_SNAPSHOT {
            if p_arg.is_null() {
                return Some(ffi::SQLITE_MISUSE);
            }
            let slot = &mut *(p_arg as *mut Option<Result<MainSnapshotSample, String>>);
            *slot = Some(sample_base_sqlite_snapshot(base_vfs, inner, inner_methods));
            return Some(ffi::SQLITE_OK);
        }
        None
    }

    pub(super) fn inspect_conn_main_handle(
        conn: &Connection,
    ) -> Result<MainHandleInspection, TcfError> {
        let mut out: Option<Result<MainHandleInspection, String>> = None;
        let rc = unsafe {
            ffi::sqlite3_file_control(
                conn.handle(),
                c"main".as_ptr(),
                FCNTL_TCF_INSPECT_MAIN_HANDLE,
                (&mut out as *mut Option<Result<MainHandleInspection, String>>).cast::<c_void>(),
            )
        };
        if rc != ffi::SQLITE_OK {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!("SQLite main handle inspection failed (rc={rc})"),
            ));
        }
        match out {
            Some(Ok(info)) => Ok(info),
            Some(Err(msg)) => Err(TcfError::new(ERR_LEARNING_DB_ERROR, msg)),
            None => Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                "SQLite main handle inspection returned no result",
            )),
        }
    }

    pub(super) fn sample_conn_main_snapshot(
        conn: &Connection,
    ) -> Result<MainSnapshotSample, TcfError> {
        let mut out: Option<Result<MainSnapshotSample, String>> = None;
        let rc = unsafe {
            ffi::sqlite3_file_control(
                conn.handle(),
                c"main".as_ptr(),
                FCNTL_TCF_SAMPLE_MAIN_SNAPSHOT,
                (&mut out as *mut Option<Result<MainSnapshotSample, String>>).cast::<c_void>(),
            )
        };
        if rc != ffi::SQLITE_OK {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!("SQLite main snapshot sampling failed (rc={rc})"),
            ));
        }
        match out {
            Some(Ok(sample)) => Ok(sample),
            Some(Err(msg)) => Err(TcfError::new(ERR_LEARNING_DB_ERROR, msg)),
            None => Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                "SQLite main snapshot sampling returned no result",
            )),
        }
    }

    // -----------------------------------------------------------------------
    // 1. `tcf_ro_nocreate`: wraps the default OS VFS, forbids creating/writing/
    //    deleting/truncating any file, forbids extending/deleting `-shm`, and
    //    forwards URI `zName` verbatim so SQLite's native `?readonly_shm=1`
    //    opens `-shm` strictly read-only without `O_CREAT` or extra probe fds.
    // -----------------------------------------------------------------------

    #[repr(C)]
    struct NoCreateFile {
        base: ffi::sqlite3_file,
        inner_methods: *const ffi::sqlite3_io_methods,
        base_vfs: *mut ffi::sqlite3_vfs,
        #[cfg(windows)]
        shm_path_wide: *mut Vec<u16>,
    }

    const NOCREATE_INNER_OFFSET: usize = (std::mem::size_of::<NoCreateFile>() + 7) & !7;

    unsafe fn nocreate_inner(p_file: *mut ffi::sqlite3_file) -> *mut ffi::sqlite3_file {
        (p_file as *mut u8).add(NOCREATE_INNER_OFFSET) as *mut ffi::sqlite3_file
    }

    unsafe fn nocreate_inner_methods(
        p_file: *mut ffi::sqlite3_file,
    ) -> *const ffi::sqlite3_io_methods {
        (*(p_file as *const NoCreateFile)).inner_methods
    }

    unsafe extern "C" fn nc_close(p_file: *mut ffi::sqlite3_file) -> c_int {
        let wrapper = p_file as *mut NoCreateFile;
        let methods = (*wrapper).inner_methods;
        let inner = nocreate_inner(p_file);
        let rc = if !methods.is_null() {
            if let Some(close_fn) = (*methods).xClose {
                close_fn(inner)
            } else {
                ffi::SQLITE_OK
            }
        } else {
            ffi::SQLITE_OK
        };
        #[cfg(windows)]
        {
            if !(*wrapper).shm_path_wide.is_null() {
                drop(Box::from_raw((*wrapper).shm_path_wide));
                (*wrapper).shm_path_wide = ptr::null_mut();
            }
        }
        (*wrapper).inner_methods = ptr::null();
        (*wrapper).base_vfs = ptr::null_mut();
        rc
    }

    unsafe extern "C" fn nc_read(
        p_file: *mut ffi::sqlite3_file,
        buf: *mut c_void,
        amt: c_int,
        ofst: ffi::sqlite3_int64,
    ) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xRead {
            Some(f) => f(nocreate_inner(p_file), buf, amt, ofst),
            None => ffi::SQLITE_IOERR_READ,
        }
    }

    unsafe extern "C" fn nc_write(
        _p_file: *mut ffi::sqlite3_file,
        _buf: *const c_void,
        _amt: c_int,
        _ofst: ffi::sqlite3_int64,
    ) -> c_int {
        ffi::SQLITE_READONLY
    }

    unsafe extern "C" fn nc_truncate(
        _p_file: *mut ffi::sqlite3_file,
        _size: ffi::sqlite3_int64,
    ) -> c_int {
        ffi::SQLITE_READONLY
    }

    unsafe extern "C" fn nc_sync(_p_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
        ffi::SQLITE_READONLY
    }

    unsafe extern "C" fn nc_file_size(
        p_file: *mut ffi::sqlite3_file,
        p_size: *mut ffi::sqlite3_int64,
    ) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xFileSize {
            Some(f) => f(nocreate_inner(p_file), p_size),
            None => ffi::SQLITE_IOERR_FSTAT,
        }
    }

    unsafe extern "C" fn nc_lock(p_file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xLock {
            Some(f) => f(nocreate_inner(p_file), level),
            None => ffi::SQLITE_OK,
        }
    }

    unsafe extern "C" fn nc_unlock(p_file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xUnlock {
            Some(f) => f(nocreate_inner(p_file), level),
            None => ffi::SQLITE_OK,
        }
    }

    unsafe extern "C" fn nc_check_reserved_lock(
        p_file: *mut ffi::sqlite3_file,
        p_res: *mut c_int,
    ) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xCheckReservedLock {
            Some(f) => f(nocreate_inner(p_file), p_res),
            None => {
                if !p_res.is_null() {
                    *p_res = 0;
                }
                ffi::SQLITE_OK
            }
        }
    }

    unsafe extern "C" fn nc_file_control(
        p_file: *mut ffi::sqlite3_file,
        op: c_int,
        p_arg: *mut c_void,
    ) -> c_int {
        let wrapper = p_file as *const NoCreateFile;
        let methods = (*wrapper).inner_methods;
        let inner = nocreate_inner(p_file);
        if let Some(rc) = handle_tcf_file_control((*wrapper).base_vfs, inner, methods, op, p_arg) {
            return rc;
        }
        // Reject mutating/sizing file-control hints on read-only handles.
        if matches!(
            op,
            ffi::SQLITE_FCNTL_SIZE_HINT
                | ffi::SQLITE_FCNTL_CHUNK_SIZE
                | ffi::SQLITE_FCNTL_PERSIST_WAL
        ) {
            return ffi::SQLITE_NOTFOUND;
        }
        match (*methods).xFileControl {
            Some(f) => f(inner, op, p_arg),
            None => ffi::SQLITE_NOTFOUND,
        }
    }

    unsafe extern "C" fn nc_sector_size(p_file: *mut ffi::sqlite3_file) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xSectorSize {
            Some(f) => f(nocreate_inner(p_file)),
            None => 4096,
        }
    }

    unsafe extern "C" fn nc_device_characteristics(p_file: *mut ffi::sqlite3_file) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xDeviceCharacteristics {
            Some(f) => f(nocreate_inner(p_file)),
            None => 0,
        }
    }

    unsafe extern "C" fn nc_shm_map(
        p_file: *mut ffi::sqlite3_file,
        i_pg: c_int,
        pgsz: c_int,
        b_extend: c_int,
        pp: *mut *mut c_void,
    ) -> c_int {
        if !pp.is_null() {
            *pp = ptr::null_mut();
        }
        if b_extend != 0 {
            return ffi::SQLITE_READONLY_CANTINIT;
        }
        // On Windows, bundled SQLite 3.54.1's `winHandleOpen` passes
        // `OPEN_ALWAYS` even under `?readonly_shm=1`, which would create an
        // empty `-shm` file if `-shm` is absent or disappears before
        // `xShmMap`. Pin the existing `-shm` with `OPEN_EXISTING` and SQLite's
        // own `FILE_SHARE_READ | FILE_SHARE_WRITE` share mode (no delete
        // share) across `xShmMap` so NTFS forbids deletion/recreation and a
        // missing `-shm` fails closed with `SQLITE_READONLY_CANTINIT` (`FIN-F14`).
        #[cfg(windows)]
        let _shm_pin = {
            let wrapper = p_file as *const NoCreateFile;
            let shm_ptr = (*wrapper).shm_path_wide;
            if shm_ptr.is_null() {
                return ffi::SQLITE_READONLY_CANTINIT;
            }
            match platform::pin_existing_readonly_shm(&*shm_ptr) {
                Some(pin) => pin,
                None => return ffi::SQLITE_READONLY_CANTINIT,
            }
        };
        // Delegate directly to SQLite's underlying VFS (which honors
        // `?readonly_shm=1` natively without O_CREAT or any extra probe fd).
        #[cfg(all(unix, test))]
        TEST_NC_SHM_MAP_CALLS.with(|c| c.set(c.get() + 1));
        #[cfg(unix)]
        let _ro_open_guard = TcfRoOpenGuard::enter();
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xShmMap {
            Some(f) => f(nocreate_inner(p_file), i_pg, pgsz, 0, pp),
            None => ffi::SQLITE_READONLY_CANTINIT,
        }
    }

    unsafe extern "C" fn nc_shm_lock(
        p_file: *mut ffi::sqlite3_file,
        offset: c_int,
        n: c_int,
        flags: c_int,
    ) -> c_int {
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xShmLock {
            Some(f) => f(nocreate_inner(p_file), offset, n, flags),
            None => ffi::SQLITE_READONLY_CANTINIT,
        }
    }

    unsafe extern "C" fn nc_shm_barrier(p_file: *mut ffi::sqlite3_file) {
        let methods = nocreate_inner_methods(p_file);
        if let Some(f) = (*methods).xShmBarrier {
            f(nocreate_inner(p_file));
        }
    }

    unsafe extern "C" fn nc_shm_unmap(
        p_file: *mut ffi::sqlite3_file,
        _delete_flag: c_int,
    ) -> c_int {
        // Never allow our read-only handle to delete an existing `-shm` file.
        let methods = nocreate_inner_methods(p_file);
        match (*methods).xShmUnmap {
            Some(f) => f(nocreate_inner(p_file), 0),
            None => ffi::SQLITE_OK,
        }
    }

    static NOCREATE_IO_V1: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
        iVersion: 1,
        xClose: Some(nc_close),
        xRead: Some(nc_read),
        xWrite: Some(nc_write),
        xTruncate: Some(nc_truncate),
        xSync: Some(nc_sync),
        xFileSize: Some(nc_file_size),
        xLock: Some(nc_lock),
        xUnlock: Some(nc_unlock),
        xCheckReservedLock: Some(nc_check_reserved_lock),
        xFileControl: Some(nc_file_control),
        xSectorSize: Some(nc_sector_size),
        xDeviceCharacteristics: Some(nc_device_characteristics),
        xShmMap: None,
        xShmLock: None,
        xShmBarrier: None,
        xShmUnmap: None,
        xFetch: None,
        xUnfetch: None,
    };

    static NOCREATE_IO_V2: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
        iVersion: 2,
        xClose: Some(nc_close),
        xRead: Some(nc_read),
        xWrite: Some(nc_write),
        xTruncate: Some(nc_truncate),
        xSync: Some(nc_sync),
        xFileSize: Some(nc_file_size),
        xLock: Some(nc_lock),
        xUnlock: Some(nc_unlock),
        xCheckReservedLock: Some(nc_check_reserved_lock),
        xFileControl: Some(nc_file_control),
        xSectorSize: Some(nc_sector_size),
        xDeviceCharacteristics: Some(nc_device_characteristics),
        xShmMap: Some(nc_shm_map),
        xShmLock: Some(nc_shm_lock),
        xShmBarrier: Some(nc_shm_barrier),
        xShmUnmap: Some(nc_shm_unmap),
        xFetch: None,
        xUnfetch: None,
    };

    unsafe extern "C" fn nc_vfs_open(
        p_vfs: *mut ffi::sqlite3_vfs,
        z_name: ffi::sqlite3_filename,
        p_file: *mut ffi::sqlite3_file,
        flags: c_int,
        p_out_flags: *mut c_int,
    ) -> c_int {
        (*p_file).pMethods = ptr::null();
        #[cfg(windows)]
        {
            (*(p_file as *mut NoCreateFile)).shm_path_wide = ptr::null_mut();
        }
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        let Some(base_open) = (*base_vfs).xOpen else {
            return ffi::SQLITE_CANTOPEN;
        };
        if z_name.is_null() {
            return ffi::SQLITE_READONLY;
        }
        // Strip create/readwrite/exclusive and force read-only on main DB, WAL,
        // and journal files so a missing `-wal` fails with SQLITE_CANTOPEN
        // instead of creating a sidecar file on disk. Add `SQLITE_OPEN_NOFOLLOW`
        // on MAIN_DB so symlinks cannot be slipped into the already-resolved target path.
        let mut ro_flags = flags;
        if flags
            & (ffi::SQLITE_OPEN_MAIN_DB
                | ffi::SQLITE_OPEN_WAL
                | ffi::SQLITE_OPEN_MAIN_JOURNAL
                | ffi::SQLITE_OPEN_SUBJOURNAL
                | ffi::SQLITE_OPEN_SUPER_JOURNAL)
            != 0
        {
            ro_flags &= !(ffi::SQLITE_OPEN_CREATE
                | ffi::SQLITE_OPEN_READWRITE
                | ffi::SQLITE_OPEN_EXCLUSIVE);
            ro_flags |= ffi::SQLITE_OPEN_READONLY;
            if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
                ro_flags |= ffi::SQLITE_OPEN_NOFOLLOW;
            }
        } else {
            return ffi::SQLITE_READONLY;
        }

        let inner = nocreate_inner(p_file);
        (*inner).pMethods = ptr::null();
        // Forward `z_name` verbatim to preserve SQLite's double-NUL URI
        // parameters (specifically `?readonly_shm=1`).
        #[cfg(unix)]
        let _ro_open_guard = TcfRoOpenGuard::enter();
        let rc = base_open(base_vfs, z_name, inner, ro_flags, p_out_flags);
        if rc != ffi::SQLITE_OK {
            return rc;
        }
        if !p_out_flags.is_null() {
            *p_out_flags = (*p_out_flags & !ffi::SQLITE_OPEN_READWRITE) | ffi::SQLITE_OPEN_READONLY;
        }
        let inner_methods = (*inner).pMethods;
        if inner_methods.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }

        let wrapper = p_file as *mut NoCreateFile;
        (*wrapper).inner_methods = inner_methods;
        (*wrapper).base_vfs = base_vfs;
        #[cfg(windows)]
        {
            (*wrapper).shm_path_wide = if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
                std::ffi::CStr::from_ptr(z_name)
                    .to_str()
                    .ok()
                    .map(|path_str| {
                        let mut wide: Vec<u16> = format!("{path_str}-shm").encode_utf16().collect();
                        wide.push(0);
                        Box::into_raw(Box::new(wide))
                    })
                    .unwrap_or(ptr::null_mut())
            } else {
                ptr::null_mut()
            };
        }
        (*wrapper).base.pMethods = if (*inner_methods).iVersion >= 2 {
            &NOCREATE_IO_V2
        } else {
            &NOCREATE_IO_V1
        };
        ffi::SQLITE_OK
    }

    unsafe extern "C" fn ro_vfs_delete(
        _p_vfs: *mut ffi::sqlite3_vfs,
        _z_name: *const c_char,
        _sync_dir: c_int,
    ) -> c_int {
        ffi::SQLITE_READONLY
    }

    unsafe extern "C" fn nc_vfs_access(
        p_vfs: *mut ffi::sqlite3_vfs,
        z_name: *const c_char,
        flags: c_int,
        p_res_out: *mut c_int,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xAccess {
            Some(f) => f(base_vfs, z_name, flags, p_res_out),
            None => ffi::SQLITE_IOERR_ACCESS,
        }
    }

    unsafe extern "C" fn base_vfs_full_pathname(
        p_vfs: *mut ffi::sqlite3_vfs,
        z_name: *const c_char,
        n_out: c_int,
        z_out: *mut c_char,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xFullPathname {
            Some(f) => f(base_vfs, z_name, n_out, z_out),
            None => ffi::SQLITE_CANTOPEN,
        }
    }

    unsafe extern "C" fn base_vfs_randomness(
        p_vfs: *mut ffi::sqlite3_vfs,
        n_byte: c_int,
        z_out: *mut c_char,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xRandomness {
            Some(f) => f(base_vfs, n_byte, z_out),
            None => 0,
        }
    }

    unsafe extern "C" fn base_vfs_sleep(
        p_vfs: *mut ffi::sqlite3_vfs,
        microseconds: c_int,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xSleep {
            Some(f) => f(base_vfs, microseconds),
            None => 0,
        }
    }

    unsafe extern "C" fn base_vfs_current_time(
        p_vfs: *mut ffi::sqlite3_vfs,
        p_time: *mut f64,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xCurrentTime {
            Some(f) => f(base_vfs, p_time),
            None => ffi::SQLITE_OK,
        }
    }

    unsafe extern "C" fn base_vfs_get_last_error(
        p_vfs: *mut ffi::sqlite3_vfs,
        n_buf: c_int,
        z_buf: *mut c_char,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xGetLastError {
            Some(f) => f(base_vfs, n_buf, z_buf),
            None => 0,
        }
    }

    unsafe extern "C" fn base_vfs_current_time_int64(
        p_vfs: *mut ffi::sqlite3_vfs,
        p_time: *mut ffi::sqlite3_int64,
    ) -> c_int {
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        match (*base_vfs).xCurrentTimeInt64 {
            Some(f) => f(base_vfs, p_time),
            None => ffi::SQLITE_OK,
        }
    }

    // -----------------------------------------------------------------------
    // 2. `tcf_ro_locked_immutable`: wraps the default OS VFS (going through
    //    SQLite's own `unixInodeInfo` deferred-close lock manager on Unix),
    //    acquires `SQLITE_LOCK_SHARED` on `MAIN_DB` during `xOpen`, holds it
    //    unbroken until `xClose`, and sets `SQLITE_IOCAP_IMMUTABLE` so offline
    //    WAL snapshots never touch `-wal`/`-shm` while physically blocking
    //    `sqlite3WalClose` from unlinking `-shm` during `[T0, T2]`.
    // -----------------------------------------------------------------------

    #[repr(C)]
    struct LockedImmutableFile {
        base: ffi::sqlite3_file,
        inner_methods: *const ffi::sqlite3_io_methods,
        base_vfs: *mut ffi::sqlite3_vfs,
        locked_shared: bool,
    }

    const LOCKED_IMMUTABLE_INNER_OFFSET: usize =
        (std::mem::size_of::<LockedImmutableFile>() + 7) & !7;

    unsafe fn li_inner(p_file: *mut ffi::sqlite3_file) -> *mut ffi::sqlite3_file {
        (p_file as *mut u8).add(LOCKED_IMMUTABLE_INNER_OFFSET) as *mut ffi::sqlite3_file
    }

    unsafe fn li_inner_methods(p_file: *mut ffi::sqlite3_file) -> *const ffi::sqlite3_io_methods {
        (*(p_file as *const LockedImmutableFile)).inner_methods
    }

    unsafe extern "C" fn li_close(p_file: *mut ffi::sqlite3_file) -> c_int {
        let wrapper = p_file as *mut LockedImmutableFile;
        let methods = (*wrapper).inner_methods;
        let inner = li_inner(p_file);
        if !methods.is_null() && (*wrapper).locked_shared {
            if let Some(unlock_fn) = (*methods).xUnlock {
                let _ = unlock_fn(inner, ffi::SQLITE_LOCK_NONE);
            }
            (*wrapper).locked_shared = false;
        }
        let rc = if !methods.is_null() {
            if let Some(close_fn) = (*methods).xClose {
                close_fn(inner)
            } else {
                ffi::SQLITE_OK
            }
        } else {
            ffi::SQLITE_OK
        };
        (*wrapper).inner_methods = ptr::null();
        (*wrapper).base_vfs = ptr::null_mut();
        rc
    }

    unsafe extern "C" fn li_read(
        p_file: *mut ffi::sqlite3_file,
        buf: *mut c_void,
        amt: c_int,
        ofst: ffi::sqlite3_int64,
    ) -> c_int {
        let methods = li_inner_methods(p_file);
        match (*methods).xRead {
            Some(f) => f(li_inner(p_file), buf, amt, ofst),
            None => ffi::SQLITE_IOERR_READ,
        }
    }

    unsafe extern "C" fn li_file_size(
        p_file: *mut ffi::sqlite3_file,
        p_size: *mut ffi::sqlite3_int64,
    ) -> c_int {
        let methods = li_inner_methods(p_file);
        match (*methods).xFileSize {
            Some(f) => f(li_inner(p_file), p_size),
            None => ffi::SQLITE_IOERR_FSTAT,
        }
    }

    unsafe extern "C" fn li_lock(_p_file: *mut ffi::sqlite3_file, _level: c_int) -> c_int {
        // `SQLITE_LOCK_SHARED` is already acquired in `li_vfs_open` and held
        // unbroken until `li_close`.
        ffi::SQLITE_OK
    }

    unsafe extern "C" fn li_unlock(_p_file: *mut ffi::sqlite3_file, _level: c_int) -> c_int {
        // Keep `SQLITE_LOCK_SHARED` held until `li_close` so T2 post-check
        // executes under the same unbroken OS lock.
        ffi::SQLITE_OK
    }

    unsafe extern "C" fn li_check_reserved_lock(
        p_file: *mut ffi::sqlite3_file,
        p_res: *mut c_int,
    ) -> c_int {
        let methods = li_inner_methods(p_file);
        match (*methods).xCheckReservedLock {
            Some(f) => f(li_inner(p_file), p_res),
            None => {
                if !p_res.is_null() {
                    *p_res = 0;
                }
                ffi::SQLITE_OK
            }
        }
    }

    unsafe extern "C" fn li_file_control(
        p_file: *mut ffi::sqlite3_file,
        op: c_int,
        p_arg: *mut c_void,
    ) -> c_int {
        let wrapper = p_file as *const LockedImmutableFile;
        let methods = (*wrapper).inner_methods;
        let inner = li_inner(p_file);
        if let Some(rc) = handle_tcf_file_control((*wrapper).base_vfs, inner, methods, op, p_arg) {
            return rc;
        }
        if matches!(
            op,
            ffi::SQLITE_FCNTL_SIZE_HINT
                | ffi::SQLITE_FCNTL_CHUNK_SIZE
                | ffi::SQLITE_FCNTL_PERSIST_WAL
        ) {
            return ffi::SQLITE_NOTFOUND;
        }
        match (*methods).xFileControl {
            Some(f) => f(inner, op, p_arg),
            None => ffi::SQLITE_NOTFOUND,
        }
    }

    unsafe extern "C" fn li_sector_size(p_file: *mut ffi::sqlite3_file) -> c_int {
        let methods = li_inner_methods(p_file);
        match (*methods).xSectorSize {
            Some(f) => f(li_inner(p_file)),
            None => 4096,
        }
    }

    unsafe extern "C" fn li_device_characteristics(p_file: *mut ffi::sqlite3_file) -> c_int {
        let methods = li_inner_methods(p_file);
        let base_chars = match (*methods).xDeviceCharacteristics {
            Some(f) => f(li_inner(p_file)),
            None => 0,
        };
        base_chars | ffi::SQLITE_IOCAP_IMMUTABLE
    }

    static LOCKED_IMMUTABLE_IO_V1: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
        iVersion: 1,
        xClose: Some(li_close),
        xRead: Some(li_read),
        xWrite: Some(nc_write),
        xTruncate: Some(nc_truncate),
        xSync: Some(nc_sync),
        xFileSize: Some(li_file_size),
        xLock: Some(li_lock),
        xUnlock: Some(li_unlock),
        xCheckReservedLock: Some(li_check_reserved_lock),
        xFileControl: Some(li_file_control),
        xSectorSize: Some(li_sector_size),
        xDeviceCharacteristics: Some(li_device_characteristics),
        xShmMap: None,
        xShmLock: None,
        xShmBarrier: None,
        xShmUnmap: None,
        xFetch: None,
        xUnfetch: None,
    };

    unsafe extern "C" fn li_vfs_open(
        p_vfs: *mut ffi::sqlite3_vfs,
        z_name: ffi::sqlite3_filename,
        p_file: *mut ffi::sqlite3_file,
        flags: c_int,
        p_out_flags: *mut c_int,
    ) -> c_int {
        (*p_file).pMethods = ptr::null();
        #[cfg(windows)]
        {
            (*(p_file as *mut NoCreateFile)).shm_path_wide = ptr::null_mut();
        }
        let base_vfs = (*p_vfs).pAppData as *mut ffi::sqlite3_vfs;
        let Some(base_open) = (*base_vfs).xOpen else {
            return ffi::SQLITE_CANTOPEN;
        };
        if (flags & ffi::SQLITE_OPEN_MAIN_DB) == 0 || z_name.is_null() {
            return ffi::SQLITE_READONLY;
        }
        let mut ro_flags = flags;
        ro_flags &=
            !(ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_EXCLUSIVE);
        ro_flags |= ffi::SQLITE_OPEN_READONLY | ffi::SQLITE_OPEN_NOFOLLOW;

        let inner = li_inner(p_file);
        (*inner).pMethods = ptr::null();
        let rc = {
            #[cfg(unix)]
            let _ro_open_guard = TcfRoOpenGuard::enter();
            base_open(base_vfs, z_name, inner, ro_flags, p_out_flags)
        };
        if rc != ffi::SQLITE_OK {
            return rc;
        }
        let inner_methods = (*inner).pMethods;
        if inner_methods.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }

        // Acquire a real SQLite-compatible `SQLITE_LOCK_SHARED` immediately
        // before exposing the handle. If locking fails (e.g. `SQLITE_BUSY`),
        // close `inner` cleanly without leaking any fd/handle.
        let lock_rc = match (*inner_methods).xLock {
            Some(lock_fn) => lock_fn(inner, ffi::SQLITE_LOCK_SHARED),
            None => ffi::SQLITE_CANTOPEN,
        };
        if lock_rc != ffi::SQLITE_OK {
            if let Some(close_fn) = (*inner_methods).xClose {
                let _ = close_fn(inner);
            }
            (*inner).pMethods = ptr::null();
            return lock_rc;
        }

        if !p_out_flags.is_null() {
            *p_out_flags = (*p_out_flags & !ffi::SQLITE_OPEN_READWRITE) | ffi::SQLITE_OPEN_READONLY;
        }
        let wrapper = p_file as *mut LockedImmutableFile;
        (*wrapper).inner_methods = inner_methods;
        (*wrapper).base_vfs = base_vfs;
        (*wrapper).locked_shared = true;
        (*wrapper).base.pMethods = &LOCKED_IMMUTABLE_IO_V1;
        ffi::SQLITE_OK
    }

    unsafe extern "C" fn li_vfs_access(
        _p_vfs: *mut ffi::sqlite3_vfs,
        _z_name: *const c_char,
        _flags: c_int,
        p_res_out: *mut c_int,
    ) -> c_int {
        if !p_res_out.is_null() {
            *p_res_out = 0;
        }
        ffi::SQLITE_OK
    }

    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

    /// Register both process-wide read-only SQLite VFS shims once.
    pub(super) fn ensure_registered() -> Result<(), TcfError> {
        let res = REGISTERED.get_or_init(|| unsafe {
            let base_vfs = ffi::sqlite3_vfs_find(ptr::null());
            if base_vfs.is_null() {
                return Err("default SQLite VFS not found".into());
            }

            #[cfg(unix)]
            {
                if (*base_vfs).zName.is_null()
                    || CStr::from_ptr((*base_vfs).zName).to_bytes() != b"unix"
                {
                    return Err(
                        "default SQLite Unix VFS is not \"unix\"; cannot verify non-blocking open guard"
                            .into(),
                    );
                }
                // Never mutate SQLite's global `aSyscall` table at runtime:
                // verify the isolated `audit-tcf` process entry point (or test
                // runner init) installed the non-blocking Unix open guard.
                if !UNIX_OPEN_HOOK_INSTALLED.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(
                        "SQLite \"unix\" VFS non-blocking open guard is not installed; \
                         run via the isolated `agent-memory audit-tcf` process or call \
                         `init_unix_audit_tcf_process()` before any concurrent SQLite activity"
                            .into(),
                    );
                }
            }

            let nc_name = CString::new(VFS_RO_NOCREATE_NAME).expect("static vfs name");
            let nc_vfs = Box::new(ffi::sqlite3_vfs {
                iVersion: (*base_vfs).iVersion.min(2),
                szOsFile: (NOCREATE_INNER_OFFSET as c_int) + (*base_vfs).szOsFile,
                mxPathname: (*base_vfs).mxPathname,
                pNext: ptr::null_mut(),
                zName: nc_name.into_raw(),
                pAppData: base_vfs as *mut c_void,
                xOpen: Some(nc_vfs_open),
                xDelete: Some(ro_vfs_delete),
                xAccess: Some(nc_vfs_access),
                xFullPathname: Some(base_vfs_full_pathname),
                xDlOpen: None,
                xDlError: None,
                xDlSym: None,
                xDlClose: None,
                xRandomness: Some(base_vfs_randomness),
                xSleep: Some(base_vfs_sleep),
                xCurrentTime: Some(base_vfs_current_time),
                xGetLastError: Some(base_vfs_get_last_error),
                xCurrentTimeInt64: Some(base_vfs_current_time_int64),
                xSetSystemCall: None,
                xGetSystemCall: None,
                xNextSystemCall: None,
            });
            let rc1 = ffi::sqlite3_vfs_register(Box::into_raw(nc_vfs), 0);
            if rc1 != ffi::SQLITE_OK {
                return Err(format!(
                    "sqlite3_vfs_register({VFS_RO_NOCREATE_NAME}) failed (rc={rc1})"
                ));
            }

            let li_name = CString::new(VFS_RO_LOCKED_IMMUTABLE_NAME).expect("static vfs name");
            let li_vfs = Box::new(ffi::sqlite3_vfs {
                iVersion: (*base_vfs).iVersion.min(2),
                szOsFile: (LOCKED_IMMUTABLE_INNER_OFFSET as c_int) + (*base_vfs).szOsFile,
                mxPathname: (*base_vfs).mxPathname,
                pNext: ptr::null_mut(),
                zName: li_name.into_raw(),
                pAppData: base_vfs as *mut c_void,
                xOpen: Some(li_vfs_open),
                xDelete: Some(ro_vfs_delete),
                xAccess: Some(li_vfs_access),
                xFullPathname: Some(base_vfs_full_pathname),
                xDlOpen: None,
                xDlError: None,
                xDlSym: None,
                xDlClose: None,
                xRandomness: Some(base_vfs_randomness),
                xSleep: Some(base_vfs_sleep),
                xCurrentTime: Some(base_vfs_current_time),
                xGetLastError: Some(base_vfs_get_last_error),
                xCurrentTimeInt64: Some(base_vfs_current_time_int64),
                xSetSystemCall: None,
                xGetSystemCall: None,
                xNextSystemCall: None,
            });
            let rc2 = ffi::sqlite3_vfs_register(Box::into_raw(li_vfs), 0);
            if rc2 != ffi::SQLITE_OK {
                return Err(format!(
                    "sqlite3_vfs_register({VFS_RO_LOCKED_IMMUTABLE_NAME}) failed (rc={rc2})"
                ));
            }

            Ok(())
        });
        match res {
            Ok(()) => Ok(()),
            Err(msg) => Err(TcfError::new(ERR_LEARNING_DB_ERROR, msg.clone())),
        }
    }
}

fn percent_encode_uri_path(path: &str, out: &mut String) {
    for &b in path.as_bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b':' | b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
}

/// Build a SQLite RFC 3986 `file:` URI with `?readonly_shm=1` for a Windows path.
///
/// - Drive paths (`C:\a\b`, `\\?\C:\a\b`) -> `file:///C:/a/b?readonly_shm=1`
/// - UNC paths (`\\server\share\a\b`, `\\?\UNC\server\share\a\b`) ->
///   `file:////server/share/a/b?readonly_shm=1` (empty authority, accepted by
///   SQLite's default build without `SQLITE_ALLOW_URI_AUTHORITY`).
#[cfg_attr(not(windows), allow(dead_code))]
fn sqlite_readonly_shm_uri_windows(raw: &str) -> String {
    let (prefix, rest) = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        ("file:////", unc.replace('\\', "/"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        let normalized = stripped.replace('\\', "/");
        if normalized.starts_with('/') {
            ("file://", normalized)
        } else {
            ("file:///", normalized)
        }
    } else if let Some(unc) = raw.strip_prefix(r"\\") {
        ("file:////", unc.replace('\\', "/"))
    } else {
        let normalized = raw.replace('\\', "/");
        if normalized.starts_with('/') {
            ("file://", normalized)
        } else {
            ("file:///", normalized)
        }
    };
    let mut out = String::with_capacity(prefix.len() + rest.len() + 32);
    out.push_str(prefix);
    percent_encode_uri_path(&rest, &mut out);
    out.push_str("?readonly_shm=1");
    out
}

/// Build a SQLite RFC 3986 `file:` URI with `?readonly_shm=1` for a Unix path.
///
/// Never replaces literal `\` with `/`: on Unix `\` is an ordinary filename
/// character and must be percent-encoded as `%5C`.
#[cfg_attr(windows, allow(dead_code))]
fn sqlite_readonly_shm_uri_unix(raw: &str) -> String {
    let prefix = if raw.starts_with('/') {
        "file://"
    } else {
        "file:///"
    };
    let mut out = String::with_capacity(prefix.len() + raw.len() + 32);
    out.push_str(prefix);
    percent_encode_uri_path(raw, &mut out);
    out.push_str("?readonly_shm=1");
    out
}

fn sqlite_readonly_shm_file_uri(abs_path: &Path) -> Result<String, TcfError> {
    let raw = abs_path.to_str().ok_or_else(|| {
        TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "learning database path is not valid UTF-8: {}",
                abs_path.display()
            ),
        )
    })?;
    #[cfg(windows)]
    {
        Ok(sqlite_readonly_shm_uri_windows(raw))
    }
    #[cfg(not(windows))]
    {
        Ok(sqlite_readonly_shm_uri_unix(raw))
    }
}

#[derive(Debug, Clone)]
struct DbTargetBinding {
    file_id: FileIdentity,
    target_path: PathBuf,
    target_wal_path: PathBuf,
    target_shm_path: PathBuf,
    target_journal_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SidecarPresence {
    wal_nonempty: bool,
    shm_absent: bool,
    journal_absent: bool,
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn paths_equal_platform(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Bind `db_path` to its canonical real target path and physical file identity,
/// enforcing `nlink == 1` (rejecting hardlink aliases whose authoritative `-wal`
/// directory is ambiguous).
///
/// On Unix this uses ONLY `realpath`/`lstat`/`stat` — ZERO `File::open`/`close`
/// calls — so same-process POSIX `fcntl` advisory locks held by other SQLite
/// connections in the process are never disrupted.
fn resolve_db_target_binding(db_path: &Path) -> Result<DbTargetBinding, TcfError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let target_path = fs::canonicalize(db_path).map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot resolve learning database {}: {error}",
                    db_path.display()
                ),
            )
        })?;
        let target_meta = fs::symlink_metadata(&target_path).map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot lstat learning database target {}: {error}",
                    target_path.display()
                ),
            )
        })?;
        if target_meta.file_type().is_symlink() || !target_meta.is_file() {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database {} is not a regular file",
                    target_path.display()
                ),
            ));
        }
        if target_meta.nlink() != 1 {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database {} must have nlink == 1 (hardlink alias rejected)",
                    target_path.display()
                ),
            ));
        }
        let file_id = FileIdentity::Unix {
            dev: target_meta.dev(),
            ino: target_meta.ino(),
        };
        let db_meta = fs::metadata(db_path).map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot stat learning database {}: {error}",
                    db_path.display()
                ),
            )
        })?;
        if !db_meta.is_file()
            || db_meta.nlink() != 1
            || (FileIdentity::Unix {
                dev: db_meta.dev(),
                ino: db_meta.ino(),
            } != file_id)
        {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database identity or link count mismatch between {} and {}",
                    db_path.display(),
                    target_path.display()
                ),
            ));
        }
        let target_wal_path = path_with_suffix(&target_path, "-wal");
        let target_shm_path = path_with_suffix(&target_path, "-shm");
        let target_journal_path = path_with_suffix(&target_path, "-journal");
        Ok(DbTargetBinding {
            file_id,
            target_path,
            target_wal_path,
            target_shm_path,
            target_journal_path,
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let file = File::open(db_path).map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot open learning database {}: {error}",
                    db_path.display()
                ),
            )
        })?;
        let meta = file.metadata().map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot stat learning database {}: {error}",
                    db_path.display()
                ),
            )
        })?;
        if !meta.is_file() {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database {} is not a regular file",
                    db_path.display()
                ),
            ));
        }
        let inspected =
            platform::inspect_raw_win32_handle(file.as_raw_handle() as isize).map_err(|error| {
                TcfError::new(
                    ERR_LEARNING_DB_ERROR,
                    format!(
                        "cannot inspect handle for learning database {}: {error:?}",
                        db_path.display()
                    ),
                )
            })?;
        drop(file);
        let file_id = inspected.file_id;
        let target_path = inspected.final_path;
        if inspected.nlink != 1 {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database {} must have nlink == 1 (hardlink alias rejected)",
                    db_path.display()
                ),
            ));
        }
        let target_sym = fs::symlink_metadata(&target_path).map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot inspect target learning database {}: {error}",
                    target_path.display()
                ),
            )
        })?;
        if target_sym.file_type().is_symlink() || platform::is_reparse_point(&target_sym) {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "resolved learning database target {} must not be a symlink or reparse point",
                    target_path.display()
                ),
            ));
        }
        let target_probe = File::open(&target_path).map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot verify target learning database {}: {error}",
                    target_path.display()
                ),
            )
        })?;
        let target_inspected = platform::inspect_raw_win32_handle(
            target_probe.as_raw_handle() as isize
        )
        .map_err(|error| {
            TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "cannot resolve target handle identity for {}: {error:?}",
                    target_path.display()
                ),
            )
        })?;
        drop(target_probe);
        if target_inspected.file_id != file_id || target_inspected.nlink != 1 {
            return Err(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database handle identity or link count mismatch between {} and {}",
                    db_path.display(),
                    target_path.display()
                ),
            ));
        }
        let target_wal_path = path_with_suffix(&target_path, "-wal");
        let target_shm_path = path_with_suffix(&target_path, "-shm");
        let target_journal_path = path_with_suffix(&target_path, "-journal");
        Ok(DbTargetBinding {
            file_id,
            target_path,
            target_wal_path,
            target_shm_path,
            target_journal_path,
        })
    }
}

/// Check that `path` (following symlinks if `path` is a symlink like `db_path`)
/// resolves to `expected` with `nlink == 1`. Zero `File::open` on Unix.
fn path_matches_identity(path: &Path, expected: FileIdentity) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).ok().is_some_and(|meta| {
            meta.is_file()
                && meta.nlink() == 1
                && FileIdentity::Unix {
                    dev: meta.dev(),
                    ino: meta.ino(),
                } == expected
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        File::open(path)
            .ok()
            .and_then(|f| platform::inspect_raw_win32_handle(f.as_raw_handle() as isize).ok())
            .is_some_and(|info| info.file_id == expected && info.nlink == 1)
    }
}

/// Check that the already-canonicalized `target_path` itself is NOT a symlink /
/// reparse point and resolves to `expected` with `nlink == 1`. Zero `File::open` on Unix.
fn target_path_matches_identity(target_path: &Path, expected: FileIdentity) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(target_path).ok().is_some_and(|meta| {
            !meta.file_type().is_symlink()
                && meta.is_file()
                && meta.nlink() == 1
                && FileIdentity::Unix {
                    dev: meta.dev(),
                    ino: meta.ino(),
                } == expected
        })
    }
    #[cfg(windows)]
    {
        let Ok(sym) = fs::symlink_metadata(target_path) else {
            return false;
        };
        if sym.file_type().is_symlink() || platform::is_reparse_point(&sym) {
            return false;
        }
        path_matches_identity(target_path, expected)
    }
}

/// Probe `-wal`, `-shm`, and `-journal` sidecars using ONLY `symlink_metadata`
/// (zero `File::open` / `close`).
fn sample_sidecar_presence(bound: &DbTargetBinding) -> SidecarPresence {
    let wal_nonempty = match fs::symlink_metadata(&bound.target_wal_path) {
        Ok(meta) => meta.file_type().is_symlink() || meta.len() > 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        // Conservatively treat unexpected metadata failures on `-wal` as active
        // so we never fall back to stale immutable reads.
        Err(_) => true,
    };
    let shm_absent = matches!(
        fs::symlink_metadata(&bound.target_shm_path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    let journal_absent = matches!(
        fs::symlink_metadata(&bound.target_journal_path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    SidecarPresence {
        wal_nonempty,
        shm_absent,
        journal_absent,
    }
}

/// Strictly narrow offline WAL fallback eligibility to missing `-wal`/`-shm`
/// (`SQLITE_CANTOPEN` / `SQLITE_CANTOPEN_*`) or uninitialized read-only SHM
/// (`SQLITE_READONLY_CANTINIT`).
///
/// Explicitly excludes `SQLITE_READONLY_ROLLBACK`, `SQLITE_READONLY_RECOVERY`,
/// `SQLITE_READONLY_CANTLOCK`, `SQLITE_READONLY_DBMOVED`, and generic
/// `SQLITE_READONLY` so a hot rollback journal NEVER falls back to immutable.
fn is_nocreate_offline_wal_error(err: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(e, _) = err else {
        return false;
    };
    let primary = e.extended_code & 0xFF;
    primary == ffi::SQLITE_CANTOPEN || e.extended_code == ffi::SQLITE_READONLY_CANTINIT
}

fn is_transient_sqlite_open_error(err: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(e, _) = err else {
        return false;
    };
    let primary = e.extended_code & 0xFF;
    matches!(
        primary,
        ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED | ffi::SQLITE_CANTOPEN
    )
}

/// Verify inside the active `BEGIN DEFERRED` transaction (while SQLite still
/// holds its main DB OS handle open) that the ACTUAL underlying OS handle
/// opened by SQLite matches `bound.file_id`, `nlink == 1`, and `bound.target_path`,
/// and that `db_path` / `bound.target_path` still resolve to `bound.file_id`.
fn verify_live_sqlite_main_handle(
    conn: &Connection,
    db_path: &Path,
    bound: &DbTargetBinding,
) -> Result<(), TcfError> {
    let actual = sqlite_ro_vfs::inspect_conn_main_handle(conn)?;
    if actual.file_id != bound.file_id || actual.nlink != 1 {
        return Err(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            "SQLite main DB handle identity or link count mismatch",
        ));
    }
    if !paths_equal_platform(&actual.final_path, &bound.target_path) {
        return Err(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "SQLite main DB handle path {} does not match bound target {}",
                actual.final_path.display(),
                bound.target_path.display()
            ),
        ));
    }
    if !target_path_matches_identity(&bound.target_path, bound.file_id)
        || !path_matches_identity(db_path, bound.file_id)
    {
        return Err(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!("{} changed target during live read", db_path.display()),
        ));
    }
    Ok(())
}

enum LiveNoCreateOutcome {
    Ok(Vec<ActiveRejectedClaim>),
    NeedsOfflineFallback(TcfError),
    IdentityMismatch(TcfError),
    /// Transient lock contention (`SQLITE_BUSY`/`SQLITE_LOCKED`,
    /// `LEARNING_LOCKED`): retryable, never a fatal `LEARNING_DB_ERROR`.
    Retry(TcfError),
    Fatal(TcfError),
}

fn query_rejected_on_conn<F>(
    conn: &mut Connection,
    display_path: &Path,
    live_verify: Option<(&Path, &DbTargetBinding)>,
    after_query_before_verify: &mut F,
) -> LiveNoCreateOutcome
where
    F: FnMut(),
{
    let classify_fallback = live_verify.is_some();
    let map_err = |err: &rusqlite::Error, ctx: String| {
        let tcf_err = TcfError::new(ERR_LEARNING_DB_ERROR, ctx);
        if classify_fallback && is_nocreate_offline_wal_error(err) {
            LiveNoCreateOutcome::NeedsOfflineFallback(tcf_err)
        } else {
            LiveNoCreateOutcome::Fatal(tcf_err)
        }
    };

    if let Err(error) = conn.busy_timeout(Duration::from_millis(2000)) {
        return map_err(&error, format!("failed to configure busy_timeout: {error}"));
    }
    if let Err(error) = conn.execute_batch("PRAGMA temp_store=MEMORY;") {
        return map_err(&error, format!("failed to set PRAGMA temp_store: {error}"));
    }
    let version: i64 = match conn.query_row("PRAGMA user_version", [], |row| row.get(0)) {
        Ok(v) => v,
        Err(error) => {
            return map_err(
                &error,
                format!(
                    "{} is not a readable SQLite learning database: {error}",
                    display_path.display()
                ),
            );
        }
    };
    if version != i64::from(DB_SCHEMA_VERSION) {
        return LiveNoCreateOutcome::Fatal(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "{} has user_version {version}; audit-tcf requires schema version {DB_SCHEMA_VERSION}",
                display_path.display()
            ),
        ));
    }
    if let Err(error) = conn.execute_batch("PRAGMA query_only=ON;") {
        return map_err(
            &error,
            format!("failed to set PRAGMA query_only=ON: {error}"),
        );
    }
    let tx = match conn.transaction_with_behavior(TransactionBehavior::Deferred) {
        Ok(tx) => tx,
        Err(error) => {
            return map_err(
                &error,
                format!("failed to start read-only snapshot transaction: {error}"),
            );
        }
    };
    // Acquire the DEFERRED read snapshot inside rusqlite::Error so missing
    // `-wal`/`-shm` codes are classified accurately before querying tables.
    if let Err(error) = tx.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(())) {
        if !matches!(error, rusqlite::Error::QueryReturnedNoRows) {
            return map_err(
                &error,
                format!("failed to acquire read-only snapshot: {error}"),
            );
        }
    }
    let claims = match load_active_rejected_claims(&tx) {
        Ok(claims) => claims,
        Err(error) => {
            if error.kind == crate::learning::LearningErrorKind::Lock {
                // A concurrent writer held the database. This is contention,
                // not corruption: surface `LEARNING_LOCKED` and let the
                // caller's bounded retry see it instead of swallowing the
                // lock into a fatal `LEARNING_DB_ERROR`.
                return LiveNoCreateOutcome::Retry(TcfError::new(
                    ERR_LEARNING_LOCKED,
                    format!(
                        "learning database {} is locked by a concurrent writer: {error}",
                        display_path.display()
                    ),
                ));
            }
            return LiveNoCreateOutcome::Fatal(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!("failed to query rejected claims: {error}"),
            ));
        }
    };
    // Verify the actual underlying SQLite OS handle BEFORE closing `tx` or `conn`.
    if let Some((db_path, bound)) = live_verify {
        after_query_before_verify();
        if let Err(err) = verify_live_sqlite_main_handle(&tx, db_path, bound) {
            return LiveNoCreateOutcome::IdentityMismatch(err);
        }
        let after_sidecars = sample_sidecar_presence(bound);
        if after_sidecars.shm_absent && after_sidecars.wal_nonempty {
            return LiveNoCreateOutcome::Retry(TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "learning database {} has orphan non-empty -wal without -shm",
                    bound.target_path.display()
                ),
            ));
        }
    }
    LiveNoCreateOutcome::Ok(claims)
}

fn load_rejected_live_nocreate<F>(
    db_path: &Path,
    bound: &DbTargetBinding,
    attempt: usize,
    hook: &mut F,
) -> LiveNoCreateOutcome
where
    F: FnMut(usize, LoadRaceHookPoint),
{
    // Fail closed when a non-empty `-wal` exists with no `-shm`: SQLite 3.54+
    // `?readonly_shm=1` recovers an orphan `-wal` in RAM instead of failing
    // with `SQLITE_READONLY_CANTINIT`, so we must reject orphan WALs before
    // opening the database (and re-verify under the open snapshot transaction).
    let sidecars = sample_sidecar_presence(bound);
    if sidecars.shm_absent && sidecars.wal_nonempty {
        return LiveNoCreateOutcome::Retry(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "learning database {} has orphan non-empty -wal without -shm",
                bound.target_path.display()
            ),
        ));
    }
    let uri = match sqlite_readonly_shm_file_uri(&bound.target_path) {
        Ok(uri) => uri,
        Err(err) => return LiveNoCreateOutcome::Fatal(err),
    };
    let mut conn = match Connection::open_with_flags_and_vfs(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        VFS_RO_NOCREATE_NAME,
    ) {
        Ok(conn) => conn,
        Err(error) => {
            let tcf_err = TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "failed to open learning database {} via read-only VFS: {error}",
                    bound.target_path.display()
                ),
            );
            return if is_nocreate_offline_wal_error(&error) {
                LiveNoCreateOutcome::NeedsOfflineFallback(tcf_err)
            } else {
                LiveNoCreateOutcome::Fatal(tcf_err)
            };
        }
    };
    let mut on_after_query = || hook(attempt, LoadRaceHookPoint::AfterStep1QueryBeforeVerify);
    query_rejected_on_conn(
        &mut conn,
        &bound.target_path,
        Some((db_path, bound)),
        &mut on_after_query,
    )
}

enum Step2Outcome {
    Ok(Vec<ActiveRejectedClaim>),
    Retry(TcfError),
    Fatal(TcfError),
}

/// Step 2: offline WAL read under an unbroken OS `SQLITE_LOCK_SHARED` on `MAIN_DB`.
///
/// While holding `SQLITE_LOCK_SHARED` from `xOpen` through `xClose`:
/// - Any rollback-journal writer or `locking_mode=EXCLUSIVE` writer is blocked.
/// - Any WAL writer that joins during `[T0, T2]` must create `-shm` and cannot
///   delete `-shm` inside `sqlite3WalClose` (because `sqlite3OsLock(EXCLUSIVE)`
///   fails with `SQLITE_BUSY` while our `SQLITE_LOCK_SHARED` is held).
/// - Therefore T0 pre-check + T2 post-check guarantees consistency for databases
///   of ANY size (including >16 MiB / multi-GB) with zero full-file hashing.
fn load_rejected_locked_immutable<F>(
    db_path: &Path,
    bound: &DbTargetBinding,
    attempt: usize,
    hook: &mut F,
) -> Step2Outcome
where
    F: FnMut(usize, LoadRaceHookPoint),
{
    let mut conn = match Connection::open_with_flags_and_vfs(
        &bound.target_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
        VFS_RO_LOCKED_IMMUTABLE_NAME,
    ) {
        Ok(conn) => conn,
        Err(error) => {
            let tcf_err = TcfError::new(
                ERR_LEARNING_DB_ERROR,
                format!(
                    "failed to open learning database {} via locked immutable VFS: {error}",
                    bound.target_path.display()
                ),
            );
            return if is_transient_sqlite_open_error(&error) {
                Step2Outcome::Retry(tcf_err)
            } else {
                Step2Outcome::Fatal(tcf_err)
            };
        }
    };

    // T0 pre-check (holding `SQLITE_LOCK_SHARED`): verify actual opened handle
    // identity, WAL header bytes [18..20] == [2, 2], and absence of sidecars.
    let before_sample = match sqlite_ro_vfs::sample_conn_main_snapshot(&conn) {
        Ok(sample) => sample,
        Err(err) => return Step2Outcome::Retry(err),
    };
    if before_sample.handle.file_id != bound.file_id
        || before_sample.handle.nlink != 1
        || !paths_equal_platform(&before_sample.handle.final_path, &bound.target_path)
        || !path_matches_identity(db_path, bound.file_id)
        || !target_path_matches_identity(&bound.target_path, bound.file_id)
    {
        return Step2Outcome::Retry(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "learning database {} changed identity before locked offline read",
                bound.target_path.display()
            ),
        ));
    }
    let is_wal_header = before_sample.header_len >= 20
        && before_sample.header[18] == 2
        && before_sample.header[19] == 2;
    let before_sidecars = sample_sidecar_presence(bound);
    if !is_wal_header || !before_sidecars.journal_absent {
        return Step2Outcome::Fatal(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "refusing immutable fallback on non-WAL or hot-journal database {}",
                bound.target_path.display()
            ),
        ));
    }
    if !before_sidecars.shm_absent || before_sidecars.wal_nonempty {
        return Step2Outcome::Retry(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "learning database {} has active -shm or non-empty -wal sidecar; \
                 refusing stale immutable read",
                bound.target_path.display()
            ),
        ));
    }

    let mut noop = || {};
    let query_outcome = query_rejected_on_conn(&mut conn, &bound.target_path, None, &mut noop);

    // Fire test hook while `SQLITE_LOCK_SHARED` is still held unbroken.
    hook(attempt, LoadRaceHookPoint::AfterStep2Read);

    // T2 post-check (STILL holding `SQLITE_LOCK_SHARED` before `conn` drops).
    let after_sample = match sqlite_ro_vfs::sample_conn_main_snapshot(&conn) {
        Ok(sample) => sample,
        Err(err) => return Step2Outcome::Retry(err),
    };
    let after_sidecars = sample_sidecar_presence(bound);
    let consistent = after_sidecars.shm_absent
        && after_sidecars.journal_absent
        && !after_sidecars.wal_nonempty
        && after_sample.handle.nlink == 1
        && after_sample.handle.file_id == bound.file_id
        && paths_equal_platform(&after_sample.handle.final_path, &bound.target_path)
        && after_sample.file_size == before_sample.file_size
        && after_sample.handle.mtime_token == before_sample.handle.mtime_token
        && after_sample.header_len == before_sample.header_len
        && after_sample.header == before_sample.header
        && path_matches_identity(db_path, bound.file_id)
        && target_path_matches_identity(&bound.target_path, bound.file_id);

    if !consistent {
        return Step2Outcome::Retry(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "concurrent modification detected while reading learning database {}",
                bound.target_path.display()
            ),
        ));
    }

    match query_outcome {
        LiveNoCreateOutcome::Ok(claims) => Step2Outcome::Ok(claims),
        LiveNoCreateOutcome::Retry(err) => Step2Outcome::Retry(err),
        LiveNoCreateOutcome::NeedsOfflineFallback(err)
        | LiveNoCreateOutcome::IdentityMismatch(err)
        | LiveNoCreateOutcome::Fatal(err) => Step2Outcome::Fatal(err),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadRaceHookPoint {
    BeforeStep1,
    AfterStep1QueryBeforeVerify,
    AfterStep2Read,
}

/// Open an external host SQLite database strictly read-only without ever
/// creating or writing `-wal`, `-shm`, or journal sidecar files (`FIN-F14` /
/// `INV-R2`).
///
/// - Rollback-journal and live WAL databases (where `-shm` already exists) use
///   `tcf_ro_nocreate` + `?readonly_shm=1` (with our Windows `OPEN_EXISTING`
///   SHM pin so SQLite 3.54.1's `winHandleOpen` never creates `-shm`).
/// - Clean offline WAL databases (header bytes 18..20 == `[2, 2]`, `-shm`
///   absent, `-wal` absent or 0 bytes) use `tcf_ro_locked_immutable` under an
///   unbroken `SQLITE_LOCK_SHARED` on `MAIN_DB`.
/// - Orphan non-empty `-wal` without `-shm` fails closed with
///   `SQLITE_READONLY_CANTINIT` rather than creating `-shm` in the host tree.
pub(crate) fn open_host_sqlite_readonly(path: &Path) -> rusqlite::Result<Connection> {
    sqlite_ro_vfs::ensure_registered().map_err(|err| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(err.message),
        )
    })?;
    let target = match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(err) => {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!("cannot open {}: {err}", path.display())),
            ));
        }
    };
    let mut header = [0u8; 20];
    let header_len = fs::File::open(&target)
        .and_then(|mut file| {
            let mut total = 0usize;
            while total < header.len() {
                match file.read(&mut header[total..]) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(total)
        })
        .unwrap_or(0);
    let is_wal = header_len >= 20
        && &header[..16] == b"SQLite format 3\0"
        && header[18] == 2
        && header[19] == 2;
    if is_wal {
        let shm_path = path_with_suffix(&target, "-shm");
        let wal_path = path_with_suffix(&target, "-wal");
        let shm_exists = fs::symlink_metadata(&shm_path).is_ok();
        let wal_nonempty = fs::metadata(&wal_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
        if !shm_exists && !wal_nonempty {
            return Connection::open_with_flags_and_vfs(
                &target,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                VFS_RO_LOCKED_IMMUTABLE_NAME,
            );
        }
        if !shm_exists && wal_nonempty {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY_CANTINIT),
                Some(format!(
                    "host WAL database {} has non-empty -wal without -shm; refusing to create -shm",
                    target.display()
                )),
            ));
        }
    }
    let uri = sqlite_readonly_shm_file_uri(&target).map_err(|err| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(err.message),
        )
    })?;
    Connection::open_with_flags_and_vfs(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        VFS_RO_NOCREATE_NAME,
    )
}

fn load_rejected_index(
    learning_root: &Path,
) -> Result<HashMap<String, Vec<ActiveRejectedClaim>>, TcfError> {
    load_rejected_index_with_hook(learning_root, |_, _| {})
}

fn load_rejected_index_with_hook<F>(
    learning_root: &Path,
    mut hook: F,
) -> Result<HashMap<String, Vec<ActiveRejectedClaim>>, TcfError>
where
    F: FnMut(usize, LoadRaceHookPoint),
{
    sqlite_ro_vfs::ensure_registered()?;

    let abs_root = if learning_root.is_absolute() {
        learning_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                TcfError::new(
                    ERR_LEARNING_DB_ERROR,
                    format!("cannot resolve --learning-root: {error}"),
                )
            })?
            .join(learning_root)
    };
    let db_path = abs_root.join(DB_FILE);
    if !db_path.is_file() {
        return Err(TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "learning database {DB_FILE} not found under {}",
                learning_root.display()
            ),
        ));
    }

    const MAX_ATTEMPTS: usize = 3;
    let mut bound = resolve_db_target_binding(&db_path)?;
    let mut last_err: Option<TcfError> = None;

    for attempt in 0..MAX_ATTEMPTS {
        hook(attempt, LoadRaceHookPoint::BeforeStep1);

        // Step 1: synchronized SQLite read via `tcf_ro_nocreate` + `?readonly_shm=1`
        // (never creates `-wal` or `-shm`, verifies the actual underlying OS handle
        // inside the active DEFERRED transaction before accepting any rows).
        match load_rejected_live_nocreate(&db_path, &bound, attempt, &mut hook) {
            LiveNoCreateOutcome::Ok(claims) => {
                let mut index: HashMap<String, Vec<ActiveRejectedClaim>> = HashMap::new();
                for item in claims {
                    index.entry(item.normalized.clone()).or_default().push(item);
                }
                return Ok(index);
            }
            LiveNoCreateOutcome::Fatal(err) => return Err(err),
            LiveNoCreateOutcome::Retry(err) => {
                last_err = Some(err);
                if attempt + 1 < MAX_ATTEMPTS {
                    bound = resolve_db_target_binding(&db_path)?;
                }
                continue;
            }
            LiveNoCreateOutcome::IdentityMismatch(err) => {
                last_err = Some(err);
                if attempt + 1 < MAX_ATTEMPTS {
                    bound = resolve_db_target_binding(&db_path)?;
                }
                continue;
            }
            LiveNoCreateOutcome::NeedsOfflineFallback(_fallback_err) => {}
        }

        // Step 2: locked offline WAL immutable fallback under unbroken
        // `SQLITE_LOCK_SHARED` (zero extra `File::open` on Unix, safe for >16 MiB DBs).
        match load_rejected_locked_immutable(&db_path, &bound, attempt, &mut hook) {
            Step2Outcome::Ok(claims) => {
                let mut index: HashMap<String, Vec<ActiveRejectedClaim>> = HashMap::new();
                for item in claims {
                    index.entry(item.normalized.clone()).or_default().push(item);
                }
                return Ok(index);
            }
            Step2Outcome::Fatal(err) => return Err(err),
            Step2Outcome::Retry(err) => {
                last_err = Some(err);
                if attempt + 1 < MAX_ATTEMPTS {
                    bound = resolve_db_target_binding(&db_path)?;
                }
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        TcfError::new(
            ERR_LEARNING_DB_ERROR,
            format!(
                "failed to obtain a consistent read-only snapshot of {}",
                db_path.display()
            ),
        )
    }))
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

struct LoadedTcf {
    layout: TcfLayout,
    sha256: String,
    bytes: usize,
    raw_text: String,
    parsed: ParsedTcf,
}

fn push_unique(reasons: &mut Vec<&'static str>, reason: &'static str) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn map_ref_error_to_fact_reason(code: &'static str) -> &'static str {
    match code {
        REASON_FILE_NOT_FOUND | REASON_FILE_UNREADABLE => REASON_UNRESOLVABLE_REF,
        other => other,
    }
}

/// Install the Unix non-blocking `open` syscall guard on SQLite's `"unix"` VFS
/// for an isolated `agent-memory audit-tcf` process.
///
/// Production `libagent_memory` rlibs intentionally do NOT install this hook
/// from a static constructor so library hosts that never invoke `audit-tcf`
/// retain full control over `sqlite3_config()` before `sqlite3_initialize()`.
///
/// # Safety
/// This function mutates SQLite's process-global `"unix"` VFS syscall table
/// (`aSyscall[].pCurrent`) via `xSetSystemCall("open", ...)`. The caller MUST
/// guarantee that, for the entire duration of this call, there is NO
/// concurrent SQLite activity anywhere in the process — including
/// `sqlite3_initialize`, `sqlite3_config`, opening or using any SQLite
/// connection (such as `LearningStore`), or reading/writing SQLite's syscall
/// table. Call only during single-threaded startup of an isolated `audit-tcf`
/// process before spawning any worker threads.
#[cfg(unix)]
pub unsafe fn init_unix_audit_tcf_process() -> Result<(), TcfError> {
    // SAFETY: Caller upholds the process-wide no-concurrent-SQLite contract.
    sqlite_ro_vfs::init_unix_open_hook_once()
}

/// Run the strictly read-only TCF verifier.
pub fn audit_tcf(options: &TcfAuditOptions) -> Result<TcfReport, TcfError> {
    let started = Instant::now();
    let start_io = crate::cost::sample_io().ok();

    if options.tcf_paths.is_empty() || options.tcf_paths.len() > MAX_TCF_INPUTS {
        return Err(TcfError::invalid_usage(format!(
            "audit-tcf requires 1..={MAX_TCF_INPUTS} --tcf inputs, got {}",
            options.tcf_paths.len()
        )));
    }

    let tcf_root = open_tcf_root(&options.tcf_root)?;
    let mut protected_roots: Vec<PathBuf> = vec![tcf_root.final_path.clone()];

    let workspace = match options.workspace.as_deref() {
        Some(ws) => {
            let canon_ws = open_workspace_root(ws)?;
            if is_same_or_under(&tcf_root.final_path, &canon_ws.final_path)
                || has_am_context_segment(&canon_ws.canon_path)
                || has_am_context_segment(&canon_ws.final_path)
            {
                return Err(TcfError::new(
                    ERR_WORKSPACE_INSIDE_TCF_ROOT,
                    format!(
                        "--workspace {} must not equal or lie inside --tcf-root or any \
                         `{AM_CONTEXT_DIR}` directory",
                        ws.display()
                    ),
                ));
            }
            // If `<canon_workspace>/.am-context` exists (real directory OR a
            // symlink/junction pointing to a directory), include its real
            // handle-resolved target path in `protected_roots` (§2.2.1).
            let ws_am_context = canon_ws.canon_path.join(AM_CONTEXT_DIR);
            if let Ok(meta) = fs::symlink_metadata(&ws_am_context) {
                let is_link = meta.file_type().is_symlink() || platform::is_reparse_point(&meta);
                if is_link {
                    if let Ok(canon_target) = fs::canonicalize(&ws_am_context) {
                        if canon_target.is_dir() {
                            if let Ok((_, final_am)) =
                                platform::open_root_dir_handle(&canon_target, false, AM_CONTEXT_DIR)
                            {
                                if !protected_roots.iter().any(|p| p == &final_am) {
                                    protected_roots.push(final_am);
                                }
                            }
                        }
                    }
                } else if meta.is_dir() {
                    if let Ok((_, final_am)) =
                        platform::open_root_dir_handle(&ws_am_context, true, AM_CONTEXT_DIR)
                    {
                        if !protected_roots.iter().any(|p| p == &final_am) {
                            protected_roots.push(final_am);
                        }
                    }
                }
            }
            Some(canon_ws)
        }
        None => None,
    };

    // Phase 1: open, validate real handle-bound layout/structure/identity and
    // collect physical file identities of all `--tcf` inputs first.
    let mut loaded_files = Vec::with_capacity(options.tcf_paths.len());
    let mut input_tcf_ids: BTreeSet<FileIdentity> = BTreeSet::new();

    for raw_tcf in &options.tcf_paths {
        let cli_layout = resolve_tcf_layout(raw_tcf, &options.tcf_root, &tcf_root)?;
        let opened = walk_and_open_under_root(&tcf_root, &cli_layout.segments).map_err(
            |error| match error {
                OpenHandleError::NotFound => TcfError::new(
                    ERR_IO_ERROR,
                    format!("TCF file not found: {}", raw_tcf.display()),
                ),
                OpenHandleError::PathEscape(msg) => TcfError::new(
                    ERR_TCF_INVALID_LAYOUT,
                    format!("TCF path rejected ({}): {msg}", raw_tcf.display()),
                ),
                OpenHandleError::Io(msg) => TcfError::new(
                    ERR_IO_ERROR,
                    format!("cannot open TCF {}: {msg}", raw_tcf.display()),
                ),
            },
        )?;
        // Derive layout & identity expectations from the ACTUAL opened handle's
        // canonical final path (exact on-disk casing), never CLI input spelling.
        let real_segments = strip_root_segments(&tcf_root.final_path, &opened.final_path)
            .ok_or_else(|| {
                TcfError::new(
                    ERR_TCF_INVALID_LAYOUT,
                    format!(
                        "TCF handle resolved outside --tcf-root: {}",
                        raw_tcf.display()
                    ),
                )
            })?;
        let real_layout = parse_layout_segments(&real_segments, raw_tcf)?;

        let mut bytes = Vec::new();
        opened
            .file
            .take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                TcfError::new(
                    ERR_IO_ERROR,
                    format!("failed to read TCF {}: {error}", raw_tcf.display()),
                )
            })?;
        let sha256 = hex_sha256(&bytes);
        let byte_len = bytes.len();
        let (raw_text, parsed) = parse_tcf_bytes(&bytes, &real_layout)?;

        input_tcf_ids.insert(opened.identity);
        loaded_files.push(LoadedTcf {
            layout: real_layout,
            sha256,
            bytes: byte_len,
            raw_text,
            parsed,
        });
    }

    // Phase 2: optional read-only single-snapshot anti-rebirth load (§2.4).
    let rejected_index = match options.learning_root.as_deref() {
        Some(root) => Some(load_rejected_index(root)?),
        None => None,
    };

    // Phase 3: audit every fact in every loaded TCF.
    let mut cache = SourceCache::new();
    let mut file_reports = Vec::with_capacity(loaded_files.len());

    let mut facts_checked = 0usize;
    let mut facts_passed = 0usize;
    let mut facts_failed = 0usize;
    let mut unreferenced_facts = 0usize;
    let mut zero_extracted_facts = 0usize;
    let mut rejected_exact_facts = 0usize;
    let mut refs_checked = 0usize;
    let mut refs_failed = 0usize;
    let mut items_checked = 0usize;
    let mut items_ungrounded = 0usize;

    for loaded in loaded_files {
        let mut fact_reports = Vec::with_capacity(loaded.parsed.facts.len());

        for fact in &loaded.parsed.facts {
            facts_checked += 1;
            let mut failure_reasons: Vec<&'static str> = Vec::new();
            let mut ref_reports: Vec<TcfRefReport> = Vec::with_capacity(fact.raw_inners.len());

            // Extract claim tokens once; every ref is then checked against the
            // per-file token line index (built once per file, never per slice).
            let claim_tokens = extract_tcf_tokens(&fact.claim);
            let fact_items_checked = claim_tokens.len();
            items_checked += fact_items_checked;
            let mut grounded = vec![false; claim_tokens.len()];

            if fact.raw_inners.is_empty() {
                unreferenced_facts += 1;
                push_unique(&mut failure_reasons, REASON_UNREFERENCED_FACT);
            } else {
                for inner in &fact.raw_inners {
                    refs_checked += 1;
                    match parse_ref_inner(inner) {
                        ParsedRef::Error {
                            raw,
                            kind,
                            error_code,
                            line_start,
                            line_end,
                        } => {
                            refs_failed += 1;
                            push_unique(
                                &mut failure_reasons,
                                map_ref_error_to_fact_reason(error_code),
                            );
                            ref_reports.push(TcfRefReport {
                                raw,
                                kind,
                                status: "error",
                                error_code: Some(error_code),
                                line_start,
                                line_end,
                            });
                        }
                        ParsedRef::File {
                            raw,
                            segments,
                            line_start,
                            line_end,
                        } => {
                            let Some(ws) = workspace.as_ref() else {
                                refs_failed += 1;
                                push_unique(&mut failure_reasons, REASON_WORKSPACE_NOT_SUPPLIED);
                                ref_reports.push(TcfRefReport {
                                    raw,
                                    kind: "file",
                                    status: "error",
                                    error_code: Some(REASON_WORKSPACE_NOT_SUPPLIED),
                                    line_start,
                                    line_end,
                                });
                                continue;
                            };
                            match cache.load_source(ws, &protected_roots, &input_tcf_ids, &segments)
                            {
                                Ok(source_id) => {
                                    // Validate the declared line range against
                                    // the file's real str::lines() count
                                    // before touching the token index.
                                    let range_result: Result<Option<(u32, u32)>, &'static str> =
                                        match (line_start, line_end) {
                                            (Some(start), Some(end)) => {
                                                if (end as usize)
                                                    > cache.cached_line_count(source_id)
                                                {
                                                    Err(REASON_LINE_RANGE_OUT_OF_BOUNDS)
                                                } else {
                                                    Ok(Some((start, end)))
                                                }
                                            }
                                            _ => Ok(None),
                                        };
                                    match range_result {
                                        Ok(range) => {
                                            if grounded.iter().any(|hit| !*hit) {
                                                cache.ground_tokens(
                                                    source_id,
                                                    range,
                                                    &claim_tokens,
                                                    &mut grounded,
                                                );
                                            }
                                            ref_reports.push(TcfRefReport {
                                                raw,
                                                kind: "file",
                                                status: "ok",
                                                error_code: None,
                                                line_start,
                                                line_end,
                                            });
                                        }
                                        Err(error_code) => {
                                            refs_failed += 1;
                                            push_unique(
                                                &mut failure_reasons,
                                                map_ref_error_to_fact_reason(error_code),
                                            );
                                            ref_reports.push(TcfRefReport {
                                                raw,
                                                kind: "file",
                                                status: "error",
                                                error_code: Some(error_code),
                                                line_start,
                                                line_end,
                                            });
                                        }
                                    }
                                }
                                Err(error_code) => {
                                    refs_failed += 1;
                                    push_unique(
                                        &mut failure_reasons,
                                        map_ref_error_to_fact_reason(error_code),
                                    );
                                    ref_reports.push(TcfRefReport {
                                        raw,
                                        kind: "file",
                                        status: "error",
                                        error_code: Some(error_code),
                                        line_start,
                                        line_end,
                                    });
                                }
                            }
                        }
                    }
                }
            }

            let mut fact_ungrounded = Vec::new();
            if claim_tokens.is_empty() {
                zero_extracted_facts += 1;
                push_unique(&mut failure_reasons, REASON_ZERO_EXTRACTED_ITEMS);
            } else {
                for (token, is_hit) in claim_tokens.iter().zip(grounded.iter()) {
                    if !*is_hit {
                        fact_ungrounded.push(TcfUngroundedItem {
                            kind: token.kind,
                            text: token.text.clone(),
                        });
                    }
                }
                if !fact_ungrounded.is_empty() {
                    items_ungrounded += fact_ungrounded.len();
                    push_unique(&mut failure_reasons, REASON_ITEMS_UNGROUNDED);
                }
            }

            // Exact anti-rebirth match against active `rejected` candidates.
            let mut rejected_matches = Vec::new();
            if let Some(index) = rejected_index.as_ref() {
                let norm = normalize_for_rejection(&fact.claim);
                if !norm.is_empty() {
                    if let Some(hits) = index.get(&norm) {
                        for hit in hits {
                            rejected_matches.push(RejectedMatch {
                                candidate_id: hit.candidate_id.clone(),
                                claim: hit.claim.clone(),
                                similarity: 1.0,
                                state: STATE_REJECTED.to_string(),
                            });
                        }
                    }
                }
            }
            if !rejected_matches.is_empty() {
                rejected_exact_facts += 1;
                push_unique(&mut failure_reasons, REASON_REJECTED_CLAIM_MATCH);
            }

            let status = if failure_reasons.is_empty() {
                facts_passed += 1;
                "passed"
            } else {
                facts_failed += 1;
                "failed"
            };

            fact_reports.push(TcfFactReport {
                line: fact.line,
                claim: fact.claim.clone(),
                status,
                failure_reasons,
                refs: ref_reports,
                items_checked: fact_items_checked,
                ungrounded_items: fact_ungrounded,
                rejected_matches,
            });
        }

        // Non-blocking visibility markers & soft-budget warnings (§2.4.2).
        let mut warnings = Vec::new();
        for marker in marker_classes(&loaded.raw_text) {
            warnings.push(TcfWarning {
                kind: "visibility_marker",
                detail: marker.to_string(),
            });
        }
        if loaded.bytes > SOFT_BUDGET_BYTES {
            warnings.push(TcfWarning {
                kind: "size_soft_budget",
                detail: format!(
                    "{} bytes exceeds {SOFT_BUDGET_BYTES} byte soft budget",
                    loaded.bytes
                ),
            });
        }

        file_reports.push(TcfFileReport {
            path: loaded.layout.rel_display,
            tcf_sha256: loaded.sha256,
            task_id: loaded.parsed.frontmatter.task_id,
            actor_id: loaded.parsed.frontmatter.actor_id,
            role: loaded.parsed.frontmatter.role,
            bytes: loaded.bytes,
            facts: fact_reports,
            warnings,
        });
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let ok = facts_failed == 0;

    Ok(TcfReport {
        ok,
        command: COMMAND_NAME,
        schema_version: SCHEMA_VERSION,
        verifies: VERIFIES_SCOPE,
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        elapsed_ms,
        files_checked: file_reports.len(),
        facts_checked,
        facts_passed,
        facts_failed,
        unreferenced_facts,
        zero_extracted_facts,
        rejected_exact_facts,
        refs_checked,
        refs_failed,
        items_checked,
        items_ungrounded,
        files: file_reports,
        cost: crate::cost::Cost::sample(elapsed_ms, start_io, crate::cost::sample_io().ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learning::LearningStore;
    use unicode_normalization::UnicodeNormalization;

    /// `W1-F24`: a synthetic window edge whose both sides are token characters
    /// must not fabricate a fragment key. The oversized line
    /// `码…码v1.2.3可…可` is streamed in 64-byte windows with no delimiter to
    /// snap to, so the first window ends right after `v1.2` — the old
    /// extractor manufactured the version key `v1.2` out of `v1.2.3` (the
    /// synthetic edge also silenced the boundary check: `next_char` past the
    /// end is `None`, which is not forbidden); the bounded extractor refuses
    /// the fragment and the overlapping next window still carries the complete
    /// `v1.2.3`. The CJK neighbors are deliberate: they are neither
    /// version-boundary-forbidden nor window-cut delimiters, and they break
    /// identifier runs so the complete version wins resolution. A real
    /// boundary (a normal short line) keeps every token.
    #[test]
    fn a_token_cut_by_a_synthetic_window_edge_is_refused_not_fabricated() {
        let line = format!("{}v1.2.3{}", "码".repeat(20), "可".repeat(30));
        assert!(line.len() > 64, "fixture must be an oversized line");
        assert_eq!(line.find("v1.2.3"), Some(60), "v must start at byte 60");
        let mut window_keys: Vec<TcfTokenKey> = Vec::new();
        for_each_bounded_tcf_window(&line, 1, 64, 32, |chunk, _, edges| {
            let proj = NfkcProjection::new(chunk);
            for span in extract_tcf_spans_bounded(&proj.text, edges) {
                window_keys.push(span.key);
            }
            true
        });

        let versions: Vec<String> = window_keys
            .iter()
            .filter_map(|key| match key {
                TcfTokenKey::Version(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !versions.iter().any(|text| text == "v1.2"),
            "the synthetic edge must not fabricate the fragment version `v1.2`: {versions:?}"
        );
        assert!(
            versions.iter().any(|text| text == "v1.2.3"),
            "the complete version must still be grounded by a window that contains it: {versions:?}"
        );

        // Control: the same token on a real boundary (a short line, no
        // synthetic edges) is extracted exactly as written.
        let control = extract_tcf_spans(&NfkcProjection::new("release v1.2.3 ships").text);
        assert!(
            control
                .iter()
                .any(|span| matches!(&span.key, TcfTokenKey::Version(text) if text == "v1.2.3")),
            "real-boundary extraction must keep the complete version"
        );
    }

    /// Matches a bare-number fragment against a token key. A window-split
    /// fragment surfaces as a bare `BareNumber` — a complete
    /// `NumberWithUnit`/`Count` token shares the number with its fragment,
    /// but it is not a fragment.
    fn key_matches_text(key: &TcfTokenKey, fragment: &str) -> bool {
        matches!(
            key,
            TcfTokenKey::BareNumber { number, negative: false } if number == fragment
        )
    }

    /// Byte-exact prefix: `码` repetitions plus ASCII filler to reach any
    /// length without splitting a multi-byte character.
    fn prefix_bytes(total: usize) -> String {
        let han = total / 3;
        let mut prefix = "码".repeat(han);
        let filler = total - han * 3;
        prefix.push_str(&"x".repeat(filler));
        prefix
    }

    /// `W1-F24` (audit round 2, item 6; extended per audit round 3): the
    /// splitter's clean-cut rule must respect the token grammar — a comma
    /// between digits (`1,234`) and the optional space of a number-with-unit
    /// (`7 ms`) look like clean window edges but sit inside one token. The
    /// cases place the byte-exact audited positions on the 16 KiB window
    /// boundary of both grounding consumers (`TokenLines::try_build` and
    /// `fallback_ground_tokens`):
    /// - separator one byte before the boundary (comma/space tail): the
    ///   first window ends with the separator, the fragments are refused,
    ///   and a later window grounds the complete token;
    /// - digit one byte before the boundary (`1|,234` hard cut): the number
    ///   continues across the comma, so the cut is poisoned;
    /// - separator two bytes before the boundary: the backward snap lands
    ///   just after the separator and the zero-overlap advance must not
    ///   strand the complete token between two clean-cut halves — the
    ///   overlap carries the whole token into one window.
    #[test]
    fn grouped_numbers_and_spaced_units_are_not_split_by_window_edges() {
        const WINDOW_BYTES: usize = 16 * 1024;
        // (prefix length, body, whole key, fragments). Prefix + `!!` puts the
        // digit two bytes after the prefix end.
        let cases: Vec<(usize, &str, TcfTokenKey, Vec<&str>, bool)> = vec![
            // comma/space at WINDOW_BYTES - 1 (the window tail).
            (
                16380,
                "!!1,234!!",
                TcfTokenKey::BareNumber {
                    negative: false,
                    number: "1234".to_string(),
                },
                vec!["1", "234"],
                false,
            ),
            (
                16380,
                "!!7 ms!!",
                TcfTokenKey::NumberWithUnit {
                    negative: false,
                    number: "7".to_string(),
                    unit: "ms".to_string(),
                },
                vec!["7"],
                false,
            ),
            // digit at WINDOW_BYTES - 1 (`1|,234` hard cut).
            (
                16381,
                "!!1,234!!",
                TcfTokenKey::BareNumber {
                    negative: false,
                    number: "1234".to_string(),
                },
                vec!["1"],
                false,
            ),
            // digit at WINDOW_BYTES - 1 with the SPACE in the next window
            // (`7| ms` — the unit continues across the space, `W1-F39`).
            (
                16381,
                "!!7 ms!!",
                TcfTokenKey::NumberWithUnit {
                    negative: false,
                    number: "7".to_string(),
                    unit: "ms".to_string(),
                },
                vec!["7"],
                false,
            ),
            // comma/space at the FIRST byte of the lookback window (raw_end -
            // overlap = 16384 - 512 = 15872): the suffix is ASCII so the
            // rounded `raw_end` is exactly 16384 and the geometry assertion
            // below pins `separator_offset == rounded_raw_end - overlap`.
            // The snap lands right after the separator and the stride floor
            // used to push the next window past the stranded token
            // (`W1-F39` / `W1-F41`) — restoring it fails the index consumer's
            // complete-token assertion first (directly observed); the
            // grounding consumer uses the same splitter, so its failure
            // follows from the shared advance logic (its assertion runs after
            // the index assertion and was not separately executed under the
            // mutation).
            (
                15869,
                "!!1,234!!",
                TcfTokenKey::BareNumber {
                    negative: false,
                    number: "1234".to_string(),
                },
                vec!["1", "234"],
                true,
            ),
            (
                15869,
                "!!7 ms!!",
                TcfTokenKey::NumberWithUnit {
                    negative: false,
                    number: "7".to_string(),
                    unit: "ms".to_string(),
                },
                vec!["7"],
                true,
            ),
            // comma/space at WINDOW_BYTES - 2 (snap lands right after it).
            (
                16379,
                "!!1,234!!",
                TcfTokenKey::BareNumber {
                    negative: false,
                    number: "1234".to_string(),
                },
                vec!["1", "234"],
                false,
            ),
            (
                16379,
                "!!7 ms!!",
                TcfTokenKey::NumberWithUnit {
                    negative: false,
                    number: "7".to_string(),
                    unit: "ms".to_string(),
                },
                vec!["7"],
                false,
            ),
        ];
        for (stated, body, whole_key, fragment_texts, exact_lookback) in cases {
            let prefix = prefix_bytes(stated);
            assert_eq!(prefix.len(), stated, "prefix must be byte-exact");
            // The two first-lookback-byte cases pad the suffix with ASCII so
            // the window boundary (`floor_char_boundary_str` at `pos +
            // WINDOW_BYTES`) rounds to exactly `WINDOW_BYTES` and the
            // separator sits at `rounded_raw_end - overlap` — the exact
            // audited geometry (audit round 6). The other cases use the
            // three-byte `码` suffix, whose rounding shifts the boundary and
            // still exercises the snap inside the lookback.
            let ascii_suffix = if exact_lookback {
                WINDOW_BYTES - (stated + body.len())
            } else {
                0
            };
            let line = if exact_lookback {
                format!("{prefix}{body}{}", "y".repeat(ascii_suffix + 4000))
            } else {
                format!("{prefix}{body}{}", "码".repeat(4000))
            };
            assert!(
                line.len() > WINDOW_BYTES,
                "fixture must span a 16 KiB window"
            );
            let body_start = stated;
            assert_eq!(
                &line[body_start..body_start + body.len()],
                body,
                "body must sit exactly at the audited boundary offset"
            );
            if exact_lookback {
                // Geometry pin computed with the production rounding helper
                // from the GENERATED line (`W1-F42` audit round 7): the
                // window boundary is `floor_char_boundary_str(line, pos +
                // WINDOW_BYTES)`, which UTF-8 rounding could have moved —
                // the separator must sit exactly at `raw_end - overlap`
                // against that computed boundary, not against the constant.
                let raw_end = floor_char_boundary_str(&line, WINDOW_BYTES.min(line.len()));
                assert_eq!(
                    raw_end, WINDOW_BYTES,
                    "the ASCII suffix must round the window boundary to exactly WINDOW_BYTES"
                );
                let separator_offset = body_start + 3;
                assert_eq!(
                    separator_offset,
                    raw_end - 512,
                    "the comma/space must sit exactly at the first lookback byte \
                     (raw_end - overlap)"
                );
            }
            // Consumer 1: the token line index (`TokenLines::try_build`).
            let built = TokenLines::try_build(&line, usize::MAX)
                .expect("unbounded build")
                .0;
            assert!(
                built.lines.contains_key(&whole_key),
                "the complete {body} token must be indexed: {whole_key:?} in {:?}",
                built.lines.keys().collect::<Vec<_>>()
            );
            for fragment in &fragment_texts {
                assert!(
                    !built
                        .lines
                        .keys()
                        .any(|key| key_matches_text(key, fragment)),
                    "the fragment `{fragment}` must not be fabricated from {body}: {:?}",
                    built.lines.keys().collect::<Vec<_>>()
                );
            }

            // Consumer 2: bounded grounding (`fallback_ground_tokens`).
            let tokens: Vec<ExtractedToken> = vec![ExtractedToken {
                key: whole_key.clone(),
                text: body.to_string(),
                kind: "number",
            }];
            let mut grounded = vec![false; tokens.len()];
            fallback_ground_tokens(&line, None, &tokens, &mut grounded);
            assert!(
                grounded[0],
                "the complete {body} token must ground through the bounded fallback"
            );
            for fragment in &fragment_texts {
                let fragment_tokens: Vec<ExtractedToken> = vec![ExtractedToken {
                    key: TcfTokenKey::BareNumber {
                        negative: false,
                        number: (*fragment).to_string(),
                    },
                    text: (*fragment).to_string(),
                    kind: "number",
                }];
                let mut fragment_grounded = vec![false; fragment_tokens.len()];
                fallback_ground_tokens(&line, None, &fragment_tokens, &mut fragment_grounded);
                assert!(
                    !fragment_grounded[0],
                    "the fragment `{fragment}` must not ground from {body}"
                );
            }
        }
    }

    #[test]
    fn a_locked_claims_query_classifies_as_learning_locked_retry() {
        // The store maps SQLITE_BUSY to `LearningError::locked`
        // (`LEARNING_LOCKED`, kind Lock); the live no-create path gates on
        // exactly that kind and returns the retryable outcome instead of a
        // fatal `LEARNING_DB_ERROR`. Pin the store side so both stay in sync.
        let mapped = crate::learning::LearningError::locked("fixture");
        assert_eq!(mapped.kind, crate::learning::LearningErrorKind::Lock);
        assert_eq!(mapped.code, "LEARNING_LOCKED");
        // Any other learning error class stays out of the retry lane.
        let state = crate::learning::LearningError::state("fixture");
        assert_ne!(state.kind, crate::learning::LearningErrorKind::Lock);
    }

    #[test]
    fn token_extraction_respects_boundaries_and_priorities() {
        let tokens = extract_tcf_tokens("阈值在 7ms 与 2026-12-04 锁定，v0.2.5 共 7 条");
        let summary: Vec<(&str, &str)> = tokens.iter().map(|t| (t.kind, t.text.as_str())).collect();
        assert_eq!(
            summary,
            vec![
                ("number_with_unit", "7ms"),
                ("date", "2026-12-04"),
                ("version", "v0.2.5"),
                ("count", "7 条"),
            ]
        );
    }

    #[test]
    fn seven_ms_matches_spaced_and_compact_forms() {
        let a = extract_tcf_tokens("延迟 7ms");
        let b = extract_tcf_tokens("延迟 7 ms");
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].kind, "number_with_unit");
        assert_eq!(a[0].key, b[0].key);
    }

    #[test]
    fn date_mixed_separators_and_overlapping_starts() {
        let mixed = extract_tcf_tokens("日期 2026-12/4 生效");
        assert_eq!(
            mixed[0].key,
            TcfTokenKey::Date {
                year: Some(2026),
                month: 12,
                day: 4
            }
        );

        let overlap = extract_tcf_tokens("前缀 2026-12-2026-1-2 尾部");
        assert!(
            overlap.iter().any(|t| t.key
                == TcfTokenKey::Date {
                    year: Some(2026),
                    month: 1,
                    day: 2
                }),
            "expected Date(2026-1-2) from overlapping starts: {overlap:?}"
        );

        let extra_digit = extract_tcf_tokens("编号 12026-12-04");
        assert!(!extra_digit.iter().any(|t| t.kind == "date"));
    }

    #[test]
    fn identifier_strict_regex_bare_number_and_full_nfkc() {
        // Identifier keeps trailing `-` (mod.rs != mod.rs-) and never skips
        // valid inner starts inside a maximal run (`_x-mod.rs` -> `mod.rs`,
        // `_x.foo_bar` -> `foo_bar`), while remaining strictly O(N).
        let a = extract_tcf_tokens("见 mod.rs");
        let b = extract_tcf_tokens("见 mod.rs-");
        assert_eq!(a[0].key, TcfTokenKey::Identifier("mod.rs".into()));
        assert_eq!(b[0].key, TcfTokenKey::Identifier("mod.rs-".into()));
        assert_ne!(a[0].key, b[0].key);

        let inner_dash = extract_tcf_tokens("见 _x-mod.rs 说明");
        assert!(
            inner_dash
                .iter()
                .any(|t| t.key == TcfTokenKey::Identifier("mod.rs".into())),
            "_x-mod.rs must yield inner mod.rs: {inner_dash:?}"
        );
        let inner_dot = extract_tcf_tokens("见 _x.foo_bar 说明");
        assert!(
            inner_dot
                .iter()
                .any(|t| t.key == TcfTokenKey::Identifier("foo_bar".into())),
            "_x.foo_bar must yield inner foo_bar: {inner_dot:?}"
        );
        let underscore_only = extract_tcf_tokens("见 _foo_bar 说明");
        assert!(
            !underscore_only
                .iter()
                .any(|t| t.key == TcfTokenKey::Identifier("foo_bar".into())),
            "_foo_bar must NOT yield foo_bar: {underscore_only:?}"
        );

        // Two-stream lazy identifier merge: `2026/12/4-mod.rs` yields BOTH
        // `Date(2026-12-04)` and `Identifier("mod.rs")`, whereas
        // `2026-12-04-mod.rs` lets the longer Identifier span win over Date.
        let date_then_ident = extract_tcf_tokens("见 2026/12/4-mod.rs 说明");
        assert!(
            date_then_ident.iter().any(|t| t.key
                == TcfTokenKey::Date {
                    year: Some(2026),
                    month: 12,
                    day: 4,
                }),
            "2026/12/4-mod.rs must yield Date(2026-12-04): {date_then_ident:?}"
        );
        assert!(
            date_then_ident
                .iter()
                .any(|t| t.key == TcfTokenKey::Identifier("mod.rs".into())),
            "2026/12/4-mod.rs must also yield Identifier(mod.rs): {date_then_ident:?}"
        );
        let longer_ident = extract_tcf_tokens("见 2026-12-04-mod.rs 说明");
        assert_eq!(longer_ident.len(), 1, "{longer_ident:?}");
        assert_eq!(
            longer_ident[0].key,
            TcfTokenKey::Identifier("2026-12-04-mod.rs".into())
        );

        // Linear-time regression on adversarial identifier runs
        let started = Instant::now();
        let adv1 = "1-".repeat(25_000);
        let adv2 = "_a".repeat(25_000);
        let adv3 = "a-".repeat(25_000);
        let _ = extract_tcf_tokens(&adv1);
        let _ = extract_tcf_tokens(&adv2);
        let _ = extract_tcf_tokens(&adv3);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "identifier scan took too long on adversarial runs: {:?}",
            started.elapsed()
        );

        // BareNumber uses its own boundary: `x7` yields BareNumber(+, "7"),
        // whereas `x7 ms` / `x7 条` must NOT emit a bare `7`.
        let x7 = extract_tcf_tokens("常量 x7");
        assert_eq!(
            x7[0].key,
            TcfTokenKey::BareNumber {
                negative: false,
                number: "7".into()
            }
        );
        let x7_ms = extract_tcf_tokens("常量 x7 ms");
        assert!(
            !x7_ms.iter().any(|t| matches!(
                &t.key,
                TcfTokenKey::BareNumber { number, .. } if number == "7"
            )),
            "x7 ms must not yield bare 7: {x7_ms:?}"
        );
        let x7_tiao = extract_tcf_tokens("常量 x7 条");
        assert!(
            !x7_tiao.iter().any(|t| matches!(
                &t.key,
                TcfTokenKey::BareNumber { number, .. } if number == "7"
            )),
            "x7 条 must not yield bare 7: {x7_tiao:?}"
        );

        // Version regex preserves Unicode `\d` after NFKC (e.g. Arabic-Indic digits `v١.٢`)
        let arabic_ver = extract_tcf_tokens("版本 v١.٢ 发布");
        assert_eq!(arabic_ver.len(), 1);
        assert_eq!(arabic_ver[0].key, TcfTokenKey::Version("v١.٢".into()));

        // Frozen v5 ASCII boundaries: U+0334 does not compose with `2`/`r`/`s`
        // and is outside ASCII `[A-Za-z0-9._-]` / `[A-Za-z0-9_]`, so original
        // token classes are preserved.
        let v_tilde = extract_tcf_tokens("版本 v1.2\u{0334}");
        assert_eq!(v_tilde.len(), 1);
        assert_eq!(v_tilde[0].key, TcfTokenKey::Version("v1.2".into()));
        let id_tilde = extract_tcf_tokens("标识 foo_bar\u{0334}");
        assert_eq!(id_tilde.len(), 1);
        assert_eq!(id_tilde[0].key, TcfTokenKey::Identifier("foo_bar".into()));
        let unit_tilde = extract_tcf_tokens("耗时 7ms\u{0334}");
        assert_eq!(unit_tilde.len(), 1);
        assert_eq!(
            unit_tilde[0].key,
            TcfTokenKey::NumberWithUnit {
                negative: false,
                number: "7".into(),
                unit: "ms".into(),
            }
        );

        // Full-string NFKC composes `r + U+0301` -> `ŕ`, so `foo_bar\u{0301}` does NOT yield `foo_bar`
        let combined = extract_tcf_tokens("标识 foo_bar\u{0301}");
        assert!(
            !combined
                .iter()
                .any(|t| t.key == TcfTokenKey::Identifier("foo_bar".into())),
            "combining acute must prevent matching foo_bar: {combined:?}"
        );

        // Ligature NFKC expansion never produces empty text
        let lig = extract_tcf_tokens("\u{FB01}12");
        assert_eq!(lig.len(), 1);
        assert!(!lig[0].text.is_empty());
    }

    #[test]
    fn nfkc_projection_linear_time_and_equivalence() {
        let samples = [
            "普通文本 v0.2.5 延迟 7 ms",
            "foo_bar\u{0301} \u{FB01}12 \u{304B}\u{FF9E} \u{1100}\u{1161}\u{11A8}",
            "v١.٢ Ｖ０．２．５",
            "\u{1611E}\u{1611E}",
            "a\u{0315}\u{0300} \u{0300}a\u{0323}\u{0302}",
        ];
        for s in samples {
            let proj = NfkcProjection::new(s);
            let expected: String = s.nfkc().collect();
            assert_eq!(proj.text, expected, "mismatch for {s:?}");
            if let Some(spans) = proj.spans.as_deref() {
                assert_eq!(spans.len(), proj.text.len());
            }
        }
        // Pure ASCII takes the identity projection (no span table at all).
        let ascii = NfkcProjection::new("plain ascii v1.2");
        assert!(ascii.spans.is_none());
        assert_eq!(ascii.original_start(3), 3);
        // Explicitly assert Gurung Khema U+1611E U+1611E -> U+16121 composition
        // matches `unicode_normalization`'s own NFKC output.
        let gk = NfkcProjection::new("\u{1611E}\u{1611E}");
        let gk_expected: String = "\u{1611E}\u{1611E}".nfkc().collect();
        assert_eq!(gk.text, gk_expected);
        assert_eq!(
            gk.original_slice("\u{1611E}\u{1611E}", 0, gk.text.len()),
            "\u{1611E}\u{1611E}"
        );

        // Adversarial long sequence of combining marks: must stay O(N) and exact.
        let long_seq = "\u{FF9E}\u{0334}".repeat(20_000);
        let started = Instant::now();
        let proj = NfkcProjection::new(&long_seq);
        let elapsed = started.elapsed();
        let expected: String = long_seq.nfkc().collect();
        assert_eq!(proj.text, expected);
        if let Some(spans) = proj.spans.as_deref() {
            assert_eq!(spans.len(), proj.text.len());
        }
        assert!(
            elapsed < Duration::from_secs(2),
            "NfkcProjection took too long ({elapsed:?}), expected linear time"
        );
    }

    #[test]
    fn evidence_nlink_requires_exact_one() {
        assert_eq!(check_evidence_nlink(0), Err(REASON_PATH_ESCAPE));
        assert_eq!(check_evidence_nlink(1), Ok(()));
        assert_eq!(
            check_evidence_nlink(2),
            Err(REASON_REF_MULTI_HARDLINK_REJECTED)
        );
    }

    #[test]
    fn source_cache_enforces_real_time_budget_and_caches_failures() {
        struct CountingReader {
            data: Vec<u8>,
            reported_len: u64,
            after_read_len: Option<u64>,
            trusted_disk: bool,
            pos: usize,
            reads: usize,
        }
        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = buf.len().min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                if let Some(grown) = self.after_read_len {
                    self.reported_len = grown;
                }
                Ok(n)
            }
        }
        impl SizedRead for CountingReader {
            fn current_len(&self) -> std::io::Result<u64> {
                Ok(self.reported_len)
            }

            fn has_trusted_metadata_size(&self) -> bool {
                self.trusted_disk
            }
        }

        #[cfg(windows)]
        let id = |n: u64| {
            let mut file_id_128 = [0u8; 16];
            file_id_128[..8].copy_from_slice(&n.to_le_bytes());
            FileIdentity::Windows {
                volume_serial: 1,
                file_id_128,
            }
        };
        #[cfg(unix)]
        let id = |n: u64| FileIdentity::Unix { dev: 1, ino: n };

        let mut cache = SourceCache::with_limits(100, 150);

        // 1. 100-byte disk file succeeds, total_bytes_read = 100.
        let mut r1 = CountingReader {
            data: vec![b'a'; 100],
            reported_len: 100,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert!(cache.read_bounded(id(1), &mut r1).is_ok());
        assert_eq!(cache.total_bytes_read, 100);

        // 1b. With remaining > 0, even a 0-st_size virtual file MUST actually call
        //     read() and return/charge its real bytes instead of returning empty!
        let mut r_virt = CountingReader {
            data: b"proc_val".to_vec(),
            reported_len: 0,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        assert_eq!(cache.read_bounded(id(101), &mut r_virt), Ok("proc_val"));
        assert!(r_virt.reads >= 1);
        assert_eq!(cache.total_bytes_read, 108);

        // 1c. With remaining > 0, a 0-byte disk file also probes read() to confirm EOF.
        let mut r_empty_early = CountingReader {
            data: Vec::new(),
            reported_len: 0,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(cache.read_bounded(id(102), &mut r_empty_early), Ok(""));
        assert_eq!(r_empty_early.reads, 1);
        assert_eq!(cache.total_bytes_read, 108);

        // 2. 100-byte file with remaining == 42 fails pre-read (0 reads, total stays <= 150).
        let mut r2 = CountingReader {
            data: vec![b'b'; 100],
            reported_len: 100,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            cache.read_bounded(id(2), &mut r2),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert!(cache.total_bytes_read <= 150);
        assert_eq!(r2.reads, 0);

        // Re-referencing failed identity id(2) returns cached error with 0 reads.
        let mut r2_again = CountingReader {
            data: vec![b'b'; 100],
            reported_len: 100,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            cache.read_bounded(id(2), &mut r2_again),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(r2_again.reads, 0);

        // 3. Exact 42-byte file exhausts budget to 150/150 (strictly <= 150).
        let mut r_exact = CountingReader {
            data: vec![b'd'; 42],
            reported_len: 42,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert!(cache.read_bounded(id(3), &mut r_exact).is_ok());
        assert_eq!(cache.total_bytes_read, 150);

        // 4a. Trusted disk 0-byte file at remaining == 0 STILL succeeds (0 bytes consumed),
        //     allowing `#L1` to resolve to `line_range_out_of_bounds`.
        let mut r_empty = CountingReader {
            data: Vec::new(),
            reported_len: 0,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(cache.read_bounded(id(4), &mut r_empty), Ok(""));
        assert_eq!(r_empty.reads, 0);
        assert_eq!(cache.total_bytes_read, 150);

        // 4b. Untrusted/virtual 0-st_size file at remaining == 0 MUST fail closed!
        let mut r_virt_zero_rem = CountingReader {
            data: b"hidden".to_vec(),
            reported_len: 0,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            cache.read_bounded(id(401), &mut r_virt_zero_rem),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(r_virt_zero_rem.reads, 0);
        assert_eq!(cache.total_bytes_read, 150);

        // 5. Non-empty file at remaining == 0 fails with 0 reads.
        let mut r_over = CountingReader {
            data: vec![b'c'; 10],
            reported_len: 10,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            cache.read_bounded(id(5), &mut r_over),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(r_over.reads, 0);
        assert_eq!(cache.total_bytes_read, 150);

        // 6. Concurrent growth beyond budget cap during read stops strictly at <= 150.
        let mut grow_cache = SourceCache::with_limits(100, 150);
        let mut g1 = CountingReader {
            data: vec![b'a'; 100],
            reported_len: 100,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert!(grow_cache.read_bounded(id(10), &mut g1).is_ok());
        let mut g2 = CountingReader {
            data: vec![b'b'; 80],
            reported_len: 50,
            after_read_len: Some(80),
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            grow_cache.read_bounded(id(11), &mut g2),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(grow_cache.total_bytes_read, 150);
        assert_eq!(g2.pos, 50);

        // 7. Virtual 0-st_size file streaming more bytes than remaining budget stops
        //    strictly at <= 150 and fails closed (never accepts truncated content).
        let mut virt_cache = SourceCache::with_limits(100, 150);
        let mut v1 = CountingReader {
            data: vec![b'a'; 100],
            reported_len: 100,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert!(virt_cache.read_bounded(id(20), &mut v1).is_ok());
        let mut v2 = CountingReader {
            data: vec![b'z'; 80],
            reported_len: 0,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            virt_cache.read_bounded(id(21), &mut v2),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(virt_cache.total_bytes_read, 150);
        assert_eq!(v2.pos, 50);

        // 8. Untrusted virtual file reporting inflated `st_size = 4096` with
        //    actual 2-byte content `"1\n"` and `remaining = 100` MUST NOT be
        //    pre-rejected; it reads `"1\n"` and charges only 2 bytes.
        let mut proc_cache = SourceCache::with_limits(100, 100);
        let mut p_small = CountingReader {
            data: b"1\n".to_vec(),
            reported_len: 4096,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        assert_eq!(proc_cache.read_bounded(id(30), &mut p_small), Ok("1\n"));
        assert_eq!(proc_cache.total_bytes_read, 2);

        // 9. Untrusted virtual file reporting `st_size = 4096` with actual
        //    500 bytes and `remaining = 98` fails closed with `source_budget_exceeded`
        //    while strictly respecting `total_bytes_read <= 100`.
        let mut p_large = CountingReader {
            data: vec![b'x'; 500],
            reported_len: 4096,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            proc_cache.read_bounded(id(31), &mut p_large),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(proc_cache.total_bytes_read, 100);
        assert_eq!(p_large.pos, 98);

        // 10. Linux trusted FS allowlist includes OverlayFS (`0x794c_7630`)
        //     and high-bit 32-bit magic numbers (`Btrfs 0x9123_683e`,
        //     `RAMFS 0x8584_58f6`, `EROFS 0xe0f5_e1e2`, `BCACHEFS 0xca45_1a4e`)
        //     converted without 32-bit sign extension, while strictly excluding
        //     FUSE, procfs, and sysfs.
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x794c_7630_u32 as i32
        ))); // OVERLAYFS_SUPER_MAGIC
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x0000_ef53_u32 as i32
        ))); // EXT4
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x0102_1994_u32 as i32
        ))); // TMPFS
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x9123_683e_u32 as i32
        ))); // BTRFS (bit-31 set: -1859950530i32)
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x8584_58f6_u32 as i32
        ))); // RAMFS (bit-31 set)
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0xe0f5_e1e2_u32 as i32
        ))); // EROFS (bit-31 set)
        assert!(is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0xca45_1a4e_u32 as i32
        ))); // BCACHEFS (bit-31 set)
        assert!(!is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x6573_5546_u32 as i32
        ))); // FUSE_SUPER_MAGIC
        assert!(!is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x0000_9fa0_u32 as i32
        ))); // PROC_SUPER_MAGIC
        assert!(!is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(
            0x6265_6572_u32 as i32
        ))); // SYSFS_MAGIC

        // 10b. End-to-end 32-bit Linux `f_type` regression fed into `SourceCache`
        //      joint cap (2 x 4 MiB = 8 MiB + 0-byte file): Btrfs and EROFS MUST
        //      pass all three, while FUSE MUST reject the 2nd 4 MiB file and
        //      the 0-byte file at `remaining == 0`.
        for (idx_base, raw32, expect_trusted) in [
            (60u64, 0x9123_683e_u32 as i32, true),  // Btrfs
            (70u64, 0xe0f5_e1e2_u32 as i32, true),  // EROFS
            (80u64, 0x6573_5546_u32 as i32, false), // FUSE
        ] {
            let trusted = is_trusted_linux_fs_magic(linux_statfs_magic_from_raw32(raw32));
            assert_eq!(trusted, expect_trusted);
            let mut c = SourceCache::with_limits(MAX_FILE_BYTES, 2 * MAX_FILE_BYTES);
            let mut fa = CountingReader {
                data: vec![b'a'; MAX_FILE_BYTES],
                reported_len: MAX_FILE_BYTES as u64,
                after_read_len: None,
                trusted_disk: trusted,
                pos: 0,
                reads: 0,
            };
            assert_eq!(
                c.read_bounded(id(idx_base), &mut fa).map(str::len),
                Ok(MAX_FILE_BYTES)
            );
            let mut fb = CountingReader {
                data: vec![b'b'; MAX_FILE_BYTES],
                reported_len: MAX_FILE_BYTES as u64,
                after_read_len: None,
                trusted_disk: trusted,
                pos: 0,
                reads: 0,
            };
            let mut f0 = CountingReader {
                data: Vec::new(),
                reported_len: 0,
                after_read_len: None,
                trusted_disk: trusted,
                pos: 0,
                reads: 0,
            };
            if expect_trusted {
                assert_eq!(
                    c.read_bounded(id(idx_base + 1), &mut fb).map(str::len),
                    Ok(MAX_FILE_BYTES)
                );
                assert_eq!(c.read_bounded(id(idx_base + 2), &mut f0), Ok(""));
            } else {
                assert_eq!(
                    c.read_bounded(id(idx_base + 1), &mut fb),
                    Err(REASON_SOURCE_BUDGET_EXCEEDED)
                );
                assert_eq!(
                    c.read_bounded(id(idx_base + 2), &mut f0),
                    Err(REASON_SOURCE_BUDGET_EXCEEDED)
                );
            }
        }

        // 11. Untrusted FS (`has_trusted_metadata_size == false`, e.g. FUSE):
        //     exact 4 MiB file MUST succeed via 1-byte EOF probe (charging 4 MiB),
        //     and 4 MiB + 1 B MUST fail with `ref_too_large` (charging 4 MiB + 1 B).
        let mut fuse_cache = SourceCache::with_limits(MAX_FILE_BYTES, 16 * 1024 * 1024);
        let mut exact_4m = CountingReader {
            data: vec![b'k'; MAX_FILE_BYTES],
            reported_len: MAX_FILE_BYTES as u64,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        let exact_text = fuse_cache
            .read_bounded(id(40), &mut exact_4m)
            .expect("exact 4 MiB file on untrusted FS must succeed via 1-byte EOF probe");
        assert_eq!(exact_text.len(), MAX_FILE_BYTES);
        assert_eq!(fuse_cache.total_bytes_read, MAX_FILE_BYTES);

        let mut over_4m = CountingReader {
            data: vec![b'm'; MAX_FILE_BYTES + 1],
            reported_len: (MAX_FILE_BYTES + 1) as u64,
            after_read_len: None,
            trusted_disk: false,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            fuse_cache.read_bounded(id(41), &mut over_4m),
            Err(REASON_REF_TOO_LARGE)
        );
        assert_eq!(
            fuse_cache.total_bytes_read,
            MAX_FILE_BYTES + MAX_FILE_BYTES + 1
        );

        // 12. Trusted local/OverlayFS simultaneous single-file + cumulative cap
        //     hit (`single_file_cap = 4 MiB`, `budget_cap = 8 MiB`):
        //     two exact 4 MiB files both pass without reading byte `8 MiB + 1`,
        //     a subsequent 0-byte file returns `Ok("")` with 0 reads, and a
        //     subsequent 1-byte file fails pre-read with `source_budget_exceeded`.
        let mut joint_cache = SourceCache::with_limits(MAX_FILE_BYTES, 2 * MAX_FILE_BYTES);
        let mut joint_f1 = CountingReader {
            data: vec![b'a'; MAX_FILE_BYTES],
            reported_len: MAX_FILE_BYTES as u64,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            joint_cache
                .read_bounded(id(50), &mut joint_f1)
                .map(str::len),
            Ok(MAX_FILE_BYTES)
        );
        assert_eq!(joint_cache.total_bytes_read, MAX_FILE_BYTES);

        let mut joint_f2 = CountingReader {
            data: vec![b'b'; MAX_FILE_BYTES],
            reported_len: MAX_FILE_BYTES as u64,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            joint_cache
                .read_bounded(id(51), &mut joint_f2)
                .map(str::len),
            Ok(MAX_FILE_BYTES)
        );
        assert_eq!(joint_cache.total_bytes_read, 2 * MAX_FILE_BYTES);
        assert_eq!(joint_f2.pos, MAX_FILE_BYTES);

        let mut joint_empty = CountingReader {
            data: Vec::new(),
            reported_len: 0,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(joint_cache.read_bounded(id(52), &mut joint_empty), Ok(""));
        assert_eq!(joint_empty.reads, 0);
        assert_eq!(joint_cache.total_bytes_read, 2 * MAX_FILE_BYTES);

        let mut joint_one = CountingReader {
            data: b"x".to_vec(),
            reported_len: 1,
            after_read_len: None,
            trusted_disk: true,
            pos: 0,
            reads: 0,
        };
        assert_eq!(
            joint_cache.read_bounded(id(53), &mut joint_one),
            Err(REASON_SOURCE_BUDGET_EXCEEDED)
        );
        assert_eq!(joint_one.reads, 0);
        assert_eq!(joint_cache.total_bytes_read, 2 * MAX_FILE_BYTES);
    }

    #[test]
    fn cli_path_guards_and_literal_deleted_filename() {
        // Unix separator semantics: only `/` is a separator; literal `\` is valid.
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            "/tmp/repo/.am-context/",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            false,
        )
        .is_err());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            "/tmp/repo/.am-context/.",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            false,
        )
        .is_err());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            "/tmp/repo/nonexistent/../.am-context",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            false,
        )
        .is_err());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            r"/tmp/dir\name/.am-context",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            false,
        )
        .is_ok());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            r"/tmp/a\./.am-context",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            false,
        )
        .is_ok());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            r"/tmp/a\.b/.am-context",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            false,
        )
        .is_ok());

        // Windows separator semantics: both `/` and `\` are separators.
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            r"C:\repo\.am-context\",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            true,
        )
        .is_err());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            r"C:\repo\.am-context\.",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            true,
        )
        .is_err());
        assert!(validate_cli_path_no_deref_bypass_for_platform(
            r"C:\repo\..\.am-context",
            "--tcf-root",
            ERR_TCF_INVALID_LAYOUT,
            true,
        )
        .is_err());

        // `--workspace` permits trailing `/` and `/.` directory spellings,
        // and a legitimate file literally named `note (deleted)` opens cleanly.
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws_dir = tmp.path().join("ws");
        fs::create_dir_all(&ws_dir).expect("mkdir ws");
        fs::write(ws_dir.join("note (deleted)"), "v0.2.6\n").expect("write");
        let ws_slash = PathBuf::from(format!("{}/", ws_dir.display()));
        let ws_dot = PathBuf::from(format!("{}/.", ws_dir.display()));
        assert!(open_workspace_root(&ws_slash).is_ok());
        assert!(open_workspace_root(&ws_dot).is_ok());
        let root = open_workspace_root(&ws_dir).expect("open ws");
        let opened = walk_and_open_under_root(&root, &["note (deleted)".to_string()])
            .expect("literal ` (deleted)` filename must be accepted");
        assert_eq!(opened.nlink, 1);
    }

    #[test]
    fn load_rejected_index_handles_races_orphan_wal_and_symlink_target() {
        let make_cand_json = |claim: &str, cp: &str| {
            let cid = crate::learning::model::candidate_id_for(claim, "rule", "AGENTS.md");
            serde_json::json!({
                "schema_version": 1,
                "candidate_id": cid,
                "revision": 1,
                "status": "candidate",
                "claim": claim,
                "target_kind": "rule",
                "proposed_target": "AGENTS.md",
                "applicability": ["always"],
                "counterexamples": [],
                "unknowns": [],
                "evidence": [{
                    "ref": format!("archive-record:{}", "a".repeat(64)),
                    "span_sha256": "b".repeat(64),
                    "archive_generation": "gen-1",
                    "observed_at": "2026-12-04T00:00:00Z",
                    "actor": "opencode:test",
                    "session_kind": "interactive",
                    "origin_class": "owner",
                    "evidence_kind": "user_statement",
                    "recall_taint": false
                }],
                "contradicting_evidence": [],
                "dedup": {
                    "query": "",
                    "matches": [],
                    "disposition": "pending",
                    "checked_at": null
                },
                "reuse": [],
                "validation": [],
                "promotion": {
                    "approval": null,
                    "apply": null,
                    "verification": null
                },
                "ingestions": [],
                "source_checkpoint": cp,
                "extractor": "test-extractor",
                "created_at": "2026-12-04T00:00:00Z",
                "updated_at": "2026-12-04T00:00:00Z"
            })
        };

        let write_rejected = |root: &Path, claim: &str, cp: &str| {
            let mut store = LearningStore::open(root).expect("open store");
            let out = store.ingest(&make_cand_json(claim, cp)).expect("ingest");
            let req = crate::learning::QualifyRequest::parse(
                &out.candidate_id,
                "rejected",
                "opencode:race_rev",
                Some("并发写入反例"),
                Some("反例"),
                None,
                None,
                None,
            )
            .expect("req");
            store.qualify(&req, false).expect("qualify");
        };

        // Race A1: offline -> concurrent uncheckpointed WAL write between immutable read and post-check.
        let tmp1 = tempfile::tempdir().expect("tmp1");
        let root1 = tmp1.path().join("learn1");
        LearningStore::init(&root1).expect("init 1");
        let db1 = root1.join(DB_FILE);
        {
            let c = Connection::open(&db1).expect("cp1");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate1");
        }
        let mut pin_holder: Option<Connection> = None;
        let idx1 = load_rejected_index_with_hook(&root1, |attempt, pt| {
            if attempt == 0 && pt == LoadRaceHookPoint::AfterStep2Read {
                let pin = Connection::open(&db1).expect("pin");
                pin.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM candidates;")
                    .expect("pin tx");
                write_rejected(&root1, "并发写入方案 v9.1.0", "cp-race-a1");
                pin_holder = Some(pin);
            }
        })
        .expect("race A1 must recover via live WAL fallback");
        drop(pin_holder);
        let norm1 = normalize_for_rejection("并发写入方案 v9.1.0");
        assert!(
            idx1.contains_key(&norm1),
            "post-check must catch concurrent -wal write and load latest rejected claim"
        );

        // Race A2: offline -> concurrent write + checkpoint during Step 2 while
        // `SQLITE_LOCK_SHARED` is held. Because `SQLITE_LOCK_SHARED` blocks
        // `sqlite3WalClose` from unlinking `-shm`, T2 post-check deterministically
        // catches the write and reloads the new rejected claim!
        let tmp2 = tempfile::tempdir().expect("tmp2");
        let root2 = tmp2.path().join("learn2");
        LearningStore::init(&root2).expect("init 2");
        let db2 = root2.join(DB_FILE);
        let shm2 = path_with_suffix(&db2, "-shm");
        {
            let c = Connection::open(&db2).expect("cp2");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate2");
        }
        assert!(!shm2.exists(), "offline DB starts with no -shm");
        let mut shm_pinned_by_shared_lock = false;
        let idx2 = load_rejected_index_with_hook(&root2, |attempt, pt| {
            if attempt == 0 && pt == LoadRaceHookPoint::AfterStep2Read {
                write_rejected(&root2, "并发落盘方案 v9.2.0", "cp-race-a2");
                let c = Connection::open(&db2).expect("cp2 after");
                c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .expect("truncate2 after");
                drop(c);
                // Step 2's `SQLITE_LOCK_SHARED` must prevent `sqlite3WalClose`
                // from deleting `-shm`!
                shm_pinned_by_shared_lock = shm2.exists();
            }
        })
        .expect("race A2 must detect change and reload");
        assert!(
            shm_pinned_by_shared_lock,
            "SQLITE_LOCK_SHARED during Step 2 must prevent sqlite3WalClose from deleting -shm"
        );
        let norm2 = normalize_for_rejection("并发落盘方案 v9.2.0");
        assert!(
            idx2.contains_key(&norm2),
            "post-check must catch concurrent checkpointed write"
        );

        // Race B: live non-empty WAL -> writer checkpoints back to offline before Step 1 runs.
        // MUST succeed AND MUST NOT create `-wal` or `-shm` in the writable directory!
        let tmp3 = tempfile::tempdir().expect("tmp3");
        let root3 = tmp3.path().join("learn3");
        LearningStore::init(&root3).expect("init 3");
        let db3 = root3.join(DB_FILE);
        let wal3 = path_with_suffix(&db3, "-wal");
        let shm3 = path_with_suffix(&db3, "-shm");
        {
            let c = Connection::open(&db3).expect("cp3");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate3");
        }
        let pin3 = Connection::open(&db3).expect("pin3");
        pin3.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM candidates;")
            .expect("pin3 tx");
        write_rejected(&root3, "活WAL切回离线 v9.3.0", "cp-race-b");
        let mut pin3_opt = Some(pin3);
        let idx3 = load_rejected_index_with_hook(&root3, |attempt, pt| {
            if attempt == 0 && pt == LoadRaceHookPoint::BeforeStep1 {
                drop(pin3_opt.take());
                let c = Connection::open(&db3).expect("cp3 mid");
                c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .expect("truncate3 mid");
                drop(c);
                assert!(!wal3.exists() && !shm3.exists());
            }
        })
        .expect("race B must succeed after live WAL switches back to offline");
        let norm3 = normalize_for_rejection("活WAL切回离线 v9.3.0");
        assert!(
            idx3.contains_key(&norm3),
            "live WAL -> offline switch must still read committed rejected claim"
        );
        assert!(
            !wal3.exists(),
            "race B must NOT recreate -wal on offline DB"
        );
        assert!(
            !shm3.exists(),
            "race B must NOT recreate -shm on offline DB"
        );

        // Orphan non-empty `-wal` with NO `-shm`: MUST fail closed (ERR_LEARNING_DB_ERROR),
        // MUST NOT silently return stale main DB, and MUST NOT create `-shm`!
        let tmp4 = tempfile::tempdir().expect("tmp4");
        let src_root = tmp4.path().join("src_wal");
        LearningStore::init(&src_root).expect("init src");
        let src_db = src_root.join(DB_FILE);
        {
            let c = Connection::open(&src_db).expect("cp src");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate src");
        }
        let pin4 = Connection::open(&src_db).expect("pin4");
        pin4.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM candidates;")
            .expect("pin4 tx");
        write_rejected(&src_root, "孤儿WAL未落盘 v9.4.0", "cp-orphan");
        let orphan_root = tmp4.path().join("orphan_dir");
        fs::create_dir_all(&orphan_root).expect("mkdir orphan");
        fs::copy(&src_db, orphan_root.join(DB_FILE)).expect("copy db");
        fs::copy(
            path_with_suffix(&src_db, "-wal"),
            path_with_suffix(&orphan_root.join(DB_FILE), "-wal"),
        )
        .expect("copy wal");
        drop(pin4);
        let orphan_shm = path_with_suffix(&orphan_root.join(DB_FILE), "-shm");
        assert!(!orphan_shm.exists());
        let orphan_err = load_rejected_index(&orphan_root)
            .expect_err("orphan non-empty -wal without -shm must fail closed");
        assert_eq!(orphan_err.code, ERR_LEARNING_DB_ERROR);
        assert!(
            !orphan_shm.exists(),
            "orphan -wal rejection must NEVER create -shm"
        );

        // Symlinked `learning.db` pointing to a live WAL DB in another directory:
        // must derive `-wal`/`-shm` from the resolved target path and detect the
        // target's uncheckpointed `rejected` claim.
        let tmp5 = tempfile::tempdir().expect("tmp5");
        let real_dir = tmp5.path().join("real_target");
        LearningStore::init(&real_dir).expect("init real");
        let real_db = real_dir.join(DB_FILE);
        {
            let c = Connection::open(&real_db).expect("cp real");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate real");
        }
        let pin5 = Connection::open(&real_db).expect("pin5");
        pin5.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM candidates;")
            .expect("pin5 tx");
        write_rejected(&real_dir, "符号链接目标WAL v9.5.0", "cp-symlink");

        // Always verify target binding derives the real target `-wal`.
        let bound_real = resolve_db_target_binding(&real_db).expect("bind real");
        assert_eq!(
            bound_real.target_wal_path,
            path_with_suffix(&bound_real.target_path, "-wal")
        );
        assert!(
            fs::metadata(&bound_real.target_wal_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
            "target -wal must be non-empty"
        );

        let link_dir = tmp5.path().join("link_root");
        fs::create_dir_all(&link_dir).expect("mkdir link_dir");
        let link_db = link_dir.join(DB_FILE);
        #[cfg(unix)]
        let symlink_res = std::os::unix::fs::symlink(&real_db, &link_db);
        #[cfg(windows)]
        let symlink_res = std::os::windows::fs::symlink_file(&real_db, &link_db);
        match symlink_res {
            Ok(()) => {
                let bound_link = resolve_db_target_binding(&link_db).expect("bind symlink");
                assert_eq!(bound_link.file_id, bound_real.file_id);
                assert_eq!(bound_link.target_wal_path, bound_real.target_wal_path);
                let idx5 = load_rejected_index(&link_dir)
                    .expect("symlinked learning.db must read live target WAL");
                let norm5 = normalize_for_rejection("符号链接目标WAL v9.5.0");
                assert!(
                    idx5.contains_key(&norm5),
                    "symlinked learning.db must detect rejected claim in target dir -wal"
                );
                assert!(
                    !path_with_suffix(&link_db, "-wal").exists()
                        && !path_with_suffix(&link_db, "-shm").exists(),
                    "symlink dir must have no sidecars created"
                );
            }
            #[cfg(windows)]
            Err(err)
                if err.raw_os_error() == Some(1314)
                    || err.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                let idx5 = load_rejected_index(&real_dir).expect("live target WAL");
                let norm5 = normalize_for_rejection("符号链接目标WAL v9.5.0");
                assert!(idx5.contains_key(&norm5));
            }
            Err(err) => panic!("unexpected symlink error: {err}"),
        }
        drop(pin5);

        // Hardlink alias (`nlink > 1`): MUST fail closed with ERR_LEARNING_DB_ERROR!
        let tmp6 = tempfile::tempdir().expect("tmp6");
        let hl_root = tmp6.path().join("hl_root");
        LearningStore::init(&hl_root).expect("init hl");
        let hl_db = hl_root.join(DB_FILE);
        {
            let c = Connection::open(&hl_db).expect("cp hl");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate hl");
        }
        let hl_alias = tmp6.path().join("hardlink_alias.db");
        fs::hard_link(&hl_db, &hl_alias).expect("hard_link db");
        let hl_err = load_rejected_index(&hl_root)
            .expect_err("hardlinked learning.db (nlink == 2) must fail closed");
        assert_eq!(hl_err.code, ERR_LEARNING_DB_ERROR);

        // Step 1 target swap: replacing `learning.db` at `BeforeStep1` with another
        // valid v5 DB MUST be caught by in-transaction handle verification (never
        // silently accepted as the original DB).
        // (a) One-shot swap: attempt 0 rejects mismatched handle, re-binds on attempt 1,
        //     and returns the new DB's consistent rejected set.
        let tmp7 = tempfile::tempdir().expect("tmp7");
        let swap_root = tmp7.path().join("swap_root");
        let alt_root = tmp7.path().join("alt_root");
        LearningStore::init(&swap_root).expect("init swap");
        LearningStore::init(&alt_root).expect("init alt");
        write_rejected(&swap_root, "原库记录 v1.0.0", "cp-swap-a");
        write_rejected(&alt_root, "替换库记录 v2.0.0", "cp-swap-b");
        for root in [&swap_root, &alt_root] {
            let c = Connection::open(root.join(DB_FILE)).expect("cp swap");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
                .expect("to delete");
        }
        let swap_db = swap_root.join(DB_FILE);
        let alt_db = alt_root.join(DB_FILE);
        let swapped_old = tmp7.path().join("swapped_old.db");
        let mut step1_calls = 0usize;
        let idx7 = load_rejected_index_with_hook(&swap_root, |attempt, pt| {
            if pt == LoadRaceHookPoint::BeforeStep1 {
                step1_calls += 1;
                if attempt == 0 {
                    fs::rename(&swap_db, &swapped_old).expect("move orig");
                    fs::rename(&alt_db, &swap_db).expect("move alt into place");
                }
            }
        })
        .expect("one-shot swap must reject attempt 0 and re-bind cleanly on attempt 1");
        assert!(
            step1_calls >= 2,
            "attempt 0 must detect handle mismatch and retry, got step1_calls={step1_calls}"
        );
        assert!(idx7.contains_key(&normalize_for_rejection("替换库记录 v2.0.0")));
        assert!(!idx7.contains_key(&normalize_for_rejection("原库记录 v1.0.0")));

        // (b) Continuous swap on every attempt: exhausts retries and fails closed!
        let tmp7b = tempfile::tempdir().expect("tmp7b");
        let cswap_root = tmp7b.path().join("cswap_root");
        LearningStore::init(&cswap_root).expect("init cswap");
        let cswap_db = cswap_root.join(DB_FILE);
        {
            let c = Connection::open(&cswap_db).expect("cp cswap");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
                .expect("to delete");
        }
        let mut standby_dbs = Vec::new();
        for i in 0..3 {
            let r = tmp7b.path().join(format!("standby_{i}"));
            LearningStore::init(&r).expect("init standby");
            let c = Connection::open(r.join(DB_FILE)).expect("cp standby");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
                .expect("to delete");
            standby_dbs.push(r.join(DB_FILE));
        }
        let cswap_err = load_rejected_index_with_hook(&cswap_root, |attempt, pt| {
            if pt == LoadRaceHookPoint::BeforeStep1 {
                let archive_old = tmp7b.path().join(format!("evicted_{attempt}.db"));
                fs::rename(&cswap_db, &archive_old).expect("evict");
                fs::rename(&standby_dbs[attempt], &cswap_db).expect("swap in standby");
            }
        })
        .expect_err("continuous swap must exhaust retries and fail closed");
        assert_eq!(cswap_err.code, ERR_LEARNING_DB_ERROR);

        // Hot rollback journal (journal_mode = DELETE with uncommitted dirty pages
        // flushed to main DB + active `-journal` sidecar): MUST fail closed with
        // ERR_LEARNING_DB_ERROR and NEVER fall back to immutable!
        let tmp8 = tempfile::tempdir().expect("tmp8");
        let hot_src_root = tmp8.path().join("hot_src");
        LearningStore::init(&hot_src_root).expect("init hot src");
        let hot_src_db = hot_src_root.join(DB_FILE);
        {
            let conn = Connection::open(&hot_src_db).expect("open hot src");
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
                .expect("switch to DELETE");
        }
        let hot_dir = tmp8.path().join("hot_crash");
        fs::create_dir_all(&hot_dir).expect("mkdir hot_dir");
        let hot_db = hot_dir.join(DB_FILE);
        let hot_journal = path_with_suffix(&hot_db, "-journal");
        {
            let writer = Connection::open(&hot_src_db).expect("open hot writer");
            writer
                .execute_batch("PRAGMA cache_size=1; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")
                .expect("begin uncommitted tx");
            // Spill enough dirty pages under cache_size=1 to create a real non-empty
            // rollback `-journal` and flush dirty pages into the main DB file.
            let big_blob = "X".repeat(8192);
            for i in 0..16 {
                writer
                    .execute(
                        "INSERT INTO candidates (candidate_id, revision, status, record_json, \
                         payload_sha256, created_at, updated_at) \
                         VALUES (?1, 1, 'candidate', ?2, ?3, '2026-12-04T00:00:00Z', '2026-12-04T00:00:00Z')",
                        rusqlite::params![format!("cand_dirty_{i}"), &big_blob, "a".repeat(64)],
                    )
                    .expect("insert dirty row");
            }
            let src_journal = path_with_suffix(&hot_src_db, "-journal");
            assert!(
                fs::metadata(&src_journal)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false),
                "uncommitted spilled transaction must produce non-empty -journal"
            );
            // Snapshot both DB and active `-journal` before dropping (rolling back) writer.
            fs::copy(&hot_src_db, &hot_db).expect("copy hot db");
            fs::copy(&src_journal, &hot_journal).expect("copy hot journal");
        }
        let hot_bytes = fs::read(&hot_db).expect("read hot db");
        assert_eq!(
            &hot_bytes[18..=19],
            &[1u8, 1u8],
            "hot-journal fixture must be in rollback-journal mode (header [1, 1])"
        );
        assert!(
            fs::metadata(&hot_journal)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
            "hot-journal fixture must have non-empty -journal"
        );
        let hot_err = load_rejected_index(&hot_dir)
            .expect_err("hot rollback journal must fail closed (never immutable fallback)");
        assert_eq!(hot_err.code, ERR_LEARNING_DB_ERROR);
        assert!(
            hot_journal.exists(),
            "read-only audit must never delete hot -journal"
        );

        // (c) Interleaved `A -> B -> A` swap: at `BeforeStep1` swap B into place
        //     so Step 1 opens & queries B; on Unix, swap A back into place at
        //     `AfterStep1QueryBeforeVerify` BEFORE handle verification runs.
        //     Inspecting SQLite's actual underlying fd/HANDLE MUST still catch
        //     that Step 1 opened B != A and never silently accept B as A!
        let tmp7c = tempfile::tempdir().expect("tmp7c");
        let aba_root = tmp7c.path().join("aba_root");
        let aba_b_root = tmp7c.path().join("aba_b_root");
        LearningStore::init(&aba_root).expect("init aba A");
        LearningStore::init(&aba_b_root).expect("init aba B");
        write_rejected(&aba_root, "交错原库记录 v3.0.0", "cp-aba-a");
        write_rejected(&aba_b_root, "交错替换记录 v4.0.0", "cp-aba-b");
        for root in [&aba_root, &aba_b_root] {
            let c = Connection::open(root.join(DB_FILE)).expect("cp aba");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
                .expect("aba delete");
        }
        let aba_db = aba_root.join(DB_FILE);
        let aba_b_db = aba_b_root.join(DB_FILE);
        let aba_saved_a = tmp7c.path().join("aba_saved_a.db");
        let aba_saved_b = tmp7c.path().join("aba_saved_b.db");
        let mut aba_step1_calls = 0usize;
        let idx7c = load_rejected_index_with_hook(&aba_root, |attempt, pt| {
            if pt == LoadRaceHookPoint::BeforeStep1 {
                aba_step1_calls += 1;
                if attempt == 0 {
                    fs::rename(&aba_db, &aba_saved_a).expect("move A out");
                    fs::rename(&aba_b_db, &aba_db).expect("move B in");
                }
            }
            #[cfg(unix)]
            if attempt == 0 && pt == LoadRaceHookPoint::AfterStep1QueryBeforeVerify {
                // Swap A right back while SQLite still holds B's fd open!
                fs::rename(&aba_db, &aba_saved_b).expect("move open B out");
                fs::rename(&aba_saved_a, &aba_db).expect("restore A before verify");
            }
            #[cfg(not(unix))]
            let _ = &aba_saved_b;
        })
        .expect("interleaved swap must reject attempt 0 and recover on attempt 1");
        assert!(
            aba_step1_calls >= 2,
            "attempt 0 must reject mismatched SQLite OS handle even under B -> A interleave"
        );
        #[cfg(unix)]
        {
            assert!(idx7c.contains_key(&normalize_for_rejection("交错原库记录 v3.0.0")));
            assert!(!idx7c.contains_key(&normalize_for_rejection("交错替换记录 v4.0.0")));
        }
        #[cfg(windows)]
        {
            assert!(idx7c.contains_key(&normalize_for_rejection("交错替换记录 v4.0.0")));
            assert!(!idx7c.contains_key(&normalize_for_rejection("交错原库记录 v3.0.0")));
        }

        // >16 MiB large offline WAL DB equal-length checkpoint race:
        // Pre-allocate ~18 MiB with internal free pages (delete 1 x 1 MiB row
        // without VACUUM), checkpoint to offline WAL (no `-wal`/`-shm`), then
        // during `AfterStep2Read` write a new rejected claim and run
        // `PRAGMA wal_checkpoint(TRUNCATE)` so file length stays IDENTICAL.
        // `SQLITE_LOCK_SHARED` prevents `sqlite3WalClose` from deleting `-shm`,
        // so Step 2 T2 post-check catches the race on >16 MiB DBs with zero
        // full-file hashing and NEVER returns the stale snapshot!
        let tmp9 = tempfile::tempdir().expect("tmp9");
        let big_root = tmp9.path().join("big_wal");
        LearningStore::init(&big_root).expect("init big");
        let big_db = big_root.join(DB_FILE);
        let big_shm = path_with_suffix(&big_db, "-shm");
        {
            let conn = Connection::open(&big_db).expect("open big");
            let pad_1m = "P".repeat(1024 * 1024);
            let tx = conn.unchecked_transaction().expect("big tx");
            for i in 0..18 {
                tx.execute(
                    "INSERT INTO candidates (candidate_id, revision, status, record_json, \
                     payload_sha256, created_at, updated_at) \
                     VALUES (?1, 1, 'candidate', ?2, ?3, '2026-12-04T00:00:00Z', '2026-12-04T00:00:00Z')",
                    rusqlite::params![format!("cand_pad_{i:02}"), &pad_1m, "b".repeat(64)],
                )
                .expect("insert 1 MiB pad row");
            }
            // Free 1 MiB of internal pages without VACUUM so a subsequent write +
            // checkpoint fits in-place at the exact same file length!
            tx.execute(
                "DELETE FROM candidates WHERE candidate_id = 'cand_pad_17'",
                [],
            )
            .expect("free internal pages");
            tx.commit().expect("commit big pad");
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate big offline");
        }
        let big_len_before = fs::metadata(&big_db).expect("big meta").len();
        assert!(
            big_len_before > 16 * 1024 * 1024,
            "large DB fixture must exceed 16 MiB, got {big_len_before}"
        );
        assert!(!big_shm.exists(), "offline >16 MiB DB starts without -shm");
        let mut big_len_unchanged = false;
        let mut big_shm_pinned = false;
        let big_res = load_rejected_index_with_hook(&big_root, |attempt, pt| {
            if attempt == 0 && pt == LoadRaceHookPoint::AfterStep2Read {
                write_rejected(&big_root, "大库等长落盘 v17.0.0", "cp-big-17m");
                let c = Connection::open(&big_db).expect("cp big mid");
                let (busy_full, log_full, ckpt_full): (i64, i64, i64) = c
                    .query_row("PRAGMA wal_checkpoint(FULL);", [], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .expect("checkpoint FULL big mid");
                assert_eq!(busy_full, 0, "wal_checkpoint(FULL) must not be busy");
                assert!(
                    log_full > 0,
                    "dirty WAL frames must exist before checkpoint"
                );
                assert_eq!(
                    ckpt_full, log_full,
                    "every dirty WAL frame must be checkpointed back into main DB"
                );
                let (busy_trunc, log_trunc, ckpt_trunc): (i64, i64, i64) = c
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .expect("truncate big mid");
                assert_eq!(busy_trunc, 0, "wal_checkpoint(TRUNCATE) must not be busy");
                assert_eq!(
                    (log_trunc, ckpt_trunc),
                    (0, 0),
                    "wal_checkpoint(TRUNCATE) must reset WAL to 0 frames"
                );
                drop(c);
                let len_after = fs::metadata(&big_db).expect("big meta after").len();
                big_len_unchanged = len_after == big_len_before;
                big_shm_pinned = big_shm.exists();
            }
        });
        assert!(
            big_len_unchanged,
            "equal-length >16 MiB checkpoint must keep main DB file size identical"
        );
        assert!(
            big_shm_pinned,
            "SQLITE_LOCK_SHARED must prevent sqlite3WalClose from deleting -shm on >16 MiB DB"
        );
        let norm_big = normalize_for_rejection("大库等长落盘 v17.0.0");
        match big_res {
            Ok(idx) => assert!(
                idx.contains_key(&norm_big),
                ">16 MiB Step 2 post-check must NEVER return stale snapshot missing new rejected claim"
            ),
            Err(err) => assert_eq!(err.code, ERR_LEARNING_DB_ERROR),
        }

        // Same-process lock preservation (child-process external lock probe):
        // Hold an active `BEGIN IMMEDIATE` write lock in this process (both
        // rollback-journal DELETE mode and WAL mode), run `load_rejected_index`,
        // then spawn a separate child process trying non-blocking `BEGIN IMMEDIATE`
        // (`busy_timeout(0)`). The parent's lock MUST remain intact (exit 42),
        // and MUST succeed (exit 0) once the parent drops its connection.
        let run_lock_probe_child = |db: &Path| -> Option<i32> {
            let exe = std::env::current_exe().expect("current_exe");
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "grounding::tcf::tests::lock_probe_child_helper",
                    "--ignored",
                ])
                .env("TCF_LOCK_PROBE_DB", db)
                .status()
                .expect("spawn lock probe child");
            status.code()
        };
        for journal_mode in ["DELETE", "WAL"] {
            let tmp_lock = tempfile::tempdir().expect("tmp_lock");
            let lock_root = tmp_lock.path().join(format!("lock_{journal_mode}"));
            LearningStore::init(&lock_root).expect("init lock root");
            let lock_db = lock_root.join(DB_FILE);
            {
                let c = Connection::open(&lock_db).expect("setup mode");
                c.execute_batch(&format!(
                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode={journal_mode};"
                ))
                .expect("set journal_mode");
            }
            let holder = Connection::open(&lock_db).expect("open holder");
            holder
                .execute_batch("BEGIN IMMEDIATE;")
                .expect("holder BEGIN IMMEDIATE");
            // `load_rejected_index` must succeed without disturbing `holder`'s lock!
            let _ = load_rejected_index(&lock_root)
                .expect("load_rejected_index must succeed alongside active BEGIN IMMEDIATE");
            assert_eq!(
                run_lock_probe_child(&lock_db),
                Some(42),
                "same-process {journal_mode} lock must remain held against external child process after load_rejected_index"
            );
            drop(holder);
            assert_eq!(
                run_lock_probe_child(&lock_db),
                Some(0),
                "child probe must succeed once parent releases {journal_mode} lock"
            );
        }

        // Verify platform-aware `?readonly_shm=1` URI encoding (Unix `%5C` & Windows UNC).
        assert_eq!(
            sqlite_readonly_shm_uri_unix(r"/tmp/a\b/c d/learning.db"),
            "file:///tmp/a%5Cb/c%20d/learning.db?readonly_shm=1"
        );
        assert_eq!(
            sqlite_readonly_shm_uri_windows(r"\\?\C:\dir name\中文#1?2%3\learning.db"),
            "file:///C:/dir%20name/%E4%B8%AD%E6%96%87%231%3F2%253/learning.db?readonly_shm=1"
        );
        assert_eq!(
            sqlite_readonly_shm_uri_windows(r"\\?\UNC\server\share\中文\learning.db"),
            "file:////server/share/%E4%B8%AD%E6%96%87/learning.db?readonly_shm=1"
        );
    }

    #[test]
    #[ignore = "helper invoked as a child process by load_rejected_index_handles_races_orphan_wal_and_symlink_target"]
    fn lock_probe_child_helper() {
        let Ok(db_path) = std::env::var("TCF_LOCK_PROBE_DB") else {
            return;
        };
        let conn = Connection::open(&db_path).expect("child open db");
        conn.busy_timeout(Duration::from_millis(0))
            .expect("child busy_timeout(0)");
        match conn.execute_batch("BEGIN IMMEDIATE;") {
            Ok(()) => {}
            Err(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                // External lock IS still held by parent -> exit with sentinel code 42.
                std::process::exit(42);
            }
            Err(other) => {
                eprintln!("unexpected child lock probe error: {other}");
                std::process::exit(99);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_128bit_file_identity_matches_same_file_and_distinguishes_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path_a = tmp.path().join("alpha.txt");
        let path_b = tmp.path().join("beta.txt");
        fs::write(&path_a, "alpha").expect("write alpha");
        fs::write(&path_b, "beta").expect("write beta");

        let fa1 = File::open(&path_a).expect("open alpha 1");
        let fa2 = File::open(&path_a).expect("open alpha 2");
        let fb = File::open(&path_b).expect("open beta");

        let id_a1 = platform::file_identity_of(&fa1).expect("128-bit FileIdInfo for alpha 1");
        let id_a2 = platform::file_identity_of(&fa2).expect("128-bit FileIdInfo for alpha 2");
        let id_b = platform::file_identity_of(&fb).expect("128-bit FileIdInfo for beta");

        assert_eq!(
            id_a1, id_a2,
            "two handles to the same file must have equal 128-bit identity"
        );
        assert_ne!(
            id_a1, id_b,
            "distinct files must have distinct 128-bit identities"
        );
        let FileIdentity::Windows {
            volume_serial,
            file_id_128,
        } = id_a1;
        assert_ne!(volume_serial, 0, "volume serial must be non-zero");
        assert_ne!(file_id_128, [0u8; 16], "128-bit file id must be non-zero");
    }

    #[cfg(unix)]
    #[test]
    fn unix_fifo_sidecar_and_main_db_never_block() {
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        type ModeT = u16;
        #[cfg(not(any(target_os = "macos", target_os = "freebsd")))]
        type ModeT = u32;
        extern "C" {
            fn mkfifo(path: *const c_char, mode: ModeT) -> c_int;
        }
        let create_fifo = |path: &Path| {
            use std::os::unix::ffi::OsStrExt;
            let c = CString::new(path.as_os_str().as_bytes()).expect("fifo cstring");
            let rc = unsafe { mkfifo(c.as_ptr(), 0o600) };
            assert_eq!(
                rc,
                0,
                "mkfifo({}) failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        };
        let run_with_timeout = |f: Box<
            dyn FnOnce() -> Result<HashMap<String, Vec<ActiveRejectedClaim>>, TcfError> + Send,
        >| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                sqlite_ro_vfs::reset_thread_test_counters();
                let res = f();
                let (shm_calls, rejects) = sqlite_ro_vfs::read_thread_test_counters();
                let _ = tx.send((res, shm_calls, rejects));
            });
            rx.recv_timeout(Duration::from_secs(2))
                .expect("load_rejected_index must NOT hang on writer-less FIFO (2s timeout)")
        };

        assert!(
            sqlite_ro_vfs::is_unix_open_hook_installed(),
            "unit-test init constructor must install Unix open hook before test threads start"
        );

        // (a) Writer-less `learning.db-shm` FIFO beside a valid WAL DB with an
        //     existing NON-EMPTY `learning.db-wal` so SQLite succeeds opening
        //     `-wal` and genuinely enters `nc_shm_map` -> `unixOpenSharedMemory`
        //     -> `tcf_unix_open_hook` on the `-shm` FIFO!
        let tmp_a = tempfile::tempdir().expect("tmp_a");
        let src_a = tmp_a.path().join("src_wal");
        LearningStore::init(&src_a).expect("init src_wal");
        let src_db_a = src_a.join(DB_FILE);
        let src_wal_a = path_with_suffix(&src_db_a, "-wal");
        let fifo_dir_a = tmp_a.path().join("fifo_shm");
        fs::create_dir_all(&fifo_dir_a).expect("mkdir fifo_shm");
        {
            let writer = Connection::open(&src_db_a).expect("open wal writer");
            writer
                .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                .expect("disable autocheckpoint");
            writer
                .execute(
                    "INSERT INTO candidates (candidate_id, revision, status, record_json, \
                     payload_sha256, created_at, updated_at) \
                     VALUES ('cand_fifo_shm', 1, 'candidate', '{}', ?1, \
                             '2026-12-05T00:00:00Z', '2026-12-05T00:00:00Z')",
                    rusqlite::params!["c".repeat(64)],
                )
                .expect("commit wal frame");
            let wal_len = fs::metadata(&src_wal_a).expect("src -wal meta").len();
            assert!(
                wal_len > 0,
                "source -wal must be non-empty before snapshotting to fifo_shm"
            );
            fs::copy(&src_db_a, fifo_dir_a.join(DB_FILE)).expect("copy db");
            fs::copy(
                &src_wal_a,
                path_with_suffix(&fifo_dir_a.join(DB_FILE), "-wal"),
            )
            .expect("copy non-empty -wal");
        }
        let fifo_wal_a = path_with_suffix(&fifo_dir_a.join(DB_FILE), "-wal");
        assert!(
            fs::metadata(&fifo_wal_a).expect("fifo -wal meta").len() > 0,
            "fifo_shm/learning.db-wal must be non-empty"
        );
        let shm_a = path_with_suffix(&fifo_dir_a.join(DB_FILE), "-shm");
        assert!(!shm_a.exists());
        create_fifo(&shm_a);

        let fifo_dir_a_clone = fifo_dir_a.clone();
        let (res_a, shm_calls_a, rejects_a) =
            run_with_timeout(Box::new(move || load_rejected_index(&fifo_dir_a_clone)));
        let err_a = res_a.expect_err("writer-less -shm FIFO must fail closed without hanging");
        assert_eq!(err_a.code, ERR_LEARNING_DB_ERROR);
        assert!(
            shm_calls_a > 0,
            "SHM FIFO fixture must genuinely reach nc_shm_map on the worker thread"
        );
        assert!(
            rejects_a > 0,
            "SHM FIFO fixture must genuinely trigger non-blocking non-file rejection in tcf_unix_open_hook"
        );

        // (b) Main `learning.db` swapped for a writer-less FIFO at `BeforeStep1`:
        let tmp_b = tempfile::tempdir().expect("tmp_b");
        let root_b = tmp_b.path().join("fifo_main");
        LearningStore::init(&root_b).expect("init fifo_main");
        let db_b = root_b.join(DB_FILE);
        {
            let c = Connection::open(&db_b).expect("cp b");
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("truncate b");
        }
        let evicted_b = tmp_b.path().join("evicted.db");
        let root_b_clone = root_b.clone();
        let (res_b, _shm_calls_b, rejects_b) = run_with_timeout(Box::new(move || {
            load_rejected_index_with_hook(&root_b_clone, |attempt, pt| {
                if attempt == 0 && pt == LoadRaceHookPoint::BeforeStep1 {
                    fs::rename(&db_b, &evicted_b).expect("evict real db");
                    create_fifo(&db_b);
                }
            })
        }));
        let err_b = res_b
            .expect_err("main DB swapped for writer-less FIFO must fail closed without hanging");
        assert_eq!(err_b.code, ERR_LEARNING_DB_ERROR);
        assert!(
            rejects_b > 0,
            "main DB FIFO fixture must genuinely trigger non-blocking non-file rejection in tcf_unix_open_hook"
        );
    }

    #[test]
    fn reserved_names_and_tcf_ids() {
        assert!(is_valid_tcf_id("cand_abc123"));
        assert!(is_valid_tcf_id("opencode-ses_abc123"));
        assert!(!is_valid_tcf_id("opencode:ses_abc"));
        assert!(!is_valid_tcf_id("a..b"));
        assert!(!is_valid_tcf_id("abc."));
        assert!(!is_valid_tcf_id("CON"));
        assert!(!is_valid_tcf_id("nul.md"));
        assert!(!is_valid_tcf_id("com1"));
    }
}

#[cfg(test)]
mod differential_tests {
    use super::*;
    use regex::Regex;
    use std::collections::HashSet;

    /// The pre-refactor anchored-regex date extraction, verbatim.
    fn reference_date_candidates(s: &str) -> Vec<(usize, usize, TcfTokenKey)> {
        let ymd = Regex::new(r"^([0-9]{4})[-/.]([0-9]{1,2})[-/.]([0-9]{1,2})").expect("ymd");
        let cjk = Regex::new(r"^([0-9]{4})年([0-9]{1,2})月([0-9]{1,2})日").expect("cjk");
        let md = Regex::new(r"^([0-9]{1,2})月([0-9]{1,2})日").expect("md");
        let bytes = s.as_bytes();
        let mut out = Vec::new();
        for i in 0..bytes.len() {
            if !bytes[i].is_ascii_digit() || (i > 0 && bytes[i - 1].is_ascii_digit()) {
                continue;
            }
            let tail = &s[i..];
            for regex in [&ymd, &cjk] {
                if let Some(caps) = regex.captures(tail) {
                    let m = caps.get(0).expect("group 0");
                    let end = i + m.end();
                    if matches!(next_char(s, end), Some(c) if c.is_ascii_digit()) {
                        continue;
                    }
                    if let (Ok(year), Ok(month), Ok(day)) = (
                        caps[1].parse::<u32>(),
                        caps[2].parse::<u32>(),
                        caps[3].parse::<u32>(),
                    ) {
                        if NaiveDate::from_ymd_opt(year as i32, month, day).is_some() {
                            out.push((
                                i,
                                end,
                                TcfTokenKey::Date {
                                    year: Some(year),
                                    month: month as u8,
                                    day: day as u8,
                                },
                            ));
                        }
                    }
                }
            }
            if let Some(caps) = md.captures(tail) {
                let m = caps.get(0).expect("group 0");
                let end = i + m.end();
                if !matches!(next_char(s, end), Some(c) if c.is_ascii_digit()) {
                    if let (Ok(month), Ok(day)) = (caps[1].parse::<u32>(), caps[2].parse::<u32>()) {
                        if NaiveDate::from_ymd_opt(2024, month, day).is_some() {
                            out.push((
                                i,
                                end,
                                TcfTokenKey::Date {
                                    year: None,
                                    month: month as u8,
                                    day: day as u8,
                                },
                            ));
                        }
                    }
                }
            }
        }
        out
    }

    fn fast_date_candidates(s: &str) -> Vec<(usize, usize, TcfTokenKey)> {
        let bytes = s.as_bytes();
        let mut out = Vec::new();
        for i in 0..bytes.len() {
            if !bytes[i].is_ascii_digit() || (i > 0 && bytes[i - 1].is_ascii_digit()) {
                continue;
            }
            for candidate in date_candidates_at(bytes, i) {
                out.push((candidate.start, candidate.end, candidate.key));
            }
        }
        out
    }

    #[test]
    fn byte_date_parser_matches_the_anchored_regex_reference() {
        let samples = [
            "2026-11-07",
            "2026-1-2",
            "2026/12/4",
            "2026.2.28",
            "2026-12-2026-1-2",
            "2026-13-01",
            "2026-02-30",
            "12026-12-04",
            "2026-123-4",
            "2026-11-07T10:00",
            "2026年11月7日",
            "2026年1月2日3",
            "2026年13月1日",
            "9月22日",
            "09-22",
            "2024年2月29日",
            "2023年2月29日",
            "12月31日99",
            "v0.3 2026-11-07",
            "x2026-11-07y",
            "１２０２６－１２－０４",
        ];
        for sample in samples {
            assert_eq!(
                fast_date_candidates(sample),
                reference_date_candidates(sample),
                "{sample}"
            );
        }
    }

    fn expected_grounded(reference: &HashSet<TcfTokenKey>, key: &TcfTokenKey) -> bool {
        match key {
            TcfTokenKey::Count { number, .. } => {
                reference.contains(key)
                    || reference.contains(&TcfTokenKey::BareNumber {
                        negative: false,
                        number: number.clone(),
                    })
            }
            other => reference.contains(other),
        }
    }

    #[test]
    fn token_line_index_matches_per_slice_extraction() {
        let samples = [
            "2026-11-07 ASCII v1.2 16 MiB 7ms\nsecond line foo_bar 42\n",
            "中文 2026年11月7日 版本 v0.2.5 延迟 7 毫秒\n第二行 2026-12-04",
            "line1 2026-12-04\r\nline2 v1.2.3 42 ms\r\nline3 foo_bar",
            "a1\n\nb2\n",
            "no tokens here\njust prose\n",
        ];
        for text in samples {
            let lines = split_source_lines(text);
            assert_eq!(lines.len(), line_count(text), "{text:?}");
            let tokens = TokenLines::build(text);
            let whole_reference: HashSet<TcfTokenKey> = extract_tcf_token_keys(text)
                .into_iter()
                .map(|(key, _)| key)
                .collect();
            let all_keys: HashSet<TcfTokenKey> = tokens
                .lines
                .keys()
                .cloned()
                .chain(whole_reference.iter().cloned())
                .collect();
            // Whole-file grounding is the set-membership form.
            for key in &all_keys {
                assert_eq!(
                    tokens.grounded(key),
                    expected_grounded(&whole_reference, key),
                    "whole file {text:?} key {key:?}"
                );
            }
            // Every `#Lstart-Lend` slice must agree with extracting the joined
            // slice text directly.
            for start in 1..=line_count(text) {
                for end in start..=line_count(text) {
                    let sliced = lines[start - 1..end].join("\n");
                    let reference: HashSet<TcfTokenKey> = extract_tcf_token_keys(&sliced)
                        .into_iter()
                        .map(|(key, _)| key)
                        .collect();
                    for key in &all_keys {
                        assert_eq!(
                            tokens.grounded_in_range(key, start as u32, end as u32),
                            expected_grounded(&reference, key),
                            "{text:?} range {start}-{end} key {key:?}"
                        );
                    }
                    // And every key of the slice is visible to the index.
                    for key in &reference {
                        assert!(
                            tokens.grounded_in_range(key, start as u32, end as u32),
                            "{text:?} range {start}-{end} misses {key:?}"
                        );
                    }
                }
            }
        }
    }
}
