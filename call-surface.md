# AM call-surface hardening (final batch audit r3 A1/A2/A3)

## 6-line summary

1. Index hints now expose three executable forms: `command_args` (lossless argv, primary), `command_ps` (PowerShell `''` escaping) and `command_sh` (POSIX `'\''` escaping); the readable `hint` keeps the PowerShell form for compatibility.
2. The quoted-path test runs the same `O'Brien dir/O'Brien config.json` through PowerShell and Git Bash, both exit 0, and argv shims assert the config path each shell delivered is byte-identical to the original.
3. Both `index-health` `metadata_unavailable` branches (`state == "old"` and `!metadata_columns`) and `schema_stale` now emit `command_args`/`command_ps`/`command_sh` with `--config --source [--rebuild]`; tests execute each branch's own hint, then re-check `index-health`.
4. Every enum hint now reads the live schema: `mode`, `order`, `context`, `state`, `roles`, `kinds`, `session_kinds`, `tail_roles`. With no schema `enum`, the message names no values and points at `surface --json`.
5. Runtime error tests assert the message equals `enum_message(label, enum_values(tool, key))`, so a hardcoded table cannot pass; a formatter test with an empty enum asserts none of the removed values appear.
6. Docs describe `command_args`/`command_ps`/`command_sh` and the schema-derived enum rule; no version bump, release or install.

## Blocker → fix → test

| blocker | fix | test |
|---|---|---|
| A1 Bash rejects `''` quoting | `command_ps` (`''`) + `command_sh` (`'\''`) + `command_args`; argv is primary | `quoted_config_path_hint_is_executable_in_both_shells` (real PowerShell, real Git Bash, argv shims) |
| A2 `index-health` old-layout hint bare | both `metadata_unavailable` branches use `insert_index_repair` | `index_health_metadata_unavailable_hint_is_executable` |
| A2 old-schema hint | `schema_stale` uses the same repair builder | `index_health_schema_stale_hint_is_executable` |
| A3 hint lists deleted enum | `enum_values` + `enum_message`; all enum sites read the schema | `deleted_enum_disappears_from_the_hint`, `runtime_enum_errors_equal_the_surface_hint` |

## Falsifiability

- Revert POSIX escaping to `''` → the Git Bash execution or the shim argv assertion fails.
- Remove `command_sh`/`command_ps` → the corresponding field assertions fail.
- Remove `--config` from a repair hint → that branch's test fails to execute its own `command_args`.
- Put an enum constant back into a hint → `runtime_enum_errors_equal_the_surface_hint` fails (it compares against `enum_values`); deleting the schema enum leaves no values in `enum_message`.

## Verification (independent target)

- `cargo test --offline --tests --no-fail-fast` — green.
- `cargo test --offline --test call_surface` — 19/19 (both shells).
- `cargo test --offline --test p6_cli_surface` — 4/4.
- `cargo test --offline --test recall_kb_device` — 33/33.
- `cargo clippy --offline --all-targets` — exit 0 (pre-existing warnings only).

Host interception of a bare `tools.<tool>` remains **not verified** (no host
sandbox); the server-side evidence is the `-32601` for the registered name and
for `tools.memory_recent`.
