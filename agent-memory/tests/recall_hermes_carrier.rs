//! D acceptance matrix (`AM-DESIGN-D-20261202`, §8).
//!
//! Every case here goes through the real `memory_search` / `memory_read` /
//! `memory_recent` entry points (`ops::execute`) or the real stdio MCP server.
//! Seams come from `#[cfg(feature = "test-hooks")]` (`recall::test_hooks`) and
//! are reset around every case.
//!
//! Platform: Windows uses directory junctions (no admin required) exactly as
//! the design's §1.6-4 measurement. Unix-only cases are compiled only on Unix.

#![cfg(feature = "test-hooks")]

use agent_memory::recall::carrier::Signal;
use agent_memory::recall::carrier::{self, FileIdentity, SignalSet};
use agent_memory::recall::config::load_config;
use agent_memory::recall::contract::{codes, is_error_code, IS_ERROR_CODES};
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::ops::{execute, ExecutionOptions, Op};
use agent_memory::recall::test_hooks as hooks;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn serial() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    hooks::reset_all();
    guard
}

struct ResetOnDrop;
impl Drop for ResetOnDrop {
    fn drop(&mut self) {
        hooks::reset_all();
    }
}

struct Home {
    dir: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        Home { dir, root }
    }

    fn db(&self) -> PathBuf {
        self.root.join("state.db")
    }

    fn config(&self, db: &Path) -> PathBuf {
        self.write_config(db, json!({}))
    }

    fn write_config(&self, db: &Path, source_extra: Value) -> PathBuf {
        let mut source = json!({
            "source_id": "hermes",
            "kind": "hermes",
            "root": self.root.to_string_lossy().replace('\\', "/"),
            "enabled": true,
            "db": db.to_string_lossy().replace('\\', "/"),
        });
        if let Value::Object(extra) = source_extra {
            for (key, value) in extra {
                source[key] = value;
            }
        }
        let config = json!({
            "version": 2,
            "sources": [source],
            "source_order": ["hermes"],
            "cache_root": self.dir.path().join("cache").to_string_lossy().replace('\\', "/"),
            "domain": "default",
            "telemetry": {"enabled": false},
            "interpreter": {"kb": {"command": "python", "args": ["-B"], "env": {}}},
        });
        let path = self.root.join(format!(
            "recall-{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
        path
    }
}

fn create_db(path: &Path, marker: &str) {
    create_db_rows(path, marker, 1, 3);
}

fn create_db_rows(path: &Path, marker: &str, sessions: usize, per_session: usize) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (
             id TEXT PRIMARY KEY, cwd TEXT, title TEXT,
             started_at REAL NOT NULL, ended_at REAL, last_activity_at REAL);
         CREATE TABLE messages (
             id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
             role TEXT NOT NULL, content TEXT, tool_call_id TEXT, tool_calls TEXT,
             tool_name TEXT, timestamp REAL NOT NULL,
             active INTEGER NOT NULL DEFAULT 1, compacted INTEGER NOT NULL DEFAULT 0,
             display_metadata TEXT, reasoning TEXT);",
    )
    .unwrap();
    for session in 0..sessions {
        conn.execute(
            "INSERT INTO sessions VALUES (?1, '/work', ?2, 100.0, NULL, ?3)",
            rusqlite::params![
                format!("sess-{session}"),
                format!("session {session}"),
                100.0 + session as f64
            ],
        )
        .unwrap();
        for index in 0..per_session {
            conn.execute(
                "INSERT INTO messages (session_id, role, content, timestamp) VALUES (?1,'user',?2,?3)",
                rusqlite::params![
                    format!("sess-{session}"),
                    format!("{marker} row {session}-{index}"),
                    100.0 + index as f64
                ],
            )
            .unwrap();
        }
    }
}

fn run(op: Op, request: &Value, config: &Path, options: ExecutionOptions) -> Value {
    let config = load_config(config).unwrap();
    execute(&config, op, request, &options).value
}

fn run_with_status(
    op: Op,
    request: &Value,
    config: &Path,
    options: ExecutionOptions,
) -> (Value, i32, bool) {
    let config = load_config(config).unwrap();
    let executed = execute(&config, op, request, &options);
    (executed.value, executed.exit_code, executed.is_error)
}

fn search(request: Value, config: &Path) -> Value {
    run(Op::Search, &request, config, ExecutionOptions::default())
}

fn read(request: Value, config: &Path) -> Value {
    run(Op::Read, &request, config, ExecutionOptions::default())
}

fn first_ref(response: &Value) -> Value {
    response["results"][0]["ref"].clone()
}

fn signal_classes(response: &Value) -> Vec<String> {
    response["detail"]["carrier"]["signals"]
        .as_array()
        .map(|signals| {
            signals
                .iter()
                .filter_map(|signal| signal["class"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}
fn version_marker(text: &str) -> Option<u32> {
    text.split("ver-").nth(1).and_then(|rest| {
        rest.chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect::<String>()
            .parse()
            .ok()
    })
}

fn signal_reasons(value: &Value) -> Vec<String> {
    let signals = value
        .get("detail")
        .and_then(|detail| detail.get("carrier"))
        .and_then(|carrier| carrier.get("signals"))
        .or_else(|| value.get("signals"));
    signals
        .and_then(Value::as_array)
        .map(|signals| {
            signals
                .iter()
                .filter_map(|signal| signal["reason"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Junction helpers (Windows)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn make_junction(link: &Path, target: &Path) {
    if link.exists() {
        remove_junction(link);
    }
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .status()
        .expect("run mklink");
    assert!(status.success(), "mklink /J failed for {link:?}");
}

#[cfg(windows)]
fn remove_junction(link: &Path) {
    let _ = Command::new("cmd")
        .args(["/C", "rmdir"])
        .arg(link)
        .stdout(Stdio::null())
        .status();
}

#[cfg(windows)]
fn repoint(link: &Path, target: &Path) {
    remove_junction(link);
    make_junction(link, target);
}

/// Arm a one-shot hook that runs `action` on the first invocation.
fn arm_once(name: &'static str, action: impl Fn() + Send + Sync + 'static) {
    let once = Arc::new(AtomicBool::new(false));
    hooks::set_hook(
        name,
        Some(Arc::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                action();
            }
        })),
    );
}

/// Capture `wal_checkpoint(TRUNCATE)` from the release hook (connection open,
/// transaction already ended). `busy` must be 0.
fn arm_release_checkpoint(db: &Path, once: bool) {
    let db = db.to_path_buf();
    let action = Arc::new(move || {
        let conn = Connection::open(&db).unwrap();
        conn.busy_timeout(std::time::Duration::from_millis(2000))
            .unwrap();
        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .unwrap();
        hooks::capture("release_checkpoint", json!({"busy": busy}));
    });
    if once {
        let once = Arc::new(AtomicBool::new(false));
        hooks::set_hook(
            "after_tx_release_hook",
            Some(Arc::new(move || {
                if !once.swap(true, Ordering::SeqCst) {
                    action();
                }
            })),
        );
    } else {
        hooks::set_hook("after_tx_release_hook", Some(action));
    }
}

// ---------------------------------------------------------------------------
// A1 — unrelated log/heartbeat writes are not carrier evidence
// ---------------------------------------------------------------------------

#[test]
fn a1_unrelated_log_changes_do_not_block() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    std::fs::create_dir_all(home.root.join("logs")).unwrap();
    std::fs::create_dir_all(home.root.join("state")).unwrap();
    let config = home.config(&home.db());
    let log = home.root.join("logs").join("agent.log");
    let heartbeat = home.root.join("state").join("gateway.heartbeat");
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = stop.clone();
        let log = log.clone();
        let heartbeat = heartbeat.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                use std::io::Write as _;
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap();
                let _ = writeln!(file, "noise {}", std::process::id());
                let _ = std::fs::write(&heartbeat, b"beat");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };
    let (response, exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert_eq!(response["source_status"][0]["status"], "ok", "{response}");
    assert_eq!(
        response["errors"].as_array().unwrap().len(),
        0,
        "{response}"
    );
    assert_eq!(exit, 0, "{response}");
    let effects = response["side_effects"].to_string();
    assert!(!effects.contains("agent.log"), "{response}");
    assert!(!effects.contains("gateway.heartbeat"), "{response}");
    let carrier = &response["source_status"][0]["detail"]["carrier"];
    #[cfg(windows)]
    assert_eq!(carrier["identity"], "verified", "{response}");
    assert!(
        !carrier["signals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|signal| signal["blocking"] == true),
        "{response}"
    );
}

#[test]
fn a1b_observe_root_violation_is_a_structural_blocking_signal() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let noise = home.root.join("noise.txt");
    std::fs::write(&noise, b"before").unwrap();
    let config = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"observe_root": true}}}),
    );
    {
        let noise = noise.clone();
        arm_once("after_snapshot_hook", move || {
            std::fs::write(&noise, b"after").unwrap();
        });
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(response["source_status"][0]["status"], "ok", "{response}");
    let structural = response["source_status"][0]["detail"]["carrier"]["signals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|signal| {
            signal["class"] == "structural"
                && signal["blocking"] == true
                && signal["target"] == "noise.txt"
        });
    assert!(
        structural,
        "observe_root violations must be structural blocking signals: {response}"
    );
    assert!(
        response["side_effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect["target"] == "noise.txt"),
        "{response}"
    );
}

// ---------------------------------------------------------------------------
// A4 / A5 / A9a — Windows junction replacement, deletion and repointing
// ---------------------------------------------------------------------------

#[cfg(windows)]
struct JunctionHome {
    #[allow(dead_code)]
    home: Home,
    base: PathBuf,
    payload_a: PathBuf,
    payload_b: PathBuf,
    current: PathBuf,
    config: PathBuf,
}

#[cfg(windows)]
fn junction_home(marker_a: &str, marker_b: &str) -> JunctionHome {
    let home = Home::new();
    let base = home.root.join("payloads");
    let payload_a = base.join("payload_a");
    let payload_b = base.join("payload_b");
    create_db(&payload_a.join("state.db"), marker_a);
    create_db(&payload_b.join("state.db"), marker_b);
    let current = home.root.join("current.db");
    make_junction(&current, &payload_a);
    let db = current.join("state.db");
    let config = home.config(&db);
    JunctionHome {
        home,
        base,
        payload_a,
        payload_b,
        current,
        config,
    }
}

#[cfg(windows)]
#[test]
fn a4_search_and_read_are_blocked_when_the_junction_is_repointed() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    // Reference from A, before any repointing.
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    let reference = first_ref(&initial);

    hooks::set_row_capture(true);
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("mid_query_hook", move || repoint(&current, &payload_b));
    }
    let (search_response, exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
        ExecutionOptions::default(),
    );
    let captured = hooks::captures("business_rows");
    assert!(
        captured.iter().any(|row| row["content"]
            .as_str()
            .is_some_and(|text| text.contains("alphamarker"))),
        "business statement must have returned the A row: {captured:?}"
    );
    assert_eq!(
        search_response["source_status"][0]["status"], "error",
        "{search_response}"
    );
    assert_eq!(
        search_response["source_status"][0]["code"], "SIDE_EFFECT_VIOLATION",
        "{search_response}"
    );
    assert_eq!(
        search_response["source_status"][0]["detail"]["carrier"]["identity"], "replaced",
        "{search_response}"
    );
    assert_eq!(search_response["results"].as_array().unwrap().len(), 0);
    assert_eq!(exit, 4, "{search_response}");

    // Put the entry back on A, then read with the same one-shot repoint.
    repoint(&fixture.current, &fixture.payload_a);
    hooks::set_hook("mid_query_hook", None);
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("mid_query_hook", move || repoint(&current, &payload_b));
    }
    let (read_response, read_exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &fixture.config,
        ExecutionOptions::default(),
    );
    assert_eq!(read_response["ok"], false, "{read_response}");
    assert_eq!(
        read_response["code"], "SIDE_EFFECT_VIOLATION",
        "{read_response}"
    );
    assert_eq!(read_response["segments"].as_array().unwrap().len(), 0);
    assert_eq!(
        read_response["detail"]["carrier"]["identity"], "replaced",
        "{read_response}"
    );
    assert_eq!(read_exit, 2, "{read_response}");
    // The old resolved path still reads A (the handle was never moved).
    let old = Connection::open(fixture.payload_a.join("state.db")).unwrap();
    let count: i64 = old
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%alphamarker%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(count > 0);
}

