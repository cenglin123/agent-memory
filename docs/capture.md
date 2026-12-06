# 采集（Capture）

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## SQLite evidence capture (`src/capture_sqlite.rs`, P3, stage-2 S1)

OpenCode keeps its sessions in SQLite (V1 `session`/`message`/`part`, V2
`session_v2`/`session_message`) or, for older installs, in legacy JSON storage
files. SQLite sources are **not** copied as whole files; they are archived as
the plan's combined evidence unit: **chunked whitelist baseline + watermark
row-level delta**.

### Capture profiles (S4.5): a new framework is a provider + a profile

Every framework-specific identifier the engine uses lives in one
`SqliteCaptureProfile` (defined in `capture_sqlite.rs`). The engine itself
contains no OpenCode (or other framework) table or column names. Fields:

| field | meaning | OpenCode value |
|---|---|---|
| `profile_id` | stable id recorded in every manifest, collector state and observation state | `opencode` |
| `tables` | table whitelist in baseline export order (chunk order follows it) | `session, message, part, session_v2, session_message, project, todo` |
| `replay_order` | parent-first insert order for replay materialization | `project, session, session_v2, message, session_message, part, todo` |
| `session_tables` | session tables as `(table, session key column)` | `(session, id), (session_v2, id)` |
| `session_time_column` | session recency column the `--session-since` filter applies to (epoch ms) | `time_updated` |
| `child_session_columns` | child tables and the column linking a row to its session (per-table override; unlisted tables are never session-scoped) | `message/part/session_message/todo` via `session_id` |
| `watermark_columns` | watermark candidates in priority order for tables without an override | `time_updated, seq, time_created, created` |
| `table_watermark_overrides` | per-table watermark candidates (checked before the default) | — |
| `excluded_tables` | explicitly excluded (credential-like) tables, documented per framework; outside the whitelist nothing is read anyway (`SELECT count(*)` facts only) | — |

Selection is provider-based: `profile_for_provider` resolves the profile
registered for the provider and falls back to the OpenCode profile (which
covers `claude`/`codex` and every pre-S4.5 capture). Registering a profile for
a future framework provider is `register_sqlite_capture_profile(provider,
&PROFILE)` — the extension point for "new framework = cc-switch provider +
capture profile"; no engine change and no new capture enumeration. Tests may
select a profile explicitly through `CaptureOptions::sqlite_profile` (an
unknown id fails the capture instead of falling back). Manifests
(`ManifestSqlite.profile_id`), collector state and observation state record the
profile id; evidence or state written before profiles existed (field missing or
empty) is interpreted as `opencode`, and an observation state naming a
*different* profile is rejected: a profile switch never diffs across profiles
and requires a new baseline (identical content dedupes to the existing
baseline). Replay resolves the profile from the evidence's `profile_id`, so a
non-OpenCode profile must be registered before its evidence is replayed. A
session re-entering the `--session-since` scope with an update timestamp at or
below the table watermark stays in the documented blind window until
`--verify` corrects it. The OpenCode profile is item-for-item the constants
and column names the engine hardcoded before S4.5 (pinned by unit tests); the
old `SQLITE_TABLE_WHITELIST` / `PARENT_FIRST_TABLE_ORDER` constants remain as
aliases of it. Synthetic Hermes-style and MCode-style profiles (built from the
cc-switch provider schemas) are exercised end to end in
`tests/p3_sqlite_profiles.rs`.


- **Detection**: provider `opencode` + the `SQLite format 3\0` file header. A
  SQLite source never takes the whole-file or JSONL path.
- **Table whitelist (credentials never enter the evidence)**: row content is
  read only from the capture profile's `tables` — for OpenCode
  (`SQLITE_TABLE_WHITELIST`) those are `session`, `message`, `part`,
  `session_v2`, `session_message`, `project`, `todo`. The real
  OpenCode database also holds `credential`, `account`, `control_account`,
  `kv`, `event`, ... — those tables are **never read row-by-row**; every
  observation records only `{table, row_count}` facts (`SELECT count(*)`),
  reported as `excludedTables` (capture report and coverage row). Unknown
  *columns* on whitelisted tables are stored verbatim. A negative test fills
  `credential`/`account`/`kv`/`event` with sentinel secrets and byte-scans the
  whole runtime root afterwards: the sentinel never appears.
- **Baseline = chunked export, one read transaction** (no backup-API copy, no
  whole-file image): every whitelist table is streamed in primary-key order
  into content-addressed chunk objects (role `sqlite_baseline_chunk`, each
  ≤ 32 MiB uncompressed, zstd JSONL with a self-describing header line). The
  manifest records the ordered chunk list, per-table row counts, the
  `CREATE TABLE` statements, per-table watermarks and a digest over the chunk
  list (`baselineDigest`). At an 8.8 GB source the baseline cost is
  proportional to the whitelisted payload, and a mid-baseline writer is
  composed by the read transaction, never by file copying.
- **Watermark deltas**: between baselines each run performs one read
  transaction (one observation) per source. Tables with a watermark column
  (the profile's candidates — OpenCode: `time_updated`, else `seq`, else
  `time_created`, else `created`, in that priority) re-read only rows past the
  stored `(value, pk)` watermark; no index is created or consulted (the source
  is read-only). Deletes are found by
  comparing the primary-key set (`SELECT pk` only) against the previous
  observation. Tables without any watermark column (`project`, `todo`) are
  read in full and compared by row hash (state keeps only pk→hash; tables above
  10k rows are reported as `oversizeFullScanTables`). Each delta line carries
  exactly the observable facts — `capture_seq`, `observed_at_ms`, `table`,
  `key`, `op` (`insert|update|delete`), `before`, `after` — stored as one zstd
  object (role `sqlite_delta`, format `sqlite-delta@2`) with one manifest
  record per line. `before` images are read back from the *evidence* (baseline
  chunks + delta lines), never from collector state; rows whose archived
  content is identical are dropped as no-op touches, and rows whose archived
  image cannot be resolved are recorded with `before=null` and counted
  (`missingBeforeRows`). **No transaction boundary is claimed**: it is what one
  consistent read saw.
- **Incremental reads follow the change, not the store**: the baseline's chunk
  manifest records each chunk's `[min key, max key]` and every delta batch
  records its per-table key range, so `before` lookups decompress only the
  chunks/batches whose range contains the touched keys. A delta batch recorded
  without key ranges (a manifest written before the ranges existed) is treated
  as possibly containing every tracked key and is always read. An observation
  with no
  changes — or with inserts only — decompresses no evidence object at all; a
  steady-state cycle reads a few tens of MiB where a whole-chain read would
  have pulled gigabytes. The collector counts every decompressed evidence byte
  (`evidence_decompressed_bytes()`) and the scale test bounds it.
