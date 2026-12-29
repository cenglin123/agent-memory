//! Atomic writer for deletable local caches.
//!
//! `src/recall` reads sources and immutable archive objects; a tripwire test
//! (`tests/recall_boundary.rs`) keeps every filesystem write API out of that
//! layer. The live-source caches are the one deliberate exception, and they go
//! through this module instead: the only caller is the conversation vector
//! builder, which passes the configured `cache_root` plus path components that
//! are validated here (no absolute components, no `..`, no empty names).
//!
//! The helper never accepts a full path, so a caller cannot aim it at a source
//! tree or an Archive generation by accident.

use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum CacheWriteError {
    /// A component is empty, absolute or a parent-directory hop.
    UnsafeComponent(String),
    Io(String),
}

impl std::fmt::Display for CacheWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheWriteError::UnsafeComponent(component) => {
                write!(formatter, "unsafe cache path component: {component}")
            }
            CacheWriteError::Io(message) => write!(formatter, "cache write failed: {message}"),
        }
    }
}

fn component_is_safe(component: &str) -> bool {
    !component.is_empty()
        && component != "."
        && component != ".."
        && !component.contains('/')
        && !component.contains('\\')
        && !component.contains(':')
}

/// Verify every intermediate directory from `root` down through the
/// *directory* components (all of `components` except the final file name)
/// is a real directory, never a symlink/reparse point — including `root`
/// itself (`FIN-F03`). An aliased component would rename the write onto a
/// host file. A missing directory is accepted: `create_dir_all` creates it
/// through the same checked component list, never through a link.
fn verify_components_are_real_dirs(
    root: &Path,
    components: &[&str],
) -> Result<(), CacheWriteError> {
    // Ancestors above `cache_root` are checked too: a link there aliases the
    // whole tree outside the component list below (`FIN-F03`; the same rule the
    // index lock applies to its roots).
    if let Err(alias) = crate::index_lock::verify_no_link_components(root) {
        return Err(CacheWriteError::UnsafeComponent(alias));
    }
    for component in components.iter().take(components.len().saturating_sub(1)) {
        if !component_is_safe(component) {
            return Err(CacheWriteError::UnsafeComponent((*component).to_string()));
        }
    }
    let mut path = root.to_path_buf();
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_dir() {
                return Err(CacheWriteError::Io(format!(
                    "cache root is not a real directory: {}",
                    path.display()
                )));
            }
        }
        // Not created yet: `create_dir_all` below builds the tree.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(CacheWriteError::Io(format!("{}: {error}", path.display()))),
    }
    for component in components.iter().take(components.len().saturating_sub(1)) {
        path.push(component);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(CacheWriteError::Io(format!(
                        "cache path component is not a real directory: {}",
                        path.display()
                    )));
                }
            }
            // Not created yet: `create_dir_all` below builds it from the
            // same checked components.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CacheWriteError::Io(format!("{}: {error}", path.display())));
            }
        }
    }
    Ok(())
}