#[cfg(windows)]
#[test]
fn a5_missing_junction_is_missing() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    let reference = first_ref(&initial);
    hooks::set_row_capture(true);
    {
        let current = fixture.current.clone();
        arm_once("mid_query_hook", move || remove_junction(&current));
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "missing",
        "{response}"
    );
    assert_eq!(response["results"].as_array().unwrap().len(), 0);

    make_junction(&fixture.current, &fixture.payload_a);
    hooks::set_hook("mid_query_hook", None);
    {
        let current = fixture.current.clone();
        arm_once("mid_query_hook", move || remove_junction(&current));
    }
    let read_response = read(
        json!({"ref": reference, "max_bytes": 4096}),
        &fixture.config,
    );
    assert_eq!(read_response["ok"], false, "{read_response}");
    assert_eq!(
        read_response["detail"]["carrier"]["identity"], "missing",
        "{read_response}"
    );
}

#[cfg(windows)]
#[test]
fn a9a_repoint_is_replaced_and_old_path_comparison_misses_it() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    let before = carrier::probe_carrier(&fixture.payload_a.join("state.db")).unwrap();
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("mid_query_hook", move || repoint(&current, &payload_b));
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "replaced",
        "{response}"
    );
    // Control: only re-checking the old resolved path is blind to the repoint.
    let old = carrier::probe_carrier(&fixture.payload_a.join("state.db")).unwrap();
    assert_eq!(old.identity, before.identity, "old path is stable");
    let expected = &response["source_status"][0]["detail"]["carrier"]["expected"];
    let observed = &response["source_status"][0]["detail"]["carrier"]["observed"];
    assert_ne!(expected["file_id"], observed["file_id"], "{response}");
    assert_eq!(
        expected["file_id"].as_str().unwrap(),
        old.identity
            .as_ref()
            .map(|identity| match identity {
                FileIdentity::Win32 { file_id, .. } => {
                    file_id
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                }
                FileIdentity::Unix { ino, .. } => format!("{ino:016x}"),
            })
            .unwrap()
    );
    let _ = &fixture.base;
}

#[cfg(windows)]
#[test]
fn a9b_final_target_outside_root_is_refused_before_open() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let outside = home.dir.path().join("outside");
    create_db(&outside.join("payload.db"), "outsidemarker");
    let current = home.root.join("current.db");
    make_junction(&current, &outside);
    let config = home.config(&current.join("payload.db"));
    hooks::reset_all();
    let (response, _exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "outsidemarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "carrier_outside_root",
        "{response}"
    );
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0, "{response}");
    assert_eq!(hooks::counter("cache_open"), 0, "{response}");
    assert_eq!(hooks::counter("copy"), 0, "{response}");
}

#[cfg(windows)]
#[test]
fn a9c_auxiliary_directory_is_not_a_file_and_is_refused_before_open() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    std::fs::create_dir_all(home.root.join("state.db-wal")).unwrap();
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "aux_not_a_file",
        "{response}"
    );
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0, "{response}");
    assert_eq!(hooks::counter("cache_open"), 0, "{response}");
    assert_eq!(hooks::counter("copy"), 0, "{response}");
}

// ---------------------------------------------------------------------------
// A16 — identity capability vs root containment
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[test]
fn a16f_windows_final_path_access_denied_is_classified() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    hooks::reset_all();
    // root final path, O1, O2 succeed; the ending probe's path query is refused.
    hooks::set_final_path_injection(3, hooks::FinalPathInjection::AccessDenied);
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "carrier_access_denied",
        "{response}"
    );
    assert_ne!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "verified",
        "{response}"
    );
}

#[test]
fn a15a_diagnostics_are_failure_only_and_counted_by_class() {
    let mut set = SignalSet::default();
    set.push(Signal::identity(
        codes::SIDE_EFFECT_VIOLATION,
        "carrier_replaced",
        "primary",
        true,
    ));
    for _ in 0..3 {
        set.push(Signal::database(codes::DB_LOCKED, Some("db_dup"), "db"));
    }
    for reason in ["h0", "h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8"] {
        for _ in 0..2 {
            set.push(Signal::ref_freshness(codes::REF_STALE, reason, "ref"));
        }
    }
    set.push(Signal::identity(
        "CARRIER_IDENTITY_UNAVAILABLE",
        "identity_unsupported",
        "note",
        false,
    ));
    let diagnostics = set.diagnostics(8);
    assert_eq!(diagnostics.len(), 8, "{diagnostics:?}");
    assert!(
        !diagnostics
            .iter()
            .any(|entry| entry.code == "CARRIER_IDENTITY_UNAVAILABLE"),
        "non-blocking carrier notes must not enter diagnostics: {diagnostics:?}"
    );
    let db_entry = diagnostics
        .iter()
        .find(|entry| entry.code == codes::DB_LOCKED)
        .expect("database representative");
    assert_eq!(db_entry.suppressed, 2, "dedup count must be preserved");
    let ref_entry = diagnostics
        .iter()
        .find(|entry| entry.code == codes::REF_STALE)
        .expect("ref representative");
    // Its own duplicate (1) plus the two dropped REF reps (2 each).
    assert_eq!(ref_entry.suppressed, 5, "per-class drop count");
    let suppressed: u32 = diagnostics.iter().map(|entry| entry.suppressed).sum();
    assert_eq!(suppressed as usize + diagnostics.len(), 21);
}

#[test]
fn a16d_o3_access_denied_is_an_independent_signal() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    hooks::set_o3_access_denied_once(true);
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "carrier_access_denied",
        "{response}"
    );
}

#[cfg(windows)]
#[test]
fn a16e_o3_access_denied_survives_a_confirmed_replacement() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("before_open_hook", move || repoint(&current, &payload_b));
    }
    hooks::set_o3_access_denied_once(true);
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "SIDE_EFFECT_VIOLATION",
        "{response}"
    );
    let reasons = signal_reasons(&response["source_status"][0]["detail"]["carrier"].clone());
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "carrier_access_denied"),
        "O3 refusal must stay in the ledger under a confirmed replacement: {response}"
    );
}

#[cfg(windows)]
#[test]
fn a16g_o2_path_outside_survives_identity_unsupported() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let payload_a = home.root.join("payloads").join("a");
    create_db(&payload_a.join("state.db"), "alphamarker");
    let outside = home.dir.path().join("outside");
    create_db(&outside.join("state.db"), "outsidemarker");
    let current = home.root.join("current.db");
    make_junction(&current, &payload_a);
    let config = home.config(&current.join("state.db"));
    hooks::reset_all();
    hooks::set_identity_injection(Some(hooks::IdentityInjection::Unsupported(
        "file_id_info_unsupported",
    )));
    {
        let current = current.clone();
        let outside = outside.clone();
        arm_once("before_open_hook", move || repoint(&current, &outside));
    }
    {
        let current = current.clone();
        let payload_a = payload_a.clone();
        arm_once("after_open_hook", move || repoint(&current, &payload_a));
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    // O1=A (inside), O2=outside, O3=A. File ID is unsupported, so only the
    // retained O2 final path can prove the outside-root read.
    assert_eq!(
        response["source_status"][0]["code"], "SIDE_EFFECT_VIOLATION",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "outside_root",
        "{response}"
    );
}

#[test]
fn a16_identity_unsupported_is_unknown_and_strict_blocks() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    #[cfg(windows)]
    {
        hooks::set_identity_injection(Some(hooks::IdentityInjection::Unsupported(
            "file_id_info_unsupported",
        )));
        let (response, exit, _) = run_with_status(
            Op::Search,
            &json!({"query": "alphamarker", "sources": ["hermes"]}),
            &config,
            ExecutionOptions::default(),
        );
        assert_eq!(response["source_status"][0]["status"], "ok", "{response}");
        assert_eq!(
            response["source_status"][0]["detail"]["carrier"]["identity"], "unknown",
            "{response}"
        );
        assert!(
            signal_reasons(&response["source_status"][0]["detail"]["carrier"].clone())
                .iter()
                .any(|reason| reason == "identity_unsupported")
        );
        assert_eq!(exit, 0, "{response}");

        let strict = home.write_config(
            &home.db(),
            json!({"diagnostics": {"carrier": {"identity_strict": true}}}),
        );
        let (strict_response, strict_exit, _) = run_with_status(
            Op::Search,
            &json!({"query": "alphamarker", "sources": ["hermes"]}),
            &strict,
            ExecutionOptions::default(),
        );
        assert_eq!(
            strict_response["source_status"][0]["status"], "unavailable",
            "{strict_response}"
        );
        assert_eq!(
            strict_response["source_status"][0]["code"], "DB_UNAVAILABLE",
            "{strict_response}"
        );
        assert_eq!(strict_exit, 4, "{strict_response}");
    }

    hooks::set_identity_injection(None);
    hooks::reset_all();
    hooks::set_root_probe_fail(true);
    let (root_response, root_exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    hooks::set_root_probe_fail(false);
    assert_eq!(
        root_response["source_status"][0]["detail"]["reason"], "carrier_root_unverifiable",
        "{root_response}"
    );
    assert_eq!(root_exit, 4, "{root_response}");
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0, "{root_response}");
}

