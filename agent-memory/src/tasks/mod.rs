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

pub use model::{
    RunView, SourceStatus, TaskStore, TaskView, TasksView, UnboundActivity,
};
pub use redact::redact_json;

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
