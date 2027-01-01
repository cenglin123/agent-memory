//! Private restartable projection. A scratch database never authorizes a
//! lookup. Only a current provider pass can add a row to the verified set.
use super::super::{sanitize_source_id, source_dir, LIVE_DIR};
use super::{
    cost, is_conversation_unit, json, params, sha256_hex, sqlite_sidecar_path, BuildError,
    Connection, Path, SourceConfig, Unit, Writer, INDEX_SCHEMA_VERSION,
};
use crate::cache_store::{verify_contained_file, write_atomic, CacheContainmentError};
use rusqlite::OptionalExtension;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs::{self, File},
    path::PathBuf,
};

#[path = "migration/jsonl.rs"]
pub(super) mod jsonl;

const PROGRESS: &str = "migration-progress.json";
const UNITS: u64 = 4096;
const BYTES: usize = 16 * 1024 * 1024;

fn checked_file(root: &Path, path: &Path) -> Result<bool, String> {
    match verify_contained_file(path, root) {
        Ok(()) => {
            let f = File::open(path).map_err(|e| e.to_string())?;
            if !crate::session_export::is_single_link_file(&f) {
                return Err("linked migration file".into());
            }
            Ok(true)
        }
        Err(CacheContainmentError::NotFound) => Ok(false),
        Err(e) => Err(format!("migration containment: {e:?}")),
    }
}

// An interrupted pre-checkpoint writer can leave a hot rollback journal. Let
// SQLite recover it before reading a seed or replacing the database name.
pub(super) fn recover(root: &Path, path: &Path) -> Result<(), String> {
    let journal = sqlite_sidecar_path(path, "-journal");
    if !checked_file(root, &journal)? {
        return Ok(());
    }
    if !checked_file(root, path)? {
        return Err("orphaned rollback journal".into());
    }
    for suffix in ["-wal", "-shm"] {
        if checked_file(root, &sqlite_sidecar_path(path, suffix))? {
            return Err("mixed journal modes during recovery".into());
        }
    }
    let _timer = cost::phase("index.sqlite_recovery");
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    db.execute_batch("PRAGMA schema_version;")
        .map_err(|e| e.to_string())?;
    // Opening a cold (e.g. zero-length) rollback journal does not remove
    // it. Never unlink a live writer's journal. With an exclusive lock,
    // let SQLite itself perform an ordinary rollback-journal transaction.
    if checked_file(root, &journal)? {
        db.execute_batch("BEGIN EXCLUSIVE")
            .map_err(|e| e.to_string())?;
        let version: i64 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(|e| e.to_string())?;
        db.pragma_update(None, "user_version", version)
            .map_err(|e| e.to_string())?;
        db.execute_batch("COMMIT").map_err(|e| e.to_string())?;
    }
    drop(db);
    if checked_file(root, &journal)? {
        return Err("rollback journal is still active".into());
    }
    Ok(())
}

type Recovered = (serde_json::Value, HashSet<i64>, u64, u64, String);

// Revalidate checkpointed identities against actual staged values, including
// locators, masking metadata and FTS content. The host rows need not be
// reparsed. This checksum detects corruption; permission still comes from
// the current source inventory and policy, never from the checksum.
fn hash_rows(db: &Connection, ids: &[i64], previous: &str) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(previous.as_bytes());
    let mut st = db.prepare_cached(
        "SELECT d.rowid,d.*,u.*,c.* FROM doc_keys d JOIN units u ON u.rowid=d.rowid
         LEFT JOIN conversation_units c ON d.rowid=c.rowid WHERE d.rowid=?1 AND d.origin='live'",
    )?;
    let columns = st.column_count();
    for id in ids {
        st.query_row([id], |r| {
            for i in 0..columns {
                match r.get_ref(i)? {
                    ValueRef::Null => hash.update([0]),
                    ValueRef::Integer(n) => {
                        hash.update([1]);
                        hash.update(n.to_le_bytes());
                    }
                    ValueRef::Real(n) => {
                        hash.update([2]);
                        hash.update(n.to_le_bytes());
                    }
                    v @ (ValueRef::Text(b) | ValueRef::Blob(b)) => {
                        hash.update([if matches!(v, ValueRef::Text(_)) { 3 } else { 4 }]);
                        hash.update((b.len() as u64).to_le_bytes());
                        hash.update(b);
                    }
                }
            }
            Ok(())
        })?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

// Strip transient receipts from a published index. Until publication the
// staged copy remains resumable even if Windows refuses the rename. None
// of these fields are authoritative query metadata; the next normal meta
// write also clears them if the process dies just after the switch.
pub(super) fn clear_published(path: &Path) -> Result<(), String> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    db.execute("DELETE FROM meta WHERE key GLOB 'migration_*'", [])
        .map_err(|e| format!("cleanup migration metadata: {e}"))?;
    Ok(())
}

