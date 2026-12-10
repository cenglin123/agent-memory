//! Hermes session source (`hermes-sqlite-v1`), read-only.
//!
//! Layout: one SQLite `state.db` explicitly configured as `db` (the Hermes
//! home's `state.db`). Two tables matter, per the cc-switch hermes provider
//! schema and the S4.5 synthetic capture fixture:
//!
//! * `sessions(id TEXT PRIMARY KEY, cwd, title, started_at REAL,
//!   ended_at REAL, last_activity_at REAL)` — epoch **seconds**, REAL;
//! * `messages(id INTEGER PRIMARY KEY, session_id, role, content, …,
//!   timestamp REAL NOT NULL, active INTEGER DEFAULT 1, display_metadata)`.
//!
//! D (carrier observation): the search and readback paths open through
//! [`crate::recall::carrier`], read inside one `BEGIN DEFERRED` snapshot, and
//! compare the configured entry before/after the transaction with the handle
//! SQLite actually opened. The whole Hermes home is never walked.

use crate::recall::budget::Budget;
use crate::recall::carrier::{self, Carrier, IdentityVerdict, Signal, SignalSet};
use crate::recall::config::SourceConfig;
use crate::recall::contract::{
    codes, status, RANK_BASIS_LEXICAL_WINDOW, ROLE_ASSISTANT, ROLE_USER, SCHEMA_HERMES_SQLITE_V1,
    SCORE_KIND_NONE,
};
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::providers::{rank_hits, SourceHit, SourceOutcome};
use crate::recall::refs::{Fingerprint, HitRef, Locator};
use crate::recall::snapshot::Window;
use crate::recall::text::{fold_ascii, snippet};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

/// One projected message: the search/index/read unit.
pub(crate) struct HermesMessage {
    pub id: i64,
    pub role: &'static str,
    pub content: String,
    /// Milliseconds; `0` when the row's timestamp is missing.
    pub timestamp_ms: i64,
}

pub(crate) struct HermesSession {
    pub id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub last_activity_ms: Option<i64>,
}

// ---------------------------------------------------------------------------
// Legacy open path (index construction keeps sharing it until D-6)
// ---------------------------------------------------------------------------

/// Open the configured database read-only for the background index builder.
/// This is the pre-D entry point: it keeps its remap fallback so the builder's
/// behavior is unchanged in this slice.
pub(crate) fn open_db_legacy(
    source: &SourceConfig,
    read_root: &Path,
) -> Result<Connection, rusqlite::Error> {
    let mapped =
        crate::recall::read::remap_configured(read_root, &source.root, source.db.as_deref())
            .unwrap_or_else(|| source.db.clone().unwrap_or_default());
    if mapped.is_empty() {
        return Err(open_error("hermes source has no db path configured"));
    }
    let path = PathBuf::from(&mapped);
    if !path.is_file() {
        return Err(open_error(format!("hermes db is not a file: {mapped}")));
    }
    let conn = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(conn)
}

fn open_error(message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        Some(message.into()),
    )
}

pub(crate) fn db_error_code(error: &rusqlite::Error) -> &'static str {
    match error {
        rusqlite::Error::SqliteFailure(error, _) => match error.code {
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
                codes::DB_LOCKED
            }
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
                codes::DB_CORRUPT
            }
            _ => codes::DB_UNAVAILABLE,
        },
        _ => codes::DB_UNAVAILABLE,
    }
}

/// Database failure -> P2 signal with the original SQLite text preserved.
pub(crate) fn db_error_signal(error: &rusqlite::Error) -> Signal {
    let code = db_error_code(error);
    let reason = match code {
        codes::DB_CORRUPT => "db_corrupt",
        codes::DB_LOCKED => "db_locked",
        _ => "db_unavailable",
    };
    Signal::database(
        code,
        Some(reason),
        format!("hermes db query failed: {error}"),
    )
}

pub(crate) fn status_for_primary(signal: &Signal) -> &'static str {
    match signal.code {
        codes::SIDE_EFFECT_VIOLATION => status::ERROR,
        codes::DB_LOCKED => status::DEGRADED,
        codes::BUDGET_BYTES | codes::BUDGET_TIME | codes::BUDGET_ROWS => status::TRUNCATED,
        codes::DB_CORRUPT | codes::DB_UNAVAILABLE => status::UNAVAILABLE,
        _ => status::UNAVAILABLE,
    }
}

fn is_budget(code: &str) -> bool {
    matches!(
        code,
        codes::BUDGET_BYTES | codes::BUDGET_TIME | codes::BUDGET_ROWS
    )
}

// ---------------------------------------------------------------------------
// Budget tracker + cancellation (§4.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetStop {
    Rows,
    Bytes,
    Time,
}

impl BudgetStop {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            BudgetStop::Rows => codes::BUDGET_ROWS,
            BudgetStop::Bytes => codes::BUDGET_BYTES,
            BudgetStop::Time => codes::BUDGET_TIME,
        }
    }

    pub(crate) fn reason(&self) -> &'static str {
        match self {
            BudgetStop::Rows => "rows",
            BudgetStop::Bytes => "bytes",
            BudgetStop::Time => "time",
        }
    }
}

#[derive(Debug)]
pub(crate) enum ReaderStop {
    Budget(BudgetStop),
    Db(rusqlite::Error),
}

pub(crate) struct BudgetTracker {
    started: Instant,
    max_elapsed_ms: u64,
    max_bytes: u64,
    rows_cap: u64,
    rows: u64,
    bytes: u64,
    statement_id: Arc<AtomicU64>,
    long_sql: bool,
}

const LONG_SQL: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 60000000) \
                        SELECT count(*) + (SELECT count(*) FROM messages) FROM c";

impl BudgetTracker {
    pub(crate) fn new(budget: &Budget) -> Self {
        #[cfg(feature = "test-hooks")]
        let rows_cap = crate::recall::test_hooks::rows_cap().unwrap_or(budget.rows_cap);
        #[cfg(not(feature = "test-hooks"))]
        let rows_cap = budget.rows_cap;
        BudgetTracker {
            started: Instant::now(),
            max_elapsed_ms: budget.max_elapsed_ms_per_source,
            max_bytes: budget.max_bytes_per_source,
            rows_cap,
            rows: 0,
            bytes: 0,
            statement_id: Arc::new(AtomicU64::new(0)),
            long_sql: false,
        }
    }

    pub(crate) fn enable_long_sql(&mut self, enabled: bool) {
        self.long_sql = enabled;
    }

    pub(crate) fn watchdog_after(&self) -> std::time::Instant {
        self.started + std::time::Duration::from_millis(self.max_elapsed_ms.saturating_add(1000))
    }

    fn take_long_sql(&mut self) -> bool {
        if self.long_sql {
            self.long_sql = false;
            true
        } else {
            false
        }
    }

    #[allow(dead_code)]
    pub(crate) fn rows(&self) -> u64 {
        self.rows
    }