- **Baseline triggers only when incremental capture cannot continue**: first
  capture, whitelist schema change, a whitelist table/column unknown to the
  baseline generation, explicit `--rebaseline`, a changed `--session-since`
  filter (`filter_changed`), the delta chain's raw bytes exceeding 50% of the
  baseline bytes (`delta_chain_threshold`, `BASELINE_CHAIN_BYTE_PERCENT`), a
  missing observation state or baseline chunk, or unclassifiable collector
  state. The old fixed chain limits (8 deltas / 512 KiB / 15 minutes) are gone:
  at a 30-minute cycle they re-baselined an 8.8 GB database on every run. A WAL
  growth or an mtime change alone never triggers a baseline; it is reported
  (`walBytes`) and at most produces a row delta.
- **Replay**: `capture_sqlite::replay_sqlite(archive, source, upto_seq, domain)`
  loads the nearest baseline at or before the point (chunk-verified, seeded
  with every baseline table) and applies the deltas of that generation in
  order. It preserves table, primary key and raw row content.
  `read_baseline_rows` returns the archived baseline rows. Content reads
  (chunk and delta bytes) go through the caller's access domain and fail
  closed; `sqlite_baselines` only projects manifest *metadata* and carries no
  content. The derived replay *materializes* a readable database from the
  manifest's `CREATE TABLE` statements plus the replayed rows — inserts run
  with `PRAGMA foreign_keys = OFF` in the capture profile's parent-first order
  (OpenCode: `project → session/session_v2 → message/session_message →
  part/todo`), so
  child rows that appear before their parents in a delta cannot fail the
  rebuild, and `PRAGMA foreign_key_check` afterwards reports (never fails) any
  residual violation.
- **Session filter (`--session-since <rfc3339>`)**: only sessions whose
  session time column (profile: `time_updated`) is at/after the threshold are
  captured, plus their child rows
  in `message`/`part`/`session_message`/`todo` (scoped through the selected
  session set); `project` is always captured in full. Semantics that matter in
  production:
  - **The threshold must be fixed.** A rolling threshold (`now - 7d`
    re-evaluated every cycle) changes every run and therefore re-baselines
    every run — `filter_changed` is by design a full baseline trigger. Pass a
    fixed RFC 3339 timestamp; the trial backfill uses one fixed cutoff, and
    dropping the filter for the full backfill re-baselines exactly once.
  - **`--verify` must pass the same filter** as the surrounding captures; the
    verification scan (and its effects) never leaves the scope.
  - **A session re-entering the scope** (it became active again and crossed
    the threshold) — or re-touched inside it, e.g. re-created under the same
    id — has its never-archived child rows backfilled in that same
    observation, not only its future writes. Rows the regular watermark read
    already collected, or that the previous observation already archived, are
    never re-recorded, so the backfill cannot mint duplicate keys.
  - **A whitelist child table without a `session_id` column** cannot be
    scoped: it is captured in full and reported as `unfilteredTables` (capture
    report, coverage row and collector state) instead of failing the capture.
  - A whitelist table without any watermark column (e.g. `project`) is read in
    full every observation and compared by row hash regardless of the filter.
  The filter is recorded in the state and both reports (`sessionSinceMs`);
  changing it re-baselines (`filter_changed`).
- **Verification (`--verify`, or the 7-day cycle recorded in the state)**: the
  watermark method cannot see content-only edits (watermark column unchanged)
  or writes at/below the watermark. Verification streams every whitelisted
  table in canonical key order on both sides — the archived rows (chunk lines
  streamed one line at a time, delta corrections as a small in-memory overlay)
  against an ordered source scan — and compares per key, so verification
  memory is one line per stream plus the overlay, never the table's row count
  (measured: ≈60 MiB at 250k×2.5 KB rows, ≈110 MiB at 2× rows, far under the
  300 MiB budget). Both streams are walked in SQLite's own order: keys are
  decoded into typed sort values (`NULL < numbers < text < blob`; numbers by
  value, text/blob by bytes — the BINARY collation), so integer, composite and
  `rowid` keys compare exactly as `ORDER BY` orders them. A table whose
  primary key is declared with a non-BINARY collation, and any table whose
  streams turn out non-monotone mid-merge, takes the bounded-map path instead
  (same run, identical corrections) and is named in the report
  (`verifyBoundedTables`). It reuses the capture's session scope when
  `--session-since`
  is in force: out-of-scope rows are never corrected, never counted and never
  keyed. Mismatching rows are committed as correction deltas
  (`verifyCorrection` in the manifest) and counted (`verifyMismatchesTotal`,
  `lastVerifyAtMs`). Verification never writes to the source, never copies the
  database, and never rewrites the observation key sets — the next regular
  observation rebuilds them from the source within the same scope.
- **Ids/keys**: primary key when the table declares one, `rowid` otherwise,
  content hash for `WITHOUT ROWID` tables without a key; repeated (e.g. NULL)
  primary keys are disambiguated with `#rowid:`/`#dup:` suffixes instead of
  letting one row overwrite another. Values keep their exact form:
  integers/reals as numbers, text as text, invalid UTF-8 and blobs as
  `{"blob_hex": …}` / `{"invalid_utf8_hex": …}` — nothing is dropped.
- **Dedupe facts**: an identical baseline export (same chunk digest) never
  becomes a second generation (`snapshot_deduplicated:*`) — dedupe is refused
  when the previous baseline chunks are missing, so lost evidence is rebuilt
  instead of reported as "no change", and an explicit `--rebaseline` always
  commits a fresh generation. Identical objects are stored once.
  `duplicatePayloadRows` counts payload values (`data`/`content`) observed
  identically in more than one table — the V1/V2 coexistence case (baseline:
  all rows; delta: changed rows). Both raw rows stay archived; the count is a
  fact, not a merge.
- **Health, not empty success**: `sqlite_locked` (busy timeout, including a
  lock taken between the preflight read and the baseline transaction) and
  `sqlite_unavailable` (corrupt/unreadable) are explicit failures with
  `ok=false`, an anomaly, and a `lastUnavailable` entry in the coverage report.
  Nothing is written and no watermark advances. A later *successful* observation
  (changed or not) clears `lastUnavailable`, so `ok` reflects current health.
  A damaged OpenCode database header (a `.db`/`.sqlite`/`.sqlite3` name or a
  broken magic) routes to this path and fails as `sqlite_unavailable`; it is
  never silently archived as a generic whole file. Deleting the source clears the
  pending flag as history (it stays counted in `errorsTotal`), so `source_missing`
  reports `ok=true` on both the capture report and the coverage report instead of
  keeping a stale failure forever.
- **Baseline triggers are facts, not alarms**: `schema_change`,
  `unknown_table_or_column`, `filter_changed`, `rebaseline_requested` and
  `delta_chain_threshold` appear as `snapshotTrigger` / `lastSnapshotReason`
  and do not flip `ok`. `observation_state_missing`, `baseline_unavailable` and
  `unclassifiable_state` are "incremental capture was not safe" conditions:
  they take a fresh baseline but report `status=degraded` / `ok=false` (so the
  CLI exits non-zero and `report.ok` always agrees with `coverage.ok`); the
  state is repaired in the same run and the next run is healthy. A schema drift
  noticed mid-observation is `degraded` too.