// In a private generation interleaving each narrow row with the wide FTS
// insert scatters the metadata pages read by every vector identity check.
// Keep only masked metadata for one bounded group in the same transaction.
// This is not part of the durable cursor. All cursor hashes and commits use
// the real table, and a failed insert must abort the current transaction.
const GROUP_ROWS: usize = 1024;
const GROUP_BYTES: usize = 1024 * 1024;

struct Conversation {
    rowid: i64,
    text_sha256: String,
    session_id: String,
    message_id: Option<String>,
    ts: i64,
    role: &'static str,
    session_kind: &'static str,
    title: String,
}

#[derive(Default)]
struct Conversations {
    rows: std::collections::BTreeMap<String, Conversation>,
    string_bytes: usize,
}

impl Conversations {
    fn push(
        &mut self,
        db: &Connection,
        rowid: i64,
        key: &str,
        text_sha256: &str,
        unit: &Unit,
        title: &str,
    ) -> rusqlite::Result<()> {
        let message = unit.locator_message_id();
        let bytes = key.len()
            + text_sha256.len()
            + unit.session_id.len()
            + message.map_or(0, str::len)
            + title.len();
        if self.rows.len() >= GROUP_ROWS || self.string_bytes + bytes > GROUP_BYTES {
            self.flush(db)?;
        }
        if bytes > GROUP_BYTES {
            db.prepare_cached(super::INSERT_CONVERSATION)?
                .execute(params![
                    rowid,
                    key,
                    text_sha256,
                    unit.session_id,
                    message,
                    unit.timestamp_ms,
                    unit.role,
                    unit.session_kind,
                    title,
                ])?;
            return Ok(());
        }
        let row = Conversation {
            rowid,
            text_sha256: text_sha256.to_owned(),
            session_id: unit.session_id.clone(),
            message_id: message.map(str::to_owned),
            ts: unit.timestamp_ms,
            role: unit.role,
            session_kind: unit.session_kind,
            title: title.to_owned(),
        };
        if self.rows.insert(key.to_owned(), row).is_some() {
            // try_reuse must make earlier values visible before any replacement.
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.string_bytes += bytes;
        Ok(())
    }

    fn flush(&mut self, db: &Connection) -> rusqlite::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut statement = db.prepare_cached(super::INSERT_CONVERSATION)?;
        let mut entries: Vec<_> = self.rows.iter().collect();
        entries.sort_unstable_by_key(|(_, row)| row.rowid);
        for (key, row) in entries {
            statement.execute(params![
                row.rowid,
                key,
                row.text_sha256,
                row.session_id,
                row.message_id,
                row.ts,
                row.role,
                row.session_kind,
                row.title,
            ])?;
        }
        self.rows.clear();
        self.string_bytes = 0;
        Ok(())
    }
}

pub(super) struct Job {
    origin: Option<crate::recall::config::ConfigFile>,
    manual: Cell<bool>,
    last_commit: Cell<u64>,
    pending: RefCell<Vec<i64>>,
    conversations: RefCell<Conversations>,
    sequence: Cell<u64>,
    chain: RefCell<String>,
    root: PathBuf,
    source_id: String,
    scope: String,
    seeded: bool,
    resumed: u64,
    processed: Cell<u64>,
    reused: Cell<u64>,
    bytes: Cell<usize>,
    pub(super) seen: RefCell<HashSet<i64>>,
}
impl Job {
    pub(super) fn queue_conversation(
        &self,
        db: &Connection,
        rowid: i64,
        key: &str,
        text_sha256: &str,
        unit: &Unit,
        title: &str,
    ) -> rusqlite::Result<()> {
        self.conversations
            .borrow_mut()
            .push(db, rowid, key, text_sha256, unit, title)
    }

    pub(super) fn flush_conversations(&self, db: &Connection) -> rusqlite::Result<()> {
        self.conversations.borrow_mut().flush(db)
    }