    #[allow(dead_code)]
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn next_statement(&mut self, statement: &'static str) {
        #[cfg(feature = "test-hooks")]
        {
            let id = crate::recall::test_hooks::next_statement_id(statement);
            self.statement_id.store(id, Ordering::SeqCst);
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = statement;
    }

    /// Rows and deadline are checked *before* every `next()`.
    pub(crate) fn pre_next(&self) -> Option<BudgetStop> {
        let elapsed = self.started.elapsed().as_millis() as u64;
        let stop = if self.rows >= self.rows_cap {
            Some(BudgetStop::Rows)
        } else if elapsed >= self.max_elapsed_ms {
            Some(BudgetStop::Time)
        } else {
            None
        };
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::record_checkpoint(
            self.statement_id.load(Ordering::SeqCst),
            "pre_next",
            elapsed,
            stop.is_some(),
        );
        stop
    }

    pub(crate) fn account_row(&mut self, bytes: u64) -> Option<BudgetStop> {
        self.rows += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes >= self.max_bytes {
            Some(BudgetStop::Bytes)
        } else {
            None
        }
    }
}

pub(crate) fn install_progress(conn: &mut Connection, tracker: &BudgetTracker) {
    #[cfg(feature = "test-hooks")]
    if crate::recall::test_hooks::disable_progress() {
        return;
    }
    let started = tracker.started;
    let max_elapsed_ms = tracker.max_elapsed_ms;
    let statement_id = tracker.statement_id.clone();
    let _ = conn.progress_handler(
        1000,
        Some(move || {
            let elapsed = started.elapsed().as_millis() as u64;
            let expired = elapsed >= max_elapsed_ms;
            #[cfg(feature = "test-hooks")]
            {
                let returned = expired || crate::recall::test_hooks::progress_cancel();
                crate::recall::test_hooks::record_checkpoint(
                    statement_id.load(Ordering::SeqCst),
                    "progress",
                    elapsed,
                    returned,
                );
                returned
            }
            #[cfg(not(feature = "test-hooks"))]
            {
                let _ = &statement_id;
                expired
            }
        }),
    );
}

pub(crate) fn remove_progress(conn: &mut Connection) {
    let _ = conn.progress_handler(0, None::<fn() -> bool>);
}

/// Test-only cross-process barrier: after O1/O2 are sampled, create `ready`
/// and wait for the parent to write `go` (which happens after it repoints the
/// configured entry). Release builds compile this to a no-op.
pub(crate) fn barrier_wait(carrier: &Carrier) -> Result<(), ()> {
    #[cfg(feature = "test-hooks")]
    {
        let Some(dir) = &carrier.test_barrier else {
            return Ok(());
        };
        let _ = crate::test_support::create_dir_all(dir);
        let _ = crate::test_support::write_file(dir.join("ready"), b"1");
        let go = dir.join("go");
        let started = Instant::now();
        while !go.is_file() {
            if started.elapsed() >= std::time::Duration::from_secs(15) {
                let _ = crate::test_support::write_file(dir.join("error"), b"barrier timeout");
                return Err(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = crate::test_support::write_file(dir.join("go_ack"), b"1");
        return Ok(());
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let _ = carrier;
        Ok(())
    }
}

/// Independent hard fallback: request `sqlite3_interrupt` at soft budget +
/// 1000 ms if the progress handler has not already stopped the statement.
/// The thread only holds the raw pointer while the connection is alive; `Drop`
/// joins it before the connection is closed (declared after `conn`).
pub(crate) struct InterruptWatchdog {
    stop: Option<std::sync::mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl InterruptWatchdog {
    pub(crate) fn arm(conn: &Connection, deadline: std::time::Instant) -> Self {
        let db = unsafe { conn.handle() } as usize;
        let (stop, wait) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            // Same absolute deadline as the soft budget: never restart the
            // clock inside the thread.
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if matches!(
                wait.recv_timeout(remaining),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                // SAFETY: the connection outlives this thread; `Drop` joins
                // before `conn` is dropped. FULLMUTEX permits the call.
                unsafe {
                    rusqlite::ffi::sqlite3_interrupt(db as *mut rusqlite::ffi::sqlite3);
                }
            }
        });
        InterruptWatchdog {
            stop: Some(stop),
            handle: Some(handle),
        }
    }
}

impl Drop for InterruptWatchdog {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_long_sql(conn: &Connection, tracker: &mut BudgetTracker) -> Option<ReaderStop> {
    tracker.next_statement("long_sql");
    if let Some(stop) = tracker.pre_next() {
        return Some(ReaderStop::Budget(stop));
    }
    match conn.query_row(LONG_SQL, [], |row| row.get::<_, i64>(0)) {
        Ok(_) => {
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::capture(
                "long_sql_result",
                json!({"ok": true, "interrupted": false}),
            );
            None
        }
        Err(error) if is_interrupt(&error) => {
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::capture(
                "long_sql_result",
                json!({"ok": false, "interrupted": true}),
            );
            Some(ReaderStop::Budget(BudgetStop::Time))
        }
        Err(error) => {
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::capture(
                "long_sql_result",
                json!({"ok": false, "interrupted": false, "error": error.to_string()}),
            );
            Some(ReaderStop::Db(error))
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming readers (no whole-session materialization)
// ---------------------------------------------------------------------------

const SESSIONS_SQL: &str = "SELECT id, title, cwd, COALESCE(last_activity_at, started_at) \
     FROM sessions ORDER BY COALESCE(last_activity_at, started_at, 0) DESC, id ASC";
const MESSAGES_SQL: &str = "SELECT id, role, content, timestamp, display_metadata FROM messages \
     WHERE session_id = ?1 AND active = 1 AND role IN ('user', 'assistant') \
       AND content IS NOT NULL AND content != '' \
     ORDER BY id ASC";
/// One bulk pass over every projected message of every session (the
/// incremental hermes build). The join and the row filter are exactly
/// [`load_sessions`] + [`load_messages`]: sessions carry their label fallback
/// and activity clock, orphan messages (no session row) are excluded as the
/// per-session walk always was, and the traversal order is the full rebuild's
/// own: sessions newest-activity first with `id ASC`, messages `id ASC`
/// (`W1-F4`). Matching the rebuild walk keeps rowid assignment — and every
/// equal-timestamp tie a reader can observe — identical between an append
/// round and a rebuild.
const ACTIVE_MESSAGES_SQL: &str = "SELECT m.session_id, s.title, \
       COALESCE(s.last_activity_at, s.started_at), m.id, m.role, m.content, m.timestamp, m.display_metadata \
     FROM messages m JOIN sessions s ON s.id = m.session_id \
     WHERE m.active = 1 AND m.role IN ('user', 'assistant') \
       AND m.content IS NOT NULL AND m.content != '' \
     ORDER BY COALESCE(s.last_activity_at, s.started_at, 0) DESC, s.id ASC, m.id ASC";

/// One row of [`load_active_messages`].
pub(crate) struct HermesActiveMessage {
    pub session_id: String,
    pub title: Option<String>,
    pub last_activity_ms: Option<i64>,
    pub id: i64,
    pub role: &'static str,
    pub content: String,
    pub timestamp_ms: i64,
}

/// Load every projected message of the whole database in one ordered query.
pub(crate) fn load_active_messages(
    conn: &Connection,
) -> Result<Vec<HermesActiveMessage>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(ACTIVE_MESSAGES_SQL)?;
    let rows = stmt.query_map([], |row| {
        let session_id: String = row.get(0)?;
        let title: Option<String> = row.get(1)?;
        let last_activity: Option<f64> = row.get(2)?;
        let id: i64 = row.get(3)?;
        let role: String = row.get(4)?;
        let content: String = row.get(5)?;
        let timestamp: Option<f64> = row.get(6)?;
        let metadata: Option<String> = row.get(7)?;
        Ok((
            session_id,
            title,
            last_activity,
            id,
            role,
            content,
            timestamp,
            metadata,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (session_id, title, last_activity, id, role, content, timestamp, metadata) = row?;
        if model_only(metadata.as_deref()) {
            continue;
        }
        out.push(HermesActiveMessage {
            title: title.filter(|value| !value.is_empty()),
            last_activity_ms: last_activity.map(|value| (value * 1000.0).round() as i64),
            id,
            role: if role == "assistant" {
                ROLE_ASSISTANT
            } else {
                ROLE_USER
            },
            content,
            timestamp_ms: timestamp
                .map(|value| (value * 1000.0).round() as i64)
                .unwrap_or(0),
            session_id,
        });
    }
    Ok(out)
}

fn model_only(metadata: Option<&str>) -> bool {
    metadata
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.get("model_only").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn is_interrupt(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

/// Partial rows stay usable: a budget stop keeps everything read so far.
pub(crate) fn stream_sessions(
    conn: &Connection,
    tracker: &mut BudgetTracker,
) -> (Vec<HermesSession>, Option<ReaderStop>) {
    tracker.next_statement("sessions");
    let mut stmt = match conn.prepare(SESSIONS_SQL) {
        Ok(stmt) => stmt,
        Err(error) if is_interrupt(&error) => {
            return (Vec::new(), Some(ReaderStop::Budget(BudgetStop::Time)))
        }
        Err(error) => return (Vec::new(), Some(ReaderStop::Db(error))),
    };
    let mut sessions = Vec::new();
    {
        let mut rows = match stmt.query([]) {
            Ok(rows) => rows,
            Err(error) if is_interrupt(&error) => {
                return (sessions, Some(ReaderStop::Budget(BudgetStop::Time)))
            }
            Err(error) => return (sessions, Some(ReaderStop::Db(error))),
        };
        loop {
            if let Some(stop) = tracker.pre_next() {
                return (sessions, Some(ReaderStop::Budget(stop)));
            }
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) if is_interrupt(&error) => {
                    return (sessions, Some(ReaderStop::Budget(BudgetStop::Time)))
                }
                Err(error) => return (sessions, Some(ReaderStop::Db(error))),
            };
            let id: String = match row.get(0) {
                Ok(value) => value,
                Err(error) => return (sessions, Some(ReaderStop::Db(error))),
            };
            let title: Option<String> = row.get(1).ok();
            let cwd: Option<String> = row.get(2).ok();
            let last_activity: Option<f64> = row.get(3).ok();
            if let Some(stop) = tracker.account_row(0) {
                return (sessions, Some(ReaderStop::Budget(stop)));
            }
            sessions.push(HermesSession {
                id,
                title: title.filter(|value| !value.is_empty()),
                cwd: cwd.filter(|value| !value.is_empty()),
                last_activity_ms: last_activity.map(|value| (value * 1000.0).round() as i64),
            });
        }
    }
    (sessions, None)
}

pub(crate) fn stream_messages(
    conn: &Connection,
    session_id: &str,
    tracker: &mut BudgetTracker,
) -> (Vec<HermesMessage>, Option<ReaderStop>) {
    if tracker.take_long_sql() {
        if let Some(stop) = run_long_sql(conn, tracker) {
            return (Vec::new(), Some(stop));
        }
    }
    tracker.next_statement("messages");
    let mut stmt = match conn.prepare(MESSAGES_SQL) {
        Ok(stmt) => stmt,
        Err(error) if is_interrupt(&error) => {
            return (Vec::new(), Some(ReaderStop::Budget(BudgetStop::Time)))
        }
        Err(error) => return (Vec::new(), Some(ReaderStop::Db(error))),
    };
    let mut messages = Vec::new();
    {
        let mut rows = match stmt.query([session_id]) {
            Ok(rows) => rows,
            Err(error) if is_interrupt(&error) => {
                return (messages, Some(ReaderStop::Budget(BudgetStop::Time)))
            }
            Err(error) => return (messages, Some(ReaderStop::Db(error))),
        };
        loop {
            if let Some(stop) = tracker.pre_next() {
                return (messages, Some(ReaderStop::Budget(stop)));
            }
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) if is_interrupt(&error) => {
                    return (messages, Some(ReaderStop::Budget(BudgetStop::Time)))
                }
                Err(error) => return (messages, Some(ReaderStop::Db(error))),
            };
            let id: i64 = match row.get(0) {
                Ok(value) => value,
                Err(error) => return (messages, Some(ReaderStop::Db(error))),
            };
            let role: String = match row.get(1) {
                Ok(value) => value,
                Err(error) => return (messages, Some(ReaderStop::Db(error))),
            };
            let content: String = match row.get(2) {
                Ok(value) => value,
                Err(error) => return (messages, Some(ReaderStop::Db(error))),
            };
            let timestamp: Option<f64> = row.get(3).ok();
            let metadata: Option<String> = row.get(4).ok();
            if model_only(metadata.as_deref()) {
                if let Some(stop) = tracker.account_row(0) {
                    return (messages, Some(ReaderStop::Budget(stop)));
                }
                continue;
            }
            let bytes = (content.len() + 64) as u64;
            let stop = tracker.account_row(bytes);
            #[cfg(feature = "test-hooks")]
            if crate::recall::test_hooks::row_capture() {
                crate::recall::test_hooks::capture(
                    "business_rows",
                    json!({
                        "session_id": session_id,
                        "id": id,
                        "content": content.chars().take(200).collect::<String>(),
                    }),
                );
            }
            messages.push(HermesMessage {
                id,
                role: if role == "assistant" {
                    ROLE_ASSISTANT
                } else {
                    ROLE_USER
                },
                content,
                timestamp_ms: timestamp
                    .map(|value| (value * 1000.0).round() as i64)
                    .unwrap_or(0),
            });
            if let Some(stop) = stop {
                return (messages, Some(ReaderStop::Budget(stop)));
            }
        }
    }
    (messages, None)
}

/// Same-transaction, no-projection existence probe for the readback path.
pub(crate) fn existence_probe(
    conn: &Connection,
    session_id: &str,
    message_id: u64,
    tracker: &mut BudgetTracker,
) -> Result<bool, ReaderStop> {
    tracker.next_statement("probe");
    let mut stmt = conn
        .prepare("SELECT 1 FROM messages WHERE session_id = ?1 AND id = ?2 LIMIT 1")
        .map_err(|error| {
            if is_interrupt(&error) {
                ReaderStop::Budget(BudgetStop::Time)
            } else {
                ReaderStop::Db(error)
            }
        })?;
    if let Some(stop) = tracker.pre_next() {
        return Err(ReaderStop::Budget(stop));
    }
    let found = match stmt.query_row(rusqlite::params![session_id, message_id as i64], |_row| {
        Ok(())
    }) {
        Ok(()) => true,
        Err(rusqlite::Error::QueryReturnedNoRows) => false,
        Err(error) if is_interrupt(&error) => return Err(ReaderStop::Budget(BudgetStop::Time)),
        Err(error) => return Err(ReaderStop::Db(error)),
    };
    tracker.account_row(0);
    Ok(found)
}

// ---------------------------------------------------------------------------
// Transaction boundaries
// ---------------------------------------------------------------------------

pub(crate) fn schema_probe(conn: &Connection, signals: &mut SignalSet) {
    if let Err(error) = conn.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0)) {
        let code = db_error_code(&error);
        signals.push(Signal::database(
            code,
            Some("schema_probe"),
            format!("hermes schema probe failed: {error}"),
        ));
    }
}

/// `COMMIT` -> `ROLLBACK` -> confirm autocommit. Failure to release is the one
/// contract-level failure that must not be silently swallowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TxEnd {
    pub commit_failed: bool,
    pub released: bool,
}

/// `COMMIT` -> `ROLLBACK` -> confirm autocommit. Failure to release is the one
/// contract-level failure that must not be silently swallowed. A COMMIT error
/// is reported to the caller so the readback can route the query outcome to
/// C③ (freshness not evaluated) instead of C①/C②.
pub(crate) fn end_read_tx(conn: &Connection, signals: &mut SignalSet) -> TxEnd {
    if conn.is_autocommit() {
        signals.mark_after_sampling(carrier::AfterSampling::Released);
        return TxEnd {
            commit_failed: false,
            released: true,
        };
    }
    #[cfg(feature = "test-hooks")]
    if crate::recall::test_hooks::tx_release_fail() {
        signals.push(carrier::tx_not_released_signal());
        signals.mark_after_sampling(carrier::AfterSampling::InTransaction);
        return TxEnd {
            commit_failed: false,
            released: false,
        };
    }
    #[cfg(feature = "test-hooks")]
    let injected_commit_failure = crate::recall::test_hooks::tx_commit_fail();
    #[cfg(not(feature = "test-hooks"))]
    let injected_commit_failure = false;
    let mut commit_failed = false;
    if injected_commit_failure {
        commit_failed = true;
        signals.push(Signal::database(
            codes::DB_LOCKED,
            Some("db_locked"),
            "hermes db query failed: database is locked (injected commit failure)".to_string(),
        ));
    } else if let Err(error) = conn.execute_batch("COMMIT") {
        commit_failed = true;
        signals.push(db_error_signal(&error));
    }
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    let released = conn.is_autocommit();
    if released {
        signals.mark_after_sampling(carrier::AfterSampling::Released);
    } else {
        signals.push(carrier::tx_not_released_signal());
        signals.mark_after_sampling(carrier::AfterSampling::InTransaction);
    }
    TxEnd {
        commit_failed,
        released,
    }
}

// ---------------------------------------------------------------------------
// Source health (cache-hit evidence, §7.2)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CarrierHealth {
    pub detail: Value,
}

/// Validate the live carrier for an indexed answer. Every sampled evidence
/// survives into the failure outcome: the terminal classifier runs even when
/// the schema/projection probe already failed.
#[allow(clippy::result_large_err)]
pub fn source_health(
    source: &SourceConfig,
    read_root: &Path,
) -> Result<CarrierHealth, SourceOutcome> {
    let mut signals = SignalSet::default();
    let carrier = match carrier::resolve_carrier(source, read_root) {
        Ok(carrier) => carrier,
        Err(error) => {
            signals.push(carrier::carrier_error_signal(&error));
            return Err(health_resolve_failed(source, signals));
        }
    };
    let conn = {
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::increment("hermes_sqlite_open");
        match carrier::open_carrier(&carrier) {
            Ok(conn) => conn,
            Err(error) => {
                signals.push(db_error_signal(&error));
                return Err(health_open_failed(source, signals, &carrier));
            }
        }
    };
    let mut schema_failed = false;
    schema_probe(&conn, &mut signals);
    for sql in [
        "SELECT id, title, cwd, COALESCE(last_activity_at, started_at) FROM sessions LIMIT 1",
        "SELECT id, session_id, role, content, timestamp, display_metadata FROM messages \
         WHERE active = 1 LIMIT 1",
    ] {
        if let Err(error) = conn.prepare(sql) {
            schema_failed = true;
            signals.push(db_error_signal(&error));
        }
    }
    let before = carrier::observe_before(&conn, &carrier);
    let after = carrier::observe_after(&conn, &carrier, &before);
    let classification = carrier::classify(carrier::ClassifyInput {
        carrier: &carrier,
        o2: before.o2.as_ref(),
        o2_error: before.o2_error.as_ref(),
        o3: &after.o3,
        aux_violations: &[
            before.aux_violations.as_slice(),
            after.aux_violations.as_slice(),
        ]
        .concat(),
        unexplained_main_change: after.unexplained_main_change,
    });
    signals.extend(carrier::SignalSet::from_signals(
        classification.signals.clone(),
    ));
    let verdict = classification.verdict;
    if source.carrier.identity_strict {
        if let Some(signal) = carrier::strict_identity_signal(&verdict) {
            signals.push(signal);
        }
    }
    let detail = carrier::carrier_detail(
        &signals,
        &carrier::CarrierEvidence {
            carrier: Some(&carrier),
            verdict: Some(&verdict),
            o2: before.o2.as_ref(),
            observed: Some(&after.o3),
            writer: Some(&after.writer),
            after: Some(&after),
            aux: Some(&after.aux),
        },
    );
    let mut detail = match detail {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("carrier".into(), other);
            map
        }
    };
    if schema_failed
        || signals
            .primary()
            .map(|signal| signal.blocking)
            .unwrap_or(false)
    {
        return Err(failure_outcome_detail(source, signals, detail));
    }
    detail.insert("cache".into(), Value::String("unverified".into()));
    detail.insert("health".into(), Value::String("ok".into()));
    Ok(CarrierHealth {
        detail: Value::Object(detail),
    })
}

/// E① for the cache health check: no O1 baseline, so the ending probe, the
/// auxiliary metadata checks and the reason are diagnostic only.
fn health_resolve_failed(source: &SourceConfig, signals: SignalSet) -> SourceOutcome {
    let mut carrier_block = Map::new();
    carrier_block.insert("identity".into(), Value::String("unknown".into()));
    carrier_block.insert(
        "current_state".into(),
        carrier::diagnostic_path_state(source),
    );
    carrier_block.insert("signals".into(), Value::Array(signals.detail_signals()));
    let mut detail = Map::new();
    if let Some(primary) = signals.primary() {
        detail.insert(
            "reason".into(),
            Value::String(primary.reason.unwrap_or(primary.code).into()),
        );
    }
    detail.insert("carrier".into(), Value::Object(carrier_block));
    failure_outcome_detail(source, signals, detail)
}

/// O1 exists but the connection failed: still re-resolve the configured entry
/// and run the path-level auxiliary check before reporting the DB error.
fn health_open_failed(
    source: &SourceConfig,
    mut signals: SignalSet,
    carrier: &Carrier,
) -> SourceOutcome {
    let path_only = carrier::observe_after_path_only(carrier);
    let classification = carrier::classify(carrier::ClassifyInput {
        carrier,
        o2: None,
        o2_error: None,
        o3: &path_only.o3,
        aux_violations: &path_only.aux_violations,
        unexplained_main_change: false,
    });
    for signal in classification.signals {
        signals.push(signal);
    }
    let verdict = classification.verdict;
    if source.carrier.identity_strict {
        if let Some(signal) = carrier::strict_identity_signal(&verdict) {
            signals.push(signal);
        }
    }
    let detail = carrier::carrier_detail(
        &signals,
        &carrier::CarrierEvidence {
            carrier: Some(carrier),
            verdict: Some(&verdict),
            o2: None,
            observed: Some(&path_only.o3),
            writer: None,
            after: None,
            aux: Some(&path_only.aux),
        },
    );
    let carrier_map = match detail {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("carrier".into(), other);
            return failure_outcome_detail(source, signals, map);
        }
    };
    let mut detail = Map::new();
    detail.insert("carrier".into(), Value::Object(carrier_map));
    if let Some(primary) = signals.primary() {
        detail.insert(
            "reason".into(),
            Value::String(primary.reason.unwrap_or(primary.code).into()),
        );
    }
    failure_outcome_detail(source, signals, detail)
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct ScanFilters<'a> {
    pub session_id: Option<&'a str>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub roles: Option<&'a [String]>,
    pub kinds: Option<&'a [String]>,
    pub session_kinds: Option<&'a [String]>,
}

impl ScanFilters<'_> {
    fn allows(&self, message: &HermesMessage) -> bool {
        if self
            .since_ms
            .is_some_and(|since| message.timestamp_ms < since)
            || self
                .until_ms
                .is_some_and(|until| message.timestamp_ms >= until)
        {
            return false;
        }
        if self
            .roles
            .is_some_and(|roles| !roles.iter().any(|role| role == message.role))
        {
            return false;
        }
        if self.kinds.is_some_and(|kinds| {
            !kinds
                .iter()
                .any(|kind| kind == crate::recall::contract::UNIT_KIND_TEXT)
        }) {
            return false;
        }
        if self.session_kinds.is_some_and(|kinds| {
            !kinds
                .iter()
                .any(|kind| kind == crate::recall::contract::SESSION_KIND_INTERACTIVE)
        }) {
            return false;
        }
        true
    }
}

