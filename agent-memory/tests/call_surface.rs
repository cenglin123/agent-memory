//! Call-surface contract tests: schema/constraint export, generated MCP /
//! host-JS / CLI strings, executable misuse hints, and a real stdio MCP round
//! trip for every tool.

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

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
    // Six interactive sessions: the recent default limit of 5 is observable.
    for index in 1..=6 {
        let id = format!("{index}1111111-1111-4111-8111-111111111111");
        let body = format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"surface cc needle {index}\"}},\"timestamp\":\"2026-12-07T0{index}:00:00Z\",\"sessionId\":\"{id}\",\"uuid\":\"u{index}\"}}\n"
        );
        env.write(
            &format!("call-surface/cc/proj/session{index}.jsonl"),
            body.as_bytes(),
        );
    }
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

fn run_cli(args: &[&str]) -> Output {
    Command::new(bin()).args(args).output().expect("run CLI")
}

fn run_args(args: &[String]) -> Output {
    Command::new(bin()).args(args).output().expect("run CLI")
}

fn run_json(args: &[&str]) -> (i32, Value) {
    let output = run_cli(args);
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        // Retain the exact shell invocation and the cache root the config
        // names, so a flake report carries the paths needed to reproduce it
        // (`W1-F29` call_surface diagnostics: never retry blindly, always
        // keep the failing command and its cache).
        let config = args
            .iter()
            .zip(args.iter().skip(1))
            .find(|(flag, _)| (*flag).as_bytes() == b"--config")
            .map(|(_, path)| std::path::PathBuf::from(path));
        let cache = config.as_deref().and_then(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()?
                .get("cache_root")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
        panic!(
            "stdout is not JSON ({error}) for args {args:?}\nconfig: {}\ncache_root: {}\nstdout: {}\nstderr: {}",
            config
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<no --config arg>".into()),
            cache.as_deref().unwrap_or("<config unreadable>"),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().expect("exit code"), value)
}

fn parse_json(output: Output) -> (i32, Value) {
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

fn surface() -> Value {
    let (code, value) = run_json(&["surface", "--json"]);
    assert_eq!(code, 0);
    value
}

fn row<'a>(surface: &'a Value, tool: &str) -> &'a Value {
    surface["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["tool"] == json!(tool))
        .unwrap_or_else(|| panic!("surface missing {tool}"))
}

/// Pull the `corrected request: {...}` JSON out of a readable hint.
fn corrected_request(message: &str) -> Value {
    let marker = "; corrected request: ";
    let start = message
        .find(marker)
        .unwrap_or_else(|| panic!("no corrected request in {message:?}"))
        + marker.len();
    let rest = &message[start..];
    let end = rest
        .find("; run `agent-memory surface")
        .unwrap_or(rest.len());
    serde_json::from_str(&rest[..end])
        .unwrap_or_else(|err| panic!("corrected request is not JSON: {err}: {:?}", &rest[..end]))
}

fn substitute(
    token: &str,
    config: &Path,
    learning: &Path,
    reference: Option<&Value>,
    task_id: &str,
) -> String {
    token
        .replace("<recall.json>", &config.to_string_lossy())
        .replace("<learning-root>", &learning.to_string_lossy())
        .replace("<task_id>", task_id)
        .replace(
            "<ref>",
            &reference
                .map(|value| serde_json::to_string(value).unwrap())
                .unwrap_or_default(),
        )
}

fn body_limit(row: &Value) -> &Value {
    &row["properties"]["budget"]["properties"]["max_bytes_per_source"]
}

fn sh_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn posix_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn ps_single(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\'', "''")
        .replace('‘', "‘‘")
        .replace('’', "’’")
}

fn python_exe() -> PathBuf {
    for candidate in [
        r"C:\Program Files\Python313\python.exe",
        r"C:\Program Files\Python312\python.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return path;
        }
    }
    if let Ok(output) = Command::new("where").arg("python").output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let line = line.trim();
            if line.to_ascii_lowercase().contains("windowsapps") {
                continue;
            }
            let path = PathBuf::from(line);
            if path.is_file() {
                return path;
            }
        }
    }
    PathBuf::from("python")
}

fn python_echo_script(env: &support::TestEnv) -> PathBuf {
    env.write(
        "echo-argv.py",
        b"import sys, json\nprint(json.dumps(sys.argv[1:]))\n",
    )
}

fn echoed_argv(output: &Output) -> Vec<String> {
    assert!(
        output.status.success(),
        "native echo failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "native echo is not JSON: {error}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// Launch a real native process through the PowerShell 5.1 `--%` form and
/// assert the argv it received is the authoritative `command_args`.
#[cfg(windows)]
fn assert_native_ps51(env: &support::TestEnv, command: &str, expected: &[String]) {
    let python = python_exe();
    let echo = python_echo_script(env);
    let rest = command
        .strip_prefix("agent-memory --%")
        .unwrap_or_else(|| panic!("not a PS 5.1 stop-parsing form: {command}"));
    let script = format!(
        "& \"{}\" --% \"{}\"{}",
        python.display(),
        echo.display(),
        rest
    );
    let output = run_powershell_with_env(&script, "C:", env.saved_env());
    assert_eq!(echoed_argv(&output), expected, "{script}");
}

#[cfg(windows)]
fn assert_native_pwsh(env: &support::TestEnv, command: &str, expected: &[String]) {
    let python = python_exe();
    let echo = python_echo_script(env);
    let rest = command
        .strip_prefix("agent-memory")
        .unwrap_or_else(|| panic!("not a PowerShell form: {command}"));
    let script = format!("& \"{}\" '{}'{}", python.display(), ps_single(&echo), rest);
    if let Some(output) = run_pwsh_with_env(&script, "C:", env.saved_env()) {
        assert_eq!(echoed_argv(&output), expected, "{script}");
    } else {
        eprintln!("pwsh 7 not installed; PS 7 argv check skipped");
    }
}

#[cfg(windows)]
fn assert_native_bash(env: &support::TestEnv, command: &str, expected: &[String]) {
    let python = python_exe();
    let echo = python_echo_script(env);
    let rest = command
        .strip_prefix("agent-memory")
        .unwrap_or_else(|| panic!("not a sh form: {command}"));
    let script = format!(
        "{} {} {}",
        sh_quote(&posix_path(&python)),
        sh_quote(&posix_path(&echo)),
        rest
    );
    let output = run_bash_with_env(&script, env.saved_env());
    assert_eq!(echoed_argv(&output), expected, "{script}");
}

// TestEnv strips PATHEXT. Without .EXE, Windows PowerShell may hand the
// file to the shell and exit before the writer finishes. Require the index
// result itself so a detached launch cannot pass as a completed command.
#[cfg(windows)]
fn index_command_succeeded(output: &Output) -> bool {
    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(report) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let source = &report["sources"][0];
    output.status.success()
        && report["ok"] == true
        && report["sources"].as_array().is_some_and(|s| s.len() == 1)
        && source["source_id"] == "cc"
        && matches!(
            source["status"].as_str(),
            Some("built" | "updated" | "unchanged")
        )
        && source["rows"].as_u64().is_some_and(|rows| rows > 0)
}

#[cfg(windows)]
fn run_powershell(script: &str, drive: &str) -> Output {
    Command::new("powershell")
        .env("SystemDrive", drive)
        .env("PATHEXT", ".COM;.EXE;.BAT;.CMD")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .expect("run powershell")
}

/// PowerShell 7 when installed; the matrix runs it alongside Windows
/// PowerShell 5.1 so a smart-quote fix cannot regress on either tokenizer.
#[cfg(windows)]
fn run_pwsh(script: &str, drive: &str) -> Option<Output> {
    Command::new("pwsh")
        .env("SystemDrive", drive)
        .env("PATHEXT", ".COM;.EXE;.BAT;.CMD")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .ok()
}

/// `bash` on PATH may be the WSL stub (`System32\bash.exe`); the audit's Git
/// Bash is a different binary. Pick the first non-WSL match from `where`.
#[cfg(windows)]
fn git_bash() -> PathBuf {
    static BASH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BASH.get_or_init(|| {
        if let Ok(output) = Command::new("where").arg("bash").output() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let line = line.trim();
                let lower = line.to_ascii_lowercase();
                if lower.contains("\\system32\\") || lower.contains("windowsapps") {
                    continue;
                }
                if Path::new(line).is_file() {
                    return PathBuf::from(line);
                }
            }
        }
        for candidate in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ] {
            if Path::new(candidate).is_file() {
                return PathBuf::from(candidate);
            }
        }
        panic!("Git Bash not found");
    })
    .clone()
}

