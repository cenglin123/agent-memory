# WorkBuddy provider (`workbuddy-jsonl-v1`)

Status: implemented and released in 0.3.1. The provider has no auto-discovery;
this machine's live `recall.json` was explicitly enabled with root
`<user-home>/.workbuddy` during the 0.3.1 installation. `contract_version`
stays `4`.

## 1. Source format (observed read-only)

Data root inspected: `<user-home>/.workbuddy/projects` (WorkBuddy 5.12.3).
11 `.jsonl` transcripts were present: 6 top-level sessions and 5 subagent
transcripts. No WorkBuddy file was written during this work.

Aggregate records across those 11 files:

| record `type` | count | meaning |
|---|---:|---|
| `function_call` | 265 | tool input |
| `function_call_result` | 265 | tool output |
| `message` | 115 | user / assistant text |
| `reasoning` | 101 | model thinking |
| `file-history-snapshot` | 11 | bookkeeping |
| `session-meta` | 8 | session metadata |
| `ai-title` | 2 | generated title |

Other observed facts:

- Every file carries exactly one `sessionId`; each subagent transcript has its
  **own** session id, distinct from the parent directory name.
- `timestamp` is an integer in **milliseconds** (e.g. `1795535386816`).
- `cwd` is present on conversation records; `providerData.agent` is `cli` for
  top-level and `Explore` for subagents; `providerData.isSubAgent` is `true`
  only in subagent transcripts.
- `message.content` block types are `input_text` (user) and `output_text`
  (assistant). No inline `tool_use` / `tool_result` blocks were observed.
- `reasoning.content` is empty; the text is in
  `reasoning.rawContent[]` as `{type: "reasoning_text", text}`.
- `function_call.arguments` is a JSON-encoded **string**, e.g.
  `"{\"command\":\"…\"}"`.
- `function_call_result.output` is normally `{type: "text", text}`; one
  observed record used an array of blocks.
- Bookkeeping records: `session-meta` (`meta["codebuddy.ai/hostKind"]`,
  optional `meta["codebuddy.ai/sessionTitle"]`), `ai-title.aiTitle`,
  `file-history-snapshot`, and a small `contextWindow` field on some records.

### Representative structures (message text redacted)

Top-level CLI session:

```text
{"type":"session-meta","id":"<uuid>","sessionId":"<session>","timestamp":<ms>,"meta":{"codebuddy.ai/hostKind":"cli"}}
{"type":"message","id":"<uuid>","sessionId":"<session>","timestamp":<ms>,"role":"user",
 "content":[{"type":"input_text","text":"<str:n>"}],"cwd":"<cwd>"}
{"type":"ai-title","id":"<uuid>","sessionId":"<session>","timestamp":<ms>,"aiTitle":"<str:n>","cwd":"<cwd>"}
{"type":"file-history-snapshot","timestamp":<ms>,"messageId":"<uuid>","snapshot":{...},"sessionId":"<session>"}
{"type":"reasoning","id":"<uuid>","parentId":"<uuid>","sessionId":"<session>","timestamp":<ms>,
 "providerData":{"agent":"cli","model":"…"},"content":[],
 "rawContent":[{"type":"reasoning_text","text":"<str:n>"}],"cwd":"<cwd>"}
{"type":"function_call","id":"<uuid>","sessionId":"<session>","timestamp":<ms>,"name":"Read",
 "callId":"<id>","arguments":"{\"…\":…}","providerData":{"agent":"cli"}}
{"type":"function_call_result","id":"<uuid>","sessionId":"<session>","timestamp":<ms>,"name":"Read",
 "callId":"<id>","status":"completed","output":{"type":"text","text":"<str:n>"}}
{"type":"message","id":"<uuid>","sessionId":"<session>","timestamp":<ms>,"role":"assistant",
 "content":[{"type":"output_text","text":"<str:n>"}],"cwd":"<cwd>"}
```

Minimal top-level test session: `message` (user) followed by
`file-history-snapshot` only. No reasoning, tool or title records.

Subagent transcript
(`<project>/<parent-session>/subagents/agent-<worker>.jsonl`): the same
`message` / `reasoning` / `function_call` / `function_call_result` records, all
with `providerData.isSubAgent: true`, `providerData.agent: "Explore"`, and a
`sessionId` of the worker. There is no `session-meta` or `ai-title`.

## 2. Projection contract

