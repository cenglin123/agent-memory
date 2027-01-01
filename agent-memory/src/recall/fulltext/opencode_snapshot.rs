//! A migration owns one immutable read image. Its lifetime is bounded by the
//! build, not by the migration directory. Never persist unredacted host data in
//! a checkpoint. A writer is allowed to advance the WAL, not replace the file.
use super::{
    cost, failed, session_parts, sqlite_sidecar_path, BuildError, Connection, HostStamp, Path,
    PathBuf, SourceConfig,
};
use rusqlite::ffi;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

fn carrier(path: &Path) -> Result<String, BuildError> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        if crate::recall::host_instr::has_link_on_path(&sqlite_sidecar_path(path, suffix)) {
            return Err(BuildError::Unavailable("linked database carrier".into()));
        }
    }
    super::super::stamp::platform_file_stamp_full(path)
        .and_then(|stamp| {
            stamp
                .meta
                .identity
                .filter(|s| !s.is_empty())
                .or_else(|| stamp.unix_identity.map(|(dev, ino)| format!("{dev}:{ino}")))
        })
        .ok_or_else(|| BuildError::Unavailable("database identity unavailable".into()))
}

pub(super) struct Capture {
    path: PathBuf,
    identity: String,
    pub(super) stamp: Option<HostStamp>,
    pub(super) image: Option<Connection>,
    pub(super) prepared: Option<(Connection, i64)>,
}

pub(super) fn tail(db: &Connection) -> Result<i64, BuildError> {
    db.query_row(
        "SELECT COALESCE(MAX(rowid),0) FROM session_message",
        [],
        |r| r.get(0),
    )
    .map_err(failed)
}

impl Capture {
    /// A replacement at the same path or loss of the rowid horizon
    /// requires the staged, resumable route. Use the very same read view
    /// in the common incremental case, without an extra probe or race.
    pub(super) fn classify(
        &mut self,
        meta: &super::IndexMeta,
    ) -> Result<Option<&'static str>, BuildError> {
        if meta
            .watermark
            .pointer("/db_stamp/identity")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|prior| !prior.is_empty() && prior != self.id())
        {
            return Ok(Some("source_carrier_replaced"));
        }
        let Some(prior) = meta
            .watermark
            .get("max_rowid")
            .and_then(serde_json::Value::as_i64)
        else {
            return Ok(None);
        };
        let db = self.open(false)?;
        let last = tail(&db)?;
        if last < prior {
            cost::counter("index.opencode_regression_detected", 1);
            return Ok(Some("watermark_rowid_regression"));
        }
        self.prepared = Some((db, last));
        Ok(None)
    }

    pub(super) fn new(source: &SourceConfig) -> Result<Self, BuildError> {
        let path = super::super::freshness::opencode_db_path(source);
        Ok(Self {
            identity: carrier(&path)?,
            path,
            image: None,
            prepared: None,
            stamp: None,
        })
    }

    pub(super) fn verify(&self) -> Result<(), BuildError> {
        if self.identity != carrier(&self.path)? {
            return Err(BuildError::Failed("source_replaced_during_build".into()));
        }
        Ok(())
    }

    pub(super) fn pending(&self) -> bool {
        self.stamp.is_none() || self.stamp != HostStamp::read(&self.path)
    }

    pub(super) fn id(&self) -> &str {
        &self.identity
    }

    pub(super) fn open(&mut self, private: bool) -> Result<Connection, BuildError> {
        self.verify()?;
        // Sample *before* pinning the read version. A commit between samples
        // may cause an extra comparison, never an acknowledgement of a write
        // the reader could not see.
        let source =
            super::open_readonly(&self.path).map_err(|e| BuildError::Unavailable(e.message()))?;
        self.stamp = HostStamp::read(&self.path);
        source
            .execute_batch("BEGIN DEFERRED; SELECT count(*) FROM sqlite_schema;")
            .map_err(failed)?;
        self.verify()?;
        if private || self.image.is_some() {
            // Comparing a very large source can itself hold a WAL read mark
            // for too long. Give the one catch-up pass the same bounded copy
            // as the initial build, after the old index was released.
            let _phase = cost::phase(if private {
                "index.opencode_initial_copy"
            } else {
                "index.opencode_catchup_copy"
            });
            // Do not pin a read mark throughout FTS construction, embedding,
            // validation, or a full replay after an interrupted install.
            let image = copy_pinned(&source, &self.path)?;
            source.execute_batch("ROLLBACK").map_err(failed)?;
            self.verify()?;
            Ok(image)
        } else {
            Ok(source)
        }
    }
}

