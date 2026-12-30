//! A directory for one fallback read, never a complete ManifestSnapshot.
//! Read and validate all bodies. Only a single literal record tag across
//! the entire set permits omitting unrelated record allocations. A mixed
//! or unfamiliar encoding always goes through the ordinary full parser.
use super::{
    snapshot, Archive, ArchiveError, Manifest, ManifestAttachment, ManifestFile, ManifestObject,
    ManifestSource,
};
use crate::mcp_runtime::{ArchiveParse, McpRuntime};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

// Keep the wire types as strict as Manifest / ManifestRecord. In particular
// do not skip an unknown field, an access list, or a malformed locator.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Body<'a> {
    schema: String,
    capture_id: String,
    captured_at_ms: i64,
    device_id: String,
    provider: String,
    source: ManifestSource,
    objects: Vec<ManifestObject>,
    #[serde(borrow)]
    records: Vec<Record<'a>>,
    #[serde(default)]
    attachments: Vec<ManifestAttachment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Record<'a> {
    seq: u64,
    offset: u64,
    len: u64,
    sha256: &'a str,
    object: &'a str,
    #[serde(borrow)]
    access: [&'a str; 1],
    #[serde(default)]
    source_offset: Option<u64>,
    #[serde(default)]
    source_line: Option<u64>,
}

struct Entry {
    file: ManifestFile,
    digest: [u8; 32],
    provider: String,
    source: String,
    kind: String,
    carrier: Option<String>,
    objects: Vec<ManifestObject>,
}

fn entry(file: &ManifestFile, domain: &str) -> Result<Option<Entry>, ArchiveError> {
    let raw = std::fs::read(&file.path).map_err(|e| crate::error::AppError::io(&file.path, e))?;
    let Ok(body) = serde_json::from_slice::<Body>(&raw) else {
        return Ok(None);
    };
    if body.records.iter().any(|r| r.access[0] != domain)
        || body
            .objects
            .iter()
            .any(|o| o.access.len() != 1 || o.access[0] != domain)
    {
        return Ok(None);
    }
    super::record_manifest_parse();
    Ok(Some(Entry {
        file: file.clone(),
        digest: Sha256::digest(&raw).into(),
        provider: body.provider,
        source: body.source.path,
        kind: body.source.kind,
        carrier: body.source.carrier,
        objects: body.objects,
    }))
}

/// Single-slot representation of literal labels and object references, not
/// a cached access decision. Never expose this as a full record directory.
pub(crate) struct ReadDirectory {
    root: PathBuf,
    label: String,
    entries: Vec<Entry>,
}

impl ReadDirectory {
    fn matches(&self, files: &[ManifestFile]) -> bool {
        self.entries.len() == files.len()
            && self.entries.iter().zip(files).all(|(e, f)| {
                e.file.name == f.name && e.file.stamp == f.stamp && e.file.path == f.path
            })
    }
    fn verified(&self, files: &[ManifestFile]) -> bool {
        self.matches(files)
            && snapshot::verify_contents(files.len(), |i| {
                Some((&files[i].path, &self.entries[i].digest))
            })
    }
}

pub(crate) struct ReadView {
    directory: Arc<ReadDirectory>,
    selected: Vec<usize>,
    pub(crate) manifests: Vec<Manifest>,
}

fn changed() -> ArchiveError {
    ArchiveError::AccessDenied("archive references changed during read".to_owned())
}

impl ReadView {
    pub(crate) fn objects(&self) -> impl Iterator<Item = &ManifestObject> {
        self.directory.entries.iter().flat_map(|e| &e.objects)
    }

