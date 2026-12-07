# CLI 参考

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## CLI

```
agent-memory init     --root <runtime-root>
agent-memory capture  --root <runtime-root> --source <path> --provider <claude|codex|opencode> [--domain <access-domain>]
agent-memory capture-all --config <recall.json> [--root <runtime-root>] [--domain <d>] [--source <id>] [--session-since <rfc3339>] [--plan] [--skip-if-locked] [--background]
agent-memory read     --root <runtime-root> --sha256 <hex> --domain <access-domain> [--out <file>]
agent-memory attach   --root <runtime-root> --request <json|@file>
agent-memory attachments --root <runtime-root>
agent-memory attachment-read --root <runtime-root> --domain <access-domain> --capture-id <id> --seq <n> [--out <file>]
agent-memory status   --root <runtime-root>
agent-memory reconcile --root <runtime-root>
agent-memory gate     --job <grounding|verify> --state <file> [--idle-minutes <n>] [--max-defer-hours <n>]
agent-memory coverage --root <runtime-root> [--config <report-config.json>]
agent-memory replay   --root <runtime-root> --domain <access-domain> [--parser-version <v>] [--model-version <n>]
agent-memory derived-read --root <runtime-root> --derived-ref derived:<generation>:<sourceKey> --domain <access-domain> [--out <file>]
agent-memory scrub    --root <runtime-root> [--skip-if-locked]
agent-memory compact  --root <runtime-root> [--dry-run]
agent-memory compact-records --root <runtime-root> [--dry-run]
agent-memory audit-scan --root <runtime-root> --patterns <json|@file>
agent-memory memory_search --config <recall.json> [--strict-snapshot] [--request <json|@file>]
agent-memory memory_read   --config <recall.json> [--strict-snapshot] [--request <json|@file>]
agent-memory memory_recent --config <recall.json> [--request <json|@file>] [--hook-session-start [--brief [--log <file>] [--host <claude_code|opencode|codex|dsh|workbuddy|kimi_code|pi|hermes>]] [--now <rfc3339>] [--utc-offset <±HH:MM>]]
agent-memory tasks [--json] [--task <id>] [--now <epoch>] [--heartbeat-window <seconds>] (--am-learning-root <dir> | --kanban-db <file> | --ocsr-log <file> [--ocsr-tail <n>] | --opencode-active-json <file> [--opencode-bindings-json <file>])
agent-memory tasks show <task_id> [same source flags]
agent-memory events record|prune|stats|export --config <recall.json> [--event <json|@file>] [--hit-id <id>] [--include-query]
agent-memory index         --config <recall.json> [--source <id>] [--rebuild] [--background]
agent-memory learning init   --root <absolute-learning-root>
agent-memory learning ingest --root <absolute-learning-root> --candidate <json|@file> [--archive <absolute-archive-root> --domain <access-domain>] [--override-rejected <reason> [--actor <host:session>]]
agent-memory learning show   --root <absolute-learning-root> --candidate-id <id>
agent-memory learning list   --root <absolute-learning-root> [--status candidate] [--include-tasks]
agent-memory learning workspace --root <absolute-learning-root> [--state active|done|abandoned|stale|all] [--stale-days <n>] [--now <rfc3339>]
agent-memory learning dedup  --root <absolute-learning-root> --candidate-id <id> --report <json|@file> --disposition <duplicate|related|contradicts|new> --reason <text>
agent-memory learning reuse  --root <absolute-learning-root> --candidate-id <id> --task <id> --outcome <pass|fail> --actor <host:session> [--notes <text>] [--client-seq <n>] [--idempotent]
agent-memory learning validate --root <absolute-learning-root> --candidate-id <id> --reviewer <identity> --verdict <pass|fail> --report-ref <ref> [--notes <text>]
agent-memory learning qualify --root <absolute-learning-root> --candidate-id <id> --state <rejected|deferred|cleared> --actor <host:session> [--basis <text>] [--counterexample <text>] [--counterexample-ref <ref>] [--owner <identity>] [--trigger <text>] [--archive <absolute-archive-root> --domain <d>]
agent-memory learning qualified --root <absolute-learning-root> [--state <rejected|deferred|cleared>] [--query <text>] [--limit <n>] [--audit] [--json]
agent-memory learning task create  --root <absolute-learning-root> --claim <text> --actor <host:session>
agent-memory learning task claim   --root <absolute-learning-root> --candidate-id <id> --actor <host:session> [--note <text>]
agent-memory learning task abandon --root <absolute-learning-root> --candidate-id <id> --actor <host:session> --reason <text>
agent-memory learning task show    --root <absolute-learning-root> --candidate-id <id> [--stale-days <n>] [--now <rfc3339>]
agent-memory learning inject --root <absolute-learning-root> [--max-tasks <n>] [--max-bytes <n>] [--now <rfc3339>] [--check] [--json]
agent-memory learning anomalies --root <absolute-learning-root> [--since-seq <n>] [--now <rfc3339>] [--json]
agent-memory learning migrate --root <absolute-learning-root> --to 3
agent-memory learning gate   --root <absolute-learning-root> --archive <absolute-archive-root> --domain <access-domain> (--candidate-id <id> | --candidate <json|@file>)
agent-memory learning gate-target --root <absolute-learning-root> --candidate-id <id> [--archive <absolute-archive-root> --domain <d>]
agent-memory learning export --root <absolute-learning-root> --candidate-id <id> [--out <file>] [--archive <absolute-archive-root> --domain <d>]
agent-memory mcp           --config <recall.json> [--strict-snapshot]
agent-memory surface       [--json]
```