    fn require_flushed(&self) -> Result<(), BuildError> {
        if !self.conversations.borrow().rows.is_empty() {
            return Err(BuildError::Failed(
                "private conversation rows not flushed".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn start(
        origin: Option<crate::recall::config::ConfigFile>,
        root: &Path,
        source: &SourceConfig,
        scratch: &Path,
        seed: Option<&Path>,
        intent: &str,
    ) -> Result<Self, String> {
        let _phase = cost::phase("index.stage");
        let component = sanitize_source_id(&source.source_id);
        crate::cache_store::verify_contained_dir(root, &[LIVE_DIR, &component])
            .map_err(|e| format!("{e:?}"))?;
        let marker = source_dir(root, &source.source_id).join(PROGRESS);
        let scope =
            sha256_hex(format!("job2|{INDEX_SCHEMA_VERSION}|{source:?}|{intent}").as_bytes());
        let mut job = Self {
            origin,
            manual: Cell::new(false),
            last_commit: Cell::new(0),
            pending: RefCell::default(),
            conversations: RefCell::default(),
            sequence: Cell::new(0),
            chain: RefCell::default(),
            root: root.into(),
            source_id: source.source_id.clone(),
            scope,
            seeded: false,
            resumed: 0,
            processed: Cell::new(0),
            reused: Cell::new(0),
            bytes: Cell::new(0),
            seen: RefCell::new(HashSet::new()),
        };
        // The rename and the pointer change are two separate durable writes.
        // Recover a private candidate left between them, never a live generation.
        // A pathname from the marker is never opened: derive it from the number.
        if !checked_file(root, scratch)? && checked_file(root, &marker)? {
            job.recover_unpublished(scratch, &marker)?;
        }
        let mut old = Vec::new();
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let p = sqlite_sidecar_path(scratch, suffix);
            if checked_file(root, &p)? {
                old.push(p);
            }
        }
        let eligible = checked_file(root, &marker)?
            && old.first().is_some_and(|f| f == scratch)
            && !old.iter().any(|p| {
                p.to_string_lossy().ends_with("-wal") || p.to_string_lossy().ends_with("-shm")
            });
        if eligible {
            // The marker is advisory. The committed receipt is inside the
            // same SQLite transaction as the rows and contains no user text.
            if let Ok((signature, processed, seeded)) = Self::receipt(scratch) {
                if signature == job.scope {
                    job.seeded = seeded;
                    job.resumed = processed;
                    job.progress("preparing")?;
                    return Ok(job);
                }
            }
        }
        for p in old.into_iter().rev() {
            match fs::remove_file(p) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.to_string()),
            }
        }
        job.progress("preparing")?;
        if let Some(path) = seed {
            let _copy = cost::phase("index.seed_copy");
            if !checked_file(root, path)? {
                return Err("source index disappeared".into());
            }
            for suffix in ["-journal", "-wal", "-shm"] {
                if checked_file(root, &sqlite_sidecar_path(path, suffix))? {
                    return Err("unclean legacy index".into());
                }
            }
            let mut input = File::open(path).map_err(|e| e.to_string())?;
            let mut out = File::options()
                .create_new(true)
                .write(true)
                .open(scratch)
                .map_err(|e| e.to_string())?;
            let len = input.metadata().map_err(|e| e.to_string())?.len();
            let mut buf = vec![0u8; 1024 * 1024];
            let mut copied = 0u64;
            loop {
                let got = std::io::Read::read(&mut input, &mut buf).map_err(|e| e.to_string())?;
                if got == 0 {
                    break;
                }
                std::io::Write::write_all(&mut out, &buf[..got]).map_err(|e| e.to_string())?;
                copied += got as u64;
            }
            if len != copied {
                return Err("incomplete seed copy".into());
            }
            out.sync_all().map_err(|e| e.to_string())?;
            cost::counter("index.seed_bytes", copied);
            job.seeded = true;
        }
        Ok(job)
    }

    fn receipt(path: &Path) -> rusqlite::Result<(String, u64, bool)> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.execute_batch("PRAGMA query_only=ON")?;
        let raw: String = db.query_row(
            "SELECT value FROM meta WHERE key='migration_receipt'",
            [],
            |r| r.get(0),
        )?;
        let receipt = serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let check: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(receipt)
    }

