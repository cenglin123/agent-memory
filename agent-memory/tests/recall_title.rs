//! Session labels are searchable: a name that exists only in a title must
//! answer a query, per source, without one repeated label flooding the page.
//!
//! Every fixture is synthetic and lives under a per-test temporary root. The
//! title-only names never appear in any body, so a hit proves the title channel
//! (not a body match) answered it.

use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::fulltext::{freshness, index_path};
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

mod support;

/// Four characters (trigram-indexable): exercises the label index.
const LONG_NAME: &str = "欧阳慕白";
/// Two characters: a trigram cannot index it, so this exercises the narrow
/// `sessions` label path merged into the legacy scan.
const SHORT_NAME: &str = "苏黎";
const BODY: &str = "普通的会话正文，不包含任何标题里的名字。";

fn config_value(sources: Vec<Value>, order: Vec<&str>, cache: &Path) -> Value {
    json!({
        "version": 2,
        "sources": sources,
        "source_order": order,
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "cache_root": cache.to_string_lossy(),
        "domain": "default",
        "telemetry": {"enabled": false}
    })
}

fn source(id: &str, kind: &str, root: &Path) -> Value {
    json!({
        "source_id": id,
        "kind": kind,
        "root": root.to_string_lossy().replace('\\', "/"),
        "enabled": true,
        "index": true,
    })
}

fn search(config: &Path, request: Value) -> Value {
    let parsed = load_config(config).expect("config loads");
    let request = SearchRequest::parse(&request).expect("request parses");
    serde_json::to_value(memory_search(&parsed, &request)).unwrap()
}

fn exact(config: &Path, query: &str, source_id: &str, limit: u64) -> Value {
    search(
        config,
        json!({
            "query": query, "mode": "exact", "sources": [source_id], "limit": limit
        }),
    )
}

fn results(response: &Value) -> &Vec<Value> {
    response["results"].as_array().expect("results")
}

fn session_of(hit: &Value) -> &str {
    hit["ref"]["locator"]["session_id"]
        .as_str()
        .expect("session id")
}

fn hits_for(response: &Value, session_id: &str) -> Vec<Value> {
    results(response)
        .iter()
        .filter(|hit| session_of(hit) == session_id)
        .cloned()
        .collect()
}

/// A hit from a title must be a real unit: the returned ref reads back a body.
fn assert_ref_reads_back(config: &Path, hit: &Value) {
    let parsed = load_config(config).expect("config loads");
    let request = ReadRequest::parse(&json!({"ref": hit["ref"]})).expect("read request");
    let response = memory_read(&parsed, &request);
    assert!(response.ok, "title hit ref must read back: {response:?}");
    let text = response
        .segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<String>();
    assert!(!text.trim().is_empty(), "read-back carried no body text");
    assert!(
        !text.contains(LONG_NAME) && !text.contains(SHORT_NAME),
        "read-back must be the body, not the title: {text:?}"
    );
}

// ---------------------------------------------------------------------------
// OpenCode: the long-term title channel and the short-term label table
// ---------------------------------------------------------------------------

fn opencode_fixture(env: &support::TestEnv) -> PathBuf {
    let root = env.root("oc-title");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    let sessions = [
        ("s-long", format!("{LONG_NAME} 长会话")),
        ("s-short", format!("{SHORT_NAME} 短会话")),
        ("s-body", "普通标题".to_string()),
    ];
    for (index, (session, title)) in sessions.iter().enumerate() {
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?4)",
            rusqlite::params![session, title, index as i64 * 10, 1_000i64 + index as i64],
        )
        .unwrap();
    }
    // Hundreds of units carrying the same label: the title channel must still
    // return one representative per session.
    for session in ["s-long", "s-short"] {
        for index in 0..300 {
            conn.execute(
                "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
                 VALUES (?1, ?2, ?3, 'user', ?4, ?5)",
                rusqlite::params![
                    format!("{session}-m{index}"),
                    session,
                    index,
                    1_000 + index,
                    json!({"text": format!("{BODY} 第 {index} 条")}).to_string()
                ],
            )
            .unwrap();
        }
    }
    // A body-only match: proves a title hit does not replace or duplicate it.
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('s-body-m1', 's-body', 1, 'user', 2000, ?1)",
        rusqlite::params![json!({"text": format!("{BODY} {LONG_NAME} 出现在正文")}).to_string()],
    )
    .unwrap();
    drop(conn);
    root
}

#[test]
fn opencode_title_only_hit_reads_back_and_short_name_is_found() {
    let env = support::TestEnv::new();
    let root = opencode_fixture(&env);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-title.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    // Long enough for the trigram title channel.
    let long = exact(&config, LONG_NAME, "oc", 20);
    let long_hits = hits_for(&long, "s-long");
    assert_eq!(long_hits.len(), 1, "one representative per session: {long}");
    assert!(
        long_hits[0]["title"].as_str().unwrap().contains(LONG_NAME),
        "the hit names its session label: {long}"
    );
    assert_ref_reads_back(&config, &long_hits[0]);
    assert_eq!(
        long["source_status"][0]["detail"]["exact"]["title_hits"],
        json!(1),
        "the title channel reports one collapsed session: {long}"
    );
    // The body match is still returned and not duplicated by the title path.
    assert_eq!(hits_for(&long, "s-body").len(), 1, "{long}");

    // Two characters cannot enter `MATCH`: the narrow label table answers and
    // the scan still answers the body.
    let short = exact(&config, SHORT_NAME, "oc", 20);
    let short_hits = hits_for(&short, "s-short");
    assert_eq!(short_hits.len(), 1, "short title-only name must be found: {short}");
    assert_eq!(
        short["source_status"][0]["status"], "ok",
        "a title hit must not leave the source `empty`: {short}"
    );
    assert_ref_reads_back(&config, &short_hits[0]);
    assert_eq!(
        short["source_status"][0]["detail"]["exact"]["reason"],
        "short_terms_fallback",
        "the body is still answered by the scan: {short}"
    );
    assert_eq!(
        short["source_status"][0]["detail"]["exact"]["title_hits"],
        json!(1),
        "a scan fallback discloses the label rows it appended: {short}"
    );
}

// ---------------------------------------------------------------------------
// One case per non-OpenCode source
// ---------------------------------------------------------------------------

