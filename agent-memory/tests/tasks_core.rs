//! Synthetic acceptance tests for the device task observability module
//! (ported from the pilot's test suite, one positive + one negative per
//! case), plus a real-board reconciliation test against the am-pilot board
//! (`#[ignore]`d: run explicitly with `cargo test -- --ignored`).

use agent_memory::tasks::assemble_document;
use agent_memory::tasks::model::{
    ArtifactRef, Event, Registration, TaskStore, DEFAULT_HEARTBEAT_WINDOW_SECONDS,
};
use agent_memory::tasks::redact::redact_json;
use agent_memory::tasks::sources::{
    am_workspace, hermes_kanban, ocsr_dispatch, opencode_direct, OPENCODE_DIRECT_SOURCE,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const T0: i64 = 1_800_000_000;
const NOW: i64 = T0 + 900;
const WINDOW: u64 = DEFAULT_HEARTBEAT_WINDOW_SECONDS;

fn ev(id: &str, kind: &str, ts: i64, task_ref: &str) -> Event {
    Event::new(id, "test", kind, ts).with_task(task_ref)
}

#[test]
fn duplicate_delivery_is_a_noop() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    let first = store.ingest(&[ev("e1", "start", T0, "t1").with_execution("x")]);
    let again = store.ingest(&[ev("e1", "start", T0, "t1").with_execution("x")]);
    let new_id = store.ingest(&[ev("e2", "end", T0 + 10, "t1")
        .with_execution("x")
        .with_outcome("ok")]);
    assert_eq!(first.added, 1);
    assert_eq!(again.duplicated, 1);
    assert_eq!(again.added, 0);
    assert_eq!(new_id.added, 1);
    let view = store.project();
    assert_eq!(view.tasks.len(), 1);
    assert_eq!(view.tasks[0].runs.len(), 1);
}

#[test]
fn out_of_order_events_rebuild_by_timestamp() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    store.ingest(&[
        ev("end", "end", T0 + 30, "t1")
            .with_execution("x")
            .with_outcome("ok"),
        ev("start", "start", T0, "t1").with_execution("x"),
    ]);
    let task = &store.project().tasks[0];
    let run = &task.runs[0];
    assert_eq!(run.started, Some(T0));
    assert_eq!(run.ended, Some(T0 + 30));
    assert_eq!(run.status, "stopped");
}

#[test]
fn full_replay_is_identical() {
    let events = || {
        vec![
            Event::new("a", "s", "claim", T0)
                .with_task("t1")
                .with_meta("actor", json!("opencode:one")),
            ev("b", "start", T0 + 5, "t1").with_execution("r1"),
            ev("c", "heartbeat", T0 + 30, "t1").with_execution("r1"),
            ev("d", "end", T0 + 60, "t1")
                .with_execution("r1")
                .with_outcome("ok"),
        ]
    };
    let run = |events: &[Event]| {
        let mut store = TaskStore::new(NOW, WINDOW);
        store.register_task("t1", "s", &[], None, None, None);
        store.ingest(events);
        serde_json::to_string(&store.project()).expect("serialise")
    };
    let once = run(&events());
    let twice = run(&[events(), events()].concat());
    assert_eq!(once, twice, "replay must be idempotent");
}

#[test]
fn parent_exit_child_alive() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("parent", "s", &[], None, None, None);
    store.register_task("child", "s", &[], None, None, Some("parent"));
    store.ingest(&[
        ev("pe", "end", T0 + 10, "parent")
            .with_execution("p1")
            .with_outcome("ok"),
        ev("cs", "start", T0 + 5, "child").with_execution("c1"),
        ev("cb", "heartbeat", NOW - 30, "child").with_execution("c1"),
    ]);
    let view = store.project();
    let by_id = |id: &str| view.tasks.iter().find(|t| t.task_id == id).expect("task");
    assert_eq!(by_id("parent").run_state, "stopped");
    assert_eq!(by_id("child").run_state, "running");
    assert_eq!(by_id("child").parent_task_id.as_deref(), Some("parent"));
}