| record | unit pointer | text | role | kind |
|---|---|---|---|---|
| `message` (string content) | `/content` | the string | record `role` | `text` |
| `message` (`content[]`) | `/content/<i>` | `text` | record `role` | `text` |
| `reasoning` (`content[]` preferred, else `rawContent[]`) | `/content/<i>` or `/rawContent/<i>` | `text` | `assistant` | `reasoning` |
| `function_call` | `/arguments` (or `/name`) | `name\n<compact JSON>`; invalid JSON keeps the raw string | `assistant` | `tool_input` |
| `function_call_result` | `/output/text`, `/output/<i>/text`, `/output/<i>` | `output` text; fallback `providerData.toolResult.*` | `tool` | `tool_output` |
| `session-meta` / `ai-title` / `file-history-snapshot` / unknown | — | not indexed | — | counted in `detail.ignored_types` |

- `schema_gen = workbuddy-jsonl-v1`; locator
  `{session_id, message_id?, record_index, pointer, record_offset, record_len}`
  (Claude Code coordinates plus the carrier byte position). `message_id` is the
  record `id`; `record_index` is the 0-based line; `record_offset`/`record_len`
  address the line bytes. Older refs without the position still read through a
  sequential scan.
- Only `<project>/<session>.jsonl` and
  `<project>/<session>/subagents/agent-*.jsonl` are carriers. A loose root file,
  nested directory, non-`agent-*` worker file, symlink, junction/reparse point,
  or a path resolving outside the configured root is rejected by enumeration,
  indexing and readback through the same validation. Every read entry point
  (build, directed `session_id` hint, recent head/tail, readback) uses the same
  protected open; Windows checks the opened handle's final path and Unix
  compares the validated `dev`+`ino` with the opened handle.
- Session kind: a path whose component immediately before the file name is
  `subagents` is `worker`; otherwise `interactive`. Subagent transcripts keep
  their own `sessionId`; when a worker record has no `sessionId`, the fallback
  is the worker file stem (`agent-*.jsonl`), never the parent session.
- `memory_recent` prefers the record `sessionId` (head, then tail) and only
  falls back to the file stem, so its identity matches the search/index refs.
- It reads `ai-title.aiTitle` (or the nested `session-meta` title) as the human
  title, and only `message` text units as turns. Reasoning and tool records
  move the activity clock but are not tail turns.
- Readback seeks directly to `record_offset`/`record_len`, re-projects the
  line, and requires the current `sessionId`, record `id`, pointer and
  byte-range hash to match. A changed session/message id is `REF_STALE`;
  `row_sha256` drift is a warning only when the ids still prove the same
  record. Context segments use each neighbouring record's own identity. Context
  reads only bounded regions around the target, with an 8 MiB cumulative scan
  cap and per-side `max_bytes` retention; a cut sets `truncated`
  (`context_truncated`). A legacy ref without `record_offset` is also bounded;
  if it cannot reach the target within the cap it returns
  `REF_LEGACY_UNBOUNDED` and asks for an index rebuild.

## 3. Implementation list

New files:

- `agent-memory/src/recall/providers/workbuddy.rs` — file enumeration
  (`transcript_files`, `infer_session_id`, `is_subagent_path`), record
  projection (`record_meta`, `project_record`, `session_title`), lexical
  search (`search_at` / `search`), unit tests.
- `agent-memory/tests/recall_workbuddy.rs` — synthetic fixture suite.

Registered source kind and contract:

- `src/recall/config.rs` — `SourceKind::Workbuddy`, `as_str` / `parse`,
  `is_indexable`, validation messages.
- `src/recall/contract.rs` — `SOURCE_KIND_WORKBUDDY`,
  `SCHEMA_WORKBUDDY_JSONL_V1`, `ALL_SCHEMA_GENS` 12 → 13.
- `src/recall/providers/mod.rs` — module export.

Lexical search and readback:

- `src/recall/search.rs` — dispatch to `workbuddy::search_at`, strict-snapshot
  refusal.
- `src/recall/read.rs` — schema check, strict-snapshot refusal, observed-window
  exclusion, readback dispatch, `SCHEMA_WORKBUDDY_JSONL_V1` locator parsing,
  `read_workbuddy` + `scan_workbuddy_stream`.
- `src/recall/refs.rs` — locator key set.

Index / query / coverage:

- `src/recall/fulltext/build.rs` — JSONL builder dispatch,
  `workbuddy_record_units`.
- `src/recall/fulltext/mod.rs` — `WORKBUDDY_PROJECTOR_VERSION`,
  `workbuddy_session_kind`.
