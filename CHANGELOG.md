# Changelog

## 0.3.4 — 2026-12-11

Waves 0–3 of the stability/performance plan, their ten-round audit
remediation, and the bounded read/decode work from the blind-audit MEDIUM 7
item. `CONTRACT_VERSION` remains `4`; `INDEX_SCHEMA_VERSION` moves from `5`
to `6`, so the first `index` after upgrading rebuilds the affected sources.

- **Crash/lock fixes (Wave 0).** Lock diagnostics carry the platform errno
  (`EWOULDBLOCK` on Unix and the Windows equivalent), and the index lock
  identity includes `(pid, creation_time)` so stale and live locks are
  distinguished.
- **Generation-versioned index (Waves 1–2).** FTS moves to `fts-g<N>.sqlite`
  plus a `current.json` pointer, bundled SQLite 3.54.1, and `mmap_size` that
  no longer conflicts with the AM cache. The warm MCP runtime keeps the
  vector cache resident, LRU-bounds query embeddings, and runs one
  `SnapshotWatcher` thread.
- **Parallel and vector paths (Wave 3).** `index_all` / `capture_all` /
  `compact` / `scrub` / `audit_scan` / `replay` use `min(cores, cap)` worker
  pools; the AVX2 scoring path is bit-identical to the scalar reference and
  its dispatch decision is observable.
- **Reproducible release builds.** `lto="fat"`, `codegen-units=1`,
  `strip="symbols"`, static CRT and `/Brepro`; the dual build produces the
  same SHA-256.
- **Audit remediation.** Content-verified batched archive authorization with
  two-phase chunk gating, deterministic hybrid ordering with the score-alias
  plan pin, single-transaction V1 mirror projection, variant-aware watermark
  shape guard with structural stripping, TCF window-boundary token refusal
  across four boundary geometries, and the hybrid latency gate (40.9 ms
  measured against a 500 ms budget).
- **Bounded read/decode memory (blind-audit MEDIUM 7).** Whole-object
  `memory_read` reads are bounded by `MAX_OBJECT_DECODE_BYTES` (64 MiB) with a
  counting sink. Record readback streams a skip-then-take window directly from
  the carrier, so memory is O(record length) regardless of carrier size; SQLite
  delta batches decode the storage layer first and then stream the
  application-level zstd window. The readback object cache admits against
  the remaining 128 MiB budget and retries once after a single eviction.
  Capture borrows the committed span instead of duplicating it.

## 0.3.3 — 2026-12-08

Credential redaction at index time and on every search-result path, an index
identity for the redaction rule, and per-source operator reasons.
`CONTRACT_VERSION` remains `4`; `INDEX_SCHEMA_VERSION` moves to `5`, so the
first `index` after upgrading rebuilds the affected sources
(`index_schema_changed` / `redaction_changed`) and an old plaintext index is not
queryable.

- **Index-time redaction.** Before any body or title channel is written, the
  index masks `sk-`, `ghp_`, `github_pat_`, `AKIA[0-9A-Z]{12,20}`, JWTs and
  PEM/PGP private-key blocks in `text` / `tool_input` / `tool_output`,
  `sessions.title`, `session_titles.title_text` / `title` and
  `conversation_units.title`. `redact` defaults to `true`; `redact_patterns`
  appends regexes (mask `redacted-****`) and cannot disable the defaults.
  `"redact": false` is an explicit risk switch for diagnostics only.
- **Output redaction.** Every search-result path (index, `scan_fallback`,
  `legacy`, independent archive scan, and WorkBuddy/Hermes/DSH direct scans)
  masks `snippet` and `title` before returning, using sensitive spans computed
  over the whole text; a snippet window intersecting a private-key block is
  replaced entirely with the fixed mask. `memory_read` still returns the
  source text for an explicit ref.
- **Index identity.** `INDEX_SCHEMA_VERSION=5` and the `redact-2` rule
  fingerprint join the index identity. Changing `redact` or
  `redact_patterns` reports `redaction_changed` and rebuilds the whole source;
  an index written with the old plaintext layout is refused by the read path.
- **Per-source reason.** `recall.json` accepts an optional `reason` (≤200
  characters, recommended enum) on every source; `index-health` exposes it at
  the top level and `memory_search` returns it as `source_status[].reason`.
  Unknown keys are still rejected.