#[test]
fn codex_thread_title_is_searchable() {
    let env = support::TestEnv::new();
    let home = env.root("codex-title");
    let session = "11111111-1111-4111-8111-111111111111";
    support::build_codex_rollout(
        &home,
        session,
        &[
            support::codex_meta(session),
            support::codex_user(BODY),
        ],
    );
    support::build_session_index(
        &home.join("session_index.jsonl"),
        &[(session, &format!("{LONG_NAME} codex 复盘"))],
    );
    let cache = env.root("cache");
    let config = env.write_json(
        "codex-title.json",
        &config_value(vec![source("cx", "codex", &home)], vec!["cx"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = exact(&config, LONG_NAME, "cx", 10);
    let hits = hits_for(&response, session);
    assert_eq!(hits.len(), 1, "codex thread title must answer: {response}");
    assert_ref_reads_back(&config, &hits[0]);
}

#[test]
fn claude_ai_title_record_is_searchable() {
    let env = support::TestEnv::new();
    let root = env.root("claude-title");
    let session = "22222222-2222-4222-8222-222222222222";
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
        json!({"type": "ai-title", "aiTitle": format!("{LONG_NAME} claude 复盘"), "sessionId": session}),
        json!({
            "type": "user", "sessionId": session, "uuid": "u1",
            "timestamp": "2026-10-25T13:25:00Z",
            "message": {"role": "user", "content": BODY}
        }),
    ];
    std::fs::write(
        dir.join(format!("{session}.jsonl")),
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "claude-title.json",
        &config_value(vec![source("cc", "claude_code", &root)], vec!["cc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = exact(&config, LONG_NAME, "cc", 10);
    let hits = hits_for(&response, session);
    assert_eq!(hits.len(), 1, "claude ai-title must answer: {response}");
    assert_ref_reads_back(&config, &hits[0]);
}

#[test]
fn dsh_session_title_event_is_searchable() {
    let env = support::TestEnv::new();
    let root = env.root("dsh-title");
    let session = "33333333-3333-4333-8333-333333333333";
    let dir = root
        .join("--C-Users-x-Project--")
        .join(format!("session-{session}"));
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
        json!({
            "type": "session", "version": 4, "id": session,
            "createdAt": 1_700_000_000_000i64, "cwd": "C:/work",
        }),
        json!({
            "type": "user/message", "seq": 1, "time": 1_700_000_001_000i64,
            "data": {
                "id": "m1", "role": "user", "source": {"kind": "user"},
                "content": [{"type": "text", "text": BODY}]
            }
        }),
        json!({
            "type": "session/title", "seq": 2, "time": 1_700_000_002_000i64,
            "data": {"title": format!("{LONG_NAME} dsh 复盘")}
        }),
    ];
    let mut bytes = Vec::new();
    for line in &lines {
        let text = format!("{line}\n");
        bytes.extend_from_slice(
            &zstd::stream::encode_all(text.as_bytes(), 3).expect("zstd frame"),
        );
    }
    std::fs::write(dir.join("session.v4.jsonl.zstd"), bytes).unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "dsh-title.json",
        &config_value(vec![source("dsh", "dsh", &root)], vec!["dsh"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = exact(&config, LONG_NAME, "dsh", 10);
    let hits = hits_for(&response, session);
    assert_eq!(hits.len(), 1, "dsh session/title must answer: {response}");
    assert_ref_reads_back(&config, &hits[0]);
}

#[test]
fn workbuddy_ai_title_record_is_searchable() {
    let env = support::TestEnv::new();
    let root = env.root("wb-title");
    let session = "44444444-4444-4444-8444-444444444444";
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
        json!({
            "id": "title-1", "timestamp": 1_796_549_379_515i64,
            "type": "ai-title", "aiTitle": format!("{LONG_NAME} workbuddy 复盘"),
            "sessionId": session, "cwd": "C:/work"
        }),
        json!({
            "id": "u1", "timestamp": 1_796_549_380_000i64, "type": "message",
            "role": "user", "content": [{"type": "text", "text": BODY}],
            "sessionId": session, "cwd": "C:/work"
        }),
    ];
    std::fs::write(
        dir.join(format!("{session}.jsonl")),
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "workbuddy-title.json",
        &config_value(
            vec![source("wb", "workbuddy", &root)],
            vec!["wb"],
            &cache,
        ),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = exact(&config, LONG_NAME, "wb", 10);
    let hits = hits_for(&response, session);
    assert_eq!(hits.len(), 1, "workbuddy ai-title must answer: {response}");
    assert_ref_reads_back(&config, &hits[0]);
}

#[test]
fn hermes_session_title_is_searchable() {
    let env = support::TestEnv::new();
    let root = env.root("hermes-title");
    let db = root.join("state.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY, cwd TEXT, title TEXT,
            started_at REAL NOT NULL, ended_at REAL, last_activity_at REAL);
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT, tool_call_id TEXT, tool_calls TEXT,
            tool_name TEXT, timestamp REAL NOT NULL,
            active INTEGER NOT NULL DEFAULT 1, compacted INTEGER NOT NULL DEFAULT 0,
            display_metadata TEXT, reasoning TEXT);
        "#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions VALUES ('sess-title', '/work', ?1, 100.0, NULL, 500.0)",
        rusqlite::params![format!("{LONG_NAME} hermes 复盘")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (session_id, role, content, timestamp) VALUES ('sess-title', 'user', ?1, 110.0)",
        rusqlite::params![BODY],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let mut entry = source("hs", "hermes", &root);
    entry["db"] = json!(db.to_string_lossy().replace('\\', "/"));
    let config = env.write_json(
        "hermes-title.json",
        &config_value(vec![entry], vec!["hs"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = exact(&config, LONG_NAME, "hs", 10);
    let hits = hits_for(&response, "sess-title");
    assert_eq!(hits.len(), 1, "hermes session title must answer: {response}");
    assert_ref_reads_back(&config, &hits[0]);
}

/// The same title on hundreds of units must not push other sessions out of the
/// page: the title channel contributes one row per session, not one per unit.
#[test]
fn a_repeated_title_does_not_flood_the_page() {
    let env = support::TestEnv::new();
    let root = opencode_fixture(&env);
    let cache = env.root("cache");
    let config = env.write_json(
        "flood.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = exact(&config, LONG_NAME, "oc", 10);
    assert_eq!(
        hits_for(&response, "s-long").len(),
        1,
        "300 label-carrying units must collapse to one hit: {response}"
    );
    assert_eq!(
        hits_for(&response, "s-body").len(),
        1,
        "the body hit must stay in the page: {response}"
    );
    assert!(
        results(&response).len() <= 10,
        "the page stays bounded: {response}"
    );
}

// ---------------------------------------------------------------------------
// B1: labels change independently of body rows
// ---------------------------------------------------------------------------

fn first_report_status(reports: &[agent_memory::recall::fulltext::build::BuildReport]) -> String {
    reports.first().expect("one report").status.clone()
}

fn labels_changed(reports: &[agent_memory::recall::fulltext::build::BuildReport]) -> u64 {
    reports
        .first()
        .and_then(|report| report.detail.as_ref())
        .and_then(|detail| detail.get("labels_changed"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

#[test]
fn codex_thread_title_change_reaches_an_unchanged_rollout() {
    let env = support::TestEnv::new();
    let home = env.root("codex-title-change");
    let session = "55555555-5555-4555-8555-555555555555";
    support::build_codex_rollout(
        &home,
        session,
        &[support::codex_meta(session), support::codex_user(BODY)],
    );
    let old_name = "旧线索甲";
    support::build_session_index(
        &home.join("session_index.jsonl"),
        &[(session, &format!("{old_name} 旧标题"))],
    );
    let cache = env.root("cache");
    let config = env.write_json(
        "codex-title-change.json",
        &config_value(vec![source("cx", "codex", &home)], vec!["cx"], &cache),
    );
    let parsed = load_config(&config).unwrap();
    assert_eq!(first_report_status(&index_all(&parsed, None, false).unwrap()), "built");

    // The rollout did not change: only the external thread title did.
    support::build_session_index(
        &home.join("session_index.jsonl"),
        &[(session, &format!("{LONG_NAME} 新标题"))],
    );
    let reports = index_all(&parsed, None, false).unwrap();
    assert_eq!(first_report_status(&reports), "updated", "{reports:?}");
    assert_eq!(labels_changed(&reports), 1, "{reports:?}");

    let fresh = exact(&config, LONG_NAME, "cx", 10);
    assert_eq!(
        hits_for(&fresh, session).len(),
        1,
        "the new thread title must answer: {fresh}"
    );
    let old = exact(&config, old_name, "cx", 10);
    assert!(
        hits_for(&old, session).is_empty(),
        "the old label must be replaced: {old}"
    );

    // A round that really changed nothing still writes nothing.
    let unchanged = index_all(&parsed, None, false).unwrap();
    assert_eq!(first_report_status(&unchanged), "unchanged", "{unchanged:?}");
}

#[test]
fn claude_title_only_append_reaches_the_label_index() {
    let env = support::TestEnv::new();
    let root = env.root("claude-title-change");
    let session = "66666666-6666-4666-8666-666666666666";
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session}.jsonl"));
    let old_name = "旧线索乙";
    let mut lines = vec![
        json!({"type": "ai-title", "aiTitle": format!("{old_name} 旧 claude 标题"), "sessionId": session}),
        json!({
            "type": "user", "sessionId": session, "uuid": "u1",
            "timestamp": "2026-10-25T13:25:00Z",
            "message": {"role": "user", "content": BODY}
        }),
    ];
    std::fs::write(
        &path,
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "claude-title-change.json",
        &config_value(vec![source("cc", "claude_code", &root)], vec!["cc"], &cache),
    );
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();

    // A title record appended with no body row: the projector yields no unit,
    // but the label must still move.
    lines.push(json!({
        "type": "ai-title", "aiTitle": format!("{LONG_NAME} 新 claude 标题"), "sessionId": session
    }));
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", lines.last().unwrap()).unwrap();
    drop(file);
    let reports = index_all(&parsed, None, false).unwrap();
    assert_eq!(first_report_status(&reports), "updated", "{reports:?}");
    assert_eq!(labels_changed(&reports), 1, "{reports:?}");

    let fresh = exact(&config, LONG_NAME, "cc", 10);
    assert_eq!(
        hits_for(&fresh, session).len(),
        1,
        "the appended ai-title must answer: {fresh}"
    );
    let old = exact(&config, old_name, "cc", 10);
    assert!(
        hits_for(&old, session).is_empty(),
        "the old label must be replaced: {old}"
    );
}

#[test]
fn workbuddy_title_only_append_reaches_the_label_index() {
    let env = support::TestEnv::new();
    let root = env.root("wb-title-change");
    let session = "77777777-7777-4777-8777-777777777777";
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session}.jsonl"));
    let old_name = "旧线索丙";
    let mut lines = vec![
        json!({
            "id": "title-1", "timestamp": 1_796_549_379_515i64,
            "type": "ai-title", "aiTitle": format!("{old_name} 旧 wb 标题"),
            "sessionId": session, "cwd": "C:/work"
        }),
        json!({
            "id": "u1", "timestamp": 1_796_549_380_000i64, "type": "message",
            "role": "user", "content": [{"type": "text", "text": BODY}],
            "sessionId": session, "cwd": "C:/work"
        }),
    ];
    std::fs::write(
        &path,
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "wb-title-change.json",
        &config_value(vec![source("wb", "workbuddy", &root)], vec!["wb"], &cache),
    );
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();

    lines.push(json!({
        "id": "title-2", "timestamp": 1_796_549_381_000i64,
        "type": "ai-title", "aiTitle": format!("{LONG_NAME} 新 wb 标题"),
        "sessionId": session, "cwd": "C:/work"
    }));
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", lines.last().unwrap()).unwrap();
    drop(file);
    let reports = index_all(&parsed, None, false).unwrap();
    assert_eq!(first_report_status(&reports), "updated", "{reports:?}");
    assert_eq!(labels_changed(&reports), 1, "{reports:?}");

    let fresh = exact(&config, LONG_NAME, "wb", 10);
    assert_eq!(
        hits_for(&fresh, session).len(),
        1,
        "the appended AI title must answer: {fresh}"
    );
    let old = exact(&config, old_name, "wb", 10);
    assert!(
        hits_for(&old, session).is_empty(),
        "the old label must be replaced: {old}"
    );
}

// ---------------------------------------------------------------------------
// B2: the label limit is applied after filters, and every path discloses it
// ---------------------------------------------------------------------------

#[test]
fn a_late_valid_label_is_not_lost_to_a_raw_scan_limit() {
    let env = support::TestEnv::new();
    let root = env.root("oc-limit");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch("BEGIN;").unwrap();
    let valid = "s-valid";
    for index in 0..2001usize {
        let session_id = if index == 2000 {
            valid.to_string()
        } else {
            format!("s-{index:04}")
        };
        let title = if index == 2000 {
            // Long label: it ranks after the short labels in the FTS table.
            format!("needle {}", "x".repeat(800))
        } else {
            "needle".to_string()
        };
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?4)",
            rusqlite::params![session_id, title, index as i64, index as i64],
        )
        .unwrap();
        let ts = if index == 2000 { 2_000_000i64 } else { 1_000i64 };
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-{index:04}"),
                session_id,
                ts,
                json!({"text": BODY}).to_string()
            ],
        )
        .unwrap();
    }
    let _ = valid;
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-limit.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = search(
        &config,
        json!({
            "query": "needle", "mode": "exact", "sources": ["oc"], "limit": 10,
            "since": "1970-01-01T00:16:40Z"
        }),
    );
    let hits = results(&response);
    assert_eq!(hits.len(), 1, "the one in-range label must be found: {response}");
    assert_eq!(session_of(&hits[0]), valid, "{response}");
    assert!(
        response["source_status"][0]["detail"]["exact"]["title_sessions_scanned"]
            .as_u64()
            .unwrap()
            >= 2001,
        "the scan must pass the old 2000-row cap: {response}"
    );
}

#[test]
fn short_label_channel_returns_every_qualified_session() {
    let env = support::TestEnv::new();
    let root = env.root("oc-short-cap");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch("BEGIN;").unwrap();
    for index in 0..51i64 {
        let session = format!("s-{index:02}");
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?3)",
            rusqlite::params![session, format!("{SHORT_NAME}会话{index}"), index],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-{index:02}"),
                session,
                index,
                json!({"text": BODY}).to_string()
            ],
        )
        .unwrap();
    }
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-short-cap.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let exact_response = exact(&config, SHORT_NAME, "oc", 100);
    let exact_detail = &exact_response["source_status"][0]["detail"]["exact"];
    assert_eq!(results(&exact_response).len(), 51, "{exact_response}");
    assert_eq!(exact_detail["title_sessions"], json!(51), "{exact_response}");
    assert!(
        exact_detail.get("title_sessions_clipped").is_none(),
        "there is no fixed session cap to clip: {exact_response}"
    );
    assert!(
        exact_detail.get("title_scan_clipped").is_none(),
        "no scan cap is reported: {exact_response}"
    );

    let hybrid_response = search(
        &config,
        json!({
            "query": SHORT_NAME, "mode": "hybrid", "sources": ["oc"], "limit": 100
        }),
    );
    let hybrid_detail = &hybrid_response["source_status"][0]["detail"]["hybrid"];
    assert_eq!(
        hybrid_detail["title_sessions"], json!(51),
        "hybrid must see every qualified short-label session: {hybrid_response}"
    );
    assert!(
        hybrid_detail.get("title_sessions_clipped").is_none(),
        "there is no fixed session cap to clip: {hybrid_response}"
    );
}

// ---------------------------------------------------------------------------
// B3: time order includes title-only sessions before the page is cut
// ---------------------------------------------------------------------------

fn timed_opencode(env: &support::TestEnv, name: &str, sessions: &[(&str, &str, i64)]) -> PathBuf {
    let root = env.root(name);
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    for (index, (session, title, ts)) in sessions.iter().enumerate() {
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?3)",
            rusqlite::params![session, title, ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-{index}"),
                session,
                ts,
                json!({"text": BODY}).to_string()
            ],
        )
        .unwrap();
    }
    drop(conn);
    root
}

#[test]
fn newest_page_keeps_a_newer_title_only_session() {
    let env = support::TestEnv::new();
    let root = timed_opencode(
        &env,
        "oc-newest",
        &[
            ("s-title", LONG_NAME, 3_000),
            ("s-body", "body only", 2_000),
        ],
    );
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-newest.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
            "order": "newest", "limit": 1
        }),
    );
    assert_eq!(results(&response).len(), 1, "{response}");
    assert_eq!(session_of(&results(&response)[0]), "s-title", "{response}");
}