#[test]
fn process_failure_marks_failed_but_ok_does_not() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    store.register_task("t2", "s", &[], None, None, None);
    store.ingest(&[
        ev("s1", "start", T0, "t1").with_execution("r"),
        ev("e1", "end", T0 + 5, "t1")
            .with_execution("r")
            .with_outcome("failed"),
        ev("s2", "start", T0, "t2").with_execution("r"),
        ev("e2", "end", T0 + 5, "t2")
            .with_execution("r")
            .with_outcome("ok"),
    ]);
    let view = store.project();
    let by_id = |id: &str| view.tasks.iter().find(|t| t.task_id == id).expect("task");
    assert_eq!(by_id("t1").run_state, "failed");
    assert_eq!(by_id("t2").run_state, "stopped");
}

#[test]
fn exit_zero_does_not_promote_acceptance() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    store.register_task("t2", "s", &[], None, None, None);
    store.ingest(&[
        Event::new("c1", "s", "claim", T0)
            .with_task("t1")
            .with_meta("actor", json!("a")),
        ev("x1", "end", T0 + 5, "t1")
            .with_execution("r")
            .with_outcome("ok"),
        Event::new("c2", "s", "claim", T0)
            .with_task("t2")
            .with_meta("actor", json!("a")),
        Event::new("a2", "s", "accept", T0 + 6).with_task("t2"),
    ]);
    let view = store.project();
    let by_id = |id: &str| view.tasks.iter().find(|t| t.task_id == id).expect("task");
    assert_eq!(by_id("t1").acceptance, "claimed");
    assert_eq!(by_id("t1").run_state, "stopped");
    assert_eq!(by_id("t2").acceptance, "accepted");
}

#[test]
fn heartbeat_loss_marks_unknown_and_stale() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    store.register_task("t2", "s", &[], None, None, None);
    store.ingest(&[
        ev("s1", "start", T0, "t1").with_execution("r"),
        ev("h1", "heartbeat", T0 + 10, "t1").with_execution("r"),
        ev("s2", "start", NOW - 60, "t2").with_execution("r"),
        ev("h2", "heartbeat", NOW - 30, "t2").with_execution("r"),
    ]);
    let view = store.project();
    let by_id = |id: &str| view.tasks.iter().find(|t| t.task_id == id).expect("task");
    assert_eq!(by_id("t1").run_state, "unknown");
    assert_eq!(by_id("t1").observation.freshness, "stale");
    assert_eq!(by_id("t2").run_state, "running");
    assert_eq!(by_id("t2").observation.freshness, "fresh");
}

#[test]
fn signed_epoch_and_unsigned_window_cover_their_full_ranges() {
    for (now, observed, window, expected_run, expected_freshness) in [
        (i64::MIN, 1, 1, "running", "fresh"),
        (i64::MAX, i64::MIN, u64::MAX, "running", "fresh"),
        (i64::MAX, i64::MIN, u64::MAX - 1, "unknown", "stale"),
    ] {
        let mut store = TaskStore::new(now, window);
        store.register_task("t", "s", &[], None, None, None);
        store.ingest(&[ev("h", "heartbeat", observed, "t").with_execution("r")]);
        let view = store.project();
        assert_eq!(view.tasks[0].run_state, expected_run);
        assert_eq!(view.tasks[0].observation.freshness, expected_freshness);
    }
}

#[test]
fn two_tasks_share_one_session_without_merging() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    store.register_task("t2", "s", &[], None, None, None);
    store.ingest(&[
        ev("a", "start", T0, "t1")
            .with_execution("ses:one")
            .with_session("ses:one"),
        ev("b", "start", T0 + 1, "t2")
            .with_execution("ses:one")
            .with_session("ses:one"),
    ]);
    let view = store.project();
    assert_eq!(view.tasks.len(), 2);
    assert!(view.tasks.iter().all(|t| t
        .runs
        .iter()
        .all(|r| r.session_id.as_deref() == Some("ses:one"))));
}

#[test]
fn same_title_hint_never_merges_tasks() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task(
        "t1",
        "s",
        &["dup".to_string()],
        Some("same claim"),
        None,
        None,
    );
    store.register_task(
        "t2",
        "s",
        &["dup".to_string()],
        Some("same claim"),
        None,
        None,
    );
    store.ingest(&[ev("a", "claim", T0, "t1"), ev("b", "claim", T0, "t2")]);
    let view = store.project();
    assert_eq!(view.tasks.len(), 2);
    assert_eq!(view.tasks[0].title_hint, view.tasks[1].title_hint);
}

