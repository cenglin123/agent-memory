//! WorkBuddy live source (`workbuddy-jsonl-v1`): lexical search, index build,
//! ref readback, worker policy and `memory_recent`. Synthetic transcripts only.

use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::recent::{memory_recent, RecentRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

mod support;

const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const WORKER_SESSION: &str = "22222222-2222-4222-8222-222222222222";
const LONG_SESSION: &str = "33333333-3333-4333-8333-333333333333";

fn source(id: &str, root: &Path) -> Value {
    json!({
        "source_id": id,
        "kind": "workbuddy",
        "root": root.to_string_lossy(),
        "enabled": true,
    })
}

fn config(env: &support::TestEnv, root: &Path, cache: Option<&Path>) -> PathBuf {
    let mut value = json!({
        "version": 2,
        "sources": [source("wb", root)],
        "source_order": ["wb"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false}
    });
    if let Some(cache) = cache {
        value["cache_root"] = json!(cache.to_string_lossy());
    }
    env.write_json("workbuddy-config.json", &value)
}

fn line(value: Value) -> String {
    value.to_string()
}

fn message(session: &str, id: &str, time: i64, role: &str, block_type: &str, text: &str) -> String {
    line(json!({
        "id": id,
        "timestamp": time,
        "type": "message",
        "role": role,
        "content": [{"type": block_type, "text": text}],
        "sessionId": session,
        "cwd": "C:/work/project"
    }))
}

fn reasoning(session: &str, id: &str, time: i64, text: &str) -> String {
    line(json!({
        "id": id,
        "parentId": "u1",
        "timestamp": time,
        "type": "reasoning",
        "providerData": {"agent": "cli"},
        "content": [],
        "rawContent": [{"type": "reasoning_text", "text": text}],
        "sessionId": session,
        "cwd": "C:/work/project"
    }))
}

fn function_call(session: &str, id: &str, time: i64, name: &str, arguments: &str) -> String {
    line(json!({
        "id": id,
        "timestamp": time,
        "type": "function_call",
        "name": name,
        "callId": "call-1",
        "arguments": arguments,
        "providerData": {"agent": "cli"},
        "sessionId": session,
        "cwd": "C:/work/project"
    }))
}

fn function_result(session: &str, id: &str, time: i64, name: &str, text: &str) -> String {
    line(json!({
        "id": id,
        "timestamp": time,
        "type": "function_call_result",
        "name": name,
        "callId": "call-1",
        "status": "completed",
        "output": {"type": "text", "text": text},
        "providerData": {"agent": "cli"},
        "sessionId": session,
        "cwd": "C:/work/project"
    }))
}

fn title(session: &str, text: &str) -> String {
    line(json!({
        "id": "title-1",
        "timestamp": 1_796_549_379_515_i64,
        "type": "ai-title",
        "aiTitle": text,
        "sessionId": session,
        "cwd": "C:/work/project"
    }))
}

struct Fixture {
    root: PathBuf,
    main: PathBuf,
}

fn build(env: &support::TestEnv) -> Fixture {
    let root = env.root("workbuddy-projects");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    let lines = vec![
        line(json!({
            "type": "session-meta",
            "id": "meta-1",
            "sessionId": SESSION,
            "timestamp": 1_796_549_376_230_i64,
            "meta": {"codebuddy.ai/hostKind": "cli"}
        })),
        message(
            SESSION,
            "u1",
            1_796_549_381_455,
            "user",
            "input_text",
            "wbneedle user prompt",
        ),
        title(SESSION, "WB 标题"),
        reasoning(SESSION, "r1", 1_796_549_386_816, "wbneedle reasoning"),
        function_call(
            SESSION,
            "f1",
            1_796_549_386_926,
            "Bash",
            "{\"command\":\"echo wbneedle\"}",
        ),
        function_result(
            SESSION,
            "f2",
            1_796_549_386_922,
            "Bash",
            "wbneedle tool result",
        ),
        message(
            SESSION,
            "a1",
            1_796_549_390_000,
            "assistant",
            "output_text",
            "wbneedle answer",
        ),
        // Bookkeeping: ignored by type literal.
        line(json!({
            "type": "file-history-snapshot",
            "timestamp": 1_796_549_392_045_i64,
            "messageId": "u1",
            "isSnapshotUpdate": false,
            "snapshot": {"messageId": "u1", "trackedFileBackups": {}},
            "sessionId": SESSION
        })),
        // Malformed interior line: counted as a skipped record.
        "{not json".to_string(),
        // Half-written final line: not a record yet.
        message(
            SESSION,
            "partial",
            1_796_549_400_000,
            "user",
            "input_text",
            "wbpartial prompt",
        ),
    ];
    write_lines(&main, &lines, false);

    let sub_dir = project.join(SESSION).join("subagents");
    std::fs::create_dir_all(&sub_dir).unwrap();
    write_lines(
        &sub_dir.join("agent-abc.jsonl"),
        &[message(
            WORKER_SESSION,
            "w1",
            1_796_549_375_000,
            "user",
            "input_text",
            "wbsubneedle worker",
        )],
        true,
    );

    let long_project = root.join("long");
    std::fs::create_dir_all(&long_project).unwrap();
    let long_output = format!("wbindexneedle {} TAILMARK", "x".repeat(30_000));
    write_lines(
        &long_project.join(format!("{LONG_SESSION}.jsonl")),
        &[function_result(
            LONG_SESSION,
            "long-1",
            1_796_549_395_000,
            "Bash",
            &long_output,
        )],
        true,
    );

    Fixture { root, main }
}

fn write_lines(path: &Path, lines: &[String], trailing_newline: bool) {
    let mut text = lines.join("\n");
    if trailing_newline {
        text.push('\n');
    }
    std::fs::write(path, text).unwrap();
}

fn search(config: &Path, request: Value) -> Value {
    let parsed = load_config(config).expect("config");
    let request = SearchRequest::parse(&request).expect("request");
    serde_json::to_value(memory_search(&parsed, &request)).unwrap()
}

fn read(config: &Path, request: Value) -> Value {
    let parsed = load_config(config).expect("config");
    let request = ReadRequest::parse(&request).expect("request");
    serde_json::to_value(memory_read(&parsed, &request)).unwrap()
}

fn hit_with_pointer(response: &Value, pointer: &str) -> Value {
    response["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["ref"]["locator"]["pointer"] == json!(pointer))
        .unwrap_or_else(|| panic!("no hit at {pointer}: {response}"))
        .clone()
}

#[test]
fn lexical_search_projects_message_reasoning_and_tool_channels() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);

    let response = search(&config, json!({"query": "wbneedle", "limit": 20}));
    let results = response["results"].as_array().unwrap();
    assert_eq!(results.len(), 5, "{response}");
    for hit in results {
        assert_eq!(hit["ref"]["schema_gen"], json!("workbuddy-jsonl-v1"));
        assert_eq!(hit["source_kind"], json!("workbuddy"));
        assert_eq!(
            hit["ref"]["rel_path"],
            json!(format!("proj/{SESSION}.jsonl"))
        );
        assert!(hit["ref"]["locator"]["record_index"].is_number());
        assert!(hit["ref"]["locator"]["pointer"]
            .as_str()
            .unwrap()
            .starts_with('/'));
    }
    assert!(results.iter().any(|hit| {
        hit["ref"]["locator"]["pointer"] == json!("/rawContent/0")
            && hit["snippet"].as_str().unwrap().contains("reasoning")
    }));
    assert!(results.iter().any(|hit| {
        hit["ref"]["locator"]["pointer"] == json!("/arguments")
            && hit["snippet"].as_str().unwrap().contains("echo wbneedle")
    }));
    assert!(results.iter().any(|hit| {
        hit["ref"]["locator"]["pointer"] == json!("/output/text")
            && hit["snippet"].as_str().unwrap().contains("tool result")
    }));

    // A subagent transcript and the half-written final line never reach the
    // lexical path.
    let subagent = search(&config, json!({"query": "wbsubneedle"}));
    assert!(
        subagent["results"].as_array().unwrap().is_empty(),
        "{subagent}"
    );
    let partial = search(&config, json!({"query": "wbpartial"}));
    assert!(
        partial["results"].as_array().unwrap().is_empty(),
        "{partial}"
    );

    assert_eq!(response["source_status"][0]["status"], json!("partial"));
    assert_eq!(
        response["source_status"][0]["detail"]["ignored_types"]["file-history-snapshot"],
        json!(1)
    );
}

