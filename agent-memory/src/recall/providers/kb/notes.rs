//! Notes admitted for live KB search and reference readback.
use super::{managed, normalize_rel_path, HitRef, KbInterpreter, SourceConfig, MAX_KB_NOTE_BYTES};
use crate::recall::{contract::codes, hash::sha256_hex};
use std::{io::Read, path::Path};

fn public_note(rel_path: &str) -> bool {
    if !rel_path.to_ascii_lowercase().ends_with(".md") {
        return false;
    }
    rel_path.split('/').all(|part| {
        let bytes = part.as_bytes();
        let private_category = bytes.starts_with(b"00")
            && bytes.get(2).is_some_and(u8::is_ascii_digit)
            && !bytes.get(3).is_some_and(u8::is_ascii_digit);
        !private_category
            && !part.starts_with('.')
            && !part.ends_with([' ', '.'])
            && !part.chars().any(char::is_control)
    })
}

#[cfg(windows)]
fn local_note_attributes(attributes: u32) -> bool {
    const HIDDEN: u32 = 0x2;
    const REPARSE_POINT: u32 = 0x400;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x40000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x400000;
    attributes & (HIDDEN | REPARSE_POINT | OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) == 0
}

fn local_entry(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        local_note_attributes(meta.file_attributes())
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn admitted_path(root: &Path, raw: &str) -> Option<String> {
    let rel = normalize_rel_path(raw)?;
    if !public_note(&rel) || !local_entry(root) {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        path.push(part);
        if !local_entry(&path) {
            return None;
        }
    }
    let canonical = crate::path_spelling::existing_object(&path).ok()?;
    let canonical_root = crate::path_spelling::existing_object(root).ok()?;
    let resolved = canonical
        .strip_prefix(canonical_root)
        .ok()?
        .to_str()?
        .replace('\\', "/");
    // Reapply to the long name as Windows accepts short-name aliases.
    public_note(&resolved).then_some(rel)
}

pub(super) fn note_bytes(root: &Path, raw: &str) -> Option<Vec<u8>> {
    let rel = admitted_path(root, raw)?;
    let (file, len) = crate::recall::read::open_regular_text(root, &rel)?;
    if len > MAX_KB_NOTE_BYTES || !single_note_handle(root, &file) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_KB_NOTE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_KB_NOTE_BYTES).then_some(bytes)
}

/// A second hard-link name could place the same carrier inside a restricted
/// directory. Establish identity on the opened handle before reading its bytes.
pub(super) fn singly_linked_file(file: &std::fs::File) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        #[derive(Default)]
        struct FileStandardInfo {
            allocation_size: i64,
            end_of_file: i64,
            number_of_links: u32,
            delete_pending: u8,
            directory: u8,
        }
        #[link(name = "kernel32")]
        #[allow(clashing_extern_declarations)]
        extern "system" {
            fn GetFileInformationByHandleEx(
                handle: *mut std::ffi::c_void,
                class: i32,
                buffer: *mut std::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        let mut info = FileStandardInfo::default();
        // FILE_INFO_BY_HANDLE_CLASS::FileStandardInfo is 1.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                1,
                (&mut info as *mut FileStandardInfo).cast(),
                std::mem::size_of::<FileStandardInfo>() as u32,
            )
        };
        ok != 0 && info.number_of_links == 1 && info.directory == 0
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata().is_ok_and(|m| m.nlink() == 1 && m.is_file())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        false
    }
}

pub(crate) fn single_note_handle(root: &Path, file: &std::fs::File) -> bool {
    if !singly_linked_file(file) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if !file
            .metadata()
            .is_ok_and(|m| local_note_attributes(m.file_attributes()))
        {
            return false;
        }
        let Ok(path) = crate::recall::port::reader::final_path_of_open_file(file) else {
            return false;
        };
        let Ok(canonical_root) = crate::path_spelling::existing_object(root) else {
            return false;
        };
        path.strip_prefix(canonical_root)
            .ok()
            .and_then(Path::to_str)
            .is_some_and(|s| public_note(&s.replace('\\', "/")))
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        true
    }
}

/// A managed reader rechecks the live binding and scope even for an old ref.
/// Return the authorized bytes so that context cannot be widened into a
/// different file version between authorization and range assembly.
pub(crate) fn authorized_note(
    source: &SourceConfig,
    configured: &KbInterpreter,
    reference: &HitRef,
    read_root: &Path,
) -> Result<Option<Vec<u8>>, crate::recall::contract::RecallError> {
    use crate::recall::contract::RecallError;
    let denied = |message: &str| RecallError::new(codes::REF_LOCATOR_MISSING, message);
    let raw = &reference.rel_path;
    // Before the reader opens the file for its authorization hash, check
    // metadata without opening the body or hydrating an offline carrier.
    let rel = admitted_path(read_root, raw)
        .ok_or_else(|| denied("KB reference is outside notes scope or unavailable locally"))?;
    let reader_error = |reason: &'static str| {
        let code = if reason == "kb_reference_not_authorized" {
            codes::REF_LOCATOR_MISSING
        } else {
            codes::REF_READ_FAILED
        };
        RecallError::new(code, reason).with_detail(serde_json::json!({"reason":reason}))
    };
    let prepared = managed::prepare(source, configured).map_err(reader_error)?;
    let Some(interpreter) = prepared else {
        return Ok(None);
    };
    let wanted = reference
        .fingerprint
        .file_sha256
        .as_deref()
        .ok_or_else(|| denied("KB reference has no file identity"))?;
    let observed =
        managed::authorize(&interpreter, Path::new(&source.root), &rel).map_err(reader_error)?;
    if wanted != observed {
        return Err(RecallError::new(
            codes::REF_STALE,
            "authorized KB file version changed",
        ));
    }
    let bytes = note_bytes(read_root, &rel)
        .ok_or_else(|| denied("KB note cannot be read within its source"))?;
    if sha256_hex(&bytes) != observed {
        return Err(RecallError::new(
            codes::REF_STALE,
            "KB file changed during readback",
        ));
    }
    Ok(Some(bytes))
}

#[cfg(all(test, windows))]
#[test]
fn projected_local_files_and_offline_placeholders_are_distinct() {
    for attrs in [0x20, 0x10, 0x31, 0x80020] {
        assert!(local_note_attributes(attrs));
    }
    for attrs in [0x22, 0x420, 0x1020, 0x40020, 0x400020, 0x410020] {
        assert!(!local_note_attributes(attrs));
    }
}