#[cfg(windows)]
fn run_bash(script: &str) -> Output {
    Command::new(git_bash())
        .args(["-c", script])
        .output()
        .expect("run bash")
}

/// The native-echo children run with the ambient environment captured before
/// `TestEnv` cleared it: PowerShell 5.1 otherwise starts but does not pass a
/// native process's stdout through.
#[cfg(windows)]
fn run_powershell_with_env(script: &str, drive: &str, saved: &BTreeMap<String, String>) -> Output {
    Command::new("powershell")
        .env_clear()
        .envs(
            saved
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .env("SystemDrive", drive)
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .expect("run powershell")
}

#[cfg(windows)]
fn run_pwsh_with_env(
    script: &str,
    drive: &str,
    saved: &BTreeMap<String, String>,
) -> Option<Output> {
    Command::new("pwsh")
        .env_clear()
        .envs(
            saved
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .env("SystemDrive", drive)
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .ok()
}

#[cfg(windows)]
fn run_bash_with_env(script: &str, saved: &BTreeMap<String, String>) -> Output {
    Command::new(git_bash())
        .env_clear()
        .envs(
            saved
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .args(["-c", script])
        .output()
        .expect("run bash")
}

/// A minimal OpenCode source that `index` can build, for the `index-health`
/// repair branches.
fn opencode_fixture(env: &support::TestEnv) -> (PathBuf, PathBuf) {
    let root = env.root("call-surface-oc");
    let db = root.join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_part (
             message_id TEXT NOT NULL, session_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
             time_created INTEGER, time_updated INTEGER, data TEXT,
             PRIMARY KEY (message_id, session_id, ordinal, type)
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
         VALUES ('ses_r3', 'Health repair', 'C:/work', 1000, 5000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
         VALUES ('sm-r3', 'ses_r3', 1, 'user', 1100, ?1)",
        params![json!({"text": "healthneedle"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
         VALUES ('sm-r3', 'ses_r3', 0, 'text', NULL, 1200, 1200, ?1)",
        params![json!({"type": "text", "text": "healthanswer"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let cache = env.path().join("call-surface-oc-cache");
    let config = env.write_json(
        "call-surface-oc.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", &root)],
            "source_order": ["oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "cache_root": cache.to_string_lossy(),
            "telemetry": {"enabled": false},
            "freshness": {"min_kind_rows": 1, "established_days": 0},
        }),
    );
    (config, cache)
}

fn build_opencode_index(config: &Path) {
    let config = config.to_string_lossy().to_string();
    let output = run_cli(&["index", "--config", &config, "--source", "oc"]);
    assert!(
        output.status.success(),
        "index failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn index_health(config: &Path) -> (i32, Value) {
    let config = config.to_string_lossy().to_string();
    run_json(&[
        "index-health",
        "--config",
        &config,
        "--source",
        "oc",
        "--json",
    ])
}

fn command_args(value: &Value) -> Vec<String> {
    value["command_args"]
        .as_array()
        .unwrap_or_else(|| panic!("no command_args in {value}"))
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn surface_exports_full_constraints_from_the_live_schema() {
    let surface = surface();
    assert_eq!(surface["schema"], json!("agent-memory/call-surface@1"));
    assert_eq!(surface["contract_version"], json!(4));
    assert_eq!(surface["name_layers"]["mcp_wire"], json!("<tool>"));
    assert_eq!(
        surface["name_layers"]["host_registered"],
        json!("mcp__agent-memory__<tool>")
    );
    assert_eq!(
        surface["name_layers"]["host_js"],
        json!("tools[\"agent-memory\"].<tool>")
    );
    assert!(surface["name_layers"]["host_bare"]
        .as_str()
        .unwrap()
        .contains("host-layer"));

    let recent = row(&surface, "memory_recent");
    assert_eq!(
        recent["properties"]["limit"],
        json!({"type": "integer", "minimum": 1, "maximum": 20, "default": 5})
    );
    assert_eq!(
        recent["properties"]["session_kinds"]["default"],
        json!(["interactive"])
    );
    assert_eq!(
        recent["fixes"]["limit_out_of_range_25"],
        json!(
            "limit must be between 1 and 20 (default 5); got 25; retry with {\"limit\":20}; run `agent-memory surface --json` for the schema"
        )
    );
    // The complete inputSchema travels with every row, not only properties.
    assert_eq!(recent["type"], json!("object"));
    assert_eq!(recent["additionalProperties"], json!(false));
    assert_eq!(recent["input_schema"]["type"], json!("object"));
    assert_eq!(recent["input_schema"]["additionalProperties"], json!(false));
    assert_eq!(recent["input_schema"]["properties"], recent["properties"]);

    let qualified = row(&surface, "memory_qualified");
    assert_eq!(
        qualified["properties"]["state"]["enum"],
        json!(["rejected", "deferred", "cleared"])
    );
    assert_eq!(qualified["properties"]["limit"]["default"], json!(50));

    let search = row(&surface, "memory_search");
    assert_eq!(search["properties"]["limit"]["default"], json!(10));
    assert_eq!(search["properties"]["snippet_bytes"]["default"], json!(400));
    assert_eq!(
        body_limit(search),
        &json!({"type": "integer", "minimum": 8192, "maximum": 1073741824, "default": 33554432})
    );

    let read = row(&surface, "memory_read");
    assert_eq!(read["properties"]["context_before"]["default"], json!(0));
    assert_eq!(read["properties"]["max_bytes"]["default"], json!(8192));
    assert!(read["fixes"]["missing_ref"]
        .as_str()
        .unwrap()
        .contains("memory_search"));
}

#[test]
fn surface_lists_every_tool_in_all_three_forms() {
    let surface = surface();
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
        assert_eq!(tool["mcp_wire"], json!(name));
        assert_eq!(tool["mcp"], json!(format!("mcp__agent-memory__{name}")));
        assert_eq!(
            tool["mcp_registered"],
            json!(format!("mcp__agent-memory__{name}"))
        );
        assert_eq!(
            tool["host_js"],
            json!(format!("tools[\"agent-memory\"].{name}"))
        );
        assert_eq!(tool["type"], json!("object"));
        assert_eq!(tool["additionalProperties"], json!(false));
        assert!(tool["input_schema"].is_object());
        assert!(tool["cli"].as_str().unwrap().starts_with("agent-memory "));
        assert!(tool["cli_example"]
            .as_str()
            .unwrap()
            .starts_with("agent-memory "));
        assert!(tool["cli_args"].is_array());
        assert!(tool["required"].is_array());
        assert!(tool["optional"].is_array());
        assert!(tool["properties"].is_object());
        assert!(tool["output_keys"].is_array());
        assert!(tool["fixes"].is_object());
    }
}

#[test]
fn surface_properties_match_the_live_mcp_schema_exactly() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let mut mcp = McpSession::start(&fixture.config);
    let list = mcp.request("tools/list", json!({}));
    let live = list["result"]["tools"].as_array().unwrap();
    let surface = surface();
    let rows = surface["tools"].as_array().unwrap();
    assert_eq!(live.len(), rows.len());
    for tool in live {
        let name = tool["name"].as_str().unwrap();
        let row = row(&surface, name);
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
        // Deep comparison: enum / minimum / maximum / default / items.enum and
        // any future constraint must survive the surface projection.
        assert_eq!(
            row["properties"], schema["properties"],
            "{name} properties differ from the live inputSchema"
        );
        // The complete inputSchema, including top-level type/additionalProperties.
        assert_eq!(
            row["input_schema"], *schema,
            "{name} input_schema differs from the live inputSchema"
        );
        assert_eq!(row["type"], schema["type"], "{name} type");
        assert_eq!(
            row["additionalProperties"], schema["additionalProperties"],
            "{name} additionalProperties"
        );
    }
}

#[test]
fn every_tool_accepts_a_legal_sample_and_rejects_an_illegal_one() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();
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
    let expected_ref = row(&surface, "memory_read")["fixes"]["missing_ref_with_session_id"]
        .as_str()
        .unwrap();
    assert!(
        mcp_error_message(&missing_ref).contains(expected_ref),
        "{missing_ref}"
    );

    let unknown_key = mcp.call("memory_recent", json!({"items": 1}));
    assert_eq!(unknown_key["error"]["code"], json!(-32602), "{unknown_key}");
    assert!(mcp_error_message(&unknown_key).contains("allowed keys"));

    let limit_25 = mcp.call("memory_recent", json!({"limit": 25}));
    assert_eq!(limit_25["error"]["code"], json!(-32602), "{limit_25}");
    let expected_limit = row(&surface, "memory_recent")["fixes"]["limit_out_of_range_25"]
        .as_str()
        .unwrap();
    assert!(
        mcp_error_message(&limit_25).contains(expected_limit),
        "{limit_25}"
    );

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
fn task_tools_enforce_their_published_fields_and_bounds() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();
    let mut mcp = McpSession::start(&fixture.config);

    for name in ["tasks_list", "tasks_show"] {
        let schema = &row(&surface, name)["input_schema"];
        let properties = &schema["properties"];
        let base = json!({"opencode_active_json": {"data": {}}});
        let response = mcp.call(name, base.clone());
        let mut args = base;
        if properties.get("task_id").is_some() {
            assert_eq!(response["error"]["code"], -32602);
            args["task_id"] = json!("absent");
        } else {
            assert_eq!(
                response["result"]["structuredContent"]["heartbeat_window_seconds"],
                properties["heartbeat_window_seconds"]["default"]
            );
            args["task_id"] = json!("ignored");
            assert_eq!(mcp.call(name, args.clone())["error"]["code"], -32602);
            args.as_object_mut().unwrap().remove("task_id");
        }

        for key in ["ocsr_tail", "heartbeat_window_seconds"] {
            let min = properties[key]["minimum"].as_u64().unwrap();
            let mut cases = vec![
                (json!(min), true),
                (json!(min - 1), false),
                (json!(1.5), false),
                (json!("1"), false),
            ];
            if let Some(max) = properties[key]["maximum"].as_u64() {
                cases.extend([(json!(max), true), (json!(max + 1), false)]);
            }
            for (value, valid) in cases {
                let mut request = args.clone();
                request[key] = value;
                let response = mcp.call(name, request.clone());
                if valid {
                    assert_eq!(
                        response["result"]["isError"], false,
                        "{name} {request}: {response}"
                    );
                } else {
                    assert_eq!(
                        response["error"]["code"], -32602,
                        "{name} {request}: {response}"
                    );
                    assert_eq!(response["error"]["data"]["code"], "INVALID_PARAM");
                }
            }
        }
        // TasksRequest represents epoch seconds as i64. Reject unsigned
        // overflow on both operations before projecting a task state.
        assert_eq!(properties["now"]["type"], "integer");
        for stamp in [i64::MIN, -1, 0, i64::MAX] {
            let mut request = args.clone();
            request["now"] = json!(stamp);
            let response = mcp.call(name, request);
            assert_eq!(response["result"]["isError"], false, "{response}");
            if name == "tasks_list" {
                assert_eq!(response["result"]["structuredContent"]["now"], stamp);
            }
        }
        for bad in [
            json!(i64::MAX as u64 + 1),
            json!(u64::MAX),
            json!(0.5),
            json!("1"),
        ] {
            let mut request = args.clone();
            request["now"] = bad;
            assert_eq!(mcp.call(name, request)["error"]["code"], -32602);
        }
        for value in [json!([]), json!(null), json!(1)] {
            args["opencode_active_json"] = value;
            assert_eq!(mcp.call(name, args.clone())["error"]["code"], -32602);
        }
    }
}

#[test]
fn qualification_limits_use_the_tool_error_envelope() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();
    let limit = &row(&surface, "memory_qualified")["properties"]["limit"];
    let min = limit["minimum"].as_u64().unwrap();
    let max = limit["maximum"].as_u64().unwrap();
    let mut mcp = McpSession::start(&fixture.config);
    for value in [min, limit["default"].as_u64().unwrap(), max] {
        let response = mcp.call("memory_qualified", json!({"limit": value}));
        assert_eq!(response["result"]["isError"], false, "{response}");
    }
    for value in [min - 1, max + 1] {
        let response = mcp.call("memory_qualified", json!({"limit": value}));
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"],
            "INVALID_USAGE"
        );
    }
}

#[test]
fn unknown_source_and_unknown_key_hints_are_executable() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();

    // Unknown source: the hint carries a corrected request that really works.
    let (_, unknown_source) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["no_such_source"]}),
    );
    let message = error_message(&unknown_source);
    assert!(message.contains("configured sources"), "{unknown_source}");
    assert!(message.contains("dev"), "{unknown_source}");
    let corrected = corrected_request(message);
    assert_eq!(corrected["sources"], json!(["dev", "cc"]), "{corrected}");
    let (code, retried) = run_request("memory_search", &fixture.config, corrected);
    assert_eq!(code, 0, "{retried}");
    assert_eq!(retried["errors"], json!([]), "{retried}");

    // Unknown key: the corrected document drops the typo and runs.
    let (_, unknown_key) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "items": 1}),
    );
    let message = error_message(&unknown_key);
    assert!(message.contains("allowed keys"), "{unknown_key}");
    assert!(
        message.contains("allowed keys: query, sources"),
        "{unknown_key}"
    );
    let corrected = corrected_request(message);
    assert!(corrected.get("items").is_none(), "{corrected}");
    let (code, retried) = run_request("memory_search", &fixture.config, corrected);
    assert_eq!(code, 0, "{retried}");
    assert_eq!(retried["errors"], json!([]), "{retried}");

    // The read hint and the surface fix are one string, not two copies.
    let expected = row(&surface, "memory_read")["fixes"]["missing_ref_with_session_id"]
        .as_str()
        .unwrap();
    let (_, read_missing) = run_request(
        "memory_read",
        &fixture.config,
        json!({"session_id": "ses-x"}),
    );
    assert_eq!(read_missing["detail"]["hint"], json!(expected));
}