#[test]
fn redaction_drops_bodies_and_masks_paths() {
    let dirty = json!({
        "prompt": "C:\\Users\\demo_user\\secret\\plan.md do things",
        "body": "internal reasoning text",
        "artifact_ref": {"reference": "sha256:deadbeef", "kind": "log", "sha256": "deadbeef", "status": "verified"},
    });
    let clean = redact_json(&dirty);
    let blob = clean.to_string();
    assert!(!blob.contains("C:\\Users"));
    assert_eq!(clean["prompt"], json!("<redacted:body>"));
    assert_eq!(clean["body"], json!("<redacted:body>"));
    assert_eq!(clean["artifact_ref"], dirty["artifact_ref"]);
}

#[test]
fn failing_source_cannot_poison_the_view() {
    let broken = hermes_kanban(Path::new("Z:/definitely/absent/kanban.db"));
    assert_eq!(broken.status.status, "source-unavailable");
    assert_eq!(broken.source, "hermes-kanban");

    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("am:x", "am-workspace", &["x".to_string()], None, None, None);
    store.ingest(&[Event::new("e", "am-workspace", "claim", T0).with_task("am:x")]);
    let view = store.project();
    assert!(view.tasks.iter().any(|t| t.task_id == "am:x"));
}

#[test]
fn unbound_session_is_listed_and_never_fabricated() {
    let payload = json!({
        "data": {"ses_unknown": {"type": "running"}},
        "observed_at": "2026-11-29T00:00:00Z",
    });
    let collected = opencode_direct(&payload, &BTreeMap::new());
    assert!(collected.events.is_empty());
    assert!(collected.registrations.is_empty());
    assert_eq!(collected.status.status, "ok");
    assert_eq!(collected.unbound.len(), 1);
    assert_eq!(
        collected.unbound[0].session_id.as_deref(),
        Some("ses_unknown")
    );
    assert_eq!(collected.source, OPENCODE_DIRECT_SOURCE);
}

fn workspace_report_fixture() -> agent_memory::learning::task::WorkspaceReport {
    let last_event = agent_memory::learning::task::TaskEventSummary {
        kind: "claim".to_string(),
        actor: "opencode:pilot".to_string(),
        event_seq: 4,
        recorded_at: "2026-11-29T00:00:00Z".to_string(),
    };
    agent_memory::learning::task::WorkspaceReport {
        ok: true,
        root: "fixture".to_string(),
        header: String::new(),
        generated_at: "2026-11-29T00:00:00Z".to_string(),
        stale_days: 30,
        now: "2026-11-29T00:00:00Z".to_string(),
        total: 1,
        tasks: vec![agent_memory::learning::task::WorkspaceTaskRow {
            candidate_id: "cand_1".to_string(),
            claim: "pilot task".to_string(),
            state: "claimed".to_string(),
            created_by: Some("opencode:pilot".to_string()),
            owner: Some("opencode:pilot".to_string()),
            last_event: Some(last_event),
            last_validation: None,
            reuse_total: 0,
            event_total: 1,
            distilled_into: Vec::new(),
            self_validated: false,
        }],
    }
}

#[test]
fn am_workspace_adapter_maps_claim_events() {
    let collected = am_workspace(&workspace_report_fixture());
    assert_eq!(collected.status.status, "ok");
    assert_eq!(collected.events.len(), 1);
    assert_eq!(collected.events[0].kind, "claim");
    assert_eq!(collected.registrations[0].task_id, "am:cand_1");
}

#[test]
fn am_workspace_adapter_maps_the_active_state_to_a_claim() {
    // The derived projection spells the claim state `active`
    // (learning::task::TASK_STATE_ACTIVE); the adapter must map it to a
    // claim event exactly like the legacy `claimed` spelling.
    let mut report = workspace_report_fixture();
    report.tasks[0].state = "active".to_string();
    let collected = am_workspace(&report);
    assert_eq!(collected.events.len(), 1);
    assert_eq!(collected.events[0].kind, "claim");
}