/// Sessions metadata, kept for `memory_recent` and index construction.
pub(crate) fn load_sessions(conn: &Connection) -> Result<Vec<HermesSession>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(SESSIONS_SQL)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<f64>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(id, title, cwd, last_activity_at)| HermesSession {
            id,
            title: title.filter(|value| !value.is_empty()),
            cwd: cwd.filter(|value| !value.is_empty()),
            last_activity_ms: last_activity_at.map(|value| (value * 1000.0).round() as i64),
        })
        .collect())
}

/// Keyset-paginated sessions (newest first, ordered by
/// `COALESCE(last_activity_at, started_at, 0) DESC, id ASC`) so `memory_recent`
/// can stream past excluded/filtered sessions without truncating early and
/// without `OFFSET` drift inside its single `BEGIN DEFERRED` snapshot (`W1-F18`).
pub(crate) fn load_sessions_batch(
    conn: &Connection,
    after: Option<(f64, &str)>,
    limit: usize,
    session_id: Option<&str>,
) -> Result<Vec<(HermesSession, f64)>, rusqlite::Error> {
    if limit == 0 && session_id.is_none() {
        return Ok(Vec::new());
    }
    let map = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, f64>(4)?,
        ))
    };
    let rows: Vec<(String, Option<String>, Option<String>, Option<f64>, f64)> = match session_id {
        Some(id) => {
            let mut stmt = conn.prepare_cached(
                "SELECT id, title, cwd, COALESCE(last_activity_at, started_at), \
                        COALESCE(last_activity_at, started_at, 0.0) \
                 FROM sessions WHERE id = ?1 LIMIT 1",
            )?;
            let out = stmt.query_map([id], map)?.collect::<Result<Vec<_>, _>>()?;
            out
        }
        None => match after {
            None => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, title, cwd, COALESCE(last_activity_at, started_at), \
                            COALESCE(last_activity_at, started_at, 0.0) AS sort_ts \
                     FROM sessions ORDER BY sort_ts DESC, id ASC LIMIT ?1",
                )?;
                let out = stmt
                    .query_map([limit as i64], map)?
                    .collect::<Result<Vec<_>, _>>()?;
                out
            }
            Some((last_ts, last_id)) => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, title, cwd, COALESCE(last_activity_at, started_at), \
                            COALESCE(last_activity_at, started_at, 0.0) AS sort_ts \
                     FROM sessions \
                     WHERE COALESCE(last_activity_at, started_at, 0.0) < ?1 \
                        OR (COALESCE(last_activity_at, started_at, 0.0) = ?1 AND id > ?2) \
                     ORDER BY sort_ts DESC, id ASC LIMIT ?3",
                )?;
                let out = stmt
                    .query_map(rusqlite::params![last_ts, last_id, limit as i64], map)?
                    .collect::<Result<Vec<_>, _>>()?;
                out
            }
        },
    };
    Ok(rows
        .into_iter()
        .map(|(id, title, cwd, last_activity_at, sort_ts)| {
            (
                HermesSession {
                    id,
                    title: title.filter(|value| !value.is_empty()),
                    cwd: cwd.filter(|value| !value.is_empty()),
                    last_activity_ms: last_activity_at.map(|value| (value * 1000.0).round() as i64),
                },
                sort_ts,
            )
        })
        .collect())
}