/// Outcome of verifying a cache directory or file stays inside `cache_root`
/// without traversing symlinks/reparse points (`FIN-F03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheContainmentError {
    NotFound,
    OwnershipViolation(&'static str),
    Unreadable(&'static str),
}

/// Strict containment test on canonical paths: `path` must resolve **under**
/// `root` (at least one extra component), so `/cache-x` is not inside
/// `/cache` and the root itself is not inside either.
pub fn contained_path_is_inside(path: &Path, root: &Path) -> bool {
    path.starts_with(root) && path.components().count() > root.components().count()
}

/// Walk `cache_root/<components…>` rejecting a symlink or reparse point on ANY
/// component from `cache_root` down, including the root itself (`FIN-F03`). A
/// missing directory is accepted (the writer creates it); when every component
/// exists, the leaf must also canonicalize inside the canonical root.
pub fn verify_contained_dir(
    cache_root: &Path,
    components: &[&str],
) -> Result<(), CacheContainmentError> {
    // Ancestors above `cache_root` are checked too: a link there aliases the
    // whole tree, so the canonical comparison below could bless a path that
    // only resolves inside the root through that link (`FIN-F03`).
    if crate::index_lock::verify_no_link_components(cache_root).is_err() {
        return Err(CacheContainmentError::OwnershipViolation(
            "cache_root_alias_refused",
        ));
    }
    let mut exists = true;
    let mut path = cache_root.to_path_buf();
    for component in std::iter::once("").chain(components.iter().copied()) {
        if !component.is_empty() {
            if !component_is_safe(component) {
                return Err(CacheContainmentError::OwnershipViolation(
                    "index_dir_symlink_refused",
                ));
            }
            path.push(component);
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(CacheContainmentError::OwnershipViolation(
                        "index_dir_symlink_refused",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                exists = false;
            }
            Err(_) => return Err(CacheContainmentError::Unreadable("index_dir_unreadable")),
        }
    }
    if exists {
        let canonical_root = std::fs::canonicalize(cache_root)
            .map_err(|_| CacheContainmentError::Unreadable("index_dir_unreadable"))?;
        let canonical_leaf = std::fs::canonicalize(&path)
            .map_err(|_| CacheContainmentError::Unreadable("index_dir_unreadable"))?;
        if !contained_path_is_inside(&canonical_leaf, &canonical_root) {
            return Err(CacheContainmentError::OwnershipViolation(
                "index_dir_escapes_root",
            ));
        }
    }
    Ok(())
}

/// Verify `path` is a real (never a link/reparse point) regular file resolving
/// strictly inside the canonical `cache_root` (`FIN-F03`).
pub fn verify_contained_file(path: &Path, cache_root: &Path) -> Result<(), CacheContainmentError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_file() {
                return Err(CacheContainmentError::OwnershipViolation(
                    "index_symlink_refused",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CacheContainmentError::NotFound)
        }
        Err(_) => return Err(CacheContainmentError::Unreadable("index_unreadable")),
    }
    let canonical_file = std::fs::canonicalize(path)
        .map_err(|_| CacheContainmentError::Unreadable("index_unreadable"))?;
    let canonical_root = std::fs::canonicalize(cache_root)
        .map_err(|_| CacheContainmentError::Unreadable("index_dir_unreadable"))?;
    if !contained_path_is_inside(&canonical_file, &canonical_root) {
        return Err(CacheContainmentError::OwnershipViolation(
            "index_outside_cache_root",
        ));
    }
    Ok(())
}

/// Verify the ACTUAL OS handle opened by SQLite on `conn` belongs to a
/// non-reparse regular file strictly inside `cache_root` BEFORE enabling
/// `PRAGMA mmap_size` (`FIN-F03` / `V-12` / `INV-R2`).
pub fn verify_sqlite_connection_contained(
    conn: &rusqlite::Connection,
    cache_root: &Path,
    expected_path: &Path,
) -> Result<(), CacheContainmentError> {
    verify_contained_file(expected_path, cache_root)?;
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        let mut raw_handle: *mut c_void = std::ptr::null_mut();
        let rc = unsafe {
            rusqlite::ffi::sqlite3_file_control(
                conn.handle(),
                c"main".as_ptr(),
                rusqlite::ffi::SQLITE_FCNTL_WIN32_GET_HANDLE,
                (&mut raw_handle as *mut *mut c_void).cast::<c_void>(),
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK || raw_handle.is_null() {
            return Err(CacheContainmentError::Unreadable("index_unreadable"));
        }
        let handle_final = final_handle_path(raw_handle)?;
        let canonical_root = std::fs::canonicalize(cache_root)
            .map_err(|_| CacheContainmentError::Unreadable("index_dir_unreadable"))?;
        if !contained_path_is_inside(&handle_final, &canonical_root) {
            return Err(CacheContainmentError::OwnershipViolation(
                "index_outside_cache_root",
            ));
        }
    }
    let _ = conn;
    Ok(())
}

#[cfg(windows)]
fn final_handle_path(raw_handle: *mut std::ffi::c_void) -> Result<PathBuf, CacheContainmentError> {
    use std::os::windows::ffi::OsStringExt;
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
    // SAFETY: both callers keep the handle alive; the second call writes at
    // most the supplied capacity and the first only queries the required size.
    let needed = unsafe { GetFinalPathNameByHandleW(raw_handle, std::ptr::null_mut(), 0, 0) };
    if needed == 0 {
        return Err(CacheContainmentError::OwnershipViolation(
            "index_outside_cache_root",
        ));
    }
    let mut buf = vec![0u16; needed as usize + 1];
    let written =
        unsafe { GetFinalPathNameByHandleW(raw_handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
    if written == 0 || written as usize >= buf.len() {
        return Err(CacheContainmentError::OwnershipViolation(
            "index_outside_cache_root",
        ));
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buf[..written as usize],
    )))
}

/// `<root>/<components…>`, validated to stay inside `root`.
pub fn join_checked(root: &Path, components: &[&str]) -> Result<PathBuf, CacheWriteError> {
    let mut path = root.to_path_buf();
    for component in components {
        if !component_is_safe(component) {
            return Err(CacheWriteError::UnsafeComponent((*component).to_string()));
        }
        path.push(component);
    }
    Ok(path)
}

/// A private cache checkpoint edited in place under index.lock. Never create
/// or truncate before verifying the actual handle. New files are initially
/// published via write_atomic. The caller supplies fixed cache components.
pub(crate) fn open_checked_journal(
    root: &Path,
    components: &[&str],
) -> Result<Option<std::fs::File>, CacheWriteError> {
    let path = join_checked(root, components)?;
    verify_components_are_real_dirs(root, components)?;
    match verify_contained_file(&path, root) {
        Err(CacheContainmentError::NotFound) => return Ok(None),
        Err(_) => return Err(CacheWriteError::UnsafeComponent("journal_file".into())),
        Ok(()) => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open the reparse point itself and deny other writers and renames.
        options.custom_flags(0x0020_0000).share_mode(1);
    }
    let file = options
        .open(&path)
        .map_err(|e| CacheWriteError::Io(e.to_string()))?;
    let refused = || CacheWriteError::UnsafeComponent("journal_alias".into());
    verify_components_are_real_dirs(root, components)?;
    verify_contained_file(&path, root).map_err(|_| refused())?;
    let meta = file.metadata().map_err(|_| refused())?;
    if !meta.is_file()
        || crate::recall::port::reader::is_link_or_reparse(&meta)
        || !crate::session_export::is_single_link_file(&file)
    {
        return Err(refused());
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let actual = final_handle_path(file.as_raw_handle()).map_err(|_| refused())?;
        let expected = join_checked(&root.canonicalize().map_err(|_| refused())?, components)?;
        if !actual
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy())
        {
            return Err(refused());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let named = path.symlink_metadata().map_err(|_| refused())?;
        if named.dev() != meta.dev() || named.ino() != meta.ino() {
            return Err(refused());
        }
    }
    Ok(Some(file))
}

/// Windows transient rename errors: the destination is briefly held open by
/// another process (`ERROR_ACCESS_DENIED`, `ERROR_SHARING_VIOLATION`,
/// `ERROR_LOCK_VIOLATION`).
fn is_transient_share_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5) | Some(32) | Some(33))
}

