//! `agent-memory compact` (stage-2 S2.5): migrate plain-encoded archive
//! objects to the zstd storage encoding, in place.
//!
//! Content addresses never change: an object id stays the sha256 of the
//! *decoded* bytes, manifests and the record index are not touched. For every
//! plain object the run streams the file through a level-3 zstd encoder into a
//! staging file and keeps the compressed encoding only when it is worth it
//! (strictly smaller than [`ZSTD_WORTH_PERCENT`] percent of the raw size —
//! already-compressed content such as `.jsonl.zst` whole files or SQLite zstd
//! chunk/delta objects therefore stays plain automatically). The per-object
//! write order is: compress → staging file → decode-readback and sha256 verify
//! → atomic rename into `<sha>.zst` → remove the plain file.
//!
//! The read/compress/verify half of every object runs on a bounded thread pool
//! ([`crate::parallel`], `min(cores, 8)`); the staging renames, plain removals
//! and report counters stay strictly serialized in the archive's deterministic
//! object order, so the report and the final store are identical to a serial
//! run.
//!
//! Crash window: between the rename and the removal both encodings of one sha
//! exist. Reads prefer the `.zst` file (it was verified before its atomic
//! rename), and the next `compact` run verifies it again, removes the plain
//! leftover and thereby converges the store to a single encoding per sha.
//!
//! `--dry-run` estimates the migration without writing anything: compression
//! goes to an in-memory buffer, no staging file is created, no object is
//! renamed or removed.

use std::io::Read;
use std::path::PathBuf;

use serde::Serialize;

use crate::archive::{
    now_ms, worth_compressing, Archive, ArchiveError, ObjectEncoding, ObjectFileEntry,
    ZSTD_COMPRESSION_LEVEL,
};

/// Compression candidates larger than this are skipped in the in-memory
/// `--dry-run` (whose buffer holds the *compressed* bytes; the cap bounds the
/// estimate's memory). Real runs stream to staging files and have no cap.
const DRY_RUN_MAX_CANDIDATE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Worker cap for the compress/verify fan-out.
const COMPACT_WORKERS: usize = 8;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompactReport {
    pub ok: bool,
    pub root: String,
    pub dry_run: bool,
    pub finished_at_ms: i64,
    /// Object files seen (both encodings, including crash-window leftovers).
    pub objects_scanned: u64,
    /// Plain objects evaluated as migration candidates.
    pub candidates: u64,
    /// Plain objects migrated to zstd (projected in `--dry-run`).
    pub compressed: u64,
    /// Plain objects kept: the encoded form was not worth it.
    pub not_worth: u64,
    /// Objects already stored as zstd (skipped).
    pub already_compressed: u64,
    /// Dual-encoding leftovers converged by verifying the `.zst` file and
    /// removing the plain file (projected in `--dry-run`).
    pub converged: u64,
    /// Candidates skipped by the `--dry-run` memory cap.
    pub too_large: u64,
    /// Objects that failed verification — left untouched, never destructive.
    pub corrupted: u64,
    /// I/O failures during the run.
    pub errors: u64,
    /// Bytes stored before the run (both encodings).
    pub stored_bytes_before: u64,
    /// Bytes stored after the run (projected in `--dry-run`).
    pub stored_bytes_after: u64,
    /// `stored_bytes_before - stored_bytes_after`.
    pub saved_bytes: u64,
    /// First error/corruption messages (bounded sample; never object content).
    pub error_samples: Vec<String>,
}

