//! Exact, bounded warm scan of an unrestricted full-text generation.
//! Shared only through the already verified resident vector cache. No text,
//! grants, answers, user filter or query is stored in this projection.
use super::super::{
    stamp::{platform_file_stamp_full, PlatformFileStamp},
    OpenedIndex,
};
use super::VectorCache;
use crate::recall::semantic::index::VectorScale;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const MAX_RESIDENT: usize = 512 * 1024 * 1024;
static RESIDENT: AtomicUsize = AtomicUsize::new(0);

struct Reservation(usize);

impl Reservation {
    fn try_acquire(bytes: usize) -> Option<Self> {
        let mut old = RESIDENT.load(Ordering::Relaxed);
        loop {
            let desired = old.checked_add(bytes).filter(|t| *t <= MAX_RESIDENT)?;
            match RESIDENT.compare_exchange_weak(old, desired, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Some(Self(bytes)),
                Err(actual) => old = actual,
            }
        }
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        RESIDENT.fetch_sub(self.0, Ordering::Relaxed);
    }
}

struct Record {
    rowid: i64,
    ordinal: usize,
}

const SCRATCH: usize = 1024;

enum Decoded {
    Resident {
        values: Vec<i8>,
        scales: Vec<VectorScale>,
    },
    OneShot,
}

pub(in crate::recall::fulltext) struct Projection {
    stamp: PlatformFileStamp,
    source: String,
    built_at: i64,
    rows: Vec<Record>,
    decoded: Decoded,
    eligible: bool,
    stale: u64,
    _budget: Reservation,
}

fn identity(index: &OpenedIndex) -> Option<PlatformFileStamp> {
    let stamp = platform_file_stamp_full(&index.path)?;
    // A size/mtime pair alone cannot distinguish same-time replacements.
    let strong = stamp.meta.identity.is_some() && stamp.meta.change_time_ns != 0
        || stamp.unix_identity.is_some() && stamp.unix_times.is_some();
    strong.then_some(stamp)
}

impl Projection {
    fn matches(&self, index: &OpenedIndex, stamp: &PlatformFileStamp) -> bool {
        self.stamp == *stamp
            && self.source == index.meta.source_id
            && self.built_at == index.meta.built_at_ms
    }

    fn load(
        index: &OpenedIndex,
        cache: &VectorCache,
        stamp: PlatformFileStamp,
    ) -> rusqlite::Result<Option<Arc<Self>>> {
        let Some(mut resident) = cache.projection.lock().ok() else {
            return Ok(None);
        };
        if let Some(old) = resident.as_ref().filter(|r| r.matches(index, &stamp)) {
            return Ok(Some(old.clone()));
        }
        *resident = None;
        // Three contiguous allocations. For duplicate keys or invalid rows
        // use the original SQL path, which also handles incomplete caches.
        if cache.entries.rows.len() != cache.units {
            return Ok(None);
        }
        let bytes = cache.units.saturating_mul(
            cache.dimension + std::mem::size_of::<Record>() + std::mem::size_of::<VectorScale>(),
        );
        let Some(budget) = Reservation::try_acquire(bytes) else {
            return Ok(None);
        };
        // Decoding doesn't need a DB handle. Only the caller reads the SQL
        // snapshot and decides which rows and digests still match. No scores
        // are computed for unauthorized, discarded or stale entries.
        let one_shot = crate::mcp_runtime::McpRuntime::get().is_none()
            && cache.dimension <= SCRATCH
            && cache.units >= 65_536;
        let decode = || Decoded::from_cache(cache, one_shot);
        let (linked, decoded) =
            if cache.bytes.len() >= 8 * 1024 * 1024 && crate::parallel::worker_count(2) > 1 {
                std::thread::scope(|scope| {
                    let job = std::thread::Builder::new().spawn_scoped(scope, decode);
                    let linked = Self::link(index, cache);
                    let values = match job {
                        Ok(job) => job.join().ok().flatten(),
                        Err(_) => decode(),
                    };
                    (linked, values)
                })
            } else {
                (Self::link(index, cache), decode())
            };
        let (Some((rows, stale, eligible)), Some(decoded)) = (linked?, decoded) else {
            return Ok(None);
        };
        if identity(index).as_ref() != Some(&stamp) {
            return Ok(None);
        }
        let built = Arc::new(Self {
            stamp,
            source: index.meta.source_id.clone(),
            built_at: index.meta.built_at_ms,
            rows,
            decoded,
            eligible,
            stale,
            _budget: budget,
        });
        *resident = Some(built.clone());
        Ok(Some(built))
    }