#[cfg(windows)]
#[test]
fn a16c_missing_o2_does_not_excuse_o1_o3_abnormal() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    hooks::set_identity_injection(Some(hooks::IdentityInjection::Unsupported(
        "file_id_info_unsupported",
    )));
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("mid_query_hook", move || repoint(&current, &payload_b));
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    // O1/O3 are still usable even though O2 is unsupported.
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "replaced",
        "{response}"
    );
}

// ---------------------------------------------------------------------------
// A6 / A15b — stale refs and the secondary retention under an identity primary
// ---------------------------------------------------------------------------

#[test]
fn a6_equal_length_rewrite_is_ref_stale() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    let session = reference["locator"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let id = reference["locator"]["record_index"].as_i64().unwrap();
    let conn = Connection::open(home.db()).unwrap();
    let old: String = conn
        .query_row(
            "SELECT content FROM messages WHERE session_id=?1 AND id=?2",
            rusqlite::params![session, id],
            |row| row.get(0),
        )
        .unwrap();
    let mut replacement = old.clone().into_bytes();
    let last = replacement.len() - 1;
    replacement[last] = if replacement[last] == b'x' {
        b'y'
    } else {
        b'x'
    };
    let replacement = String::from_utf8(replacement).unwrap();
    assert_eq!(replacement.len(), old.len());
    conn.execute(
        "UPDATE messages SET content=?1 WHERE session_id=?2 AND id=?3",
        rusqlite::params![replacement, session, id],
    )
    .unwrap();
    drop(conn);
    let (response, exit, is_error) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["code"], "REF_STALE", "{response}");
    assert_eq!(exit, 5, "{response}");
    assert!(is_error);
    assert!(response.get("diagnostics").is_none(), "{response}");
}

#[cfg(windows)]
#[test]
fn a15b_real_read_keeps_ref_stale_secondary_under_identity_primary() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    let reference = first_ref(&initial);
    let session = reference["locator"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let id = reference["locator"]["record_index"].as_i64().unwrap();
    let conn = Connection::open(fixture.payload_a.join("state.db")).unwrap();
    let old: String = conn
        .query_row(
            "SELECT content FROM messages WHERE session_id=?1 AND id=?2",
            rusqlite::params![session, id],
            |row| row.get(0),
        )
        .unwrap();
    let mut bytes = old.clone().into_bytes();
    let last = bytes.len() - 1;
    bytes[last] = if bytes[last] == b'a' { b'b' } else { b'a' };
    conn.execute(
        "UPDATE messages SET content=?1 WHERE session_id=?2 AND id=?3",
        rusqlite::params![String::from_utf8(bytes).unwrap(), session, id],
    )
    .unwrap();
    drop(conn);
    hooks::set_row_capture(true);
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("mid_query_hook", move || repoint(&current, &payload_b));
    }
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &fixture.config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["code"], "SIDE_EFFECT_VIOLATION", "{response}");
    assert_eq!(exit, 2, "{response}");
    assert_eq!(
        response["detail"]["carrier"]["identity"], "replaced",
        "{response}"
    );
    let diagnostics = response["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|entry| entry["code"] == "REF_STALE"),
        "{response}"
    );
    assert_eq!(response["segments"].as_array().unwrap().len(), 0);
    assert!(hooks::captures("business_row")
        .iter()
        .any(|row| row["content"]
            .as_str()
            .is_some_and(|text| text.contains("alphamarker"))));
}

#[cfg(windows)]
#[test]
fn a15c_stable_open_path_notadb_and_independent_o3_observation() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let base = home.root.join("payloads");
    let payload_a = base.join("payload_a");
    let payload_b = base.join("payload_b");
    let payload_c = base.join("payload_c");
    create_db(&payload_a.join("state.db"), "alphamarker");
    create_db(&payload_c.join("state.db"), "cmarker");
    std::fs::create_dir_all(&payload_b).unwrap();
    std::fs::write(payload_b.join("state.db"), b"not a database").unwrap();
    let current = home.root.join("current.db");
    make_junction(&current, &payload_a);
    let config = home.config(&current.join("state.db"));
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    hooks::reset_all();
    {
        let current = current.clone();
        let payload_b = payload_b.clone();
        arm_once("before_open_hook", move || repoint(&current, &payload_b));
    }
    {
        let current = current.clone();
        let payload_c = payload_c.clone();
        arm_once("after_tx_release_hook", move || {
            repoint(&current, &payload_c)
        });
    }
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["code"], "SIDE_EFFECT_VIOLATION", "{response}");
    assert_eq!(exit, 2, "{response}");
    assert_eq!(response["segments"].as_array().unwrap().len(), 0);
    assert_eq!(hooks::counter("hermes_sqlite_open"), 1, "{response}");
    assert_eq!(hooks::counter("cache_open"), 0, "{response}");
    assert_eq!(hooks::counter("copy"), 0, "{response}");
    let diagnostics = response["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry["code"] == "DB_CORRUPT"),
        "{response}"
    );
    // The real SQLite NOTADB text survives into the diagnostic.
    assert!(
        diagnostics.iter().any(|entry| entry["message"]
            .as_str()
            .is_some_and(|text| text.contains("not a database"))),
        "{response}"
    );
    let o3 = hooks::captures("o3_probe_capture");
    assert!(o3.iter().any(|capture| capture["ran"] == true), "{o3:?}");
    assert!(
        o3.iter().any(|capture| capture["identity"]["final_path"]
            .as_str()
            .is_some_and(|path| path.contains("payload_c"))),
        "{o3:?}"
    );
}

#[test]
fn a19_e1_diagnostic_does_not_leak_absolute_aux_rel() {
    use agent_memory::recall::config::{CarrierOptions, SourceConfig, SourceKind};
    let home = Home::new();
    let outside = home.dir.path().join("outside.db");
    create_db(&outside, "outsidemarker");
    let source = SourceConfig {
        source_id: "hermes".to_string(),
        kind: SourceKind::Hermes,
        root: home.root.to_string_lossy().to_string(),
        enabled: true,
        index: true,
        db: Some(outside.to_string_lossy().to_string()),
        storage: None,
        include: Vec::new(),
        exclude: Vec::new(),
        files: Vec::new(),
        host: None,
        config_path: None,
        key: None,
        extra_files: Vec::new(),
        carrier: CarrierOptions::default(),
        reason: None,
    };
    let state = agent_memory::recall::carrier::diagnostic_path_state(&source);
    let aux = state["aux"][0]["rel"].as_str().unwrap();
    assert!(aux.starts_with("<external>/"), "{state}");
    assert!(!aux.contains(&home.root.to_string_lossy().to_string()));
    assert!(!aux.contains(':'), "absolute drive prefix leaked: {state}");
}

#[test]
fn a20a_query_failure_does_not_write_ref_freshness() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    std::fs::write(home.db(), b"not a database").unwrap();
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["ok"], false, "{response}");
    assert_eq!(response["code"], "DB_CORRUPT", "{response}");
    assert_eq!(exit, 2, "{response}");
    let classes = signal_classes(&response);
    assert!(!classes.iter().any(|class| class == "ref"), "{response}");
    assert!(
        !response.to_string().contains("ref_freshness"),
        "{response}"
    );
}

#[test]
fn a20b_confirmed_missing_row_is_locator_missing() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    let session = reference["locator"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let id = reference["locator"]["record_index"].as_i64().unwrap();
    let conn = Connection::open(home.db()).unwrap();
    conn.execute(
        "DELETE FROM messages WHERE session_id=?1 AND id=?2",
        rusqlite::params![session, id],
    )
    .unwrap();
    drop(conn);
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["code"], "REF_LOCATOR_MISSING", "{response}");
    assert_eq!(response["detail"]["reason"], "row_missing", "{response}");
    assert_eq!(
        response["detail"]["carrier"]["signals"][0]["reason"],
        "row_missing"
    );
    assert_eq!(exit, 5, "{response}");
}

#[test]
fn a20c_projection_filtered_is_locator_missing() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    let session = reference["locator"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let id = reference["locator"]["record_index"].as_i64().unwrap();
    let conn = Connection::open(home.db()).unwrap();
    conn.execute(
        "UPDATE messages SET active=0 WHERE session_id=?1 AND id=?2",
        rusqlite::params![session, id],
    )
    .unwrap();
    drop(conn);
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["code"], "REF_LOCATOR_MISSING", "{response}");
    assert_eq!(
        response["detail"]["reason"], "projection_filtered",
        "{response}"
    );
    assert_eq!(
        response["detail"]["carrier"]["signals"][0]["reason"],
        "projection_filtered"
    );
    assert_eq!(exit, 5, "{response}");
}

#[cfg(windows)]
#[test]
fn a9c_aux_violation_seen_before_and_restored_after_is_retained() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let outside = home.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let aux = home.root.join("state.db-wal");
    {
        let aux = aux.clone();
        let outside = outside.clone();
        arm_once("after_open_hook", move || make_junction(&aux, &outside));
    }
    {
        let aux = aux.clone();
        arm_once("after_tx_release_hook", move || remove_junction(&aux));
    }
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "aux_outside_root",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["status"], "unavailable",
        "{response}"
    );
    let reasons = signal_reasons(&response["source_status"][0]["detail"]["carrier"].clone());
    assert!(
        reasons.iter().any(|reason| reason == "aux_outside_root"),
        "before-sample aux violation must survive: {response}"
    );
}

#[cfg(unix)]
#[test]
fn a1u_relative_symlink_escape_is_outside_root_before_open() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let outside = home.dir.path().join("outside");
    create_db(&outside.join("state.db"), "outsidemarker");
    let link = home.root.join("link.db");
    std::os::unix::fs::symlink("../outside/state.db", &link).unwrap();
    let config = home.config(&link);
    hooks::reset_all();
    let response = search(
        json!({"query": "outsidemarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "carrier_outside_root",
        "{response}"
    );
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0, "{response}");
}

#[cfg(unix)]
#[test]
fn a1u_absolute_dotdot_inside_root_still_passes() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let absolute = std::fs::canonicalize(home.db()).unwrap();
    let relative = absolute.strip_prefix("/").unwrap();
    let with_dotdot = std::path::PathBuf::from(format!("/../{}", relative.display()));
    let link = home.root.join("link.db");
    std::os::unix::fs::symlink(&with_dotdot, &link).unwrap();
    let config = home.config(&link);
    hooks::reset_all();
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(response["source_status"][0]["status"], "ok", "{response}");
    assert_eq!(hooks::counter("hermes_sqlite_open"), 1, "{response}");
}

#[cfg(unix)]
#[test]
fn a1u_absolute_dotdot_outside_root_is_refused() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let outside = home.dir.path().join("outside");
    create_db(&outside.join("state.db"), "outsidemarker");
    let absolute = std::fs::canonicalize(outside.join("state.db")).unwrap();
    let relative = absolute.strip_prefix("/").unwrap();
    let with_dotdot = std::path::PathBuf::from(format!("/../{}", relative.display()));
    let link = home.root.join("link.db");
    std::os::unix::fs::symlink(&with_dotdot, &link).unwrap();
    let config = home.config(&link);
    hooks::reset_all();
    let response = search(
        json!({"query": "outsidemarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "carrier_outside_root",
        "{response}"
    );
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0, "{response}");
}

