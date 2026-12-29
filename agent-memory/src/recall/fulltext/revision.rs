//! Physical revisions for async work, separate from the search generation.
//! Only metadata and the provider's explicit selection enter this key. In
//! particular a successful SQL query on the OLD index is not a freshness test.
use super::{sha256_hex, Path, PathBuf, RecallConfig, SourceConfig, SourceKind};
use crate::recall::providers::{claude_code, codex, dsh, workbuddy};
use std::fmt::Write;

fn carriers(source: &SourceConfig) -> Option<Vec<(String, PathBuf)>> {
    let root = Path::new(&source.root);
    match source.kind {
        SourceKind::Opencode | SourceKind::Hermes => {
            let db = if source.kind == SourceKind::Opencode {
                super::super::freshness::opencode_db_path(source)
            } else {
                PathBuf::from(source.db.as_ref()?)
            };
            let mut files = vec![("database".into(), db.clone())];
            for suffix in ["-wal", "-journal"] {
                let sidecar = super::sqlite_sidecar_path(&db, suffix);
                if sidecar.try_exists().ok()? {
                    files.push((suffix.into(), sidecar));
                }
            }
            Some(files)
        }
        SourceKind::Codex => super::codex_files(source).ok(),
        SourceKind::ClaudeCode => claude_code::transcript_files(root).ok(),
        SourceKind::Workbuddy => workbuddy::transcript_files(root).ok(),
        SourceKind::Dsh => Some(
            dsh::inventory(root)
                .ok()?
                .sessions
                .into_iter()
                .map(|s| (s.rel_path, s.path))
                .collect(),
        ),
        SourceKind::Memfiles => Some(crate::recall::memfiles::expand(source).ok()?.files),
        SourceKind::HostInstr => Some(crate::recall::host_instr::resolve(source).ok()?.files),
        SourceKind::Docs => crate::recall::docs::files(source).ok(),
        SourceKind::Device => {
            let mut files = Vec::new();
            for item in std::fs::read_dir(root).ok()? {
                let entry = item.ok()?;
                let name = entry.file_name().into_string().ok()?;
                if super::admitted_note_date(&name).is_some() && entry.file_type().ok()?.is_file() {
                    files.push((name, entry.path()));
                }
            }
            Some(files)
        }
        SourceKind::Kb | SourceKind::Archive => None,
    }
}

pub(super) fn physical(config: &RecallConfig, source: &SourceConfig) -> Option<String> {
    let mut files = carriers(source)?;
    files.sort_unstable();
    let mut data = format!("physical:1|{source:?}");
    for (rel, path) in files {
        let stamp = super::super::stamp::platform_file_stamp_full(&path)?;
        write!(&mut data, "|{rel:?}|{path:?}|{stamp:?}").ok()?;
    }
    if source.kind == SourceKind::Codex {
        let mut labels = codex::load_titles(Path::new(&source.root), source)
            .into_iter()
            .collect::<Vec<_>>();
        labels.sort_unstable();
        write!(&mut data, "|{labels:?}").ok()?;
    }
    if matches!(
        source.kind,
        SourceKind::Codex
            | SourceKind::Dsh
            | SourceKind::Opencode
            | SourceKind::Workbuddy
            | SourceKind::ClaudeCode
    ) && super::super::fallback::configured_archive_root(config).is_some()
    {
        let context = super::super::fallback::FallbackContext::prepare(config).ok()?;
        write!(&mut data, "|{:?}", context.identity()).ok()?;
    }
    Some(sha256_hex(data.as_bytes()))
}
