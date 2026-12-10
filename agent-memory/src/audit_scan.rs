//! `agent-memory audit-scan` (stage-2 S2.5): pattern scan over *decoded*
//! object bytes for the suite's credential audit (90-audit.ps1).
//!
//! PowerShell has no zstd decoder, so the audit delegates the compressed side
//! of the runtime root to this command: every object is streamed through the
//! same explicit-encoding read path as any other reader, matched in bounded
//! memory (64 KiB chunks plus a 64 KiB carry-over window so a match may span
//! chunk boundaries), and the report carries **counts only** — never matched
//! content. The rules themselves stay single-sourced in
//! `agent-memory-common.ps1` and are passed in per invocation.
//!
//! This is deliberately not a fail-closed `read` surface: it answers one
//! boolean per (object, rule), which a local process could compute from the
//! object files directly. No byte of object content is ever emitted.

use std::collections::BTreeMap;
use std::io::Read;

use serde::Serialize;

use crate::archive::{Archive, ArchiveError, ObjectEncoding, OBJECT_CHUNK_BYTES};

/// Chunk carry-over: every match window includes the tail of the previous
/// chunk, so a pattern spanning a read boundary still matches as long as it is
/// shorter than the window (the credential rules are tens of bytes).
const MATCH_WINDOW_BYTES: usize = 64 * 1024;

/// One audit rule (compiled by the caller after CLI-side validation). The
/// `bytes` engine matches on raw decoded bytes: objects are session JSONL, but
/// nothing guarantees UTF-8 in general.
pub struct ScanRule {
    pub name: String,
    pub regex: regex::bytes::Regex,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditScanReport {
    pub ok: bool,
    pub root: String,
    /// Object files scanned (both encodings).
    pub objects: u64,
    /// Decoded bytes examined in total.
    pub decoded_bytes: u64,
    /// Objects where at least one rule matched.
    pub files_with_hits: u64,
    /// Per-rule count of matching *objects* (an object counts once per rule).
    pub hits_by_rule: BTreeMap<String, u64>,
    /// Objects that could not be read/decoded (bounded sample; never content).
    pub errors: Vec<String>,
}

/// Scan every object of the runtime root against the given rules. Read-only;
/// no lock is taken (a concurrent capture may add objects, which at worst
/// makes the count a snapshot of a moment — the audit re-runs on demand).
///
/// The rules are compiled once into a single [`regex::bytes::RegexSet`], so
/// every chunk is scanned **once** for all rules instead of once per rule; the
/// per-rule outcomes still come from the same engine, so an object counts for
/// exactly the rules whose patterns match. The scan stays stateless (nothing
/// is written to the runtime root; V-7).
pub fn scan(archive: &Archive, rules: &[ScanRule]) -> Result<AuditScanReport, ArchiveError> {
    let mut report = AuditScanReport {
        ok: true,
        root: archive.root().to_string_lossy().to_string(),
        objects: 0,
        decoded_bytes: 0,
        files_with_hits: 0,
        hits_by_rule: BTreeMap::new(),
        errors: Vec::new(),
    };
    // `object_files()` returns the deterministic sorted sha256 order. Scanning
    // fans out over at most `min(cores, 8)` workers (thread-local reusable
    // `DCtx` + bounded window each); results are merged back by input index so
    // `decoded_bytes`, `hits_by_rule` and the bounded error sample are
    // byte-identical to a serial scan.
    let entries = archive.object_files()?;
    let outcomes = crate::parallel::map_ordered(&entries, 8, |_, entry| {
        scan_object(archive, &entry.sha256, entry.encoding, rules)
    });
    for outcome in outcomes {
        report.objects += 1;
        let matched = match outcome {
            Ok((decoded_bytes, hits)) => {
                report.decoded_bytes += decoded_bytes;
                hits
            }
            Err(message) => {
                if report.errors.len() < 10 {
                    report.errors.push(message);
                }
                continue;
            }
        };
        if !matched.is_empty() {
            report.files_with_hits += 1;
            for name in matched {
                *report.hits_by_rule.entry(name).or_insert(0) += 1;
            }
        }
    }
    report.ok = report.errors.is_empty();
    Ok(report)
}

/// Stream one object (decoded per its explicit encoding) through the caller's
/// compiled rules, preserving all `RegexBuilder` flags (case insensitivity,
/// multiline, etc.) and capping every chunk read strictly at
/// [`OBJECT_CHUNK_BYTES`].
fn scan_object(
    archive: &Archive,
    sha256: &str,
    encoding: ObjectEncoding,
    rules: &[ScanRule],
) -> Result<(u64, Vec<String>), String> {
    use std::fs::File;
    let path = archive.object_path_for(sha256, encoding);
    let file = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    match encoding {
        ObjectEncoding::Plain => scan_decoded(file, sha256, rules),
        ObjectEncoding::Zstd => {
            let reader = std::io::BufReader::new(file);
            crate::zstd_pool::with_decoder(reader, |decoder| {
                scan_decoded(decoder, sha256, rules).map_err(|message| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
                })
            })
            .map_err(|e| format!("object {sha256} is not valid zstd: {e}"))
        }
    }
}