#[test]
fn a9c_aux_access_denied_is_recorded_not_treated_as_absent() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    hooks::set_aux_access_denied_once(true);
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    let reasons = signal_reasons(&response["source_status"][0]["detail"]["carrier"].clone());
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "carrier_access_denied"),
        "aux access denial must enter the ledger: {response}"
    );
}

#[cfg(windows)]
#[test]
fn a9c_aux_link_permission_denied_is_not_outside_root() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let outside = home.dir.path().join("outside-denied");
    let target = outside.join("sub");
    std::fs::create_dir_all(&target).unwrap();
    let aux = home.root.join("state.db-wal");
    {
        let aux = aux.clone();
        let target = target.clone();
        arm_once("after_open_hook", move || {
            make_junction(&aux, &target);
            let status = Command::new("icacls")
                .arg(&aux)
                .arg("/deny")
                .arg("*S-1-1-0:(F)")
                .status()
                .expect("icacls deny");
            assert!(status.success(), "icacls deny failed");
        });
    }
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let _ = Command::new("icacls")
        .arg(&aux)
        .arg("/remove:d")
        .arg("*S-1-1-0")
        .status();
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    let reasons = signal_reasons(&response["source_status"][0]["detail"]["carrier"].clone());
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "carrier_access_denied"),
        "a refused link target is access denied, not outside_root: {response}"
    );
    assert!(
        !reasons.iter().any(|reason| reason == "aux_outside_root"),
        "{response}"
    );
}

// ---------------------------------------------------------------------------
// A7 / A8 — DB errors are not masked
// ---------------------------------------------------------------------------

#[test]
fn a7_locked_db_is_degraded_without_errors() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    std::fs::create_dir_all(home.root.join("notes")).unwrap();
    std::fs::write(home.root.join("notes").join("a.md"), "alphamarker docs\n").unwrap();
    std::fs::write(home.root.join("notes").join("b.md"), "alphamarker docs\n").unwrap();
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(home.config(&home.db())).unwrap()).unwrap();
    let hermes_source = config["sources"][0].clone();
    config["sources"] = json!([
        hermes_source,
        {
            "source_id": "docs",
            "kind": "docs",
            "root": home.root.join("notes").to_string_lossy().replace('\\', "/"),
            "enabled": true
        }
    ]);
    config["source_order"] = json!(["hermes", "docs"]);
    let config_path = home.root.join("recall-two.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let writer = Connection::open(home.db()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    let (response, exit, is_error) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"], "limit": 1}),
        &config_path,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["status"], "degraded",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_LOCKED",
        "{response}"
    );
    assert_eq!(
        response["errors"].as_array().unwrap().len(),
        0,
        "{response}"
    );
    assert!(!is_error, "{response}");
    assert!(!response["pagination"]["sources_incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .any(|source| source == "hermes"));
    assert!(response["next_offset"].is_null(), "{response}");
    assert_eq!(exit, 4, "{response}");
    writer.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn a8a_non_sqlite_content_is_db_corrupt() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    std::fs::write(home.db(), b"not a database").unwrap();
    let config = home.config(&home.db());
    let (response, exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_CORRUPT",
        "{response}"
    );
    assert_eq!(exit, 4, "{response}");
}

#[test]
fn a8b_truncated_database_is_corrupt_or_unavailable_but_never_a_violation() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 1, 5);
    let bytes = std::fs::read(home.db()).unwrap();
    std::fs::write(home.db(), &bytes[..bytes.len().min(512)]).unwrap();
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let code = response["source_status"][0]["code"].as_str().unwrap_or("");
    assert!(
        code == "DB_CORRUPT" || code == "DB_UNAVAILABLE",
        "actual rc class: {response}"
    );
    assert_ne!(code, "SIDE_EFFECT_VIOLATION", "{response}");
}

#[test]
fn a8c_recent_initial_corruption_is_source_level() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    std::fs::write(home.db(), b"not a database").unwrap();
    let config = home.config(&home.db());
    let (response, _exit, is_error) = run_with_status(
        Op::Recent,
        &json!({"sources": ["hermes"], "limit": 5, "tail_turns": 1}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["status"], "unavailable",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_CORRUPT",
        "{response}"
    );
    assert_eq!(
        response["sessions"].as_array().unwrap().len(),
        0,
        "{response}"
    );
    assert_eq!(response["errors"][0]["code"], "DB_CORRUPT", "{response}");
    assert!(!is_error, "{response}");
}

#[test]
fn a8d_recent_tail_corruption_keeps_other_sessions() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 3, 2);
    let config = home.config(&home.db());
    hooks::set_statement_error_once("messages", Some(rusqlite::ErrorCode::DatabaseCorrupt));
    let (response, _exit, is_error) = run_with_status(
        Op::Recent,
        &json!({"sources": ["hermes"], "limit": 5, "tail_turns": 1}),
        &config,
        ExecutionOptions::default(),
    );
    hooks::set_statement_error_once("messages", None);
    assert_eq!(
        response["source_status"][0]["status"], "partial",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "RECORD_SKIPPED",
        "{response}"
    );
    // Only the first session's messages failed; the others survive with tails.
    let sessions = response["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{response}");
    assert!(
        sessions
            .iter()
            .all(|session| !session["tail"].as_array().unwrap().is_empty()),
        "{response}"
    );
    assert_eq!(
        response["errors"][0]["code"], "RECORD_SKIPPED",
        "{response}"
    );
    assert!(!is_error, "{response}");
}

// ---------------------------------------------------------------------------
// A15a — priority and dedup on the ledger itself
// ---------------------------------------------------------------------------

#[test]
fn a15a_signal_order_and_dedup() {
    let mut set = SignalSet::default();
    set.push(Signal::ref_freshness(
        codes::REF_STALE,
        "hash_mismatch",
        "stale",
    ));
    set.push(Signal::ref_freshness(
        codes::REF_STALE,
        "hash_mismatch",
        "stale again",
    ));
    set.push(Signal::database(
        codes::DB_LOCKED,
        Some("db_locked"),
        "locked",
    ));
    set.push(Signal::database(
        codes::DB_CORRUPT,
        Some("db_corrupt"),
        "corrupt",
    ));
    set.push(Signal::identity(
        codes::SIDE_EFFECT_VIOLATION,
        "carrier_replaced",
        "replaced",
        true,
    ));
    let primary = set.primary().unwrap();
    assert_eq!(primary.code, codes::SIDE_EFFECT_VIOLATION);
    let diagnostics = set.diagnostics(8);
    // Primary excluded; the rest keep detection order (no truncation, so no
    // class-based reordering). The duplicate folds into `suppressed`.
    assert_eq!(diagnostics.len(), 3);
    assert_eq!(diagnostics[0].code, codes::REF_STALE);
    assert_eq!(diagnostics[0].suppressed, 1);
    assert_eq!(diagnostics[1].code, codes::DB_LOCKED);
    assert_eq!(diagnostics[2].code, codes::DB_CORRUPT);
    let total: u32 = diagnostics.iter().map(|entry| entry.suppressed).sum();
    assert_eq!(total as usize + diagnostics.len(), 4);
}

// ---------------------------------------------------------------------------
// A2a / A2b / A3 — snapshot, checkpoint and concurrent commit
// ---------------------------------------------------------------------------

fn wal_fixture() -> (Home, PathBuf, Connection) {
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 2, 5);
    let writer = Connection::open(home.db()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer
        .execute(
            "INSERT INTO messages (session_id, role, content, timestamp) VALUES ('sess-0','user','wal frame alphamarker',1.0)",
            [],
        )
        .unwrap();
    let config = home.config(&home.db());
    (home, config, writer)
}

#[test]
fn a2a_checkpoint_is_busy_while_a_reader_holds_a_snapshot() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let (_home, _config, writer) = wal_fixture();
    let reader = Connection::open(_home.db()).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM messages;")
        .unwrap();
    let (busy, _log, _done): (i64, i64, i64) = writer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(busy, 1, "reader must make TRUNCATE busy");
    reader.execute_batch("ROLLBACK;").unwrap();
    let (busy, log, done): (i64, i64, i64) = writer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(busy, 0);
    assert_eq!(done, log);
}

#[test]
fn a2b_search_holds_a_snapshot_and_releases_it() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let (_home, config, writer) = wal_fixture();
    let results = Arc::new(Mutex::new(Vec::<i64>::new()));
    {
        let results = results.clone();
        let path = _home.db();
        arm_once("after_snapshot_hook", move || {
            let other = Connection::open(&path).unwrap();
            let busy: i64 = other
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .unwrap();
            results.lock().unwrap().push(busy);
        });
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(response["source_status"][0]["status"], "ok", "{response}");
    assert_eq!(results.lock().unwrap().as_slice(), &[1]);
    let busy: i64 = writer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy, 0, "the reader released its snapshot");
}