- **Format versions**: baseline chunks `agent-memory/sqlite-baseline@2`, delta
  lines `agent-memory/sqlite-delta@2` (tag recorded in each manifest as
  `baselineSchema` / `deltaSchema`), observation state
  `agent-memory/sqlite-observation@2`. A @1 state file is rejected with an
  explicit "unsupported observation schema … not trusted" anomaly and forces a
  baseline (production never held @1 data, so no migration exists).
- **Honest limit (blind window)**: inserts that share the watermark value of
  the last observation are still captured — a key the previous observation
  never saw is an insert even when it sorts before the watermark key. The
  remaining blind window: a row that changes and changes back entirely between
  two observations, a content-only edit that leaves the watermark column
  untouched, and writes at or below the watermark (including backdated child
  rows of already-selected sessions). The report and the coverage row publish
  the observation watermark, `observationIntervalMs` and a `blindWindow`
  statement instead of claiming completeness; the verification pass recovers
  these rows at the next cycle. Intermediate states between observations are
  never invented.
- **Crash order**: baseline chunk / delta object → read-back verification →
  manifest commit → record index → observation state → source watermark. A
  crash before the commit leaves orphan objects (reported, reused on rerun); a
  crash after the commit but before the state write is detected on the next run
  (only when a state exists and the manifest really occupies `state.seq + 1`)
  and the committed unit is *adopted* (`change=recovered_after_crash`) instead
  of being written twice — baselines are adopted from manifest facts (chunk
  digests, per-table watermarks), deltas by recomputing the observation against
  the previous state and comparing it with the committed lines. The adopting
  run reports `degraded` / `ok=false` once, because the acquisition followed a
  crash, and the next run is clean again. A *baseline* adoption rebuilds the
  observation from manifest facts, so its primary-key sets start empty and
  untrusted: the adopted window cannot see deletes or same-value low-key
  inserts. The next capture therefore runs a full verification automatically
  (`lastVerifyAtMs` starts at 0) and its correction deltas heal the window;
  `--verify` forces the same check immediately.
- **Observation state** (`state/sqlite/<hash32>.obs.zst`, format
  `sqlite-observation@2`) is collector state, not evidence: it holds per-table
  watermark + primary-key set (and pk→hash for tables without a watermark
  column), the selected session set and the non-whitelisted row counts. It
  stores **no row content**. It is bound to its source, its `captureSeq` and a
  digest of its own fields, so a foreign sequence, corruption, accidental
  tampering or an older format version is detected and reported
  (`sqlite:observation_state_unreadable`); the run then takes a fresh baseline
  (deduplicated when the database itself did not change) instead of diffing
  against altered state. A state exactly one sequence ahead of `state` is only
  accepted when a committed manifest actually exists at that sequence (the real
  crash window); a `+1` state without it is rejected.

Legacy JSON storage files (`storage/message/**/*.json`, `storage/part/**`) are
archived as whole files. Identical JSON content is one object even when it
appears under multiple session directories (`objectsDeduped`), and repeated
captures are no-ops.

## JSONL incremental capture (`src/capture_jsonl.rs`, P2)

Plain JSONL sources (Claude Code `projects/**/*.jsonl`, Codex
`sessions/**/rollout-*.jsonl`) are captured by byte-offset watermark instead of
whole-file re-reads. Compressed rollouts and every other source kind keep the
full-capture path in `src/capture.rs`.

- **Watermark per physical file**: `offset` (end of the last *complete* record,
  including its newline), `line`, `records`, `generation`, the whole-file
  `fingerprint`, and two probe digests (`head_probe`, `anchor_probe`) over
  `min(offset, 8 KiB)` of the committed prefix.
- **Commit order**: object staged → hash-addressed → read back and re-verified →
  manifest committed → record index saved → watermark advanced. Only complete
  records move the watermark, so an incomplete trailing record is re-read next
  run and a crash never resumes past the last complete record.
- **Change classification** (cheap signals only): `initial`, `append`,
  `skipped_unchanged`, `forced_recapture` (`length_regression` /
  `same_length_rewrite` / `prefix_rewritten`, or `legacy_watermark_without_probes`),
  and `degraded`. mtime is *not* trusted: growth is detected from length plus
  probes, so "file grew but mtime did not move" is an `append`.
- **Non-append changes** never resume on the old offset: the whole file is
  re-captured into a new **generation** object, and every previous generation's
  objects stay on disk and stay readable through their manifests. Nothing is
  inferred from the file name, so active→archived moves and resume/fork segments
  are simply independent physical sources; logical ownership is left to the
  derived layer.
- **Explicit degradation**: when a concurrent writer makes the read
  unclassifiable (`source_shrank_during_read`, `source_rewritten_during_read`)
  the run reports `status=degraded`, `ok=false`, counts the error, records an
  anomaly and leaves the watermark untouched.
- **Probe provenance**: the manifest fingerprint is taken *before* the chunk read
  (so it can never describe bytes that land after the read), and the watermark's
  probes are derived from the *verified bytes just committed* where possible: the
  anchor from the committed chunk when its window fits inside it, the head from
  the full-capture chunk or carried forward from the previous watermark across a
  verified append. Residual cases that fall back to the live file: the anchor
  window starting before this run's delta, and the head window when an append
  grows the probe window past the previous one.
- **Honest limit**: detection is bounded-verification. An in-place rewrite that
  preserves the length, the first 8 KiB, the last 8 KiB and the probe window at
  the committed offset is indistinguishable from an unchanged file and reports
  `skipped_unchanged`. Full-prefix verification would make every run O(file
  size), which the plan forbids.
- **Truncation is never swallowed**: a forced recapture whose new content has no
  terminator still commits a (zero-record) generation, reports
  `change=forced_recapture` + `discontinuity:*` and reaches the coverage report.
  Only the *append* path may return `skipped_unchanged` with a held-back tail.
- **Counters** (`discovered` / `captured` / `skipped` / `errors` / `bytes`):
  `recordsDiscovered` counts the records covered by the source up to the
  committed watermark, `recordsNew` the ones committed by this run, and
  `recordsDeduped` the ones already committed (the untouched prefix of an append
  counts here — the append path deliberately does not rescan it).
- **Malformed records are evidence**: a line that is not valid JSON is captured
  byte-exact and counted in `recordsMalformed` + `anomalies`; nothing is
  silently skipped.
- **Test seam**: `capture_jsonl::set_post_read_hook` lets a test play the
  concurrent writer between the delta read and the post-read verification (a
  single process cannot race itself). The collector only ever reads the source;
  `tests/p2_jsonl_incremental.rs` proves it by capturing a read-only file.

`agent-memory coverage --root <root>` projects the per-source coverage report:
`recordsCommitted` (records in the committed prefix — the scale-consistent
denominator), `discoveredLatest` (that plus what the last run saw),
`capturedTotal` / `skippedTotal` / `errorsTotal` / `bytesTotal` (lifetime event
counters, which can exceed `discoveredLatest`), `observedLen` (length the last
run saw) vs `watermarkLen` (length of the last commit), the incomplete tail, the
last run's `anomalies`, generation, and the capture history.

