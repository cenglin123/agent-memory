# AM call-surface hardening (final batch audit r4 C1–C4)

## 6-line summary

1. `command_sh` now single-quotes **every** argument; `audit[1]` cannot glob, `#audit` cannot comment, and `$(cmd)`/backticks cannot execute. `command_args` remains the primary lossless argv, and `command_ps`/`command_sh` are the shell forms.
2. `command_ps` uses PowerShell double quotes with backtick-escaped `` ` ``, `$` and `"`; smart quotes (`’`/`‘`), CJK, spaces and backticks stay literal, fixing the `TerminatorExpectedAtEndOfString` failure.
3. `memory_read.max_bytes` (and the shared limit hint) now render bounds through `range_message_for`, which only uses the live schema `minimum`/`maximum`/`default`; deleting a boundary removes it from the hint.
4. The unknown-source `corrected request` is a lossless rewrite of the original document: only `sources` is replaced; `since`/`until`/`order`/`kinds`/`roles`/`limit`/`session_id` and any other key stay byte-for-byte.
5. Tests cover the special-character matrix in both shells (`audit[1]`, `a b`, `#audit`, `O'Brien`, `$(cmd)`, backticks), smart-quote/CJK/`$`/backtick paths in PowerShell with byte-exact argv shims, `max_bytes` boundary removal, and a filtered corrected request that still excludes rows.
6. Docs describe the three forms and the lossless rewrite rule; no version bump, release or install.

## Blocker → fix → test

| blocker | fix | test |
|---|---|---|
| C1 Bash glob/comment/substitution changes IDs | POSIX-quote every arg in `command_sh` | `special_source_ids_survive_every_shell` |
| C2 smart quotes break PowerShell form | double-quoted `command_ps` + backtick escaping | `curly_quote_and_cjk_paths_survive_powershell`, `quoted_config_path_hint_is_executable_in_both_shells` |
| C3 `max_bytes` hint hardcodes `1..=1048576` | `range_message_for` reads schema bounds | `read_max_bytes_hint_follows_the_schema`, `deleted_constraint_disappears_from_the_hint` |
| C4 corrected request drops filters | clone raw request, replace only `sources` | `unknown_source_corrected_request_is_lossless` |

## Falsifiability

- Remove the POSIX quoting → `audit[1]`/`#audit`/`$(cmd)` argv assertions fail.
- Restore single-quoted `command_ps` → smart-quote PowerShell test fails.
- Put `1048576` back into the hint → the no-`maximum` formatter test fails (it asserts the number is absent).
- Rebuild the corrected request from a whitelist → the filter-preservation test fails (the 2099 `since` would be lost and rows would appear).

## Verification (independent target)

- `cargo test --offline --tests --no-fail-fast` — green.
- `cargo test --offline --test call_surface` — 23/23 (PowerShell + Git Bash matrices).
- `cargo test --offline --test p6_cli_surface` — 4/4.
- `cargo test --offline --test recall_kb_device` — 33/33.
- `cargo clippy --offline --all-targets` — exit 0 (pre-existing warnings only).

Host interception of a bare `tools.<tool>` remains **not verified** (no host
sandbox); the server-side evidence is the `-32601` for the registered name and
for `tools.memory_recent`.