#[test]
fn a2c_old_reader_keeps_its_snapshot_after_a_commit() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let (home, _config, writer) = wal_fixture();
    let reader = Connection::open(home.db()).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let count_before: i64 = reader
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    writer
        .execute(
            "INSERT INTO messages (session_id, role, content, timestamp) VALUES ('sess-0','user','later alphamarker',2.0)",
            [],
        )
        .unwrap();
    let count_after: i64 = reader
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count_after, count_before, "the reader keeps its snapshot");
    reader.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn a3_commit_during_the_read_is_invisible_to_that_snapshot() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let (home, config, writer) = wal_fixture();
    {
        let writer_path = home.db();
        arm_once("after_snapshot_hook", move || {
            let writer = Connection::open(&writer_path).unwrap();
            writer
                .execute_batch(
                    "BEGIN; \
                     INSERT INTO sessions VALUES ('late','/work','late',200.0,NULL,200.0); \
                     INSERT INTO messages (session_id, role, content, timestamp) \
                       VALUES ('late','user','latemarker',200.0); \
                     COMMIT;",
                )
                .unwrap();
        });
    }
    let response = search(
        json!({"query": "alphamarker latemarker", "sources": ["hermes"]}),
        &config,
    );
    let hits = response["results"].to_string();
    assert!(!hits.contains("latemarker"), "{response}");
    let carrier = &response["source_status"][0]["detail"]["carrier"];
    assert_eq!(
        carrier["writer_activity"]["changed"], true,
        "the reader crossed a commit: {response}"
    );
    assert!(carrier["writer_activity"]["observed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "commit"));
    let _ = writer;

    let second = search(
        json!({"query": "latemarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(second["results"].as_array().unwrap().len(), 1, "{second}");
}

// ---------------------------------------------------------------------------
// A17b — release not confirmed: the unique primary rule
// ---------------------------------------------------------------------------

fn tx_fail_config(home: &Home) -> PathBuf {
    home.config(&home.db())
}

#[test]
fn a17b_release_not_confirmed_without_other_errors() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = tx_fail_config(&home);
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    hooks::set_tx_release_fail(true);

    let (response, _exit, is_error) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["status"], "unavailable",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "tx_not_released",
        "{response}"
    );
    let carrier = &response["source_status"][0]["detail"]["carrier"];
    assert_eq!(carrier["identity"], "unknown", "{response}");
    assert_eq!(carrier["after_sampling"], "in_transaction", "{response}");
    assert_eq!(response["results"].as_array().unwrap().len(), 0);
    assert!(!is_error, "{response}");

    let (read_response, read_exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(read_response["ok"], false, "{read_response}");
    assert_eq!(read_response["code"], "DB_UNAVAILABLE", "{read_response}");
    assert_eq!(
        read_response["detail"]["carrier"]["after_sampling"], "in_transaction",
        "{read_response}"
    );
    assert_eq!(
        read_response["detail"]["carrier"]["identity"], "unknown",
        "{read_response}"
    );
    assert_eq!(read_exit, 2, "{read_response}");
    let diagnostics = read_response["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !diagnostics
            .iter()
            .any(|entry| entry["code"] == "DB_UNAVAILABLE"),
        "primary tx_not_released must not also be a diagnostic: {read_response}"
    );
    assert!(hooks::captures("o3_probe_capture")
        .iter()
        .any(|capture| capture["ran"] == true));
}

#[test]
fn a17b_release_failure_outranks_db_locked() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = tx_fail_config(&home);
    let writer = Connection::open(home.db()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    hooks::set_tx_release_fail(true);
    let (response, _exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "tx_not_released",
        "{response}"
    );
    let reasons = signal_reasons(&response["source_status"][0]["detail"]["carrier"].clone());
    assert!(
        reasons.iter().any(|reason| reason == "db_locked"),
        "{response}"
    );
    writer.execute_batch("ROLLBACK;").unwrap();
}

#[cfg(windows)]
#[test]
fn a17b_identity_verdict_outranks_release_failure() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    let writer = Connection::open(fixture.payload_a.join("state.db")).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    hooks::set_tx_release_fail(true);
    {
        let current = fixture.current.clone();
        let payload_b = fixture.payload_b.clone();
        arm_once("after_tx_release_hook", move || {
            repoint(&current, &payload_b)
        });
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &fixture.config,
    );
    assert_eq!(
        response["source_status"][0]["code"], "SIDE_EFFECT_VIOLATION",
        "{response}"
    );
    let carrier = &response["source_status"][0]["detail"]["carrier"];
    assert_eq!(carrier["identity"], "replaced", "{response}");
    assert_eq!(carrier["after_sampling"], "in_transaction", "{response}");
    writer.execute_batch("ROLLBACK;").unwrap();
}

#[cfg(windows)]
#[test]
fn a17b_identity_strict_does_not_outrank_release_failure() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"identity_strict": true}}}),
    );
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    hooks::set_identity_injection(Some(hooks::IdentityInjection::Unsupported(
        "file_id_info_unsupported",
    )));
    hooks::set_tx_release_fail(true);
    let (response, _exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"], "tx_not_released",
        "{response}"
    );
    let read_response = read(json!({"ref": reference, "max_bytes": 4096}), &config);
    assert_eq!(read_response["code"], "DB_UNAVAILABLE", "{read_response}");
    assert_eq!(
        read_response["detail"]["reason"], "tx_not_released",
        "{read_response}"
    );
    assert_eq!(
        read_response["detail"]["carrier"]["after_sampling"], "in_transaction",
        "{read_response}"
    );
}

#[test]
fn a17b_commit_failure_does_not_keep_a_pre_release_ref_primary() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    let session = reference["locator"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let id = reference["locator"]["record_index"].as_i64().unwrap();
    let conn = Connection::open(home.db()).unwrap();
    let old: String = conn
        .query_row(
            "SELECT content FROM messages WHERE session_id=?1 AND id=?2",
            rusqlite::params![session, id],
            |row| row.get(0),
        )
        .unwrap();
    let mut bytes = old.clone().into_bytes();
    let last = bytes.len() - 1;
    bytes[last] = if bytes[last] == b'a' { b'b' } else { b'a' };
    conn.execute(
        "UPDATE messages SET content=?1 WHERE session_id=?2 AND id=?3",
        rusqlite::params![String::from_utf8(bytes).unwrap(), session, id],
    )
    .unwrap();
    drop(conn);
    hooks::set_tx_commit_fail(true);
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["code"], "DB_LOCKED", "{response}");
    assert_eq!(exit, 2, "{response}");
    assert_eq!(
        response["detail"]["carrier"]["after_sampling"], "released",
        "{response}"
    );
    let diagnostics = response["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !diagnostics.iter().any(|entry| entry["code"] == "REF_STALE"
            || entry["code"] == "REF_OUT_OF_RANGE"
            || entry["code"] == "REF_LOCATOR_MISSING"),
        "COMMIT failure is C③: no REF_* signal may be produced: {response}"
    );
    assert!(
        !response["detail"]["carrier"]["signals"]
            .to_string()
            .contains("REF_"),
        "{response}"
    );
}

#[test]
fn a17b_commit_failure_keeps_the_previous_query_error() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    std::fs::write(home.db(), b"not a database").unwrap();
    hooks::set_tx_commit_fail(true);
    let (response, exit, _) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    // The query already produced DB_CORRUPT; the later COMMIT failure must not
    // replace it with DB_LOCKED in the primary slot.
    assert_eq!(response["code"], "DB_CORRUPT", "{response}");
    assert_eq!(exit, 2, "{response}");
    let signals = response["detail"]["carrier"]["signals"].to_string();
    assert!(signals.contains("DB_CORRUPT"), "{response}");
    assert!(signals.contains("DB_LOCKED"), "{response}");
}

#[test]
fn a20d_readback_budget_is_a_failure_not_a_success() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 1, 5);
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    hooks::set_rows_cap(Some(1));
    let (response, exit, is_error) = run_with_status(
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(response["ok"], false, "{response}");
    assert_eq!(response["code"], "BUDGET_ROWS", "{response}");
    assert_eq!(response["truncated"], true, "{response}");
    assert_eq!(exit, 2, "{response}");
    assert!(is_error, "{response}");
}

// ---------------------------------------------------------------------------
// A10 — strict snapshot D1
// ---------------------------------------------------------------------------

fn strict_search(request: Value, config: &Path) -> (Value, i32) {
    let config = load_config(config).unwrap();
    let executed = execute(
        &config,
        Op::Search,
        &request,
        &ExecutionOptions {
            strict_snapshot: true,
            ..ExecutionOptions::default()
        },
    );
    (executed.value, executed.exit_code)
}

#[test]
fn a10a_strict_legacy_refuses_before_opening_anything() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let (response, exit) = strict_search(
        json!({"query": "alphamarker", "sources": ["hermes"], "mode": "legacy"}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["reason"],
        "strict_snapshot_unsupported_for_hermes_db",
        "{response}"
    );
    assert_eq!(exit, 4, "{response}");
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0);
    assert_eq!(hooks::counter("cache_open"), 0);
    assert_eq!(hooks::counter("copy"), 0);
}

#[test]
fn a10b_strict_disables_a_cache_hit_that_non_strict_returns() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, Some("hermes"), false).unwrap();
    hooks::reset_all();
    let non_strict = search(
        json!({"query": "alphamarker", "sources": ["hermes"], "mode": "exact"}),
        &config,
    );
    assert!(
        !non_strict["results"].as_array().unwrap().is_empty(),
        "fixture must hit the cache: {non_strict}"
    );
    assert_eq!(
        non_strict["source_status"][0]["detail"]["carrier"]["cache"], "unverified",
        "{non_strict}"
    );
    hooks::reset_all();
    let (strict, _exit) = strict_search(
        json!({"query": "alphamarker", "sources": ["hermes"], "mode": "exact"}),
        &config,
    );
    assert_eq!(strict["results"].as_array().unwrap().len(), 0, "{strict}");
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0);
    assert_eq!(hooks::counter("cache_open"), 0);
    assert_eq!(hooks::counter("copy"), 0);
    assert!(strict["source_status"][0]["detail"].get("exact").is_none());
}

#[test]
fn a10c_strict_bad_ref_reports_p0_before_the_refusal() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let mut reference = first_ref(&initial);
    reference["rel_path"] = json!("not-the-db.db");
    hooks::reset_all();
    let parsed = load_config(&config).unwrap();
    let executed = execute(
        &parsed,
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &ExecutionOptions {
            strict_snapshot: true,
            ..ExecutionOptions::default()
        },
    );
    assert_eq!(
        executed.value["code"], "REF_LOCATOR_MISSING",
        "{}",
        executed.value
    );
    assert_eq!(executed.exit_code, 5);
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0);
    assert_eq!(hooks::counter("copy"), 0);
}

#[test]
fn a10d_strict_valid_ref_is_refused_with_d1() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    hooks::reset_all();
    let parsed = load_config(&config).unwrap();
    let executed = execute(
        &parsed,
        Op::Read,
        &json!({"ref": reference, "max_bytes": 4096}),
        &ExecutionOptions {
            strict_snapshot: true,
            ..ExecutionOptions::default()
        },
    );
    assert_eq!(executed.value["ok"], false);
    assert_eq!(executed.value["code"], "DB_UNAVAILABLE");
    assert!(
        executed.value["code"] != "REF_LOCATOR_MISSING",
        "{}",
        executed.value
    );
    assert!(hooks::captures("read_refusal")
        .iter()
        .any(|value| value.as_str() == Some("strict_snapshot_unsupported_for_hermes_db")));
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0);
    assert_eq!(hooks::counter("copy"), 0);
}

#[test]
fn a10e_archive_fallback_keeps_its_own_strict_refusal() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let mut reference = first_ref(&initial);
    reference["locator"]["archive_fallback"] = json!({
        "record_sha256": "0".repeat(64)
    });
    hooks::reset_all();
    let parsed = load_config(&config).unwrap();
    let executed = execute(
        &parsed,
        Op::Read,
        &json!({"ref": reference}),
        &ExecutionOptions {
            strict_snapshot: true,
            ..ExecutionOptions::default()
        },
    );
    let message = executed.value["code"].as_str().unwrap_or("");
    assert_eq!(message, "DB_UNAVAILABLE", "{}", executed.value);
    let refusals = hooks::captures("read_refusal");
    assert!(
        refusals
            .iter()
            .any(|value| value.as_str() == Some("fallback_unsupported_strict_snapshot")),
        "{refusals:?}"
    );
    assert!(!refusals
        .iter()
        .any(|value| value.as_str() == Some("strict_snapshot_unsupported_for_hermes_db")));
    assert_eq!(hooks::counter("hermes_sqlite_open"), 0);
}

// ---------------------------------------------------------------------------
// A13 / A14 — index opt-out, cache evidence and budgets
// ---------------------------------------------------------------------------