/// Newest `limit` eligible messages of one session, newest first, using keyset
/// pagination (`id < ?last_id`) inside the caller's read snapshot so concurrent
/// inserts can never duplicate boundary turns (`W1-F18`).
pub(crate) fn load_message_tail(
    conn: &Connection,
    session_id: &str,
    limit: usize,
    roles: &[&str],
) -> Result<Vec<HermesMessage>, rusqlite::Error> {
    #[cfg(feature = "test-hooks")]
    if let Some(code) = crate::recall::test_hooks::injected_statement_error("messages") {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code as i32),
            Some("injected statement error".into()),
        ));
    }
    let allowed: Vec<&str> = roles
        .iter()
        .copied()
        .filter(|role| matches!(*role, "user" | "assistant"))
        .collect();
    if limit == 0 || allowed.is_empty() {
        return Ok(Vec::new());
    }
    let mut role_placeholders = String::new();
    for index in 0..allowed.len() {
        if index > 0 {
            role_placeholders.push_str(", ");
        }
        role_placeholders.push_str(&format!("?{}", index + 2));
    }
    let first_limit_slot = allowed.len() + 2;
    let first_sql = format!(
        "SELECT id, role, content, timestamp, display_metadata FROM messages \
         WHERE session_id = ?1 AND active = 1 AND content IS NOT NULL AND content != '' \
           AND role IN ({role_placeholders}) \
         ORDER BY id DESC LIMIT ?{first_limit_slot}"
    );
    let next_before_slot = allowed.len() + 2;
    let next_limit_slot = allowed.len() + 3;
    let next_sql = format!(
        "SELECT id, role, content, timestamp, display_metadata FROM messages \
         WHERE session_id = ?1 AND active = 1 AND content IS NOT NULL AND content != '' \
           AND role IN ({role_placeholders}) AND id < ?{next_before_slot} \
         ORDER BY id DESC LIMIT ?{next_limit_slot}"
    );
    // `display_metadata` filtering happens after the query, so a fixed
    // `LIMIT limit` could stop before the needed projected rows. Keyset-page
    // until `limit` survive (or the session is exhausted).
    let page = (limit.saturating_mul(2)).max(32);
    let page_value = page as i64;
    let mut out: Vec<HermesMessage> = Vec::new();
    let mut last_id: Option<i64> = None;
    loop {
        let rows: Vec<(i64, String, String, Option<f64>, Option<String>)> = match last_id {
            None => {
                let mut stmt = conn.prepare_cached(&first_sql)?;
                let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(allowed.len() + 2);
                let session_value: &str = session_id;
                values.push(&session_value);
                for role in &allowed {
                    values.push(role);
                }
                values.push(&page_value);
                let out = stmt
                    .query_map(values.as_slice(), |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<f64>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                out
            }
            Some(before) => {
                let mut stmt = conn.prepare_cached(&next_sql)?;
                let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(allowed.len() + 3);
                let session_value: &str = session_id;
                values.push(&session_value);
                for role in &allowed {
                    values.push(role);
                }
                values.push(&before);
                values.push(&page_value);
                let out = stmt
                    .query_map(values.as_slice(), |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<f64>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                out
            }
        };
        let fetched = rows.len();
        for (id, role, content, timestamp, metadata) in rows {
            last_id = Some(id);
            if model_only(metadata.as_deref()) {
                continue;
            }
            out.push(HermesMessage {
                id,
                role: if role == "assistant" {
                    ROLE_ASSISTANT
                } else {
                    ROLE_USER
                },
                content,
                timestamp_ms: timestamp
                    .map(|value| (value * 1000.0).round() as i64)
                    .unwrap_or(0),
            });
            if out.len() >= limit {
                return Ok(out);
            }
        }
        if fetched < page {
            return Ok(out);
        }
    }
}

/// Load one session's projected messages, insertion order (recent path).
pub(crate) fn load_messages(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<HermesMessage>, rusqlite::Error> {
    #[cfg(feature = "test-hooks")]
    if let Some(code) = crate::recall::test_hooks::injected_statement_error("messages") {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code as i32),
            Some("injected statement error".into()),
        ));
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id, role, content, timestamp, display_metadata FROM messages \
         WHERE session_id = ?1 AND active = 1 AND role IN ('user', 'assistant') \
           AND content IS NOT NULL AND content != '' \
         ORDER BY id ASC",
    )?;
    let rows = stmt
        .query_map([session_id], |row| {
            let id: i64 = row.get(0)?;
            let role: String = row.get(1)?;
            let content: String = row.get(2)?;
            let timestamp: Option<f64> = row.get(3)?;
            let metadata: Option<String> = row.get(4)?;
            Ok((id, role, content, timestamp, metadata))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, _, _, _, metadata)| !model_only(metadata.as_deref()))
        .map(|(id, role, content, timestamp, _)| HermesMessage {
            id,
            role: if role == "assistant" {
                ROLE_ASSISTANT
            } else {
                ROLE_USER
            },
            content,
            timestamp_ms: timestamp
                .map(|value| (value * 1000.0).round() as i64)
                .unwrap_or(0),
        })
        .collect())
}