#[test]
fn am_workspace_adapter_rejects_unknown_state_silently() {
    let mut report = workspace_report_fixture();
    report.tasks[0].state = "parked".to_string();
    let collected = am_workspace(&report);
    assert!(collected.events.is_empty());
}

#[test]
fn a_stale_workspace_row_keeps_the_known_claim_and_reads_stale_freshness() {
    // `stale` is a time projection over a row that still carries its owner and
    // last real event. Dropping the observation used to lose both the
    // `claimed` acceptance and any freshness at all: the downstream view read
    // zero events as `source-unavailable` instead of a stale-but-claimed
    // task.
    let mut report = workspace_report_fixture();
    report.tasks[0].state = "stale".to_string();
    let collected = am_workspace(&report);
    assert_eq!(collected.events.len(), 1, "the last known claim survives");
    assert_eq!(collected.events[0].kind, "claim");

    // Through the projection: acceptance stays `claimed` AND freshness reads
    // `stale` (the event timestamp is past the window) — both axes at once.
    let view = assemble_document(
        vec![collected],
        T0 + 3_600,
        DEFAULT_HEARTBEAT_WINDOW_SECONDS,
    );
    assert_eq!(view.tasks.len(), 1);
    let task = &view.tasks[0];
    assert_eq!(task.acceptance, "claimed", "{:?}", task.acceptance);
    assert_eq!(task.observation.freshness, "stale");
    assert_ne!(
        task.observation.freshness, "source-unavailable",
        "a known-claim row is not a source outage"
    );
}

#[test]
fn a_failed_am_learning_root_degrades_to_source_unavailable() {
    use agent_memory::tasks::{run_tasks_request, TasksRequest};

    // A learning root without a learning.db must degrade its own source only:
    // the kanban board in the same request stays fully readable, and the call
    // succeeds (NO_SOURCES is about missing arguments, not failing sources).
    let tmp = scratch_dir("am-degrade");
    let board = tmp.join("kanban.db");
    let conn = rusqlite::Connection::open(&board).expect("open");
    conn.execute_batch(KANBAN_NEW_SCHEMA).expect("schema");
    conn.execute(
        "INSERT INTO tasks VALUES ('k1','degrade pilot','hermes:one','open',?,?,?,NULL,NULL,NULL)",
        [T0, T0 + 10, T0 + 5],
    )
    .expect("task row");
    drop(conn);

    let request = TasksRequest {
        am_learning_root: Some(tmp.join("no-learning-here")),
        kanban_db: Some(board.clone()),
        ..TasksRequest::default()
    };
    let document = run_tasks_request(&request).expect("a failing source must not fail the call");
    let am = document
        .sources
        .iter()
        .find(|source| source.source == "am-workspace")
        .expect("am-workspace source line");
    assert_eq!(am.status, "source-unavailable");
    assert!(am.detail.is_some());
    let kanban = document
        .sources
        .iter()
        .find(|source| source.source == "hermes-kanban")
        .expect("kanban source line");
    assert_eq!(kanban.status, "ok");
    assert_eq!(document.tasks.len(), 1);
    assert_eq!(document.tasks[0].task_id, "kanban:k1");

    let _ = std::fs::remove_file(&board);
}

const KANBAN_NEW_SCHEMA: &str = "CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT, assignee TEXT, status TEXT, created_at INTEGER, completed_at INTEGER, last_heartbeat_at INTEGER, current_run_id INTEGER, session_id TEXT, parent_id TEXT); CREATE TABLE task_runs (id INTEGER PRIMARY KEY, task_id TEXT, status TEXT, started_at INTEGER, ended_at INTEGER, outcome TEXT, last_heartbeat_at INTEGER);";

const KANBAN_LEGACY_SCHEMA: &str = "CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT, assignee TEXT, status TEXT, created_at INTEGER, completed_at INTEGER);";

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("am-tasks-test-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    dir
}

#[test]
fn kanban_empty_board_downgrades_to_history_only() {
    let tmp = scratch_dir("empty");
    let db = tmp.join("kanban.db");
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute_batch(KANBAN_NEW_SCHEMA).expect("schema");
    drop(conn);
    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "enabled-empty");
    assert!(collected.events.is_empty());
    let _ = std::fs::remove_file(&db);
}