// Only full upgrades allocate an anonymous image. Check the effective
// SQLite temporary volume, not the possibly unrelated index volume.
#[cfg(windows)]
fn reserve_image(bytes: u64) -> Result<(), BuildError> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let temp = std::env::temp_dir();
    let dir: Vec<_> = temp.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: dir is NUL-terminated and available is an aligned output.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            dir.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(BuildError::Failed(format!(
            "snapshot temp space check: {}",
            std::io::Error::last_os_error()
        )));
    }
    if bytes.saturating_add(128 * 1024 * 1024) > available {
        return Err(BuildError::Failed(format!(
            "disk full: need {bytes} bytes plus 128 MiB in the temporary directory"
        )));
    }
    Ok(())
}

// A nameless SQLite main database is managed by the VFS (delete on close,
// also on process death). It is never a reusable file or a source of authority.
// The explicit source read transaction is essential: without it every step of
// sqlite3_backup_step can restart from page one on an active WAL database.
fn copy_pinned(source: &Connection, path: &Path) -> Result<Connection, BuildError> {
    let _phase = cost::phase("index.opencode_snapshot");
    let image = Connection::open("").map_err(failed)?;
    image
        .execute_batch(
            "PRAGMA cache_size=-32768; PRAGMA temp_store=MEMORY; PRAGMA synchronous=OFF;",
        )
        .map_err(failed)?;
    let page_size: i64 = source
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(failed)?;
    #[cfg(windows)]
    {
        let pages: i64 = source
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(failed)?;
        reserve_image((pages as u64).saturating_mul(page_size as u64))?;
    }
    let wal = sqlite_sidecar_path(path, "-wal");
    let wal_len = || std::fs::metadata(&wal).map(|m| m.len()).unwrap_or_default();
    let initial = wal_len();
    let start = Instant::now();
    let mut copied = 0;
    let mut max_wal = initial;
    // SAFETY: source and image are different connections, live for all calls.
    // No other destination API runs between init and exactly one finish. All
    // early exits from this loop go through finish, including busy and I/O.
    let handle = unsafe {
        ffi::sqlite3_backup_init(
            image.handle(),
            c"main".as_ptr(),
            source.handle(),
            c"main".as_ptr(),
        )
    };
    if handle.is_null() {
        return Err(BuildError::Failed("snapshot initialization failed".into()));
    }
    let status = loop {
        let rc = unsafe { ffi::sqlite3_backup_step(handle, 1024) };
        let pages = unsafe { ffi::sqlite3_backup_pagecount(handle) };
        let remaining = unsafe { ffi::sqlite3_backup_remaining(handle) };
        max_wal = max_wal.max(wal_len());
        let done = pages.saturating_sub(remaining).max(0);
        if done < copied {
            break Err("snapshot lost its pinned read transaction".to_string());
        }
        copied = done;
        match rc {
            ffi::SQLITE_DONE => break Ok(()),
            ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(25))
            }
            ffi::SQLITE_OK => (),
            _ => break Err(format!("snapshot copy: {}", ffi::Error::new(rc))),
        }
        if max_wal.saturating_sub(initial) > 1024 * 1024 * 1024
            || start.elapsed() > Duration::from_secs(300)
        {
            break Err("snapshot exceeded its WAL or time bound".to_string());
        }
    };
    let finished = unsafe { ffi::sqlite3_backup_finish(handle) };
    cost::counter(
        "index.opencode_snapshot_bytes",
        copied as u64 * page_size as u64,
    );
    cost::counter(
        "index.opencode_snapshot_wal_growth",
        max_wal.saturating_sub(initial),
    );
    status.map_err(BuildError::Failed)?;
    if finished != ffi::SQLITE_OK {
        return Err(BuildError::Failed(format!(
            "snapshot finish: {}",
            ffi::Error::new(finished)
        )));
    }
    Ok(image)
}

type Key = (String, String);

// A content comparison, not a timestamp replay. Walk both rowid b-trees
// sequentially. Include both owners when a row moves. The only keys retained
// are those requiring a targeted read or a live-only deletion.
pub(super) fn changes(old: &Connection, new: &Connection) -> Result<BTreeSet<Key>, BuildError> {
    let _phase = cost::phase("index.opencode_compare");
    if session_parts::available(old).map_err(failed)?
        != session_parts::available(new).map_err(failed)?
    {
        return Err(BuildError::Failed("source_schema_changed".into()));
    }
    let mut keys = BTreeSet::new();
    compare(old, new, "session_message", "id", &mut keys).map_err(failed)?;
    if session_parts::available(old).map_err(failed)? {
        compare(old, new, "session_part", "message_id", &mut keys).map_err(failed)?;
    }
    cost::counter("index.opencode_delta_messages", keys.len() as u64);
    Ok(keys)
}

