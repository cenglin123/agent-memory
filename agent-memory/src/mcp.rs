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

/// Run the server until stdin closes. Returns the process exit code.
pub fn run_stdio(config_path: &Path, strict_snapshot: bool) -> i32 {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let options = ExecutionOptions { strict_snapshot };
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            return 0;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(message) => handle_message(&message, config_path, &options),
            Err(err) => Some(error_response(
                &Value::Null,
                PARSE_ERROR,
                &format!("invalid JSON: {err}"),
                None,
            )),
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
    0
}

fn handle_message(
    message: &Value,
    config_path: &Path,
    options: &ExecutionOptions,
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
        "tools/call" => Some(call_tool(&id, &params, config_path, options)),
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

/// Task-observability tool names (local to the MCP transport; the recall
/// contract's `MCP_TOOL_NAMES` stays frozen at the four memory tools).
const TASKS_TOOL_LIST: &str = "tasks_list";
const TASKS_TOOL_SHOW: &str = "tasks_show";
use crate::tasks as tasks_module;

/// Schema for the two task-observability tools: explicit source paths, no
/// discovery, at least one source required.
fn tasks_schema(show: bool) -> Value {
    let mut properties = json!({
        "am_learning_root": {"type": "string", "minLength": 1,
            "description": "Absolute learning-store root; reuses the existing read-only `learning workspace` projection."},
        "kanban_db": {"type": "string", "minLength": 1,
            "description": "Absolute path to a Hermes kanban board database; opened read-only with column probing (old and new schemas)."},
        "ocsr_log": {"type": "string", "minLength": 1,
            "description": "Absolute path to an OCSR dispatch-log.jsonl; only the tail is read."},
        "ocsr_tail": {"type": "integer", "minimum": 1, "maximum": 10000,
            "description": "How many tail lines of the dispatch log to parse (default 200)."},
        "opencode_active_json": {"type": "object",
            "description": "A captured GET /api/session/active payload (data + observed_at). This tool performs no network I/O."},
        "opencode_bindings": {"type": "object",
            "description": "Explicit session-id → task-id bindings for the active payload; unbound sessions are listed as unbound activities."},
        "now": {"type": "integer",
            "description": "Projection reference time as epoch seconds (default: wall clock)."},
        "heartbeat_window_seconds": {"type": "integer", "minimum": 1,
            "description": "Heartbeat freshness window (default 600)."},
    });
    if show {
        properties["task_id"] = json!({"type": "string", "minLength": 1,
            "description": "The task id (exact id or alias first; a suffix applies only when exactly one task matches — ambiguity answers TASK_NOT_FOUND) to show."});
    }
    let required: Vec<&str> = if show { vec!["task_id"] } else { Vec::new() };
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn tool_names() -> Vec<String> {
    tools_list()["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The machine-readable call surface for every MCP tool. It is generated from
/// the same `tools_list()` schemas the server exposes, so the MCP name, host-JS
/// form and CLI form cannot drift from the live tool list.
pub fn call_surface() -> Value {
    let list = tools_list();
    let tools = list["tools"].as_array().cloned().unwrap_or_default();
    let mut rows = Vec::new();
    for tool in &tools {
        let name = tool["name"].as_str().unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        let schema = &tool["inputSchema"];
        let required: Vec<String> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let optional: Vec<String> = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|properties| {
                properties
                    .keys()
                    .filter(|key| !required.iter().any(|required| required == *key))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let (cli, cli_example, output_keys, note) = cli_surface(&name);
        rows.push(json!({
            "tool": name,
            "mcp": format!("mcp__agent-memory__{name}"),
            "host_js": format!("tools[\"agent-memory\"].{name}"),
            "cli": cli,
            "cli_example": cli_example,
            "required": required,
            "optional": optional,
            "output_keys": output_keys,
            "note": note,
        }));
    }
    json!({
        "schema": "agent-memory/call-surface@1",
        "contract_version": CONTRACT_VERSION,
        "surfaces": {
            "mcp": "mcp__agent-memory__<tool>",
            "host_js": "tools[\"agent-memory\"].<tool>",
            "cli": "agent-memory <tool> ...",
        },
        "tools": rows,
    })
}

fn cli_surface(name: &str) -> (String, String, Vec<&'static str>, &'static str) {
    match name {
        "memory_search" => (
            "agent-memory memory_search --config <recall.json> --request '<json>'".to_string(),
            "agent-memory memory_search --config <recall.json> --request '{\"query\":\"...\"}'"
                .to_string(),
            vec!["results", "source_status", "errors", "warnings", "pagination"],
            "mode \"legacy\" rejects since/until/roles/kinds/session_kinds/order/group_by_session; mode \"hybrid\" rejects order/group_by_session; default mode accepts all keys.",
        ),
        "memory_read" => (
            "agent-memory memory_read --config <recall.json> --request '<json>'".to_string(),
            "agent-memory memory_read --config <recall.json> --request '{\"ref\": <ref from memory_search or memory_recent>}'"
                .to_string(),
            vec!["segments", "text", "text_range", "range_sha256", "truncated", "warnings"],
            "takes a returned `ref` object; session_id is only a device reuse hint, never a substitute for ref.",
        ),
        "memory_recent" => (
            "agent-memory memory_recent --config <recall.json> --request '<json>'".to_string(),
            "agent-memory memory_recent --config <recall.json> --request '{\"limit\":5,\"tail_turns\":2}'"
                .to_string(),
            vec!["sessions", "source_status", "errors", "warnings"],
            "request is optional; omitted --request with empty stdin means the documented defaults.",
        ),
        "memory_qualified" => (
            "agent-memory learning qualified --root <recall-dir>/learning --json".to_string(),
            "agent-memory learning qualified --root <recall-dir>/learning --state rejected --json"
                .to_string(),
            vec!["qualified", "total", "count", "root", "ok"],
            "CLI equivalent of the MCP tool; the MCP root is always <recall-dir>/learning.",
        ),
        "tasks_list" => (
            "agent-memory tasks --json <source flags>".to_string(),
            "agent-memory tasks --json --am-learning-root <learning-root>".to_string(),
            vec!["tasks", "unbound_activities", "sources", "observer"],
            "at least one explicit source flag is required (--am-learning-root, --kanban-db, --ocsr-log, or --opencode-active-json).",
        ),
        "tasks_show" => (
            "agent-memory tasks show <task_id> --json <source flags>".to_string(),
            "agent-memory tasks show <task_id> --json --am-learning-root <learning-root>"
                .to_string(),
            vec!["task", "observer"],
            "at least one explicit source flag is required; unknown/ambiguous ids return task=null and exit 1.",
        ),
        _ => (
            format!("agent-memory {name} ..."),
            format!("agent-memory {name} ..."),
            Vec::new(),
            "",
        ),
    }
}

fn tools_list() -> Value {
    let search_schema = json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "minLength": 1},
            "sources": {"type": "array", "items": {"type": "string"}, "minItems": 1},
            "limit": {"type": "integer", "minimum": 1, "maximum": 100},
            "offset": {"type": "integer", "minimum": 0, "maximum": 10000},
            "snippet_bytes": {"type": "integer", "minimum": 1, "maximum": 8192},
            "session_id": {"type": "string", "minLength": 1, "maxLength": 200},
            "domain": {"type": "string", "minLength": 1, "maxLength": 64},
            "related_hops": {"type": "integer", "minimum": 1, "maximum": 2},
            "mode": {"type": "string", "enum": ["auto", "exact", "hybrid", "legacy"]},
            "since": {"type": "string", "minLength": 1},
            "until": {"type": "string", "minLength": 1},
            "roles": {
                "type": "array",
                "items": {"type": "string", "enum": ["user", "assistant", "tool", "doc", "system", "synthetic"]},
                "minItems": 1
            },
            "kinds": {
                "type": "array",
                "items": {"type": "string", "enum": ["text", "tool_input", "tool_output", "reasoning"]},
                "minItems": 1
            },
            "session_kinds": {
                "type": "array",
                "items": {"type": "string", "enum": ["interactive", "worker", "unknown"]},
                "minItems": 1
            },
            "order": {"type": "string", "enum": ["newest", "oldest", "relevance"]},
            "group_by_session": {"type": "boolean"},
            "budget": {
                "type": "object",
                "properties": {
                    "max_bytes_per_source": {"type": "integer"},
                    "max_elapsed_ms_per_source": {"type": "integer"},
                    "kb_top_k": {"type": "integer", "minimum": 1, "maximum": 50}
                },
                "additionalProperties": false
            }
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let read_schema = json!({
        "type": "object",
        "properties": {
            "ref": {"type": "object"},
            "context_before": {"type": "integer", "minimum": 0, "maximum": 1000},
            "context_after": {"type": "integer", "minimum": 0, "maximum": 1000},
            "max_bytes": {"type": "integer", "minimum": 1, "maximum": 1048576},
            "domain": {"type": "string", "minLength": 1, "maxLength": 64},
            "context": {"type": "string", "enum": ["turn"]},
            "session_id": {"type": "string", "minLength": 1, "maxLength": 200,
                           "description": "Optional caller session id; device reads use it only for local reuse dedup."}
        },
        "required": ["ref"],
        "additionalProperties": false
    });
    let qualified_schema = json!({
        "type": "object",
        "properties": {
            "state": {
                "type": "string",
                "enum": ["rejected", "deferred", "cleared"],
                "description": "Only pass candidates whose newest qualification has this state."
            },
            "query": {
                "type": "string",
                "minLength": 1,
                "description": "Normalized substring match against the candidate claim and the qualification basis/counterexample."
            },
            "limit": {"type": "integer", "minimum": 1, "maximum": 200}
        },
        "additionalProperties": false
    });
    let recent_schema = json!({
        "type": "object",
        "properties": {
            "sources": {
                "type": "array",
                "items": {"type": "string", "minLength": 1},
                "minItems": 1,
                "description": "Session source ids: the source_id of session-type sources in recall.json (opencode, codex, claude_code, workbuddy, dsh, hermes). Omit to include every enabled session source."
            },
            "session_id": {
                "type": "string",
                "minLength": 1,
                "description": "Return only this session (any kind), looked up directly in each source; combine with tail_turns to read its last turns."
            },
            "limit": {"type": "integer", "minimum": 1, "maximum": 20},
            "session_kinds": {
                "type": "array",
                "items": {"type": "string", "enum": ["interactive", "worker", "unknown"]},
                "minItems": 1
            },
            "exclude_session_ids": {
                "type": "array",
                "items": {"type": "string", "minLength": 1},
                "minItems": 1
            },
            "since": {"type": "string", "minLength": 1},
            "tail_turns": {"type": "integer", "minimum": 0, "maximum": 20},
            "tail_roles": {
                "type": "array",
                "items": {"type": "string", "enum": ["user", "assistant", "tool"]},
                "minItems": 1
            },
            "max_chars_per_turn": {"type": "integer", "minimum": 1, "maximum": 8000},
            "max_bytes": {"type": "integer", "minimum": 1, "maximum": 4194304}
        },
        "additionalProperties": false
    });
    json!({
        "tools": [
            {
                "name": MCP_TOOL_NAMES[0],
                "description": "Read-only unified recall across KB, device notes, OpenCode, Codex, Claude Code, WorkBuddy and DSH history; optional session_id filtering, no Archive required. Identifier lookups (error codes, paths, version numbers, parameters, session ids) use mode=\"exact\": the local trigram index with AND-ed terms, filters (since/until/roles/kinds/session_kinds), ordering (newest/oldest/relevance) and group_by_session. Conceptual, fuzzy or reworded recall uses the default mode: full-text bm25 and local conversation vectors fused by rank, deduped by session; it accepts since/until/roles/kinds/session_kinds, and order or group_by_session makes it run as exact (detail.resolved_mode says which path answered). A source without an index reports INDEX_REQUIRED for those requests: run agent-memory index. mode=\"legacy\" forces the old scan and rejects those keys. Use memory_read on a hit ref to fetch the surrounding text; context=\"turn\" returns the whole turn where the source proves turn order. When a result set is empty, check source_status[].detail.coverage first: the index may be behind the source data (stale_since).",
                "inputSchema": search_schema,
                "annotations": {"readOnlyHint": true}
            },
            {
                "name": MCP_TOOL_NAMES[1],
                "description": "Readback of a recall reference with context and byte budget. The source is never modified; a device read appends one local feedback line under the cache root (reuse counter, no content), so this tool is not strictly read-only.",
                "inputSchema": read_schema,
                "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true}
            },
            {
                "name": MCP_TOOL_NAMES[2],
                "description": "Read-only, real-time (no index) listing of the most recently active interactive sessions across OpenCode, Codex, Claude Code, WorkBuddy and DSH, with each session's last turns; every tail ref can be handed to memory_read for the full text. Times ending in Z are UTC; when telling the user when a session was last active, use last_activity_local.",
                "inputSchema": recent_schema,
                "annotations": {"readOnlyHint": true}
            },
            {
                "name": MCP_TOOL_NAMES[3],
                "description": "Read-only list of knowledge candidates that currently carry a qualification: rejected (disproved; do not use as a premise), deferred (cannot be judged yet; owner and re-review trigger recorded) or cleared (previous qualification withdrawn). The learning root is the `learning` directory next to the configured recall.json; there is no root argument. Use it before presenting a conclusion to check whether that conclusion was already rejected.",
                "inputSchema": qualified_schema,
                "annotations": {"readOnlyHint": true}
            },
            {
                "name": TASKS_TOOL_LIST,
                "description": "Read-only device task observability: aggregate explicit self-reported sources (AM learning workspace, a Hermes kanban board database, an OCSR dispatch-log tail, a captured OpenCode active-sessions payload) into one view with three independent columns — acceptance (driven only by claim/accept/abandon; exit 0 or a chat-reported done never promotes it), run_state (driven only by identity-bearing start/end/heartbeat; a lost heartbeat reads as unknown) and observation freshness. Metadata only: bodies, prompts, tool I/O and absolute private paths are redacted; every source is labelled authority=self-reported; a source that fails degrades to source-unavailable without poisoning the view. At least one source argument is required; nothing is discovered or guessed.",
                "inputSchema": tasks_schema(false),
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true}
            },
            {
                "name": TASKS_TOOL_SHOW,
                "description": "Read-only single-task view from the same task-observability aggregation as tasks_list (same source arguments, plus task_id; exact ids and aliases match first, a suffix only when exactly one task fits — ambiguity answers TASK_NOT_FOUND). Returns task=null with code=TASK_NOT_FOUND when no task or an ambiguous suffix matches; body contents stay behind each source's own authorisation surface.",
                "inputSchema": tasks_schema(true),
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true}
            }
        ]
    })
}

fn call_tool(id: &Value, params: &Value, config_path: &Path, options: &ExecutionOptions) -> Value {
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
        let available = tool_names().join(", ");
        let host_hint = if name.starts_with("tools.") || name.starts_with("tools[") {
            format!("host JS calls use tools[\"agent-memory\"].<tool>, not {name}; ")
        } else {
            String::new()
        };
        return error_response(
            id,
            UNKNOWN_METHOD,
            &format!(
                "{host_hint}unknown tool: {name}; available tools: {available}; \
                 MCP calls use mcp__agent-memory__<tool>; run `agent-memory surface --json` \
                 for exact strings"
            ),
            Some(json!({"available_tools": tool_names()})),
        );
    };

    let executed = match load_config(config_path) {
        Ok(config) => execute(&config, op, &arguments, options),
        Err(error) => crate::recall::ops::config_failure(op, &error),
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
    for key in object.keys() {
        if !matches!(key.as_str(), "state" | "query" | "limit") {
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
                return qualified_error(
                    id,
                    "INVALID_USAGE",
                    &format!(
                        "state must be one of {:?}, got {value:?}",
                        crate::learning::QUALIFY_STATES
                    ),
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
    let limit = match object.get("limit") {
        None => 50usize,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if (1..=200).contains(&value) => value as usize,
            _ => {
                return qualified_error(
                    id,
                    "INVALID_USAGE",
                    "limit must be an integer between 1 and 200",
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
    const KNOWN_FIELDS: [&str; 9] = [
        "am_learning_root",
        "kanban_db",
        "ocsr_log",
        "ocsr_tail",
        "opencode_active_json",
        "opencode_bindings",
        "now",
        "heartbeat_window_seconds",
        "task_id",
    ];
    for key in object.keys() {
        if !KNOWN_FIELDS.contains(&key.as_str()) {
            return tasks_usage(format!("unknown field {key:?}"));
        }
    }
    if show && !object.contains_key("task_id") {
        return tasks_usage("tasks_show requires task_id".to_string());
    }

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
    let integer_argument = |key: &str, max: Option<u64>| -> Result<Option<u64>, Value> {
        match object.get(key) {
            None => Ok(None),
            Some(Value::Number(number)) => match number.as_u64() {
                Some(value) if max.is_none_or(|limit| value <= limit) => Ok(Some(value)),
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
    let ocsr_tail = match integer_argument("ocsr_tail", Some(10_000)) {
        Ok(value) => value.map(|value| value as usize),
        Err(response) => return response,
    };
    let now = match integer_argument("now", None) {
        Ok(value) => value.map(|value| value as i64),
        Err(response) => return response,
    };
    let heartbeat_window_seconds = match integer_argument("heartbeat_window_seconds", None) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let opencode_active_json = object.get("opencode_active_json").cloned();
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
        let wanted = object
            .get("task_id")
            .and_then(Value::as_str)
            .expect("checked above")
            .to_string();
        // Exact id or alias wins; a suffix match is accepted only when exactly
        // one task matches — ambiguous suffixes answer TASK_NOT_FOUND rather
        // than silently guessing.
        let exact = document.tasks.iter().find(|task| {
            task.task_id == wanted || task.aliases.iter().any(|alias| *alias == wanted)
        });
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