- **Redaction stats.** `index --json` (per source and top level) and
  `index-health --json` report `redacted_units` / `redacted_fields`; matched
  content is never printed.
- **Known limitations.** `memory_read` returns source text (an explicit read);
  searching for the original credential string returns nothing because the
  index holds only the mask; adjacent normal terms remain searchable.

## 0.3.2 — 2026-12-07

Session-title retrieval, a self-describing call surface, fallback/pagination
correctness, truncation/error separation, archive gap closeout and corrupt-index
quarantine. `CONTRACT_VERSION` remains `4`. The OpenCode full-text schema moves
to `INDEX_SCHEMA_VERSION = 4` (the session-title label index), so the first
`index` after upgrading reports `index_schema_changed` and rebuilds
automatically; searches that need the index keep returning `INDEX_REQUIRED`
until that rebuild completes.

- **Session titles participate in recall.** A separate `session_titles` FTS5
  label index holds one row per session; the body and title branches are fused
  before pagination, `units.title` becomes display-only, and body BM25 is not
  diluted by title length. A title-only hit is a successful result with its
  own `title` channel, not an empty hit. The title branch has no fixed
  50-session cap, and title hits participate in `newest`/`oldest` ordering and
  `offset` paging.
- **Self-describing call surface.** `agent-memory surface --json` derives the
  complete `inputSchema` (top-level `type`/`additionalProperties`, enums,
  bounds and defaults) from the live tool list. Request errors carry
  executable hints; `command_args` is the authoritative argv, with
  `command_ps`/`command_pwsh`/`command_sh` emitted only for verified-safe
  literals (PowerShell cannot preserve `%VAR%`, a trailing `\`, ASCII `"` or
  smart quotes; those cases return the argv plus `command_note`). Unknown
  sources and keys return the original request with only the offending field
  replaced.
- **Fallback correctness.** Short-term and long-term scan fallbacks honor
  `since`/`until`/`roles`/`kinds`/`session_kinds`; when the source cannot prove
  a filter, the response discloses `short_terms_unfiltered` /
  `long_terms_unfiltered` instead of silently claiming coverage. Scan
  projection aligns roles and `session_part` records with the indexed
  projection.
- **Pagination and ordering.** `next_offset` is emitted consistently; `auto`
  orders by each source's effective mode; empty sources no longer disturb the
  global time order or page representatives.
- **Truncation is not an error.** `truncated`/`BUDGET_*`/`KB_TIMEOUT` are
  reported in `source_status` and `pagination.sources_incomplete`, not
  `errors[]`; `isError` is unchanged. The KB child hard timeout is configurable
  with `interpreter.kb.timeout_ms` (default 18000, range 1000–120000), still
  bounded by `max_elapsed_ms_per_source - 2000`. A `partial` source with
  unresolved content remains an error.
- **Archive gap closeout.** Empty archive carriers are labelled
  `empty_carrier`; cache-only rebuilds are `live_metadata_only`; duplicate
  projections are 0, and gap accounting is carried through coverage.
- **Corrupt index quarantine.** A non-SQLite index is renamed to
  `<fts.sqlite>.corrupt-<timestamp>` before a rebuild; `index-health` points at
  an executable `index --config … --source … --rebuild` repair.
- **Known limitations.** Under `scan_fallback`, tool/reasoning content and
  side-table body text may be missed; a very large reasoning payload can still
  affect the byte budget; `legacy` never searches reasoning. See
  `docs/recall.md` for the exact conditions.

## 0.3.1 — 2026-12-07

First-class WorkBuddy session source plus carrier/readback hardening, the IAD
documentation system, and operational documentation updates. Existing recall
contract (`CONTRACT_VERSION = 4`), OpenCode `fts.sqlite`, and `learning.db`
schemas are unchanged; no versioned migration is required.

- **WorkBuddy source (`workbuddy-jsonl-v1`).** New live source for the
  WorkBuddy 5.12.3 transcript tree. Enumerates `<project>/<session>.jsonl` and
  `<project>/<session>/subagents/agent-*.jsonl`, projecting `message`,
  `reasoning`, `function_call` and `function_call_result` into
  `text`/`reasoning`/`tool_input`/`tool_output` channels with the existing
  `user`/`assistant`/`tool`/`system`/`synthetic` roles. A WorkBuddy home
  (`~/.workbuddy`) is accepted directly and resolves its `projects/` subtree;
  an explicit `projects` root also works. Worker transcripts are indexed as
  `worker` and excluded from the lexical path.