/// Migrate plain objects of one runtime root to the zstd storage encoding.
/// Takes the runtime root's single-writer (capture) lock: no capture, scrub or
/// second `compact` can interleave. Idempotent — a settled root reports
/// `compressed = 0`.
pub fn compact(archive: &Archive, dry_run: bool) -> Result<CompactReport, ArchiveError> {
    // The same exclusive lock a capture takes: compact writes objects, so a
    // concurrent capture would be exactly the "two writers" case the lock
    // exists to prevent. (`--dry-run` also locks: it reports against a
    // consistent view, and a capture running mid-estimate would make the
    // projection lie.)
    let _lock = archive.acquire_lock()?;

    let mut report = CompactReport {
        ok: true,
        root: archive.root().to_string_lossy().to_string(),
        dry_run,
        finished_at_ms: 0,
        objects_scanned: 0,
        candidates: 0,
        compressed: 0,
        not_worth: 0,
        already_compressed: 0,
        converged: 0,
        too_large: 0,
        corrupted: 0,
        errors: 0,
        stored_bytes_before: 0,
        stored_bytes_after: 0,
        saved_bytes: 0,
        error_samples: Vec::new(),
    };

    let entries = archive.object_files()?;
    for entry in &entries {
        report.objects_scanned = report.objects_scanned.saturating_add(1);
        report.stored_bytes_before = report
            .stored_bytes_before
            .saturating_add(entry.stored_bytes);
    }
    // Process in bounded batches so Phase-1 staging files never exceed
    // `COMPACT_BATCH_SIZE` objects on disk at once, while preserving exact
    // deterministic entry order in Phase 2 (`W2-2-P2-1`).
    const COMPACT_BATCH_SIZE: usize = 64;
    for chunk in entries.chunks(COMPACT_BATCH_SIZE) {
        let prepared = crate::parallel::map_ordered(chunk, COMPACT_WORKERS, |_, entry| {
            prepare_entry(archive, entry, dry_run)
        });
        for (entry, prepared) in chunk.iter().zip(prepared) {
            apply_entry(archive, &mut report, entry, prepared, dry_run);
        }
    }

    report.finished_at_ms = now_ms();
    report.ok = report.errors == 0 && report.corrupted == 0;
    Ok(report)
}

/// RAII wrapper ensuring an uncommitted staging file is deleted on drop/panic.
struct StagedPath(Option<PathBuf>);

impl StagedPath {
    fn new(path: PathBuf) -> StagedPath {
        StagedPath(Some(path))
    }