fn reference_for(
    source: &SourceConfig,
    session_id: &str,
    message: &HermesMessage,
    projection: &str,
) -> HitRef {
    HitRef {
        source_id: source.source_id.clone(),
        source_kind: crate::recall::contract::SOURCE_KIND_HERMES.to_string(),
        root_sha256: root_sha256(&source.root),
        rel_path: source.db.clone().unwrap_or_default().replace('\\', "/"),
        schema_gen: SCHEMA_HERMES_SQLITE_V1.to_string(),
        locator: Locator::codex(
            session_id,
            Some(&message.id.to_string()),
            message.id as u64,
            "/content",
        ),
        fingerprint: Fingerprint {
            range_sha256: sha256_hex(projection.as_bytes()),
            file_sha256: None,
            row_sha256: Some(sha256_hex(
                format!("{}:{}", message.id, message.content).as_bytes(),
            )),
        },
        text_range: TextRange::new(
            0,
            projection.len() as u64,
            0,
            projection.lines().count() as u64,
        ),
    }
}

/// One searchable hit: the message content is the whole projection.
fn hit_for(
    source: &SourceConfig,
    session: &HermesSession,
    message: &HermesMessage,
    terms: &[String],
    snippet_bytes: usize,
) -> Option<SourceHit> {
    let folded = fold_ascii(&message.content);
    let mut distinct = 0usize;
    let mut first: Option<(usize, usize)> = None;
    for term in terms {
        let needle = fold_ascii(term);
        if let Some(offset) = folded.find(needle.as_str()) {
            distinct += 1;
            first = Some(match first {
                Some((current, current_len)) if current <= offset => (current, current_len),
                _ => (offset, needle.len()),
            });
        }
    }
    if distinct == 0 {
        return None;
    }
    let (first_byte, first_len) = first.unwrap_or((0, 1));
    let (display, truncated) = snippet(&message.content, first_byte, first_len, snippet_bytes);
    Some(SourceHit {
        hit: reference_for(source, &session.id, message, &message.content),
        title: session.title.clone().unwrap_or_else(|| session.id.clone()),
        snippet: display,
        snippet_truncated: truncated,
        score: None,
        score_kind: SCORE_KIND_NONE,
        rank_basis: RANK_BASIS_LEXICAL_WINDOW,
        distinct_terms: distinct,
        first_byte,
        sort_time: message.timestamp_ms,
        sort_id: format!("{}:{}", session.id, message.id),
        related: Vec::new(),
        exact: None,
        scan_meta: None,
    })
}