For SQLite sources the same row also carries a `sqlite` block: the observation
watermark (`observationSeq`), snapshot generation (`baselineGeneration`,
`baselinesTotal`), the delta chain (`deltaChainLength` / `deltaChainBytes` /
`deltasTotal`), row totals inserted/updated/deleted, `duplicatePayloadRows`,
`walBytes`, `lastUnavailable`, the schema fingerprint and known tables, plus the
observation interval and an explicit `blindWindow` statement. `ok` reflects
current health only (degraded/failed status, a last-run anomaly, or a pending
`lastUnavailable`), never lifetime counters. Provider aggregation,
framework-baseline reconciliation, source categories and derived/scrub
projections are the P5 layer on top (see “Coverage report…”). `coverage` exits
`0` only when `ok=true`; a current-view anomaly still prints the report and
exits `8`.

## DSH archive capture (`src/capture_dsh.rs`)

A DSH carrier is an append-only stream of checksummed Zstandard frames, so its
evidence unit is the **decompressed logical JSONL line**, never the compressed
file. The collector calls the single reader in `src/recall/providers/dsh.rs`
(the same code live search, index and readback use) and commits exact slices of
the logical stream into content-addressed objects; it never implements a second
frame decoder.

- **Checkpoint per session carrier** (`SourceState.dsh`): the generation file's
  relative path, the number of complete logical lines committed, and the
  SHA-256 of the last committed line. The watermark also holds the logical
  prefix end (`offset`), the digest of the whole committed prefix (`sha256`) and
  the manifest generation.
- **Classification**: `initial` (no checkpoint), `append` (prefix digest and
  last-line digest match, more lines), `skipped_unchanged`, and
  `forced_recapture` with an explicit reason — `generation_switch`,
  `logical_lines_shrunk`, `last_line_rewritten`, `prefix_rewritten`. A forced
  recapture writes a new manifest generation and a new object; earlier
  generations stay on disk and stay readable. The report and ledger record the
  old→new carrier link (`dsh.links`, `dsh_previous`).
- **Damaged carriers are disclosed, never guessed**: a torn trailing frame
  contributes only its complete lines (`partial_tail`); an interior frame whose
  boundary is unreadable is skipped with resynchronization on the next readable
  frame (the damaged frame's lines are not archived and the carrier is counted
  `corrupt`), while a frame that parses but fails to decode ends the readable
  stream at that point (`corrupt`; the prefix before it is archived). Hitting
  the reader's 64 MiB logical ceiling commits the decoded prefix and reports
  `degraded` (`logical_cap`) instead of claiming more.
- **Stable identity**: the source path is the session directory; the carrier
  file name is part of the checkpoint and of `ManifestSource.carrier`. A format
  migration (`session.v3` → `session.v4`) therefore keeps one source and
  supersedes the previous capture generation rather than duplicating it.
- **Cost**: unlike the byte-offset JSONL collector, one run decodes the whole
  logical stream (the archive cost is still proportional to the delta, and the
  checkpoint keeps evidence append-only). This is the price of not addressing a
  frame stream by logical line; it is stated here rather than hidden.

An archived DSH session is readable through the `archive` source
(`archive-record-v1` refs). `context: "turn"` is refused explicitly for an
archived DSH record: the archive holds decoded event lines, not the framework's
logical turn graph, so a turn would be a guess. Reading with
`context_before`/`context_after` works.

## Attachments and complete ContentRefs (`src/attachment.rs`, P4)

A `ContentRef` found in a session record is turned into a content-addressed
binary object and committed as a **ContentRef -> object mapping** in a manifest.
The session source is only read; the archived object is what survives source
cleanup.

- **Two materialization modes** (`target`):
  - `content` — archive the bytes the reference locates. A JSONL pointer
    resolves to a string value (long tool output, inline base64 text); an empty
    JSONL pointer archives the raw record bytes; a SQLite column archives its
    text (`sqlite_text`) or blob (`sqlite_blob`) value; an empty `file` pointer
    archives the JSON part file; a `data:` URI is base64-decoded
    (`inline_base64`).
  - `local_file` — resolve the located string as a local path and archive the
    file it names (persisted tool output, images, attachments).
- **Reference kinds**: `jsonl` (byte range + RFC 6901 pointer), `sqlite`
  (`table` + `id` + `column` + pointer, opened `SQLITE_OPEN_READ_ONLY`; table
  and column must match `[A-Za-z_][A-Za-z0-9_]*`, the id is a bound parameter),
  `file` (relative JSON part file + pointer, part file bounded by the limit
  because it is parsed in memory), `sidecar` (relative path under the authorized
  root, file only). An optional `recordSha256` verifies the JSONL range before
  anything is archived.
- **Path rules**: `source`, `roots` and absolute references must be absolute
  (no cwd fallback). `roots[0]` is the base for every relative reference; every
  candidate is lexically normalized, then canonicalized when it exists. `..`
  that leaves the base is `path_traversal`; an absolute path (or a symlink /
  junction target) outside every authorized root is `out_of_bounds`. Neither
  case opens the target.
- **No network**: `http(s)://`, `ftp(s)://`, `ws(s)://` and any other
  `scheme://` value is `external_reference` — recorded, never fetched. `file:`
  URLs are accepted as local paths (no percent-decoding, no UNC mapping);
  `data:` URIs are content (`target=content`) and are rejected as a path.
- **Explicit outcomes** (one manifest entry per attempt, even when nothing was
  archived): `archived`, `missing`, `path_traversal`, `out_of_bounds`,
  `unauthorized`, `over_limit`, `external_reference`, `unsupported_reference`,
  `read_failed`, `source_missing`, `record_mismatch`. A rejected entry has no
  object and keeps its reason.
- **Limits**: `DEFAULT_MAX_ATTACHMENT_BYTES` (32 MiB) is enforced *while
  streaming*; exceeding it aborts the staging write and commits no object.
  `maxBytes` overrides it per request (`0` = default).
- **Streaming**: objects are written and verified in `OBJECT_CHUNK_BYTES`
  (64 KiB) chunks, so memory use is independent of attachment size and the
  content address is verified again by re-reading the stored object before the
  manifest commit.
- **Dedupe**: identical bytes are one object referenced by multiple manifests
  (`deduplicated=true` on later entries). The count of references is not the
  count of evidence copies.
- **Readback**: `ReadHandle::read_attachment(captureId, seq)` verifies the
  entry's own access tags, then the strictest intersection of *all* references
  to the shared object, then the object hash. A non-archived entry is
  `NotFound` with its status; an empty or non-matching mapping is
  `AccessDenied`. Cross-domain dedupe therefore makes a shared object invisible
  to every domain instead of leaking it through a shared handle.
- **Single writer / read-only source**: each run holds the runtime-root lock
  (second instance `LockHeld`) and opens the source read-only (byte-for-byte
  comparison asserted in the tests, including no SQLite `-wal`/`-journal`).