- `src/recall/fulltext/query.rs` — schema generation for exact/hybrid refs.
- `src/recall/fulltext/row.rs` — codex-shaped locator rebuild.
- `src/recall/fulltext/coverage.rs` — JSONL freshness path.

Sessions and cross-cutting:

- `src/recall/recent.rs` — `collect_workbuddy`, `workbuddy_candidate`,
  `RECENT_SOURCE_KINDS` 5 → 6.
- `src/recall/eval.rs` — sessions group.
- `src/grounding/conflicts.rs` — session source.
- `src/mcp.rs` — tool descriptions name WorkBuddy.

Docs and skill:

- `docs/recall.md` — source bullet + `### WorkBuddy transcripts`.
- `assets/skills/agent-memory/SKILL.md`,
  `references/requests.md` — source list.

## 4. Test matrix

`tests/recall_workbuddy.rs` (21 tests):

| case | coverage |
|---|---|
| `lexical_search_projects_message_reasoning_and_tool_channels` | user / assistant text, reasoning, tool input, tool output; bookkeeping `ignored_types`; subagent and half-written final line excluded; malformed interior line → `partial` |
| `session_filter_matches_the_filename_and_the_record` | `session_id` filter and coverage detail |
| `record_session_id_wins_over_a_renamed_file` | refs and `memory_recent` use the record `sessionId`, not the file stem |
| `readback_rejects_paths_the_enumerator_would_not_accept` | loose root file, nested directory, non-`agent-*` worker rejected |
| `worker_files_and_nested_transcripts_are_not_indexed` | exact index also ignores non-carrier paths |
| `links_and_reparse_points_never_escape_the_root` | junction/symlink at project and `subagents/`, enumeration/index/readback all refuse |
| `a_later_record_after_a_large_prefix_is_readable` | hit after two 33 MiB records reads via `record_offset` |
| `context_after_is_retained_within_the_byte_budget` | 1000 following projections bounded by `max_bytes` + `truncated` |
| `context_scan_is_bounded_when_following_lines_have_no_units` | 8 MiB cumulative context scan cap, no projectionless-line memory growth |
| `legacy_ref_without_offset_is_bounded_by_context_budget` | old ref after a 9 MiB prefix → `REF_LEGACY_UNBOUNDED`, no full scan |
| `legacy_ref_context_after_returns_the_target_with_context_truncated` | old ref with a 9 MiB following line returns target + `truncated` |
| `workbuddy_home_root_resolves_the_projects_subtree` | source root `~/.workbuddy` reads `projects/`; explicit projects root still works |
| `readback_rejects_a_same_text_record_with_a_different_id` | same text, different record/session id → `REF_STALE` |
| `readback_warns_but_reads_when_only_metadata_changed` | stable identity + row-hash drift → warning, content still readable |
| `session_filter_uses_record_identity_not_path_substrings` | path substring cannot select another session; renamed carrier still found |
| `refs_read_back_with_exact_range_and_context` | exact read, window context, forged range → `REF_STALE`, stale pointer / path escape → `REF_LOCATOR_MISSING` |
| `indexed_exact_mode_keeps_worker_sessions_and_truncates_long_tool_output` | index build; exact query; worker `session_kind`; 30 000-char tool output truncated in the index but fully readable over its ref range |
| `recent_lists_the_session_title_and_last_message_turns` | `ai-title` title, `cwd`, user/assistant tail only |
| `missing_root_is_unavailable_and_does_not_break_another_source` | `SOURCE_ROOT_INVALID` / `unavailable`; second WorkBuddy source still answers |
| `an_empty_root_reports_empty_not_unavailable` | empty vs unavailable distinction |
| `an_unreadable_transcript_is_partial_and_never_fatal` | Windows exclusive handle; Unix `0o000` permissions; `partial` + `RECORD_SKIPPED` |

Updated existing tests:

- `tests/recall_contract.rs` — `ALL_SCHEMA_GENS` 13 and the WorkBuddy locator
  key set.
- `tests/recall_recent.rs` — source-name assertion and the MCP search tool
  description digest (updated deliberately).

Shared suites were run unchanged (no provider-specific assertions were
loosened).

## 5. Verification

Run from `agent-memory/`:

```text
cargo check --offline                              OK
cargo test --offline --lib recall::providers::workbuddy
                                                   9 passed
cargo test --offline --test recall_workbuddy       21 passed
cargo test --offline --test recall_contract        14 passed
cargo test --offline --test recall_recent          34 passed
cargo test --offline --tests                       all binaries passed
cargo test --offline --no-fail-fast --features test-hooks
                                                   all binaries + doc-tests passed
cargo clippy --offline --all-targets               finished; no WorkBuddy warnings
rustfmt --check (new files, skip_children)         clean
```