/// Term scan over the carrier. `observe_root` is accepted for signature
/// compatibility and ignored: D observes the carrier, never the whole home.
pub fn search_at(
    source: &SourceConfig,
    terms: &[String],
    budget: &Budget,
    snippet_bytes: usize,
    filters: ScanFilters<'_>,
    read_root: &Path,
    observe_root: bool,
) -> SourceOutcome {
    let _ = observe_root;
    // Diagnostic opt-in only (`diagnostics.carrier.observe_root`). Its diff is
    // C-level side effects; it never changes status, code or priority.
    let window = source.carrier.observe_root.then(|| Window::open(read_root));
    let mut outcome = search_carrier(source, terms, budget, snippet_bytes, filters, read_root);
    if let Some(window) = window {
        let (effects, violations) = window.close();
        outcome.side_effects.extend(effects);
        if !violations.is_empty() {
            // §7.1: the explicit diagnostic window's violations are structural
            // blocking signals inside `detail.carrier.signals[]`; they do not
            // rewrite the primary chosen by the carrier/DB/ref ledger.
            let mut detail = match outcome.detail.take() {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            };
            let mut carrier = match detail.remove("carrier") {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            };
            let mut signals = match carrier.remove("signals") {
                Some(Value::Array(signals)) => signals,
                _ => Vec::new(),
            };
            for target in violations {
                signals.push(json!({
                    "class": "structural",
                    "code": codes::SIDE_EFFECT_VIOLATION,
                    "reason": "root_changed",
                    "message": format!("observed root changed: {target}"),
                    "target": target,
                    "blocking": true,
                }));
            }
            carrier.insert("signals".into(), Value::Array(signals));
            detail.insert("carrier".into(), Value::Object(carrier));
            outcome.detail = Some(Value::Object(detail));
        }
    }
    outcome
}

