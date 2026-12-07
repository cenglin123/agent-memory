# AM call-surface hardening (final batch audit r5 P1–P3)

## 6-line summary

1. `command_ps` now uses PowerShell **single quotes**, doubling ASCII `'` and smart single quotes `‘`/`’` (`''`, `‘‘`, `’’`); smart double quotes `“`/`”` stay literal. PowerShell 5.1 and 7 both deliver the original argv.
2. Runtime arguments are always quoted: the placeholder heuristic applies only to static examples, so a legal source id such as `<audit>` is never treated as a placeholder. `{x}`, `$x`, `%x%`, `!x`, `A"B` and the four smart-quote forms are covered.
3. The public `memory_search_with_path(config, request, options, config_path)` signature is restored; the raw request travels through the new `memory_search_with_path_and_request`, so existing four-argument callers compile unchanged.
4. `command_args` is documented as the authoritative form; `command_ps`/`command_sh` are generated (and tested) renderings to compare after pasting.
5. The special-character matrix runs Bash, Windows PowerShell 5.1 and PowerShell 7, with argv shims asserting every source id and config path byte-for-byte.
6. `cargo fmt --check` was applied to the changed call-surface files; no version bump, release or install.

## Blocker → fix → test

| blocker | fix | test |
|---|---|---|
| P1 smart double quotes break PowerShell | single-quoted `command_ps` with `''`/`‘‘`/`’’` doubling | `special_source_ids_survive_every_shell`, `curly_quote_and_cjk_paths_survive_powershell` (PS 5.1 + PS 7 + Bash) |
| P2 `<audit>` mistaken for a placeholder | placeholder rule only in `render_display`; `render_args` quotes every arg | `special_source_ids_survive_every_shell` (`<audit>`, `{x}`, `$x`, `%x%`, `!x`, `A"B`) |
| P3 four-arg public API broken | 4-arg `memory_search_with_path` wrapper + new `_and_request` | `four_argument_memory_search_with_path_stays_compatible`, `git grep` |

## Falsifiability

- Switch `ps_quote` back to double quotes → `A“B` / `A”B` argv assertions fail on PS 5.1 and 7.
- Move the placeholder check back into `render_args` → `<audit>` loses its quotes and the argv assertion fails.
- Re-add the fifth mandatory parameter → the four-argument compatibility test no longer compiles.

## Verification (independent target)

- `cargo test --offline --tests --no-fail-fast` — green.
- `cargo test --offline --test call_surface` — 24/24 (Bash + PS 5.1 + PS 7 matrices).
- `cargo test --offline --test p6_cli_surface` — 4/4.
- `cargo test --offline --test recall_kb_device` — 33/33.
- `cargo clippy --offline --all-targets` — exit 0 (pre-existing warnings only).
- `cargo fmt --check` — the changed call-surface files are clean; unrelated pre-existing files remain non-clean under the local rustfmt version.

Host interception of a bare `tools.<tool>` remains **not verified** (no host
sandbox); the server-side evidence is the `-32601` for the registered name and
for `tools.memory_recent`.