    fn link(
        index: &OpenedIndex,
        cache: &VectorCache,
    ) -> rusqlite::Result<Option<(Vec<Record>, u64, bool)>> {
        let mut rows = Vec::new();
        if rows.try_reserve_exact(cache.units).is_err() {
            return Ok(None);
        }
        let mut stale = 0;
        let mut statement = index.conn.prepare(
            "SELECT rowid,doc_key,text_sha256,session_id,message_id FROM conversation_units",
        )?;
        let mut cursor = statement.query([])?;
        let mut position = 0;
        while let Some(row) = cursor.next()? {
            // Borrow the current SQL row. On malformed or non-UTF8 metadata
            // use the ordinary scoped cursor so its failure is preserved.
            let (Ok(key), Ok(text), Ok(_)) = (
                row.get_ref(1)?.as_str(),
                row.get_ref(2)?.as_str(),
                row.get_ref(3)?.as_str(),
            ) else {
                return Ok(None);
            };
            if row.get_ref(4)?.as_str_or_null().is_err() {
                return Ok(None);
            }
            let hint = position;
            position += 1;
            match cache.validated_ordinal(key, text, hint) {
                Ok(Some(ordinal)) => {
                    if rows.len() == cache.units {
                        return Ok(None);
                    }
                    rows.push(Record {
                        rowid: row.get(0)?,
                        ordinal,
                    });
                }
                Err(()) => stale += 1,
                Ok(None) => {}
            }
        }
        Ok(Some((rows, stale, position != 0)))
    }
}

impl Decoded {
    fn from_cache(cache: &VectorCache, one_shot: bool) -> Option<Self> {
        if one_shot && cache.dimension <= SCRATCH {
            // Validate even unlinked and stale physical rows just as when
            // building a resident projection. Every nibble maps to a value.
            for entry in &cache.entries.rows {
                let bytes = &cache.bytes[entry.offset..entry.offset + cache.row_bytes];
                VectorScale::checked_scale(bytes, cache.dimension)?;
            }
            return Some(Self::OneShot);
        }
        let size = cache.units.checked_mul(cache.dimension)?;
        let mut values = Vec::new();
        let mut scales = Vec::new();
        values.try_reserve_exact(size).ok()?;
        scales.try_reserve_exact(cache.units).ok()?;
        values.resize(size, 0);
        for (entry, out) in cache
            .entries
            .rows
            .iter()
            .zip(values.chunks_exact_mut(cache.dimension))
        {
            let bytes = &cache.bytes[entry.offset..entry.offset + cache.row_bytes];
            scales.push(VectorScale::decode_into(bytes, out)?);
        }
        Some(Self::Resident { values, scales })
    }

    fn similarity(
        &self,
        cache: &VectorCache,
        slot: usize,
        scratch: &mut [i8; SCRATCH],
        query: &[f32],
        norm: f32,
    ) -> f64 {
        match self {
            Self::Resident { values, scales } => {
                let start = slot * cache.dimension;
                scales[slot].similarity(&values[start..start + cache.dimension], query, norm)
            }
            Self::OneShot => {
                let offset = cache.entries.rows[slot].offset;
                let bytes = &cache.bytes[offset..offset + cache.row_bytes];
                let values = &mut scratch[..cache.dimension];
                // A decode failure invalidates the full ranking.
                VectorScale::decode_into(bytes, values)
                    .map_or(f64::NAN, |row| row.similarity(values, query, norm))
            }
        }
    }
}

type Ranked = (Vec<(i64, usize, f64)>, u64, bool);

/// Exact score, descending, with the original lexical doc-key tie rule.
/// Only the best K need to be fully sorted and joined to turn metadata.
pub(in crate::recall::fulltext) fn top(
    index: &OpenedIndex,
    cache: &VectorCache,
    query: &[f32],
    norm: f32,
    limit: usize,
) -> rusqlite::Result<Option<Ranked>> {
    // A short-lived caller can use the exact same bounded top-K path.
    // Its projection dies with its per-call cache.
    if !index.conn.is_autocommit() {
        return Ok(None);
    }
    let Some(stamp) = identity(index) else {
        return Ok(None);
    };
    let snapshot = index.conn.unchecked_transaction()?;
    // A WAL can change the logical generation without changing the main file.
    // Use the normal scoped cursor unless this is our rollback-journal layout.
    let mode: String = snapshot.query_row("PRAGMA main.journal_mode", [], |r| r.get(0))?;
    if mode != "delete" || identity(index).as_ref() != Some(&stamp) {
        return Ok(None);
    }
    let Some(view) = Projection::load(index, cache, stamp)? else {
        return Ok(None);
    };
    let score = |row: &Record, scratch: &mut [i8; SCRATCH]| {
        let slot = cache.entries.by_key[row.ordinal];
        view.decoded.similarity(cache, slot, scratch, query, norm)
    };
    let Some(scored) = best(
        &view.rows,
        limit,
        crate::parallel::worker_count(4),
        score,
        || Some(std::thread::Builder::new()),
    ) else {
        return Ok(None);
    };
    if identity(index).as_ref() != Some(&view.stamp) {
        return Ok(None);
    }
    Ok(Some((scored, view.stale, view.eligible)))
}

