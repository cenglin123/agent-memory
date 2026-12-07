# AM call-surface hardening (audit rework)

## 6-line summary

1. `agent-memory surface --json` now derives every tool's full `properties` object from the live `tools_list()` schema, including `enum`, `minimum`, `maximum`, `default`, `minItems` and nested `items.enum`; the test deep-compares it with a real stdio `tools/list`.
2. The live `inputSchema` now publishes the defaults and bounds the parsers apply: `memory_recent.limit` `1..=20` default `5`, `memory_qualified.limit` default `50`, `memory_search.limit` default `10`, `budget.max_bytes_per_source` `8192..=1073741824` default `33554432`, plus read/tasks defaults.
3. Request-failure hints are rendered by the same `call_surface` module that builds the surface: `memory_read` missing `ref`, unknown tool, and `memory_recent` `limit=25` have one source, asserted by equality against `surface.tools[...].fixes`.
4. `INDEX_REQUIRED` now carries the complete command with the real config path (`agent-memory index --config <actual> --source <id>`) plus `command`/`command_args`; the test executes those args and re-runs the original query successfully.
5. Unknown source and unknown key hints include a literal corrected JSON request; the tests parse and execute it. Surface examples are executable: every `cli_args` row runs in the sandbox, including a real `ref` and a real task id.
6. Docs and the Skill distinguish the three name layers (MCP wire name, host-JS form, bare `tools.<tool>` host-layer error) and use the `--config` index form; `docs/recall.md` and `source-noise.md` attribution are corrected.

## Audit blocker → fix → falsifiable test

| blocker | fix | test |
|---|---|---|
| B1 surface loses enum/range/default | `surface()` copies `inputSchema.properties` verbatim; schemas gained the missing defaults/bounds | `surface_exports_full_constraints_from_the_live_schema`, `surface_properties_match_the_live_mcp_schema_exactly` |
| B1 real 8191/8192 behaviour | schema publishes `8192..=1073741824`; real calls checked | `budget_byte_boundary_matches_the_schema` |
| B1 `limit=5` default | schema publishes `default: 5`; real call returns exactly 5 of 6 sessions | `recent_limit_default_is_five_and_25_is_rejected` |
| B2 three hints written twice | `missing_ref_message`, `unknown_tool_message`, `recent_limit_message` live in `call_surface` and are exported as `fixes` | `every_tool_accepts_a_legal_sample_and_rejects_an_illegal_one`, `unknown_source_and_unknown_key_hints_are_executable` |
| B2 `limit=25` regression | dedicated rejection case | `recent_limit_default_is_five_and_25_is_rejected`, `every_tool...` |
| B2 name-layer boundary | `surface.name_layers` + `HOST_BARE_IS_ERROR`; docs state the host layer cannot be verified server-side | `an_unknown_tool_explains_the_host_js_and_mcp_forms`, `surface_lists_every_tool_in_all_three_forms` |
| B3 index hint not executable | real `--config` path + `command`/`command_args` | `index_required_hint_is_executable_with_the_real_config` |
| B3 unknown source/key not executable | corrected JSON request in the message | `unknown_source_and_unknown_key_hints_are_executable` |
| Suggestion: docs index example | `--config <recall.json>` in `docs/cli.md`, `SKILL.md`, `references/requests.md`, `docs/recall.md` | `surface_examples_are_executable_in_the_sandbox` (surface examples) |

## Falsifiability

- Deleting any exported `enum` / `minimum` / `maximum` / `default` makes
  `surface_exports_full_constraints_from_the_live_schema` or the deep comparison
  fail; the deep comparison would still pass if both sides lost the field, so
  the hard-coded assertions pin the values.
- Making `ref` optional changes `required` and the missing-ref fix, failing
  `every_tool...` and the surface/fix equality test.
- Removing the real config path from the index hint fails
  `index_required_hint_is_executable_with_the_real_config` (the command would
  exit 2, and the hint would no longer contain the fixture path).
- Removing the corrected request fails the executable retry tests.

## Verification (on the committed tree)

- `cargo test --offline --test call_surface` — 11/11.
- `cargo test --offline --tests --no-fail-fast` — green (independent target dir).
- `cargo test --offline --test p6_cli_surface` — 4/4.
- `cargo test --offline --test recall_kb_device` — green.
- `cargo clippy --offline --all-targets` — exit 0 (pre-existing warnings only).

Host-level interception of a bare `tools.<tool>` name is **not verified**: no
host sandbox is attached to this suite. The server-side evidence is that a
simulated wire name `tools.memory_recent` returns `-32601` with the host-JS and
MCP forms; the host layer that would reject the bare name before transport is
outside this process.
