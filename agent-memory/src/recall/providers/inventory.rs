//! A published index may prune missing carriers only after a complete walk.
//! A deliberately excluded link is different from a temporarily unavailable
//! transcript. Do not open cloud placeholders to discover their contents.
use crate::recall::port::reader::is_link_or_reparse;
use std::{
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
fn needs_recall(attributes: u32) -> bool {
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x40000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x400000;
    attributes & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

pub(super) fn local(meta: &Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if needs_recall(meta.file_attributes()) {
            return Err(io::Error::other(
                "offline transcript entry; make the source available locally and retry",
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = meta;
    Ok(())
}

/// Check parents first. Enumerating even one child of an offline directory
/// can trigger the cloud provider's recall.
pub(super) fn root_available(root: &Path) -> io::Result<()> {
    let mut path = PathBuf::new();
    for component in root.components() {
        path.push(component);
        if matches!(
            component,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        ) {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        local(&meta)?;
        if is_link_or_reparse(&meta) {
            return Err(io::Error::other("linked transcript root"));
        }
    }
    Ok(())
}

/// Only the two optional layout nodes may legitimately be missing.
pub(super) fn optional_directory(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    local(&meta)?;
    Ok(meta.is_dir() && !is_link_or_reparse(&meta))
}

fn entries(parent: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        local(&meta)?;
        if !is_link_or_reparse(&meta) && (meta.is_dir() || meta.is_file()) {
            found.push((entry.path(), meta.is_dir()));
        }
    }
    Ok(found)
}

fn name(path: &Path) -> io::Result<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid transcript entry name"))
}

/// Both layouts support project transcripts and one optional worker directory
/// under each session. Preserve provider-specific worker admission and handle
/// validation. No partially enumerated inventory can reach the stale-row diff.
pub(super) fn projects(
    base: &Path,
    transcript: fn(&str) -> bool,
    worker_dir: &str,
    worker: fn(&str) -> bool,
) -> io::Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    for (project, dir) in entries(base)? {
        if !dir {
            continue;
        }
        let project_name = name(&project)?;
        for (path, dir) in entries(&project)? {
            let leaf = name(&path)?;
            if !dir {
                if transcript(leaf) {
                    files.push((format!("{project_name}/{leaf}"), path));
                }
                continue;
            }
            let workers = path.join(worker_dir);
            if !optional_directory(&workers)? {
                continue;
            }
            for (sub, is_dir) in entries(&workers)? {
                let filename = name(&sub)?;
                if !is_dir && worker(filename) {
                    files.push((
                        format!("{project_name}/{leaf}/{worker_dir}/{filename}"),
                        sub,
                    ));
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn cloud_recall_precedes_link_exclusion() {
        for bit in [0x1000, 0x40000, 0x400000] {
            assert!(super::needs_recall(bit));
            assert!(super::needs_recall(bit | 0x400));
        }
        assert!(!super::needs_recall(0x400));
        assert!(!super::needs_recall(0x20));
    }
}
