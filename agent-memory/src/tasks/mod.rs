//! Device task observability (read-only): unified task/run projection over
//! self-reported sources.
//!
//! Scope contract (feat/device-task-observability):
//! - Read-only. Nothing in this module writes a task store, a host database,
//!   or any observed source.
//! - Three independent columns: `acceptance` is driven only by claim/accept/
//!   abandon events; `run_state` only by identity-bearing start/end/heartbeat
//!   events; `freshness` only by event timestamps vs the observation window.
//!   An `exit 0` or a chat-reported "done" never promotes acceptance.
//! - Duplicate delivery is a no-op (`event_id` idempotency), out-of-order
//!   events are rebuilt by `(ts, seq, event_id)`, and full replays are
//!   byte-identical.
//! - Sessions that cannot be bound to a task stay unbound; the view never
//!   fabricates a task from a title, a cwd, or a last-active timestamp.
//! - Every source is a self-reported observer and is labelled as such.

pub mod model;
pub mod redact;
pub mod sources;

pub use model::{RunView, SourceStatus, TaskStore, TaskView, TasksView, UnboundActivity};
pub use redact::redact_json;

use std::collections::BTreeMap;

/// Output document for `agent-memory tasks --json`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TasksDocument {
    pub observer: String,
    pub now: i64,
    pub heartbeat_window_seconds: u64,
    pub sources: Vec<SourceStatus>,
    pub tasks: Vec<TaskView>,
    pub unbound_activities: Vec<UnboundActivity>,
}

/// Assemble the document from already-collected sources.
pub fn assemble_document(
    collected: Vec<sources::Collected>,
    now: i64,
    heartbeat_window_seconds: u64,
) -> TasksDocument {
    let mut store = TaskStore::new(now, heartbeat_window_seconds);
    let mut statuses = Vec::new();
    let mut unbound: Vec<UnboundActivity> = Vec::new();
    for collected in collected {
        for registration in &collected.registrations {
            store.register_task(
                &registration.task_id,
                collected.source,
                &registration.aliases,
                registration.title_hint.as_deref(),
                registration.owner.as_deref(),
                registration.parent_task_id.as_deref(),
            );
        }
        store.ingest(&collected.events);
        unbound.extend(collected.unbound.clone());
        statuses.push(collected.status.clone());
    }
    let view = store.project();
    let mut unbound_all = unbound;
    unbound_all.extend(view.unbound_activities);
    TasksDocument {
        observer: format!("agent-memory-tasks-{}", env!("CARGO_PKG_VERSION")),
        now,
        heartbeat_window_seconds,
        sources: statuses,
        tasks: view.tasks,
        unbound_activities: unbound_all,
    }
}

/// Error codes for the shared `tasks` processing path (CLI and MCP both use
/// this; codes are stable and documented in the README).
pub const TASKS_ERROR_NO_SOURCES: &str = "NO_SOURCES";
pub const TASKS_ERROR_INVALID_PARAM: &str = "INVALID_PARAM";

/// A usage error from the shared path. `code` is one of
/// `NO_SOURCES` / `INVALID_PARAM`.
#[derive(Debug, Clone)]
pub struct TasksError {
    pub code: &'static str,
    pub message: String,
}

impl From<String> for TasksError {
    fn from(message: String) -> Self {
        Self {
            code: TASKS_ERROR_INVALID_PARAM,
            message,
        }
    }
}

/// Explicit, caller-supplied observation sources. `None` fields are simply
/// absent; at least one source must be set or [`run_tasks_request`] fails
/// with `NO_SOURCES`.
#[derive(Debug, Clone, Default)]
pub struct TasksRequest {
    pub am_learning_root: Option<std::path::PathBuf>,
    pub kanban_db: Option<std::path::PathBuf>,
    pub ocsr_log: Option<std::path::PathBuf>,
    pub ocsr_tail: Option<usize>,
    /// Captured `GET /api/session/active` payload (no I/O is performed here).
    pub opencode_active_json: Option<serde_json::Value>,
    pub opencode_bindings: BTreeMap<String, String>,
    /// `None` = wall clock.
    pub now: Option<i64>,
    /// `None` = `DEFAULT_HEARTBEAT_WINDOW_SECONDS`.
    pub heartbeat_window_seconds: Option<u64>,
}

/// The shared processing path for `agent-memory tasks` (CLI) and the
/// `tasks_list` / `tasks_show` MCP tools. Strictly read-only.
pub fn run_tasks_request(request: &TasksRequest) -> Result<TasksDocument, TasksError> {
    let mut collected: Vec<sources::Collected> = Vec::new();
    if let Some(root) = &request.am_learning_root {
        // A learning store that cannot be opened or projected (missing,
        // locked or damaged `learning.db`) degrades this one source to
        // `source-unavailable`; it never aborts the whole view.
        collected.push(match sources::am_workspace_from_root(root) {
            Ok(collected) => collected,
            Err(error) => sources::am_workspace_unavailable(root, &error),
        });
    }
    if let Some(db) = &request.kanban_db {
        collected.push(sources::hermes_kanban(db));
    }
    if let Some(log) = &request.ocsr_log {
        collected.push(sources::ocsr_dispatch(
            log,
            request.ocsr_tail.unwrap_or(sources::OCSR_DEFAULT_TAIL),
        ));
    }
    if let Some(payload) = &request.opencode_active_json {
        collected.push(sources::opencode_direct(
            payload,
            &request.opencode_bindings,
        ));
    }
    if collected.is_empty() {
        return Err(TasksError {
            code: TASKS_ERROR_NO_SOURCES,
            message: "tasks: at least one source is required".to_string(),
        });
    }
    let now = request
        .now
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let window = request
        .heartbeat_window_seconds
        .unwrap_or(model::DEFAULT_HEARTBEAT_WINDOW_SECONDS);
    Ok(assemble_document(collected, now, window))
}