type Score = (i64, usize, f64);

fn compare(left: &Score, right: &Score) -> std::cmp::Ordering {
    right
        .2
        .partial_cmp(&left.2)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| left.1.cmp(&right.1))
        .then_with(|| left.0.cmp(&right.0))
}

fn retain_best(rows: &mut Vec<Score>, limit: usize) {
    if rows.len() > limit {
        rows.select_nth_unstable_by(limit, compare);
        rows.truncate(limit);
    }
}

// No worker sees a connection or changes a grant. All slices use the
// same total order. A row below K in its own slice cannot be a global
// winner, even on ties. Invalid inputs still invalidate the entire result.
fn best(
    rows: &[Record],
    limit: usize,
    workers: usize,
    value: impl Fn(&Record, &mut [i8; SCRATCH]) -> f64 + Sync,
    new_worker: impl Fn() -> Option<std::thread::Builder>,
) -> Option<Vec<Score>> {
    let score = |part: &[Record]| {
        let mut scores = Vec::with_capacity(part.len());
        let mut scratch = [0; SCRATCH];
        for row in part {
            let v = value(row, &mut scratch);
            if !v.is_finite() {
                return None;
            }
            scores.push((row.rowid, row.ordinal, v));
        }
        retain_best(&mut scores, limit);
        Some(scores)
    };
    // The caller owns one lane. If another cannot start, process that
    // slice locally. Avoid a second large merge buffer for deep windows.
    let mut scores = if workers > 1 && rows.len() >= 65_536 && limit <= rows.len() / workers {
        std::thread::scope(|scope| {
            let mut parts = rows.chunks(rows.len().div_ceil(workers));
            let first = parts.next()?;
            let score = &score;
            let jobs: Vec<_> = parts
                .map(|slice| {
                    let job =
                        new_worker().and_then(|b| b.spawn_scoped(scope, move || score(slice)).ok());
                    (slice, job)
                })
                .collect();
            let mut selected = score(first);
            for (slice, job) in jobs {
                let partial = match job {
                    Some(handle) => handle.join().ok().flatten(),
                    None => score(slice),
                };
                match (&mut selected, partial) {
                    (Some(out), Some(batch)) => out.extend(batch),
                    _ => selected = None,
                }
            }
            let mut selected = selected?;
            retain_best(&mut selected, limit);
            Some(selected)
        })?
    } else {
        score(rows)?
    };
    scores.sort_unstable_by(compare);
    Some(scores)
}

#[cfg(test)]
mod tests {
    use super::super::{push_string, quantize_vector, quantized_row_bytes, Entries};
    use super::*;
    use std::thread::Builder;

    fn fixture(n: usize, dimension: usize) -> VectorCache {
        let mut bytes = Vec::new();
        let row_bytes = quantized_row_bytes(dimension);
        for i in 0..n {
            push_string(&mut bytes, &format!("row-{}", n - i)).unwrap();
            bytes.extend_from_slice(&[i as u8; 64]);
            let vals: Vec<_> = if i == 0 {
                vec![0.0; dimension]
            } else {
                (0..dimension)
                    .map(|j| ((17 * i + j) % 23) as f32 * 0.1 - 1.0)
                    .collect()
            };
            bytes.extend_from_slice(&quantize_vector(&vals));
        }
        VectorCache {
            generation_key: String::new(),
            projector_version: String::new(),
            dimension,
            units: n,
            entries: Entries::parse(&bytes, 0, n, row_bytes).unwrap(),
            bytes,
            row_bytes,
            deployment_key: String::new(),
            projection: std::sync::Mutex::new(None),
        }
    }