#[test]
fn oldest_page_keeps_an_older_title_only_session() {
    let env = support::TestEnv::new();
    let root = timed_opencode(
        &env,
        "oc-oldest",
        &[
            ("s-title", LONG_NAME, 1_000),
            ("s-body", "body only", 2_000),
        ],
    );
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-oldest.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
            "order": "oldest", "limit": 1
        }),
    );
    assert_eq!(results(&response).len(), 1, "{response}");
    assert_eq!(session_of(&results(&response)[0]), "s-title", "{response}");
}

// ---------------------------------------------------------------------------
// B4: a stale schema is never "healthy"; a half migration is recoverable
// ---------------------------------------------------------------------------

fn source_config(config: &Path, id: &str) -> agent_memory::recall::config::SourceConfig {
    load_config(config)
        .unwrap()
        .sources
        .into_iter()
        .find(|source| source.source_id == id)
        .expect("source")
}

#[test]
fn a_v3_index_is_not_healthy_and_rebuilds_explicitly() {
    let env = support::TestEnv::new();
    let root = opencode_fixture(&env);
    let cache = env.root("cache");
    let config = env.write_json(
        "schema-stale.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();
    let path = index_path(&cache, "oc");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE meta SET value = '3' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    }
    let source = source_config(&config, "oc");
    let (status, code, value) = freshness::health_report(&parsed, &source, &path);
    assert_eq!(status, "schema_stale", "{value}");
    assert_eq!(code, 8, "{value}");

    let response = exact(&config, LONG_NAME, "oc", 10);
    let detail = &response["source_status"][0]["detail"]["exact"];
    assert_eq!(detail["cause"], json!("index_schema_version"), "{response}");

    let reports = index_all(&parsed, None, false).unwrap();
    assert_eq!(reports[0].reason.as_deref(), Some("index_schema_changed"));
    assert_eq!(
        hits_for(&exact(&config, LONG_NAME, "oc", 10), "s-long").len(),
        1
    );
}

// ---------------------------------------------------------------------------
// Batch 3: no fixed 50-session ceiling; time endpoints and offset are global
// ---------------------------------------------------------------------------

#[test]
fn title_channel_has_no_fixed_fifty_session_ceiling() {
    let env = support::TestEnv::new();
    let root = env.root("oc-no-cap");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    for index in 0..60i64 {
        let session = format!("s-{index:02}");
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?3)",
            rusqlite::params![session, LONG_NAME, index * 10 + 10],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-{index:02}"),
                session,
                index * 10 + 10,
                json!({"text": BODY}).to_string()
            ],
        )
        .unwrap();
    }
    // s-59 is both the newest and the oldest session: it spans the whole range.
    for ts in [0i64, 10_000] {
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, 's-59', ?2, 'user', ?3, ?4)",
            rusqlite::params![format!("span-{ts}"), ts, ts, json!({"text": BODY}).to_string()],
        )
        .unwrap();
    }
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-no-cap.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    for order in ["newest", "oldest"] {
        let response = search(
            &config,
            json!({
                "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
                "order": order, "limit": 1
            }),
        );
        assert_eq!(results(&response).len(), 1, "{order}: {response}");
        assert_eq!(
            session_of(&results(&response)[0]),
            "s-59",
            "{order} must pick the global endpoint, not the first 50: {response}"
        );
    }

    let second_page = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
            "order": "newest", "limit": 10, "offset": 50
        }),
    );
    assert_eq!(
        results(&second_page).len(),
        10,
        "offset=50 must reach sessions 51..60: {second_page}"
    );
    let sessions: std::collections::BTreeSet<&str> =
        results(&second_page).iter().map(|hit| session_of(hit)).collect();
    assert_eq!(sessions.len(), 10, "the page must not repeat a session: {second_page}");
}