#[test]
fn kanban_corrupt_db_degrades_to_source_unavailable_without_panicking() {
    let tmp = scratch_dir("corrupt");
    let db = tmp.join("kanban.db");
    // A damaged file (not a SQLite header) must degrade the source, never
    // panic the collector.
    std::fs::write(&db, b"this is not a sqlite database at all").expect("write");
    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "source-unavailable");
    assert!(collected.events.is_empty());
    assert!(collected.status.detail.is_some());
    let _ = std::fs::remove_file(&db);
}

#[test]
fn kanban_locked_db_degrades_to_source_unavailable_without_panicking() {
    let tmp = scratch_dir("locked");
    let db = tmp.join("kanban.db");
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute_batch(KANBAN_NEW_SCHEMA).expect("schema");
    drop(conn);
    // Hold an exclusive lock from a foreign connection: the reader must wait
    // its (short) busy timeout and degrade, never panic or hang forever.
    let locker = rusqlite::Connection::open(&db).expect("locker");
    locker.execute_batch("BEGIN EXCLUSIVE;").expect("lock");
    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "source-unavailable");
    assert!(collected.events.is_empty());
    locker.execute_batch("ROLLBACK;").expect("unlock");
    drop(locker);
    // After the lock is gone the same board reads fine.
    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "enabled-empty");
    let _ = std::fs::remove_file(&db);
}

#[test]
fn kanban_rows_map_to_claim_accept_and_runs() {
    let tmp = scratch_dir("rows");
    let db = tmp.join("kanban.db");
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute_batch(KANBAN_NEW_SCHEMA).expect("schema");
    conn.execute(
        "INSERT INTO tasks VALUES ('k1','accept pilot','hermes:one','done',?,?,?,2,'ses',NULL)",
        [T0, T0 + 100, T0 + 90],
    )
    .expect("task row");
    conn.execute(
        "INSERT INTO task_runs VALUES (1,'k1','blocked',?,?,?,?)",
        rusqlite::params![T0 + 10, T0 + 40, "blocked", T0 + 20],
    )
    .expect("run row 1");
    conn.execute(
        "INSERT INTO task_runs VALUES (2,'k1','done',?,?,?,?)",
        rusqlite::params![T0 + 50, T0 + 100, "completed", T0 + 90],
    )
    .expect("run row 2");
    drop(conn);

    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "ok", "{:?}", collected.status);
    let view = assemble_document(vec![collected], T0 + 120, DEFAULT_HEARTBEAT_WINDOW_SECONDS);
    assert_eq!(view.tasks.len(), 1);
    let task = &view.tasks[0];
    assert_eq!(
        task.acceptance, "accepted",
        "explicit kanban done → accepted"
    );
    assert_eq!(task.run_state, "stopped", "a blocked run is not failed");
    assert_eq!(task.runs.len(), 2, "each real run row is its own bucket");
    let mut outcomes: Vec<&str> = task
        .runs
        .iter()
        .filter_map(|r| r.outcome.as_deref())
        .collect();
    outcomes.sort_unstable();
    assert_eq!(outcomes, ["blocked", "completed"]);
    assert!(task
        .runs
        .iter()
        .all(|r| r.started.is_some() && r.ended.is_some()));
    assert_eq!(task.observation.authority, "self-reported");
    let _ = std::fs::remove_file(&db);
}

#[test]
fn kanban_legacy_schema_still_reads() {
    let tmp = scratch_dir("legacy");
    let db = tmp.join("kanban.db");
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute_batch(KANBAN_LEGACY_SCHEMA).expect("schema");
    conn.execute(
        "INSERT INTO tasks VALUES ('k2','legacy board',NULL,'done',?,?)",
        [T0, T0 + 5],
    )
    .expect("row");
    drop(conn);
    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "ok");
    assert!(collected
        .registrations
        .iter()
        .any(|r| r.task_id == "kanban:k2"));
    let _ = std::fs::remove_file(&db);
}

