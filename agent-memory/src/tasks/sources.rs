//! Read-only collectors. Every collector returns a [`Collected`] bundle and is
//! labelled `self-reported`; none of them writes to an observed store.
//!
//! Body columns are never selected: the kanban reader probes columns before
//! selecting, the AM workspace reader reuses the existing internal
//! `learning workspace` projection (already metadata-only), and the OCSR
//! reader parses ledger lines (task metadata only). The Antigravity history
//! line is deliberately NOT wired here: it has no reliable task events
//! (am-project decision, see the pilot reports).

use super::model::{
    Event, Registration, SourceStatus, UnboundActivity, DEFAULT_HEARTBEAT_WINDOW_SECONDS,
};
use serde_json::Value;
use std::path::Path;

/// One collector's full output, ready for [`super::assemble_document`].
pub struct Collected {
    pub source: &'static str,
    pub events: Vec<Event>,
    pub registrations: Vec<Registration>,
    pub status: SourceStatus,
    pub unbound: Vec<UnboundActivity>,
}

fn rfc3339_to_epoch(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

// ---------------------------------------------------------------------------
// AM learning workspace tasks (reuses the existing internal projection)
// ---------------------------------------------------------------------------

pub const AM_WORKSPACE_SOURCE: &str = "am-workspace";

/// Map an existing `learning workspace` report onto observation events.
/// Read-only: the report is the store's own projection; nothing is written.
pub fn am_workspace(report: &crate::learning::task::WorkspaceReport) -> Collected {
    const SOURCE: &str = AM_WORKSPACE_SOURCE;
    let mut events = Vec::new();
    let mut registrations = Vec::new();
    let status = SourceStatus::new(SOURCE, "ok");
    for row in &report.tasks {
        let registration = Registration::new(format!("am:{}", row.candidate_id))
            .with_alias(row.candidate_id.clone())
            .with_title(&row.claim)
            .with_owner(row.owner.as_deref());
        registrations.push(registration);
        let Some(last) = row.last_event.as_ref() else {
            continue;
        };
        let kind = match row.state.as_str() {
            // The derived projection spells the claim state `active`
            // (`learning::task::TASK_STATE_ACTIVE`); old reports said
            // `claimed`. Both are the same lifecycle action.
            "active" | "claimed" => Some("claim"),
            "done" => Some("accept"),
            "abandoned" => Some("abandon"),
            // `stale` is a time-derived projection, not a separate action: the
            // row still carries the owner and the last real event. Emitting
            // the last known claim keeps the acceptance projection alive;
            // dropping it made the downstream view report
            // `source-unavailable` freshness and lose the `claimed` state for
            // a task that was merely past its TTL. Freshness stays its own
            // axis and reads `stale` from the old timestamp downstream.
            "stale" => Some("claim"),
            // Anything unknown is not invented.
            _ => None,
        };
        let Some(kind) = kind else { continue };
        let ts = rfc3339_to_epoch(&last.recorded_at).unwrap_or(0);
        let mut event = Event::new(
            format!(
                "{SOURCE}|{}|{}|{}",
                row.candidate_id, row.state, last.event_seq
            ),
            SOURCE,
            kind,
            ts,
        )
        .with_task(format!("am:{}", row.candidate_id))
        .with_seq(last.event_seq);
        if !last.actor.is_empty() {
            event = event.with_meta("actor", Value::String(last.actor.clone()));
        }
        events.push(event);
    }
    Collected {
        source: SOURCE,
        events,
        registrations,
        status,
        unbound: Vec::new(),
    }
}

/// Convenience wrapper: open the learning store read-only and project.
pub fn am_workspace_from_root(root: &Path) -> Result<Collected, String> {
    let store = crate::learning::store::LearningStore::open_read_only(root)
        .map_err(|err| format!("learning store: {err}"))?;
    let now = chrono::Utc::now().fixed_offset();
    let report = store
        .workspace(None, now, crate::learning::DEFAULT_STALE_DAYS)
        .map_err(|err| format!("learning workspace: {err}"))?;
    Ok(am_workspace(&report))
}

/// Degrade an AM workspace source that cannot be opened or projected (missing,
/// locked or damaged `learning.db`) to `source-unavailable` instead of failing
/// the whole `tasks` view: a source that fails degrades to source-unavailable
/// without poisoning the document (the `call_surface` contract).
pub fn am_workspace_unavailable(root: &Path, error: &str) -> Collected {
    let mut status = SourceStatus::new(AM_WORKSPACE_SOURCE, "ok");
    Collected {
        source: AM_WORKSPACE_SOURCE,
        events: Vec::new(),
        registrations: Vec::new(),
        status: status_with(
            &mut status,
            "source-unavailable",
            &format!("{}: {error}", root.display()),
        ),
        unbound: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Hermes kanban (SQLite `mode=ro`, column probing, schema-drift tolerant)
// ---------------------------------------------------------------------------

pub const HERMES_KANBAN_SOURCE: &str = "hermes-kanban";

/// How long the kanban reader waits for a concurrent writer before degrading
/// to `source-unavailable`. The board is written by a live host; a brief lock
/// must not turn into a hard error (or a panic).
const KANBAN_BUSY_TIMEOUT_MS: u64 = 2_000;

struct Columns(BTreeSet<String>);

impl Columns {
    /// Probe the column names of one table. A locked or damaged board is an
    /// error, never a panic: [`hermes_kanban`] degrades to `source-unavailable`.
    fn probe(conn: &rusqlite::Connection, table: &str) -> Result<Self, rusqlite::Error> {
        let mut stmt = conn.prepare(&format!("pragma table_info({table})"))?;
        let names: BTreeSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|row| row.ok())
            .collect();
        Ok(Self(names))
    }

    fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }
}

/// SQLite selector: `column AS alias` for present columns, `NULL AS alias` for
/// absent ones (older boards predate newer columns; the alias stays stable).
fn select_expr(columns: &Columns, wanted: &[(&str, &str)]) -> String {
    wanted
        .iter()
        .map(|(name, alias)| {
            if columns.has(name) {
                format!("{name} as {alias}")
            } else {
                format!("NULL as {alias}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn hermes_kanban(db_path: &Path) -> Collected {
    const SOURCE: &str = HERMES_KANBAN_SOURCE;
    let mut status = SourceStatus::new(SOURCE, "ok");
    if !db_path.is_file() {
        return Collected {
            source: SOURCE,
            events: Vec::new(),
            registrations: Vec::new(),
            status: status_with(&mut status, "source-unavailable", "kanban db absent"),
            unbound: Vec::new(),
        };
    }
    let conn = match rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(error) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", &error.to_string()),
                unbound: Vec::new(),
            };
        }
    };
    // A locked board must degrade, never hang or panic: wait up to
    // [`KANBAN_BUSY_TIMEOUT_MS`] for a concurrent writer, forbid writes, and
    // read everything inside one deferred transaction (a consistent snapshot
    // that takes no locks until the first read). Every failure below this
    // point returns `source-unavailable`.
    let ready = conn
        .busy_timeout(std::time::Duration::from_millis(KANBAN_BUSY_TIMEOUT_MS))
        .and_then(|()| conn.execute_batch("PRAGMA query_only=ON;"))
        .and_then(|()| conn.execute_batch("BEGIN DEFERRED;"));
    if let Err(error) = ready {
        return Collected {
            source: SOURCE,
            events: Vec::new(),
            registrations: Vec::new(),
            status: status_with(&mut status, "source-unavailable", &error.to_string()),
            unbound: Vec::new(),
        };
    }
    let tables: BTreeSet<String> = match tables(&conn) {
        Ok(tables) => tables,
        Err(error) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", &error.to_string()),
                unbound: Vec::new(),
            };
        }
    };
    if !tables.contains("tasks") {
        return Collected {
            source: SOURCE,
            events: Vec::new(),
            registrations: Vec::new(),
            status: status_with(&mut status, "source-unavailable", "no tasks table"),
            unbound: Vec::new(),
        };
    }

    let mut events = Vec::new();
    let mut registrations = Vec::new();

    // tasks: metadata only (no body column is selected).
    let task_columns = match Columns::probe(&conn, "tasks") {
        Ok(columns) => columns,
        Err(error) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", &error.to_string()),
                unbound: Vec::new(),
            };
        }
    };
    let task_select = select_expr(
        &task_columns,
        &[
            ("id", "id"),
            ("title", "title"),
            ("assignee", "assignee"),
            ("status", "status"),
            ("created_at", "created_at"),
            ("completed_at", "completed_at"),
            ("last_heartbeat_at", "last_heartbeat_at"),
            ("current_run_id", "current_run_id"),
            ("session_id", "session_id"),
        ],
    );
    let task_rows = match conn.prepare(&format!("select {task_select} from tasks")) {
        Ok(mut stmt) => stmt.query_map([], kanban_task_row).map_or_else(
            |error| Err(error.to_string()),
            |rows| Ok(rows.filter_map(Result::ok).collect::<Vec<KanbanTaskRow>>()),
        ),
        Err(error) => Err(error.to_string()),
    };
    let task_rows = match task_rows {
        Ok(rows) => rows,
        Err(error) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", &error),
                unbound: Vec::new(),
            };
        }
    };
    if task_rows.is_empty() {
        return Collected {
            source: SOURCE,
            events: Vec::new(),
            registrations: Vec::new(),
            status: status_with(
                &mut status,
                "enabled-empty",
                "kanban enabled with zero rows; downgraded to history-only",
            ),
            unbound: Vec::new(),
        };
    }

    for row in &task_rows {
        let Some(id) = row.id.clone() else { continue };
        registrations.push(
            Registration::new(format!("kanban:{id}"))
                .with_alias(id.clone())
                .with_title(row.title.as_deref().unwrap_or(""))
                .with_owner(row.assignee.as_deref()),
        );
        // claim: task-level; carries the current run id when one is live.
        events.push(
            Event::new(
                format!(
                    "{SOURCE}|{id}|claim|{}",
                    row.assignee.clone().unwrap_or_default()
                ),
                SOURCE,
                "claim",
                row.created_at.unwrap_or(0),
            )
            .with_task(format!("kanban:{id}"))
            .with_execution_opt(row.current_run_id.map(|run| format!("kanban-run-{run}")))
            .with_meta_opt("actor", row.assignee.clone()),
        );
        if row.status.as_deref() == Some("done") {
            if let Some(completed) = row.completed_at {
                // kanban `done` is an explicit acceptance action (complete with
                // result evidence). tasks.current_run_id is cleared on
                // completion, so no run is synthesized here — the run line
                // comes from task_runs below.
                events.push(
                    Event::new(
                        format!("{SOURCE}|{id}|done|{completed}"),
                        SOURCE,
                        "accept",
                        completed,
                    )
                    .with_task(format!("kanban:{id}"))
                    .with_outcome("ok"),
                );
            }
        } else if let Some(beat) = row.last_heartbeat_at {
            events.push(
                Event::new(
                    format!("{SOURCE}|{id}|beat|{beat}"),
                    SOURCE,
                    "heartbeat",
                    beat,
                )
                .with_task(format!("kanban:{id}"))
                .with_execution_opt(row.current_run_id.map(|run| format!("kanban-run-{run}")))
                .with_session_opt(row.session_id.clone()),
            );
        }
    }

    // task_runs: the authoritative run line (started/ended/outcome/heartbeat).
    if tables.contains("task_runs") {
        let run_columns = match Columns::probe(&conn, "task_runs") {
            Ok(columns) => columns,
            Err(error) => {
                return Collected {
                    source: SOURCE,
                    events,
                    registrations,
                    status: status_with(&mut status, "source-unavailable", &error.to_string()),
                    unbound: Vec::new(),
                };
            }
        };
        if run_columns.has("id") && run_columns.has("task_id") {
            let run_select = select_expr(
                &run_columns,
                &[
                    ("id", "rid"),
                    ("task_id", "tid"),
                    ("started_at", "started"),
                    ("ended_at", "ended"),
                    ("outcome", "outcome"),
                    ("last_heartbeat_at", "rbeat"),
                ],
            );
            let mut stmt = match conn.prepare(&format!(
                "select {run_select} from task_runs where task_id in (select id from tasks)"
            )) {
                Ok(stmt) => stmt,
                Err(error) => {
                    return Collected {
                        source: SOURCE,
                        events,
                        registrations,
                        status: status_with(&mut status, "source-unavailable", &error.to_string()),
                        unbound: Vec::new(),
                    };
                }
            };
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<i64>>("rid")?,
                    row.get::<_, Option<String>>("tid")?,
                    row.get::<_, Option<i64>>("started")?,
                    row.get::<_, Option<i64>>("ended")?,
                    row.get::<_, Option<String>>("outcome")?,
                    row.get::<_, Option<i64>>("rbeat")?,
                ))
            });
            if let Ok(rows) = rows {
                for row in rows.filter_map(Result::ok) {
                    let (rid, tid, started, ended, outcome, rbeat) = row;
                    let Some(rid) = rid else { continue };
                    let running = started.is_some() && ended.is_none();
                    let mut meta = BTreeMap::new();
                    if let Some(started) = started {
                        meta.insert("started".to_string(), Value::from(started));
                    }
                    if let Some(rbeat) = rbeat {
                        meta.insert("heartbeat".to_string(), Value::from(rbeat));
                    }
                    events.push(
                        Event::new(
                            format!("{SOURCE}|run|{rid}"),
                            SOURCE,
                            if running { "start" } else { "end" },
                            if running {
                                started.unwrap_or(0)
                            } else {
                                ended.unwrap_or(started.unwrap_or(0))
                            },
                        )
                        .with_task(format!("kanban:{}", tid.unwrap_or_default()))
                        .with_execution(format!("kanban-run-{rid}"))
                        .with_outcome_opt(outcome)
                        .with_meta_map(meta),
                    );
                }
            }
        }
    }

    Collected {
        source: SOURCE,
        events,
        registrations,
        status,
        unbound: Vec::new(),
    }
}