`cargo fmt --all -- --check` is not clean for the repository as a whole: the
existing tree already has formatting drift (e.g. `src/archive/mod.rs`). Only
the two new files were formatted; no unrelated file was reformatted.

### Real-data smoke test (read-only, temporary config)

A temporary config pointed a `workbuddy` source at
`<user-home>/.workbuddy/projects`, with a temporary `cache_root`; the owner's
`recall.json` was not touched. Results:

- legacy search: `ok`, `scanned_sessions = 6`, `total_sessions = 6`,
  `ignored_types = {ai-title: 2, file-history-snapshot: 11, session-meta: 8}`;
- index build: `built`, 746 rows (top-level + subagent units);
- exact search: `ok`, hits in `tool_input` / `tool_output` channels;
- `memory_recent`: 5 of 6 interactive sessions returned, one with an
  `ai-title`; no worker session was listed.

This confirms enumeration and projection against the real 5.12.3 store, not
only the synthetic fixture.

## 6. Gaps and risks

- **No auto-discovery.** The provider never guesses a root. The 0.3.1 install
  added an explicit source to this machine's `recall.json`:
  `{"source_id": "workbuddy", "kind": "workbuddy", "root": "<user-home>/.workbuddy", "enabled": true, "index": true}`.
  The root may be the WorkBuddy home (`projects/` is resolved automatically) or
  an explicit `projects/` directory.
- **No archive capture / fallback.** `capture_all` does not enumerate
  WorkBuddy (the same choice as Hermes), so `agent-memory capture-all` silently
  skips it and there are no `archive-record-v1` fallback rows for deleted
  WorkBuddy sessions. Adding capture later needs its own provider name and
  fallback mapping.
- **Projection is version-sensitive.** Unknown `type` values are counted in
  `detail.ignored_types`, and unknown `message.content` block types are
  dropped. A future WorkBuddy release that moves text into a new block/record
  shape will lose those units silently until the projector is extended and
  `WORKBUDDY_PROJECTOR_VERSION` is bumped.
- **Index title is the session id.** Only `memory_recent` reads `aiTitle`;
  exact/hybrid hits still show the session id as `title`, unlike OpenCode.
- **Reasoning is indexed.** It is a first-class `reasoning` channel and is
  excluded from `memory_recent` tails. Exact/hybrid defaults keep the existing
  `reasoning_excluded` behavior; callers that explicitly ask for reasoning can
  still retrieve it.
- **Non-text tool output is dropped.** `output` blocks without a text field
  (images, structured payloads) are not projected; only the text fallback from
  `providerData.toolResult` is used.
- **Permission test is platform-specific.** Windows uses an exclusive file
  handle because ACL manipulation is brittle in tests; the Unix branch uses
  `0o000`. The live path maps any open failure to `RECORD_SKIPPED` / `partial`,
  never a fatal source error. An unreadable **project or `subagents/`
  subdirectory** is skipped silently (the same behavior as the Claude Code
  enumeration); only a missing/unreadable **root** is `SOURCE_ROOT_INVALID` /
  `unavailable`.
- **Size ceilings.** A line above `WORKBUDDY_SCAN_LIMIT_BYTES` (64 MiB) is
  skipped and counted; tool output is indexed up to 20 000 characters while
  the ref still spans the whole projection; a half-written final line is not a
  record until the append completes.
- **MCP description churn.** Naming WorkBuddy in `memory_search` changed the
  tool definition digest; `tests/recall_recent.rs` pins the new value.

## 7. Independent review

A fresh-context review of the working tree found no P0 blockers. Follow-ups
fixed in this change: the canonical `session_kind` / recency / watermark tables
now name WorkBuddy; worker-id fallback uses the worker file stem instead of the
parent; `memory_recent` prefers the record `sessionId`; the renderer fallback no
longer hides a usable `toolResult.content`; `subagents` is recognized only
immediately before the file name; the `/output/<i>` pointer is documented; the
dead `ensure_inside_root` helper and the one new rustfmt violation were removed.
Remaining notes are limited to unreadable project subtrees being skipped
silently (matching Claude Code), the index title being the session id, and the
audit log's broader default-visibility/credential item (see
`workbuddy-rework1.md`).