fn compare(
    old: &Connection,
    new: &Connection,
    table: &str,
    key: &str,
    changed: &mut BTreeSet<Key>,
) -> rusqlite::Result<()> {
    let sql = format!("SELECT rowid, session_id, {key}, * FROM {table} ORDER BY rowid");
    let mut a = old.prepare(&sql)?;
    let mut b = new.prepare(&sql)?;
    if !a.column_names().eq(b.column_names()) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let fields = a.column_count();
    let mut a = a.query([])?;
    let mut b = b.query([])?;
    let mut left = a.next()?;
    let mut right = b.next()?;
    let mut visited = 0;
    while left.is_some() || right.is_some() {
        let id1 = left.map(|r| r.get::<_, i64>(0)).transpose()?;
        let id2 = right.map(|r| r.get::<_, i64>(0)).transpose()?;
        let take1 = id2.is_none() || (id1.is_some() && id1 <= id2);
        let take2 = id1.is_none() || (id2.is_some() && id2 <= id1);
        let mut different = id1 != id2;
        if !different {
            if let (Some(x), Some(y)) = (left, right) {
                for i in 3..fields {
                    if x.get_ref(i)? != y.get_ref(i)? {
                        different = true;
                        break;
                    }
                }
            }
        }
        if different {
            for row in [left.filter(|_| take1), right.filter(|_| take2)]
                .into_iter()
                .flatten()
            {
                changed.insert((row.get(1)?, row.get(2)?));
            }
        }
        if take1 {
            left = a.next()?;
            visited += 1;
        }
        if take2 {
            right = b.next()?;
            visited += 1;
        }
    }
    cost::counter("index.opencode_comparison_rows", visited);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_delta(
    old: &Connection,
    new: &Connection,
    columns: Option<super::PartsSource<'_>>,
    sessions: &std::collections::BTreeMap<String, super::SessionRow>,
    source: &SourceConfig,
    rel: &str,
    ts_column: &str,
    writer: &mut super::Writer<'_>,
    oversize: &mut BTreeSet<super::OversizeRow>,
    labels: &[String],
    removed: &[String],
) -> Result<(u64, u64, u64, i64), BuildError> {
    use super::{project_opencode_buffer, OversizeRow};
    use rusqlite::OptionalExtension;
    let mut keys = changes(old, new)?;
    // If a dangling row acquires a parent, it can now become visible. A title
    // or parent change affects every message in that session, not the rest.
    let mut changed = labels
        .iter()
        .chain(removed)
        .cloned()
        .collect::<BTreeSet<_>>();
    let old_ids = old
        .prepare("SELECT id FROM session_v2")
        .and_then(|mut q| {
            q.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<BTreeSet<_>>>()
        })
        .map_err(failed)?;
    changed.extend(sessions.keys().filter(|id| !old_ids.contains(*id)).cloned());
    for db in [old, new] {
        let mut q = db
            .prepare("SELECT id FROM session_message WHERE session_id=?1")
            .map_err(failed)?;
        for sid in &changed {
            let mut rows = q.query([sid]).map_err(failed)?;
            while let Some(row) = rows.next().map_err(failed)? {
                keys.insert((sid.clone(), row.get(0).map_err(failed)?));
            }
        }
    }
    let affected = keys
        .iter()
        .map(|k| k.0.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let count = keys.len();
    let mut removed = 0;
    let sql = format!(
        "SELECT time_created, {}, type, {} FROM session_message WHERE id=?1 AND session_id=?2",
        payload(),
        super::seq_expr(new)
    );
    let mut query = new.prepare(&sql).map_err(failed)?;
    for (session_id, message_id) in keys {
        let key = OversizeRow {
            session_id: session_id.clone(),
            message_id: message_id.clone(),
        };
        oversize.remove(&key);
        let row = query
            .query_row([&message_id, &session_id], |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                ))
            })
            .optional()
            .map_err(failed)?;
        if let Some((created, size, data, kind, seq)) =
            row.filter(|_| sessions.contains_key(&session_id))
        {
            if size as u64 > crate::recall::port::sqlite_v2::MAX_ROW_BYTES {
                oversize.insert(key);
            } else if let Some(data) = data {
                cost::counter("index.opencode_host_rows_read", 1);
                project_opencode_buffer(
                    columns,
                    source,
                    sessions,
                    rel,
                    vec![(
                        message_id,
                        session_id,
                        created,
                        data.into_bytes(),
                        kind,
                        seq,
                    )],
                    writer,
                )?;
                continue;
            }
        }
        removed += writer
            .prune_message(&session_id, &message_id, &[])
            .map_err(failed)?;
    }
    // Edits can remove the previous maximum; do not inherit that clock.
    let max_ts = new
        .query_row(
            &format!("SELECT COALESCE(MAX({ts_column}),0) FROM session_message"),
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    cost::counter("index.opencode_delta_owners", count as u64);
    Ok((affected as u64, count as u64, removed, max_ts))
}