#[test]
fn index_required_hint_is_executable_with_the_real_config() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let config = fixture.config.to_string_lossy().to_string();

    let (_, response) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["cc"], "order": "newest"}),
    );
    let status = &response["source_status"][0];
    assert_eq!(status["code"], json!("INDEX_REQUIRED"), "{response}");
    let detail = &status["detail"]["exact"];
    let hint = detail["hint"].as_str().unwrap();
    assert!(hint.contains("--config"), "{hint}");
    assert!(
        hint.contains(&config),
        "the hint must use the real config: {hint}"
    );
    assert!(hint.contains("--source cc"), "{hint}");

    let args: Vec<String> = detail["command_args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    assert_eq!(args[0], "index");
    assert!(args.contains(&"--config".to_string()));
    assert!(args.contains(&config));
    let output = run_args(&args);
    assert!(
        output.status.success(),
        "hinted index command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The original request now answers from the index instead of asking to
    // build it again.
    let (code, retried) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["cc"], "order": "newest"}),
    );
    assert_eq!(code, 0, "{retried}");
    assert_ne!(
        retried["source_status"][0]["code"],
        json!("INDEX_REQUIRED"),
        "{retried}"
    );
    assert!(
        !retried["results"].as_array().unwrap().is_empty(),
        "{retried}"
    );
}