/// Bounded retry budget for a rename whose destination is briefly locked
/// (5 tries × 10 ms < 150 ms).
const RENAME_RETRIES: usize = 5;
const RENAME_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(10);

/// Rename with a bounded retry for the Windows transient sharing errors: an
/// indexer or antivirus that holds the destination for a few milliseconds must
/// not fail a cache write.
fn rename_with_retry(temporary: &Path, path: &Path) -> std::io::Result<()> {
    let mut last = None;
    for _ in 0..RENAME_RETRIES {
        match std::fs::rename(temporary, path) {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_share_error(&error) => {
                last = Some(error);
                std::thread::sleep(RENAME_RETRY_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(std::io::Error::last_os_error))
}

/// Write `data` to `<root>/<components…>` through a sibling temp file and a
/// same-volume rename. Returns the destination path.
pub fn write_atomic(
    root: &Path,
    components: &[&str],
    data: &[u8],
) -> Result<PathBuf, CacheWriteError> {
    let path = join_checked(root, components)?;
    verify_components_are_real_dirs(root, components)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| CacheWriteError::Io(format!("{}: {error}", parent.display())))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CacheWriteError::UnsafeComponent(path.display().to_string()))?
        .to_string();
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary =
        path.with_file_name(format!("{file_name}.{}.{counter}.tmp", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(data)?;
        // The rename publishes the bytes: a crash right after it must not
        // expose an empty or short cache file as the current one.
        file.sync_all()
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary);
        return Err(CacheWriteError::Io(format!(
            "{}: {error}",
            temporary.display()
        )));
    }
    rename_with_retry(&temporary, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        CacheWriteError::Io(format!("{}: {error}", path.display()))
    })?;
    Ok(path)
}

/// Append `data` to `<root>/<components…>`, creating the file and its parents
/// when missing. Like [`write_atomic`], the caller passes validated components,
/// never a full path, so it cannot aim the append at a source tree.
pub fn append(root: &Path, components: &[&str], data: &[u8]) -> Result<PathBuf, CacheWriteError> {
    let path = join_checked(root, components)?;
    verify_components_are_real_dirs(root, components)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| CacheWriteError::Io(format!("{}: {error}", parent.display())))?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| CacheWriteError::Io(format!("{}: {error}", path.display())))?;
    file.write_all(data)
        .map_err(|error| CacheWriteError::Io(format!("{}: {error}", path.display())))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_cannot_escape_the_root() {
        let root = Path::new("C:/cache");
        assert!(join_checked(root, &["live", "oc", "vectors.bin"]).is_ok());
        for bad in ["..", ".", "", "a/b", "a\\b", "C:"] {
            assert!(
                join_checked(root, &["live", bad]).is_err(),
                "accepted {bad:?}"
            );
        }
    }

    #[test]
    fn write_is_atomic_and_replaces_the_previous_bytes() {
        let root = std::env::temp_dir().join(format!("am-cache-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = write_atomic(&root, &["live", "oc", "vectors.bin"], b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        write_atomic(&root, &["live", "oc", "vectors.bin"], b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let leftovers: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
