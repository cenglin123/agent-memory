//! Session labels are searchable: a name that exists only in a title must
//! answer a query, per source, without one repeated label flooding the page.
//!
//! Every fixture is synthetic and lives under a per-test temporary root. The
//! title-only names never appear in any body, so a hit proves the title channel
//! (not a body match) answered it.

use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use serde_json::{json, Value};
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
