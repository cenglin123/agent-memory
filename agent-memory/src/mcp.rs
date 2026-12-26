//! stdio MCP wrapper (JSON-RPC 2.0, newline-delimited).
//!
//! This is a thin transport: the three recall tools call the same
//! [`crate::recall::execute`] core as the CLI, so `code`, exit codes,
//! pagination, `warnings[]` and `isError` are identical by construction. A
//! fourth read-only tool, `memory_qualified`, calls the same learning-store
//! reader as `learning qualified`. Every declared tool carries
//! `readOnlyHint: true`; `memory_read` is `false` because a device read appends
//! one local feedback line under the cache root (the source stays read-only).
//!
//! `memory_qualified` does not take a learning root argument. The root is the
//! `learning` subdirectory of the `recall.json` directory
//! (`<user-home>/.agent-memory/learning` in production); no other path is
//! guessed. A missing or unreadable store is a tool error with a stable code.

use crate::recall::contract::{codes, is_error_code, CONTRACT_VERSION, MCP_TOOL_NAMES};
use crate::recall::{execute, load_config, ExecutionOptions, Op};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_PARAMS: i32 = -32602;
pub const UNKNOWN_METHOD: i32 = -32601;

/// Longest accepted stdin line. A real JSON-RPC message is far below this;
/// the cap only exists so a runaway client line cannot grow the process
/// without bound: the line is discarded, answered with a parse error, and the
/// server keeps running.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// What one bounded stdin read found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LineOutcome {
    /// A complete line (newline-terminated, or the last line before EOF).
    Line(Vec<u8>),
    /// EOF before any byte of a new line.
    Eof,
    /// A line longer than [`MAX_LINE_BYTES`]; the rest of that line has been
    /// drained, so the loop resynchronizes on the next request.
    Oversized,
}

/// Read one newline-terminated line without ever buffering more than `limit`
/// bytes: a longer line is drained to its terminator and reported as
/// [`LineOutcome::Oversized`] instead of being accumulated.
fn read_bounded_line(reader: &mut impl BufRead, limit: usize) -> std::io::Result<LineOutcome> {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        let buf_len = available.len();
        if buf_len == 0 {
            break;
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(buf_len);
        if !oversized {
            if line.len() + take > limit {
                oversized = true;
                line.clear();
            } else {
                line.extend_from_slice(&available[..take]);
            }
        }
        // Consume the newline as well; an oversized line keeps draining up to
        // its terminator.
        let consumed = take + usize::from(newline.is_some());
        reader.consume(consumed.min(buf_len));
        if newline.is_some() {
            return Ok(if oversized {
                LineOutcome::Oversized
            } else {
                LineOutcome::Line(line)
            });
        }
    }
    Ok(if oversized {
        LineOutcome::Oversized
    } else if line.is_empty() {
        LineOutcome::Eof
    } else {
        LineOutcome::Line(line)
    })
}

/// Run the server until stdin closes. Returns the process exit code.
pub fn run_stdio(config_path: &Path, strict_snapshot: bool) -> i32 {
    struct ShutdownGuard;
    impl Drop for ShutdownGuard {
        fn drop(&mut self) {
            crate::mcp_runtime::shutdown_kb_workers();
        }
    }
    let _shutdown = ShutdownGuard;
    let runtime = crate::mcp_runtime::McpRuntime::install();
    let stdin = std::io::stdin();
    // One flush per response: the BufWriter removes a syscall per write without
    // ever delaying a JSON-RPC reply.
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    let options = ExecutionOptions {
        strict_snapshot,
        config_path: Some(config_path.to_string_lossy().to_string()),
    };
    let mut reader = stdin.lock();
    loop {
        let outcome = match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(outcome) => outcome,
            // stdin failed (I/O or non-UTF-8 stream): behave like EOF, exactly
            // as the previous `lines()` loop did.
            Err(_) => return 0,
        };
        let response = match outcome {
            LineOutcome::Eof => return 0,
            LineOutcome::Oversized => Some(error_response(
                &Value::Null,
                PARSE_ERROR,
                &format!(
                    "request line exceeds the {} MiB transport limit",
                    MAX_LINE_BYTES / (1024 * 1024)
                ),
                None,
            )),
            LineOutcome::Line(bytes) => {
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    return 0;
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(message) => handle_message(&message, config_path, &options, runtime),
                        Err(err) => Some(error_response(
                            &Value::Null,
                            PARSE_ERROR,
                            &format!("invalid JSON: {err}"),
                            None,
                        )),
                    }
                }
            }
        };
        if let Some(response) = response {
            if writeln!(stdout, "{response}")
                .and_then(|_| stdout.flush())
                .is_err()
            {
                return 0;
            }
        }
    }
}