    fn path(&self) -> Option<&std::path::Path> {
        self.0.as_deref()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagedPath {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// One object's phase-1 outcome. No file is renamed or removed while deriving
/// it; a compressed candidate owns a fully written, verified staging file.
enum Prepared {
    /// zstd-only object: nothing to do.
    AlreadyCompressed,
    /// Dual-encoded object whose `.zst` side verified; converge by dropping
    /// the plain leftover (its length is already known).
    Converged { plain_len: u64 },
    /// Dual-encoded object whose `.zst` side failed verification.
    DualCorrupt { message: String, plain_len: u64 },
    /// Plain entry of a dual-encoded pair: the zstd side owns the accounting.
    SkipDualPlain,
    /// Compressed and verified; `staging` is `None` in `--dry-run`.
    Compressed {
        staging: Option<StagedPath>,
        compressed_bytes: u64,
    },
    /// Compression was not worth it (staging file already unlinked in Phase 1).
    NotWorth,
    /// `--dry-run` memory cap.
    TooLarge,
    /// Read/compress/verify failure (counted as corruption, never destructive).
    Failed(String),
}

fn prepare_entry(archive: &Archive, entry: &ObjectFileEntry, dry_run: bool) -> Prepared {
    match entry.encoding {
        ObjectEncoding::Zstd => {
            let plain_path = archive.object_path_for(&entry.sha256, ObjectEncoding::Plain);
            let plain_len = match std::fs::metadata(&plain_path) {
                Ok(meta) => meta.len(),
                Err(_) => return Prepared::AlreadyCompressed,
            };
            match archive.verify_object_stream(&entry.sha256) {
                Ok(_) => Prepared::Converged { plain_len },
                Err(error) => Prepared::DualCorrupt {
                    message: format!(
                        "dual-encoded object {} failed verification: {error}",
                        entry.sha256
                    ),
                    plain_len,
                },
            }
        }
        ObjectEncoding::Plain => {
            if archive.object_encoding(&entry.sha256) == Some(ObjectEncoding::Zstd) {
                // The dual case is handled on the zstd side of the loop.
                return Prepared::SkipDualPlain;
            }
            if dry_run {
                return match estimate_compression(&entry.path, entry.stored_bytes) {
                    Ok(Outcome::Compressed { compressed_bytes }) => Prepared::Compressed {
                        staging: None,
                        compressed_bytes,
                    },
                    Ok(Outcome::NotWorth) => Prepared::NotWorth,
                    Ok(Outcome::TooLarge) => Prepared::TooLarge,
                    Err(message) => Prepared::Failed(message),
                };
            }
            match prepare_migration(archive, &entry.sha256, &entry.path, entry.stored_bytes) {
                Ok(Migration::Compressed {
                    staging,
                    compressed_bytes,
                }) => Prepared::Compressed {
                    staging: Some(staging),
                    compressed_bytes,
                },
                Ok(Migration::NotWorth) => Prepared::NotWorth,
                Err(message) => Prepared::Failed(message),
            }
        }
    }
}

fn apply_entry(
    archive: &Archive,
    report: &mut CompactReport,
    entry: &ObjectFileEntry,
    prepared: Prepared,
    dry_run: bool,
) {
    match prepared {
        Prepared::AlreadyCompressed => {
            report.already_compressed = report.already_compressed.saturating_add(1);
            report.stored_bytes_after =
                report.stored_bytes_after.saturating_add(entry.stored_bytes);
        }
        Prepared::Converged { plain_len } => {
            if dry_run {
                report.converged = report.converged.saturating_add(1);
                report.saved_bytes = report.saved_bytes.saturating_add(plain_len);
                report.stored_bytes_after =
                    report.stored_bytes_after.saturating_add(entry.stored_bytes);
                return;
            }
            let plain_path = archive.object_path_for(&entry.sha256, ObjectEncoding::Plain);
            match std::fs::remove_file(&plain_path) {
                Ok(()) => {
                    report.converged = report.converged.saturating_add(1);
                    report.saved_bytes = report.saved_bytes.saturating_add(plain_len);
                    report.stored_bytes_after =
                        report.stored_bytes_after.saturating_add(entry.stored_bytes);
                }
                Err(error) => {
                    report.errors = report.errors.saturating_add(1);
                    push_sample(report, format!("{}: {error}", plain_path.display()));
                    report.stored_bytes_after = report
                        .stored_bytes_after
                        .saturating_add(entry.stored_bytes + plain_len);
                }
            }
        }
        Prepared::DualCorrupt { message, plain_len } => {
            report.corrupted = report.corrupted.saturating_add(1);
            push_sample(report, message);
            report.stored_bytes_after = report
                .stored_bytes_after
                .saturating_add(entry.stored_bytes + plain_len);
        }
        Prepared::SkipDualPlain => {}
        Prepared::Compressed {
            mut staging,
            compressed_bytes,
        } => {
            report.candidates = report.candidates.saturating_add(1);
            let committed = match staging.as_mut() {
                Some(staged) if !dry_run => commit_migration(
                    archive,
                    &entry.sha256,
                    &entry.path,
                    staged,
                    compressed_bytes,
                ),
                _ => Ok(compressed_bytes),
            };
            match committed {
                Ok(compressed_bytes) => {
                    report.compressed = report.compressed.saturating_add(1);
                    let saved = entry.stored_bytes.saturating_sub(compressed_bytes);
                    report.saved_bytes = report.saved_bytes.saturating_add(saved);
                    report.stored_bytes_after =
                        report.stored_bytes_after.saturating_add(compressed_bytes);
                }
                Err(message) => {
                    report.corrupted = report.corrupted.saturating_add(1);
                    push_sample(report, message);
                    report.stored_bytes_after =
                        report.stored_bytes_after.saturating_add(entry.stored_bytes);
                }
            }
        }
        Prepared::NotWorth => {
            report.candidates = report.candidates.saturating_add(1);
            report.not_worth = report.not_worth.saturating_add(1);
            report.stored_bytes_after =
                report.stored_bytes_after.saturating_add(entry.stored_bytes);
        }
        Prepared::TooLarge => {
            report.candidates = report.candidates.saturating_add(1);
            report.too_large = report.too_large.saturating_add(1);
            report.stored_bytes_after =
                report.stored_bytes_after.saturating_add(entry.stored_bytes);
        }
        Prepared::Failed(message) => {
            report.candidates = report.candidates.saturating_add(1);
            report.corrupted = report.corrupted.saturating_add(1);
            push_sample(report, message);
            report.stored_bytes_after =
                report.stored_bytes_after.saturating_add(entry.stored_bytes);
        }
    }
}

enum Outcome {
    Compressed { compressed_bytes: u64 },
    NotWorth,
    TooLarge,
}

enum Migration {
    Compressed {
        staging: StagedPath,
        compressed_bytes: u64,
    },
    NotWorth,
}

/// In-memory estimate: compress into a bounded buffer, never touch the disk.
fn estimate_compression(path: &std::path::Path, stored_bytes: u64) -> Result<Outcome, String> {
    if stored_bytes > DRY_RUN_MAX_CANDIDATE_BYTES {
        return Ok(Outcome::TooLarge);
    }
    let mut raw = Vec::new();
    std::fs::File::open(path)
        .and_then(|mut file| file.read_to_end(&mut raw))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let compressed = crate::zstd_pool::compress_all(raw.as_slice(), ZSTD_COMPRESSION_LEVEL)
        .map_err(|e| format!("{}: compression failed: {e}", path.display()))?;
    if worth_compressing(raw.len() as u64, compressed.len() as u64) {
        Ok(Outcome::Compressed {
            compressed_bytes: compressed.len() as u64,
        })
    } else {
        Ok(Outcome::NotWorth)
    }
}

/// Phase 1 of one plain migration: stream-compress into a unique staging file
/// (thread-local `CCtx`, byte-identical frame) and verify the staged frame
/// decodes back to the exact content address. No atomic rename happens here.
fn prepare_migration(
    archive: &Archive,
    sha256: &str,
    path: &std::path::Path,
    raw_bytes: u64,
) -> Result<Migration, String> {
    // Arm the RAII drop guard BEFORE creating the staging file so any error or
    // unwind during compression, fsync, or verification removes the temp file.
    let staged = StagedPath::new(archive.staging_path());
    let staging_path = staged.path().expect("staged path is armed");
    let compressed_bytes = {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staging_path)
            .map_err(|e| format!("{}: {e}", staging_path.display()))?;
        let source = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut reader = std::io::BufReader::new(source);
        let (file, ()) = crate::zstd_pool::with_encoder(ZSTD_COMPRESSION_LEVEL, file, |encoder| {
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                encoder.write_all(&buffer[..read])?;
            }
            Ok(())
        })
        .map_err(|e| format!("compression failed: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("{}: {e}", staging_path.display()))?;
        std::fs::metadata(staging_path)
            .map(|m| m.len())
            .map_err(|e| format!("{}: {e}", staging_path.display()))?
    };
    if !worth_compressing(raw_bytes, compressed_bytes) {
        return Ok(Migration::NotWorth);
    }
    // Verify the staged frame decodes back to the exact content address.
    if let Err(e) = crate::archive::verify_staged_zstd(staging_path, sha256, raw_bytes) {
        return Err(format!(
            "object {sha256}: staged encoding failed verification: {e}"
        ));
    }
    Ok(Migration::Compressed {
        staging: staged,
        compressed_bytes,
    })
}

/// Phase 2 of one plain migration: atomic rename into `<sha>.zst`, then drop
/// the plain original. The plain file is only removed after the compressed
/// encoding is durably in place, so a crash leaves at most the (readable)
/// dual-encoding state described in the module docs.
fn commit_migration(
    archive: &Archive,
    sha256: &str,
    path: &std::path::Path,
    staging: &mut StagedPath,
    compressed_bytes: u64,
) -> Result<u64, String> {
    let staging_path = staging
        .path()
        .ok_or_else(|| format!("object {sha256}: staging path already consumed"))?
        .to_path_buf();
    match archive.place_object_file(staging_path, sha256, ObjectEncoding::Zstd) {
        Ok(true) => {
            // The rename consumed the staging path; disarm only after publish succeeds.
            staging.disarm();
        }
        Ok(false) => {
            // A previous/parallel compact already placed this object.
            // `place_object_file` cleans up the redundant staging file (and
            // dropping `staging` still tolerates `NotFound` if anything remains).
            return Ok(compressed_bytes);
        }
        Err(e) => {
            return Err(format!("object {sha256}: {e}"));
        }
    }
    // The `.zst` file is in place and verified; now drop the plain original.
    if let Err(e) = std::fs::remove_file(path) {
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(compressed_bytes)
}

fn push_sample(report: &mut CompactReport, message: String) {
    if report.error_samples.len() < 10 {
        report.error_samples.push(message);
    }
}