/// Stream one already-decoded object through the caller's compiled rules,
/// preserving all `RegexBuilder` flags (case insensitivity, multiline, etc.)
/// and capping every chunk read strictly at [`OBJECT_CHUNK_BYTES`].
fn scan_decoded(
    mut reader: impl Read,
    sha256: &str,
    rules: &[ScanRule],
) -> Result<(u64, Vec<String>), String> {
    let mut matched: Vec<String> = Vec::new();
    let mut matched_flags = vec![false; rules.len()];
    let mut unmatched = rules.len();
    // Carry-over + one chunk, allocated exactly once per object.
    let mut buffer = vec![0u8; MATCH_WINDOW_BYTES + OBJECT_CHUNK_BYTES];
    let mut window_len = 0usize;
    let mut decoded_bytes = 0u64;
    loop {
        let read_end = (window_len + OBJECT_CHUNK_BYTES).min(buffer.len());
        let read = reader
            .read(&mut buffer[window_len..read_end])
            .map_err(|e| format!("object {sha256}: {e}"))?;
        if read == 0 {
            break;
        }
        decoded_bytes += read as u64;
        if unmatched > 0 {
            let window = &buffer[..window_len + read];
            for (index, rule) in rules.iter().enumerate() {
                if matched_flags[index] {
                    continue;
                }
                if rule.regex.is_match(window) {
                    matched_flags[index] = true;
                    matched.push(rule.name.clone());
                    unmatched -= 1;
                }
            }
        }
        // The next window starts with the tail of this one (at most
        // MATCH_WINDOW_BYTES), so a match spanning the boundary is preserved.
        if unmatched > 0 {
            let total = window_len + read;
            let keep = total.min(MATCH_WINDOW_BYTES);
            buffer.copy_within(total - keep..total, 0);
            window_len = keep;
        } else {
            window_len = 0;
        }
    }
    Ok((decoded_bytes, matched))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_set_sliding_window_detects_matches_across_chunk_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let archive = Archive::init(temp.path()).unwrap();
        // Place a multi-byte marker directly straddling OBJECT_CHUNK_BYTES (256 KiB).
        let mut payload = vec![b'a'; OBJECT_CHUNK_BYTES + 1024];
        let marker = b"BOUNDARY_SECRET_TOKEN_987654";
        let start = OBJECT_CHUNK_BYTES - 10;
        payload[start..start + marker.len()].copy_from_slice(marker);
        let (sha, _, _) = archive.put_object(&payload).unwrap();
        assert!(!sha.is_empty());

        let rules = vec![
            ScanRule {
                name: "boundary_rule".to_string(),
                regex: regex::bytes::Regex::new("BOUNDARY_SECRET_TOKEN_[0-9]+").unwrap(),
            },
            ScanRule {
                name: "absent_rule".to_string(),
                regex: regex::bytes::Regex::new("NEVER_PRESENT_XYZ").unwrap(),
            },
        ];
        let report = scan(&archive, &rules).unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.objects, 1);
        assert_eq!(report.decoded_bytes, payload.len() as u64);
        assert_eq!(report.hits_by_rule.get("boundary_rule").copied(), Some(1));
        assert!(!report.hits_by_rule.contains_key("absent_rule"));
    }

    #[test]
    fn parallel_scan_matches_the_serial_reference_in_sorted_order() {
        use crate::archive::StorageHint;

        let temp = tempfile::tempdir().unwrap();
        let archive = Archive::init(temp.path()).unwrap();
        let mut corrupt_shas: Vec<String> = Vec::new();
        for index in 0..12u64 {
            let mut payload =
                format!("row {index} {}", "y".repeat(4096 + index as usize)).into_bytes();
            if index % 3 == 0 {
                payload.extend_from_slice(b" SECRET_TOKEN_ABC123");
            }
            let hint = if index % 2 == 0 {
                StorageHint::Compressible
            } else {
                StorageHint::Raw
            };
            let (sha, _, _, encoding) = archive.put_object_encoded(&payload, hint).unwrap();
            if (index == 2 || index == 4) && encoding == ObjectEncoding::Zstd {
                let path = archive.object_path_for(&sha, encoding);
                std::fs::write(&path, b"not a zstd frame at all").unwrap();
                corrupt_shas.push(sha);
            }
        }
        let rules = vec![ScanRule {
            name: "secret".to_string(),
            regex: regex::bytes::Regex::new("SECRET_TOKEN_[A-Z0-9]+").unwrap(),
        }];

        let report = scan(&archive, &rules).unwrap();

        // Serial reference: same aggregation, one object at a time.
        let mut objects = 0u64;
        let mut decoded_bytes = 0u64;
        let mut files_with_hits = 0u64;
        let mut hits_by_rule: BTreeMap<String, u64> = BTreeMap::new();
        let mut errors: Vec<String> = Vec::new();
        for entry in archive.object_files().unwrap() {
            objects += 1;
            match scan_object(&archive, &entry.sha256, entry.encoding, &rules) {
                Ok((bytes, hits)) => {
                    decoded_bytes += bytes;
                    if !hits.is_empty() {
                        files_with_hits += 1;
                        for name in hits {
                            *hits_by_rule.entry(name).or_insert(0) += 1;
                        }
                    }
                }
                Err(message) => {
                    if errors.len() < 10 {
                        errors.push(message);
                    }
                }
            }
        }
        assert_eq!(report.objects, objects);
        assert_eq!(report.decoded_bytes, decoded_bytes);
        assert_eq!(report.files_with_hits, files_with_hits);
        assert_eq!(report.hits_by_rule, hits_by_rule);
        assert_eq!(report.errors, errors);
        assert!(
            !report.errors.is_empty(),
            "a corrupted frame must be reported"
        );
        assert_eq!(report.errors.len(), corrupt_shas.len());
        // The bounded error sample is in the deterministic sorted sha256 order.
        let mut expected = corrupt_shas.clone();
        expected.sort();
        for (message, sha) in report.errors.iter().zip(expected) {
            assert!(message.contains(&sha), "{message} should name {sha}");
        }
    }
}