fn handle_message(
    message: &Value,
    config_path: &Path,
    options: &ExecutionOptions,
    runtime: &'static crate::mcp_runtime::McpRuntime,
) -> Option<Value> {
    let id = message.get("id").cloned();
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) never get a response.
    if id.is_none() {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(success_response(
            &id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "agent-memory", "version": env!("CARGO_PKG_VERSION")},
            }),
        )),
        "ping" => Some(success_response(&id, json!({}))),
        "shutdown" => Some(success_response(&id, json!({}))),
        "tools/list" => Some(success_response(&id, tools_list())),
        "tools/call" => Some(call_tool_with_runtime(
            &id,
            &params,
            config_path,
            options,
            Some(runtime),
        )),
        other => Some(error_response(
            &id,
            UNKNOWN_METHOD,
            &format!(
                "unknown method: {other}; supported methods: initialize, ping, shutdown, \
                 tools/list, tools/call"
            ),
            None,
        )),
    }
}

use crate::call_surface::{TASKS_TOOL_LIST, TASKS_TOOL_SHOW};
use crate::tasks as tasks_module;

fn tools_list() -> Value {
    crate::call_surface::tools_list()
}

fn tool_names() -> Vec<String> {
    crate::call_surface::tool_names()
}

/// The machine-readable call surface (see [`crate::call_surface`]).
pub fn call_surface() -> Value {
    crate::call_surface::surface()
}

#[allow(dead_code)]
fn call_tool(id: &Value, params: &Value, config_path: &Path, options: &ExecutionOptions) -> Value {
    // Tests and the CLI share the four-argument entry; a warm runtime is only
    // present inside `run_stdio`.
    call_tool_with_runtime(
        id,
        params,
        config_path,
        options,
        crate::mcp_runtime::McpRuntime::get(),
    )
}

fn call_tool_with_runtime(
    id: &Value,
    params: &Value,
    config_path: &Path,
    options: &ExecutionOptions,
    runtime: Option<&'static crate::mcp_runtime::McpRuntime>,
) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_response(
            id,
            INVALID_PARAMS,
            "tools/call requires a tool name; call tools/list first, or run `agent-memory surface --json` for the exact MCP/host-JS/CLI invocation strings",
            None,
        );
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if name == MCP_TOOL_NAMES[3] {
        return call_qualified(id, &arguments, config_path);
    }
    if name == TASKS_TOOL_LIST || name == TASKS_TOOL_SHOW {
        return call_tasks(id, &arguments, name == TASKS_TOOL_SHOW);
    }
    let Some(op) = Op::parse(name) else {
        return error_response(
            id,
            UNKNOWN_METHOD,
            &crate::call_surface::unknown_tool_message(name),
            Some(json!({"available_tools": tool_names()})),
        );
    };

    let executed = match runtime {
        Some(runtime) => match runtime.load_config(config_path) {
            Ok(config) => crate::recall::ops::execute_with_runtime(
                &config,
                op,
                &arguments,
                options,
                Some(runtime),
            ),
            Err(error) => crate::recall::ops::config_failure(op, &error),
        },
        None => match load_config(config_path) {
            Ok(config) => execute(&config, op, &arguments, options),
            Err(error) => crate::recall::ops::config_failure(op, &error),
        },
    };

    // Protocol-level invalid params only: a `memory_read` failure that exits 2
    // because the database is unavailable is still an `isError` result with the
    // frozen envelope, not a JSON-RPC error (design A21 item 7).
    let code = first_error_code(&executed.value);
    if executed.exit_code == 2
        && matches!(
            code.as_str(),
            codes::INVALID_REQUEST | codes::INVALID_OFFSET
        )
    {
        // `INVALID_REQUEST` / `INVALID_OFFSET`: protocol-level invalid params
        // *and* `isError:true`, with the frozen envelope in `data`.
        let hint = first_error_message(&executed.value).unwrap_or_default();
        return error_response(
            id,
            INVALID_PARAMS,
            &format!("invalid params: {code}: {hint}"),
            Some(json!({
                "code": code,
                "isError": true,
                "response": executed.value,
            })),
        );
    }

    let text = executed.json();
    success_response(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": executed.value,
            "isError": executed.is_error,
        }),
    )
}