#[test]
fn session_filter_matches_the_filename_and_the_record() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);

    let filtered = search(
        &config,
        json!({"query": "wbneedle", "session_id": SESSION, "limit": 20}),
    );
    assert_eq!(
        filtered["results"].as_array().unwrap().len(),
        5,
        "{filtered}"
    );
    assert_eq!(
        filtered["source_status"][0]["detail"]["coverage"]["session_filter"],
        json!(SESSION)
    );

    let other = search(
        &config,
        json!({"query": "wbneedle", "session_id": "no-such-session"}),
    );
    assert!(other["results"].as_array().unwrap().is_empty(), "{other}");
    assert_eq!(other["source_status"][0]["status"], json!("empty"));
}

#[test]
fn refs_read_back_with_exact_range_and_context() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);

    let response = search(&config, json!({"query": "reasoning"}));
    let reference = hit_with_pointer(&response, "/rawContent/0")["ref"].clone();

    let single = read(&config, json!({"ref": reference.clone()}));
    assert_eq!(single["ok"], json!(true), "{single}");
    assert!(single["text"]
        .as_str()
        .unwrap()
        .contains("wbneedle reasoning"));

    let contextual = read(
        &config,
        json!({"ref": reference.clone(), "context_before": 1, "context_after": 1}),
    );
    assert_eq!(contextual["ok"], json!(true), "{contextual}");
    assert!(contextual["segments"].as_array().unwrap().len() >= 2);
    assert!(
        contextual["text"].is_null(),
        "multi-segment omits the convenience keys"
    );

    let mut forged = reference.clone();
    forged["text_range"]["byte_end"] = json!(1);
    let rejected = read(&config, json!({"ref": forged}));
    assert_eq!(rejected["code"], json!("REF_STALE"));

    let mut pointer = reference.clone();
    pointer["locator"]["pointer"] = json!("/rawContent/9");
    let rejected = read(&config, json!({"ref": pointer}));
    assert_eq!(rejected["code"], json!("REF_LOCATOR_MISSING"));

    let mut escape = reference;
    escape["rel_path"] = json!("../outside.jsonl");
    let rejected = read(&config, json!({"ref": escape}));
    assert_eq!(rejected["code"], json!("REF_LOCATOR_MISSING"));
}