- **Carrier and readback hardening.** Enumeration, index build (including
  watermark probes/identity), lexical `session_id` hints, `memory_recent`
  head/tail reads and readback share one protected open. Only the two carrier
  layouts are accepted; symlinks, Windows junctions/reparse points, loose or
  nested files and non-`agent-*` worker files are refused. Windows re-checks
  the opened handle's final path; Unix compares validated `dev`+`ino` with the
  opened handle. Index refs carry `record_offset`/`record_len` for direct
  readback. Context reads have an 8 MiB cumulative scan cap plus `max_bytes`
  retention; legacy refs without a byte position return
  `REF_LEGACY_UNBOUNDED` when the target cannot be reached, never a whole-file
  scan. Same-text/different-id replacements are `REF_STALE`.
- **IAD documentation system.** `README.md` was split into `docs/` topics with
  `AGENTS.md` as the single agent entry point, `docs/STRUCTURE.md`, migration
  map, audit checklist and maintenance scripts. Release notes and recall/session
  documentation were reorganized around the new index.
- **Credential and release/package-gate documentation.** Credential-triage
  findings and the release/package-gate checklist were updated in the local
  operations notes; no credential values were added to the repository.

## 0.3.0 — 2026-12-05

Stage 3B read-only Task Context File (TCF) verifier (`agent-memory audit-tcf`)
and TCF working-context skill guide. Existing grounding, recall
(`CONTRACT_VERSION = 4`), and learning (`learning.db`) schemas and contracts
are unchanged.

- **Read-only `audit-tcf` verifier (`src/grounding/tcf.rs`, `src/bin/agent-memory.rs`).**
  Added `agent-memory audit-tcf --tcf <file> (1..=64) --tcf-root <dir>
  [--workspace <dir>] [--learning-root <dir>] [--json]` with closed exit-code
  contract (`0` all facts grounded with `verifies: "entity_grounding_only"`;
  `1` fact/ref/anti-rebirth failure with full JSON report on stdout; `2`
  parameter/layout/structure/identity/duplicate-section/unclosed-fence/DB/IO
  error with empty stdout and single-line JSON on stderr). Strictly validates
  the frozen TCF line grammar (5-key frontmatter matching disk-real case,
  `## Verified Facts`, optional `## Working Ledger` with balanced fences,
  UTF-8 no-BOM LF, 12 KiB soft budget warning).
- **No-follow safe directory handles, identity & budget bounds.** Opens
  `--tcf-root`, `--workspace`, TCF inputs, and `file:<rel>[#L<start>[-L<end>]]`
  targets via parent-handle relative no-follow traversal (Windows
  `NtCreateFile` relative to `RootDirectory` with `FILE_OPEN_REPARSE_POINT`;
  Unix `openat` with `O_NOFOLLOW` / `O_DIRECTORY` / `O_NONBLOCK`), binding real
  handle identity via 128-bit Windows `FileIdInfo` (`GetFileInformationByHandleEx`)
  or Unix `(dev, ino)`, enforcing `nlink == 1` and nested `.am-context` /
  `input_tcf_ids` self-attestation rejection. Uses a local regular-filesystem
  whitelist to decide whether file-size metadata (`st_size`) is trusted (files
  on untrusted filesystems are still allowed via bounded actual reads),
  accepting at most 4 MiB per source file under a 64 MiB cumulative read budget
  where EOF probe bytes count toward the cumulative total, with failed-identity
  caching.
- **Linear UAX #15 NFKC projection & O(N) entity grounding.** Dedicated
  6-class token extraction (`Date > Version > NumberWithUnit > Count >
  Identifier > BareNumber`) over full-string linear UAX #15 NFKC projection
  with O(N) identifier disambiguation, evaluated independently per reference
  (never concatenating across references; pure-Chinese unanchored facts report
  `zero_extracted_items`).