#[test]
fn relevance_keeps_title_only_sessions_behind_fifty_body_hits() {
    let env = support::TestEnv::new();
    let root = env.root("oc-relevance-tail");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    for index in 0..50i64 {
        let session = format!("s-body-{index:02}");
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, '普通标题', 'C:/work', ?2, ?2)",
            rusqlite::params![session, 1_000 + index],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-body-{index:02}"),
                session,
                1_000 + index,
                json!({"text": format!("{BODY} {LONG_NAME} 正文命中")}).to_string()
            ],
        )
        .unwrap();
    }
    for index in 0..10i64 {
        let session = format!("s-title-{index:02}");
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?3)",
            rusqlite::params![session, LONG_NAME, 2_000 + index],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-title-{index:02}"),
                session,
                2_000 + index,
                json!({"text": BODY}).to_string()
            ],
        )
        .unwrap();
    }
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-relevance-tail.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
            "order": "relevance", "limit": 100
        }),
    );
    assert_eq!(
        results(&response).len(),
        60,
        "50 body + 10 title-only sessions must fit the page: {response}"
    );
    for index in 0..10i64 {
        let session = format!("s-title-{index:02}");
        assert_eq!(
            hits_for(&response, &session).len(),
            1,
            "title-only {session} must not be cut by the body prefix: {response}"
        );
    }
}

// ---------------------------------------------------------------------------
// Round 8: scan metadata must match the source record and the index projector
// ---------------------------------------------------------------------------

fn v1_role_source(env: &support::TestEnv) -> PathBuf {
    let root = env.root("oc-v1-role");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V1_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session(id, parent_id, title, time_created, time_updated) \
         VALUES ('s-v1', NULL, '标题', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message(id, session_id, time_created, time_updated, data) \
         VALUES ('m-v1', 's-v1', 1000, 1000, ?1)",
        rusqlite::params![json!({"role": "assistant"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part(id, message_id, session_id, time_created, time_updated, data) \
         VALUES ('p-v1', 'm-v1', 's-v1', 1000, 1000, ?1)",
        rusqlite::params![json!({"type": "text", "text": "auditneedle v1 body"}).to_string()],
    )
    .unwrap();
    drop(conn);
    root
}

fn legacy_role_source(env: &support::TestEnv) -> PathBuf {
    let root = env.root("oc-legacy-role");
    env.write_json(
        "oc-legacy-role/storage/session/project/s-legacy.json",
        &json!({"id": "s-legacy", "title": "标题", "time": {"created": 1000, "updated": 1000}}),
    );
    env.write_json(
        "oc-legacy-role/storage/message/s-legacy/m-legacy.json",
        &json!({"id": "m-legacy", "sessionID": "s-legacy", "role": "assistant",
                "time": {"created": 1000, "updated": 1000}}),
    );
    env.write_json(
        "oc-legacy-role/storage/part/m-legacy/p-legacy.json",
        &json!({"id": "p-legacy", "messageID": "m-legacy", "sessionID": "s-legacy",
                "type": "text", "text": "auditneedle legacy body",
                "time": {"created": 1000}}),
    );
    root
}

#[test]
fn scan_metadata_reads_real_message_role() {
    let env = support::TestEnv::new();
    let v1 = v1_role_source(&env);
    let legacy = legacy_role_source(&env);
    for (label, root) in [("v1", v1), ("legacy", legacy)] {
        let cache = env.root("cache");
        let config = env.write_json(
            &format!("{label}-role.json"),
            &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
        );
        let parsed = load_config(&config).unwrap();
        index_all(&parsed, None, false).unwrap();
        let user_index = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "roles": ["user"], "limit": 10}),
        );
        assert!(results(&user_index).is_empty(), "{label} index user: {user_index}");
        let assistant_index = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "roles": ["assistant"], "limit": 10}),
        );
        assert_eq!(results(&assistant_index).len(), 1, "{label} index assistant");

        std::fs::remove_file(index_path(&cache, "oc")).unwrap();
        let user = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "roles": ["user"], "limit": 10}),
        );
        assert!(results(&user).is_empty(), "{label} fallback user: {user}");
        let assistant = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "roles": ["assistant"], "limit": 10}),
        );
        assert_eq!(
            results(&assistant).len(),
            1,
            "{label} fallback assistant: {assistant}"
        );
    }
}