#[test]
fn recent_limit_default_is_five_and_25_is_rejected() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();

    let (code, response) = run_request("memory_recent", &fixture.config, json!({}));
    assert_eq!(code, 0, "{response}");
    assert_eq!(
        response["sessions"].as_array().unwrap().len(),
        5,
        "the documented default limit is 5: {response}"
    );

    let expected = row(&surface, "memory_recent")["fixes"]["limit_out_of_range_25"]
        .as_str()
        .unwrap();
    let (code, rejected) = run_request("memory_recent", &fixture.config, json!({"limit": 25}));
    assert_eq!(code, 2, "{rejected}");
    assert_eq!(error_message(&rejected), expected, "{rejected}");
}

#[test]
fn budget_byte_boundary_matches_the_schema() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();
    let limit = body_limit(row(&surface, "memory_search"));
    assert_eq!(limit["minimum"], json!(8192));
    assert_eq!(limit["maximum"], json!(1073741824));

    let (code, rejected) = run_request(
        "memory_search",
        &fixture.config,
        json!({
            "query": "surface",
            "sources": ["dev"],
            "budget": {"max_bytes_per_source": 8191}
        }),
    );
    assert_eq!(code, 2, "{rejected}");
    assert_eq!(
        rejected["errors"][0]["code"],
        json!("INVALID_REQUEST"),
        "{rejected}"
    );
    assert!(error_message(&rejected).contains("8192"), "{rejected}");

    let (code, accepted) = run_request(
        "memory_search",
        &fixture.config,
        json!({
            "query": "surface",
            "sources": ["dev"],
            "budget": {"max_bytes_per_source": 8192}
        }),
    );
    assert_eq!(code, 0, "{accepted}");
    assert_eq!(accepted["errors"], json!([]), "{accepted}");
}

