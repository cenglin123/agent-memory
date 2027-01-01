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
    policy(config, source, data)
}

fn policy(config: &RecallConfig, source: &SourceConfig, mut data: String) -> Option<String> {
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

type FileSet =
    std::collections::BTreeMap<String, (PathBuf, super::super::stamp::PlatformFileStamp)>;

/// Snapshot of the selected carriers, separate from the index. A growing
/// rollout may only be accepted if the complete *indexed* prefix is proven.
/// A change in scope, titles, file identity or archives is never an append.
pub(in super::super) struct JsonlCut {
    entries: FileSet,
    ordered: Vec<(String, PathBuf)>,
    titles: std::collections::HashMap<String, String>,
    policy: String,
}

impl JsonlCut {
    pub(super) fn take(config: &RecallConfig, source: &SourceConfig) -> Option<Self> {
        if !matches!(
            source.kind,
            SourceKind::Codex | SourceKind::ClaudeCode | SourceKind::Workbuddy
        ) {
            return None;
        }
        let mut entries = FileSet::new();
        let ordered = carriers(source)?;
        for (rel, path) in ordered.iter().cloned() {
            let stamp = super::super::stamp::platform_file_stamp_full(&path)?;
            if entries.insert(rel, (path, stamp)).is_some() {
                return None;
            }
        }
        Some(Self {
            ordered,
            titles: if source.kind == SourceKind::Codex {
                codex::load_titles(Path::new(&source.root), source)
            } else {
                Default::default()
            },
            entries,
            policy: policy(config, source, format!("jsonl:1|{source:?}"))?,
        })
    }

    pub(super) fn selection(&self) -> Vec<(String, PathBuf)> {
        self.ordered.clone()
    }

    /// None means that publication would have to trust unverified bytes.
    /// Some(true) means that another incremental round has work to do.
    pub(super) fn check(
        &self,
        config: &RecallConfig,
        source: &SourceConfig,
        meta: &super::IndexMeta,
    ) -> Option<bool> {
        let now = Self::take(config, source)?;
        if self.policy != now.policy || self.entries.len() > now.entries.len() {
            return None;
        }
        let mut new_sessions = std::collections::BTreeSet::new();
        for (rel, (path, _)) in now
            .entries
            .iter()
            .filter(|(key, _)| !self.entries.contains_key(*key))
        {
            // A new rollout is not a rewrite of an old one. Do not silently
            // admit alternate copies, a moved file or an old session title.
            if source.kind != SourceKind::Codex || crate::codex_rollout_file::is_compressed(path) {
                return None;
            }
            let id = super::codex_session_marker(path)?.session_id?;
            if id.is_empty()
                || !rel.ends_with(&format!("-{id}.jsonl"))
                || self
                    .entries
                    .keys()
                    .any(|name| name.ends_with(&format!("-{id}.jsonl")))
                || self.titles.contains_key(&id)
                || !new_sessions.insert(id)
            {
                return None;
            }
        }
        if self
            .titles
            .iter()
            .any(|(id, title)| now.titles.get(id) != Some(title))
            || now
                .titles
                .keys()
                .any(|id| !self.titles.contains_key(id) && !new_sessions.contains(id))
        {
            return None;
        }
        let mut changed = !new_sessions.is_empty();
        for (rel, (path, first)) in &self.entries {
            let (current, last) = now.entries.get(rel)?;
            if path != current {
                return None;
            }
            if last == first {
                continue;
            }
            if first.meta.identity != last.meta.identity
                || first.unix_identity != last.unix_identity
                || (first.meta.identity.is_none() && first.unix_identity.is_none())
                || last.meta.size < first.meta.size
                || crate::codex_rollout_file::is_compressed(path)
            {
                return None;
            }
            let saved: super::JsonlFile =
                serde_json::from_value(meta.watermark.get("files")?.get(rel)?.clone()).ok()?;
            if saved.offset > last.meta.size
                || saved.size > last.meta.size
                || saved.full_sha256.is_empty()
                || (!saved.file_identity.is_empty()
                    && Some(&saved.file_identity) != last.meta.identity.as_ref())
            {
                return None;
            }
            let mut file = if source.kind == SourceKind::Workbuddy {
                workbuddy::open_carrier(Path::new(&source.root), rel)
                    .ok()?
                    .0
            } else {
                std::fs::File::open(path).ok()?
            };
            if super::migration::jsonl::opened_digest(&mut file, saved.offset)? != saved.full_sha256
            {
                return None;
            }
            let final_stamp = super::super::stamp::platform_file_stamp_full(path)?;
            if final_stamp.meta.identity != last.meta.identity
                || final_stamp.unix_identity != last.unix_identity
                || final_stamp.meta.size < last.meta.size
            {
                return None;
            }
            crate::cost::counter("index.jsonl_prefix_checked_bytes", saved.offset);
            changed |= final_stamp.meta.size > saved.offset;
        }
        Some(changed)
    }
}

pub(in super::super) struct VectorGuard {
    strict: Option<String>,
    jsonl: Option<JsonlCut>,
    opencode: Option<(String, String, Option<super::HostStamp>)>,
}

impl VectorGuard {
    pub(in super::super) fn take(config: &RecallConfig, source: &SourceConfig) -> Option<Self> {
        let mut rev = Self {
            strict: None,
            jsonl: None,
            opencode: None,
        };
        match source.kind {
            SourceKind::Codex | SourceKind::ClaudeCode | SourceKind::Workbuddy => {
                rev.jsonl = Some(JsonlCut::take(config, source)?)
            }
            SourceKind::Opencode => {
                let capture = super::opencode_snapshot::Capture::new(source).ok()?;
                rev.opencode = Some((
                    capture.id().to_owned(),
                    policy(config, source, format!("oc:1|{source:?}"))?,
                    super::HostStamp::read(&super::super::freshness::opencode_db_path(source)),
                ));
            }
            _ => rev.strict = Some(physical(config, source)?),
        }
        Some(rev)
    }

    pub(in super::super) fn check(
        &self,
        config: &RecallConfig,
        source: &SourceConfig,
        meta: &super::IndexMeta,
        verify_oc: impl FnOnce() -> bool,
    ) -> bool {
        if let Some(cut) = &self.jsonl {
            return cut.check(config, source, meta).is_some();
        }
        if let Some((id, rules, stamp)) = &self.opencode {
            let Ok(capture) = super::opencode_snapshot::Capture::new(source) else {
                return false;
            };
            if capture.id() != id
                || policy(config, source, format!("oc:1|{source:?}")).as_ref() != Some(rules)
            {
                return false;
            }
            let same = stamp.is_some()
                && *stamp
                    == super::HostStamp::read(&super::super::freshness::opencode_db_path(source));
            return (same || verify_oc()) && capture.verify().is_ok();
        }
        self.strict.is_some() && self.strict == physical(config, source)
    }
}
