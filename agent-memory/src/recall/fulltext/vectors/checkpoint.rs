//! Private, disposable write-ahead batches. The query reader never opens this
//! file. A batch can supply only exact inputs requested by the current index.
//! The source writer holds index.lock throughout replay, publish and cleanup.
use super::super::{sanitize_source_id, IndexMeta, EMBEDDING_PROJECTOR_VERSION, LIVE_DIR};
use super::{
    live_generation_key, quantized_row_bytes, Digest, EmbeddingPlan, PreviousCache, Sha256,
    VectorRow, MAX_BATCH, VECTORS_QUANTIZATION,
};
use crate::cache_store::{open_checked_journal, write_atomic};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, Write},
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const JOURNAL: &str = "vectors.pending";
const PROGRESS: &str = "vectors-progress.json";
const HASH: usize = 32;

/// Treat unreadable work as unknown, never as clean. Do not parse journal
/// vectors, take a write handle or trust a progress file to authorize a query.
pub(in crate::recall::fulltext) fn incomplete(root: &Path, source: &str) -> Option<&'static str> {
    use crate::cache_store::{verify_contained_dir, verify_contained_file, CacheContainmentError};
    let directory = sanitize_source_id(source);
    if verify_contained_dir(root, &[LIVE_DIR, &directory]).is_err() {
        return Some("checkpoint_failed");
    }
    let dir = root.join(LIVE_DIR).join(directory);
    let marker = dir.join(PROGRESS);
    if matches!(
        verify_contained_file(&marker, root),
        Err(CacheContainmentError::NotFound)
    ) {
        return match verify_contained_file(&dir.join(JOURNAL), root) {
            Err(CacheContainmentError::NotFound) => None,
            _ => Some("checkpoint_failed"),
        };
    }
    let phase = || {
        verify_contained_file(&marker, root).ok()?;
        let file = File::open(&marker).ok()?;
        if !crate::session_export::is_single_link_file(&file) || file.metadata().ok()?.len() > 4096
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes).ok()?;
        let status: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        if status["source_id"] != source {
            return None;
        }
        match status["phase"].as_str()? {
            "embedding" => Some("embedding"),
            "publishing" => Some("publishing"),
            "degraded" => Some("service_unavailable"),
            "invalidated" => Some("current_source_unavailable"),
            "quarantined" => Some("isolated_items"),
            _ => None,
        }
    };
    Some(phase().unwrap_or("checkpoint_failed"))
}

pub(super) struct Stage<'a> {
    root: &'a Path,
    source: &'a str,
    directory: String,
    file: Option<File>,
    scope: [u8; HASH],
    pending: usize,
    resumed: usize,
    processed: usize,
    quarantined: usize,
    last_report: Instant,
}

impl<'a> Stage<'a> {
    pub(super) fn new(root: &'a Path, source: &'a str) -> Self {
        Self {
            root,
            source,
            directory: sanitize_source_id(source),
            file: None,
            scope: [0; HASH],
            pending: 0,
            resumed: 0,
            processed: 0,
            quarantined: 0,
            last_report: Instant::now(),
        }
    }

    fn open(&self, name: &str) -> Result<Option<File>, String> {
        open_checked_journal(self.root, &[LIVE_DIR, &self.directory, name])
            .map_err(|e| format!("vectors_checkpoint_refused: {e}"))
    }

    pub(super) fn clear(&mut self) -> Result<(), String> {
        drop(self.file.take());
        for name in [JOURNAL, PROGRESS] {
            if self.open(name)?.is_some() {
                std::fs::remove_file(self.root.join(LIVE_DIR).join(&self.directory).join(name))
                    .map_err(|e| format!("vectors_checkpoint_cleanup: {e}"))?;
            }
        }
        Ok(())
    }

    pub(super) fn resume(
        &mut self,
        meta: &IndexMeta,
        domain: &str,
        plan: &EmbeddingPlan,
        pending: &mut BTreeMap<String, (String, bool)>,
        previous: &mut PreviousCache,
    ) -> Result<(), String> {
        self.pending = pending.len();
        if self.pending == 0 {
            return Ok(());
        }
        // Do not bind to a file generation, timestamps or row count. An append
        // should keep every still-authorized input. The role, title, preceding
        // turn and body are reprojected from today's verified conversation.
        let scope = serde_json::json!([
            "vector-work-v1",
            meta.source_id,
            meta.source_kind,
            meta.root_sha256,
            meta.watermark["selection_sha256"],
            domain,
            meta.fallback,
            meta.redaction_enabled,
            meta.redaction_patterns_sha256,
            meta.projector_version,
            EMBEDDING_PROJECTOR_VERSION,
            VECTORS_QUANTIZATION,
            live_generation_key(plan),
            super::deployment(plan),
            plan.spec.model_path,
            plan.ollama_url,
        ]);
        self.scope = Sha256::digest(scope.to_string().as_bytes()).into();
        // Refuse a linked progress marker before either replacing or deleting it.
        self.open(PROGRESS)?;
        if let Some(mut file) = self.open(JOURNAL)? {
            let mut header = [0u8; HASH];
            if read_complete(&mut file, &mut header).map_err(io_error)? && header == self.scope {
                self.recover(&mut file, plan.spec.dimension as usize, pending, previous)
                    .map_err(io_error)?;
                self.file = Some(file);
            }
        }
        if self.file.is_none() {
            write_atomic(
                self.root,
                &[LIVE_DIR, &self.directory, JOURNAL],
                &self.scope,
            )
            .map_err(|e| format!("vectors_checkpoint_create: {e}"))?;
            let mut file = self.open(JOURNAL)?.ok_or("vectors_checkpoint_missing")?;
            let mut header = [0u8; HASH];
            file.read_exact(&mut header).map_err(io_error)?;
            if header != self.scope || file.metadata().map_err(io_error)?.len() != HASH as u64 {
                return Err("vectors_checkpoint_replaced".into());
            }
            self.file = Some(file);
        }
        self.processed = self.resumed;
        crate::cost::counter("vectors.resumed_inputs", self.resumed as u64);
        self.progress("embedding")
    }