#[test]
fn surface_examples_are_executable_in_the_sandbox() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let surface = surface();
    let learning = fixture.learning.to_string_lossy().to_string();

    // A real task so the tasks_show example answers with task=…, not a usage
    // error.
    let created = run_cli(&[
        "learning",
        "task",
        "create",
        "--root",
        &learning,
        "--claim",
        "call surface executable example",
        "--actor",
        "test:agent",
    ]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let (_, created) = parse_json(created);
    let task_id = created["candidate_id"].as_str().unwrap().to_string();

    // The read example needs a reference from the same surface's search example.
    let search_args = row(&surface, "memory_search")["cli_args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| {
            substitute(
                value.as_str().unwrap(),
                &fixture.config,
                &fixture.learning,
                None,
                &task_id,
            )
        })
        .collect::<Vec<_>>();
    let (code, searched) = parse_json(run_args(&search_args));
    assert_eq!(code, 0, "{searched}");
    let reference = searched["results"][0]["ref"].clone();
    assert!(!reference.is_null(), "{searched}");

    for tool in surface["tools"].as_array().unwrap() {
        let name = tool["tool"].as_str().unwrap();
        let args: Vec<String> = tool["cli_args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| {
                substitute(
                    value.as_str().unwrap(),
                    &fixture.config,
                    &fixture.learning,
                    Some(&reference),
                    &task_id,
                )
            })
            .collect();
        let output = run_args(&args);
        assert!(
            output.status.success(),
            "{name} example failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let (_, value) = parse_json(output);
        assert!(value.is_object(), "{name} example did not print an object");
    }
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
    let surface = surface();
    let mut mcp = McpSession::start(&fixture.config);
    let response = mcp.call("tools.memory_recent", json!({}));
    assert_eq!(response["error"]["code"], json!(-32601), "{response}");
    let message = mcp_error_message(&response);
    let expected = row(&surface, "memory_recent");
    assert!(
        message.contains(expected["host_js"].as_str().unwrap()),
        "{message}"
    );
    assert!(
        message.contains(expected["mcp_registered"].as_str().unwrap()),
        "{message}"
    );
    assert!(
        message.contains(&format!("`{}`", expected["mcp_wire"].as_str().unwrap())),
        "{message}"
    );
    assert!(message.contains("bare wire name"), "{message}");
    assert!(
        message.contains(surface["name_layers"]["host_bare"].as_str().unwrap()),
        "{message}"
    );
    assert!(message.contains("available tools"), "{message}");
    assert!(message.contains("surface --json"), "{message}");
}

#[test]
fn the_registered_name_is_not_the_stdio_wire_name() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let mut mcp = McpSession::start(&fixture.config);
    // `tools/list` returns the bare name; the host-registered form is rejected.
    let list = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"memory_recent"));
    let registered = mcp.call("mcp__agent-memory__memory_recent", json!({}));
    assert_eq!(registered["error"]["code"], json!(-32601), "{registered}");
    let message = mcp_error_message(&registered);
    assert!(message.contains("bare wire name"), "{message}");
    assert!(message.contains("memory_recent"), "{message}");
    let wire = mcp.call("memory_recent", json!({}));
    assert!(wire.get("error").is_none(), "{wire}");
}

#[test]
fn deleted_constraint_disappears_from_the_hint() {
    // The audit experiment: remove `maximum` from the schema; the rendered hint
    // must not repeat the old 1..=20 range or a stale retry value.
    let without_max = json!({"type": "integer", "minimum": 1, "default": 5});
    let message = agent_memory::call_surface::recent_limit_message_for(&without_max, Some(25));
    assert!(!message.contains("20"), "{message}");
    assert!(!message.contains("1..=20"), "{message}");
    assert!(!message.contains("retry with"), "{message}");
    assert!(message.contains("at least 1"), "{message}");
    assert!(message.contains("default 5"), "{message}");

    // And with the live schema the bound is present exactly once.
    let live = row(&surface(), "memory_recent")["properties"]["limit"].clone();
    let live_message = agent_memory::call_surface::recent_limit_message_for(&live, Some(25));
    assert!(live_message.contains("between 1 and 20"), "{live_message}");
}