#[test]
fn scan_unknown_role_is_disclosed_not_defaulted() {
    let env = support::TestEnv::new();
    let root = env.root("oc-v1-norole");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V1_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session(id, parent_id, title, time_created, time_updated) \
         VALUES ('s-norole', NULL, '标题', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message(id, session_id, time_created, time_updated, data) \
         VALUES ('m-norole', 's-norole', 1000, 1000, '{}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part(id, message_id, session_id, time_created, time_updated, data) \
         VALUES ('p-norole', 'm-norole', 's-norole', 1000, 1000, ?1)",
        rusqlite::params![json!({"type": "text", "text": "auditneedle no role"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-norole.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    let response = search(
        &config,
        json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
               "roles": ["user"], "limit": 10}),
    );
    assert!(results(&response).is_empty(), "{response}");
    assert_eq!(
        response["source_status"][0]["detail"]["reason"],
        json!("long_terms_unfiltered"),
        "an unknown role must be disclosed, not treated as a known mismatch: {response}"
    );
}

#[test]
fn scan_v2_empty_message_type_matches_index_system_role() {
    let env = support::TestEnv::new();
    let root = env.root("oc-v2-emptytpe");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-emptytype', '标题', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-emptytype', 's-emptytype', 1, '', 1000, ?1)",
        rusqlite::params![json!({"text": "auditneedle empty type"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-emptytype.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    let check = |suffix: &str| {
        let response = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "roles": ["system"], "limit": 10}),
        );
        assert_eq!(results(&response).len(), 1, "{suffix}: {response}");
    };
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    check("index");
    std::fs::remove_file(index_path(&cache, "oc")).unwrap();
    check("fallback");
}

#[test]
fn fallback_text_only_scope_ignores_side_table_tools() {
    let env = support::TestEnv::new();
    let root = env.root("oc-v2-parts");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_part (
            message_id TEXT, session_id TEXT, ordinal INTEGER, type TEXT, data TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-parts', '工具', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-parts', 's-parts', 1, 'assistant', 1000, '{\"content\":[]}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part(message_id, session_id, ordinal, type, data) \
         VALUES ('m-parts', 's-parts', 1, 'tool', ?1)",
        rusqlite::params![json!({
            "type": "tool", "tool": "bash",
            "state": {"input": {"q": "inputtoken"}, "output": "outputtoken"}
        })
        .to_string()],
    )
    .unwrap();
    // Mixed session: inline text is inside the fallback scope, while the
    // side-table tool above is not.
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-inline', 's-parts', 2, 'assistant', 2000, ?1)",
        rusqlite::params![json!({"content": [
            {"type": "text", "text": "mixedinline body"}
        ]})
        .to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-parts.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    let check = |suffix: &str, indexed: bool| {
        for (query, kind) in [("inputtoken", "tool_input"), ("outputtoken", "tool_output")] {
            let response = search(
                &config,
                json!({"query": query, "mode": "exact", "sources": ["oc"],
                       "kinds": [kind], "limit": 10}),
            );
            if indexed {
                assert_eq!(
                    results(&response).len(),
                    1,
                    "{suffix} {kind} {query}: {response}"
                );
            } else {
                assert!(
                    results(&response).is_empty(),
                    "{suffix} tool is outside text_only: {response}"
                );
                assert_eq!(
                    response["source_status"][0]["detail"]["exact"]["fallback_scope"],
                    json!("text_only"),
                    "{response}"
                );
            }
        }
        let inline = search(
            &config,
            json!({"query": "mixedinline", "mode": "exact", "sources": ["oc"],
                   "kinds": ["text"], "limit": 10}),
        );
        assert_eq!(results(&inline).len(), 1, "{suffix} inline text: {inline}");
        assert!(
            hits_for(&inline, "s-parts").len() == 1,
            "{suffix} inline session: {inline}"
        );
    };
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    check("index", true);
    std::fs::remove_file(index_path(&cache, "oc")).unwrap();
    check("fallback", false);
}

#[test]
fn fallback_read_context_skips_tool_lines() {
    let env = support::TestEnv::new();
    let root = env.root("oc-context-text");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-context', '标题', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-context', 's-context', 1, 'assistant', 1000, ?1)",
        rusqlite::params![json!({"content": [
            {"type": "text", "text": "firstneedle body"},
            {"type": "tool", "tool": "bash", "state": {"input": {}, "output": "tool output"}},
            {"type": "text", "text": "second body"}
        ]})
        .to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-context.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    std::fs::remove_file(index_path(&cache, "oc")).unwrap();
    let response = exact(&config, "firstneedle", "oc", 10);
    assert_eq!(
        response["source_status"][0]["detail"]["exact"]["fallback_scope"],
        json!("text_only"),
        "{response}"
    );
    assert_eq!(results(&response).len(), 1, "{response}");
    let hit = &results(&response)[0];
    let parsed = load_config(&config).unwrap();
    let read = memory_read(
        &parsed,
        &ReadRequest::parse(&json!({"ref": hit["ref"], "context_after": 1})).unwrap(),
    );
    assert!(read.ok, "{read:?}");
    let texts: Vec<&str> = read
        .segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[1].contains("second body"), "{texts:?}");
    assert!(!texts[1].contains("tool output"), "{texts:?}");
}

#[test]
fn scan_metadata_marks_tool_channels_and_titleless_session_kind() {
    let env = support::TestEnv::new();
    let root = env.root("oc-v2-meta");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-tool', '工具', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-tool', 's-tool', 1, 'assistant', 1000, ?1)",
        rusqlite::params![json!({"content": [{
            "type": "tool", "tool": "bash",
            "state": {"input": {"x": "plain input"}, "output": "auditneedle tool output"}
        }]})
        .to_string()],
    )
    .unwrap();
    // Top-level session with title NULL: still interactive.
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-notitle', NULL, 'C:/work', 2000, 2000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-notitle', 's-notitle', 1, 'user', 2000, ?1)",
        rusqlite::params![json!({"text": "auditneedle titleless body"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-v2-meta.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();

    let check = |suffix: &str, indexed: bool| {
        let text = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "kinds": ["text"], "limit": 10}),
        );
        assert_eq!(results(&text).len(), 1, "{suffix} text: {text}");
        assert!(
            hits_for(&text, "s-notitle").len() == 1,
            "{suffix} titleless text: {text}"
        );
        if indexed {
            let tool = search(
                &config,
                json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                       "kinds": ["tool_output"], "limit": 10}),
            );
            assert_eq!(results(&tool).len(), 1, "{suffix} tool_output: {tool}");
            assert!(
                hits_for(&tool, "s-tool").len() == 1,
                "{suffix} tool session: {tool}"
            );
            let input = search(
                &config,
                json!({"query": "plain", "mode": "exact", "sources": ["oc"],
                       "kinds": ["tool_input"], "limit": 10}),
            );
            assert_eq!(results(&input).len(), 1, "{suffix} tool_input: {input}");
            let tool_role = search(
                &config,
                json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                       "roles": ["tool"], "limit": 10}),
            );
            assert_eq!(results(&tool_role).len(), 1, "{suffix} tool role: {tool_role}");
        } else {
            for (query, kind) in [("auditneedle", "tool_output"), ("plain", "tool_input")] {
                let tool = search(
                    &config,
                    json!({"query": query, "mode": "exact", "sources": ["oc"],
                           "kinds": [kind], "limit": 10}),
                );
                assert!(
                    results(&tool).is_empty(),
                    "{suffix} tool is outside text_only: {tool}"
                );
            }
            assert_eq!(
                text["source_status"][0]["detail"]["exact"]["fallback_scope"],
                json!("text_only"),
                "{text}"
            );
        }
        let interactive = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "session_kinds": ["interactive"], "limit": 10}),
        );
        assert_eq!(
            results(&interactive).len(),
            if indexed { 2 } else { 1 },
            "{suffix} interactive: {interactive}"
        );
        let worker = search(
            &config,
            json!({"query": "auditneedle", "mode": "exact", "sources": ["oc"],
                   "session_kinds": ["worker"], "limit": 10}),
        );
        assert!(results(&worker).is_empty(), "{suffix} worker: {worker}");
    };
    check("index", true);
    std::fs::remove_file(index_path(&cache, "oc")).unwrap();
    check("fallback", false);
}