- `agent-memory surface --json` is the generated call-surface contract. For
  every MCP tool it prints the complete `inputSchema` (top-level `type`,
  `additionalProperties`, `$schema` when present, and `properties` with
  `enum` / `minimum` / `maximum` / `default`), the three call forms, CLI
  example/args, required/optional fields, output keys, and the executable fix
  hints. Hints render bounds and enums from that same schema: if a `maximum`
  or `enum` is absent, the hint omits it rather than repeating a stale
  constant. An index hint gives `agent-memory index --config <recall.json>
  --source <id>` (never the bare `agent-memory index --source <id>`) as:
  - `command_args` — the authoritative lossless argv array; exec it directly,
    no shell;
  - `command_ps` — Windows PowerShell **5.1** form: `--%` stop-parsing plus
    CRT-quoted arguments. Emitted only for literals verified safe; PS 5.1
    still expands `%VAR%`, and a trailing `\` or any double/smart quote
    changes the native boundary.
  - `command_pwsh` — PowerShell **7** form: single-quoted arguments with
    `''` / `‘‘` / `’’` doubling. Emitted only for the same verified-safe
    literals.
  - `command_sh` — POSIX sh single-quoted form: **every** argument is quoted,
    `'` → `'\''`, so `audit[1]` cannot glob, `#audit` cannot comment, and
    `$(cmd)`/backticks cannot execute.
  Risk characters (`%VAR%`, a trailing `\`, ASCII `"`, smart quotes `‘’“”`,
  control characters) mean **no** `command_ps`/`command_pwsh` is emitted: the
  detail carries `command_args` plus `command_note` telling the caller to exec
  the argv directly. Runtime parameters are always quoted; `<...>` is treated
  as a placeholder only in static examples, never in a runtime command.
  `command_args` is the preferred form for every caller; the shell strings are
  generated renderings for the safe subset, so compare the argv after pasting.
  Documentation and tests should quote these fields instead of hand-writing
  invocation strings.
- The three names are distinct layers:
  - **MCP wire name**: `memory_recent` — the bare `name` returned by
    `tools/list`, and the value `tools/call.params.name` accepts. Example:
    `{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_recent","arguments":{}}}`.
    Passing `mcp__agent-memory__memory_recent` here returns `-32601`.
  - **Host registration name**: `mcp__agent-memory__memory_recent` — how hosts
    such as Hermes/Claude register this server's tools for the model. It is
    not a stdio wire name.
  - **Host code execution**: `tools["agent-memory"].memory_recent({...})` —
    only inside the host's JS sandbox. A bare `tools.memory_recent` is a
    host-layer mistake that never reaches the server, so the server cannot
    validate it (the stdio test can only show the server answer for a
    simulated wire name, not the host interception).
- All commands print machine-readable JSON on stdout. `read`,
  `attachment-read` and `derived-read` without `--out` write raw bytes to stdout
  and the JSON report to stderr; `events export` writes JSON Lines to stdout and
  its envelope to stderr.
- Exit codes: `0` ok · `2` usage/config (including an event that fails schema
  validation or an unverifiable external anchor) · `3` io/state (including a
  corrupt manifest) · `4` lock held · `5` access denied (fail-closed) ·
  `6` not found / integrity · `7` capture failed · `8` coverage anomaly
  (report still on stdout) · `9` replay partial/failed (report still on
  stdout) · `10` scrub found corruption (report still on stdout) ·
  `11` telemetry disabled or event storage unavailable (`events`).