    fn recover_unpublished(&self, scratch: &Path, marker: &Path) -> Result<(), String> {
        use super::super::{current_index_pointer, generation_index_path};
        let f = File::open(marker).map_err(|e| e.to_string())?;
        let Ok(data) =
            serde_json::from_reader::<_, serde_json::Value>(std::io::Read::take(f, 4096))
        else {
            return Ok(());
        };
        let Some(n) = data["candidate"].as_u64().filter(|n| *n >= 2) else {
            return Ok(());
        };
        if data["phase"] != "publishing" || data["source_id"] != self.source_id {
            return Ok(());
        }
        let path = generation_index_path(&self.root, &self.source_id, n);
        let Ok(active) = current_index_pointer(&self.root, &self.source_id) else {
            return Ok(());
        };
        if active.is_some_and(|p| {
            p.generation >= n
                || path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(&p.file))
        }) {
            return Ok(());
        }
        if !checked_file(&self.root, &path)? {
            return Ok(());
        }
        for suffix in ["-journal", "-wal", "-shm"] {
            if checked_file(&self.root, &sqlite_sidecar_path(&path, suffix))?
                || checked_file(&self.root, &sqlite_sidecar_path(scratch, suffix))?
            {
                return Err("pending migration has unexpected sidecars".into());
            }
        }
        if Self::receipt(&path).is_ok_and(|(scope, _, _)| scope == self.scope) {
            // start() checks the receipt again. restore() revalidates the
            // source fingerprint and committed row chain before any reuse.
            fs::rename(path, scratch).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(super) fn progress(&self, phase: &str) -> Result<(), String> {
        self.record_progress(phase, None)
    }

    pub(super) fn publishing(&self, generation: u64) -> Result<(), String> {
        self.record_progress("publishing", Some(generation))
    }

    fn record_progress(&self, phase: &str, generation: Option<u64>) -> Result<(), String> {
        let component = sanitize_source_id(&self.source_id);
        let value = json!({"source_id":self.source_id,"pid":std::process::id(),"phase":phase,
            "candidate":generation,
            "processed":self.processed.get(),"reused":self.reused.get(),"resumed":self.resumed,
            "updated_at_ms":super::super::now_ms()});
        write_atomic(
            &self.root,
            &[LIVE_DIR, &component, PROGRESS],
            value.to_string().as_bytes(),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// All callers first establish a complete physical snapshot. A changed
    /// identity or a bad cursor costs a fresh projection, never permission to
    /// trust old data. Cursor batches name only previously checked live rows.
    pub(super) fn restore(
        &self,
        db: &Connection,
        fingerprint: &str,
    ) -> Result<Option<serde_json::Value>, BuildError> {
        self.restore_checked(db, fingerprint, |_| Ok(true))
    }

    pub(super) fn restore_checked(
        &self,
        db: &Connection,
        fingerprint: &str,
        verify: impl FnOnce(&serde_json::Value) -> Result<bool, BuildError>,
    ) -> Result<Option<serde_json::Value>, BuildError> {
        self.require_flushed()?;
        self.manual.set(true);
        let restored = if self.resumed > 0 {
            match self.recover_cursor(db, fingerprint) {
                Ok(entry) if verify(&entry.0)? => Some(entry),
                _ => None,
            }
        } else {
            None
        };
        if let Some((cursor, seen, processed, sequence, chain)) = restored {
            self.seen.replace(seen);
            self.reused.set(processed);
            self.processed.set(processed);
            self.sequence.set(sequence);
            self.chain.replace(chain);
            self.last_commit.set(processed);
            cost::counter("index.resumed_units", processed);
            self.progress("projecting").map_err(BuildError::Failed)?;
            Ok(Some(cursor))
        } else {
            db.execute("DELETE FROM meta WHERE key GLOB 'migration_*'", [])
                .map_err(|err| BuildError::Failed(format!("reset private cursor: {err}")))?;
            Ok(None)
        }
    }

    fn recover_cursor(&self, db: &Connection, fp: &str) -> rusqlite::Result<Recovered> {
        let _phase = cost::phase("index.validate_cursor");
        let bad = || rusqlite::Error::InvalidQuery;
        let raw: String = db.query_row(
            "SELECT value FROM meta WHERE key='migration_cursor'",
            [],
            |r| r.get(0),
        )?;
        let (scope, stamp, count, sequences, cursor, expected): (
            String,
            String,
            u64,
            u64,
            serde_json::Value,
            String,
        ) = serde_json::from_str(&raw).map_err(|_| bad())?;
        if scope != self.scope || stamp != fp || count > self.resumed || sequences == 0 {
            return Err(bad());
        }
        let mut seen = HashSet::new();
        let mut chain = String::new();
        let mut total = 0u64;
        let mut st = db
            .prepare("SELECT key,value FROM meta WHERE key GLOB 'migration_rows_*' ORDER BY key")?;
        let mut batches = st.query([])?;
        let mut seq = 0;
        while let Some(row) = batches.next()? {
            seq += 1;
            if row.get::<_, String>(0)? != format!("migration_rows_{seq:016x}") {
                return Err(bad());
            }
            let ids: Vec<i64> =
                serde_json::from_str(&row.get::<_, String>(1)?).map_err(|_| bad())?;
            total += ids.len() as u64;
            if total > count {
                return Err(bad());
            }
            chain = hash_rows(db, &ids, &chain)?;
            seen.extend(ids);
        }
        if seq != sequences
            || total != count
            || self.seal_cursor(fp, count, seq, &cursor, &chain) != expected
        {
            return Err(bad());
        }
        Ok((cursor, seen, count, seq, chain))
    }

    fn seal_cursor(
        &self,
        fp: &str,
        count: u64,
        seq: u64,
        cursor: &serde_json::Value,
        chain: &str,
    ) -> String {
        sha256_hex(
            json!([self.scope, fp, count, seq, cursor, chain])
                .to_string()
                .as_bytes(),
        )
    }

    pub(super) fn forget(&self, rows: &[(i64, String)]) {
        let mut seen = self.seen.borrow_mut();
        let mut touched = false;
        for (id, _) in rows {
            touched |= seen.remove(id);
        }
        if touched && self.manual.get() {
            // A failed (possibly compressed) carrier discarded this partial
            // batch. Never attest to row ids removed before the checkpoint.
            let mut pending = self.pending.borrow_mut();
            let old = pending.len();
            pending.retain(|id| seen.contains(id));
            let n = self
                .processed
                .get()
                .saturating_sub((old - pending.len()) as u64);
            self.processed.set(n);
            self.reused.set(self.reused.get().min(n));
        }
    }

    pub(super) fn due(&self) -> bool {
        self.processed.get().saturating_sub(self.last_commit.get()) >= UNITS
            || self.bytes.get() >= BYTES
    }

    pub(super) fn checkpoint(
        &self,
        db: &Connection,
        fp: &str,
        cursor: &serde_json::Value,
    ) -> Result<(), BuildError> {
        if self
            .origin
            .as_ref()
            .is_some_and(|file| !file.still_current())
        {
            return Err(BuildError::Failed("configuration_changed".into()));
        }
        let _phase = cost::phase("index.save_cursor");
        let save = || -> rusqlite::Result<()> {
            self.flush_conversations(db)?;
            let ids = self.pending.take();
            if ids.is_empty() && self.sequence.get() == 0 {
                return Ok(());
            }
            let chain = hash_rows(db, &ids, &self.chain.borrow())?;
            let seq = self.sequence.get() + 1;
            let count = self.processed.get();
            let seal = self.seal_cursor(fp, count, seq, cursor, &chain);
            db.execute(
                "INSERT INTO meta(key,value) VALUES(?1,?2)",
                params![format!("migration_rows_{seq:016x}"), json!(ids).to_string()],
            )?;
            db.execute(
                "INSERT OR REPLACE INTO meta(key,value) VALUES('migration_cursor',?1)",
                [json!([self.scope, fp, count, seq, cursor, seal]).to_string()],
            )?;
            self.sequence.set(seq);
            self.chain.replace(chain);
            self.commit(db)
        };
        save().map_err(|err| BuildError::Failed(format!("save private cursor: {err}")))
    }

    /// IndexMeta::store rewrites the whole meta table. Keep the last proven
    /// prefix available until the validated generation is ready to rename.
    pub(super) fn preserve(db: &Connection) -> Result<(), BuildError> {
        db.execute_batch(
            "CREATE TEMP TABLE saved_migration AS
            SELECT key,value FROM meta WHERE key GLOB 'migration_*'",
        )
        .map_err(|e| BuildError::Failed(format!("stage final snapshot: {e}")))
    }

    pub(super) fn seal(&self, db: &Connection) -> Result<(), BuildError> {
        self.require_flushed()?;
        db.execute_batch(
            "INSERT OR REPLACE INTO meta(key,value) SELECT key,value FROM temp.saved_migration;
            DROP TABLE temp.saved_migration;",
        )
        .and_then(|_| self.write_receipt(db))
        .map_err(|e| BuildError::Failed(format!("seal final snapshot: {e}")))
    }

    pub(super) fn reseal(&self, path: &Path) -> Result<(), BuildError> {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .and_then(|db| self.write_receipt(&db))
            .map_err(|e| BuildError::Failed(format!("seal catch-up: {e}")))
    }

    fn write_receipt(&self, db: &Connection) -> rusqlite::Result<()> {
        // Also guards intermediate commits, final seal and catch-up reseal.
        if self
            .origin
            .as_ref()
            .is_some_and(|file| !file.still_current())
        {
            return Err(rusqlite::Error::ToSqlConversionFailure(
                std::io::Error::other("configuration_changed").into(),
            ));
        }
        db.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('migration_receipt',?1)",
            [json!([self.scope, self.processed.get(), self.seeded]).to_string()],
        )?;
        Ok(())
    }

    fn commit(&self, conn: &Connection) -> rusqlite::Result<()> {
        self.flush_conversations(conn)?;
        self.write_receipt(conn)?;
        self.last_commit.set(self.processed.get());
        // The outer Transaction owns the current (last, possibly incomplete)
        // batch. No query or reader resolves this path as an active generation.
        conn.execute_batch("COMMIT; BEGIN IMMEDIATE;")?;
        self.bytes.set(0);
        cost::counter("index.checkpoint_batches", 1);
        self.progress("projecting")
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(std::io::Error::other(e).into()))
    }

    pub(super) fn record(
        &self,
        conn: &Connection,
        rowid: i64,
        len: usize,
        reused: bool,
    ) -> rusqlite::Result<()> {
        self.seen.borrow_mut().insert(rowid);
        let n = self.processed.get() + 1;
        self.processed.set(n);
        self.bytes.set(self.bytes.get().saturating_add(len));
        if reused {
            self.reused.set(self.reused.get() + 1);
            cost::counter("index.verified_units", 1);
        }
        if self.manual.get() {
            self.pending.borrow_mut().push(rowid);
        } else if self.due() {
            self.commit(conn)?;
        }
        Ok(())
    }

    pub(super) fn all_reused(&self) -> bool {
        self.reused.get() == self.processed.get() && self.processed.get() > 0
    }

    pub(super) fn report(&self) -> serde_json::Value {
        json!({"processed":self.processed.get(),"reused":self.reused.get(),"resumed":self.resumed,"seeded":self.seeded})
    }
}

impl Writer<'_> {
    // A digest alone cannot authorize a row. Compare the new masked projection,
    // its exact locator, body and all lookup metadata, including the separate
    // conversation projection. A mismatch is replaced using the current unit.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_reuse(
        &mut self,
        unit: &Unit,
        key: &str,
        digest: &str,
        locator: &str,
        body: &str,
        title: &str,
        hits: i64,
    ) -> rusqlite::Result<bool> {
        let Some(job) = self.job else {
            return Ok(false);
        };
        if !job.seeded && job.resumed == 0 && self.inserted_rebuilt.insert(key.into()) {
            return Ok(false);
        }
        // A repeated key must see the earlier metadata, even within this batch.
        if job.conversations.borrow().rows.contains_key(key) {
            job.flush_conversations(self.conn)?;
        }
        let (text, input, output) = match unit.kind {
            super::UNIT_KIND_TOOL_INPUT => ("", body, ""),
            super::UNIT_KIND_TOOL_OUTPUT => ("", "", body),
            _ => (body, "", ""),
        };
        let hash = sha256_hex(text.as_bytes());
        let row: Option<(i64, bool)> = self
            .conn
            .prepare_cached(
                "SELECT d.rowid, (
                d.digest IS ?2 AND d.origin IS ?3 AND d.session_id IS ?4 AND d.message_id IS ?5
                AND d.rel_path IS ?6 AND d.ts IS ?7 AND d.kind IS ?8 AND d.message_type IS ?9
                AND d.part_type IS ?10 AND d.part_ordinal IS ?11 AND d.message_seq IS ?12
                AND d.agent IS ?13 AND d.model IS ?14 AND d.tool_name IS ?15 AND d.call_id IS ?16
                AND d.index_sha256 IS ?17 AND d.redacted_fields IS ?18 AND d.truncated IS ?19
                AND u.text IS ?20 AND u.tool_input IS ?21 AND u.tool_output IS ?22
                AND u.session_id IS ?4 AND u.message_id IS ?5 AND u.rel_path IS ?6 AND u.ts IS ?7
                AND u.kind IS ?8 AND u.origin IS ?3 AND u.title IS ?23 AND u.locator IS ?24
                AND u.role IS ?25 AND u.session_kind IS ?26 AND u.record_index IS ?27
                AND u.pointer IS ?28 AND u.range_len IS ?29 AND u.range_lines IS ?30
                AND u.range_sha256 IS ?31 AND u.row_sha256 IS ?32 AND u.source_id IS NULL
                AND CASE WHEN ?33 THEN c.doc_key IS ?1 AND c.text_sha256 IS ?17
                    AND c.session_id IS ?4 AND c.message_id IS ?5 AND c.ts IS ?7
                    AND c.role IS ?25 AND c.session_kind IS ?26 AND c.title IS ?23
                    ELSE c.rowid IS NULL END
            ) FROM doc_keys d LEFT JOIN units u ON u.rowid=d.rowid
                LEFT JOIN conversation_units c ON c.rowid=d.rowid WHERE d.doc_key=?1",
            )?
            .query_row(
                params![
                    key,
                    digest,
                    unit.origin,
                    unit.session_id,
                    unit.locator_message_id(),
                    unit.rel_path,
                    unit.timestamp_ms,
                    unit.kind,
                    unit.message_type,
                    unit.part_type,
                    unit.part_ordinal,
                    unit.message_seq,
                    unit.agent.as_deref().unwrap_or(""),
                    unit.model.as_deref().unwrap_or(""),
                    unit.tool_name.as_deref().unwrap_or(""),
                    unit.call_id.as_deref().unwrap_or(""),
                    hash,
                    hits,
                    unit.truncated,
                    text,
                    input,
                    output,
                    title,
                    locator,
                    unit.role,
                    unit.session_kind,
                    unit.locator.record_index.map(|n| n as i64),
                    unit.locator.pointer,
                    unit.range_len as i64,
                    unit.range_lines as i64,
                    unit.range_sha256,
                    unit.row_sha256,
                    is_conversation_unit(unit)
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((rowid, true)) => {
                job.record(self.conn, rowid, body.len(), true)?;
                Ok(true)
            }
            Some((id, false)) => {
                self.remove_rows(vec![(id, key.to_owned())])?;
                Ok(false)
            }
            None => Ok(false),
        }
    }

    pub(super) fn prune_private(&mut self, live_only: bool) -> Result<(), BuildError> {
        let Some(job) = self.job else { return Ok(()) };
        job.flush_conversations(self.conn)
            .map_err(|e| BuildError::Failed(format!("write private conversation rows: {e}")))?;
        job.manual.set(false);
        job.pending.borrow_mut().clear();
        let mut clean = || -> rusqlite::Result<()> {
            let mut stale = Vec::new();
            {
                let sql = if live_only {
                    "SELECT rowid,doc_key FROM doc_keys WHERE origin='live'"
                } else {
                    "SELECT rowid,doc_key FROM doc_keys"
                };
                let mut st = self.conn.prepare(sql)?;
                let verified = job.seen.borrow();
                let mut rows = st.query([])?;
                while let Some(row) = rows.next()? {
                    let id = row.get(0)?;
                    if !verified.contains(&id) {
                        stale.push((id, row.get(1)?));
                    }
                }
            }
            for chunk in stale.chunks(UNITS as usize) {
                self.remove_rows(chunk.to_vec())?;
                if chunk.len() == UNITS as usize {
                    job.commit(self.conn)?;
                }
            }
            if !live_only {
                // Orphan rows cannot be blessed by any source pass.
                let ok: bool = self.conn.query_row(
                    "SELECT
                     (SELECT COUNT(*) FROM units)=(SELECT COUNT(*) FROM doc_keys)
                     AND (SELECT COUNT(*) FROM doc_keys)=?1
                     AND NOT EXISTS (SELECT 1 FROM conversation_units c LEFT JOIN doc_keys d
                          ON d.doc_key=c.doc_key WHERE d.rowid IS NOT c.rowid)",
                    [job.seen.borrow().len() as i64],
                    |r| r.get(0),
                )?;
                if !ok {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                job.commit(self.conn)?;
            }
            Ok(())
        };
        clean().map_err(|e| BuildError::Failed(format!("migration verification failed: {e}")))
    }
}