#[test]
fn fallback_budget_ignores_large_reasoning() {
    let env = support::TestEnv::new();
    let root = env.root("oc-reasoning-budget");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-budget', '标题', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    let reasoning = "r".repeat(34 * 1024 * 1024);
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-budget', 's-budget', 1, 'assistant', 1000, ?1)",
        rusqlite::params![json!({"content": [
            {"type": "reasoning", "text": reasoning},
            {"type": "text", "text": "smallneedle body"}
        ]})
        .to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-reasoning-budget.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    std::fs::remove_file(index_path(&cache, "oc")).ok();
    let response = exact(&config, "smallneedle", "oc", 10);
    assert_eq!(results(&response).len(), 1, "{response}");
    assert!(
        response["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.is_empty()),
        "reasoning must not truncate the text-only fallback: {response}"
    );
    assert_eq!(
        response["source_status"][0]["detail"]["exact"]["fallback_scope"],
        json!("text_only"),
        "{response}"
    );
    assert!(
        response["source_status"][0]["detail"]["exact"]
            .get("budget")
            .is_none(),
        "reasoning must not consume the fallback budget: {response}"
    );
}

fn fallback_filter_config(env: &support::TestEnv) -> (PathBuf, PathBuf) {
    let root = env.root("oc-fallback-verify");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-verify', 'auditneedle ab 普通标题', 'C:/work', 1, 1)",
        [],
    )
    .unwrap();
    for index in 0..64i64 {
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, 's-verify', ?2, 'assistant', ?3, ?4)",
            rusqlite::params![
                format!("va-{index:02}"),
                index,
                1_000 + index,
                json!({"text": format!("auditneedle ab assistant {index}")}).to_string()
            ],
        )
        .unwrap();
    }
    // The 65th (oldest) record is the only user turn.
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('vu-tail', 's-verify', 100, 'user', 500, ?1)",
        rusqlite::params![json!({"text": "auditneedle ab user"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-fallback-verify.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    (config, index_path(&cache, "oc"))
}

fn fallback_filter_count(mode: &str, word: &str, config: &Path, extra: Value) -> usize {
    let mut request = json!({
        "query": word, "mode": mode, "sources": ["oc"], "limit": 100
    });
    for (key, value) in extra.as_object().unwrap() {
        request[key] = value.clone();
    }
    results(&search(config, request)).len()
}

#[test]
fn fallback_filters_keep_compliant_source_records() {
    for state in ["intact", "missing", "corrupt"] {
        let env = support::TestEnv::new();
        let (config, path) = fallback_filter_config(&env);
        match state {
            "missing" => {
                std::fs::remove_file(&path).unwrap();
            }
            "corrupt" => {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.execute("DROP TABLE session_titles", []).unwrap();
                conn.execute("DROP TABLE sessions", []).unwrap();
            }
            _ => {}
        }
        for mode in ["exact", "auto", "hybrid"] {
            for word in ["auditneedle", "ab"] {
                let user = fallback_filter_count(mode, word, &config, json!({"roles": ["user"]}));
                assert_eq!(user, 1, "{state}/{mode}/{word} user compliant");
                if mode == "exact" {
                    let probe = search(
                        &config,
                        json!({"query": word, "mode": "exact", "sources": ["oc"],
                               "roles": ["user"], "limit": 100}),
                    );
                    let path = probe["source_status"][0]["detail"]["exact"]["mode"]
                        .as_str()
                        .unwrap_or_default();
                    if state == "intact" && word == "auditneedle" {
                        assert_eq!(path, "index", "{state}/{word} actual path: {probe}");
                    } else {
                        assert_eq!(
                            path, "scan_fallback",
                            "{state}/{word} actual path: {probe}"
                        );
                    }
                }
                let assistant =
                    fallback_filter_count(mode, word, &config, json!({"roles": ["assistant"]}));
                if mode == "exact" {
                    assert_eq!(assistant, 64, "{state}/{mode}/{word} assistant compliant");
                } else {
                    assert!(assistant >= 1, "{state}/{mode}/{word} assistant compliant");
                }
                assert_eq!(
                    fallback_filter_count(mode, word, &config, json!({"kinds": ["tool_output"]})),
                    0,
                    "{state}/{mode}/{word} violating kind"
                );
                let text_kinds =
                    fallback_filter_count(mode, word, &config, json!({"kinds": ["text"]}));
                if mode == "exact" {
                    assert_eq!(text_kinds, 65, "{state}/{mode}/{word} compliant kind");
                } else {
                    assert!(text_kinds >= 1, "{state}/{mode}/{word} compliant kind");
                }
                assert_eq!(
                    fallback_filter_count(
                        mode,
                        word,
                        &config,
                        json!({"session_kinds": ["worker"]})
                    ),
                    0,
                    "{state}/{mode}/{word} violating session kind"
                );
                let interactive = fallback_filter_count(
                    mode,
                    word,
                    &config,
                    json!({"session_kinds": ["interactive"]}),
                );
                if mode == "exact" {
                    assert_eq!(interactive, 65, "{state}/{mode}/{word} compliant session kind");
                } else {
                    assert!(interactive >= 1, "{state}/{mode}/{word} compliant session kind");
                }
                assert_eq!(
                    fallback_filter_count(
                        mode,
                        word,
                        &config,
                        json!({"since": "2099-01-01T00:00:00Z"})
                    ),
                    0,
                    "{state}/{mode}/{word} future since"
                );
                let past = fallback_filter_count(
                    mode,
                    word,
                    &config,
                    json!({"since": "1960-01-01T00:00:00Z"}),
                );
                if mode == "exact" {
                    assert_eq!(past, 65, "{state}/{mode}/{word} past since");
                } else {
                    assert!(past >= 1, "{state}/{mode}/{word} past since");
                }
            }
        }
    }
}


fn long_term_fixture(env: &support::TestEnv) -> (PathBuf, PathBuf, PathBuf) {
    let root = env.root("oc-long-filter");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-long-filter', '普通标题', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-long-filter', 's-long-filter', 1, 'user', 1000, ?1)",
        rusqlite::params![json!({"text": "auditneedle 在正文里"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-long-filter.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    let path = index_path(&cache, "oc");
    (config, cache, path)
}

#[test]
fn long_term_fallback_honours_filters_when_the_index_is_missing() {
    let env = support::TestEnv::new();
    let (config, _cache, path) = long_term_fixture(&env);
    std::fs::remove_file(&path).unwrap();

    let future = search(
        &config,
        json!({
            "query": "auditneedle", "mode": "exact", "sources": ["oc"],
            "since": "2099-01-01T00:00:00Z", "limit": 10
        }),
    );
    assert!(results(&future).is_empty(), "{future}");
    assert!(
        future["source_status"][0]["detail"]["exact"]["filtered_out"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{future}"
    );

    let past = search(
        &config,
        json!({
            "query": "auditneedle", "mode": "exact", "sources": ["oc"],
            "since": "1960-01-01T00:00:00Z", "limit": 10
        }),
    );
    assert_eq!(results(&past).len(), 1, "a compliant hit must still return: {past}");
    assert_eq!(past["source_status"][0]["status"], "degraded", "{past}");

    for (key, value) in [
        ("roles", json!(["assistant"])),
        ("kinds", json!(["tool_output"])),
        ("session_kinds", json!(["worker"])),
    ] {
        let response = search(
            &config,
            json!({
                "query": "auditneedle", "mode": "exact", "sources": ["oc"],
                "since": "1960-01-01T00:00:00Z", key: value, "limit": 10
            }),
        );
        assert!(
            results(&response).is_empty(),
            "{key} must not leak the user/text/interactive hit: {response}"
        );
        assert_ne!(
            response["source_status"][0]["detail"]["reason"],
            json!("long_terms_unfiltered"),
            "{key}: source metadata can prove this filter: {response}"
        );
        assert_eq!(response["source_status"][0]["status"], "degraded", "{key}");
    }
}

#[test]
fn long_term_fallback_honours_filters_when_the_label_index_is_corrupt() {
    let env = support::TestEnv::new();
    let (config, _cache, path) = long_term_fixture(&env);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DROP TABLE session_titles", []).unwrap();
    }

    let future = search(
        &config,
        json!({
            "query": "auditneedle", "mode": "exact", "sources": ["oc"],
            "since": "2099-01-01T00:00:00Z", "limit": 10
        }),
    );
    assert!(results(&future).is_empty(), "{future}");

    for (key, value) in [
        ("roles", json!(["assistant"])),
        ("kinds", json!(["tool_output"])),
        ("session_kinds", json!(["worker"])),
    ] {
        let response = search(
            &config,
            json!({
                "query": "auditneedle", "mode": "exact", "sources": ["oc"],
                key: value, "limit": 10
            }),
        );
        assert!(
            results(&response).is_empty(),
            "{key} must not leak under a corrupt label index: {response}"
        );
        assert_ne!(
            response["source_status"][0]["detail"]["reason"],
            json!("long_terms_unfiltered"),
            "{key}: source metadata can prove this filter: {response}"
        );
    }
}

#[test]
fn long_term_filter_does_not_downgrade_a_partial_scan() {
    let env = support::TestEnv::new();
    let root = env.root("dev-long-partial");
    std::fs::write(root.join("2026-01-01_ok.md"), "auditneedle 正文\n").unwrap();
    std::fs::write(root.join("2026-13-99_bad.md"), "ignored\n").unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "dev-long-partial.json",
        &config_value(vec![source("dev", "device", &root)], vec!["dev"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    std::fs::remove_file(index_path(&cache, "dev")).unwrap();

    let response = search(
        &config,
        json!({
            "query": "auditneedle", "mode": "exact", "sources": ["dev"],
            "roles": ["doc"], "limit": 10
        }),
    );
    assert!(results(&response).is_empty(), "{response}");
    assert_eq!(
        response["source_status"][0]["status"], "partial",
        "a long-term role refusal must not erase `partial`: {response}"
    );
    assert!(
        response["pagination"]["sources_incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source == "dev"),
        "{response}"
    );
}


fn one_session_source(
    env: &support::TestEnv,
    name: &str,
    session: &str,
    ts: i64,
    title: &str,
    body: &str,
) -> PathBuf {
    let root = env.root(name);
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES (?1, ?2, 'C:/work', ?3, ?3)",
        rusqlite::params![session, title, ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES (?1, ?2, 1, 'user', ?3, ?4)",
        rusqlite::params![
            format!("m-{session}"),
            session,
            ts,
            json!({"text": body}).to_string()
        ],
    )
    .unwrap();
    drop(conn);
    root
}

fn python_exe_for_kb() -> String {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(';') {
            for name in ["python.exe", "python3.exe"] {
                let candidate = Path::new(dir).join(name);
                if candidate.is_file() {
                    return candidate.to_string_lossy().to_string();
                }
            }
        }
    }
    "python".to_string()
}

fn empty_kb_root(env: &support::TestEnv) -> PathBuf {
    let root = env.root("empty-kb");
    let scripts = root.join(".meta").join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    let stub = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/recall/kb_stub/ask.py");
    std::fs::copy(stub, scripts.join("ask.py")).unwrap();
    root
}

fn empty_kb_config(
    env: &support::TestEnv,
    sources: Vec<Value>,
    order: Vec<&str>,
    cache: &Path,
) -> PathBuf {
    let mut value = config_value(sources, order, cache);
    value["interpreter"]["kb"] = json!({
        "command": python_exe_for_kb(),
        "args": ["-B"],
        "env": {"KB_STUB": "ok-empty"}
    });
    env.write_json("empty-kb-config.json", &value)
}

#[test]
fn healthy_empty_sources_do_not_defeat_auto_time_order() {
    for order in [&["a", "b", "empty"][..], &["b", "a", "empty"][..], &["empty", "a", "b"][..]] {
        let env = support::TestEnv::new();
        let a = one_session_source(&env, "oc-a", "a-01", 1_000, LONG_NAME, BODY);
        let b = one_session_source(&env, "oc-b", "b-01", 2_000, LONG_NAME, BODY);
        let empty = empty_kb_root(&env);
        let cache = env.root("cache");
        let config = empty_kb_config(
            &env,
            vec![
                source("a", "opencode", &a),
                source("b", "opencode", &b),
                source("empty", "kb", &empty),
            ],
            order.to_vec(),
            &cache,
        );
        index_all(&load_config(&config).unwrap(), None, false).unwrap();
        for mode in ["auto", "exact"] {
            for (sort, expected) in [("newest", "b-01"), ("oldest", "a-01")] {
                let response = search(
                    &config,
                    json!({
                        "query": LONG_NAME, "mode": mode,
                        "sources": ["a", "b", "empty"], "order": sort, "limit": 1
                    }),
                );
                assert_eq!(
                    page_sessions(&response).as_slice(),
                    [expected.to_string()],
                    "{mode}/{sort}/order={order:?}: {response}"
                );
            }
        }
    }
}

#[test]
fn empty_and_unknown_sources_keep_global_order_and_status() {
    let env = support::TestEnv::new();
    let a = one_session_source(&env, "oc-a", "a-01", 1_000, LONG_NAME, BODY);
    let b = one_session_source(&env, "oc-b", "b-01", 2_000, LONG_NAME, BODY);
    let empty = empty_kb_root(&env);
    let cache = env.root("cache");
    let config = empty_kb_config(
        &env,
        vec![
            source("a", "opencode", &a),
            source("b", "opencode", &b),
            source("empty", "kb", &empty),
        ],
        vec!["a", "b", "empty"],
        &cache,
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    let response = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "auto",
            "sources": ["a", "b", "empty", "ghost"], "order": "newest", "limit": 1
        }),
    );
    assert_eq!(
        page_sessions(&response).as_slice(),
        ["b-01".to_string()],
        "{response}"
    );
    assert!(
        response["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|error| error["source_id"] == json!("ghost")),
        "the unknown source must still be reported: {response}"
    );
}

#[test]
fn title_role_filter_reaches_a_representative_past_sixty_four() {
    let env = support::TestEnv::new();
    let root = env.root("oc-role-tail");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-role-tail', ?1, 'C:/work', 1, 1)",
        rusqlite::params![format!("{LONG_NAME} 角色")],
    )
    .unwrap();
    // 64 newer assistant units; the only user unit is the 65th.
    for index in 0..64i64 {
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, 's-role-tail', ?2, 'assistant', ?3, ?4)",
            rusqlite::params![
                format!("a-{index:02}"),
                index,
                1_000 + index,
                json!({"text": format!("assistant {index}")}).to_string()
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('u-tail', 's-role-tail', 100, 'user', 500, ?1)",
        rusqlite::params![json!({"text": "the only user turn"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-role-tail.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    for mode in ["exact", "auto", "hybrid"] {
        let user = search(
            &config,
            json!({
                "query": LONG_NAME, "mode": mode, "sources": ["oc"],
                "roles": ["user"], "limit": 10
            }),
        );
        assert_eq!(hits_for(&user, "s-role-tail").len(), 1, "{mode} user: {user}");
        assert_eq!(results(&user)[0]["role"], json!("user"), "{mode}: {user}");
    }
    let assistant = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
            "roles": ["assistant"], "limit": 10
        }),
    );
    assert_eq!(results(&assistant).len(), 1, "{assistant}");
    assert_eq!(results(&assistant)[0]["role"], json!("assistant"), "{assistant}");
}

#[test]
fn title_kind_filter_reaches_a_representative_past_sixty_four() {
    let env = support::TestEnv::new();
    let root = env.root("oc-kind-tail");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-kind-tail', ?1, 'C:/work', 1, 1)",
        rusqlite::params![LONG_NAME],
    )
    .unwrap();
    for index in 0..64i64 {
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, 's-kind-tail', ?2, 'assistant', ?3, ?4)",
            rusqlite::params![
                format!("ka-{index:02}"),
                index,
                1_000 + index,
                json!({"content": [{
                    "type": "tool", "tool": "bash",
                    "state": {"input": {}, "output": format!("tool {index}")}
                }]})
                .to_string()
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('kt-tail', 's-kind-tail', 100, 'user', 500, ?1)",
        rusqlite::params![json!({"text": "the only text turn"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-kind-tail.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "exact", "sources": ["oc"],
            "kinds": ["text"], "limit": 10
        }),
    );
    assert_eq!(results(&response).len(), 1, "{response}");
    assert_eq!(results(&response)[0]["kind"], json!("text"), "{response}");
}

#[test]
fn two_character_title_role_filter_reaches_a_representative_past_sixty_four() {
    let env = support::TestEnv::new();
    let root = env.root("oc-short-role-tail");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-short-tail', ?1, 'C:/work', 1, 1)",
        rusqlite::params![SHORT_NAME],
    )
    .unwrap();
    for index in 0..64i64 {
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, 's-short-tail', ?2, 'assistant', ?3, ?4)",
            rusqlite::params![
                format!("sa-{index:02}"),
                index,
                1_000 + index,
                json!({"text": format!("assistant {index}")}).to_string()
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('su-tail', 's-short-tail', 100, 'user', 500, ?1)",
        rusqlite::params![json!({"text": "the only user turn"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-short-role-tail.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let user = search(
        &config,
        json!({
            "query": SHORT_NAME, "mode": "exact", "sources": ["oc"],
            "roles": ["user"], "limit": 10
        }),
    );
    assert_eq!(hits_for(&user, "s-short-tail").len(), 1, "{user}");
    assert_eq!(results(&user)[0]["role"], json!("user"), "{user}");
}


fn many_title_sessions(
    env: &support::TestEnv,
    name: &str,
    prefix: &str,
    base_ts: i64,
) -> PathBuf {
    let root = env.root(name);
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    for index in 0..60i64 {
        let session = format!("{prefix}-{index:02}");
        let ts = base_ts + index;
        conn.execute(
            "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
             VALUES (?1, ?2, 'C:/work', ?3, ?3)",
            rusqlite::params![session, LONG_NAME, ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
             VALUES (?1, ?2, 1, 'user', ?3, ?4)",
            rusqlite::params![
                format!("m-{prefix}-{index:02}"),
                session,
                ts,
                json!({"text": BODY}).to_string()
            ],
        )
        .unwrap();
    }
    drop(conn);
    root
}

fn two_title_sources(env: &support::TestEnv, order: &[&str]) -> PathBuf {
    let a = many_title_sessions(env, "oc-a", "a", 0);
    let b = many_title_sessions(env, "oc-b", "b", 1_000);
    let cache = env.root("cache");
    env.write_json(
        "two-title-sources.json",
        &config_value(
            vec![source("a", "opencode", &a), source("b", "opencode", &b)],
            order.to_vec(),
            &cache,
        ),
    )
}

fn page_sessions(response: &Value) -> Vec<String> {
    results(response)
        .iter()
        .map(|hit| session_of(hit).to_string())
        .collect()
}

#[test]
fn hybrid_cross_source_pagination_uses_the_offset_once() {
    let env = support::TestEnv::new();
    let config = two_title_sources(&env, &["a", "b"]);
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let first = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "hybrid", "sources": ["a", "b"], "limit": 50
        }),
    );
    assert_eq!(page_sessions(&first).len(), 50, "{first}");
    assert_eq!(first["next_offset"], json!(50), "{first}");

    let second = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "hybrid", "sources": ["a", "b"],
            "limit": 10, "offset": first["next_offset"].as_u64().unwrap()
        }),
    );
    assert_eq!(page_sessions(&second).len(), 10, "second page: {second}");

    let one_shot = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "hybrid", "sources": ["a", "b"], "limit": 60
        }),
    );
    let mut paged = page_sessions(&first);
    paged.extend(page_sessions(&second));
    assert_eq!(
        paged,
        page_sessions(&one_shot),
        "two pages must equal one 60-row request"
    );
}