- **Coverage**: a per-source `attachments` block carries lifetime `total` counts
  (derived from the committed manifests — the single authority), the last run's
  `lastRun` counts and `anomalies`, `bytesStored` (dedupe-aware),
  `objectsNew`/`objectsDeduped`, the applied limit, and `status`
  (`archived|partial|failed`). Lifetime counts and totals include
  `missing`/`path_traversal`/`out_of_bounds`/`unauthorized`/`over_limit`/
  `external_reference`/`unsupported_reference`/`read_failed`/`source_missing`/
  `record_mismatch`, so a missing attachment is never omitted. `ok` flips only
  for the **most recent** attachment run, and a missing attachment never
  changes the session source's capture status or removes other evidence. A
  source that only has attachment manifests still gets a coverage row
  (`status=attachment_only`) and reports current health as unknown
  (`ok=false` + `last-run health unknown`), so lost `sources.json` cannot hide
  the mapping or silently claim health.
- **Atomicity**: resolved bytes → streamed object → streamed re-verification →
  manifest commit (the mapping is the commit point) → last-run health state.
  A crash before the commit leaves at most an orphan object (reported, never
  auto-deleted); no state claims a mapping that does not exist.
- **Known limits**: no automatic discovery of references (the caller supplies
  the `ContentRef`; discovery is a parser/derived-layer concern), no external
  fetch, no byte-exact archiving of non-string JSON values (a pointer must
  resolve to a string), no URL-safe base64, no percent-decoded `file:` URLs, no
  chunked *readback* API (readback materializes the object bytes), and no
  erasure/tombstone support.

```rust
let report = agent_memory::attachment::capture_attachment(
    &archive,
    &agent_memory::attachment::AttachmentRequest {
        provider: "claude".into(),
        source: source_path.to_string_lossy().into(),
        content_ref: ContentRef::Sidecar { rel_path: "tool-results/toolu_01.txt".into() },
        target: "local_file".into(),
        roots: vec![tool_results_dir.to_string_lossy().into()],
        access: vec!["default".into()],
        max_bytes: None,
        record_sha256: None,
        media_type: None,
    },
)?;
let bytes = archive
    .reader("default")
    .read_attachment(&report.capture_id.unwrap(), 0)?;
```

`agent-memory attach --root <root> --request <json|@file>` commits one mapping
(`0` archived, `5` unauthorized, `7` rejected with its explicit status),
`agent-memory attachments --root <root>` lists every mapping with
`status`/`sha256`/`bytes`/`readable`, and
`agent-memory attachment-read --root <root> --domain <d> --capture-id <id>
--seq <n> [--out <file>]` reads the archived bytes (raw to stdout plus the JSON
report to stderr, or `--out`).

## Multi-source capture driver (`src/capture_all.rs`)

`agent-memory capture-all --config <recall.json> [--root <runtime-root>]
[--domain <access-domain>] [--source <id>] [--session-since <rfc3339>] [--plan]
[--skip-if-locked]` enumerates every enabled live source from the explicit
configuration and drives the existing single-source engine per file. There is
**no default-root discovery**: only the roots written in `recall.json` (or an
explicit `--root`) are used, exactly like every other command in this crate.

**Runtime root**: explicit `--root` wins; otherwise the root of the
`kind=archive` source in the configuration is used; with neither the command
exits `2` and asks for an archive source. Non-plan runs require an initialized
archive (`Archive::open`).

**Enumeration rules** (single definition, mirrored in the module docs):

| source kind | provider | files captured |
|---|---|---|
| `claude_code` | `claude` | every `*.jsonl` recursively under the root (main transcripts, `<session>/subagents/*.jsonl`, `tool-results/*.jsonl`); other extensions ignored |
| `codex` | `codex` | `rollout-*.jsonl` / `rollout-*.jsonl.zst` recursively under `<root>/sessions/` and, when present, `<root>/archived_sessions/`; when a rollout exists in both plain and `.zst` form only the plain form is captured (Codex is writing it); other filenames ignored |
| `opencode` | `opencode` | `<root>/opencode.db` (or the explicit `db` key) as the SQLite source, plus `*.json` under the fixed legacy layout `<storage>/session|message|part/` (or the explicit `storage` key) |
| `dsh` | `dsh` | every `<root>/<project-slug>/<session-dir>` with its highest readable generation carrier (`session.jsonl.zstd`, `session.vN.jsonl.zstd`, or the plain `.jsonl` form). A directory whose highest generation is unknown is skipped and listed under the per-source `dsh.unsupported` (never guessed). Evidence is the decompressed logical JSONL stream, captured incrementally by logical line (`capture_dsh`); the compressed carrier is never stored |

`kb`, `device` and `archive` sources have no capture files. Symlinks are never
followed; missing enumeration roots are reported per source as
`errors: [{path, code: "source_missing"}]` instead of failing the run.

A `dsh` source is the only one whose evidence is decoded: its session directory
is the stable source identity (`ManifestSource.path`) and the generation carrier
is recorded as `ManifestSource.carrier`, so a DSH format migration supersedes
the previous capture generation instead of appearing as a new source. Its
per-source report additionally carries a `dsh` block:
`{sessions_total, sessions_unsupported, unsupported[], partial_tail, corrupt,
truncated, malformed_lines, links[{rel_path, previous_rel_path, reason}]}`.
The single-source `capture` command keeps `--provider claude|codex|opencode`:
a DSH carrier is a frame stream that must be decoded through the reader, so it is
captured only through `capture-all --source <dsh id>`.

**Skip ledger** `<root>/state/capture-all.json` (version 1): per source, per
file — `size`, `mtime_ms`, `capture_id` and `captured_at_ms` of the last
successful capture (a failed file gets no entry and is retried next run; files
that disappeared are pruned). A DSH entry additionally records
`dsh_rel_path`, `dsh_lines`, `dsh_last_line_sha256` and, when this run restarted
(generation switch or a rewritten log), `dsh_previous` = `{rel_path,
previous_rel_path, reason}` — the old generation's manifests and objects are
never deleted. A file whose size *and* mtime are unchanged is
not handed to the capture engine at all — so an in-place rewrite that keeps
both the size and the mtime is skipped (a known limit; the
recovery is to delete the ledger, which forces a full rescan). The ledger is driver bookkeeping:
a missing ledger reports `ledger: "missing"` (first run), an unreadable or
wrong-version one reports `ledger: "corrupt"`, rescan everything and rebuild —
never an error. The SQLite source is **always** captured (its own watermark
decides the cost) and never ledger-skipped.

