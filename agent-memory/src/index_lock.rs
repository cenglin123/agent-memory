//! Process-held exclusive lock for the live index cache.
//!
//! Kept outside `recall/` because the recall boundary forbids arbitrary file
//! writes; this is the one intentional writer guard used by `index`.

use std::io::Write;
use std::path::{Path, PathBuf};

/// A process-held exclusive lock for one cache root. `create_new` means a
/// second writer cannot acquire it; the file is removed only by `Drop` of the
/// holder, never by age (a long rebuild must not lose its lock). A lock left by
/// a killed process is removed by the operator after confirming no writer runs.
pub struct IndexLock {
    path: Option<PathBuf>,
}

pub fn acquire_index_lock(cache_root: &Path) -> Result<IndexLock, String> {
    let path = cache_root.join("index.lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            let _ = writeln!(file, "{}", std::process::id());
            Ok(IndexLock { path: Some(path) })
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err("INDEX_WRITER_BUSY".to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}