#[test]
fn hybrid_single_source_pagination_uses_the_offset_once() {
    let env = support::TestEnv::new();
    let config = two_title_sources(&env, &["a", "b"]);
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let first = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "hybrid", "sources": ["a"], "limit": 50
        }),
    );
    assert_eq!(page_sessions(&first).len(), 50, "{first}");
    let second = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "hybrid", "sources": ["a"],
            "limit": 10, "offset": 50
        }),
    );
    assert_eq!(page_sessions(&second).len(), 10, "{second}");
    let one_shot = search(
        &config,
        json!({
            "query": LONG_NAME, "mode": "hybrid", "sources": ["a"], "limit": 60
        }),
    );
    let mut paged = page_sessions(&first);
    paged.extend(page_sessions(&second));
    assert_eq!(paged, page_sessions(&one_shot), "{one_shot}");
}

#[test]
fn auto_time_order_uses_each_source_effective_mode() {
    for order in [&["a", "b"][..], &["b", "a"][..]] {
        let env = support::TestEnv::new();
        let config = two_title_sources(&env, order);
        index_all(&load_config(&config).unwrap(), None, false).unwrap();
        for mode in ["auto", "exact"] {
            for (sort, expected) in [("newest", "b-59"), ("oldest", "a-00")] {
                let response = search(
                    &config,
                    json!({
                        "query": LONG_NAME, "mode": mode, "sources": ["a", "b"],
                        "order": sort, "limit": 1
                    }),
                );
                assert_eq!(
                    page_sessions(&response).as_slice(),
                    [expected.to_string()],
                    "{mode}/{sort}/order={order:?}: {response}"
                );
            }
        }
    }
}