// The checkpoint receipt protects the projected FTS rows. This second witness
// protects the exact input prefix, including null/skipped messages, labels and
// out-of-line parts. Appends, session housekeeping and WAL resets do not force
// a new projection. An edited prefix goes through the normal checked row reuse.
pub(super) struct Prefix<'a> {
    sessions: &'a std::collections::BTreeMap<String, super::SessionRow>,
    parts: Option<super::PartsSource<'a>>,
    digest: sha2::Sha256,
}

impl<'a> Prefix<'a> {
    pub(super) fn new(
        sessions: &'a std::collections::BTreeMap<String, super::SessionRow>,
        parts: Option<super::PartsSource<'a>>,
    ) -> Self {
        Self {
            sessions,
            parts,
            digest: Default::default(),
        }
    }

    pub(super) fn hex(&self) -> String {
        use sha2::Digest;
        crate::recall::hash::hex_lookup(&self.digest.clone().finalize())
    }

    pub(super) fn observe(&mut self, row: &rusqlite::Row<'_>) -> rusqlite::Result<()> {
        use rusqlite::types::ValueRef;
        use sha2::Digest;
        fn bytes(h: &mut sha2::Sha256, v: &[u8]) {
            h.update((v.len() as u64).to_le_bytes());
            h.update(v);
        }
        let h = &mut self.digest;
        for i in 0..9 {
            match row.get_ref(i)? {
                ValueRef::Null => h.update([0]),
                ValueRef::Integer(v) => {
                    h.update([1]);
                    h.update(v.to_le_bytes());
                }
                ValueRef::Real(v) => {
                    h.update([2]);
                    h.update(v.to_le_bytes());
                }
                ValueRef::Text(v) => {
                    h.update([3]);
                    bytes(h, v);
                }
                ValueRef::Blob(v) => {
                    h.update([4]);
                    bytes(h, v);
                }
            }
        }
        let sid = row
            .get_ref(1)?
            .as_str()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let mid = row
            .get_ref(0)?
            .as_str()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        if let Some(session) = self.sessions.get(sid) {
            h.update([1]);
            bytes(h, session.title.as_bytes());
            bytes(h, session.session_kind.as_bytes());
        } else {
            h.update([0]);
        }
        if let Some(parts) = self.parts {
            session_parts::visit_message(
                parts.db,
                parts.columns,
                sid,
                mid,
                session_parts::Policy::All,
                |p| {
                    h.update([1]);
                    h.update(p.ordinal.to_le_bytes());
                    bytes(h, p.part_type.as_bytes());
                    h.update([u8::from(p.call_id.is_some())]);
                    bytes(h, p.call_id.as_deref().unwrap_or("").as_bytes());
                    h.update(p.time_created.to_le_bytes());
                    h.update(p.time_updated.to_le_bytes());
                    bytes(h, &p.bytes);
                    true
                },
            )?;
        }
        h.update([0]);
        Ok(())
    }

    pub(super) fn verify(
        &mut self,
        db: &Connection,
        ts: &str,
        raw: &serde_json::Value,
    ) -> Result<bool, BuildError> {
        let Ok(saved) = serde_json::from_value::<super::OpencodeProgress>(raw.clone()) else {
            return Ok(false);
        };
        let _phase = cost::phase("index.opencode_validate_input");
        let mut statement = db
            .prepare(&scan_sql(db, ts, "WHERE rowid <= ?1"))
            .map_err(failed)?;
        let mut rows = statement.query([saved.rowid]).map_err(failed)?;
        let mut count = 0;
        while let Some(row) = rows.next().map_err(failed)? {
            self.observe(row).map_err(failed)?;
            count += 1;
        }
        cost::counter("index.opencode_prefix_rows_verified", count);
        if count != saved.rows || self.hex() != saved.input {
            self.digest = Default::default();
            cost::counter("index.opencode_prefix_changed", 1);
            return Ok(false);
        }
        Ok(true)
    }
}

// SQLite length(TEXT) counts characters (and stops at NUL). The input and
// delivery paths have the same byte ceiling, including on a resumed prefix.
pub(super) fn payload() -> String {
    format!(
        "length(CAST(data AS BLOB)), CASE WHEN length(CAST(data AS BLOB)) <= {} THEN data END",
        crate::recall::port::sqlite_v2::MAX_ROW_BYTES
    )
}

pub(super) fn scan_sql(db: &Connection, ts: &str, filter: &str) -> String {
    format!("SELECT id, session_id, time_created, {}, type, {ts}, {}, rowid FROM session_message {filter} ORDER BY rowid",payload(),super::seq_expr(db))
}