#[test]
fn a13a_no_cache_uses_the_legacy_scan_with_evidence() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["resolved_mode"], "legacy",
        "{response}"
    );
    #[cfg(windows)]
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "verified",
        "{response}"
    );
}

#[test]
fn a13b_index_false_still_queries_the_cache_with_health_evidence() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let path = home.config(&home.db());
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let parsed = load_config(&path).unwrap();
    index_all(&parsed, Some("hermes"), false).unwrap();
    config["sources"][0]["index"] = json!(false);
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    hooks::reset_all();
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &path,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["resolved_mode"], "hybrid",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["cache"], "unverified",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["health"], "ok",
        "{response}"
    );
}

#[test]
fn a13d_unhealthy_live_carrier_hides_a_usable_cache() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let path = home.config(&home.db());
    let parsed = load_config(&path).unwrap();
    index_all(&parsed, Some("hermes"), false).unwrap();
    std::fs::remove_file(home.db()).unwrap();
    hooks::reset_all();
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"], "mode": "exact"}),
        &path,
    );
    assert_eq!(
        response["results"].as_array().unwrap().len(),
        0,
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["status"], "unavailable",
        "{response}"
    );
}

#[test]
fn a13d_health_open_failure_still_runs_the_terminal_check() {
    use agent_memory::recall::providers::hermes::source_health;
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let parsed = load_config(&config).unwrap();
    let source = parsed.source("hermes").unwrap();
    hooks::reset_all();
    hooks::set_fail_open_once(true);
    let outcome = source_health(source, Path::new(&source.root)).unwrap_err();
    assert_eq!(hooks::counter("hermes_sqlite_open"), 1);
    let detail = &outcome.detail.as_ref().expect("detail")["carrier"];
    assert!(detail.get("observed").is_some(), "{outcome:?}");
    assert_eq!(detail["after_sampling"], "released", "{outcome:?}");
}

#[test]
fn a13d_health_resolve_failure_reports_the_path_state() {
    use agent_memory::recall::providers::hermes::source_health;
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let missing = home.root.join("missing.db");
    let config = home.config(&missing);
    let parsed = load_config(&config).unwrap();
    let source = parsed.source("hermes").unwrap();
    let outcome = source_health(source, Path::new(&source.root)).unwrap_err();
    let carrier = &outcome.detail.as_ref().expect("detail")["carrier"];
    assert_eq!(carrier["identity"], "unknown", "{outcome:?}");
    assert!(
        carrier["current_state"]["main"].is_object(),
        "E1 diagnostic must include the path state: {outcome:?}"
    );
}

#[test]
fn a13d_health_open_failure_keeps_aux_violation() {
    use agent_memory::recall::providers::hermes::source_health;
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let parsed = load_config(&config).unwrap();
    let source = parsed.source("hermes").unwrap();
    hooks::reset_all();
    hooks::set_fail_open_once(true);
    hooks::set_aux_access_denied_once(true);
    let outcome = source_health(source, Path::new(&source.root)).unwrap_err();
    let reasons = signal_reasons(&outcome.detail.as_ref().expect("detail")["carrier"].clone());
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "carrier_access_denied"),
        "E2 must keep the aux violation (deleting the aux check must fail this): {outcome:?}"
    );
}

#[test]
fn a14a_row_budget_truncates_and_keeps_partial_hits() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 2, 50);
    let config = home.config(&home.db());
    hooks::set_rows_cap(Some(10));
    let (response, exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"], "limit": 5}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["status"], "truncated",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "BUDGET_ROWS",
        "{response}"
    );
    assert!(
        !response["results"].as_array().unwrap().is_empty(),
        "{response}"
    );
    assert_eq!(exit, 10, "{response}");
}

#[test]
fn a14b_byte_budget_truncates_with_partial_hits() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 1, 50);
    let conn = Connection::open(home.db()).unwrap();
    conn.execute(
        "UPDATE messages SET content = content || ' ' || ?1",
        ["x".repeat(300)],
    )
    .unwrap();
    drop(conn);
    let config = home.config(&home.db());
    let (response, exit, _) = run_with_status(
        Op::Search,
        &json!({
            "query": "alphamarker", "sources": ["hermes"],
            "budget": {"max_bytes_per_source": 8192}
        }),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["status"], "truncated",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "BUDGET_BYTES",
        "{response}"
    );
    assert_eq!(exit, 10, "{response}");
}

#[test]
fn a14c1_injected_cancel_maps_to_budget_time() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 1, 100);
    let config = home.config(&home.db());
    hooks::set_progress_cancel(true);
    let (response, _exit, _) = run_with_status(
        Op::Search,
        &json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["code"], "BUDGET_TIME",
        "{response}"
    );
    let log = hooks::checkpoints();
    assert!(
        log.iter()
            .any(|checkpoint| checkpoint.source == "progress" && checkpoint.returned),
        "{log:?}"
    );
}

// ---------------------------------------------------------------------------
// A13c / A19 and the remaining matrix rows
// ---------------------------------------------------------------------------

#[test]
fn a13c_cache_hit_describes_the_new_live_carrier_only() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, Some("hermes"), false).unwrap();
    // Replace the live file before the call: O1=O2=O3=new file.
    std::fs::remove_file(home.db()).unwrap();
    create_db(&home.db(), "newmarker");
    hooks::reset_all();
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"], "mode": "exact"}),
        &config,
    );
    assert!(
        !response["results"].as_array().unwrap().is_empty(),
        "the cache still answers the old content: {response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["cache"], "unverified",
        "{response}"
    );
    #[cfg(windows)]
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "verified",
        "{response}"
    );
}

#[test]
fn a19_other_provider_response_keys_are_unchanged() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    std::fs::create_dir_all(home.root.join("notes")).unwrap();
    std::fs::write(home.root.join("notes").join("a.md"), "needle docs\n").unwrap();
    let config = json!({
        "version": 2,
        "sources": [{
            "source_id": "docs",
            "kind": "docs",
            "root": home.root.join("notes").to_string_lossy().replace('\\', "/"),
            "enabled": true
        }],
        "source_order": ["docs"],
        "cache_root": home.dir.path().join("cache").to_string_lossy().replace('\\', "/"),
        "domain": "default",
        "telemetry": {"enabled": false},
        "interpreter": {"kb": {"command": "python", "args": ["-B"], "env": {}}},
    });
    let path = home.root.join("recall-docs.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let response = search(json!({"query": "needle", "sources": ["docs"]}), &path);
    assert_eq!(response["contract_version"], 4, "{response}");
    // No cache for this docs source: the scan answers with INDEX_REQUIRED,
    // exactly as HEAD does. Version 3 is the only allowed difference.
    assert_eq!(
        response["source_status"][0]["status"], "degraded",
        "{response}"
    );
    assert_eq!(
        response["source_status"][0]["code"], "INDEX_REQUIRED",
        "{response}"
    );
    assert!(response["source_status"][0]["detail"]
        .get("carrier")
        .is_none());
    assert!(response.get("diagnostics").is_none());
    let reference = first_ref(&response);
    let read_response = read(json!({"ref": reference}), &path);
    assert_eq!(read_response["ok"], true, "{read_response}");
    assert!(
        read_response.get("diagnostics").is_none(),
        "{read_response}"
    );
    assert!(read_response.get("detail").is_none(), "{read_response}");
    for key in [
        "ok",
        "segments",
        "truncated",
        "warnings",
        "side_effects",
        "text",
        "text_range",
        "range_sha256",
    ] {
        assert!(
            read_response.get(key).is_some(),
            "missing {key}: {read_response}"
        );
    }
}

// ---------------------------------------------------------------------------
// Unix counterparts (compiled only on Unix; never claim `verified`)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn a1u_unix_identity_is_unknown_in_search_and_read() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(response["source_status"][0]["status"], "ok", "{response}");
    let carrier = &response["source_status"][0]["detail"]["carrier"];
    assert_eq!(carrier["identity"], "unknown", "{response}");
    assert!(!response.to_string().contains("\"verified\""));
    let reference = first_ref(&response);
    let read_response = read(json!({"ref": reference}), &config);
    assert_eq!(read_response["ok"], true, "{read_response}");
    assert_eq!(read_response["detail"]["carrier"]["identity"], "unknown");
    assert!(signal_reasons(&read_response)
        .iter()
        .any(|reason| reason == "carrier_identity_unverified_unix"));
}

#[cfg(unix)]
#[test]
fn a4b_unix_replaced_is_proven_by_o1_o3_only() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    let other = home.root.join("other");
    create_db(&home.db(), "alphamarker");
    create_db(&other.join("state.db"), "betamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    {
        let db = home.db();
        let replacement = other.join("state.db");
        arm_once("mid_query_hook", move || {
            let old = db.with_extension("old");
            std::fs::rename(&db, &old).unwrap();
            std::fs::rename(&replacement, &db).unwrap();
        });
    }
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    assert_eq!(
        response["source_status"][0]["detail"]["carrier"]["identity"], "replaced",
        "{response}"
    );
    assert_eq!(hooks::counter("db_probe_open"), 0);
    std::fs::rename(home.db().with_extension("old"), home.db()).unwrap();
    hooks::set_hook("mid_query_hook", None);
    let read_response = read(json!({"ref": reference}), &config);
    assert_eq!(read_response["ok"], false, "{read_response}");
    assert_eq!(hooks::counter("db_probe_open"), 0);
}

// ---------------------------------------------------------------------------
// Controlled long SQL: natural expiry and release (A14c-2 / A17)
// ---------------------------------------------------------------------------

#[test]
fn a14c2_natural_deadline_requests_cancel_at_the_first_expired_checkpoint() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 1, 5);
    {
        let setup = Connection::open(home.db()).unwrap();
        setup
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
    }
    let config = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"test_long_sql": true}}}),
    );
    hooks::reset_all();
    arm_release_checkpoint(&home.db(), true);
    // Re-arm after reset: the config also arms long SQL when loaded below.
    let (response, _exit, _) = run_with_status(
        Op::Search,
        &json!({
            "query": "alphamarker", "sources": ["hermes"],
            "budget": {"max_elapsed_ms_per_source": 4000}
        }),
        &config,
        ExecutionOptions::default(),
    );
    assert_eq!(
        response["source_status"][0]["code"], "BUDGET_TIME",
        "{response}"
    );
    let log = hooks::checkpoints();
    let long: Vec<_> = log
        .iter()
        .filter(|checkpoint| checkpoint.statement == "long_sql")
        .collect();
    let progress: Vec<_> = long
        .iter()
        .filter(|checkpoint| checkpoint.source == "progress")
        .copied()
        .collect();
    let index = progress
        .iter()
        .position(|checkpoint| checkpoint.elapsed_ms >= 4000)
        .expect("a progress checkpoint past the deadline");
    assert!(
        index > 0,
        "there must be a progress checkpoint before expiry: {progress:?}"
    );
    assert!(!progress[index - 1].returned, "{progress:?}");
    assert!(progress[index].returned, "{progress:?}");
    assert!(
        !long
            .iter()
            .any(|checkpoint| checkpoint.source == "pre_next" && checkpoint.returned),
        "the cancel must come from the progress handler, not a row check: {long:?}"
    );
    let releases = hooks::captures("tx_release_state");
    assert!(!releases.is_empty());
    assert!(releases.iter().all(|state| state["autocommit"] == true));
    let long_result = hooks::captures("long_sql_result");
    assert!(
        long_result
            .iter()
            .any(|capture| capture["interrupted"] == true),
        "the long statement must return SQLITE_INTERRUPT: {long_result:?}"
    );
    let checkpoints = hooks::captures("release_checkpoint");
    assert!(
        !checkpoints.is_empty() && checkpoints.iter().all(|capture| capture["busy"] == 0),
        "the release hook must TRUNCATE without a reader: {checkpoints:?}"
    );
}