    // Each frame = count | (input SHA256, user flag, int4 row)* | SHA256(scope, frame).
    // Verify a whole frame before consuming any row. A torn write, checksum
    // failure or malformed count invalidates only the suffix from this offset.
    fn recover(
        &mut self,
        file: &mut File,
        dimension: usize,
        pending: &mut BTreeMap<String, (String, bool)>,
        previous: &mut PreviousCache,
    ) -> io::Result<()> {
        let stride = HASH + 1 + quantized_row_bytes(dimension);
        let size = file.metadata()?.len();
        let mut valid = HASH as u64;
        while valid < size {
            let mut count = [0u8; 4];
            if !read_complete(file, &mut count)? {
                break;
            }
            let n = u32::from_le_bytes(count) as usize;
            if !(1..=MAX_BATCH).contains(&n) {
                break;
            }
            let mut rows = vec![0; n * stride];
            let mut checksum = [0u8; HASH];
            if !read_complete(file, &mut rows)?
                || !read_complete(file, &mut checksum)?
                || checksum != digest(&self.scope, &count, &rows)
                || !rows.chunks_exact(stride).all(|row| {
                    row[HASH] <= 1 && VectorRow::from_bytes(&row[HASH + 1..], dimension).is_some()
                })
            {
                break;
            }
            for row in rows.chunks_exact(stride) {
                let hash = super::hex_from_bytes(&row[..HASH]);
                if pending
                    .get(&hash)
                    .is_some_and(|(_, user)| u8::from(*user) == row[HASH])
                {
                    pending.remove(&hash);
                    previous.by_input.insert(hash, row[HASH + 1..].to_vec());
                    self.resumed += 1;
                }
            }
            valid += (count.len() + rows.len() + HASH) as u64;
        }
        if valid != size {
            file.set_len(valid)?;
            file.seek(io::SeekFrom::Start(valid))?;
            crate::cost::counter("vectors.checkpoint_invalid_tail", 1);
        }
        Ok(())
    }

    pub(super) fn save(
        &mut self,
        hashes: &[String],
        roles: &[bool],
        previous: &PreviousCache,
    ) -> Result<(), String> {
        let file = self.file.as_mut().ok_or("vectors_checkpoint_missing")?;
        let mut frame = (hashes.len() as u32).to_le_bytes().to_vec();
        for (hash, user) in hashes.iter().zip(roles) {
            frame.extend_from_slice(&super::decode_hex(hash).ok_or("vectors_input_hash")?);
            frame.push(u8::from(*user));
            frame.extend_from_slice(&previous.by_input[hash]);
        }
        let checksum = digest(&self.scope, &frame[..4], &frame[4..]);
        frame.extend_from_slice(&checksum);
        if !crate::session_export::is_single_link_file(file) {
            return Err("vectors_checkpoint_linked".into());
        }
        file.write_all(&frame)
            .and_then(|_| file.sync_data())
            .map_err(io_error)?;
        crate::cost::counter("vectors.checkpoint_batches", 1);
        self.processed += hashes.len();
        if self.processed == self.resumed + hashes.len()
            || self.last_report.elapsed().as_secs() >= 2
        {
            self.progress("embedding")?;
        }
        Ok(())
    }

    pub(super) fn quarantine(&mut self) -> Result<(), String> {
        self.quarantined += 1;
        crate::cost::counter("vectors.quarantined_inputs", 1);
        self.progress("embedding")
    }

    pub(super) fn progress(&mut self, phase: &str) -> Result<(), String> {
        let status = serde_json::json!({
            "source_id":self.source, "pid":std::process::id(), "phase":phase,
            "updated_at_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            "pending":self.pending, "processed":self.processed, "resumed":self.resumed,
            "quarantined":self.quarantined
        });
        write_atomic(
            self.root,
            &[LIVE_DIR, &self.directory, PROGRESS],
            status.to_string().as_bytes(),
        )
        .map_err(|e| format!("vectors_checkpoint_progress: {e}"))?;
        self.last_report = Instant::now();
        Ok(())
    }
}

fn digest(scope: &[u8], count: &[u8], rows: &[u8]) -> [u8; HASH] {
    let mut hash = Sha256::new();
    hash.update(scope);
    hash.update(count);
    hash.update(rows);
    hash.finalize().into()
}

fn read_complete(file: &mut File, bytes: &mut [u8]) -> io::Result<bool> {
    match file.read_exact(bytes) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

fn io_error(error: io::Error) -> String {
    format!("vectors_checkpoint_io: {error}")
}
