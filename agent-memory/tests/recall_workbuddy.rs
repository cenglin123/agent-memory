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
const OTHER_WORKER: &str = "44444444-4444-4444-8444-444444444444";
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
    // A non-`agent-*` file under subagents is not a WorkBuddy carrier.
    write_lines(
        &sub_dir.join("other.jsonl"),
        &[message(
            OTHER_WORKER,
            "w2",
            1_796_549_376_000,
            "user",
            "input_text",
            "wbotherworker",
        )],
        true,
    );
    // Neither nested session directories nor a loose root file are carriers.
    let nested = project.join(SESSION).join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    write_lines(
        &nested.join("deep.jsonl"),
        &[message(
            SESSION,
            "n1",
            1_796_549_377_000,
            "user",
            "input_text",
            "wbnested",
        )],
        true,
    );
    write_lines(
        &root.join("loose.jsonl"),
        &[message(
            SESSION,
            "l1",
            1_796_549_378_000,
            "user",
            "input_text",
            "wbloose",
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

#[cfg(windows)]
fn make_dir_link(link: &Path, target: &Path) -> bool {
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if status.map(|status| status.success()).unwrap_or(false) {
        return true;
    }
    std::os::windows::fs::symlink_dir(target, link).is_ok()
}

#[cfg(unix)]
fn make_dir_link(link: &Path, target: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn remove_dir_link(link: &Path) {
    let _ = std::fs::remove_dir(link);
}

#[cfg(unix)]
fn remove_dir_link(link: &Path) {
    let _ = std::fs::remove_file(link);
}

struct DirLink(PathBuf);

impl Drop for DirLink {
    fn drop(&mut self) {
        remove_dir_link(&self.0);
    }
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
    let other_worker = search(&config, json!({"query": "wbotherworker"}));
    assert!(
        other_worker["results"].as_array().unwrap().is_empty(),
        "{other_worker}"
    );
    let nested = search(&config, json!({"query": "wbnested"}));
    assert!(nested["results"].as_array().unwrap().is_empty(), "{nested}");
    let loose = search(&config, json!({"query": "wbloose"}));
    assert!(loose["results"].as_array().unwrap().is_empty(), "{loose}");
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

    let other_worker = search(
        &config,
        json!({"query": "wbotherworker", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    assert!(
        other_worker["results"].as_array().unwrap().is_empty(),
        "{other_worker}"
    );
    let nested = search(
        &config,
        json!({"query": "wbnested", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    assert!(nested["results"].as_array().unwrap().is_empty(), "{nested}");
    let loose = search(
        &config,
        json!({"query": "wbloose", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    assert!(loose["results"].as_array().unwrap().is_empty(), "{loose}");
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

#[test]
fn workbuddy_home_root_resolves_the_projects_subtree() {
    let env = support::TestEnv::new();
    let home = env.path().join(".workbuddy");
    let project = home.join("projects/proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    write_lines(
        &main,
        &[message(
            SESSION,
            "u1",
            1_796_549_400_000,
            "user",
            "input_text",
            "wbhome need needle",
        )],
        true,
    );
    let config_path = config(&env, &home, None);
    let response = search(&config_path, json!({"query": "wbhome need needle"}));
    assert_eq!(
        response["results"].as_array().unwrap().len(),
        1,
        "{response}"
    );
    let reference = response["results"][0]["ref"].clone();
    let value = read(&config_path, json!({"ref": reference}));
    assert_eq!(value["ok"], json!(true), "{value}");
    assert!(value["text"]
        .as_str()
        .unwrap()
        .contains("wbhome need needle"));

    let cache = env.path().join("cache-home-root");
    let indexed = config(&env, &home, Some(&cache));
    let parsed = load_config(&indexed).unwrap();
    index_all(&parsed, None, false).unwrap();
    let exact = search(
        &indexed,
        json!({"query": "wbhome need needle", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    assert_eq!(exact["results"].as_array().unwrap().len(), 1, "{exact}");
}

#[test]
fn readback_rejects_paths_the_enumerator_would_not_accept() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let config = config(&env, &fixture.root, None);
    let response = search(&config, json!({"query": "wbneedle", "limit": 20}));
    let reference = &response["results"][0]["ref"];

    for rel_path in [
        format!("proj/{SESSION}/subagents/other.jsonl"),
        format!("proj/{SESSION}/nested/deep.jsonl"),
        "loose.jsonl".to_string(),
    ] {
        let mut forged = reference.clone();
        forged["rel_path"] = json!(rel_path);
        let rejected = read(&config, json!({"ref": forged}));
        assert_eq!(rejected["code"], json!("REF_LOCATOR_MISSING"), "{rejected}");
    }
}

#[test]
fn worker_files_and_nested_transcripts_are_not_indexed() {
    let env = support::TestEnv::new();
    let fixture = build(&env);
    let cache = env.path().join("cache-carrier-policy");
    let config = config(&env, &fixture.root, Some(&cache));
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();

    for query in ["wbotherworker", "wbnested", "wbloose"] {
        let response = search(
            &config,
            json!({"query": query, "mode": "exact", "sources": ["wb"], "limit": 20}),
        );
        assert!(
            response["results"].as_array().unwrap().is_empty(),
            "{query}: {response}"
        );
    }
}

#[test]
fn links_and_reparse_points_never_escape_the_root() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-links");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    write_lines(
        &project.join("normal.jsonl"),
        &[message(
            SESSION,
            "n1",
            1_796_549_400_000,
            "user",
            "input_text",
            "wbnormal",
        )],
        true,
    );

    let outside = env.path().join("outside-workbuddy");
    let outside_sub = outside.join("subagents");
    std::fs::create_dir_all(&outside_sub).unwrap();
    write_lines(
        &outside_sub.join("agent-escape.jsonl"),
        &[message(
            "55555555-5555-4555-8555-555555555555",
            "e1",
            1_796_549_400_001,
            "user",
            "input_text",
            "wbescape",
        )],
        true,
    );
    let outside_project = outside.join("evil-project");
    std::fs::create_dir_all(&outside_project).unwrap();
    write_lines(
        &outside_project.join("session.jsonl"),
        &[message(
            "66666666-6666-4666-8666-666666666666",
            "e2",
            1_796_549_400_002,
            "user",
            "input_text",
            "wbescape",
        )],
        true,
    );

    let session_dir = project.join(SESSION);
    std::fs::create_dir_all(&session_dir).unwrap();
    let subagents_link = session_dir.join("subagents");
    if !make_dir_link(&subagents_link, &outside_sub) {
        panic!("could not create the subagents junction/symlink");
    }
    let _subagents_guard = DirLink(subagents_link);
    let project_link = root.join("evil-project");
    if !make_dir_link(&project_link, &outside_project) {
        panic!("could not create the project junction/symlink");
    }
    let _project_guard = DirLink(project_link);

    let config_path = config(&env, &root, None);
    let response = search(&config_path, json!({"query": "wbescape", "limit": 20}));
    assert!(
        response["results"].as_array().unwrap().is_empty(),
        "{response}"
    );
    // The directed session lookup must not open the outside link either.
    let directed = search(
        &config_path,
        json!({
            "query": "wbescape",
            "session_id": "66666666-6666-4666-8666-666666666666",
            "limit": 20
        }),
    );
    assert!(
        directed["results"].as_array().unwrap().is_empty(),
        "{directed}"
    );
    let parsed = load_config(&config_path).unwrap();
    let recent_request = RecentRequest::parse(&json!({
        "sources": ["wb"],
        "session_id": "66666666-6666-4666-8666-666666666666",
        "limit": 5
    }))
    .unwrap();
    let recent = serde_json::to_value(memory_recent(&parsed, &recent_request)).unwrap();
    assert!(
        recent["sessions"].as_array().unwrap().is_empty(),
        "{recent}"
    );

    let cache = env.path().join("cache-links");
    let indexed = config(&env, &root, Some(&cache));
    let parsed = load_config(&indexed).unwrap();
    index_all(&parsed, None, false).unwrap();
    let exact = search(
        &indexed,
        json!({"query": "wbescape", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    assert!(exact["results"].as_array().unwrap().is_empty(), "{exact}");

    let normal = search(&config_path, json!({"query": "wbnormal", "limit": 20}));
    let mut forged = normal["results"][0]["ref"].clone();
    forged["rel_path"] = json!(format!("proj/{SESSION}/subagents/agent-escape.jsonl"));
    let rejected = read(&indexed, json!({"ref": forged}));
    assert_eq!(rejected["code"], json!("REF_LOCATOR_MISSING"));

    let mut forged = normal["results"][0]["ref"].clone();
    forged["rel_path"] = json!("evil-project/session.jsonl");
    let rejected = read(&indexed, json!({"ref": forged}));
    assert_eq!(rejected["code"], json!("REF_LOCATOR_MISSING"));
}

#[test]
fn a_later_record_after_a_large_prefix_is_readable() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-large-prefix");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{LONG_SESSION}.jsonl"));
    let huge = "x".repeat(33 * 1024 * 1024);
    let lines = vec![
        function_result(
            LONG_SESSION,
            "big-1",
            1_796_549_400_000,
            "Bash",
            &format!("prefix-one {huge}"),
        ),
        function_result(
            LONG_SESSION,
            "big-2",
            1_796_549_400_001,
            "Bash",
            &format!("prefix-two {huge}"),
        ),
        message(
            LONG_SESSION,
            "target",
            1_796_549_400_002,
            "user",
            "input_text",
            "wbdeepneedle",
        ),
    ];
    write_lines(&main, &lines, true);

    let cache = env.path().join("cache-large-prefix");
    let config = config(&env, &root, Some(&cache));
    let parsed = load_config(&config).unwrap();
    index_all(&parsed, None, false).unwrap();
    let response = search(
        &config,
        json!({"query": "wbdeepneedle", "mode": "exact", "sources": ["wb"], "limit": 20}),
    );
    let hit = response["results"]
        .as_array()
        .unwrap()
        .first()
        .unwrap_or_else(|| panic!("no later-record hit: {response}"));
    let offset = hit["ref"]["locator"]["record_offset"].as_u64().unwrap();
    assert!(
        offset > 64 * 1024 * 1024,
        "the hit must be after a >64 MiB prefix: {hit}"
    );

    let value = read(&config, json!({"ref": hit["ref"].clone()}));
    assert_eq!(value["ok"], json!(true), "{value}");
    assert!(value["text"].as_str().unwrap().contains("wbdeepneedle"));
}

#[test]
fn context_after_is_retained_within_the_byte_budget() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-context-budget");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    let mut lines = vec![message(
        SESSION,
        "target",
        1_796_549_400_000,
        "user",
        "input_text",
        "wbbudgettarget",
    )];
    let filler = "y".repeat(16 * 1024);
    for index in 0..1_000 {
        lines.push(message(
            SESSION,
            &format!("c{index}"),
            1_796_549_400_001 + index,
            "assistant",
            "output_text",
            &format!("context-{index} {filler}"),
        ));
    }
    write_lines(&main, &lines, true);

    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbbudgettarget"}));
    let reference = response["results"][0]["ref"].clone();
    let value = read(
        &config,
        json!({"ref": reference, "context_after": 1_000, "max_bytes": 20_000}),
    );
    assert_eq!(value["ok"], json!(true), "{value}");
    assert_eq!(value["truncated"], json!(true), "{value}");
    let total: usize = value["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|segment| segment["text"].as_str().unwrap().len())
        .sum();
    assert!(total <= 20_000, "context text exceeded max_bytes: {total}");
    assert!(
        value["segments"].as_array().unwrap().len() <= 3,
        "the byte budget must stop the following window: {value}"
    );
}

#[test]
fn context_scan_is_bounded_when_following_lines_have_no_units() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-context-scan");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    let mut lines = vec![message(
        SESSION,
        "target",
        1_796_549_400_000,
        "user",
        "input_text",
        "wbscanneedle",
    )];
    let padding = "z".repeat(16 * 1024);
    for index in 0..1_000 {
        lines.push(line(json!({
            "id": format!("pad-{index}"),
            "timestamp": 1_796_549_400_001_i64 + index,
            "type": "message",
            "role": "user",
            "content": [],
            "sessionId": SESSION,
            "padding": padding
        })));
    }
    write_lines(&main, &lines, true);

    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbscanneedle"}));
    let reference = response["results"][0]["ref"].clone();
    let value = read(
        &config,
        json!({"ref": reference, "context_after": 1_000, "max_bytes": 1_048_576}),
    );
    assert_eq!(value["ok"], json!(true), "{value}");
    assert_eq!(value["truncated"], json!(true), "{value}");
    assert_eq!(
        value["segments"].as_array().unwrap().len(),
        1,
        "projectionless following lines must not be retained: {value}"
    );
}

#[test]
fn legacy_ref_without_offset_is_bounded_by_context_budget() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-legacy-budget");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    let huge = "x".repeat(9 * 1024 * 1024);
    let lines = vec![
        line(json!({
            "id": "prefix",
            "timestamp": 1_796_549_400_000_i64,
            "type": "function_call_result",
            "output": null,
            "sessionId": SESSION,
            "padding": huge
        })),
        message(
            SESSION,
            "target",
            1_796_549_400_001,
            "user",
            "input_text",
            "wbunboundedneedle",
        ),
    ];
    write_lines(&main, &lines, true);

    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbunboundedneedle"}));
    let mut reference = response["results"][0]["ref"].clone();
    // Simulate a pre-offset ref: the locator keeps only the old coordinates.
    reference["locator"]
        .as_object_mut()
        .unwrap()
        .remove("record_offset");
    reference["locator"]
        .as_object_mut()
        .unwrap()
        .remove("record_len");

    let value = read(
        &config,
        json!({"ref": reference, "context_before": 1, "max_bytes": 8192}),
    );
    assert_eq!(value["ok"], json!(false), "{value}");
    assert_eq!(value["code"], json!("REF_LEGACY_UNBOUNDED"), "{value}");
    assert!(value["text"].is_null(), "{value}");
    assert!(value["segments"].as_array().unwrap().is_empty(), "{value}");
}

#[test]
fn legacy_ref_context_after_returns_the_target_with_context_truncated() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-legacy-context");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    let huge = "x".repeat(9 * 1024 * 1024);
    let lines = vec![
        message(
            SESSION,
            "target",
            1_796_549_400_000,
            "user",
            "input_text",
            "wbcontextneedle",
        ),
        line(json!({
            "id": "following",
            "timestamp": 1_796_549_400_001_i64,
            "type": "message",
            "role": "assistant",
            "content": [],
            "sessionId": SESSION,
            "padding": huge
        })),
    ];
    write_lines(&main, &lines, true);

    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbcontextneedle"}));
    let mut reference = response["results"][0]["ref"].clone();
    reference["locator"]
        .as_object_mut()
        .unwrap()
        .remove("record_offset");
    reference["locator"]
        .as_object_mut()
        .unwrap()
        .remove("record_len");

    let value = read(
        &config,
        json!({"ref": reference, "context_after": 1, "max_bytes": 8192}),
    );
    assert_eq!(value["ok"], json!(true), "{value}");
    assert_eq!(value["truncated"], json!(true), "{value}");
    assert!(value["text"].as_str().unwrap().contains("wbcontextneedle"));
}

#[test]
fn readback_rejects_a_same_text_record_with_a_different_id() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-identity");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    write_lines(
        &main,
        &[message(
            SESSION,
            "u1",
            1_796_549_381_455,
            "user",
            "input_text",
            "wbidneedle",
        )],
        true,
    );
    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbidneedle"}));
    let reference = response["results"][0]["ref"].clone();

    write_lines(
        &main,
        &[message(
            SESSION,
            "x1",
            1_796_549_381_455,
            "user",
            "input_text",
            "wbidneedle",
        )],
        true,
    );
    let rejected = read(&config, json!({"ref": reference.clone()}));
    assert_eq!(rejected["code"], json!("REF_STALE"), "{rejected}");

    let other_session = SESSION.replace('1', "2");
    write_lines(
        &main,
        &[message(
            &other_session,
            "u1",
            1_796_549_381_455,
            "user",
            "input_text",
            "wbidneedle",
        )],
        true,
    );
    let rejected = read(&config, json!({"ref": reference}));
    assert_eq!(rejected["code"], json!("REF_STALE"), "{rejected}");
}

#[test]
fn readback_warns_but_reads_when_only_metadata_changed() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-metadata");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let main = project.join(format!("{SESSION}.jsonl"));
    write_lines(
        &main,
        &[message(
            SESSION,
            "u1",
            1_796_549_381_455,
            "user",
            "input_text",
            "wbmetaneedle",
        )],
        true,
    );
    let config = config(&env, &root, None);
    let response = search(&config, json!({"query": "wbmetaneedle"}));
    let reference = response["results"][0]["ref"].clone();

    write_lines(
        &main,
        &[message(
            SESSION,
            "u1",
            1_796_549_381_456,
            "user",
            "input_text",
            "wbmetaneedle",
        )],
        true,
    );
    let value = read(&config, json!({"ref": reference}));
    assert_eq!(value["ok"], json!(true), "{value}");
    assert!(
        value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == json!("WARN_FILE_STALE")),
        "{value}"
    );
}

#[test]
fn session_filter_uses_record_identity_not_path_substrings() {
    let env = support::TestEnv::new();
    let root = env.root("workbuddy-filter");
    let project = root.join("project-abc");
    std::fs::create_dir_all(&project).unwrap();
    write_lines(
        &project.join("carrier.jsonl"),
        &[message(
            "session-real",
            "p1",
            1_796_549_400_000,
            "user",
            "input_text",
            "wbpathneedle",
        )],
        true,
    );
    let config = config(&env, &root, None);

    let by_path = search(
        &config,
        json!({"query": "wbpathneedle", "session_id": "project-abc"}),
    );
    assert!(
        by_path["results"].as_array().unwrap().is_empty(),
        "{by_path}"
    );
    let by_record = search(
        &config,
        json!({"query": "wbpathneedle", "session_id": "session-real"}),
    );
    assert_eq!(
        by_record["results"].as_array().unwrap().len(),
        1,
        "{by_record}"
    );

    let parsed = load_config(&config).unwrap();
    let request = RecentRequest::parse(&json!({
        "sources": ["wb"], "session_id": "session-real", "limit": 5
    }))
    .unwrap();
    let recent = serde_json::to_value(memory_recent(&parsed, &request)).unwrap();
    assert_eq!(
        recent["sessions"][0]["session_id"],
        json!("session-real"),
        "{recent}"
    );
}

#[test]
fn exact_user_decision_survives_cold_and_stale_index() {
    let env = support::TestEnv::new();
    let root = env.path().join("data");
    std::fs::create_dir_all(root.join("proj")).unwrap();
    let file = root.join("proj/decision.jsonl");
    let cfg = config(&env, &root, Some(&env.path().join("cache")));
    let parsed = load_config(&cfg).unwrap();
    let mut rows = vec![
        message(
            "decision",
            "a",
            1700000000000,
            "user",
            "input_text",
            "Z42 original",
        ),
        message(
            "decision",
            "b",
            1700000001000,
            "assistant",
            "output_text",
            "Z42 advice",
        ),
        message(
            "other",
            "c",
            1700000002000,
            "user",
            "input_text",
            "Z42 unrelated",
        ),
    ];
    let check = |query: &str, n: usize| {
        let other = search(
            &cfg,
            json!({"query":"Z42","mode":"exact","sources":["wb"],"session_id":"other","roles":["user"],"group_by_session":false}),
        );
        assert_eq!(other["results"].as_array().unwrap().len(), 1, "{other}");
        assert_eq!(
            read(&cfg, json!({"ref":other["results"][0]["ref"]}))["text"],
            "Z42 unrelated"
        );

        let result = search(
            &cfg,
            json!({"query":query,"mode":"exact","sources":["wb"],"session_id":"decision","roles":["user"],"group_by_session":false}),
        );
        let hits = result["results"].as_array().unwrap();
        assert_eq!(hits.len(), n, "{result}");
        for hit in hits {
            assert_eq!(hit["ref"]["locator"]["session_id"], "decision");
            let response = read(&cfg, json!({"ref":hit["ref"]}));
            assert!(
                matches!(
                    response["text"].as_str(),
                    Some("Z42 original" | "Z42 revised")
                ),
                "{response}"
            );
        }
    };
    std::fs::write(&file, rows.join("\n") + "\n").unwrap();
    check("Z42", 1);
    index_all(&parsed, None, false).unwrap();
    check("Z42", 1);
    rows.push(message(
        "decision",
        "d",
        1700000003000,
        "user",
        "input_text",
        "Z42 revised",
    ));
    std::fs::write(&file, rows.join("\n") + "\n").unwrap();
    check("Z42", 2);
    check("revised", 1);
    index_all(&parsed, None, false).unwrap();
    check("Z42", 2);
}