#[test]
fn a14c2b_watchdog_interrupts_when_the_progress_handler_is_disabled() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 1, 5);
    {
        let setup = Connection::open(home.db()).unwrap();
        setup
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
    }
    let config = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"test_long_sql": true}}}),
    );
    hooks::reset_all();
    hooks::set_disable_progress(true);
    arm_release_checkpoint(&home.db(), true);
    let started = std::time::Instant::now();
    let (response, _exit, _) = run_with_status(
        Op::Search,
        &json!({
            "query": "alphamarker", "sources": ["hermes"],
            "budget": {"max_elapsed_ms_per_source": 4000}
        }),
        &config,
        ExecutionOptions::default(),
    );
    let elapsed = started.elapsed();
    assert_eq!(
        response["source_status"][0]["code"], "BUDGET_TIME",
        "{response}"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(4900),
        "the watchdog must fire at soft budget + 1000 ms, got {elapsed:?}"
    );
    assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
    let log = hooks::checkpoints();
    assert!(
        !log.iter().any(|checkpoint| checkpoint.statement == "long_sql"
            && checkpoint.source == "progress"),
        "the progress handler must be disabled: {log:?}"
    );
    let releases = hooks::captures("tx_release_state");
    assert!(!releases.is_empty());
    assert!(releases.iter().all(|state| state["autocommit"] == true));
    let long_result = hooks::captures("long_sql_result");
    assert!(
        long_result
            .iter()
            .any(|capture| capture["interrupted"] == true),
        "the watchdog must interrupt the long statement itself: {long_result:?}"
    );
    let checkpoints = hooks::captures("release_checkpoint");
    assert!(
        !checkpoints.is_empty() && checkpoints.iter().all(|capture| capture["busy"] == 0),
        "the release hook must TRUNCATE without a reader: {checkpoints:?}"
    );
}

fn assert_first_expiry(log: &[hooks::Checkpoint]) {
    let progress: Vec<_> = log
        .iter()
        .filter(|checkpoint| checkpoint.statement == "long_sql" && checkpoint.source == "progress")
        .collect();
    let index = progress
        .iter()
        .position(|checkpoint| checkpoint.elapsed_ms >= 4000)
        .expect("a progress checkpoint past the deadline");
    assert!(index > 0, "no pre-expiry checkpoint: {progress:?}");
    assert!(!progress[index - 1].returned, "{progress:?}");
    assert!(progress[index].returned, "{progress:?}");
}