#[cfg(test)]
mod conversation_tests {
    use super::*;
    use crate::recall::{
        config::RecallConfig,
        contract::{ROLE_TOOL, ROLE_USER, UNIT_KIND_TEXT, UNIT_KIND_TOOL_OUTPUT},
        fulltext::{create_schema, redact::Redactor},
    };

    fn database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        create_schema(&db).unwrap();
        db
    }

    fn job(root: &Path) -> Job {
        let cfg = RecallConfig::from_value(&json!({
            "version": 2, "domain":"default",
            "sources":[{"source_id":"fixture","kind":"codex","enabled":true,"root":root}],
            "source_order":["fixture"],
            "interpreter":{"kb":{"command":"C:/python.exe"}},
            "telemetry":{"enabled":false}
        }))
        .unwrap();
        let dir = source_dir(root, "fixture");
        fs::create_dir_all(&dir).unwrap();
        Job::start(
            None,
            root,
            &cfg.sources[0],
            &dir.join("fts.sqlite.tmp.0.39"),
            None,
            "test",
        )
        .unwrap()
    }

    fn note(i: usize) -> Unit {
        Unit {
            session_id: "s".into(),
            session_kind: "interactive",
            text: format!("sample {i}"),
            rel_path: format!("r{i}.jsonl"),
            origin: "live",
            role: ROLE_USER,
            kind: UNIT_KIND_TEXT,
            ..Default::default()
        }
    }

    fn count(db: &Connection) -> usize {
        db.query_row("SELECT count(*) FROM conversation_units", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
        .try_into()
        .unwrap()
    }

    #[test]
    fn bounded_groups_and_no_missing_tail() {
        let db = database();
        let mut holder = Conversations::default();
        let u = note(0);
        for i in 1..=GROUP_ROWS + 1 {
            holder
                .push(&db, i as i64, &format!("k{i}"), "h", &u, "")
                .unwrap();
            if i >= GROUP_ROWS - 1 {
                assert_eq!(count(&db), if i > GROUP_ROWS { GROUP_ROWS } else { 0 });
            }
        }
        holder.flush(&db).unwrap();
        holder.flush(&db).unwrap();
        assert_eq!(count(&db), GROUP_ROWS + 1);
        let full = "x".repeat(GROUP_BYTES - 3);
        holder.push(&db, 2000, "a", "h", &u, &full).unwrap();
        assert_eq!(holder.string_bytes, GROUP_BYTES);
        holder.push(&db, 2001, "b", "h", &u, "").unwrap();
        assert_eq!(holder.string_bytes, 3);
        holder.push(&db, 2002, "cc", "h", &u, &full).unwrap();
        assert!(holder.rows.is_empty());
        assert_eq!(holder.string_bytes, 0);
        assert_eq!(count(&db), GROUP_ROWS + 4);
    }

    #[test]
    fn duplicate_edit_and_removal_precede_row_id_reuse() {
        let t = tempfile::tempdir().unwrap();
        let j = job(t.path());
        let db = database();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let r = Redactor::builtin();
        let mut w = Writer::new(&db, "fixture", &r);
        w.job = Some(&j);
        assert!(j
            .restore(&db, "original")
            .map_err(|e| e.message())
            .unwrap()
            .is_none());
        let mut u = note(1);
        w.insert(&u).unwrap();
        assert_eq!(count(&db), 0);
        assert!(j.require_flushed().is_err());
        w.insert(&u).unwrap();
        assert_eq!(count(&db), 1);
        assert_eq!(j.reused.get(), 1);
        u.text = "revision".to_owned();
        w.insert(&u).unwrap();
        w.insert(&note(2)).unwrap();
        w.remove_doc_key(&note(2).doc_key("fixture")).unwrap();
        w.insert(&note(3)).unwrap();
        j.checkpoint(&db, "original", &json!({"next":4}))
            .map_err(|e| e.message())
            .unwrap();
        assert_eq!(count(&db), 2);
        let mut statement = db
            .prepare(
                "SELECT c.doc_key, c.text_sha256, u.text FROM conversation_units c \
            JOIN units u ON u.rowid=c.rowid ORDER BY c.doc_key",
            )
            .unwrap();
        let check = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            check,
            [u, note(3)]
                .iter()
                .map(|n| (
                    n.doc_key("fixture"),
                    sha256_hex(n.text.as_bytes()),
                    n.text.clone()
                ))
                .collect::<Vec<_>>()
        );
        drop(statement);
        drop(w);
        let mut j = j;
        j.resumed = j.processed.get();
        assert_eq!(
            j.recover_cursor(&db, "original").unwrap().0,
            json!({"next":4})
        );
        db.execute("UPDATE conversation_units SET title='wrong'", [])
            .unwrap();
        assert!(j.recover_cursor(&db, "original").is_err());
    }

    #[test]
    fn non_conversation_can_commit_a_group_and_cleanup_writes_the_tail() {
        let t = tempfile::tempdir().unwrap();
        let j = job(t.path());
        let db = database();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let r = Redactor::builtin();
        let mut w = Writer::new(&db, "fixture", &r);
        w.job = Some(&j);
        w.insert(&note(1)).unwrap();
        j.bytes.set(BYTES - 1);
        w.insert(&Unit {
            role: ROLE_TOOL,
            kind: UNIT_KIND_TOOL_OUTPUT,
            ..note(2)
        })
        .unwrap();
        assert_eq!(count(&db), 1);
        assert_eq!(j.last_commit.get(), 2);
        w.insert(&note(3)).unwrap();
        w.prune_private(true).map_err(|e| e.message()).unwrap();
        assert_eq!(count(&db), 2);
        w.insert(&note(4)).unwrap();
        w.prune_private(false).map_err(|e| e.message()).unwrap();
        assert_eq!(count(&db), 3);
        assert!(j.require_flushed().is_ok());
    }

    #[test]
    fn same_location_can_leave_and_reenter_the_conversation_mirror() {
        use crate::recall::contract::{ROLE_ASSISTANT, ROLE_SYSTEM};
        let dir = tempfile::tempdir().unwrap();
        let j = job(dir.path());
        let db = database();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let r = Redactor::builtin();
        let mut w = Writer::new(&db, "fixture", &r);
        w.job = Some(&j);
        j.restore(&db, "role").map_err(|e| e.message()).unwrap();
        let mut row = note(5);
        let key = row.doc_key("fixture");
        w.insert(&row).unwrap();
        row.role = ROLE_SYSTEM;
        assert_eq!(row.doc_key("fixture"), key);
        w.insert(&row).unwrap();
        assert_eq!(count(&db), 0);
        row.role = ROLE_ASSISTANT;
        assert_eq!(row.doc_key("fixture"), key);
        w.insert(&row).unwrap();
        j.checkpoint(&db, "role", &json!(5))
            .map_err(|e| e.message())
            .unwrap();
        let result: (String,String,String)=db.query_row(
            "SELECT c.doc_key,c.role,u.role FROM conversation_units c JOIN units u ON u.rowid=c.rowid",
            [], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(result, (key, ROLE_ASSISTANT.into(), ROLE_ASSISTANT.into()));
        assert_eq!(count(&db), 1);
        drop(w);
        let mut j = j;
        j.resumed = j.processed.get();
        assert_eq!(j.recover_cursor(&db, "role").unwrap().0, json!(5));
    }

    #[test]
    fn rejected_group_cannot_move_the_checkpoint_or_complete_a_receipt() {
        let t = tempfile::tempdir().unwrap();
        let j = job(t.path());
        let db = database();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let r = Redactor::builtin();
        let mut w = Writer::new(&db, "fixture", &r);
        w.job = Some(&j);
        j.restore(&db, "same").map_err(|e| e.message()).unwrap();
        w.insert(&note(0)).unwrap();
        j.checkpoint(&db, "same", &json!(1))
            .map_err(|e| e.message())
            .unwrap();
        let allowed = |what: &str| {
            db.query_row("SELECT value FROM meta WHERE key=?1", [what], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
        };
        let previous = (allowed("migration_receipt"), allowed("migration_cursor"));
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_group BEFORE INSERT ON conversation_units
            WHEN NEW.rowid>2 BEGIN SELECT RAISE(ABORT,'denied'); END;",
        )
        .unwrap();
        w.insert(&note(1)).unwrap();
        w.insert(&note(2)).unwrap();
        assert!(j.checkpoint(&db, "same", &json!(3)).is_err());
        assert_eq!(j.pending.borrow().len(), 2);
        assert_eq!(j.last_commit.get(), 1);
        assert!(j.seal(&db).is_err());
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(count(&db), 1);
        assert_eq!(
            previous,
            (allowed("migration_receipt"), allowed("migration_cursor"))
        );
        let docs: i64 = db
            .query_row("SELECT count(*) FROM doc_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 1);
    }
}
