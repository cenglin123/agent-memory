//! Generated call surface and the single source for executable call hints.
//!
//! [`tools_list`] is exactly what the stdio MCP server publishes through
//! `tools/list`. [`surface`] derives every per-tool call form and every
//! property constraint (`enum` / `minimum` / `maximum` / `default`) from that
//! same schema, and [`hint`] builders render the readable fixes for request
//! failures. `recall::{search,read,recent}` call these builders instead of
//! writing prose of their own, so a hint cannot advertise a range, enum or fix
//! that the live schema does not contain.

use crate::recall::contract::{CONTRACT_VERSION, MCP_TOOL_NAMES};
use serde_json::{json, Map, Value};
use std::path::Path;

pub const TASKS_TOOL_LIST: &str = "tasks_list";
pub const TASKS_TOOL_SHOW: &str = "tasks_show";

/// The `memory_read` fix, shared by the surface row and the request error.
pub const MISSING_REF_FIX: &str = "call `memory_search` or `memory_recent` first, then pass \
the returned hit/tail `ref` object as \"ref\"; `session_id` is only a device reuse hint, never a \
substitute for `ref`";

/// The host-JS layer boundary for a bare `tools.<tool>` name. Kept here so the
/// surface, the unknown-tool error and the docs tests use one wording.
pub const HOST_BARE_IS_ERROR: &str =
    "bare `tools.<tool>` is a host-layer mistake and is never sent to the server";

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
        "ocsr_tail": {"type": "integer", "minimum": 1, "maximum": 10000, "default": 200,
            "description": "How many tail lines of the dispatch log to parse (default 200)."},
        "opencode_active_json": {"type": "object",
            "description": "A captured GET /api/session/active payload (data + observed_at). This tool performs no network I/O."},
        "opencode_bindings": {"type": "object",
            "description": "Explicit session-id → task-id bindings for the active payload; unbound sessions are listed as unbound activities."},
        "now": {"type": "integer",
            "description": "Projection reference time as epoch seconds (default: wall clock)."},
        "heartbeat_window_seconds": {"type": "integer", "minimum": 1, "default": 600,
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

/// The live `tools/list` payload. Every request constraint the parsers enforce
/// is published here, including the default the parser applies when the field
/// is omitted; hosts and `surface` read the same object.
pub fn tools_list() -> Value {
    let search_schema = json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "minLength": 1},
            "sources": {"type": "array", "items": {"type": "string"}, "minItems": 1},
            "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
            "offset": {"type": "integer", "minimum": 0, "maximum": 10000, "default": 0},
            "snippet_bytes": {"type": "integer", "minimum": 1, "maximum": 8192, "default": 400},
            "session_id": {"type": "string", "minLength": 1, "maxLength": 200},
            "domain": {"type": "string", "minLength": 1, "maxLength": 64},
            "related_hops": {"type": "integer", "minimum": 1, "maximum": 2},
            "mode": {"type": "string", "enum": ["auto", "exact", "hybrid", "legacy"], "default": "auto"},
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
            "order": {"type": "string", "enum": ["newest", "oldest", "relevance"], "default": "newest"},
            "group_by_session": {"type": "boolean", "default": false},
            "budget": {
                "type": "object",
                "properties": {
                    "max_bytes_per_source": {"type": "integer", "minimum": 8192, "maximum": 1073741824, "default": 33554432},
                    "max_elapsed_ms_per_source": {"type": "integer", "minimum": 4000, "maximum": 600000, "default": 20000},
                    "kb_top_k": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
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
            "context_before": {"type": "integer", "minimum": 0, "maximum": 1000, "default": 0},
            "context_after": {"type": "integer", "minimum": 0, "maximum": 1000, "default": 0},
            "max_bytes": {"type": "integer", "minimum": 1, "maximum": 1048576, "default": 8192},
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
            "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50}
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
            "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 5},
            "session_kinds": {
                "type": "array",
                "items": {"type": "string", "enum": ["interactive", "worker", "unknown"]},
                "minItems": 1,
                "default": ["interactive"]
            },
            "exclude_session_ids": {
                "type": "array",
                "items": {"type": "string", "minLength": 1},
                "minItems": 1
            },
            "since": {"type": "string", "minLength": 1},
            "tail_turns": {"type": "integer", "minimum": 0, "maximum": 20, "default": 0},
            "tail_roles": {
                "type": "array",
                "items": {"type": "string", "enum": ["user", "assistant", "tool"]},
                "minItems": 1,
                "default": ["user", "assistant"]
            },
            "max_chars_per_turn": {"type": "integer", "minimum": 1, "maximum": 8000, "default": 800},
            "max_bytes": {"type": "integer", "minimum": 1, "maximum": 4194304, "default": 65536}
        },
        "additionalProperties": false
    });
    json!({
        "tools": [
            {
                "name": MCP_TOOL_NAMES[0],
                "description": "Read-only unified recall across KB, device notes, OpenCode, Codex, Claude Code, WorkBuddy and DSH history; optional session_id filtering, no Archive required. Identifier lookups (error codes, paths, version numbers, parameters, session ids) use mode=\"exact\": the local trigram index with AND-ed terms, filters (since/until/roles/kinds/session_kinds), ordering (newest/oldest/relevance) and group_by_session. Conceptual, fuzzy or reworded recall uses the default mode: full-text bm25 and local conversation vectors fused by rank, deduped by session; it accepts since/until/roles/kinds/session_kinds, and order or group_by_session makes it run as exact (detail.resolved_mode says which path answered). A source without an index reports INDEX_REQUIRED for those requests; the detail block carries the complete `agent-memory index --config <recall.json> --source <id>` command to run. mode=\"legacy\" forces the old scan and rejects those keys. Use memory_read on a hit ref to fetch the surrounding text; context=\"turn\" returns the whole turn where the source proves turn order. When a result set is empty, check source_status[].detail.coverage first: the index may be behind the source data (stale_since).",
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

pub fn tool_names() -> Vec<String> {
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

fn tool_row(name: &str) -> Option<Value> {
    tools_list()["tools"]
        .as_array()?
        .iter()
        .find(|tool| tool["name"] == json!(name))
        .cloned()
}

fn property(tool: &str, key: &str) -> Option<Value> {
    tool_row(tool)?["inputSchema"]["properties"]
        .get(key)
        .cloned()
}

fn required_fields(tool: &str) -> Vec<String> {
    tool_row(tool)
        .and_then(|row| {
            row["inputSchema"]["required"].as_array().map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// The live schema's enum for a top-level field or its array `items.enum`.
/// Empty means the schema declares no fixed values (the caller must not
/// invent a list).
pub fn enum_values(tool: &str, key: &str) -> Vec<String> {
    let Some(property) = property(tool, key) else {
        return Vec::new();
    };
    let values = property
        .get("enum")
        .or_else(|| property.get("items").and_then(|items| items.get("enum")));
    values
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// One enum hint for every request field. With no schema values it points at
/// `surface` instead of listing a constant table.
pub fn enum_message(label: &str, values: &[String]) -> String {
    if values.is_empty() {
        format!(
            "{label}: the live schema declares no value list; run `agent-memory surface --json` for the current constraint"
        )
    } else {
        format!(
            "{label} must be one of {}; run `agent-memory surface --json` for the schema",
            values.join(", ")
        )
    }
}

pub fn mcp_name(tool: &str) -> String {
    format!("mcp__agent-memory__{tool}")
}

pub fn host_js_name(tool: &str) -> String {
    format!("tools[\"agent-memory\"].{tool}")
}

#[derive(Clone, Copy)]
enum Shell {
    PowerShell,
    Posix,
}

fn is_placeholder(arg: &str) -> bool {
    arg.len() > 2 && arg.starts_with('<') && arg.ends_with('>')
}

/// PowerShell single-quoted literal. PowerShell 5.1 and 7 treat ASCII `'` and
/// the smart single quotes U+2018/U+2019 as single-quote delimiters, so all
/// three are doubled (`''`, `‘‘`, `’’`). Smart double quotes U+201C/U+201D are
/// literal inside this form; double-quoted literals would treat them as
/// delimiters (P1).
fn ps_quote(arg: &str) -> String {
    format!(
        "'{}'",
        arg.replace('\'', "''")
            .replace('‘', "‘‘")
            .replace('’', "’’")
    )
}

/// POSIX single-quoted literal. Every argument is quoted unconditionally:
/// `audit[1]` must not glob, `#audit` must not start a comment, and `$(cmd)` /
/// backticks must not execute.
fn sh_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Machine command form: **every** argument is quoted, including values that
/// look like documentation placeholders (`<audit>` is a legal source id).
fn render_args(args: &[String], shell: Shell) -> String {
    let mut rendered = String::from("agent-memory");
    for arg in args {
        rendered.push(' ');
        rendered.push_str(&match shell {
            Shell::PowerShell => ps_quote(arg),
            Shell::Posix => sh_quote(arg),
        });
    }
    rendered
}

/// Windows native command-line quoting (the CRT rules): a run of backslashes
/// is literal unless it precedes `"`, where it is doubled and the quote is
/// escaped as `\"`. Used only by the PowerShell 5.1 `--%` form.
fn cmd_quote(arg: &str) -> String {
    let chars: Vec<char> = arg.chars().collect();
    let mut out = String::from("\"");
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let mut j = i;
            while j < chars.len() && chars[j] == '\\' {
                j += 1;
            }
            let count = j - i;
            if j < chars.len() && chars[j] == '"' {
                out.push_str(&"\\".repeat(2 * count));
                out.push_str("\\\"");
                i = j + 1;
            } else {
                out.push_str(&"\\".repeat(count));
                i = j;
            }
        } else if chars[i] == '"' {
            out.push_str("\\\"");
            i += 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out.push('"');
    out
}

/// PowerShell 5.1 native-argv-safe form. `--%` stops PowerShell parsing, and
/// the rest is passed through the Windows CRT rules, so ASCII `"`, an empty
/// argument, trailing spaces and `%VAR%` survive. PowerShell 7's `--%` does not
/// take the same path; it uses [`render_args`] instead.
fn render_stop_parsing(args: &[String]) -> String {
    let mut rendered = String::from("agent-memory --%");
    for arg in args {
        rendered.push(' ');
        rendered.push_str(&cmd_quote(arg));
    }
    rendered
}

/// Whether the PowerShell string forms can preserve this literal. Windows
/// PowerShell 5.1 expands `%VAR%` inside `--%`, and a trailing `\` or any
/// double/smart quote changes the native command-line boundary; those values
/// are argv-only. ASCII `'`, `$`, backtick, `#`, `[`/`]`, CJK and spaces are
/// safe (verified against a native process).
pub fn ps_safe(value: &str) -> bool {
    !value
        .chars()
        .any(|ch| matches!(ch, '"' | '“' | '”' | '‘' | '’' | '%') || ch.is_control())
        && !value.ends_with('\\')
}

/// The note carried when PowerShell string forms are omitted.
pub const PS_UNSAFE_NOTE: &str = "this request contains characters Windows PowerShell cannot faithfully pass to a native program; exec `command_args` directly";

/// Readable hint form: plain tokens carry no quotes. This is display text, not
/// an executable command; `command_args`/`command_ps`/`command_pwsh`/`command_sh`
/// are the authoritative forms.
fn render_display(args: &[String]) -> String {
    let mut rendered = String::from("agent-memory");
    for arg in args {
        rendered.push(' ');
        let needs_quotes = !is_placeholder(arg)
            && (arg.is_empty()
                || arg.chars().any(|ch| {
                    ch.is_whitespace()
                        || matches!(
                            ch,
                            '\'' | '"'
                                | '{'
                                | '}'
                                | '$'
                                | '`'
                                | '\\'
                                | ';'
                                | '&'
                                | '|'
                                | '<'
                                | '>'
                                | '('
                                | ')'
                        )
                }));
        if needs_quotes {
            rendered.push_str(&ps_quote(arg));
        } else {
            rendered.push_str(arg);
        }
    }
    rendered
}

fn cli_example(tool: &str) -> (Vec<String>, Vec<&'static str>, &'static str) {
    match tool {
        "memory_search" => (
            vec![
                "memory_search".into(),
                "--config".into(),
                "<recall.json>".into(),
                "--request".into(),
                "{\"query\":\"needle\"}".into(),
            ],
            vec!["results", "source_status", "errors", "warnings", "pagination"],
            "mode \"legacy\" rejects since/until/roles/kinds/session_kinds/order/group_by_session; mode \"hybrid\" rejects order/group_by_session; the default mode accepts every key. An unindexed source that needed the index reports INDEX_REQUIRED with the complete index command in detail.",
        ),
        "memory_read" => (
            vec![
                "memory_read".into(),
                "--config".into(),
                "<recall.json>".into(),
                "--request".into(),
                "{\"ref\":<ref>}".into(),
            ],
            vec!["segments", "text", "text_range", "range_sha256", "truncated", "warnings"],
            MISSING_REF_FIX,
        ),
        "memory_recent" => (
            vec![
                "memory_recent".into(),
                "--config".into(),
                "<recall.json>".into(),
                "--request".into(),
                "{\"limit\":5,\"tail_turns\":2}".into(),
            ],
            vec!["sessions", "source_status", "errors", "warnings"],
            "request is optional; omitted --request with empty stdin means the documented defaults.",
        ),
        "memory_qualified" => (
            vec![
                "learning".into(),
                "qualified".into(),
                "--root".into(),
                "<learning-root>".into(),
                "--json".into(),
            ],
            vec!["qualified", "total", "count", "root", "ok"],
            "CLI equivalent of the MCP tool; the MCP root is always <recall-dir>/learning.",
        ),
        "tasks_list" => (
            vec![
                "tasks".into(),
                "--json".into(),
                "--am-learning-root".into(),
                "<learning-root>".into(),
            ],
            vec!["tasks", "unbound_activities", "sources", "observer"],
            "at least one explicit source flag is required (--am-learning-root, --kanban-db, --ocsr-log, or --opencode-active-json).",
        ),
        "tasks_show" => (
            vec![
                "tasks".into(),
                "show".into(),
                "<task_id>".into(),
                "--json".into(),
                "--am-learning-root".into(),
                "<learning-root>".into(),
            ],
            vec!["task", "observer"],
            "at least one explicit source flag is required; unknown/ambiguous ids return task=null and exit 1.",
        ),
        _ => (vec![tool.to_string()], Vec::new(), ""),
    }
}

/// The generated call surface. `properties` is the live `inputSchema.properties`
/// object verbatim, so enum/range/default cannot be lost on the way out.
pub fn surface() -> Value {
    let list = tools_list();
    let tools = list["tools"].as_array().cloned().unwrap_or_default();
    let mut rows = Vec::new();
    for tool in &tools {
        let name = tool["name"].as_str().unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        let schema = &tool["inputSchema"];
        let required = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let optional = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|properties| {
                properties
                    .keys()
                    .filter(|key| !required.iter().any(|required| required == *key))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let properties = schema
            .get("properties")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let (args, output_keys, note) = cli_example(&name);
        let mut fixes = Map::new();
        match name.as_str() {
            "memory_read" => {
                fixes.insert("missing_ref".into(), json!(missing_ref_message(false)));
                fixes.insert(
                    "missing_ref_with_session_id".into(),
                    json!(missing_ref_message(true)),
                );
            }
            "memory_recent" => {
                fixes.insert(
                    "limit_out_of_range".into(),
                    json!(recent_limit_message(None)),
                );
                fixes.insert(
                    "limit_out_of_range_25".into(),
                    json!(recent_limit_message(Some(25))),
                );
            }
            _ => {}
        }
        let mut row = json!({
            "tool": name,
            // `tools/list` returns the bare wire name; it is also what
            // `tools/call.params.name` takes.
            "mcp_wire": name,
            // Host registration name (what Hermes/Claude expose to the model).
            "mcp": mcp_name(&name),
            "mcp_registered": mcp_name(&name),
            "host_js": host_js_name(&name),
            "cli": render_display(&args),
            "cli_example": render_display(&args),
            "cli_args": args,
            // The complete inputSchema, not only its properties.
            "input_schema": schema.clone(),
            "type": schema.get("type").cloned().unwrap_or(Value::Null),
            "additionalProperties": schema
                .get("additionalProperties")
                .cloned()
                .unwrap_or(Value::Null),
            "required": required,
            "optional": optional,
            "properties": properties,
            "output_keys": output_keys,
            "note": note,
            "fixes": Value::Object(fixes),
        });
        if let Some(uri) = schema.get("$schema") {
            row["$schema"] = uri.clone();
        }
        rows.push(row);
    }
    json!({
        "schema": "agent-memory/call-surface@1",
        "contract_version": CONTRACT_VERSION,
        "surfaces": {
            "mcp_wire": "<tool>",
            "host_registered": "mcp__agent-memory__<tool>",
            "host_js": "tools[\"agent-memory\"].<tool>",
            "cli": "agent-memory <tool> ...",
        },
        "name_layers": {
            // `tools/call.params.name` takes this bare name (the value from
            // `tools/list`); `mcp__agent-memory__<tool>` is the host
            // registration form and is rejected by the stdio server.
            "mcp_wire": "<tool>",
            "host_registered": "mcp__agent-memory__<tool>",
            "host_js": "tools[\"agent-memory\"].<tool>",
            "host_bare": HOST_BARE_IS_ERROR,
        },
        "tools": rows,
    })
}

pub fn missing_ref_message(has_session_id: bool) -> String {
    let required = required_fields("memory_read");
    let required = if required.is_empty() {
        "ref".to_string()
    } else {
        required.join(", ")
    };
    if has_session_id {
        format!("{required} is required; session_id is not a reference. {MISSING_REF_FIX}")
    } else {
        format!("{required} is required; {MISSING_REF_FIX}")
    }
}

pub fn required_key_message(key: &str) -> String {
    format!("{key} is required; run `agent-memory surface --json` for required/optional parameters")
}

pub fn recent_limit_message(got: Option<i64>) -> String {
    let limit = property("memory_recent", "limit").unwrap_or_else(|| json!({}));
    recent_limit_message_for(&limit, got)
}

/// Render the limit fix from whatever constraints the schema actually has.
/// Missing bounds are omitted; there is deliberately no fallback constant, so
/// deleting `maximum` from the schema also deletes it from the hint (the
/// audit's delete-constraint experiment).
pub fn recent_limit_message_for(limit: &Value, got: Option<i64>) -> String {
    range_message_for(limit, "limit", Some("limit"), got)
}

/// Integer-range hint for any tool field. The bounds come only from the live
/// schema property; a missing `minimum`/`maximum` is omitted, never replaced by
/// a constant.
pub fn range_message(
    tool: &str,
    key: &str,
    label: &str,
    retry_key: Option<&str>,
    got: Option<i64>,
) -> String {
    let property = property(tool, key).unwrap_or_else(|| json!({}));
    range_message_for(&property, label, retry_key, got)
}

pub fn range_message_for(
    property: &Value,
    label: &str,
    retry_key: Option<&str>,
    got: Option<i64>,
) -> String {
    let min = property.get("minimum").and_then(Value::as_i64);
    let max = property.get("maximum").and_then(Value::as_i64);
    let default = property.get("default").and_then(Value::as_i64);
    let range = match (min, max) {
        (Some(min), Some(max)) => format!("between {min} and {max}"),
        (Some(min), None) => format!("at least {min}"),
        (None, Some(max)) => format!("at most {max}"),
        (None, None) => "an integer".to_string(),
    };
    let mut message = format!("{label} must be {range}");
    if let Some(default) = default {
        message.push_str(&format!(" (default {default})"));
    }
    if let Some(value) = got {
        message.push_str(&format!("; got {value}"));
        if let (Some(max), Some(key)) = (max, retry_key) {
            message.push_str(&format!("; retry with {{\"{key}\":{max}}}"));
        }
    }
    message.push_str("; run `agent-memory surface --json` for the schema");
    message
}

pub fn unknown_source_message(
    source_id: Option<&str>,
    configured: &[String],
    label: &str,
    corrected: Option<&Value>,
) -> String {
    let list = if configured.is_empty() {
        "(none)".to_string()
    } else {
        configured.join(", ")
    };
    let mut message = match source_id {
        Some(id) => {
            format!("source {id} is not configured or is disabled; configured {label}: {list}")
        }
        None => format!("source is not configured or is disabled; configured {label}: {list}"),
    };
    if let Some(corrected) = corrected {
        message.push_str(&format!("; corrected request: {corrected}"));
    }
    message.push_str("; run `agent-memory surface --json` for the schema");
    message
}

pub fn unknown_key_message(path: &str, allowed: &[&str], corrected: Option<&str>) -> String {
    let mut message = format!(
        "unknown request key: {path}; allowed keys: {}",
        allowed.join(", ")
    );
    if let Some(corrected) = corrected {
        message.push_str(&format!("; corrected request: {corrected}"));
    }
    message.push_str("; run `agent-memory surface --json` for the schema");
    message
}

pub fn unknown_tool_message(name: &str) -> String {
    let available = tool_names().join(", ");
    let fix = tool_names()
        .iter()
        .find(|tool| {
            name == tool.as_str()
                || name == mcp_name(tool)
                || name.ends_with(&format!(".{tool}"))
                || name.ends_with(&format!("[\"{tool}\"]"))
        })
        .map(|tool| {
            format!(
                "`tools/call.params.name` uses the bare wire name `{tool}` (from `tools/list`); the host registration name is `{}`; host JS uses `{}`; {HOST_BARE_IS_ERROR}",
                mcp_name(tool),
                host_js_name(tool)
            )
        })
        .unwrap_or_else(|| {
            format!(
                "`tools/call.params.name` uses the bare wire name from `tools/list`; hosts may register it as `mcp__agent-memory__<tool>`; host JS uses `tools[\"agent-memory\"].<tool>`; {HOST_BARE_IS_ERROR}"
            )
        });
    format!(
        "unknown tool: {name}; available tools: {available}; {fix}; run `agent-memory surface --json` for exact strings"
    )
}

pub struct IndexHint {
    pub hint: String,
    /// Shell-free argv: the primary, lossless form.
    pub command_args: Vec<String>,
    /// Windows PowerShell 5.1 form, only when every argument is `ps_safe`.
    pub command_ps: Option<String>,
    /// PowerShell 7 form, only when every argument is `ps_safe`.
    pub command_pwsh: Option<String>,
    /// POSIX-sh escaped form (`'` → `'\''`), every argument quoted.
    pub command_sh: String,
    /// Backwards-compatible alias for `command_pwsh`.
    pub command: Option<String>,
    /// Set when the PowerShell forms are omitted; points at `command_args`.
    pub note: Option<&'static str>,
}

fn finish_index_hint(hint: String, command_args: Vec<String>) -> IndexHint {
    let safe = command_args.iter().all(|arg| ps_safe(arg));
    let (command_ps, command_pwsh, note) = if safe {
        (
            Some(render_stop_parsing(&command_args)),
            Some(render_args(&command_args, Shell::PowerShell)),
            None,
        )
    } else {
        (None, None, Some(PS_UNSAFE_NOTE))
    };
    let command_sh = render_args(&command_args, Shell::Posix);
    IndexHint {
        hint,
        command_args,
        command: command_pwsh.clone(),
        command_ps,
        command_pwsh,
        command_sh,
        note,
    }
}

fn friendly_path(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    absolute.to_string_lossy().to_string()
}

pub fn index_required_hint(
    config_path: Option<&Path>,
    source_id: &str,
    index_enabled: bool,
) -> IndexHint {
    let config = config_path
        .map(friendly_path)
        .unwrap_or_else(|| "<recall.json>".to_string());
    let command_args: Vec<String> = vec![
        "index".into(),
        "--config".into(),
        config.clone(),
        "--source".into(),
        source_id.to_string(),
    ];
    let all_args: Vec<String> = vec!["index".into(), "--config".into(), config];
    let safe = command_args.iter().all(|arg| ps_safe(arg));
    let display = render_display(&command_args);
    let hint = if !safe {
        format!("{PS_UNSAFE_NOTE}; `{display}`")
    } else if index_enabled {
        format!(
            "run `{display}` (or `{}` for every source)",
            render_display(&all_args)
        )
    } else {
        format!("source {source_id} has index=false; set \"index\": true and run `{display}`")
    };
    finish_index_hint(hint, command_args)
}

/// `index-health` repair hint. It carries the same executable `--config` path
/// as `INDEX_REQUIRED`, plus the explicit `--source` and optional `--rebuild`.
pub fn index_repair_hint(
    config_path: Option<&Path>,
    source_id: &str,
    rebuild: bool,
    reason: Option<&str>,
) -> IndexHint {
    let config = config_path
        .map(friendly_path)
        .unwrap_or_else(|| "<recall.json>".to_string());
    let mut command_args: Vec<String> = vec![
        "index".into(),
        "--config".into(),
        config,
        "--source".into(),
        source_id.to_string(),
    ];
    if rebuild {
        command_args.push("--rebuild".into());
    }
    let safe = command_args.iter().all(|arg| ps_safe(arg));
    let display = render_display(&command_args);
    let hint = if !safe {
        format!("{PS_UNSAFE_NOTE}; `{display}`")
    } else {
        match reason {
            Some(reason) => format!("run `{display}` ({reason})"),
            None => format!("run `{display}`"),
        }
    };
    finish_index_hint(hint, command_args)
}