#[test]
fn quoted_config_path_hint_is_executable_in_both_shells() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let quoted_dir = env.path().join("O'Brien dir");
    std::fs::create_dir_all(&quoted_dir).unwrap();
    let quoted_config = quoted_dir.join("O'Brien config.json");
    std::fs::copy(&fixture.config, &quoted_config).unwrap();
    let expected = quoted_config.to_string_lossy().to_string();

    let (_, response) = run_request(
        "memory_search",
        &quoted_config,
        json!({"query": "surface", "sources": ["cc"], "order": "newest"}),
    );
    let status = &response["source_status"][0];
    assert_eq!(status["code"], json!("INDEX_REQUIRED"), "{response}");
    let detail = &status["detail"]["exact"];
    let args = command_args(detail);
    assert_eq!(args[2], expected, "{args:?}");

    let command_ps = detail["command_ps"].as_str().unwrap();
    let command_pwsh = detail["command_pwsh"].as_str().unwrap();
    let command_sh = detail["command_sh"].as_str().unwrap();
    assert!(command_ps.starts_with("agent-memory --% "), "{command_ps}");
    assert!(command_ps.contains("O'Brien config.json"), "{command_ps}");
    assert!(
        command_pwsh.contains("O''Brien config.json"),
        "{command_pwsh}"
    );
    assert!(
        command_sh.contains("O'\\''Brien config.json"),
        "{command_sh}"
    );

    let output = run_args(&args);
    assert!(
        output.status.success(),
        "command_args failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    #[cfg(windows)]
    {
        assert_native_ps51(&env, command_ps, &args);
        assert_native_pwsh(&env, command_pwsh, &args);
        assert_native_bash(&env, command_sh, &args);

        // Keep the cache shared and give each shell a new, unique index entry.
        // A previous successful command cannot answer the next probe.
        let add_probe = |index: u8| {
            let record = json!({
                "type": "user",
                "message": {"role": "user", "content": format!("shellprobe{index}token")},
                "timestamp": format!("2026-12-07T0{index}:00:00Z"),
                "sessionId": format!("{index}1111111-1111-4111-8111-111111111111"),
                "uuid": format!("u{index}")
            });
            env.write(
                &format!("call-surface/cc/proj/session{index}.jsonl"),
                format!("{record}\n").as_bytes(),
            );
        };
        let check_probe = |index: u8| {
            let (code, reply) = run_request(
                "memory_search",
                &quoted_config,
                json!({"query": format!("shellprobe{index}token"), "sources": ["cc"], "order": "newest"}),
            );
            assert_eq!(code, 0, "{reply}");
            assert_eq!(reply["results"].as_array().unwrap().len(), 1, "{reply}");
        };

        let drive = quoted_config
            .to_string_lossy()
            .chars()
            .next()
            .map(|ch| format!("{ch}:"))
            .unwrap_or_else(|| "C:".to_string());

        let rest = command_ps.strip_prefix("agent-memory --%").unwrap();
        let script = format!("& \"{}\" --%{}", bin(), rest);
        add_probe(7);
        let output = run_powershell(&script, &drive);
        assert!(
            index_command_succeeded(&output),
            "real PS 5.1 run failed for {script}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        check_probe(7);

        let rest = command_pwsh.strip_prefix("agent-memory").unwrap();
        let script = format!("& \"{}\"{}", bin(), rest);
        add_probe(8);
        if let Some(output) = run_pwsh(&script, &drive) {
            assert!(
                index_command_succeeded(&output),
                "real PS 7 run failed for {script}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            check_probe(8);
        }

        let rest = command_sh.strip_prefix("agent-memory").unwrap();
        let script = format!("{} {}", sh_quote(&posix_path(Path::new(bin()))), rest);
        add_probe(9);
        let output = run_bash(&script);
        assert!(
            index_command_succeeded(&output),
            "bash failed for {script}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        check_probe(9);
    }
}

#[test]
fn index_health_repair_hint_carries_config_and_runs() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let hint = agent_memory::call_surface::index_repair_hint(
        Some(&fixture.config),
        "cc",
        true,
        Some("schema_version is stale"),
    );
    let config = fixture.config.to_string_lossy().to_string();
    assert!(hint.hint.contains("--config"), "{}", hint.hint);
    assert!(hint.hint.contains(&config), "{}", hint.hint);
    assert!(hint.hint.contains("--source cc"), "{}", hint.hint);
    assert!(hint.hint.contains("--rebuild"), "{}", hint.hint);
    assert!(hint.command_args.contains(&"--config".to_string()));
    assert!(hint.command_args.contains(&config));
    assert!(
        hint.command_ps.as_deref().unwrap().contains(&config),
        "{:?}",
        hint.command_ps
    );
    assert!(hint.command_sh.contains(&config), "{}", hint.command_sh);
    assert_eq!(hint.command, hint.command_pwsh);
    let output = run_args(&hint.command_args);
    assert!(
        output.status.success(),
        "repair command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn index_health_metadata_unavailable_hint_is_executable() {
    let env = support::TestEnv::new();
    let (config, cache) = opencode_fixture(&env);
    build_opencode_index(&config);

    // The audit's "remove doc_keys" case: the old layout hits
    // metadata_unavailable and must still yield a complete repair command.
    let index = agent_memory::recall::fulltext::index_path(&cache, "oc");
    let conn = Connection::open(&index).unwrap();
    conn.execute("DROP TABLE doc_keys", []).unwrap();
    drop(conn);

    let (code, value) = index_health(&config);
    assert_eq!(code, 8, "{value}");
    assert_eq!(value["status"], json!("metadata_unavailable"), "{value}");
    assert!(
        value["hint"].as_str().unwrap().contains("--config"),
        "{value}"
    );
    assert!(value["command_ps"].is_string(), "{value}");
    assert!(value["command_sh"].is_string(), "{value}");
    let args = command_args(&value);
    assert!(args.contains(&"--config".to_string()), "{args:?}");
    assert!(args.contains(&"--source".to_string()), "{args:?}");
    let output = run_args(&args);
    assert!(
        output.status.success(),
        "metadata_unavailable repair failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, after) = index_health(&config);
    assert_ne!(
        after["status"],
        json!("metadata_unavailable"),
        "index-health still broken after the hinted repair: {after}"
    );
}

#[test]
fn index_health_schema_stale_hint_is_executable() {
    let env = support::TestEnv::new();
    let (config, cache) = opencode_fixture(&env);
    build_opencode_index(&config);

    let index = agent_memory::recall::fulltext::index_path(&cache, "oc");
    let conn = Connection::open(&index).unwrap();
    conn.execute("UPDATE meta SET value='1' WHERE key='schema_version'", [])
        .unwrap();
    drop(conn);

    let (code, value) = index_health(&config);
    assert_eq!(code, 8, "{value}");
    assert_eq!(value["status"], json!("schema_stale"), "{value}");
    assert!(
        value["hint"].as_str().unwrap().contains("--config"),
        "{value}"
    );
    assert!(value["command_ps"].is_string(), "{value}");
    assert!(value["command_sh"].is_string(), "{value}");
    let args = command_args(&value);
    assert!(args.contains(&"--rebuild".to_string()), "{args:?}");
    let output = run_args(&args);
    assert!(
        output.status.success(),
        "schema_stale repair failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, after) = index_health(&config);
    assert_ne!(
        after["status"],
        json!("schema_stale"),
        "index-health still stale after the hinted repair: {after}"
    );
}

#[test]
fn index_health_corrupt_index_hint_quarantines_and_rebuilds() {
    let env = support::TestEnv::new();
    let (config, cache) = opencode_fixture(&env);
    build_opencode_index(&config);

    // Replace the cache with bytes SQLite cannot open ("file is not a
    // database"). The hinted repair must move it aside and recreate it.
    let index = agent_memory::recall::fulltext::index_path(&cache, "oc");
    std::fs::write(&index, b"this is not a sqlite database").unwrap();

    let (code, value) = index_health(&config);
    assert_eq!(code, 3, "{value}");
    assert_eq!(value["status"], json!("index_unreadable"), "{value}");
    let hint = value["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("--config"), "{value}");
    assert!(hint.contains("--source oc"), "{value}");
    assert!(hint.contains("--rebuild"), "{value}");
    let args = command_args(&value);
    assert!(args.contains(&"--config".to_string()), "{args:?}");
    assert!(args.contains(&"--source".to_string()), "{args:?}");
    assert!(args.contains(&"--rebuild".to_string()), "{args:?}");

    let output = run_args(&args);
    assert!(
        output.status.success(),
        "corrupt-index repair failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, after) = index_health(&config);
    assert_eq!(after["status"], json!("ok"), "{after}");
    let name = index.file_name().unwrap().to_string_lossy().to_string();
    let prefix = format!("{name}.corrupt-");
    let quarantined = std::fs::read_dir(index.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with(&prefix));
    assert!(
        quarantined,
        "the corrupt cache must be preserved aside: {after}"
    );
}

#[test]
fn deleted_enum_disappears_from_the_hint() {
    // The audit experiment: when the schema enum is gone, the hint must not
    // list the removed values from a constant table.
    let mode = agent_memory::call_surface::enum_values("memory_search", "mode");
    assert!(mode.contains(&"legacy".to_string()), "{mode:?}");
    let live = agent_memory::call_surface::enum_message("mode", &mode);
    assert!(live.contains("legacy"), "{live}");
    let empty = agent_memory::call_surface::enum_message("mode", &[]);
    for value in ["auto", "exact", "hybrid", "legacy"] {
        assert!(!empty.contains(value), "{empty}");
    }
    assert!(empty.contains("surface --json"), "{empty}");

    for (tool, key, values) in [
        (
            "memory_qualified",
            "state",
            vec!["rejected", "deferred", "cleared"],
        ),
        ("memory_read", "context", vec!["turn"]),
        (
            "memory_search",
            "roles",
            vec!["user", "assistant", "tool", "doc", "system", "synthetic"],
        ),
        (
            "memory_recent",
            "session_kinds",
            vec!["interactive", "worker", "unknown"],
        ),
    ] {
        let live = agent_memory::call_surface::enum_values(tool, key);
        assert_eq!(live, values, "{tool}.{key}");
        let empty = agent_memory::call_surface::enum_message(key, &[]);
        for value in values {
            assert!(!empty.contains(value), "{empty}");
        }
        assert!(empty.contains("surface --json"), "{empty}");
    }
}

#[test]
fn runtime_enum_errors_equal_the_surface_hint() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);

    let (_, mode) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "mode": "bogus"}),
    );
    assert_eq!(
        error_message(&mode),
        agent_memory::call_surface::enum_message(
            "mode",
            &agent_memory::call_surface::enum_values("memory_search", "mode")
        ),
        "{mode}"
    );

    let (_, roles) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "roles": ["bogus"]}),
    );
    assert_eq!(
        error_message(&roles),
        agent_memory::call_surface::enum_message(
            "roles[0]",
            &agent_memory::call_surface::enum_values("memory_search", "roles")
        ),
        "{roles}"
    );

    // `context` is validated after the ref, so use a real hit.
    let (_, search) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["dev"]}),
    );
    let reference = search["results"][0]["ref"].clone();
    let reference = serde_json::to_string(&reference).unwrap();
    let (_, context) = run_json(&[
        "memory_read",
        "--config",
        &fixture.config.to_string_lossy(),
        "--request",
        &format!("{{\"ref\":{reference},\"context\":\"bogus\"}}"),
    ]);
    assert_eq!(
        context["detail"]["message"],
        json!(agent_memory::call_surface::enum_message(
            "context",
            &agent_memory::call_surface::enum_values("memory_read", "context")
        )),
        "{context}"
    );

    let mut mcp = McpSession::start(&fixture.config);
    let state = mcp.call("memory_qualified", json!({"state": "bogus"}));
    assert_eq!(
        state["result"]["structuredContent"]["error"]["message"],
        json!(agent_memory::call_surface::enum_message(
            "state",
            &agent_memory::call_surface::enum_values("memory_qualified", "state")
        )),
        "{state}"
    );
}