/// `memory_qualified`: the fourth read-only tool. It reads the learning store
/// that sits next to the configured `recall.json` (`<recall-dir>/learning`);
/// no root argument and no other path guess.
fn call_qualified(id: &Value, arguments: &Value, config_path: &Path) -> Value {
    let Some(object) = arguments.as_object() else {
        return qualified_error(id, "INVALID_USAGE", "arguments must be a JSON object");
    };
    let schema = crate::call_surface::qualified_schema();
    let properties = schema["properties"]
        .as_object()
        .expect("qualified properties");
    for key in object.keys() {
        if !properties.contains_key(key) {
            return qualified_error(
                id,
                "INVALID_USAGE",
                &format!("unknown field {key:?}; memory_qualified accepts state, query and limit"),
            );
        }
    }
    let state = match object.get("state") {
        None => None,
        Some(Value::String(value)) => {
            if !crate::learning::QUALIFY_STATES.contains(&value.as_str()) {
                let values = crate::call_surface::enum_values("memory_qualified", "state");
                return qualified_error(
                    id,
                    "INVALID_USAGE",
                    &crate::call_surface::enum_message("state", &values),
                );
            }
            Some(value.clone())
        }
        Some(_) => return qualified_error(id, "INVALID_USAGE", "state must be a string"),
    };
    let query = match object.get("query") {
        None => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        Some(Value::String(_)) => {
            return qualified_error(id, "INVALID_USAGE", "query must not be empty")
        }
        Some(_) => return qualified_error(id, "INVALID_USAGE", "query must be a string"),
    };
    let bounds = crate::call_surface::QUALIFIED_LIMIT;
    let limit = match object.get("limit") {
        None => crate::call_surface::QUALIFIED_DEFAULT_LIMIT,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if bounds.contains(&value) => value as usize,
            _ => {
                return qualified_error(
                    id,
                    "INVALID_USAGE",
                    &format!(
                        "limit must be an integer between {} and {}",
                        bounds.start(),
                        bounds.end()
                    ),
                )
            }
        },
        Some(_) => return qualified_error(id, "INVALID_USAGE", "limit must be an integer"),
    };

    // `--config` may be relative. Resolve it against the process cwd first so
    // the derived root is always absolute (the learning store rejects relative
    // roots on purpose).
    let config_path =
        std::path::absolute(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    let learning_root = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("learning");
    if !learning_root.is_dir() {
        return qualified_error(
            id,
            "LEARNING_ROOT_MISSING",
            &format!(
                "learning root {} does not exist; memory_qualified never guesses another path",
                learning_root.display()
            ),
        );
    }
    if !learning_root.join(crate::learning::DB_FILE).is_file() {
        return qualified_error(
            id,
            "LEARNING_DB_MISSING",
            &format!(
                "learning root {} holds no {}; run `agent-memory learning init --root <root>` \
                 first",
                learning_root.display(),
                crate::learning::DB_FILE
            ),
        );
    }
    let store = match crate::learning::LearningStore::open_read_only(&learning_root) {
        Ok(store) => store,
        Err(error) => return qualified_error(id, error.code, &error.message),
    };
    let report = match store.qualified(state.as_deref(), query.as_deref(), Some(limit)) {
        Ok(report) => report,
        Err(error) => return qualified_error(id, error.code, &error.message),
    };
    let value = serde_json::to_value(&report).expect("qualified report serializes");
    let text = serde_json::to_string(&value).expect("qualified report serializes");
    success_response(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": value,
            "isError": false,
        }),
    )
}