- `learning` is a separate command family with its own explicit
  `--root <absolute-learning-root>`; it never uses the archive runtime root or a
  recall configuration (see "Candidate learning store (stage 3 S1)"). The
  exceptions are `learning gate`, the optional `learning ingest
  --archive/--domain` precondition, and the optional gate of
  `learning gate-target` / `learning export`, which take an explicit
  `--archive <absolute-archive-root>` and only ever read from it (see "Source
  and evidence gate (stage 3 S2)", "Dedup dispositions, supersession and gated
  ingest (stage 3 S3)" and "Target routing, reuse/validation events and review
  export (stage 3 S5)"); a gate verdict never writes either root.
- Stage 4 adds `learning workspace`, `learning task create|claim|abandon|show`
  and the explicit `learning migrate --to 3`; stage 7 adds `learning qualify` /
  `learning qualified` and the current storage schema is v5
  (`learning init` creates it directly; v5 has no downgrade path). Task
  candidates are hidden from `learning list` unless `--include-tasks` is given
  and are refused by `gate`/`dedup`/`gate-target`/`export` with
  `TASK_NOT_ROUTEABLE` (see "Workspace tasks (stage 4, schema v4)" and
  "Rejection and deferral qualification (stage 7)").
- Reference return contract (stable; changing it is a breaking change):
  object readback uses the 64-hex object address; record readback uses the
  64-hex record SHA-256; attachment readback uses `<captureId>#<seq>` via
  `--capture-id/--seq`; derived readback uses
  `derived:<generation>:<sourceKey>`. All readbacks verify SHA-256 before
  returning bytes and re-evaluate access from committed mappings.
- `coverage` uses `--config` or `<root>/config.local.json`; without either it
  reports the archive-only view (no declarations/baselines).
- `compact` prints `ok`, `dryRun`, `objectsScanned`, `candidates`,
  `compressed`, `notWorth`, `alreadyCompressed`, `converged`, `tooLarge`,
  `corrupted`, `errors`, `storedBytesBefore/After`, `savedBytes` and a bounded
  `errorSamples` list; exit `0` ok, `3` when objects failed verification or
  I/O (nothing unverified is ever deleted). `audit-scan` prints counts only
  and exits `0` when the scan ran, `2` for malformed patterns, `3` when
  objects could not be read/decoded.
- `replay` writes only `derived/` and returns per-source
  `status` (`replayed|reused|empty|parse_failed`), artifact digest, checkpoint
  reuse flag and `derivedRef`. A changed source is re-parsed; unchanged sources
  are reused (see the P5 section).

- The `memory_*` commands print the frozen recall envelope on stdout and exit
  with the derived code (`0` ok · `2` invalid request/offset · `3` all
  requested sources unconfigured · `4` no results with a degraded source ·
  `5` `REF_*` · `10` results returned with a degraded source). `--request`
  accepts inline JSON or `@file`; stdin is used when it is omitted.
  `memory_search` also accepts an optional `session_id` (exact string, at most
  200 characters); non-session sources answer `empty` with
  `detail.reason = "session_filter_not_applicable"`. The P4 request keys are
  `related_hops` (`1|2`, Archive `related[]`) and, on `memory_read`,
  `context: "turn"` (Archive-only complete-turn assembly). The L3 request key is
  `mode` (`auto` default / `exact`) plus its exact-only filters — see "Live
  full-text index and exact mode". `memory_recent` uses the same envelope and
  adds the all-optional hot-layer request above; in hook mode it ignores
  `--request`, never prints JSON and always exits 0 (empty stdout on any error).
- **Scan fallback is text-only.** When a source answers with
  `detail.exact.mode = "scan_fallback"`, the scan read only text bodies; tool and
  reasoning rows are outside that scope. The block always carries
  `fallback_scope = "text_only"` and `fallback_reason`
  (`INDEX_MISSING`/`INDEX_STALE`/`INDEX_CORRUPT`), plus a `hint` and
  `command_args` for `agent-memory index --config <recall.json> --source <id>`.
  Run that command when the query needs tool input/output or reasoning content;
  the index path is unchanged.
- `index` builds or incrementally updates the live full-text cache (the only
  writer of `<cache_root>/live/`); `--source` limits it to one configured source
  and `--rebuild` forces a full rebuild. Its report carries a whole-run `cost`
  and a per-source `cost` whose `phases` are `live_scan`,
  `archive_manifest_parse`, `archive_carrier_rebuild`, `archive_projection`,
  `finalize` (counters + newest time + `meta`), `index_migration` (once, when an
  older file is widened) and, when `interpreter.embedding` is configured,
  `vectors`; the per-source `cost.counters` add `manifest_parse_count`,
  `index.full_rescan.<reason>`, `index.mtime_only_refresh`,
  `index.tail_completion`, `index.scan_bytes`, `index.probe_reads|probe_bytes`
  and the `vectors.*` counters.
- `index-digest --config <recall.json> [--source <id>] [--json]` is the §G
  equivalence oracle: a **read-only** normalised digest of each source's live
  index (`units`, `doc_keys`, `conversation_units`, `sessions`,
  `archive_sessions`, vectors). It never writes a file, never takes the index
  write lock and never changes a retrieval result. Per table it reports
  `{count, digest}`; `sessions` and `archive_sessions` also expose a per-key
  digest so a mismatch names the row. Vectors are reported as
  `doc_key → input_sha256` plus `input_sha256 → sorted set of sha256(quantised
  row)`. The set (not a single value) keeps every row that shares an input
  hash, so a non-deterministic backend cannot be masked by parse order. Without
  `--json` it prints one line per source (`units=… units_digest=… …`). The
  vector block's `status` is `ready`, `missing` (no file), `unreadable` (the file
  exists but the read failed twice — a scanner holding it, a transient I/O error;
  nothing was parsed) or `corrupt` (the bytes were read and are not this crate's
  cache). `unreadable` is deliberately **not** `corrupt`: a retry usually clears
  it, and the two say different things about the bytes.

  **Exemptions** (the only differences ignored, as constants in
  `recall::fulltext::digest::DIGEST_EXEMPT_FIELDS`): row order (every table is
  hashed as a sorted line multiset), insert-time `rowid`s, the time fields
  (`meta.built_at_ms`, `meta.newest_unit_ts`, capture `captured_at_ms`), and
  vector float values (quantised bytes are compared). Everything else is
  content.

  The regression suite (`tests/regression_matrix*.rs`) runs every scenario
  twice over one frozen input — once incrementally, once with a fresh
  `--rebuild` cache — and compares `index-digest`; on a mismatch it prints the
  differing table and row. `tests/support/matrix.rs` also replays the committed
  manifests and compares the result with `state/records.json` (the record
  ledger oracle: first writer wins, exactly like capture's `or_insert`).

  **Known gaps.** Scenarios the current code cannot satisfy are listed in
  `tests/regression_matrix.rs::KNOWN_GAPS`; the test asserts the two paths still
  differ there, so a batch that fixes a gap must remove it from the list (the
  test then fails until it does). Current gap: an OpenCode in-place text update
  that keeps an older row's timestamp. Two former gaps — a JSONL replacement that
  keeps both size and mtime, and a prefix rewrite that also grows the file — are
  closed by the carrier file identity and the head / anchor probes and now assert
  equivalence.
- `capture-all`, `index` and `audit-grounding` accept `--background` (Windows
  background mode for the scheduled work; paired on every exit path) and all
  three reports carry `cost`; `audit-grounding` reports its own sample. Without
  `--background` no `background` key appears and nothing else changes.
- `mcp` speaks newline-delimited JSON-RPC 2.0 on stdio with the same two
  read-only tools and the same core.

- `read --sha256` addresses either a whole object (whole source file bytes) or
  a single captured JSONL record (its exact raw source line bytes). Both are
  SHA-256 verified before returning.
- `attach` takes the full P4 request JSON (`provider`, `source`, `contentRef`,
  `target`, `roots`, `access`, optional `maxBytes` / `recordSha256` /
  `mediaType`), prints the report (including `status`, `sha256`, `bytes`,
  `observedBytes`, `captureId`, `attachmentId`) and exits `0` archived, `5`
  unauthorized, `7` any other explicit rejection. `attachments` lists every
  committed mapping; `attachment-read` reads one by `captureId` + `seq` with the
  same fail-closed access checks (raw bytes to stdout, JSON report to stderr,
  or `--out`).
- `capture` reports `change` (`initial|append|skipped_unchanged|forced_recapture|
  degraded` for JSONL; `initial|baseline|delta|skipped_unchanged|degraded|
  recovered_after_crash|sqlite_locked|sqlite_unavailable` for SQLite),
  `changeReason`, `generation`, `offset`, `line`, `fileLen`,
  `incompleteTailBytes`, `recordsMalformed`, `errors`, `anomalies` and (SQLite
  only) a `sqlite` block on top of the P1 fields; existing consumers keep
  working.