fn failure_outcome_detail(
    source: &SourceConfig,
    signals: SignalSet,
    detail: Map<String, Value>,
) -> SourceOutcome {
    let primary = signals.primary().cloned();
    let mut detail = detail;
    if let Some(primary) = &primary {
        detail.insert(
            "reason".into(),
            Value::String(primary.reason.unwrap_or(primary.code).into()),
        );
    }
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: primary
            .as_ref()
            .map(status_for_primary)
            .unwrap_or(status::UNAVAILABLE),
        code: primary.as_ref().map(|signal| signal.code),
        detail: Some(Value::Object(detail)),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: primary.map(|signal| signal.message),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

fn finalize_search(
    source: &SourceConfig,
    signals: &SignalSet,
    hits: &[SourceHit],
    carrier: &Carrier,
    verdict: Option<&IdentityVerdict>,
    before: Option<&carrier::BeforeObservation>,
    after: Option<&carrier::AfterObservation>,
) -> SourceOutcome {
    let primary = signals.primary().cloned();
    let mut hits = hits.to_vec();
    if let Some(primary) = &primary {
        if !is_budget(primary.code) {
            hits.clear();
        }
    }
    rank_hits(&mut hits);
    let mut detail = Map::new();
    detail.insert(
        "carrier".into(),
        carrier::carrier_detail(
            signals,
            &carrier::CarrierEvidence {
                carrier: Some(carrier),
                verdict,
                o2: before.and_then(|observation| observation.o2.as_ref()),
                observed: after.map(|after| &after.o3),
                writer: after.map(|after| &after.writer),
                after,
                aux: after.map(|after| after.aux.as_slice()),
            },
        ),
    );
    if let Some(primary) = &primary {
        detail.insert(
            "reason".into(),
            Value::String(primary.reason.unwrap_or(primary.code).into()),
        );
    }
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: primary
            .as_ref()
            .map(status_for_primary)
            .unwrap_or(if hits.is_empty() {
                status::EMPTY
            } else {
                status::OK
            }),
        code: primary.as_ref().map(|signal| signal.code),
        detail: Some(Value::Object(detail)),
        hits,
        warnings: Vec::new(),
        error_message: primary.map(|signal| signal.message),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

fn search_carrier(
    source: &SourceConfig,
    terms: &[String],
    budget: &Budget,
    snippet_bytes: usize,
    filters: ScanFilters<'_>,
    read_root: &Path,
) -> SourceOutcome {
    let mut signals = SignalSet::default();
    let mut hits: Vec<SourceHit> = Vec::new();
    let mut side_effects = Vec::new();
    let mut scanned_sessions = 0u64;
    let mut scanned_messages = 0u64;
    let mut budget_stop: Option<BudgetStop> = None;

    let carrier = match carrier::resolve_carrier(source, read_root) {
        Ok(carrier) => Some(carrier),
        Err(error) => {
            signals.push(carrier::carrier_error_signal(&error));
            None
        }
    };

    let mut conn: Option<Connection> = None;
    if let Some(carrier) = &carrier {
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::run_hook("before_open_hook");
        // Count the *attempt*, not the success: a zero counter must prove that
        // SQLite was never asked to open the carrier.
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::increment("hermes_sqlite_open");
        match carrier::open_carrier(carrier) {
            Ok(opened) => {
                conn = Some(opened);
                #[cfg(feature = "test-hooks")]
                crate::recall::test_hooks::run_hook("after_open_hook");
            }
            Err(error) => signals.push(db_error_signal(&error)),
        }
    }

    if let Some(carrier) = &carrier {
        if let Some(conn) = conn.as_mut() {
            schema_probe(conn, &mut signals);
            let observation = carrier::observe_before(conn, carrier);
            if barrier_wait(carrier).is_err() {
                signals.push(Signal::database(
                    codes::DB_UNAVAILABLE,
                    Some("test_barrier_timeout"),
                    "test carrier barrier timed out",
                ));
            }
            let mut tracker = BudgetTracker::new(budget);
            tracker.enable_long_sql(carrier.long_sql);
            install_progress(conn, &tracker);
            let watchdog = InterruptWatchdog::arm(conn, tracker.watchdog_after());
            if let Err(error) = conn.execute_batch("BEGIN DEFERRED") {
                signals.push(db_error_signal(&error));
            } else {
                let (sessions, stop) = stream_sessions(conn, &mut tracker);
                if let Some(stop) = stop {
                    match stop {
                        ReaderStop::Budget(value) => budget_stop = Some(value),
                        ReaderStop::Db(error) => signals.push(db_error_signal(&error)),
                    }
                }
                #[cfg(feature = "test-hooks")]
                crate::recall::test_hooks::run_hook("after_snapshot_hook");
                'sessions: for session in &sessions {
                    if filters
                        .session_id
                        .is_some_and(|session_id| session.id != session_id)
                    {
                        continue;
                    }
                    #[cfg(feature = "test-hooks")]
                    crate::recall::test_hooks::run_hook("mid_query_hook");
                    let (messages, stop) = stream_messages(conn, &session.id, &mut tracker);
                    scanned_sessions += 1;
                    for message in &messages {
                        scanned_messages += 1;
                        if filters.allows(message) {
                            if let Some(hit) =
                                hit_for(source, session, message, terms, snippet_bytes)
                            {
                                hits.push(hit);
                            }
                        }
                    }
                    if let Some(stop) = stop {
                        match stop {
                            ReaderStop::Budget(value) => {
                                budget_stop = Some(value);
                                break 'sessions;
                            }
                            ReaderStop::Db(error) => {
                                signals.push(db_error_signal(&error));
                                break 'sessions;
                            }
                        }
                    }
                }
            }
            // Cleanup order: statements are dropped by the reader scopes;
            // stop the watchdog, remove the cancel source, end the transaction.
            drop(watchdog);
            remove_progress(conn);
            let _ = end_read_tx(conn, &mut signals);
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::capture(
                "tx_release_state",
                json!({"autocommit": conn.is_autocommit()}),
            );
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::run_hook("after_tx_release_hook");
            let after = carrier::observe_after(conn, carrier, &observation);
            for effect in carrier::aux_side_effects(&observation, &after) {
                side_effects.push(effect);
            }
            let aux_violations: Vec<carrier::CarrierError> = [
                observation.aux_violations.as_slice(),
                after.aux_violations.as_slice(),
            ]
            .concat();
            let classification = carrier::classify(carrier::ClassifyInput {
                carrier,
                o2: observation.o2.as_ref(),
                o2_error: observation.o2_error.as_ref(),
                o3: &after.o3,
                aux_violations: &aux_violations,
                unexplained_main_change: after.unexplained_main_change,
            });
            for signal in classification.signals {
                signals.push(signal);
            }
            let verdict = {
                let mut verdict = classification.verdict;
                if signals.tx_not_released().is_some()
                    && matches!(verdict, IdentityVerdict::Verified)
                {
                    verdict = IdentityVerdict::Unknown("tx_not_released");
                }
                verdict
            };
            if signals.tx_not_released().is_some() {
                signals.mark_after_sampling(carrier::AfterSampling::InTransaction);
            }
            if source.carrier.identity_strict {
                if let Some(signal) = carrier::strict_identity_signal(&verdict) {
                    signals.push(signal);
                }
            }
            if let Some(stop) = budget_stop {
                signals.push(Signal::budget(stop.code(), stop.reason()));
            }
            #[cfg(feature = "test-hooks")]
            crate::recall::test_hooks::capture(
                "o3_probe_capture",
                json!({
                    "ran": true,
                    "identity": after.o3.to_json(),
                    "verdict": verdict.as_str(),
                }),
            );
            let mut outcome = finalize_search(
                source,
                &signals,
                &hits,
                carrier,
                Some(&verdict),
                Some(&observation),
                Some(&after),
            );
            outcome.side_effects = side_effects;
            if let Some(Value::Object(map)) = outcome.detail.take() {
                let mut map = map;
                map.insert("sessions".into(), Value::from(scanned_sessions));
                map.insert("messages".into(), Value::from(scanned_messages));
                if let Some(stop) = budget_stop {
                    map.insert("budget".into(), json!({"reason": stop.code()}));
                }
                outcome.detail = Some(Value::Object(map));
            }
            return outcome;
        }
    }

    // No connection: either O1 failed or the open failed. O3 still runs from
    // the configured entry so "open failed + entry repointed" is `replaced`.
    if let Some(carrier) = carrier.as_ref() {
        let path_only = carrier::observe_after_path_only(carrier);
        let classification = carrier::classify(carrier::ClassifyInput {
            carrier,
            o2: None,
            o2_error: None,
            o3: &path_only.o3,
            aux_violations: &path_only.aux_violations,
            unexplained_main_change: false,
        });
        for signal in classification.signals {
            signals.push(signal);
        }
        let verdict = classification.verdict;
        if source.carrier.identity_strict {
            if let Some(signal) = carrier::strict_identity_signal(&verdict) {
                signals.push(signal);
            }
        }
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::capture(
            "o3_probe_capture",
            json!({
                "ran": true,
                "identity": path_only.o3.to_json(),
                "verdict": verdict.as_str(),
            }),
        );
        let primary = signals.primary().cloned();
        let detail = carrier::carrier_detail(
            &signals,
            &carrier::CarrierEvidence {
                carrier: Some(carrier),
                verdict: Some(&verdict),
                o2: None,
                observed: Some(&path_only.o3),
                writer: None,
                after: None,
                aux: Some(&path_only.aux),
            },
        );
        let mut map = Map::new();
        if let Some(primary) = &primary {
            map.insert(
                "reason".into(),
                Value::String(primary.reason.unwrap_or(primary.code).into()),
            );
        }
        map.insert("carrier".into(), detail);
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: primary
                .as_ref()
                .map(status_for_primary)
                .unwrap_or(status::UNAVAILABLE),
            code: primary.as_ref().map(|signal| signal.code),
            detail: Some(Value::Object(map)),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: primary.map(|signal| signal.message),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }

    // E①: no O1 baseline, so the ending probe is diagnostic only. It must not
    // change the verdict or invent a `replaced`, but it is recorded.
    let mut diagnostic = Map::new();
    diagnostic.insert("identity".into(), Value::String("unknown".into()));
    if let Some(db) = source.db.as_deref() {
        match carrier::probe_carrier(Path::new(db)) {
            Ok(probe) => {
                diagnostic.insert("current_state".into(), probe.to_json());
            }
            Err(error) => {
                diagnostic.insert(
                    "current_state".into(),
                    json!({"state": "unavailable", "reason": error.reason()}),
                );
            }
        }
    }
    diagnostic.insert("signals".into(), Value::Array(signals.detail_signals()));
    if let Some(primary) = signals.primary() {
        diagnostic.insert(
            "reason".into(),
            Value::String(primary.reason.unwrap_or(primary.code).into()),
        );
    }
    failure_outcome_detail(source, signals, {
        let mut map = Map::new();
        map.insert("carrier".into(), Value::Object(diagnostic));
        map
    })
}

// ---------------------------------------------------------------------------
// Readback request shape (moved ahead of any snapshot copy)
// ---------------------------------------------------------------------------

/// Hermes-specific locator validation. Called after the generic ref structure
/// checks and before the strict-snapshot refusal / any copy.
pub(crate) fn validate_read_request(
    source: &SourceConfig,
    reference: &HitRef,
) -> Result<(), crate::recall::contract::RecallError> {
    let configured_rel = source.db.clone().unwrap_or_default().replace('\\', "/");
    if configured_rel.is_empty() || reference.rel_path != configured_rel {
        return Err(crate::recall::contract::RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "hermes ref rel_path does not match the configured db",
        ));
    }
    let locator = &reference.locator;
    let session_id = locator.session_id.as_deref().unwrap_or("");
    if session_id.is_empty() {
        return Err(crate::recall::contract::RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "hermes locator requires a session_id",
        ));
    }
    let Some(message_id) = locator.record_index else {
        return Err(crate::recall::contract::RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "hermes locator requires a record_index (the message id)",
        ));
    };
    let expected = message_id.to_string();
    if locator.message_id.as_deref() != Some(expected.as_str()) {
        return Err(crate::recall::contract::RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "hermes locator message_id does not match record_index",
        ));
    }
    if locator.pointer.as_deref() != Some("/content") {
        return Err(crate::recall::contract::RecallError::new(
            codes::REF_LOCATOR_MISSING,
            "hermes locator requires the /content pointer",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Strict D1 refusal (search)
// ---------------------------------------------------------------------------

/// `--strict-snapshot` + Hermes: refuse before `effective_mode`, so no cache,
/// no live handle and no copy is ever opened (design §6.2).
pub(crate) fn strict_d1_outcome(source: &SourceConfig) -> SourceOutcome {
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status::UNAVAILABLE,
        code: Some(codes::DB_UNAVAILABLE),
        detail: Some(serde_json::json!({
            "reason": "strict_snapshot_unsupported_for_hermes_db",
            "strict_snapshot": "unsupported",
        })),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(
            "--strict-snapshot is not supported for hermes live databases \
             (strict_snapshot_unsupported_for_hermes_db)"
                .to_string(),
        ),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}
