//! Call-surface contract tests: generated MCP / host-JS / CLI strings, readable
//! misuse hints, and a real stdio MCP round trip for every tool.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

mod support;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_agent-memory")
}

struct McpSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpSession {
    fn start(config: &Path) -> McpSession {
        let mut child = Command::new(bin())
            .arg("mcp")
            .arg("--config")
            .arg(config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut session = McpSession {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let initialize = session.request("initialize", json!({"protocolVersion": "2024-11-05"}));
        assert_eq!(initialize["result"]["protocolVersion"], "2024-11-05");
        session.notify("notifications/initialized", json!({}));
        session
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").expect("write request");
        self.stdin.flush().expect("flush request");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn read_response(&mut self) -> Value {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read response");
        assert!(read > 0, "mcp closed its stdout");
        serde_json::from_str(&line).expect("response is JSON")
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let response = self.read_response();
        assert_eq!(response["id"], json!(id));
        response
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture {
    config: PathBuf,
    learning: PathBuf,
}

fn fixture(env: &support::TestEnv) -> Fixture {
    let project = env.root("call-surface");
    let notes = project.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    env.write(
        "call-surface/notes/2026-12-07_surface.md",
        b"# note\nsurface needle is readable\n",
    );
    let cc = project.join("cc");
    std::fs::create_dir_all(cc.join("proj")).unwrap();
    env.write(
        "call-surface/cc/proj/session.jsonl",
        br#"{"type":"user","message":{"role":"user","content":"surface cc needle"},"timestamp":"2026-12-07T00:00:00Z","sessionId":"11111111-1111-4111-8111-111111111111","uuid":"u1"}
"#,
    );
    let learning = env.path().join("learning");
    let init = Command::new(bin())
        .args(["learning", "init", "--root"])
        .arg(&learning)
        .output()
        .expect("learning init");
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let config = env.write_json(
        "call-surface-config.json",
        &json!({
            "version": 2,
            "sources": [
                {"source_id": "dev", "kind": "device", "root": notes.to_string_lossy(), "enabled": true},
                {"source_id": "cc", "kind": "claude_code", "root": cc.to_string_lossy(), "enabled": true}
            ],
            "source_order": ["dev", "cc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false},
            "cache_root": env.path().join("call-surface-cache").to_string_lossy(),
        }),
    );
    Fixture { config, learning }
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(bin()).args(args).output().expect("run CLI")
}

fn run_json(args: &[&str]) -> (i32, Value) {
    let output = run_cli(args);
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout is not JSON: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().expect("exit code"), value)
}

fn run_request(command: &str, config: &Path, request: Value) -> (i32, Value) {
    let request = serde_json::to_string(&request).unwrap();
    run_json(&[
        command,
        "--config",
        &config.to_string_lossy(),
        "--request",
        &request,
    ])
}

fn error_message(value: &Value) -> &str {
    value["errors"][0]["message"].as_str().unwrap_or("")
}

fn mcp_error_message(response: &Value) -> &str {
    response["error"]["message"].as_str().unwrap_or("")
}

#[test]
fn surface_lists_every_tool_in_all_three_forms() {
    let (code, surface) = run_json(&["surface", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(surface["schema"], json!("agent-memory/call-surface@1"));
    assert_eq!(surface["contract_version"], json!(4));
    let tools = surface["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["tool"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "memory_search",
            "memory_read",
            "memory_recent",
            "memory_qualified",
            "tasks_list",
            "tasks_show"
        ]
    );
    for tool in tools {
        let name = tool["tool"].as_str().unwrap();
        assert_eq!(tool["mcp"], json!(format!("mcp__agent-memory__{name}")));
        assert_eq!(
            tool["host_js"],
            json!(format!("tools[\"agent-memory\"].{name}"))
        );
        assert!(tool["cli"].as_str().unwrap().contains("agent-memory"));
        assert!(tool["cli_example"]
            .as_str()
            .unwrap()
            .contains("agent-memory"));
        assert!(tool["required"].is_array());
        assert!(tool["optional"].is_array());
        assert!(tool["output_keys"].is_array());
    }
}

#[test]
fn surface_required_and_optional_match_the_live_mcp_schemas() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let mut mcp = McpSession::start(&fixture.config);
    let list = mcp.request("tools/list", json!({}));
    let live = list["result"]["tools"].as_array().unwrap();
    let (_, surface) = run_json(&["surface", "--json"]);
    let rows = surface["tools"].as_array().unwrap();
    assert_eq!(live.len(), rows.len());
    for tool in live {
        let name = tool["name"].as_str().unwrap();
        let row = rows
            .iter()
            .find(|row| row["tool"] == json!(name))
            .unwrap_or_else(|| panic!("surface missing {name}"));
        let schema = &tool["inputSchema"];
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert_eq!(
            row["required"].as_array().unwrap(),
            &required.iter().map(|s| json!(s)).collect::<Vec<_>>(),
            "{name}"
        );
        let optional: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .filter(|key| !required.contains(key))
            .collect();
        assert_eq!(
            row["optional"].as_array().unwrap().len(),
            optional.len(),
            "{name}"
        );
    }
}

#[test]
fn every_tool_accepts_a_legal_sample_and_rejects_an_illegal_one() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let mut mcp = McpSession::start(&fixture.config);

    let search = mcp.call(
        "memory_search",
        json!({"query": "surface", "sources": ["dev"]}),
    );
    assert!(search.get("error").is_none(), "{search}");
    assert_eq!(search["result"]["isError"], json!(false), "{search}");
    let reference = search["result"]["structuredContent"]["results"][0]["ref"].clone();
    assert!(!reference.is_null(), "{search}");

    let read = mcp.call("memory_read", json!({"ref": reference}));
    assert!(read.get("error").is_none(), "{read}");
    assert_eq!(read["result"]["isError"], json!(false), "{read}");

    let recent = mcp.call("memory_recent", json!({}));
    assert!(recent.get("error").is_none(), "{recent}");
    assert_eq!(recent["result"]["isError"], json!(false), "{recent}");

    let qualified = mcp.call("memory_qualified", json!({}));
    assert!(qualified.get("error").is_none(), "{qualified}");
    assert_eq!(qualified["result"]["isError"], json!(false), "{qualified}");

    let learning = fixture.learning.to_string_lossy().to_string();
    let tasks = mcp.call("tasks_list", json!({"am_learning_root": learning}));
    assert!(tasks.get("error").is_none(), "{tasks}");
    assert_eq!(tasks["result"]["isError"], json!(false), "{tasks}");

    let show = mcp.call(
        "tasks_show",
        json!({"task_id": "absent", "am_learning_root": learning}),
    );
    assert!(show.get("error").is_none(), "{show}");
    assert_eq!(show["result"]["isError"], json!(false), "{show}");

    // Illegal samples: each one must fail with a hint, not a bare error.
    let missing_query = mcp.call("memory_search", json!({"limit": 1}));
    assert_eq!(
        missing_query["error"]["code"],
        json!(-32602),
        "{missing_query}"
    );
    assert!(mcp_error_message(&missing_query).contains("query is required"));
    assert!(mcp_error_message(&missing_query).contains("surface"));

    let missing_ref = mcp.call("memory_read", json!({"session_id": "ses-x"}));
    assert_eq!(missing_ref["error"]["code"], json!(-32602), "{missing_ref}");
    assert!(mcp_error_message(&missing_ref).contains("ref is required"));
    assert!(mcp_error_message(&missing_ref).contains("memory_search"));
    assert!(mcp_error_message(&missing_ref).contains("memory_recent"));

    let unknown_key = mcp.call("memory_recent", json!({"items": 1}));
    assert_eq!(unknown_key["error"]["code"], json!(-32602), "{unknown_key}");
    assert!(mcp_error_message(&unknown_key).contains("allowed keys"));

    let qualified_bad = mcp.call("memory_qualified", json!({"items": 1}));
    assert_eq!(
        qualified_bad["result"]["isError"],
        json!(true),
        "{qualified_bad}"
    );
    assert!(
        qualified_bad["result"]["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("accepts")
    );

    let tasks_missing = mcp.call("tasks_list", json!({}));
    assert_eq!(
        tasks_missing["error"]["code"],
        json!(-32602),
        "{tasks_missing}"
    );
    assert!(mcp_error_message(&tasks_missing).contains("surface"));

    let show_missing = mcp.call("tasks_show", json!({"am_learning_root": learning}));
    assert_eq!(
        show_missing["error"]["code"],
        json!(-32602),
        "{show_missing}"
    );
    assert!(mcp_error_message(&show_missing).contains("task_id"));
    assert!(mcp_error_message(&show_missing).contains("surface"));
}

#[test]
fn historical_misuses_are_regressions_with_hints() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let config = fixture.config.to_string_lossy().to_string();

    // Legacy-only key rejected under mode legacy, listing what legacy accepts.
    let (_, legacy) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "mode": "legacy", "roles": ["user"]}),
    );
    assert!(
        error_message(&legacy).contains("mode \"legacy\" accepts"),
        "{legacy}"
    );

    // Unknown source names the configured source ids.
    let (_, unknown_source) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["no_such_source"]}),
    );
    assert!(
        error_message(&unknown_source).contains("configured sources"),
        "{unknown_source}"
    );
    assert!(error_message(&unknown_source).contains("dev"));

    // Missing index gives the exact command to run.
    let (_, index_required) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["cc"], "order": "newest"}),
    );
    let status = &index_required["source_status"][0];
    assert_eq!(status["code"], json!("INDEX_REQUIRED"), "{index_required}");
    assert_eq!(
        status["detail"]["exact"]["hint"],
        json!("run `agent-memory index --source cc` (or `agent-memory index` for every source)"),
        "{index_required}"
    );

    // Enum values list the accepted terms.
    let (_, bad_roles) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "roles": ["bogus"]}),
    );
    assert!(
        error_message(&bad_roles).contains("values must be one of"),
        "{bad_roles}"
    );
    assert!(error_message(&bad_roles).contains("assistant"));

    // `memory_read` only accepts ref. The CLI carries the hint in detail, MCP
    // in error.message.
    let (_, read_missing) = run_request(
        "memory_read",
        &fixture.config,
        json!({"session_id": "ses-x"}),
    );
    assert_eq!(read_missing["ok"], json!(false));
    assert_eq!(read_missing["code"], json!("INVALID_REQUEST"));
    let hint = read_missing["detail"]["hint"].as_str().unwrap_or("");
    assert!(hint.contains("ref is required"), "{read_missing}");
    assert!(hint.contains("memory_search"), "{read_missing}");
    assert!(hint.contains("memory_recent"), "{read_missing}");

    // Ghost --task on a memory command is rejected with a redirect.
    let output = run_cli(&[
        "memory_search",
        "--config",
        &config,
        "--request",
        "{\"query\":\"surface\"}",
        "--task",
        "x",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("--task is not a memory_search option"),
        "{error}"
    );
    assert!(error.contains("surface"), "{error}");
}

#[test]
fn a_respawned_stdio_session_returns_an_explained_error() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    {
        let mut first = McpSession::start(&fixture.config);
        let list = first.request("tools/list", json!({}));
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
    }
    // A new process is the respawn case. An invalid read must carry the hint,
    // not a bare INVALID_REQUEST.
    let mut second = McpSession::start(&fixture.config);
    let response = second.call("memory_read", json!({"session_id": "ses-after-respawn"}));
    assert_eq!(response["error"]["code"], json!(-32602), "{response}");
    assert!(mcp_error_message(&response).contains("memory_search"));
    assert!(mcp_error_message(&response).contains("memory_recent"));
}

#[test]
fn an_unknown_tool_explains_the_host_js_and_mcp_forms() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let mut mcp = McpSession::start(&fixture.config);
    let response = mcp.call("tools.memory_recent", json!({}));
    assert_eq!(response["error"]["code"], json!(-32601), "{response}");
    assert!(
        mcp_error_message(&response).contains("tools[\"agent-memory\"].<tool>"),
        "{response}"
    );
    assert!(
        mcp_error_message(&response).contains("available tools"),
        "{response}"
    );
    assert!(
        mcp_error_message(&response).contains("surface --json"),
        "{response}"
    );
}