#[derive(Debug, Default, Clone)]
struct KanbanTaskRow {
    id: Option<String>,
    title: Option<String>,
    assignee: Option<String>,
    status: Option<String>,
    created_at: Option<i64>,
    completed_at: Option<i64>,
    last_heartbeat_at: Option<i64>,
    current_run_id: Option<i64>,
    session_id: Option<String>,
}

fn kanban_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KanbanTaskRow> {
    Ok(KanbanTaskRow {
        id: row.get("id")?,
        title: row.get("title")?,
        assignee: row.get("assignee")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        completed_at: row.get("completed_at")?,
        last_heartbeat_at: row.get("last_heartbeat_at")?,
        current_run_id: row.get("current_run_id")?,
        session_id: row.get("session_id")?,
    })
}

fn tables(conn: &rusqlite::Connection) -> Result<BTreeSet<String>, rusqlite::Error> {
    let mut stmt = conn.prepare("select name from sqlite_master where type='table'")?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .filter_map(Result::ok)
        .collect();
    Ok(names)
}

// ---------------------------------------------------------------------------
// OCSR dispatch ledger tail
// ---------------------------------------------------------------------------

pub const OCSR_DISPATCH_SOURCE: &str = "ocsr-dispatch";

/// Parse the last `tail` lines of a `dispatch-log.jsonl`. Rows without a
/// `task_id` are skipped (they carry no task identity).
pub fn ocsr_dispatch(log_path: &Path, tail: usize) -> Collected {
    const SOURCE: &str = OCSR_DISPATCH_SOURCE;
    let mut status = SourceStatus::new(SOURCE, "ok");
    // Classify missing/non-file vs real I/O errors directly from metadata/open
    // so permission or device errors surface as unreadable rather than absent.
    match std::fs::metadata(log_path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", "dispatch log absent"),
                unbound: Vec::new(),
            };
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", "dispatch log absent"),
                unbound: Vec::new(),
            };
        }
        Err(error) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(
                    &mut status,
                    "source-unavailable",
                    &format!("dispatch log unreadable: {error}"),
                ),
                unbound: Vec::new(),
            };
        }
    }
    // A dispatch log grows without bound: read only the tail window instead of
    // the whole file (time and memory are now independent of its size).
    let bytes = match read_tail_bytes(log_path, tail) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The file disappeared between the existence check and the open:
            // still the "absent" state, never an I/O failure.
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(&mut status, "source-unavailable", "dispatch log absent"),
                unbound: Vec::new(),
            };
        }
        Err(error) => {
            return Collected {
                source: SOURCE,
                events: Vec::new(),
                registrations: Vec::new(),
                status: status_with(
                    &mut status,
                    "source-unavailable",
                    &format!("dispatch log unreadable: {error}"),
                ),
                unbound: Vec::new(),
            };
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail);
    let mut events = Vec::new();
    let mut registrations = Vec::new();
    let mut registered: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut parsed = 0usize;
    for line in &lines[start..] {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(task_id) = row.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        parsed += 1;
        let label = row.get("label").and_then(Value::as_str).unwrap_or("");
        let ts = row
            .get("ts")
            .and_then(Value::as_str)
            .and_then(rfc3339_to_epoch)
            .unwrap_or(0);
        let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("");
        let mapped = match outcome {
            "error" | "stall" | "path_collision" => "failed",
            "success" => "ok",
            _ => "unknown",
        };
        let execution_hash = format!("{SOURCE}|{task_id}|{label}|{ts}|{outcome}");
        // A dispatch log repeats a task id on every attempt; register it once
        // (which also keeps the redaction work to one call per task).
        if registered.insert(task_id.to_string()) {
            registrations.push(
                Registration::new(format!("ocsr:{task_id}"))
                    .with_alias(task_id.to_string())
                    .with_title(label),
            );
        }
        let mut event = Event::new(
            format!("{SOURCE}|{task_id}|row|{ts}|{outcome}"),
            SOURCE,
            "end",
            ts,
        )
        .with_task(format!("ocsr:{task_id}"))
        .with_execution(execution_hash)
        .with_outcome(mapped);
        if let Some(session) = row.get("resume_session").and_then(Value::as_str) {
            event = event.with_session(session.to_string());
        }
        events.push(event);
    }
    if parsed == 0 {
        status.status = "enabled-empty".to_string();
        status.detail = Some("no task_id rows in tail".to_string());
    }
    Collected {
        source: SOURCE,
        events,
        registrations,
        status,
        unbound: Vec::new(),
    }
}

