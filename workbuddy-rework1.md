# WorkBuddy rework 1 (`AM-WB-REWORK-1-20261206`)

Audit target: `23bc6d3` (base `f93b687`), independent review verdict `FAIL`.
This rework addresses the three release blockers named in the task, plus the
audit log's related `session_id` path-substring defect. It does not change the
version, release, install state or live `recall.json`.

## 6-line summary

1. Carrier validation is now shared by enumeration, index build, lexical scan, recent and readback: only `<project>/<session>.jsonl` and `<project>/<session>/subagents/agent-*.jsonl` are accepted; symlinks, Windows junctions/reparse points, loose/nested files and non-`agent-*` worker files are refused.
2. Index refs now carry `record_offset`/`record_len`; readback seeks directly to the line, so a hit after a large prefix is no longer blocked by the old cumulative 64 MiB scan ceiling.
3. Readback context retention is bounded by `max_bytes` (`truncated` on overflow); sequential fallback has no cumulative pre-target ceiling and skips over build-skipped oversized lines.
4. Readback now verifies the current `sessionId`, record `id`, pointer and range; a same-text record with a different identity is `REF_STALE`, not a successful stale read. Context locators use each record's own identity.
5. `session_id` filtering now matches the record id (with file-stem fallback) instead of path substrings, so project/file-name collisions cannot leak another session and renamed carriers are still found.
6. Tests add symlink/junction escape, non-carrier paths, a >64 MiB prefix hit, 1 000 following projections under a byte budget, and same-text/different-id replacement; default and `test-hooks` suites, clippy and boundary checks pass.

## Blocker 1 — path traversal

- `src/recall/providers/workbuddy.rs`: one `rel_parts` / `check_components` /
  `verify_carrier_path` / `open_carrier` rule is used by `transcript_files`,
  lexical search, `build_jsonl` (`scan_jsonl_file`) and `read_workbuddy`.
- Every component is checked with `symlink_metadata`; `is_link_or_reparse`
  rejects symlinks and Windows reparse points (junction, mount point, app-exec
  link). The final path is canonicalised below the configured root, and the
  opened file handle is re-checked on Windows via `GetFinalPathNameByHandleW`.
- Worker files must be `agent-*.jsonl`. Loose root files, nested session
  directories and `subagents/other.jsonl` are not carriers.
- `src/recall/port/reader.rs`: shared `path_within_root`, `is_link_or_reparse`
  and `final_path_of_open_file` primitives (the recall boundary test still
  forbids physical-path resolution outside the allowed readback helpers).

## Blocker 2 — unreadable refs / readback memory

- `src/recall/refs.rs`: `Locator` gains optional `record_offset` / `record_len`;
  `Locator::workbuddy` sets them and `locator_schema` lists them.
- `src/recall/fulltext/build.rs`: `scan_jsonl_reader` passes the line start and
  consumed bytes to `workbuddy_record_units`; index rows carry the position.
- `src/recall/read.rs`: `read_workbuddy_at` validates the line boundary, seeks
  directly, trims the newline, verifies identity/range and assembles the result.
  Refs without a position (or context requests) use a sequential scan with no
  cumulative pre-target cap; `context_before`/`context_after` retention is
  capped by `max_bytes` and sets `truncated` when the window is cut.

## Blocker 3 — identity

- `verify_workbuddy_identity` compares the locator `session_id` and
  `message_id` with the current record before returning content. A mismatch is
  `REF_STALE`.
- `workbuddy_row_warning` only emits `WARN_FILE_STALE` when the ids still prove
  the same record; without a stable id, a row-hash change is `REF_STALE`.
- Context locators are built from each neighbouring record's own `sessionId`,
  `id`, line index and byte position.

## Tests and verification

New counterexamples in `tests/recall_workbuddy.rs`:

- `links_and_reparse_points_never_escape_the_root` — project junction and
  `subagents` junction to an outside directory; lexical, exact index and
  readback all refuse.
- `readback_rejects_paths_the_enumerator_would_not_accept` — loose file, nested
  directory and non-`agent-*` worker path.
- `worker_files_and_nested_transcripts_are_not_indexed`.
- `a_later_record_after_a_large_prefix_is_readable` — two 33 MiB records before
  the target; readback succeeds via `record_offset`.
- `context_after_is_retained_within_the_byte_budget` — 1 000 following
  projections, `max_bytes = 20 000`, `truncated = true`, retained text bounded.
- `readback_rejects_a_same_text_record_with_a_different_id` — id change and
  session-id change both `REF_STALE`.
- `session_filter_uses_record_identity_not_path_substrings`.

Run from `agent-memory/`:

```text
cargo test --offline --test recall_workbuddy       17 passed
cargo test --offline --test recall_boundary         7 passed
cargo test --offline --test recall_contract        14 passed
cargo test --offline --tests                       all binaries passed
cargo test --offline --no-fail-fast --features test-hooks
                                                   all suites passed
cargo clippy --offline --all-targets               finished; no new WorkBuddy warnings
```

## Residual notes

- The audit log's fifth item (default `reasoning`/`system`/`synthetic`/tool
  visibility and credential scrubbing) is broader than the three blockers in
  this task and was not changed; it needs a cross-provider visibility decision.
- An unreadable project or `subagents/` subtree is still skipped silently
  (matching the Claude Code enumerator); only a missing/unreadable root is
  `SOURCE_ROOT_INVALID` / `unavailable`.
- The index title remains the session id; `memory_recent` uses `aiTitle`.
- No version bump, release, install or live `recall.json` change.
