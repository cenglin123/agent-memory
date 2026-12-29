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

struct Decoded {
    values: Vec<i8>,
    scales: Vec<VectorScale>,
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
        let decode = || Decoded::from_cache(cache);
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
    fn from_cache(cache: &VectorCache) -> Option<Self> {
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
        Some(Self { values, scales })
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
    let mut scored = Vec::with_capacity(view.rows.len());
    for row in &view.rows {
        let slot = cache.entries.by_key[row.ordinal];
        let start = slot * cache.dimension;
        let values = &view.decoded.values[start..start + cache.dimension];
        let score = view.decoded.scales[slot].similarity(values, query, norm);
        if !score.is_finite() {
            return Ok(None);
        }
        scored.push((row.rowid, row.ordinal, score));
    }
    let cmp = |left: &(i64, usize, f64), right: &(i64, usize, f64)| {
        right
            .2
            .partial_cmp(&left.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.0.cmp(&right.0))
    };
    if scored.len() > limit {
        scored.select_nth_unstable_by(limit, cmp);
        scored.truncate(limit);
    }
    scored.sort_unstable_by(cmp);
    if identity(index).as_ref() != Some(&view.stamp) {
        return Ok(None);
    }
    Ok(Some((scored, view.stale, view.eligible)))
}