**Single writer**: the driver checks `locks/capture.lock` once up front
(mirroring `scrub`'s check-then-act): with `--skip-if-locked` a held lock
prints `skipped: "locked"` and exits `0`; without it the run exits `4`. Each
file is then captured through `capture::capture_source`, which owns the same
lock per file, so a competing writer that appears mid-run surfaces as
`errors: [{path, code: "lock_held"}]` for the colliding files only.

**Failure isolation**: one failing file (for example a corrupt `.zst` rollout
→ `code: "io"`) is reported per source and never blocks the other files or
sources. The overall report is `ok: true` only when no source has errors, and
the exit code is `7` otherwise (report still on stdout, same convention as
`coverage`/`replay`).

**Report** (stdout, metadata only — paths, counts, error codes; never session
bodies): top level `{ok, plan, root, skipped, ledger, session_since, sources[],
totals, duration_ms, cost}`; per source `{source_id, kind, provider, root,
files_total, files_captured, files_skipped_unchanged, files_skipped_since,
files_failed, records_added, bytes_added, bytes_total, unsupported_option[],
errors[{path, code}], duration_ms, cost}`. `files_captured` counts capture
invocations that succeeded (including archive-confirmed `skipped_unchanged`
responses).

**Measurement (`cost`, §A)**: every `cost` is
`{elapsed_ms, read_bytes, write_bytes, read_ops}` — this process's logical I/O
delta (`GetProcessIoCounters`, sampled at the boundaries only) and wall time.
On a non-Windows host, or when the counter call fails, the three I/O fields are
`null` and `cost_unavailable` names the reason; the command still succeeds.
Per-source `cost.phases` makes the work visible with stable snake_case names:

| source | phases |
|---|---|
| `claude_code` / `codex` (JSONL) | `enumerate`, `read`, `parse` (including the damaged-line pre-check), `hash`, `compress_write`, `parse_probe` (whole-file probe after a full capture), `records_read` (where the ledger load happened), `sources_read` |
| `dsh` | the same set (`read` includes frame decoding) |
| `opencode` (SQLite) | `watermark_read` (plus `watermark_read.tables.<table>` per whitelisted table), `key_compare`, `session_filter_read`, `excluded_table_count`, `verify` (only on a verification round), `evidence_write`, `evidence_read`, `observation_state`, `manifest_read`, `records_read`, `sources_read` |
| round (`capture-all`) | `ledger_flush` (the round's ledger write: one journal append, plus a canonical rewrite when a compaction is due, then `sources.json`) and `reconcile` (the one object-directory walk); `records_read` / `sources_read` still appear where the load happened; a compaction adds the `records_compact` phase |

A sub-phase is **contained in** its parent (`watermark_read.tables.part` is part
of `watermark_read`); do not sum the phase map.

`cost.counters` carries plain integer counters next to the phases. They are
normal integer additions, never one phase guard per row:

| counter | meaning |
|---|---|
| `evidence_read.baseline_chunks` / `evidence_read.baseline_bytes` | baseline chunks decompressed to fill `before` images, and their decompressed bytes |
| `evidence_read.delta_batches` / `evidence_read.delta_bytes` | delta batches decompressed for the same reason, and their decompressed bytes |
| `evidence_read.object_reads` / `evidence_read.distinct_objects` | evidence objects opened while filling `before` images, and the distinct objects among them; equal by construction (one read per object), so the pair is the mechanical "no object is read twice" assertion |
| `reconcile.calls` / `reconcile.objects_on_disk` / `reconcile.objects_referenced` / `reconcile.orphan_objects` | the round's single reconcile and what it saw |
| `verify_gate.executed` / `verify_gate.deferred` / `verify_gate.forced` | automatic 7-day verification rounds that ran, were deferred by the §E gate, or were forced by the 48-hour ceiling |
| `manifest_snapshot.copies` | the append-only snapshot had to be copied because a caller still held the previous one (expected `0`) |
| `manifest_snapshot.lists` / `.builds` / `.extensions` | manifest directory listings (one per `manifests()` refresh), full builds (a fresh parse of the whole set) and append-only extensions; a capture round builds once and extends once per commit |
| `manifest_index.object_refs` / `.record_refs` / `.record_builds` | references inserted into the object index (one per committed object reference, at build/extension) and into the lazy record index, and record index builds (one per snapshot that checks a record) |
| `watermark_rows.<table>` | rows materialized while observing one table |
| `manifest_read.calls` / `manifest_read.parsed` | manifest projections that asked for the snapshot, and manifest bodies actually parsed (a steady-state round parses `0`) |
| `sources_read.calls` / `sources_write.calls` | `state/sources.json` loads and writes of this archive instance |
| `records_read.calls` / `.bytes`, `records_write.calls` / `.bytes` / `.entries` | record ledger loads (canonical + journal bytes) and journal appends (bytes and entries appended by this instance) |
| `records_read.retries` / `.unstable` | merged-ledger reads restarted because a file stamp moved under them (a concurrent compaction or append), and reads that never saw a stable pair within the retry bound (they return their merge under the older stamp) |
| `records_tail.bytes` / `.lines` / `.incomplete_lines` / `.duplicate_lines` / `.repaired_bytes` / `.stale_reloads` / `.lock_timeout` / `.promoted` | journal bytes and complete lines read, unterminated last lines ignored (append crash window), duplicate lines skipped (compaction crash window / re-capture), unterminated bytes truncated away before an append, appends that had to reload the ledger because another writer moved a stamp, flushes that could not take `locks/records-tail.lock` within their budget, and the flushes that then promoted their entries into the canonical instead of writing the journal |
| `records_compact.calls` / `.bytes` / `.records` / `.tail_bytes` / `.input` / `.input_tail_bytes` / `.auto` / `.skipped_locked` / `.errors` / `.tail_kept` / `.tail_kept_locked` / `.tail_kept_denied` / `.replace_lock_retry` / `.replaces` | canonical rewrites (explicit or automatic), their bytes and record count; the merged read that fed them; automatic runs, runs skipped because another compaction holds the lock, failures, journals kept because they changed between the read and the removal, journals kept because the journal lock could not be taken, the subset of those where the lock file was being deleted at that instant (Windows access-denied), whole-ledger replacements (`save_records`), and replacements that needed the one extra lock round |
| `records_first_writer.resolved` | staged entries whose mapping was replaced by the **earliest** committed manifest reference (a re-capture after a crashed round; normally `0`) |
| `observation_state.reads` / `.read_bytes` / `.decompressed_bytes` / `.writes` / `.write_bytes` | the SQLite observation state file |
| `parse_probe.full_reads` / `parse_probe.bytes` | whole-file parses done for the JSONL parse probe |
| `records_read.calls` / `.bytes`, `records_write.calls` / `.bytes` | record-ledger touches (one read and one write per `capture-all` round; the round report also carries them as totals) |
| `index.full_rescan.<reason>` | index-side whole-file re-reads by reason: `new_file`, `same_size_mtime_changed` (an entry written before the content probes existed), `probe_mismatch` (the head / anchor probes differ), `size_regression`, `mtime_regression`, `file_identity_changed` (a different file at the same path — a rotation/replacement, or a DSH generation switch), `dsh_line_regression` (a DSH carrier grew but lost logical lines: the recorded line cursor is not a valid offset any more), `dsh_title_changed` (the carrier names a different session title, so the session is re-projected), `narrow_relabel` (the repair found a session whose narrow title an older writer left behind, so the DSH carrier is re-projected even though no byte moved) |
| `index.session_reprojections` / `index.session_reprojection_rows` | sessions re-projected because their label changed, and the source rows that read |
| `index.narrow_backfill_rows` / `index.narrow_backfill_pages_read` | rows staged by the one-time widening of an older index, and the pages the pager served while doing it (cache hits + misses, i.e. page references — the platform-independent read volume; see `index_migration`) |
| `index.narrow_repair_rows` / `index.narrow_repair_pages_read` | rows restaged by the repair after a downgraded writer (every narrow row: the damage is not confined to the defaults) and the page references it took; the same measure as the migration, asserted `≤ 8 ×` the file |
| `index.narrow_relabel_sessions` | sessions whose narrow title disagreed with `units` when the repair ran (an older writer renamed them in place); the builder re-projects them in the same round |
| `index.mtime_only_refresh` | carriers whose length and whose bytes inside the probe windows are unchanged while the timestamp moved: the watermark records the new mtime and no carrier byte is read |
| `index.tail_completion` | JSONL rounds that read back an uncommitted trailing fragment (a final line was still being written last round and is complete now) |
| `index.probe_reads` / `index.probe_bytes` | probe-window reads (one count = the head + anchor pair) and the bytes they read (≤ 2 × `PROBE_WINDOW`) |
| `index.scan_bytes` | carrier bytes a JSONL round consumed: the whole file on a rescan, only the new tail on a resume, **0** when nothing changed |
| `manifest_parse_count` | manifest bodies parsed by this source build |
| `vectors.units_read` | conversation units whose **body** the vector stage read (only the sessions it recomputes) |
| `vectors.sessions_recomputed` / `vectors.sessions_reused` | sessions whose embedding inputs were rebuilt / taken from the cache without reading a body |
| `vectors.rows_reused` / `vectors.embedded` | units whose vector came from the cache / was embedded in this round |
| `vectors.cache_bytes_read` | the previous `vectors.bin` size |

A `degraded` vector round (the model was unavailable) reports the work it
**attempted**: `vectors.units_read` / `sessions_recomputed` count what was read and
recomputed, while `vectors.embedded` stays `0` because no cache file is written —
so `rows_reused + embedded` is *not* the unit count in that round. The report says
`status = "degraded"` with the reason; the previous cache is left untouched.

The index side has its own two stage names for the work that used to be invisible:
`finalize` (the counters, the newest-unit time and the `meta` write at the end of
every build) `index_migration` (the one-time widening of an older index file — it is the only
stage allowed to scan the FTS5 table, it runs once per file, and it reads the file
about once: `index.narrow_backfill_pages_read` stays within a small multiple of
the file size) and `index_repair`
(the complete narrow-column restage after a writer that did not know the
columns, plus the re-projection of the sessions it renamed in place; it reads
the file about once, `index.narrow_repair_pages_read`).

Per source the capture report also carries a `changes` block — one file per
change class (`initial`, `append`, `same_length_rewrite`, `prefix_rewritten`,
`length_regression`, `legacy_watermark_without_probes`, `skipped_unchanged`,
`skipped_since`, `degraded`, `baseline`, `delta`, …) plus
`forced_recapture_files` / `forced_recapture_bytes`: how many files a
discontinuity forced to be re-read in full, and how many bytes that read.

The measurement is additive: it never changes an object, manifest, delta line
or ledger entry.

**`--background`**: with the flag the process enters Windows background mode
(`PROCESS_MODE_BACKGROUND_BEGIN`: lower CPU, I/O and memory priority) before any
work and leaves it again on every exit path, including errors (a `Drop` guard
pairs `PROCESS_MODE_BACKGROUND_END`). Entering can fail (for example under a job
object that forbids it): that is reported, never fatal. The report then carries
`background: {requested: true, applied: bool, error?}`; **without the flag no
`background` key appears at all and behaviour is identical to earlier builds**.
The mode lowers priority only — it never delays a run.

**`--plan`** enumerates and stats only: per-source `files_total` and
`bytes_total`, no archive open, no ledger write — the runtime root is left
byte-identical.

**`--session-since <rfc3339>`** skips file sources whose mtime is older than
the instant (counted per source as `files_skipped_since`; their ledger entries
are kept). The SQLite source receives it as the engine's session-time
filter (`CaptureOptions::session_since_ms`: sessions updated at/after the
instant plus their child rows; changing the filter re-baselines, see
"SQLite evidence capture").

Exit codes: `0` ok · `2` usage (no archive source, bad `--source`, bad
`--session-since`) · `3` io/state (runtime root not initialized, ledger
unwritable) · `4` lock held without `--skip-if-locked` · `7` any source error.

## Object storage encoding and `compact` (stage-2 S2.5)

An object's content address never changes: it is always the SHA-256 of the
*decoded* (original) bytes; only the on-disk encoding varies. The encoding is
explicitly decidable from the file name — `<sha256>` is stored verbatim
(`plain`), `<sha256>.zst` is one zstd frame at level 3 (`zstd`) — never from
content sniffing (a plain object may legitimately start with the zstd magic, a
whole-file capture of a `.zst` source).

- **Writers choose by source nature**: JSONL segments, decoded rollouts and
  whole-file captures of uncompressed sources take `Compressible`; already
  compressed content (`.jsonl.zst` whole files, SQLite baseline chunks and
  delta batches — their object bytes are a zstd payload) is stored verbatim and
  never wrapped a second time. Streaming attachments compress when worth it.
- **Worth test**: a compressed encoding is kept only when it is strictly
  smaller than 95% of the raw size (`ZSTD_WORTH_PERCENT`), so incompressible
  content stays plain automatically. Constants: `ZSTD_COMPRESSION_LEVEL = 3`,
  `ZSTD_OBJECT_SUFFIX = ".zst"` (`src/archive/mod.rs`).
- **Write order** (compressed path): compress → staging file → read back +
  decode + SHA-256 verify → atomic rename into place → the existing manifest
  commit order. Every read (records, attachments, replay, derived, recall,
  scrub, capture verification) goes through `Archive::read_object_bytes` /
  `verify_object_stream`, which decode by the explicit encoding and verify the
  content address.
- **Storage statistics**: `status`/`reconcile` report `storage` (per encoding:
  object count, original bytes, stored bytes) plus `dual_encoding` (shas
  present in both encodings — see below); `coverage` reports the same
  `storage` block.

`agent-memory compact-records --root <runtime-root> [--dry-run]` is the record
ledger's canonical rewrite (implementation-006, see "Record ledger: canonical +
journal" below): it reports the merged and the canonical-only record counts, the
journal size and whether it ran, and exits `4` when another compaction holds
`locks/records-compact.lock`.

`agent-memory compact --root <runtime-root> [--dry-run]` migrates plain
objects to the zstd encoding **in place** — content addresses, manifests and
the record index are untouched. Per object: compress → staging file →
decode-readback verify → atomic rename to `<sha256>.zst` → remove the plain
file. It takes the same single-writer lock as capture, is idempotent, and
reports processed/saved/skip-reason counts.

- **Crash window**: a crash between the rename and the removal leaves both
  encodings of one sha. Reads prefer the `.zst` file (verified before its
  rename); the next `compact` verifies it again, removes the plain leftover
  (`converged` count) and converges the store to one encoding per sha.
- **`--dry-run`** estimates without writing anything (in-memory compression,
  candidates above 2 GiB are reported as `tooLarge`); the projection equals a
  real run of the same store.
- Legacy stores (objects captured before this change) are migrated by exactly
  this command — run it once after upgrading, before a production backfill.
- **Upgrade order and no downgrade**: install the binary that understands
  `.zst` objects **before** running `compact`. An older binary cannot decode
  `<sha>.zst`: it reports those objects as `missing_objects` plus `.zst`
  `orphan_objects` and `read` fails with `not found`. There is no downgrade
  path — before going back to an older binary, decode the `.zst` objects back
  to plain files (the S2.5 case in `62-verify-agent-memory-offline.ps1` shows
  the reverse operation).
- **Damaged objects**: reads are fail-closed. If a `.zst` file fails to decode
  while a plain copy of the same sha still exists (crash window), the read
  fails and both files are kept for manual recovery; `compact` reports it as
  `corrupted` and deletes nothing. An undecodable *unreferenced* `.zst` file is
  counted as `storage.unreadableObjects` and stays an orphan in `reconcile`; it
  never fails `status`, `reconcile`, `coverage` or capture.

`agent-memory audit-scan --root <runtime-root> --patterns <json|@file>` scans
every object's **decoded** bytes against caller-supplied regex rules (streamed
in 64 KiB chunks with a 64 KiB carry-over window, memory bounded) and prints
**counts only**: `objects`, `decodedBytes`, `filesWithHits`, `hitsByRule`,
`errors` — never matched content. It matches content only and does not
verify content addresses (integrity is `scrub`'s job). The suite audit (90)
uses it to cover compressed objects; the rules stay single-sourced in
`assets/scripts/agent-memory-common.ps1`.

## Coverage report, derived replay and scrub (P5)

### Coverage report (`src/coverage.rs`, `src/report.rs`)

`Archive::coverage()` / `coverage_with(&ReportConfig)` produce one
machine-readable projection over committed manifests + `state/` + `derived/` +
`state/scrub.json`. It never writes evidence.

- **Per-source categories** (`categories[]`, `category` for the primary one;
  a source can carry several): `covered`, `disabled` (declared but not enabled),
  `unsupported` (declared format generation missing or explicitly unsupported in
  the P0 matrix), `read_failed`, `parse_failed`, `attachment_missing`,
  `derived_lag` (current parser/model checkpoint behind the committed extent),
  `not_captured` (declared, enabled, no evidence yet) and `corruption`.
  `covered` is a separate dimension from attachment completeness / derived
  freshness.
- **Per-source counts**: `discoveredLatest`, `capturedTotal`, `skippedTotal`
  keep the P2 quantity semantics (see `src/coverage.rs` docs); provider totals
  aggregate them.
- **Observation window** (`observation`): watermark timestamp, previous
  observation, `intervalMs` (the blind window between observations), offset /
  line / records or SQLite observation sequence, plus an explicit
  `blindWindow` sentence. A file source's window is a capture watermark, not
  continuous coverage; a SQLite window is an observation watermark.
- **Provider aggregation** (`providers[]`): declared/archived counts, category
  counts and discovered/captured/skipped sums. Providers with evidence but no
  declaration are enabled by evidence, never silently disabled.
- **Framework baselines** (`reconciliation.baselines[]`), optional per declared
  source:
  - `codex_session_index`: distinct ids in `session_index.jsonl` vs session ids
    inferred from covered `rollout-*` file names;
  - `opencode_session_table`: ids in the live DB (`session_v2` or `session`,
    opened read-only) vs ids in the latest archived observation;
  - `directory_enumeration`: matching files under a root vs covered source
    paths.
  `status` is `ok` / `mismatch` / `unavailable` / `disabled`. `mismatch` lists
  `missingFromArchive` / `extraInArchive`; `unavailable` keeps the read error.
  Both make `ok=false` (CLI exit `8`) — a disagreement is never a silent success.
- **Derived status** (`derived`): current parser/model/generation, `sourcesOk`,
  `sourcesLagging`, `sourcesFailed`; a corrupt derived index is reported as an
  anomaly while raw capture coverage is still produced. A generation in
  `rebuilding` state sets `ok=false` (CLI exit `8`) because derived reads are
  failing closed until the replay completes.
- **Scrub status** (`scrub`): last-run counts and damage anomalies. A corrupt
  ledger is reported, never treated as "no damage".

Config is explicit: `--config <file>` or `<root>/config.local.json`, otherwise
an empty declaration set. Schema:

```json
{
  "version": 1,
  "sources": [
    {
      "id": "codex-main",
      "provider": "codex",
      "root": "<synthetic-or-real root>",
      "enabled": true,
      "formatGeneration": "rollout-jsonl",
      "access": ["default"],
      "baseline": {
        "kind": "codex_session_index",
        "path": "<...>/session_index.jsonl"
      }
    }
  ]
}
```

### Derived replay (`src/replay.rs`)

Replay reads raw objects + committed manifests and writes **only**
`derived/`; manifest bytes are untouched (reported as
`manifestDigestBefore/After`).

- **Checkpoint identity** is `(parserVersion, modelVersion,
  archiveSchemaVersion)`. Each identity owns one generation under
  `derived/generations/g<N>/`; a new parser version starts a new generation and
  never mutates an older one.
- **Per-source checkpoint** stores capture generation / observation sequence,
  record count, last-record SHA-256, input object digest, artifact path + digest
  and the frozen access labels. A source is **reused without re-reading or
  re-parsing** only when all of these still match the archive; otherwise it is
  replayed from raw objects (and an inconsistent checkpoint is reported).
  Because provider parsers are whole-source parsers, a *changed* source is
  re-parsed in full; the checkpoint unit is the source, not a record.
- **Interrupted rebuild**: the generation is marked `rebuilding` before work and
  `complete`/`partial` after. A crash leaves `rebuilding`; derived reads deny
  until a replay finishes, and the next replay refuses to trust those entries.
- **SQLite replay** rebuilds a readable database from the latest baseline's
  `CREATE TABLE` statements (stored in the manifest) plus the replayed row
  state — inserts run parent-first with `PRAGMA foreign_keys = OFF` and a
  `foreign_key_check` report — then parses each session with the current
  OpenCode provider. Sessions whose ids are outside the ported loader's `ses_`
  contract are reported as anomalies, never guessed.
- **Derived readback** (`derived:<generation>:<sourceKey>`) verifies the artifact
  digest, requires the generation not to be `rebuilding`, and requires the
  requesting domain in the artifact's frozen access intersection; empty labels
  deny (fail-closed).

### Periodic scrub (`src/scrub.rs`)

`scrub()` re-reads every referenced object, recomputes SHA-256 and compares it
with the content address. It runs under the **capture single-writer lock** (the
consistent view); when a writer holds the lock the default is to refuse (exit
`4`), and `--skip-if-locked` is an explicit `skipped_writer_active` report, not
a clean verdict. Corrupt and missing objects are written to
`state/scrub.json` with their references and sources, and projected into the
coverage report as anomalies (`ok=false`) and source `corruption` categories.
Orphan objects stay hanging (as P1 defined); staging files are listed as
in-flight residue, never as corruption. A scrub verifies integrity, not
authenticity, and never deletes or repairs evidence.