- **Custom read-only SQLite VFS for anti-rebirth (`tcf_ro_nocreate`,
  `tcf_ro_locked_immutable`).** When `--learning-root` is provided, checks
  normalized claims against active `rejected` candidates via
  `learning::qualify::load_active_rejected_claims` inside a single
  `PRAGMA query_only=ON` + `BEGIN DEFERRED` snapshot without modifying or
  creating any database or sidecar files. `tcf_ro_nocreate` handles live WAL /
  rollback-journal databases using SQLite's native `?readonly_shm=1` without
  `O_CREAT`; `tcf_ro_locked_immutable` supports large-database shared-lock
  consistent offline snapshots; Unix builds install non-blocking FIFO
  protection exclusively in the isolated CLI process entry
  (`init_unix_audit_tcf_process`) rather than a library constructor.
- **Offline regression suite & TCF working-context skill.** Added 15
  deterministic offline fixture classes in `tests/audit_tcf.rs` (zero real-root
  access) and published `assets/skills/agent-memory/references/working-context.md`
  (linked from `assets/skills/agent-memory/SKILL.md`) covering `.am-context`
  layout, frozen line grammar, single-coordinator four-step serial handoff over
  `learning task`, `audit-tcf` caller verification, and three-layer
  anti-pollution rules.

## 0.2.6 — 2026-12-04

OpenCode V2 `session_part` tool/reasoning index coverage, source-side channel
freshness (`index-health`), single-writer `index.lock`, and streaming session
export/restore.

- **OpenCode V2 `session_part` indexing (`projector-4-opencode-parts`).**
  `build_opencode` indexes `session_part` rows (`tool` input/output and
  `reasoning`, in addition to `text`) alongside inline `session_message`
  `content[]` blocks, merging by `(part_ordinal, part_type, channel)` so inline
  text stays authoritative without collapsing distinct parts. Incremental rounds
  track `part_max_rowid` and `part_max_updated` to pick up appended or updated
  parts without waiting for a full rotation. Bumping
  `OPENCODE_PROJECTOR_VERSION` to `projector-4-opencode-parts` automatically
  triggers an in-place full rebuild of pre-0.2.6 OpenCode `fts.sqlite` indexes
  on the next `index` run.
- **Contract v4 & reasoning default exclusion.** `CONTRACT_VERSION` 3→4.
  `UNIT_KIND_REASONING` (`"reasoning"`) is indexed and accepted in `kinds`
  (and MCP `tools/list` expands `roles`/`kinds` enums accordingly), but exact
  and hybrid lexical queries exclude `kind = 'reasoning'` by default unless
  `kinds` is specified explicitly (`detail.exact.reasoning_excluded: true`).
  Added `WARN_INDEX_KIND_STALE` to the closed search warning set (6 codes) and
  top-level `freshness` config block in v2 `recall.json`.
- **Narrow `doc_keys` layout v3 (`NARROW_LAYOUT_VERSION = 3`).** Widened
  `doc_keys` in place with 11 part-identity metadata columns (`kind`,
  `message_type`, `part_type`, `part_ordinal`, `message_seq`, `agent`, `model`,
  `tool_name`, `call_id`, `index_sha256`, `truncated`) and narrow indexes
  (`doc_keys_kind_ts`, `doc_keys_session_kind`, `doc_keys_export`) without
  scanning the FTS5 body on steady-state refreshes or freshness checks.
- **Source-side channel freshness & four-state gate (`index-health`).** Added
  read-only `agent-memory index-health --config <file> [--source <id>]
  [--threshold-hours <n>] [--json]` and persisted `meta.kind_stats` snapshots.
  Per-kind staleness is confirmed against bounded source-side probes of
  `session_part` (`probe_window_days`, `probe_max_rows`, `probe_max_ms`),
  prioritizing confirmed channel gaps over missing index clocks while refusing
  to claim stale when probe budgets are exceeded. Shared four-state index
  model (`old`, `migrated_only`, `rebuild_failed`, `ready`) gates
  `open_for_query` (non-ready falls back as stale), `index-health` (non-ready
  exits 8), and index-mode `session export` (`old` → `METADATA_UNAVAILABLE`,
  exit 8; `rebuild_failed` → `INDEX_NOT_READY`, exit 3), while `session
  restore` reports `index_state` in its result without gating restore; failed
  builds record `last_build_failed` in `meta`.
- **Single-writer index lock (`src/index_lock.rs`).** `index` acquires a
  process-held exclusive `<cache_root>/index.lock` (`create_new`), failing
  concurrent writers with `INDEX_WRITER_BUSY` instead of racing on `fts.sqlite`.
