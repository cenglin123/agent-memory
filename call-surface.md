# AM call-surface hardening

## 6-line summary

1. Added `agent-memory surface --json`, generated from the live MCP `tools/list` schemas; every tool has exact MCP (`mcp__agent-memory__<tool>`), host-JS (`tools["agent-memory"].<tool>`) and CLI strings plus required/optional/output keys.
2. `memory_read` missing `ref` (including `{"session_id": ...}`) now says to obtain a returned `ref` from `memory_search` / `memory_recent`; the CLI carries it in `detail.hint`, MCP in `error.message`.
3. Unknown keys list the allowed keys; `mode="legacy"` / `"hybrid"` rejections list the keys that mode accepts; unknown sources name the configured sources; enum lists name accepted values.
4. `INDEX_REQUIRED` names `agent-memory index --source <id>`; CLI `--task` on a memory command is rejected with a redirect; MCP unknown tools explain `tools["agent-memory"].<tool>` and `surface`.
5. Added `tests/call_surface.rs`: surface/`tools/list` consistency, legal and illegal samples for every tool, historical regressions, a respawned stdio session, and one real MCP `tools/call` per tool.
6. Updated `docs/cli.md` and the agent-memory Skill to point at `surface` instead of hand-written invocation strings; no version bump, release or install.

## Misuse → fix → test

| misuse | now | test |
|---|---|---|
| `memory_read` with `session_id` instead of `ref` | hint: call `memory_search`/`memory_recent` and pass the returned `ref` | `every_tool_accepts_a_legal_sample_and_rejects_an_illegal_one`, `historical_misuses_are_regressions_with_hints` |
| `tools.memory_recent(...)` in code execution | unknown-tool error names `tools["agent-memory"].<tool>`, available tools and `surface --json` | `an_unknown_tool_explains_the_host_js_and_mcp_forms` |
| unknown request key / `items` | message lists `allowed keys` | unknown-key case, `memory_recent` illegal sample |
| `mode` + incompatible key | message lists the keys that mode accepts | `historical_misuses_are_regressions_with_hints` |
| `INDEX_REQUIRED` | `detail.exact.hint` = `agent-memory index --source <id>` | `historical_misuses...` |
| unknown `sources` | error lists configured source ids | `historical_misuses...` |
| enum (`roles`/`kinds`/`session_kinds`) | error lists accepted values | `historical_misuses...` |
| CLI `--task` ghost | usage error redirects to `tasks`/`learning task`, mentions `surface` | `historical_misuses...` |
| respawned MCP session / bare `INVALID_REQUEST` | MCP `error.message` includes the request error and hint | `a_respawned_stdio_session_returns_an_explained_error` |

## Verification

- `cargo test --offline --test call_surface` — 6/6, including one `tools/call` per tool and the real stdio `tools/list` schema comparison.
- `cargo test --offline --tests` — green.
- `cargo test --offline --no-fail-fast --features test-hooks` — green.
- `cargo clippy --offline --all-targets` — exit 0 (pre-existing warnings only).
- `python scripts/check_all.py --quiet`, `python scripts/audit.py check`, `python scripts/changelog.py titles --limit 5` — green.
- The tree also contained unrelated in-progress full-text/archive changes from another session; they were not touched here.