/// Read at most the last `tail` lines of a file by seeking backwards in 64 KiB
/// chunks, stopping once `tail + 1` newline bytes (or the file start) are
/// covered. The returned bytes are a **suffix** of the file, so
/// `String::from_utf8_lossy(..).lines().rev().take(tail)` is exactly
/// `full_file.lines().rev().take(tail)`.
fn read_tail_bytes(path: &Path, tail: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    if tail == 0 {
        return Ok(Vec::new());
    }
    const CHUNK: u64 = 64 * 1024;
    let mut file = std::fs::File::open(path)?;
    let eof = file.seek(SeekFrom::End(0))?;
    if eof == 0 {
        return Ok(Vec::new());
    }
    // Pass 1: find the start offset covering at least `tail + 1` newlines with
    // one reusable 64 KiB scratch buffer (no O(N²) suffix recopying).
    let mut position = eof;
    let mut start_offset = 0u64;
    let mut newlines = 0usize;
    let wanted = tail.saturating_add(1);
    let mut scratch = vec![0u8; CHUNK as usize];
    while position > 0 && newlines < wanted {
        let span = position.min(CHUNK);
        let read_start = position - span;
        file.seek(SeekFrom::Start(read_start))?;
        let slice = &mut scratch[..span as usize];
        file.read_exact(slice)?;
        for (idx, &byte) in slice.iter().enumerate().rev() {
            if byte == b'\n' {
                newlines += 1;
                if newlines >= wanted {
                    start_offset = read_start + idx as u64 + 1;
                    break;
                }
            }
        }
        position = read_start;
    }
    // Pass 2: read `[start_offset, eof)` once into the output buffer.
    let suffix_len = eof.saturating_sub(start_offset) as usize;
    file.seek(SeekFrom::Start(start_offset))?;
    let mut buffer = vec![0u8; suffix_len];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

// ---------------------------------------------------------------------------
// OpenCode active sessions (explicit bindings only; never fabricates a task)
// ---------------------------------------------------------------------------

pub const OPENCODE_DIRECT_SOURCE: &str = "opencode-direct";

/// Build observations from a captured `GET /api/session/active` payload
/// (`{"data": {"ses_…": {"type": "running"}}, "observed_at": RFC3339}`).
/// Sessions without an explicit binding land in `unbound`; nothing is
/// invented. The payload may come from a file (fixtures/verification) or a
/// caller-supplied capture; this function performs no I/O.
pub fn opencode_direct(payload: &Value, bindings: &BTreeMap<String, String>) -> Collected {
    const SOURCE: &str = OPENCODE_DIRECT_SOURCE;
    let mut status = SourceStatus::new(SOURCE, "ok");
    let mut events = Vec::new();
    let mut registrations = Vec::new();
    let mut unbound = Vec::new();
    let Some(data) = payload.get("data").and_then(Value::as_object) else {
        status.status = "error".to_string();
        status.detail = Some("unexpected payload".to_string());
        return Collected {
            source: SOURCE,
            events,
            registrations,
            status,
            unbound,
        };
    };
    let observed_at = payload
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(rfc3339_to_epoch)
        .unwrap_or(0);
    for (session_id, info) in data {
        let Some(task_id) = bindings.get(session_id) else {
            unbound.push(UnboundActivity {
                source: SOURCE.to_string(),
                task_ref: None,
                kind: "observe".to_string(),
                session_id: Some(session_id.clone()),
                note: "unbound activity; explicit association required".to_string(),
            });
            continue;
        };
        registrations.push(Registration::new(format!("oc:{task_id}")).with_alias(task_id.clone()));
        let mut event = Event::new(
            format!("{SOURCE}|{session_id}|observe|{observed_at}"),
            SOURCE,
            "observe",
            observed_at,
        )
        .with_task(format!("oc:{task_id}"))
        .with_session(session_id.clone())
        .with_meta("state", info.get("type").cloned().unwrap_or(Value::Null));
        event.host = Some("opencode".to_string());
        events.push(event);
    }
    if data.is_empty() {
        status.detail = Some("no active sessions".to_string());
    }
    status.unbound_sessions = unbound.clone();
    Collected {
        source: SOURCE,
        events,
        registrations,
        status,
        unbound,
    }
}

// ---------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------

use std::collections::{BTreeMap, BTreeSet};

fn status_with(status: &mut SourceStatus, new_status: &str, detail: &str) -> SourceStatus {
    status.status = new_status.to_string();
    status.detail = Some(detail.to_string());
    status.clone()
}

/// Extension helpers kept private to this module's builders.
trait EventExt {
    fn with_execution_opt(self, execution_id: Option<String>) -> Self;
    fn with_session_opt(self, session_id: Option<String>) -> Self;
    fn with_outcome_opt(self, outcome: Option<String>) -> Self;
    fn with_meta_opt(self, key: &str, value: Option<String>) -> Self;
    fn with_meta_map(self, meta: BTreeMap<String, Value>) -> Self;
}

impl EventExt for Event {
    fn with_execution_opt(mut self, execution_id: Option<String>) -> Self {
        self.execution_id = execution_id;
        self
    }

    fn with_session_opt(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    fn with_outcome_opt(mut self, outcome: Option<String>) -> Self {
        self.outcome = outcome;
        self
    }

    fn with_meta_opt(mut self, key: &str, value: Option<String>) -> Self {
        if let Some(value) = value {
            self.meta.insert(key.to_string(), Value::String(value));
        }
        self
    }

    fn with_meta_map(mut self, meta: BTreeMap<String, Value>) -> Self {
        self.meta.extend(meta);
        self
    }
}

/// Default staleness window re-exported for CLI defaults.
pub const HEARTBEAT_WINDOW: u64 = DEFAULT_HEARTBEAT_WINDOW_SECONDS;

/// Default `--ocsr-tail`.
pub const OCSR_DEFAULT_TAIL: usize = 200;

#[cfg(test)]
mod tail_tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "am-tasks-tail-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn last_lines(text: &str, tail: usize) -> Vec<String> {
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(tail)..]
            .iter()
            .map(|line| line.to_string())
            .collect()
    }

    #[test]
    fn reverse_tail_seek_matches_str_lines_on_large_files() {
        for trailing_newline in [true, false] {
            let mut content = String::new();
            for index in 0..20_000 {
                content.push_str(&format!(
                    "{{\"task_id\":\"t{index}\",\"label\":\"job {index}\",\"outcome\":\"success\"}}\n"
                ));
            }
            if !trailing_newline {
                content.pop();
            }
            assert!(content.len() > 128 * 1024, "fixture must exceed 128 KiB");
            let dir = scratch(if trailing_newline { "nl" } else { "no-nl" });
            let path = dir.join("dispatch-log.jsonl");
            std::fs::write(&path, &content).expect("write log");

            for tail in [0usize, 1, 2, 199, 200, 19_999, 20_000, 20_001] {
                let bytes = read_tail_bytes(&path, tail).expect("tail read");
                let text = String::from_utf8(bytes).expect("ascii fixture");
                let actual: Vec<String> = text
                    .lines()
                    .collect::<Vec<_>>()
                    .iter()
                    .rev()
                    .take(tail)
                    .rev()
                    .map(|line| line.to_string())
                    .collect();
                assert_eq!(
                    actual,
                    last_lines(&content, tail),
                    "trailing_newline={trailing_newline} tail={tail}"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn ocsr_dispatch_registers_a_repeated_task_id_once() {
        let dir = scratch("dedup");
        let log = dir.join("dispatch-log.jsonl");
        std::fs::write(
            &log,
            concat!(
                "{\"task_id\":\"d1\",\"label\":\"first\",\"outcome\":\"success\"}\n",
                "{\"task_id\":\"d1\",\"label\":\"second\",\"outcome\":\"error\"}\n",
                "{\"task_id\":\"d2\",\"label\":\"third\",\"outcome\":\"success\"}\n",
            ),
        )
        .expect("log");
        let collected = ocsr_dispatch(&log, 200);
        assert_eq!(collected.status.status, "ok");
        assert_eq!(collected.events.len(), 3);
        assert_eq!(
            collected.registrations.len(),
            2,
            "one registration per task id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