- **Streaming `session export` and connection-bound `session restore`.** Added
  `agent-memory session export` (`--mode auto|live|index`, `--format
  am|opencode-json`, `--stream`, `--raw-parts`, `--max-part-bytes`,
  `--allow-lossy-import`, schema `agent-memory/session-export@1`;
  `--include-blobs` is reserved/unimplemented and always returns
  `UNSUPPORTED_OPTION`, CLI exit 3) and `agent-memory session restore`
  (`--from`, `--target`, `--session-id`, `--project-id`, `--replace`,
  `--verify`, `--repair-parts`; `--allow-live` requires
  `--i-understand-live-write`, and targets with a non-empty `-wal` or present
  `-shm` are still refused with `TARGET_BUSY`, CLI exit 5 — stop the writer
  before restoring). Live export runs in a single read
  transaction and degrades completeness if the `session_part` schema probe
  fails. Restore binds the opened SQLite connection's file identity
  (`SQLITE_FCNTL_WIN32_GET_HANDLE` + `GetFileInformationByHandle` on Windows;
  `SQLITE_FCNTL_HAS_MOVED` + path `dev`/`ino` on Unix) against configured live
  sources and always refuses writes to any configured live source database or
  alias of it (`TARGET_IS_CONFIGURED_SOURCE`, CLI exit 5; never overridable).

## 0.2.5 — 2026-12-02

Hermes carrier-level observation (D-1..D-4). The observed object is the SQLite
carrier actually opened, not the whole Hermes home.

- **Carrier identity (O1/O2/O3).** Windows compares the configured entry before
  open (O1), the handle SQLite actually opened (O2, via
  `SQLITE_FCNTL_WIN32_GET_HANDLE` + `FileIdInfo`), and the configured entry
  re-resolved at the end (O3). Unix compares O1/O3 path metadata only and is
  permanently `identity:"unknown"`; it never claims `verified` and never opens
  the database file to probe it. Auxiliary `-wal`/`-shm`/`-journal` paths are
  pre-checked with link metadata before SQLite is asked to open.
- **Read consistency and budget.** Search and readback run one
  `BEGIN DEFERRED` snapshot. Row/byte/deadline budgets are checked before every
  row; `progress_handler` requests cancellation at the first expired checkpoint,
  with an independent `sqlite3_interrupt` fallback at soft budget + 1000 ms.
  Statements are destroyed, the cancel source removed and the transaction ended
  (`COMMIT` → `ROLLBACK` → `is_autocommit`) before the ending probe.
- **Readback error priority.** Reference validation moved before any snapshot
  copy or D1 refusal. Execution paths E1–E4 and content judgments C1–C4 are
  separated; the transaction only records the query outcome and ref freshness
  is decided after release. `diagnostics[]` carries failed secondary signals
  (at most 8, per-class retained, `suppressed` counted). A COMMIT error routes
  to C3 and never invents `REF_*`; it preserves the earlier query error.
- **Strict snapshot D1.** `--strict-snapshot` refuses Hermes before
  `effective_mode` (search) and after ref validation but before any copy
  (readback): `DB_UNAVAILABLE` + `strict_snapshot_unsupported_for_hermes_db`.
  Archive-fallback refs keep their own strict refusal.
- **recent and DB errors.** `memory_recent` maps corrupt/not-a-database pages
  to `DB_CORRUPT`; initial corruption fails the source, tail corruption stays
  `partial`/`RECORD_SKIPPED` and keeps the other sessions.
- **Contract v3.** `contract_version` 2→3; `BUDGET_ROWS`; search
  `detail.carrier`; readback `diagnostics[]` and top-level `detail.carrier`
  (11 keys). MCP `result.isError` matrix is asserted over the serialized
  `tools/call` response; non-parameter exit-2 read failures are results, not
  JSON-RPC protocol errors.
- **Diagnostics switch.** `sources[].diagnostics.carrier.observe_root: true`
  reports whole-tree changes as structural blocking signals in
  `detail.carrier.signals[]` (and `side_effects[]`), without rewriting the
  carrier/DB/ref primary.
- **Caching.** Exact/hybrid cache hits keep their previous behavior but carry
  live-carrier evidence (`cache:"unverified"`, `health:"ok"`); strict Hermes
  cache hits are intentionally refused by D1.

## 0.2.4 — 2026-12-01

Previous release: reproducible static-CRT distribution; see the v0.2.4 tag and
release assets for the binary lineage.