/// A `tools/call` result that failed inside the tool (not a protocol error):
/// `isError: true` and a stable `{ok:false, error:{code,message}}` payload.
fn qualified_error(id: &Value, code: &str, message: &str) -> Value {
    success_response(
        id,
        json!({
            "content": [{"type": "text", "text": format!("{code}: {message}")}],
            "structuredContent": {
                "ok": false,
                "error": {"code": code, "message": message}
            },
            "isError": true,
        }),
    )
}

/// `tasks_list` / `tasks_show`: the read-only task-observability tools. They
/// call the same shared processing path as the `tasks` CLI
/// (`tasks_module::run_tasks_request`) — no logic is duplicated.
/// Sources are explicit arguments; nothing is discovered. Usage problems use
/// the protocol `INVALID_PARAMS` with a stable `{code,isError,response}`
/// data block; `tasks_show` on an unknown id is a successful call whose
/// `structuredContent` carries `task: null` and `code: "TASK_NOT_FOUND"`.
fn call_tasks(id: &Value, arguments: &Value, show: bool) -> Value {
    const TASKS_ERROR_NO_SOURCES: &str = tasks_module::TASKS_ERROR_NO_SOURCES;
    const TASKS_ERROR_INVALID_PARAM: &str = tasks_module::TASKS_ERROR_INVALID_PARAM;
    let tasks_usage = |message: String| -> Value {
        let hint = format!(
            "{message}; run `agent-memory surface --json` for the tasks_list/tasks_show \
             required and optional fields"
        );
        error_response(
            id,
            INVALID_PARAMS,
            &format!(
                "invalid params: {}: {hint}",
                tasks_module::TASKS_ERROR_INVALID_PARAM
            ),
            Some(json!({
                "code": TASKS_ERROR_INVALID_PARAM,
                "isError": true,
                "message": hint,
            })),
        )
    };
    let Some(object) = arguments.as_object() else {
        return tasks_usage("arguments must be a JSON object".to_string());
    };
    let schema = crate::call_surface::tasks_schema(show);
    let properties = &schema["properties"];
    for key in object.keys() {
        if properties.get(key).is_none() {
            return tasks_usage(format!("unknown field {key:?}"));
        }
    }
    // `tasks_show` requires a non-empty string task_id. A non-string value
    // (integer / null / object) or an empty string is a protocol-level usage
    // error — never a panic inside the tool.
    let wanted_task_id = if show {
        match object.get("task_id") {
            Some(Value::String(value)) if !value.is_empty() => Some(value.to_string()),
            Some(Value::String(_)) => {
                return tasks_usage("task_id must not be empty".to_string());
            }
            Some(_) => {
                return tasks_usage("task_id must be a non-empty string".to_string());
            }
            None => return tasks_usage("tasks_show requires task_id".to_string()),
        }
    } else {
        None
    };

    let path_argument = |key: &str| -> Result<Option<std::path::PathBuf>, Value> {
        match object.get(key) {
            None => Ok(None),
            Some(Value::String(value)) if !value.trim().is_empty() => {
                Ok(Some(std::path::PathBuf::from(value)))
            }
            Some(Value::String(_)) => Err(tasks_usage(format!("{key} must not be empty"))),
            Some(_) => Err(tasks_usage(format!("{key} must be a string path"))),
        }
    };
    let count_argument = |key: &str| -> Result<Option<u64>, Value> {
        let min = properties[key]["minimum"].as_u64();
        let max = properties[key]["maximum"].as_u64();
        match object.get(key) {
            None => Ok(None),
            Some(Value::Number(number)) => match number.as_u64() {
                Some(value)
                    if min.is_none_or(|limit| value >= limit)
                        && max.is_none_or(|limit| value <= limit) =>
                {
                    Ok(Some(value))
                }
                _ => Err(tasks_usage(format!("{key} is out of range"))),
            },
            Some(_) => Err(tasks_usage(format!("{key} must be an integer"))),
        }
    };

    let am_learning_root = match path_argument("am_learning_root") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let kanban_db = match path_argument("kanban_db") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let ocsr_log = match path_argument("ocsr_log") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let ocsr_tail = match count_argument("ocsr_tail") {
        Ok(value) => value.map(|value| value as usize),
        Err(response) => return response,
    };
    let now = match object.get("now") {
        None => None,
        Some(value) => match value.as_i64() {
            Some(seconds) => Some(seconds),
            None => {
                return tasks_usage(
                    "now must be an epoch timestamp in signed 64-bit integer seconds".to_string(),
                )
            }
        },
    };
    let heartbeat_window_seconds = match count_argument("heartbeat_window_seconds") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let opencode_active_json = match object.get("opencode_active_json") {
        None => None,
        Some(value) if value.is_object() => Some(value.clone()),
        Some(_) => return tasks_usage("opencode_active_json must be an object".to_string()),
    };
    let opencode_bindings = match object.get("opencode_bindings") {
        None => BTreeMap::new(),
        Some(Value::Object(map)) => {
            let mut bindings = BTreeMap::new();
            for (session, task_id) in map {
                let Some(task_id) = task_id.as_str() else {
                    return tasks_usage("opencode_bindings values must be strings".to_string());
                };
                bindings.insert(session.clone(), task_id.to_string());
            }
            bindings
        }
        Some(_) => {
            return tasks_usage("opencode_bindings must be an object".to_string());
        }
    };

    let request = tasks_module::TasksRequest {
        am_learning_root,
        kanban_db,
        ocsr_log,
        ocsr_tail,
        opencode_active_json,
        opencode_bindings,
        now,
        heartbeat_window_seconds,
    };
    let document = match tasks_module::run_tasks_request(&request) {
        Ok(document) => document,
        Err(error) => {
            if error.code == TASKS_ERROR_NO_SOURCES {
                return tasks_usage(error.message);
            }
            return tasks_usage(error.message);
        }
    };
    if show {
        // Type-checked above; this arm is unreachable, but a non-string value
        // degrades to the usage error instead of ever trusting `.expect()`.
        let Some(wanted) = wanted_task_id else {
            return tasks_usage("task_id must be a non-empty string".to_string());
        };
        // Exact id or alias wins; a suffix match is accepted only when exactly
        // one task matches — ambiguous suffixes answer TASK_NOT_FOUND rather
        // than silently guessing.
        let exact = document
            .tasks
            .iter()
            .find(|task| task.task_id == wanted || task.aliases.contains(&wanted));
        let suffix_hits: Vec<&tasks_module::TaskView> = if exact.is_some() {
            Vec::new()
        } else {
            document
                .tasks
                .iter()
                .filter(|task| task.task_id.ends_with(&wanted))
                .collect()
        };
        let Some(task) = exact.cloned().or_else(|| {
            if suffix_hits.len() == 1 {
                Some(suffix_hits[0].clone())
            } else {
                None
            }
        }) else {
            let note = if suffix_hits.len() > 1 {
                "ambiguous suffix; use the full task id"
            } else {
                "not found or unbound"
            };
            return success_response(
                id,
                json!({
                    "content": [{"type": "text", "text": "TASK_NOT_FOUND"}],
                    "structuredContent": {
                        "observer": document.observer,
                        "task": null,
                        "code": "TASK_NOT_FOUND",
                        "note": note,
                    },
                    "isError": false,
                }),
            );
        };
        let text = serde_json::to_string(&task).expect("task view serialises");
        return success_response(
            id,
            json!({
                "content": [{"type": "text", "text": text}],
                "structuredContent": {
                    "observer": document.observer,
                    "task": task,
                },
                "isError": false,
            }),
        );
    }
    let value = serde_json::to_value(&document).expect("tasks document serialises");
    let text = serde_json::to_string(&value).expect("tasks document serialises");
    success_response(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": value,
            "isError": false,
        }),
    )
}