    /// Re-list before staging. Re-hash every reference deciding the
    /// requested object, including duplicates on unrelated paths. A
    /// mirror reads no blob: check the selected group and its references.
    pub(crate) fn check(
        &self,
        archive: &Archive,
        domain: &str,
        object: Option<&str>,
    ) -> Result<(), ArchiveError> {
        let d = &self.directory;
        if domain.is_empty()
            || domain != d.label
            || archive.root != d.root
            || !d.matches(&archive.manifest_files()?)
        {
            return Err(changed());
        }
        let required: BTreeSet<_> = match object {
            Some(sha) => [sha].into_iter().collect(),
            None => self
                .manifests
                .iter()
                .flat_map(|m| m.objects.iter())
                .map(|o| o.sha256.as_str())
                .collect(),
        };
        let mut found = BTreeSet::new();
        // A carrier can comprise hundreds of appends. Recheck all
        // references to this blob here and the whole group just once at
        // the end. Rehashing the group per blob would be quadratic I/O.
        let mut deciding = if object.is_some() {
            Vec::new()
        } else {
            self.selected.clone()
        };
        for (i, e) in d.entries.iter().enumerate() {
            for o in &e.objects {
                if required.contains(o.sha256.as_str()) {
                    if !o.access.iter().any(|label| label == domain) {
                        return Err(changed());
                    }
                    found.insert(o.sha256.as_str());
                    deciding.push(i);
                }
            }
        }
        deciding.sort_unstable();
        deciding.dedup();
        #[cfg(test)]
        CHECK_BYTES.with(|n| {
            n.set(
                n.get()
                    + deciding
                        .iter()
                        .map(|&i| d.entries[i].file.stamp.len)
                        .sum::<u64>(),
            )
        });
        if required != found
            || !snapshot::verify_contents(deciding.len(), |i| {
                let e = &d.entries[deciding[i]];
                Some((e.file.path.as_path(), &e.digest))
            })
        {
            return Err(changed());
        }
        Ok(())
    }
}

impl Archive {
    pub(crate) fn fallback_view(
        &self,
        domain: &str,
        possible: impl Fn(&str, &str, &str, Option<&str>) -> bool,
    ) -> Result<Option<ReadView>, ArchiveError> {
        if domain.is_empty() {
            return Ok(None);
        }
        let files = self.manifest_files()?;
        if !(128..=16384).contains(&files.len())
            || !files
                .iter()
                .try_fold(0u64, |n, f| n.checked_add(f.stamp.len))
                .is_some_and(|n| n <= 320 * 1024 * 1024)
        {
            return Ok(None);
        }
        let runtime = McpRuntime::get();
        let directory = match runtime.and_then(|r| r.archive_candidate(&self.root)) {
            Some(ArchiveParse::Directory(d))
                if d.root == self.root && d.label == domain && d.verified(&files) =>
            {
                d
            }
            // A full parse already exists: the complete reader can
            // verify it directly. Rebuild stale directories here, so an
            // ordinary append cannot permanently displace the small cache.
            Some(ArchiveParse::Complete(_)) => return Ok(None),
            Some(ArchiveParse::Directory(_)) | None => {
                let entries = snapshot::parse_ordered(&files, 12, |file| entry(file, domain))?;
                let Some(entries) = entries.into_iter().collect::<Option<Vec<_>>>() else {
                    return Ok(None);
                };
                let d = Arc::new(ReadDirectory {
                    root: self.root.clone(),
                    label: domain.to_string(),
                    entries,
                });
                if let Some(r) = runtime {
                    r.remember_archive(&self.root, ArchiveParse::Directory(Arc::clone(&d)));
                }
                d
            }
        };
        // The filter may only rule out entire paths. Keep all generations,
        // even manifests on a chosen path which name a different provider.
        let paths: BTreeSet<_> = directory
            .entries
            .iter()
            .filter(|e| possible(&e.provider, &e.kind, &e.source, e.carrier.as_deref()))
            .map(|e| e.source.as_str())
            .collect();
        let selected: Vec<_> = directory
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| paths.contains(e.source.as_str()).then_some(i))
            .collect();
        let relevant: Vec<_> = selected
            .iter()
            .map(|&i| directory.entries[i].file.clone())
            .collect();
        let parsed = snapshot::parse_ordered(&relevant, 8, snapshot::parse_one)?;
        let mut manifests = Vec::with_capacity(parsed.len());
        for (&i, (m, digest)) in selected.iter().zip(parsed) {
            if digest != directory.entries[i].digest {
                return Err(changed());
            }
            manifests.push(m);
        }
        Ok(Some(ReadView {
            directory,
            selected,
            manifests,
        }))
    }
}