#[test]
fn ocsr_dispatch_rows_map_to_end_events() {
    let tmp = scratch_dir("ocsr");
    let log = tmp.join("dispatch-log.jsonl");
    let line1 = r#"{"task_id":"d1","label":"job","ts":"2026-11-28T15:00:00Z","outcome":"success","resume_session":"ses_x"}"#;
    let line2 = r#"{"label":"no-task-id","ts":"2026-11-28T15:01:00Z","outcome":"success"}"#;
    let line3 = r#"{"task_id":"d2","label":"bad","ts":"2026-11-28T15:02:00Z","outcome":"error"}"#;
    std::fs::write(&log, format!("{line1}\n{line2}\n{line3}\n")).expect("log");
    let collected = ocsr_dispatch(&log, 200);
    assert_eq!(collected.status.status, "ok");
    assert_eq!(collected.events.len(), 2);
    let outcomes: BTreeMap<String, Option<String>> = collected
        .events
        .iter()
        .map(|e| (e.task_ref.clone().expect("task ref"), e.outcome.clone()))
        .collect();
    assert_eq!(outcomes["ocsr:d1"].as_deref(), Some("ok"));
    assert_eq!(outcomes["ocsr:d2"].as_deref(), Some("failed"));
    let _ = std::fs::remove_file(&log);
}

#[test]
fn registration_hints_are_redacted() {
    let registration =
        Registration::new("kanban:t1").with_title("review C:\\Users\\demo_user\\secret\\plan.md");
    assert!(!registration
        .title_hint
        .as_deref()
        .unwrap_or("")
        .contains("C:\\Users"));
    assert!(registration
        .title_hint
        .as_deref()
        .unwrap_or("")
        .contains("<redacted:path>"));
}

#[test]
fn artifacts_keep_only_ref_type_hash_status() {
    let mut store = TaskStore::new(NOW, WINDOW);
    store.register_task("t1", "s", &[], None, None, None);
    let mut event = ev("f", "artifact", T0 + 1, "t1").with_execution("r");
    event.artifact = Some(ArtifactRef {
        reference: "sha256:abc".to_string(),
        kind: Some("report".to_string()),
        sha256: Some("abc".to_string()),
        status: "verified".to_string(),
    });
    store.ingest(&[event]);
    let view = store.project();
    let artifacts = &view.tasks[0].runs[0].artifacts;
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].reference, "sha256:abc");
    assert_eq!(artifacts[0].status, "verified");
}

/// Real-board reconciliation against the am-pilot pilot board. Requires the
/// board to exist; ignored by default so CI never touches a real store.
///
/// Run: `cargo test --test tasks_core -- --ignored real_board` (set
/// `AM_PILOT_KANBAN_DB` or rely on `%HERMES_HOME%`).
#[test]
#[ignore = "real board; run explicitly with --ignored"]
fn real_board_reconciliation_am_pilot() {
    let db = std::env::var("AM_PILOT_KANBAN_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let hermes = std::env::var("HERMES_HOME").expect("HERMES_HOME or AM_PILOT_KANBAN_DB");
            Path::new(&hermes)
                .join("kanban")
                .join("boards")
                .join("am-pilot")
                .join("kanban.db")
        });
    let collected = hermes_kanban(&db);
    assert_eq!(collected.status.status, "ok", "{:?}", collected.status);
    let view = assemble_document(
        vec![collected],
        chrono::Utc::now().timestamp(),
        DEFAULT_HEARTBEAT_WINDOW_SECONDS,
    );
    assert!(view.tasks.len() >= 2, "pilot board carries two tasks");
    for task in &view.tasks {
        assert!(
            task.task_id.starts_with("kanban:t_"),
            "stable id carries the real board task id: {}",
            task.task_id
        );
        assert_eq!(task.acceptance, "accepted", "both pilot tasks completed");
        assert_eq!(task.run_state, "stopped");
        assert_eq!(task.observation.authority, "self-reported");
        assert!(
            task.runs.iter().all(|run| run.status == "stopped"),
            "no synthetic running state on a completed board"
        );
    }
    let second = assemble_document(
        vec![hermes_kanban(&db)],
        chrono::Utc::now().timestamp(),
        DEFAULT_HEARTBEAT_WINDOW_SECONDS,
    );
    let first_json = serde_json::to_string(&view.tasks).expect("serialise");
    let second_json = serde_json::to_string(&second.tasks).expect("serialise");
    assert_eq!(first_json, second_json, "real-board replay is idempotent");
}