fn double_hit_fixture(env: &support::TestEnv) -> (PathBuf, PathBuf) {
    let root = env.root("oc-double");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-double', ?1, 'C:/work', 1000, 1000)",
        rusqlite::params![format!("{SHORT_NAME} 标题")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-double', 's-double', 1, 'user', 1000, ?1)",
        rusqlite::params![json!({"text": format!("{SHORT_NAME} 在正文里")}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-double.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();
    (config, cache)
}

#[test]
fn short_role_filter_keeps_a_qualified_title_representative() {
    let env = support::TestEnv::new();
    let (config, _cache) = double_hit_fixture(&env);

    let response = search(
        &config,
        json!({
            "query": SHORT_NAME, "mode": "exact", "sources": ["oc"],
            "roles": ["user"], "limit": 10
        }),
    );
    assert_eq!(
        results(&response).len(),
        1,
        "the title representative is a legal user hit: {response}"
    );
    assert_eq!(session_of(&results(&response)[0]), "s-double", "{response}");
    assert_ne!(
        response["source_status"][0]["detail"]["reason"],
        json!("short_terms_unfiltered"),
        "the source record proves this user role: {response}"
    );

    let assistant = search(
        &config,
        json!({
            "query": SHORT_NAME, "mode": "exact", "sources": ["oc"],
            "roles": ["assistant"], "limit": 10
        }),
    );
    assert!(results(&assistant).is_empty(), "{assistant}");
}

#[test]
fn short_filters_apply_when_the_index_is_missing_or_corrupt() {
    let env = support::TestEnv::new();
    let (config, cache) = double_hit_fixture(&env);
    let path = index_path(&cache, "oc");

    std::fs::remove_file(&path).unwrap();
    let missing = search(
        &config,
        json!({
            "query": SHORT_NAME, "mode": "exact", "sources": ["oc"],
            "roles": ["assistant"], "limit": 10,
            "since": "2099-01-01T00:00:00Z"
        }),
    );
    assert!(results(&missing).is_empty(), "missing index must not leak: {missing}");
    assert_ne!(
        missing["source_status"][0]["detail"]["reason"],
        json!("short_terms_unfiltered"),
        "the source record can prove this role: {missing}"
    );

    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DROP TABLE session_titles", []).unwrap();
        conn.execute("DROP TABLE sessions", []).unwrap();
    }
    let corrupt = search(
        &config,
        json!({
            "query": SHORT_NAME, "mode": "exact", "sources": ["oc"],
            "roles": ["assistant"], "limit": 10,
            "since": "2099-01-01T00:00:00Z"
        }),
    );
    assert!(results(&corrupt).is_empty(), "corrupt label index must not leak: {corrupt}");
    assert_eq!(
        corrupt["source_status"][0]["detail"]["exact"]["cause"]
            .as_str()
            .unwrap_or_default()
            .starts_with("title_query_failed"),
        true,
        "{corrupt}"
    );
    assert_ne!(
        corrupt["source_status"][0]["detail"]["reason"],
        json!("short_terms_unfiltered"),
        "the source record can prove this role: {corrupt}"
    );
}

#[test]
fn short_filter_does_not_downgrade_a_partial_scan() {
    let env = support::TestEnv::new();
    let root = env.root("dev-partial");
    std::fs::write(root.join("2026-01-01_ok.md"), "ab 正文\n").unwrap();
    // An invalid date makes the device scan report `partial` (RECORD_SKIPPED).
    std::fs::write(root.join("2026-13-99_bad.md"), "ignored\n").unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "dev-partial.json",
        &config_value(vec![source("dev", "device", &root)], vec!["dev"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let response = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["dev"],
            "roles": ["doc"], "limit": 10
        }),
    );
    assert!(results(&response).is_empty(), "{response}");
    assert_eq!(
        response["source_status"][0]["status"], "partial",
        "a role refusal must not erase the scan's coverage state: {response}"
    );
    assert!(
        response["pagination"]["sources_incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source == "dev"),
        "sources_incomplete must keep the partial source: {response}"
    );
}


#[test]
fn short_fallback_respects_since_and_explains_the_empty_page() {
    let env = support::TestEnv::new();
    let root = env.root("dev-short");
    std::fs::write(
        root.join("2026-01-01_note.md"),
        "开头 abc 与 ab 都在正文里。\n",
    )
    .unwrap();
    let cache = env.root("cache");
    let config = env.write_json(
        "dev-short.json",
        &config_value(vec![source("dev", "device", &root)], vec!["dev"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    let future = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["dev"], "limit": 10,
            "since": "2099-01-01T00:00:00Z"
        }),
    );
    assert!(results(&future).is_empty(), "future since must exclude the hit: {future}");
    assert_ne!(
        future["source_status"][0]["status"], "ok",
        "a filtered-empty page must not claim ok: {future}"
    );
    let detail = &future["source_status"][0]["detail"];
    assert_eq!(
        detail["exact"]["reason"], "short_terms_fallback",
        "the short-term cause stays visible: {future}"
    );
    assert!(
        detail["exact"]["filtered_out"].as_u64().unwrap_or(0) >= 1,
        "the hit dropped by the filter must be disclosed: {future}"
    );

    let past = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["dev"], "limit": 10,
            "since": "2000-01-01T00:00:00Z"
        }),
    );
    assert_eq!(results(&past).len(), 1, "past since must keep the hit: {past}");
    assert_eq!(past["source_status"][0]["status"], "ok", "{past}");

    // The long-term index path already obeyed the filter; keep it as contrast.
    let long_future = search(
        &config,
        json!({
            "query": "abc", "mode": "exact", "sources": ["dev"], "limit": 10,
            "since": "2099-01-01T00:00:00Z"
        }),
    );
    assert!(results(&long_future).is_empty(), "{long_future}");
}

#[test]
fn short_fallback_refuses_role_filters_it_cannot_prove() {
    let env = support::TestEnv::new();
    let root = env.root("oc-short-role");
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated) \
         VALUES ('s-role', '普通标题', 'C:/work', 1000, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, data) \
         VALUES ('m-role', 's-role', 1, 'user', 1000, ?1)",
        rusqlite::params![json!({"text": "ab 在正文里"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.root("cache");
    let config = env.write_json(
        "oc-short-role.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    // Without the filter the short term is found.
    let plain = exact(&config, "ab", "oc", 10);
    assert_eq!(results(&plain).len(), 1, "{plain}");

    // The scan hit carries source metadata, so a role filter keeps the
    // compliant user turn and rejects an assistant-only request.
    let role = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["oc"], "limit": 10,
            "roles": ["user"]
        }),
    );
    assert_eq!(results(&role).len(), 1, "compliant role must survive: {role}");
    assert_eq!(role["source_status"][0]["status"], "ok", "{role}");
    assert_ne!(
        role["source_status"][0]["detail"]["reason"],
        json!("short_terms_unfiltered"),
        "{role}"
    );
    let assistant = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["oc"], "limit": 10,
            "roles": ["assistant"]
        }),
    );
    assert!(results(&assistant).is_empty(), "{assistant}");

    let kinds = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["oc"], "limit": 10,
            "kinds": ["text"]
        }),
    );
    assert_eq!(results(&kinds).len(), 1, "compliant kind must survive: {kinds}");
    let wrong_kind = search(
        &config,
        json!({
            "query": "ab", "mode": "exact", "sources": ["oc"], "limit": 10,
            "kinds": ["tool_output"]
        }),
    );
    assert!(results(&wrong_kind).is_empty(), "{wrong_kind}");
}

#[test]
fn a_half_migrated_index_is_reported_and_recovers() {
    let env = support::TestEnv::new();
    let root = opencode_fixture(&env);
    let cache = env.root("cache");
    let config = env.write_json(
        "schema-half.json",
        &config_value(vec![source("oc", "opencode", &root)], vec!["oc"], &cache),
    );
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();
    let path = index_path(&cache, "oc");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DELETE FROM meta", []).unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES \
             ('schema_version', '4'), ('migration_state', 'half_migrated')",
            [],
        )
        .unwrap();
    }
    let source = source_config(&config, "oc");
    let (status, code, value) = freshness::health_report(&parsed, &source, &path);
    assert_eq!(status, "schema_half_migrated", "{value}");
    assert_eq!(code, 8, "{value}");

    let response = exact(&config, LONG_NAME, "oc", 10);
    let detail = &response["source_status"][0]["detail"]["exact"];
    assert_eq!(
        detail["cause"],
        json!("index_schema_half_migrated"),
        "{response}"
    );

    let reports = index_all(&parsed, None, false).unwrap();
    assert_eq!(reports[0].reason.as_deref(), Some("index_schema_changed"));
    assert_eq!(
        hits_for(&exact(&config, LONG_NAME, "oc", 10), "s-long").len(),
        1
    );
}

