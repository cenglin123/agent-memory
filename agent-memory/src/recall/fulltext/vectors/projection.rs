//! Exact, bounded warm scan of an unrestricted full-text generation.
//! Shared only through the already verified resident vector cache. No text,
//! grants, answers, user filter or query is stored in this projection.
use super::super::{
    stamp::{platform_file_stamp_full, PlatformFileStamp},
    OpenedIndex,
};
use super::{VectorCache, VectorRow};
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
    vector: VectorRow,
}

pub(in crate::recall::fulltext) struct Projection {
    stamp: PlatformFileStamp,
    source: String,
    built_at: i64,
    rows: Vec<Record>,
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
        // Account for each decoded row and its allocator overhead. Large
        // deployments and exhausted budgets use the exact SQL path.
        let bytes = cache
            .units
            .saturating_mul(cache.dimension + std::mem::size_of::<Record>() + 32);
        let Some(budget) = Reservation::try_acquire(bytes) else {
            return Ok(None);
        };
        let mut new = Self {
            stamp,
            source: index.meta.source_id.clone(),
            built_at: index.meta.built_at_ms,
            rows: Vec::with_capacity(cache.units),
            eligible: false,
            stale: 0,
            _budget: budget,
        };
        let mut statement = index.conn.prepare(
            "SELECT rowid,doc_key,text_sha256,session_id,message_id FROM conversation_units",
        )?;
        let mut cursor = statement.query([])?;
        while let Some(row) = cursor.next()? {
            new.eligible = true;
            let key: String = row.get(1)?;
            let text: String = row.get(2)?;
            // Preserve the ordinary cursor's errors on malformed turn metadata,
            // including non-winners. Only current winners are read again.
            let _: String = row.get(3)?;
            let _: Option<String> = row.get(4)?;
            match cache.decoded(&key, &text) {
                Ok(Some((ordinal, vector))) => {
                    if new.rows.len() == cache.units {
                        return Ok(None);
                    }
                    new.rows.push(Record {
                        rowid: row.get(0)?,
                        ordinal,
                        vector,
                    })
                }
                Err(()) => new.stale += 1,
                Ok(None) => {}
            }
        }
        if identity(index).as_ref() != Some(&new.stamp) {
            return Ok(None);
        }
        let built = Arc::new(new);
        *resident = Some(built.clone());
        Ok(Some(built))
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
    if crate::mcp_runtime::McpRuntime::get().is_none() || !index.conn.is_autocommit() {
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
        let score = row.vector.similarity(query, norm);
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