#[test]
fn special_source_ids_survive_every_shell() {
    let env = support::TestEnv::new();
    let config = env.path().join("cfg.json");
    // Native argv matrix: ASCII/curly quotes, shell metacharacters,
    // placeholder-looking ids, empty string, CJK and a trailing space.
    for id in [
        "A\"B",
        "A\\\"B",
        "O'Brien",
        "A“B",
        "A”B",
        "A‘B",
        "A’B",
        "<audit>",
        "",
        "中文 源",
        "trail ",
        "audit[1]",
        "a b",
        "#audit",
        "$(cmd)",
        "`audit`",
        "{x}",
        "$x",
        "%x%",
        "!x",
    ] {
        let hint = agent_memory::call_surface::index_required_hint(Some(&config), id, true);
        assert_eq!(hint.command_args[4], id, "{id}");

        #[cfg(windows)]
        {
            // Safe literals get both PowerShell forms and a native byte check;
            // risky literals must have no string form and an argv fallback.
            match (&hint.command_ps, &hint.command_pwsh) {
                (Some(command_ps), Some(command_pwsh)) => {
                    assert!(
                        command_ps.starts_with("agent-memory --% "),
                        "{id}: {command_ps}"
                    );
                    assert_native_ps51(&env, command_ps, &hint.command_args);
                    assert_native_pwsh(&env, command_pwsh, &hint.command_args);
                }
                (None, None) => {
                    assert!(hint.note.is_some(), "{id}: missing argv fallback note");
                }
                _ => panic!("inconsistent PowerShell forms for {id}"),
            }
            assert_native_bash(&env, &hint.command_sh, &hint.command_args);
        }
    }
}