fn first_error_code(value: &Value) -> String {
    if let Some(code) = value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|entry| entry.get("code"))
        .and_then(Value::as_str)
    {
        return code.to_string();
    }
    value
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or(codes::INVALID_REQUEST)
        .to_string()
}

fn first_error_message(value: &Value) -> Option<String> {
    value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|entry| entry.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            value
                .get("detail")
                .and_then(|detail| detail.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn success_response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: &Value, code: i32, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({"code": code, "message": message});
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

/// Kept as a single source of truth for the contract version echoed in tool
/// results; the wrapper never invents a second version.
pub fn contract_version() -> u32 {
    CONTRACT_VERSION
}

/// True when a response code makes `isError:true`. Exported so the MCP tests
/// assert the same table as the core instead of restating it.
pub fn code_is_error(code: &str) -> bool {
    is_error_code(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_has_six_tools_and_readback_is_not_pure_read_only() {
        let list = tools_list();
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(&names[..4], &MCP_TOOL_NAMES[..]);
        assert_eq!(names[4], TASKS_TOOL_LIST);
        assert_eq!(names[5], TASKS_TOOL_SHOW);
        let read_only = tools
            .iter()
            .filter(|tool| tool["annotations"]["readOnlyHint"] == json!(true))
            .count();
        assert_eq!(read_only, 5);
        let readback = tools
            .iter()
            .find(|tool| tool["name"] == MCP_TOOL_NAMES[1])
            .unwrap();
        assert_eq!(readback["annotations"]["readOnlyHint"], json!(false));
        assert_eq!(readback["annotations"]["destructiveHint"], json!(false));
        for name in [TASKS_TOOL_LIST, TASKS_TOOL_SHOW] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            assert_eq!(tool["annotations"]["readOnlyHint"], json!(true));
            assert_eq!(tool["annotations"]["destructiveHint"], json!(false));
            assert_eq!(tool["annotations"]["idempotentHint"], json!(true));
        }
    }

    #[test]
    fn tasks_tools_reject_unknown_fields_and_missing_sources() {
        let no_sources = call_tool(
            &json!(1),
            &json!({"name": TASKS_TOOL_LIST, "arguments": {}}),
            Path::new("unused.json"),
            &ExecutionOptions::default(),
        );
        assert_eq!(no_sources["error"]["code"], json!(INVALID_PARAMS));
        assert_eq!(
            no_sources["error"]["data"]["code"],
            json!(tasks_module::TASKS_ERROR_INVALID_PARAM)
        );
        let unknown_field = call_tool(
            &json!(1),
            &json!({"name": TASKS_TOOL_LIST, "arguments": {"secret": true}}),
            Path::new("unused.json"),
            &ExecutionOptions::default(),
        );
        assert_eq!(unknown_field["error"]["code"], json!(INVALID_PARAMS));
        assert!(unknown_field["error"]["data"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown field"));
    }

    #[test]
    fn tasks_show_reports_not_found_without_an_error() {
        let response = call_tool(
            &json!(1),
            &json!({
                "name": TASKS_TOOL_SHOW,
                "arguments": {
                    "task_id": "t_absent",
                    "kanban_db": "Z:/definitely/absent/kanban.db",
                }
            }),
            Path::new("unused.json"),
            &ExecutionOptions::default(),
        );
        assert_eq!(response["error"], Value::Null);
        let result = &response["result"];
        assert_eq!(result["isError"], json!(false));
        assert_eq!(result["structuredContent"]["task"], Value::Null);
        assert_eq!(result["structuredContent"]["code"], json!("TASK_NOT_FOUND"));
    }

    /// A non-string (or empty) `task_id` is a JSON-RPC usage error, never a
    /// panic that takes down the whole MCP process.
    #[test]
    fn tasks_show_rejects_non_string_and_empty_task_ids() {
        for task_id in [json!(123), json!(null), json!(""), json!({"long": 1})] {
            let response = call_tool(
                &json!(1),
                &json!({
                    "name": TASKS_TOOL_SHOW,
                    "arguments": {"task_id": task_id, "kanban_db": "Z:/absent/kanban.db"}
                }),
                Path::new("unused.json"),
                &ExecutionOptions::default(),
            );
            assert_eq!(
                response["error"]["code"],
                json!(INVALID_PARAMS),
                "task_id {task_id} must be a protocol error"
            );
            assert_eq!(
                response["error"]["data"]["code"],
                json!(tasks_module::TASKS_ERROR_INVALID_PARAM)
            );
        }
        // tasks_list accepts a source without a task_id.
        let listed = call_tool(
            &json!(1),
            &json!({
                "name": TASKS_TOOL_LIST,
                "arguments": {"kanban_db": "Z:/definitely/absent/kanban.db"}
            }),
            Path::new("unused.json"),
            &ExecutionOptions::default(),
        );
        assert_eq!(listed["error"], Value::Null);
    }

    #[test]
    fn bounded_stdin_lines_never_overflow_and_resynchronize() {
        let mut payload = String::with_capacity(MAX_LINE_BYTES + 128);
        payload.push_str("{\"jsonrpc\":\"2.0\"");
        payload.push_str(&"x".repeat(MAX_LINE_BYTES));
        payload.push_str("}\n{}\n");
        let mut reader = payload.as_bytes();
        match read_bounded_line(&mut reader, MAX_LINE_BYTES).expect("first line") {
            LineOutcome::Oversized => {}
            other => panic!("an over-limit line must be discarded, got {other:?}"),
        }
        // The loop resynchronizes on the next newline-terminated request.
        match read_bounded_line(&mut reader, MAX_LINE_BYTES).expect("second line") {
            LineOutcome::Line(bytes) => assert_eq!(bytes, b"{}"),
            other => panic!("the next request must read back intact, got {other:?}"),
        }
        assert_eq!(
            read_bounded_line(&mut reader, MAX_LINE_BYTES).expect("eof"),
            LineOutcome::Eof
        );
    }

    #[test]
    fn bounded_stdin_lines_keep_terminatorless_last_lines() {
        let mut reader: &[u8] = b"one\ntwo";
        assert_eq!(
            read_bounded_line(&mut reader, MAX_LINE_BYTES).expect("one"),
            LineOutcome::Line(b"one".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, MAX_LINE_BYTES).expect("two"),
            LineOutcome::Line(b"two".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, MAX_LINE_BYTES).expect("eof"),
            LineOutcome::Eof
        );
    }

    #[test]
    fn tasks_list_reads_an_isolated_board_and_reports_sources() {
        let tmp = std::env::temp_dir().join(format!("am-mcp-tasks-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp dir");
        let db = tmp.join("kanban.db");
        let conn = rusqlite::Connection::open(&db).expect("open");
        conn.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT, assignee TEXT, status TEXT, created_at INTEGER, completed_at INTEGER, last_heartbeat_at INTEGER, current_run_id INTEGER, session_id TEXT, parent_id TEXT); CREATE TABLE task_runs (id INTEGER PRIMARY KEY, task_id TEXT, status TEXT, started_at INTEGER, ended_at INTEGER, outcome TEXT, last_heartbeat_at INTEGER);",
        )
        .expect("schema");
        conn.execute(
            "INSERT INTO tasks VALUES ('kp','mcp pilot','hermes:one','done',?,?,?,1,'ses',NULL)",
            [100, 200, 190],
        )
        .expect("row");
        conn.execute(
            "INSERT INTO task_runs VALUES (1,'kp','done',?,?,?,?)",
            rusqlite::params![110, 200, "completed", 190],
        )
        .expect("run");
        drop(conn);
        let db_path = db.to_string_lossy().into_owned();
        let response = call_tool(
            &json!(1),
            &json!({
                "name": TASKS_TOOL_LIST,
                "arguments": {"kanban_db": db_path, "now": 1_800_000_200i64},
            }),
            Path::new("unused.json"),
            &ExecutionOptions::default(),
        );
        assert_eq!(response["error"], Value::Null);
        let result = &response["result"];
        assert_eq!(result["isError"], json!(false));
        let view = &result["structuredContent"];
        assert_eq!(view["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(view["tasks"][0]["task_id"], json!("kanban:kp"));
        assert_eq!(view["tasks"][0]["acceptance"], json!("accepted"));
        assert_eq!(
            view["tasks"][0]["observation"]["authority"],
            json!("self-reported")
        );
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn error_code_table_is_shared_with_the_core() {
        assert!(code_is_error(codes::INVALID_REQUEST));
        assert!(code_is_error(codes::KB_CONTRACT_UNSUPPORTED));
        assert!(!code_is_error(codes::CONTENT_UNRESOLVED));
        assert!(!code_is_error(codes::RECORD_SKIPPED));
    }

    #[test]
    fn protocol_error_codes_are_fixed() {
        assert_eq!(PARSE_ERROR, -32700);
        assert_eq!(INVALID_PARAMS, -32602);
        assert_eq!(UNKNOWN_METHOD, -32601);
        assert_eq!(contract_version(), 4);
    }
}