#[test]
fn indexed_exact_mode_keeps_worker_sessions_and_truncates_long_tool_output() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let cache = env.path().join("cache");
    let config = config(&env, &fixture.root, Some(&cache));
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();

    let exact = search(
        &config,
        json!({"query": "wbindexneedle", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    let hit = exact["results"]
        .as_array()
        .unwrap()
        .first()
        .unwrap_or_else(|| panic!("no indexed hit: {exact}"))
        .clone();
    assert_eq!(hit["kind"], json!("tool_output"));
    assert_eq!(hit["session_kind"], json!("interactive"));
    let byte_end = hit["ref"]["text_range"]["byte_end"].as_u64().unwrap();
    assert!(
        byte_end > 20_000,
        "the ref must span the whole projection: {hit}"
    );

    let read_request = ReadRequest::parse(&json!({
        "ref": hit["ref"].clone(), "max_bytes": 1_048_576
    }))
    .unwrap();
    let full = memory_read(&parsed, &read_request);
    let value = serde_json::to_value(&full).unwrap();
    assert!(full.ok, "{value}");
    assert!(value["text"].as_str().unwrap().contains("TAILMARK"));

    // A subagent transcript is indexed as its own worker session; the exact
    // path can return it even though the lexical path never does.
    let worker = search(
        &config,
        json!({"query": "wbsubneedle", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    let hits = worker["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{worker}");
    assert_eq!(hits[0]["session_kind"], json!("worker"));
    assert_eq!(
        hits[0]["ref"]["locator"]["session_id"],
        json!(WORKER_SESSION)
    );
}

#[test]
fn recent_lists_the_session_title_and_last_message_turns() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);
    let parsed = load_config(&config).unwrap();
    let request = RecentRequest::parse(&json!({
        "sources": ["wb"], "limit": 5, "tail_turns": 2
    }))
    .unwrap();
    let response = memory_recent(&parsed, &request);
    let value = serde_json::to_value(&response).unwrap();

    assert_eq!(value["sessions"].as_array().unwrap().len(), 2, "{value}");
    let session = value["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["session_id"] == json!(SESSION))
        .unwrap_or_else(|| panic!("no WorkBuddy main session: {value}"));
    assert_eq!(session["source"], json!("wb"));
    assert_eq!(session["session_id"], json!(SESSION));
    assert_eq!(session["session_kind"], json!("interactive"));
    assert_eq!(session["title"], json!("WB 标题"));
    assert_eq!(session["cwd"], json!("C:/work/project"));
    let tail = session["tail"].as_array().unwrap();
    assert_eq!(tail.len(), 2, "{value}");
    assert_eq!(tail[0]["role"], json!("user"));
    assert!(tail[0]["text"]
        .as_str()
        .unwrap()
        .contains("wbneedle user prompt"));
    assert_eq!(tail[1]["role"], json!("assistant"));
    assert!(tail[1]["text"]
        .as_str()
        .unwrap()
        .contains("wbneedle answer"));
}

#[test]
fn record_session_id_wins_over_a_renamed_file() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-renamed");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    write_lines(
        &project.join("on-disk-name.jsonl"),
        &[message(
            "record-session-id",
            "r1",
            1_796_549_400_000,
            "user",
            "input_text",
            "wbrenamed prompt",
        )],
        true,
    );
    let config = config(&env, &root, None);

    let response = search(&config, json!({"query": "wbrenamed"}));
    let hit = &response["results"][0];
    assert_eq!(
        hit["ref"]["locator"]["session_id"],
        json!("record-session-id"),
        "{response}"
    );
    assert_eq!(hit["ref"]["rel_path"], json!("proj/on-disk-name.jsonl"));

    let parsed = load_config(&config).unwrap();
    let request = RecentRequest::parse(&json!({"sources": ["wb"], "limit": 5})).unwrap();
    let recent = serde_json::to_value(memory_recent(&parsed, &request)).unwrap();
    assert_eq!(
        recent["sessions"][0]["session_id"],
        json!("record-session-id"),
        "{recent}"
    );
}

#[test]
fn missing_root_is_unavailable_and_does_not_break_another_source() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let missing = env.path().join("no-workbuddy-here");
    let value = json!({
        "version": 2,
        "sources": [
            source("wb-missing", &missing),
            source("wb-ok", &fixture.root)
        ],
        "source_order": ["wb-missing", "wb-ok"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false}
    });
    let config = env.write_json("workbuddy-missing.json", &value);
    let response = search(&config, json!({"query": "wbneedle", "limit": 20}));

    let statuses = response["source_status"].as_array().unwrap();
    let wb = statuses
        .iter()
        .find(|entry| entry["source_id"] == json!("wb-missing"))
        .unwrap();
    assert_eq!(wb["status"], json!("unavailable"));
    assert_eq!(wb["code"], json!("SOURCE_ROOT_INVALID"));
    assert_eq!(wb["detail"]["reason"], json!("root_unreadable"));
    assert_eq!(
        response["results"].as_array().unwrap().len(),
        5,
        "the healthy WorkBuddy source still answers: {response}"
    );
    assert!(response["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|hit| hit["source_id"] == json!("wb-ok")));
}

#[test]
fn an_empty_root_reports_empty_not_unavailable() {
    let env = support::TestEnv::new();
    let root = env.root("empty-workbuddy");
    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbneedle"}));
    assert_eq!(response["source_status"][0]["status"], json!("empty"));
    assert!(response["results"].as_array().unwrap().is_empty());
}

#[cfg(windows)]
struct ExclusiveFile {
    _file: std::fs::File,
}

/// Hold the transcript open with no sharing, so every later open fails.
#[cfg(windows)]
fn lock_exclusive(path: &Path) -> Option<ExclusiveFile> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .ok()?;
    Some(ExclusiveFile { _file: file })
}

#[cfg(windows)]
#[test]
fn an_unreadable_transcript_is_partial_and_never_fatal() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);
    let Some(_lock) = lock_exclusive(&fixture.main) else {
        // The filesystem refused the exclusive handle: not a meaningful case.
        return;
    };
    let response = search(&config, json!({"query": "wbneedle"}));
    assert_eq!(response["source_status"][0]["status"], json!("partial"));
    assert_eq!(
        response["source_status"][0]["code"],
        json!("RECORD_SKIPPED")
    );
    assert!(response["results"].as_array().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn an_unreadable_transcript_is_partial_and_never_fatal() {
    use std::os::unix::fs::PermissionsExt;
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);
    std::fs::set_permissions(&fixture.main, std::fs::Permissions::from_mode(0o000)).unwrap();
    let response = search(&config, json!({"query": "wbneedle"}));
    std::fs::set_permissions(&fixture.main, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(response["source_status"][0]["status"], json!("partial"));
    assert_eq!(
        response["source_status"][0]["code"],
        json!("RECORD_SKIPPED")
    );
}