#[test]
fn a17_concurrency_pressure_never_lies_and_always_releases() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 2, 10_000);
    // Keep the seed connection open: it holds WAL mode + a non-empty WAL with
    // committed frames the first read snapshot depends on.
    let seed = Connection::open(home.db()).unwrap();
    seed.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    for n in 0..100 {
        seed.execute(
            "INSERT INTO messages (session_id, role, content, timestamp) \
             VALUES ('sess-1','user',?1,?2)",
            rusqlite::params![format!("seed row {n} alphamarker"), 1000.0 + n as f64],
        )
        .unwrap();
    }
    seed.execute(
        "INSERT INTO sessions (id, cwd, title, started_at, ended_at, last_activity_at) \
         VALUES ('sess-ver','/work','ver-0',2000.0,NULL,2000.0)",
        [],
    )
    .unwrap();
    seed.execute(
        "INSERT INTO messages (session_id, role, content, timestamp) \
         VALUES ('sess-ver','user','alphamarker ver-0',2000.0)",
        [],
    )
    .unwrap();
    let wal = home.root.join("state.db-wal");
    assert!(
        std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) > 0,
        "the fixture must start with non-empty WAL frames"
    );
    let normal = home.config(&home.db());
    let long_config = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"test_long_sql": true}}}),
    );
    let reference = {
        let initial = search(
            json!({"query": "alphamarker", "sources": ["hermes"]}),
            &normal,
        );
        first_ref(&initial)
    };
    let expected_sha = reference["fingerprint"]["range_sha256"]
        .as_str()
        .unwrap()
        .to_string();
    hooks::reset_all();
    let stop = Arc::new(AtomicBool::new(false));
    let saw_busy = Arc::new(AtomicBool::new(false));
    let (writer_ready_tx, writer_ready_rx) = std::sync::mpsc::channel();
    let (commit_tx, commit_rx) = std::sync::mpsc::channel::<()>();
    let (version_ack_tx, version_ack_rx) = std::sync::mpsc::channel::<u64>();
    let version_ack_rx = Arc::new(std::sync::Mutex::new(version_ack_rx));
    let writer = {
        let stop = stop.clone();
        let path = home.db();
        std::thread::spawn(move || {
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(std::time::Duration::from_millis(2000))
                .unwrap();
            conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
            let _ = writer_ready_tx.send(());
            let mut n = 0u64;
            loop {
                match commit_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(()) => loop {
                        n += 1;
                        let ts = 3000.0 + n as f64;
                        let sql = format!(
                            "BEGIN; \
                             DELETE FROM messages WHERE session_id='sess-ver'; \
                             UPDATE sessions SET title='ver-{n}' WHERE id='sess-ver'; \
                             INSERT INTO messages (session_id, role, content, timestamp) \
                               VALUES ('sess-ver','user','alphamarker ver-{n}',{ts}); \
                             COMMIT;"
                        );
                        match conn.execute_batch(&sql) {
                            Ok(()) => {
                                let _ = version_ack_tx.send(n);
                                break;
                            }
                            Err(rusqlite::Error::SqliteFailure(inner, _))
                                if matches!(
                                    inner.code,
                                    rusqlite::ErrorCode::DatabaseBusy
                                        | rusqlite::ErrorCode::DatabaseLocked
                                ) =>
                            {
                                let _ = conn.execute_batch("ROLLBACK;");
                                n -= 1;
                                std::thread::sleep(std::time::Duration::from_millis(20));
                            }
                            Err(error) => panic!("writer version transaction failed: {error}"),
                        }
                    },
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
    };
    let checkpoints_seen = Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
    let (checkpoint_ready_tx, checkpoint_ready_rx) = std::sync::mpsc::channel();
    let checkpointer = {
        let stop = stop.clone();
        let path = home.db();
        let seen = checkpoints_seen.clone();
        let saw_busy = saw_busy.clone();
        std::thread::spawn(move || {
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(std::time::Duration::from_millis(1000))
                .unwrap();
            conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
            let _ = checkpoint_ready_tx.send(());
            while !stop.load(Ordering::Relaxed) {
                if let Ok(busy) = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    row.get::<_, i64>(0)
                }) {
                    if busy == 1 {
                        saw_busy.store(true, Ordering::SeqCst);
                    }
                    seen.lock().unwrap().push(busy);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    // Both workers must be live before the first call.
    writer_ready_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("writer ready");
    checkpoint_ready_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("checkpointer ready");

    let mut expiries = 0;
    for _ in 0..20 {
        hooks::clear_checkpoints();
        saw_busy.store(false, Ordering::SeqCst);
        {
            let commit = commit_tx.clone();
            let ack = version_ack_rx.clone();
            arm_once("after_snapshot_hook", move || {
                commit.send(()).expect("request version commit");
                ack.lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("writer commit ack");
            });
        }
        let response = search(
            json!({
                "query": "alphamarker", "sources": ["hermes"],
                "budget": {"max_elapsed_ms_per_source": 4000}
            }),
            &long_config,
        );
        assert_ne!(
            response["source_status"][0]["status"], "error",
            "no identity false positive: {response}"
        );
        assert_eq!(
            response["source_status"][0]["code"], "BUDGET_TIME",
            "{response}"
        );
        assert_first_expiry(&hooks::checkpoints());
        assert!(
            saw_busy.load(Ordering::SeqCst),
            "a checkpoint must see this call's read snapshot"
        );
        expiries += 1;
    }
    for _ in 0..40 {
        {
            let commit = commit_tx.clone();
            let ack = version_ack_rx.clone();
            arm_once("after_snapshot_hook", move || {
                commit.send(()).expect("request version commit");
                ack.lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("writer commit ack");
            });
        }
        let response = search(
            json!({"query": "alphamarker ver", "sources": ["hermes"], "limit": 50}),
            &normal,
        );
        assert_ne!(response["source_status"][0]["status"], "error");
        let results = response["results"].as_array().unwrap();
        assert!(!results.is_empty(), "{response}");
        let mut saw_versioned = false;
        for hit in results {
            if hit["ref"]["locator"]["session_id"] != "sess-ver" {
                continue;
            }
            saw_versioned = true;
            let title = version_marker(hit["title"].as_str().unwrap_or(""));
            let snippet = version_marker(hit["snippet"].as_str().unwrap_or(""));
            assert_eq!(
                title, snippet,
                "sessions/messages came from different snapshots: {hit}"
            );
            assert!(title.is_some(), "{hit}");
        }
        assert!(
            saw_versioned,
            "the version session must be visible: {response}"
        );
    }
    for _ in 0..40 {
        let response = read(json!({"ref": reference, "max_bytes": 4096}), &normal);
        assert_eq!(response["ok"], true, "{response}");
        assert!(
            response["text"]
                .as_str()
                .is_some_and(|text| text.contains("alphamarker")),
            "torn readback: {response}"
        );
        assert_eq!(
            response["range_sha256"], expected_sha,
            "readback hash changed: {response}"
        );
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    checkpointer.join().unwrap();

    assert_eq!(expiries, 20, "expiry_observed = {expiries}");
    let releases = hooks::captures("tx_release_state");
    assert_eq!(releases.len(), 100, "one release record per call");
    assert!(releases.iter().all(|state| state["autocommit"] == true));
    let long_results = hooks::captures("long_sql_result");
    assert_eq!(long_results.len(), 20);
    assert!(long_results
        .iter()
        .all(|capture| capture["interrupted"] == true));
    assert!(
        checkpoints_seen.lock().unwrap().contains(&1),
        "at least one concurrent checkpoint must observe the read snapshot"
    );
    let checkpoint = Connection::open(home.db()).unwrap();
    let busy: i64 = checkpoint
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .expect("final checkpoint");
    assert_eq!(busy, 0);
}
#[cfg(unix)]
#[test]
fn a18_readonly_wal_records_its_actual_outcome() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let writer = Connection::open(home.db()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let config = home.config(&home.db());
    let response = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let status = response["source_status"][0]["status"].as_str().unwrap();
    assert!(status == "ok" || status == "unavailable", "{response}");
    assert!(!response.to_string().contains("immutable"));
}

struct Mcp {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    id: i64,
}

impl Mcp {
    fn start(config: &Path, strict: bool) -> Mcp {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-memory"));
        command
            .arg("mcp")
            .arg("--config")
            .arg(config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if strict {
            command.arg("--strict-snapshot");
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Mcp {
            child,
            stdin,
            stdout,
            id: 1,
        };
        let init = mcp.request("initialize", json!({"protocolVersion": "2024-11-05"}));
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));
        mcp
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.id;
        self.id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.read_line_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn read_line_timeout(&mut self, timeout: std::time::Duration) -> Result<Value, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let stdout = &mut self.stdout;
            let handle = scope.spawn(move || {
                let mut line = String::new();
                let read = stdout.read_line(&mut line);
                let _ = tx.send((read, line));
            });
            match rx.recv_timeout(timeout) {
                Ok((read, line)) => {
                    let _ = handle.join();
                    match read {
                        Ok(0) => Err("mcp closed stdout".to_string()),
                        Ok(_) => serde_json::from_str(&line).map_err(|error| error.to_string()),
                        Err(error) => Err(format!("mcp read failed: {error}")),
                    }
                }
                Err(_) => {
                    // A live but silent child must not block the suite forever.
                    let _ = self.child.kill();
                    let _ = handle.join();
                    Err("mcp response timeout".to_string())
                }
            }
        })
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }

    /// Send a `tools/call` without reading its response, so the test can act
    /// while the server is still inside the request.
    fn start_call(&mut self, tool: &str, arguments: Value) -> i64 {
        let id = self.id;
        self.id += 1;
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        }));
        id
    }

    fn read_id(&mut self, id: i64) -> Value {
        let response = self
            .read_line_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(response["id"], json!(id));
        response
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn mcp_result(response: &Value) -> &Value {
    response
        .get("result")
        .unwrap_or_else(|| panic!("expected a result, got {response}"))
}

/// `isError` must be a real serialized field, and the text payload must equal
/// `structuredContent` field by field.
fn assert_wire(result: &Value) {
    assert!(
        result.get("isError").is_some(),
        "result.isError is missing: {result}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing text payload: {result}"));
    let parsed: Value = serde_json::from_str(text).expect("text payload is JSON");
    assert_eq!(&parsed, &result["structuredContent"], "{result}");
}

#[cfg(windows)]
#[test]
fn a21_identity_violation_over_mcp_wire() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    let fixture = junction_home("alphamarker", "betamarker");
    let barrier = fixture.home.dir.path().join("mcp-barrier");
    let config = fixture.home.write_config(
        &fixture.current.join("state.db"),
        json!({"diagnostics": {"carrier": {
            "test_barrier": barrier.to_string_lossy().replace('\\', "/")
        }}}),
    );
    let mut mcp = Mcp::start(&config, false);
    let id = mcp.start_call(
        "memory_search",
        json!({"query": "alphamarker", "sources": ["hermes"]}),
    );
    // Real cross-process barrier: wait until the child has sampled O1/O2,
    // then repoint and release it. No timing-based sleep.
    let ready = barrier.join("ready");
    let error = barrier.join("error");
    let started = std::time::Instant::now();
    while !ready.is_file() {
        assert!(!error.is_file(), "server barrier failed: {error:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the server did not reach the O1/O2 barrier"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    repoint(&fixture.current, &fixture.payload_b);
    std::fs::write(barrier.join("go"), b"1").unwrap();
    let ack = barrier.join("go_ack");
    let started = std::time::Instant::now();
    while !ack.is_file() {
        assert!(!error.is_file(), "server barrier failed: {error:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the server did not consume the barrier release"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let response = mcp.read_id(id);
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], false, "{response}");
    let structured = &result["structuredContent"];
    assert_eq!(
        structured["source_status"][0]["code"], "SIDE_EFFECT_VIOLATION",
        "{response}"
    );
    assert_eq!(structured["source_status"][0]["status"], "error");
    assert_eq!(structured["errors"].as_array().unwrap().len(), 1);
    assert_eq!(structured["errors"][0]["code"], "SIDE_EFFECT_VIOLATION");
    assert_eq!(
        structured["results"].as_array().unwrap().len(),
        0,
        "{response}"
    );
    assert!(structured["pagination"]["sources_incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .any(|source| source == "hermes"));
}

#[test]
fn a21_mcp_is_error_matrix() {
    let _serial = serial();
    let _reset = ResetOnDrop;
    assert_eq!(IS_ERROR_CODES.len(), 10);
    for code in IS_ERROR_CODES {
        assert!(is_error_code(code), "{code} must be in IS_ERROR_CODES");
    }
    for code in [
        codes::DB_LOCKED,
        codes::DB_CORRUPT,
        codes::DB_UNAVAILABLE,
        codes::SIDE_EFFECT_VIOLATION,
        codes::RECORD_SKIPPED,
    ] {
        assert!(
            !is_error_code(code),
            "{code} must not flip search/recent isError"
        );
    }
    // ① DB_LOCKED
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let writer = Connection::open(home.db()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    let mut mcp = Mcp::start(&config, false);
    let response = mcp.call(
        "memory_search",
        json!({"query": "alphamarker", "sources": ["hermes"]}),
    );
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], false, "{response}");
    let structured = &result["structuredContent"];
    assert_eq!(structured["source_status"][0]["code"], "DB_LOCKED");
    assert_eq!(structured["source_status"][0]["status"], "degraded");
    assert_eq!(structured["errors"].as_array().unwrap().len(), 0);
    assert!(!structured["pagination"]["sources_incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .any(|source| source == "hermes"));
    let text: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or_default()).unwrap();
    assert_eq!(&text, structured);
    drop(mcp);
    writer.execute_batch("ROLLBACK;").unwrap();

    // ③ DB_CORRUPT and ⑤ recent initial corruption.
    std::fs::write(home.db(), b"not a database").unwrap();
    let mut mcp = Mcp::start(&config, false);
    let response = mcp.call(
        "memory_search",
        json!({"query": "alphamarker", "sources": ["hermes"]}),
    );
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], false, "{response}");
    assert_eq!(
        result["structuredContent"]["source_status"][0]["code"],
        "DB_CORRUPT"
    );
    assert_eq!(
        result["structuredContent"]["source_status"][0]["status"],
        "unavailable"
    );
    assert_eq!(
        result["structuredContent"]["errors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        result["structuredContent"]["errors"][0]["code"], "DB_CORRUPT",
        "{response}"
    );
    assert!(
        result["structuredContent"]["pagination"]["sources_incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source == "hermes")
    );
    let response = mcp.call(
        "memory_recent",
        json!({"sources": ["hermes"], "limit": 5, "tail_turns": 1}),
    );
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], false, "{response}");
    assert_eq!(
        result["structuredContent"]["source_status"][0]["code"],
        "DB_CORRUPT"
    );
    assert_eq!(
        result["structuredContent"]["source_status"][0]["status"],
        "unavailable"
    );
    assert_eq!(
        result["structuredContent"]["errors"][0]["code"],
        "DB_CORRUPT"
    );
    assert_eq!(
        result["structuredContent"]["errors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    drop(mcp);

    // ④ strict D1.
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let mut mcp = Mcp::start(&config, true);
    let response = mcp.call(
        "memory_search",
        json!({"query": "alphamarker", "sources": ["hermes"]}),
    );
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], false, "{response}");
    assert_eq!(
        result["structuredContent"]["source_status"][0]["code"],
        "DB_UNAVAILABLE"
    );
    assert_eq!(
        result["structuredContent"]["source_status"][0]["detail"]["reason"],
        "strict_snapshot_unsupported_for_hermes_db"
    );
    assert_eq!(
        result["structuredContent"]["source_status"][0]["status"],
        "unavailable"
    );
    assert_eq!(
        result["structuredContent"]["errors"][0]["code"], "DB_UNAVAILABLE",
        "{response}"
    );
    assert_eq!(
        result["structuredContent"]["errors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        result["structuredContent"]["pagination"]["sources_incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source == "hermes")
    );
    drop(mcp);

    // ⑥ recent tail corruption over the wire: partial, one RECORD_SKIPPED.
    let home = Home::new();
    create_db_rows(&home.db(), "alphamarker", 3, 2);
    let config = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"test_statement_error_once": true}}}),
    );
    let mut mcp = Mcp::start(&config, false);
    let response = mcp.call(
        "memory_recent",
        json!({"sources": ["hermes"], "limit": 5, "tail_turns": 1}),
    );
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], false, "{response}");
    assert_eq!(
        result["structuredContent"]["source_status"][0]["status"], "partial",
        "{response}"
    );
    assert_eq!(
        result["structuredContent"]["errors"][0]["code"], "RECORD_SKIPPED",
        "{response}"
    );
    assert_eq!(
        result["structuredContent"]["errors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    drop(mcp);

    // Readback budget (exit 2) is a result with `isError:true`.
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let initial_config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &initial_config,
    );
    let reference = first_ref(&initial);
    let capped = home.write_config(
        &home.db(),
        json!({"diagnostics": {"carrier": {"test_rows_cap": 1}}}),
    );
    let mut mcp = Mcp::start(&capped, false);
    let response = mcp.call("memory_read", json!({"ref": reference}));
    assert!(response.get("error").is_none(), "{response}");
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], true, "{response}");
    assert_eq!(result["structuredContent"]["ok"], false);
    assert_eq!(result["structuredContent"]["code"], "BUDGET_ROWS");
    drop(mcp);

    // A read failure that exits 2 (DB unavailable/corrupt) must be a result
    // with `isError:true`, not a JSON-RPC protocol error.
    let home = Home::new();
    create_db(&home.db(), "alphamarker");
    let config = home.config(&home.db());
    let initial = search(
        json!({"query": "alphamarker", "sources": ["hermes"]}),
        &config,
    );
    let reference = first_ref(&initial);
    std::fs::write(home.db(), b"not a database").unwrap();
    let mut mcp = Mcp::start(&config, false);
    let response = mcp.call("memory_read", json!({"ref": reference}));
    assert!(response.get("error").is_none(), "{response}");
    let result = mcp_result(&response).clone();
    assert_wire(&result);
    assert_eq!(result["isError"], true, "{response}");
    assert_eq!(result["structuredContent"]["ok"], false);
    assert_eq!(result["structuredContent"]["code"], "DB_CORRUPT");
}