#[cfg(test)]
thread_local! { static CHECK_BYTES:std::cell::Cell<u64>=const{std::cell::Cell::new(0)}; }

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn body(i: usize) -> serde_json::Value {
        let object = format!("{i:064x}");
        json!({
            "schema":"agent-memory/manifest@1","capture_id":format!("x-{i}"),
            "captured_at_ms":1,"device_id":"local","provider":"codex",
            "source":{"kind":"jsonl_file","path":"source","fingerprint":
              {"mtime_ms":0,"len":0,"head_sha256":"","tail_sha256":""},"source_state_at_capture":""},
            "objects":[{"sha256":object,"bytes":1,"role":"whole_file","access":["default"]}],
            "records":[{"seq":i,"offset":0,"len":1,"object":object,"sha256":"same-record","access":["default"]}]
        })
    }

    #[test]
    fn view_keeps_complete_paths_but_never_shadows_the_full_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::init(dir.path()).unwrap();
        let root = dir.path().join("archive/manifests");
        for i in 0..128 {
            let mut m = body(i);
            if i != 0 {
                m["provider"] = json!("other");
            }
            if i >= 2 {
                m["source"]["path"] = json!("unrelated");
            }
            fs::write(root.join(format!("{i:04}.json")), m.to_string()).unwrap();
        }
        let select = || {
            archive
                .fallback_view("default", |provider, _, _, _| provider == "codex")
                .unwrap()
        };
        let view = select().unwrap();
        assert_eq!(view.manifests.len(), 2);
        assert_eq!(view.manifests[1].provider, "other");
        assert_eq!(view.objects().count(), 128);
        assert_eq!(
            archive
                .manifests()
                .unwrap()
                .iter()
                .map(|m| m.records.len())
                .sum::<usize>(),
            128
        );
        assert!(view.check(&archive, "other", None).is_err());
        assert!(view.check(&archive, "default", Some("orphan")).is_err());
        let key = root.join("0127.json");
        let original = fs::read(&key).unwrap();
        for change in ["foreign", "missing", "multiple", "object", "bad", "future"] {
            let mut m: serde_json::Value = serde_json::from_slice(&original).unwrap();
            match change {
                "foreign" => m["records"][0]["access"] = json!(["foreign"]),
                "missing" => {
                    m["records"][0].as_object_mut().unwrap().remove("access");
                }
                "multiple" => m["records"][0]["access"] = json!(["default", "foreign"]),
                "object" => m["objects"][0]["access"] = json!([]),
                "bad" => m["records"][0]["offset"] = json!(-1),
                _ => m["records"][0]["future_field"] = json!(true),
            }
            fs::write(&key, m.to_string()).unwrap();
            assert!(select().is_none(), "{change}");
        }
        fs::write(&key, original).unwrap();
        let view = select().unwrap();
        fs::write(root.join("late.json"), body(128).to_string()).unwrap();
        assert!(view.check(&archive, "default", None).is_err());
    }

    #[test]
    fn group_verification_does_not_rehash_every_append_per_object() {
        for count in [128usize, 512] {
            let dir = tempfile::tempdir().unwrap();
            let archive = Archive::init(dir.path()).unwrap();
            let root = dir.path().join("archive/manifests");
            let mut size = 0u64;
            for i in 0..count {
                let raw = body(i).to_string();
                size += raw.len() as u64;
                fs::write(root.join(format!("{i:04}.json")), raw).unwrap();
            }
            let start = std::time::Instant::now();
            let view = archive
                .fallback_view("default", |_, _, _, _| true)
                .unwrap()
                .unwrap();
            CHECK_BYTES.with(|n| n.set(0));
            for o in view.objects() {
                view.check(&archive, "default", Some(&o.sha256)).unwrap();
            }
            view.check(&archive, "default", None).unwrap();
            let bytes = CHECK_BYTES.with(|n| n.get());
            assert_eq!(bytes, 2 * size);
            eprintln!(
                "rechecks files={count} bytes={bytes} elapsed_ms={}",
                start.elapsed().as_millis()
            );
        }
    }
}
