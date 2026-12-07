# AM call-surface hardening (final batch audit A/F)

## 6-line summary

1. `surface` now carries the complete `inputSchema` per tool (`input_schema`, top-level `type`, `additionalProperties`, `$schema` when present) in addition to `properties`; the stdio test asserts byte equality with `tools/list`.
2. Every readable limit hint is rendered from the live schema with no fallback constants: delete `memory_recent.limit.maximum` and the hint says `at least 1` with no `20`/retry value; the delete-constraint experiment is a test.
3. Command hints are PowerShell-safe: single quotes are doubled (`'O''Brien config.json'`), the same argv is available as `command_args`, and a real quoted/space path is executed both through `command_args` and through `powershell -Command`.
4. `index-health` repair hints now carry `agent-memory index --config <path> --source <id> [--rebuild]` plus `command`/`command_args`; the CLI threads its actual `--config` into `health_report_with_path`.
5. The three name layers are documented and tested: MCP wire name is the bare `memory_recent` from `tools/list`; `mcp__agent-memory__memory_recent` is only the host registration name and returns `-32601` if used as a wire name; `tools["agent-memory"].memory_recent` is host JS.
6. Docs (CLI + Skill + requests) were corrected accordingly; no version bump, release or install.

## Blocker → fix → test

| blocker | fix | test |
|---|---|---|
| surface missing top-level `type` / `additionalProperties` | row carries `input_schema` (full), `type`, `additionalProperties`, `$schema` | `surface_exports_full_constraints_from_the_live_schema`, `surface_properties_match_the_live_mcp_schema_exactly`, `surface_lists_every_tool_in_all_three_forms` |
| hint hardcodes `1..=20` when `maximum` deleted | `recent_limit_message_for` renders only present `minimum`/`maximum`/`default`; no fallback | `deleted_constraint_disappears_from_the_hint` |
| quoted/space config path breaks PowerShell | `shell_token` doubles `'` and quotes spaces/quotes/JSON; `command_args` remains authoritative | `quoted_config_path_hint_is_executable` (runs `command_args` and `powershell -Command`) |
| `index-health` hint lacks `--config` | `index_repair_hint` + `health_report_with_path`; CLI passes the real path | `index_health_repair_hint_carries_config_and_runs` |
| docs call `mcp__agent-memory__*` the stdio wire name | docs + `surface.name_layers` distinguish bare wire / host registration / host JS | `the_registered_name_is_not_the_stdio_wire_name`, `an_unknown_tool_explains_the_host_js_and_mcp_forms` |

## Falsifiability

- Delete a schema constraint in a test copy → `recent_limit_message_for` omits it; the test asserts no `20` and no stale retry.
- Remove the complete `inputSchema` projection → the deep `input_schema` equality fails.
- Remove the quote escaping → `quoted_config_path_hint_is_executable` fails in PowerShell.
- Remove `--config` from the repair hint → `index_health_repair_hint_carries_config_and_runs` fails (and the CLI hint no longer contains the fixture path).

## Verification (independent target)

- `cargo test --offline --tests --no-fail-fast` — green.
- `cargo test --offline --test call_surface` — 15/15.
- `cargo test --offline --test p6_cli_surface` — 4/4.
- `cargo test --offline --test recall_kb_device` — 33/33.
- `cargo clippy --offline --all-targets` — exit 0 (pre-existing warnings only).

Host interception of a bare `tools.<tool>` is still **not verified**: no host
sandbox is attached. The server-side evidence is the `-32601` answered for the
host registration name and for `tools.memory_recent`; the host layer that would
reject a bare `tools.<tool>` before transport is outside this process.