    #[test]
    fn temporary_and_resident_scores_match_for_even_odd_and_wide_rows() {
        for dim in [1, 7, 32, 127, 511, 512, 513, SCRATCH, SCRATCH + 1] {
            let mut cache = fixture(11, dim);
            let resident = Decoded::from_cache(&cache, false).unwrap();
            let quick = Decoded::from_cache(&cache, true).unwrap();
            assert!(matches!(resident, Decoded::Resident { .. }));
            assert_eq!(matches!(quick, Decoded::OneShot), dim <= SCRATCH);
            let mut scratch = [-9; SCRATCH];
            for q in [
                vec![0.0; dim],
                (0..dim).map(|i| (i % 7) as f32 - 3.0).collect::<Vec<_>>(),
            ] {
                let norm = q.iter().map(|v| v * v).sum::<f32>().sqrt();
                for &slot in cache.entries.by_key.iter().rev() {
                    let score = |view: &Decoded, scratch: &mut [i8; SCRATCH]| {
                        view.similarity(&cache, slot, scratch, &q, norm)
                    };
                    let bits = score(&quick, &mut scratch).to_bits();
                    assert_eq!(score(&resident, &mut scratch).to_bits(), bits);
                    let offset = cache.entries.rows[slot].offset;
                    let legacy = super::super::VectorRow::from_bytes(
                        &cache.bytes[offset..offset + cache.row_bytes],
                        dim,
                    )
                    .unwrap();
                    assert_eq!(legacy.similarity(&q, norm).to_bits(), bits);
                }
            }
            // A malformed scale invalidates the projection even if no
            // SQL row links to this slot or it would rank below the cut.
            for slot in [0, 5, 10] {
                let at = cache.entries.rows[slot].offset;
                let save = cache.bytes[at..at + 4].to_vec();
                for bad in [0.0f32, -1.0, f32::INFINITY, f32::NAN] {
                    cache.bytes[at..at + 4].copy_from_slice(&bad.to_le_bytes());
                    assert!(Decoded::from_cache(&cache, true).is_none());
                    assert!(Decoded::from_cache(&cache, false).is_none());
                }
                cache.bytes[at..at + 4].copy_from_slice(&save);
            }
        }
    }

    #[test]
    fn one_worker_unavailable_does_not_omit_or_duplicate_rows() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = std::cell::Cell::new(0usize);
        let rows: Vec<_> = (0..65_537)
            .map(|i| Record {
                rowid: i as i64,
                ordinal: i,
            })
            .collect();
        let touched: Vec<_> = rows.iter().map(|_| AtomicUsize::new(0)).collect();
        let winner = best(
            &rows,
            1,
            4,
            |r, _| {
                touched[r.ordinal].fetch_add(1, Ordering::Relaxed);
                if r.ordinal == 34_000 {
                    1.0
                } else {
                    0.0
                }
            },
            || {
                attempts.set(attempts.get() + 1);
                (attempts.get() != 2).then(Builder::new)
            },
        );
        assert_eq!(winner, Some(vec![(34_000, 34_000, 1.0)]));
        assert_eq!(attempts.get(), 3);
        assert!(touched.iter().all(|n| n.load(Ordering::Relaxed) == 1));
    }

    #[test]
    fn global_order_survives_uneven_slices_and_unavailable_workers() {
        let rows: Vec<_> = (0..65_539)
            .map(|i| Record {
                rowid: (65_539 - i) as i64,
                ordinal: (i * 29) % 8191,
            })
            .collect();
        let score = |r: &Record| (r.ordinal % 19) as f64 - 9.0;
        let mut all: Vec<_> = rows
            .iter()
            .map(|r| (r.rowid, r.ordinal, score(r)))
            .collect();
        all.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap()
                .then(a.1.cmp(&b.1))
                .then(a.0.cmp(&b.0))
        });
        for k in [0, 1, 97, 16_384, rows.len() + 1] {
            for n in [1, 2, 3, 4] {
                for available in [true, false] {
                    let result = best(
                        &rows,
                        k,
                        n,
                        |r, _| score(r),
                        || available.then(Builder::new),
                    )
                    .unwrap();
                    assert_eq!(result, all[..k.min(all.len())]);
                }
            }
        }
        assert!(best(&[], 1, 4, |r, _| score(r), || None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn invalid_score_in_any_slice_disables_the_whole_projection() {
        let rows: Vec<_> = (0..65_536)
            .map(|i| Record {
                rowid: i as i64,
                ordinal: i,
            })
            .collect();
        for slot in [0, 16_384, 32_769, 65_535] {
            for v in [f64::NAN, f64::INFINITY] {
                let score = |r: &Record| if r.ordinal == slot { v } else { 1.0 };
                assert!(best(&rows, 1, 4, |r, _| score(r), || Some(Builder::new())).is_none());
                assert!(best(&rows, 1, 4, |r, _| score(r), || None).is_none());
            }
        }
    }
}