#[test]
fn curly_quote_and_cjk_paths_survive_powershell() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    for (index, name) in [
        "O’Brien config.json",
        "O‘Brien config.json",
        "A“B config.json",
        "A”B config.json",
        "中文 配置$`cfg`.json",
    ]
    .into_iter()
    .enumerate()
    {
        let dir = env.path().join(format!("dir {name}"));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join(name);
        let mut document: Value =
            serde_json::from_slice(&std::fs::read(&fixture.config).unwrap()).unwrap();
        // A fresh cache per copy, or the first iteration's index would make the
        // later ones answer instead of emitting INDEX_REQUIRED.
        document["cache_root"] = json!(env.path().join(format!("cache-{index}")).to_string_lossy());
        std::fs::write(&config, serde_json::to_string(&document).unwrap()).unwrap();
        let expected = config.to_string_lossy().to_string();
        let (_, response) = run_request(
            "memory_search",
            &config,
            json!({"query": "surface", "sources": ["cc"], "order": "newest"}),
        );
        assert_eq!(
            response["source_status"][0]["code"],
            json!("INDEX_REQUIRED"),
            "{response}"
        );
        let detail = &response["source_status"][0]["detail"]["exact"];
        let args: Vec<String> = detail["command_args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        assert_eq!(args[2], expected, "{name}");

        #[cfg(windows)]
        {
            match (
                detail["command_ps"].as_str(),
                detail["command_pwsh"].as_str(),
            ) {
                (Some(command_ps), Some(command_pwsh)) => {
                    assert!(
                        command_ps.starts_with("agent-memory --% "),
                        "PS 5.1 form: {command_ps}"
                    );
                    assert_native_ps51(&env, command_ps, &args);
                    assert_native_pwsh(&env, command_pwsh, &args);

                    let rest = command_ps.strip_prefix("agent-memory --%").unwrap();
                    let script = format!("& \"{}\" --%{}", bin(), rest);
                    let output = run_powershell(&script, "C:");
                    assert!(
                        index_command_succeeded(&output),
                        "{name} real PS 5.1 run failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );

                    let rest = command_pwsh.strip_prefix("agent-memory").unwrap();
                    let script = format!("& \"{}\"{}", bin(), rest);
                    if let Some(output) = run_pwsh(&script, "C:") {
                        assert!(
                            index_command_succeeded(&output),
                            "{name} real PS 7 run failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                }
                (None, None) => {
                    assert!(
                        detail["command_note"].is_string(),
                        "{name}: risky path must carry the argv fallback note: {detail}"
                    );
                    let output = run_args(&args);
                    assert!(
                        output.status.success(),
                        "{name} argv fallback failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                _ => panic!("inconsistent PowerShell forms for {name}"),
            }
            assert_native_bash(&env, detail["command_sh"].as_str().unwrap(), &args);
        }
    }
}

#[test]
fn read_max_bytes_hint_follows_the_schema() {
    let with_max = json!({"type": "integer", "minimum": 1, "maximum": 1048576, "default": 8192});
    let message = agent_memory::call_surface::range_message_for(
        &with_max,
        "memory_read.max_bytes",
        Some("max_bytes"),
        Some(1_048_577),
    );
    assert!(message.contains("1048576"), "{message}");

    let without_max = json!({"type": "integer", "minimum": 1, "default": 8192});
    let message = agent_memory::call_surface::range_message_for(
        &without_max,
        "memory_read.max_bytes",
        Some("max_bytes"),
        Some(1_048_577),
    );
    assert!(!message.contains("1048576"), "{message}");
    assert!(message.contains("at least 1"), "{message}");
    assert!(!message.contains("retry with"), "{message}");

    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let (_, search) = run_request(
        "memory_search",
        &fixture.config,
        json!({"query": "surface", "sources": ["dev"]}),
    );
    let reference = serde_json::to_string(&search["results"][0]["ref"]).unwrap();
    let (_, read) = run_json(&[
        "memory_read",
        "--config",
        &fixture.config.to_string_lossy(),
        "--request",
        &format!("{{\"ref\":{reference},\"max_bytes\":1048577}}"),
    ]);
    assert_eq!(
        read["detail"]["message"],
        json!(agent_memory::call_surface::range_message(
            "memory_read",
            "max_bytes",
            "memory_read.max_bytes",
            Some("max_bytes"),
            Some(1_048_577)
        )),
        "{read}"
    );
}

#[test]
fn unknown_source_corrected_request_is_lossless() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let request = json!({
        "query": "surface",
        "sources": ["no_such_source"],
        "since": "2099-01-01T00:00:00Z",
        "until": "2099-12-31T00:00:00Z",
        "order": "oldest",
        "kinds": ["text"],
        "roles": ["user"],
        "limit": 1,
        "session_id": "ses-x",
    });
    let (_, response) = run_request("memory_search", &fixture.config, request.clone());
    let corrected = corrected_request(error_message(&response));
    for key in [
        "query",
        "since",
        "until",
        "order",
        "kinds",
        "roles",
        "limit",
        "session_id",
    ] {
        assert_eq!(corrected[key], request[key], "{key}: {corrected}");
    }
    assert_eq!(corrected["sources"], json!(["dev", "cc"]), "{corrected}");

    let (code, retried) = run_request("memory_search", &fixture.config, corrected);
    // The degraded source makes the exit code 4; the point is that the filter
    // survived (no rows) and the request was accepted (no errors).
    assert!(code == 0 || code == 4, "{retried}");
    assert_eq!(retried["errors"], json!([]), "{retried}");
    assert!(
        retried["results"].as_array().unwrap().is_empty(),
        "the 2099 filter must survive the rewrite: {retried}"
    );
}

#[test]
fn powershell_forms_only_for_verified_safe_literals() {
    // PS 5.1 expands `%VAR%`, a trailing `\` changes the quote boundary, and
    // double/smart quotes cannot be passed faithfully; those literals must not
    // get a PowerShell string form, only the argv fallback.
    for value in [
        "%AM_X%",
        "ends\\",
        "A\"B",
        "A\\\"B",
        "O’Brien",
        "A“B",
        "A”B",
        "A‘B",
    ] {
        assert!(!agent_memory::call_surface::ps_safe(value), "{value:?}");
        let hint = agent_memory::call_surface::index_required_hint(
            Some(Path::new("C:/tmp/cfg.json")),
            value,
            true,
        );
        assert_eq!(hint.command_args[4], value, "{value:?}");
        assert!(hint.command_ps.is_none(), "{value:?}");
        assert!(hint.command_pwsh.is_none(), "{value:?}");
        assert!(hint.note.is_some(), "{value:?}");
        assert!(!hint.command_sh.is_empty(), "{value:?}");
    }
    for value in [
        "audit[1]",
        "a b",
        "#audit",
        "O'Brien",
        "$(cmd)",
        "`audit`",
        "<audit>",
        "",
        "中文 源",
        "trail ",
        "ends\\mid",
    ] {
        assert!(agent_memory::call_surface::ps_safe(value), "{value:?}");
        let hint = agent_memory::call_surface::index_required_hint(
            Some(Path::new("C:/tmp/cfg.json")),
            value,
            true,
        );
        assert!(hint.command_ps.is_some(), "{value:?}");
        assert!(hint.command_pwsh.is_some(), "{value:?}");
        assert!(hint.note.is_none(), "{value:?}");
    }
}

#[test]
fn four_argument_memory_search_with_path_stays_compatible() {
    let env = support::TestEnv::new();
    let fixture = fixture(&env);
    let config = agent_memory::recall::config::load_config(&fixture.config).unwrap();
    let request = agent_memory::recall::search::SearchRequest::parse(
        &json!({"query": "surface", "sources": ["dev"]}),
    )
    .unwrap();
    // The pre-1bb1454 public signature: four arguments, no raw request.
    let response = agent_memory::recall::search::memory_search_with_path(
        &config,
        &request,
        &agent_memory::recall::search::SearchOptions::default(),
        Some(&fixture.config),
    );
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    assert!(!response.results.is_empty());
}
