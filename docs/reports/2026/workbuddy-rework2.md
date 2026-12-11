# WorkBuddy rework 2 (`AM-WB-REWORK-2-20261206`)

Audit target: `f813f51` (base `23bc6d3`), second-round verdict `FAIL`.
This rework closes the two remaining blockers; blocker 3 (identity) was already
closed and is unchanged. No version bump, release, install or live
`recall.json` change.

## 5-line summary

1. Every WorkBuddy read entry point now uses the same protected open: index build (including watermark probes/identity), directed `session_id` hint, `memory_recent` head/tail and readback; no WorkBuddy path calls `File::open` before validation.
2. Windows re-checks the opened handle's final path; Unix compares the validated `dev`+`ino` with the opened handle via `fstat`, rejecting a validation/open identity mismatch.
3. Context readback no longer scans from the file head: it reads the directly addressed target and bounded regions around it, with an 8 MiB cumulative scan cap plus per-side `max_bytes` retention.
4. Cutting a context scan or retention window returns the collected segments with `truncated` (`context_truncated`) instead of growing memory.
5. Counterexample tests cover a root-outside link in `session_id_hint`/`recent`, an injected identity mismatch, and a projectionless following window that exhausts the scan budget; default and `test-hooks` suites, clippy and boundary checks pass.

## Blocker 1 — carrier validation bypass

- `src/recall/providers/workbuddy.rs`
  - `session_id_hint(root, rel)` now opens through `open_carrier` and reads from
    the protected handle; it no longer takes an already-resolved path.
  - `check_components` records the validated file identity;
    `open_carrier_inner` compares it with `fstat` on Unix
    (`metadata_identity`) and keeps the Windows final-handle-path check.
- `src/recall/recent.rs`
  - `workbuddy_candidate` opens once through `open_carrier` and passes the same
    handle to `read_head_values_from_file` / `read_tail_lines_from_file`.
  - The older path-based wrappers remain for the Claude/Codex providers.
- `src/recall/fulltext/build.rs` / `stamp.rs`
  - WorkBuddy build uses the protected handle for size/mtime, watermark probes
    (`probes_from_file`) and Windows file identity (`file_identity_from_file`);
    the content scan reuses the same handle.
- `src/recall/port/reader.rs`
  - `PathIdentity`, `metadata_identity` (Unix `dev`+`ino`) and the existing
    `final_path_of_open_file` live in the port primitive layer.

## Blocker 2 — cumulative context scan budget

- `src/recall/providers/workbuddy.rs`: `WORKBUDDY_CONTEXT_SCAN_LIMIT_BYTES`
  (8 MiB).
- `src/recall/read.rs`
  - `read_workbuddy_context` reads only the bounded region before/after the
    target, enforces one cumulative scan counter plus separate retention
    budgets, and returns `context_truncated` when either is exhausted.
  - `read_workbuddy_at` uses the target byte position for context too, instead
    of falling back to a whole-file scan.
  - The legacy sequential path also bounds post-target scanning.
- `docs/recall.md` and `workbuddy-provider.md` document the protected open,
  Unix identity check and the scan/retention caps.

## Tests

- `links_and_reparse_points_never_escape_the_root` now also does a directed
  `session_id` search and `memory_recent` lookup against the outside project
  link.
- `open_rejects_a_validation_identity_mismatch` injects a mismatched
  `PathIdentity` and asserts `open_carrier_inner` refuses.
- `session_id_hint_rejects_a_root_outside_link` and
  `workbuddy_candidate_rejects_a_root_outside_link` call the protected
  hint/recent readers against a project junction outside the root.
- `context_scan_is_bounded_when_following_lines_have_no_units` places 1 000
  projectionless 16 KiB lines after the target; readback returns the target
  only with `truncated = true`.
- Existing large-prefix, retention, identity and carrier-policy tests remain.

Run from `agent-memory/`:

```text
cargo test --offline --test recall_workbuddy       18 passed
cargo test --offline --lib recall::providers::workbuddy
                                                   9 passed
cargo test --offline --test recall_boundary         7 passed
cargo test --offline --tests                       all binaries passed
cargo test --offline --no-fail-fast --features test-hooks
                                                   all suites passed
cargo clippy --offline --all-targets               finished; no new WorkBuddy warnings
```

## Residual notes

- The real Unix `dev`+`ino` branch is `#[cfg(unix)]`; the injected-identity
  unit test runs on every platform and exercises the same comparison, while the
  real `fstat` branch runs on Unix.
- Build watermark probes/identity for WorkBuddy now use the protected handle
  (`probes_from_file`, `file_identity_from_file`); the older path-based helpers
  remain for Codex/Claude.
- An unreadable project or `subagents/` subtree is still skipped silently
  (matching Claude Code); only a missing/unreadable root is
  `SOURCE_ROOT_INVALID` / `unavailable`.
