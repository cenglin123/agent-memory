# 学习库与工作区任务（Learning）

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## Candidate learning store (stage 3 S1, `src/learning/`)

A separate, explicitly rooted SQLite store for **candidate drafts**. S1 only
persists and reads drafts: it does not adjudicate sources, write a target or
promote anything. The single status it understands is `candidate`.

### Isolation and layout

- Every entry point takes an **absolute learning root** (`learning init` /
  `ingest` / `show` / `list` / `dedup` / `reuse` / `validate` / `gate-target` /
  `export`, and `LearningStore::init/open` in the library). There is no default root, no environment variable, no `~` expansion
  and no home-directory inference: empty, relative and `~`-prefixed paths fail
  with `LEARNING_ROOT_INVALID` (exit 2), and an absent `--root` is a usage error
  (exit 2) even when `HOME` / `USERPROFILE` / `AGENT_MEMORY_LEARNING_ROOT` point
  at a writable directory.
- The root holds exactly one database file, `learning.db` (plus SQLite's
  `-wal`/`-shm` sidecars while it is open). Two declared snapshot families are
  allowed: the automatic pre-v5 `learning.db.bak-v4-<UTC timestamp>` written
  before the v4 -> v5 migration, and the explicit `learning.db.bak` +
  `learning.db.bak.meta.json` pair written by `learning migrate --to 3`. No
  `archive/`, `state/`, `derived/`, FTS or vector index, recall configuration
  or long-term memory file is created. Recall never reads the learning root and
  `learning list` never feeds recall.
- `init` creates `learning.db` only in a missing or empty directory; a non-empty
  directory without `learning.db` is refused (exit 3), and an existing valid
  database is returned unchanged, so `init` is idempotent and never wipes data.
- `open` requires `learning.db` with `PRAGMA user_version` 1, 2, 3, 4 or 5 and
  the matching tables (v5 is the current schema: eleven tables, see
  "Rejection and deferral qualification (stage 7)"). A v1 database runs the v1
  probes and migrates through v2, v3, v4 and v5; a v2/v3/v4 database enters at
  its own probe and continues forward. Each step is one `BEGIN IMMEDIATE`
  transaction that only creates missing tables/indexes and bumps the version
  (the v3 -> v4 step also rebuilds the two event tables and backfills
  `event_seq`; the v4 -> v5 step first writes a consistent
  `learning.db.bak-v4-<UTC>` snapshot). The version is re-read under the write
  lock, so the migrations are re-entrant and `init`/`open` are idempotent. The
  probes run *before* each migration, so a foreign or partial v1-v4 database is
  rejected **without** being written to. A missing file
  (`LEARNING_DB_MISSING`), another `user_version`
  (`SCHEMA_VERSION_UNSUPPORTED`), a foreign/partial schema or a corrupt file
  (`LEARNING_SCHEMA_INVALID`) all fail closed with exit 6. An older binary
  refuses a newer database; downgrade is never automatic — the only explicit
  path is the v4 -> v3 `learning migrate --to 3`, and **v5 has no downgrade
  path** (restore the pre-v5 backup).
- Connections use rusqlite's bundled SQLite with `foreign_keys=ON`,
  `journal_mode=WAL`, `synchronous=FULL` and a 15 s busy timeout.

### v1 input contract

Input is one JSON object. Every field below is required, unknown fields are
rejected at every nesting level (including `dedup`, `promotion` and each
evidence item), and the whole record is validated before anything is written:

```text
schema_version, candidate_id, revision, status
claim, target_kind, proposed_target
applicability[], counterexamples[], unknowns[]
evidence[], contradicting_evidence[]
dedup { query, matches[], disposition, checked_at }
reuse[], validation[]
promotion { approval, apply, verification }
ingestions[]
source_checkpoint, extractor, created_at, updated_at
```

- `schema_version` must be the integer `1`; `revision` a positive integer;
  `status` must be `candidate` (S1 rejects `submitted`, `promoted`, `abandoned`
  and everything else — there is no promotion bypass).
- `claim`, `proposed_target`, `source_checkpoint`, `extractor` are trimmed and
  must be non-empty; `target_kind` is one of the six knowledge kinds
  `feedback | user_profile | workflow | skill | note | rule` (the stage-4
  `task` kind is created only by `learning task create`, see "Workspace tasks
  (stage 4)").
- `applicability`, `counterexamples`, `unknowns` are string arrays (may be
  empty); `reuse` and `validation` must be empty arrays; `ingestions` must be an
  empty array on input (it is storage-generated and is never read back from a
  caller).
- `created_at` / `updated_at` are RFC 3339 with `created_at <= updated_at`.
- `dedup` must be exactly
  `{"query":"","matches":[],"disposition":"pending","checked_at":null}`;
  `promotion` must hold exactly `approval`/`apply`/`verification`, all `null`.
- `evidence` needs at least one item for a knowledge target; `contradicting_evidence`
  may be empty. A `task` candidate is the exception: both arrays must be empty
  (its evidence stays in the Archive and is linked by `task_id`, see "Workspace
  tasks (stage 4)").
  Each item holds exactly `ref, span_sha256, archive_generation, observed_at,
  actor, session_kind, origin_class, evidence_kind, recall_taint`. `ref`,
  `archive_generation` and `actor` must be non-empty, `span_sha256` must be 64
  lowercase hex characters, `observed_at` RFC 3339, `recall_taint` boolean, and
  the three enums are fixed (`session_kind`: `interactive | cron | heartbeat |
  subagent | other | unknown`; `origin_class`: `owner | agent_derived |
  external | runtime | unknown`; `evidence_kind`: `user_statement | correction |
  approval | execution_result | test_result | external_material |
  recalled_material | unknown`). Validation is structural only: an `owner`
  label is **not** treated as a verified fact (source gating is S2).

### Stable identity and payload hash

- Identity normalization trims, folds ASCII case and collapses consecutive
  Unicode whitespace into one space.
- `candidate_id = cand_` + the first 32 lowercase hex of
  `SHA256(compact_json([normalized_claim, target_kind, normalized_proposed_target]))`.
- `ingest_key = ing_` + the first 32 lowercase hex of
  `SHA256(compact_json([trimmed_extractor, trimmed_source_checkpoint]))`.
- `payload_sha256` is the SHA-256 of the compact JSON of the normalized record
  (computed `candidate_id`, `revision`, every input field, **no** `ingestions`).
  Serializing a struct in declaration order removes object-key order and
  insignificant whitespace differences, so two spellings of the same record hash
  the same.
- One `candidate_id` can be produced by different batches: they are reconciled
  by revision/evidence rules, never by minting a sibling candidate with another
  `ingest_key`. Paraphrase-level semantic dedupe is S3, not S1.

### Tables and transaction

`candidates` (current record), `candidate_revisions` (one full snapshot per
revision, `UNIQUE(candidate_id, revision)`), `ingestions`
(`UNIQUE(ingest_key)`, the submitted payload hash, and each batch's actual
`extractor` / `source_checkpoint`), `status_history`
(initial `candidate` plus each new revision, with the storage timestamp) and
`dedup_history` (append-only dedup results, v2). Every
ingest is a single `BEGIN IMMEDIATE` transaction: key/revision lookup, conflict
decision, revision/evidence/ingestion/status writes and the commit are atomic.
Any error rolls the whole ingest back, and a reopen only ever sees committed
state. A same-revision evidence append updates the current row and the audit
tables only; it never rewrites the older revision snapshot.

### Ingest semantics

1. The input is validated strictly and `candidate_id`, `ingest_key` and
   `payload_sha256` are computed.
2. If `ingest_key` already exists: the same payload hash is a replay (no write,
   `replayed=true`, `evidence_added=0`, the recorded
   candidate/revision/key/status are returned) and a different hash is
   `INGEST_KEY_CONFLICT` (exit 2, no write). Concurrent collisions on the unique
   constraint resolve to the same two outcomes.
3. A new candidate inserts the current row, the revision-1 snapshot, the
   ingestion and the initial status-history row.
4. An existing candidate at the same revision accepts only a deduplicated
   evidence / contradicting-evidence append plus a new `updated_at`; every other
   candidate field must match the stored value, otherwise
   `CANDIDATE_REVISION_CONFLICT` (exit 2, nothing written). Evidence is deduped
   per list by the SHA-256 of its canonical JSON (body and counterevidence are
   independent sets, and duplicates inside one submission collapse too).
   `source_checkpoint` and `extractor` are the ingest-key inputs, so they are
   provenance rather than candidate content: a different batch reaches a
   same-revision append only through a different pair, the stored record keeps
   its own provenance, and each batch's pair stays in `ingestions`.
   Since S3 the comparison set also excludes `dedup` (see "Dedup dispositions,
   supersession and gated ingest"): a recorded dedup result never blocks a
   later evidence append, and the append keeps the stored dedup state instead of
   resetting it to `pending`. The *input* still has to carry
   `dedup = pending`, exactly as in S1.
5. An existing candidate at `current + 1` stores a complete new revision
   snapshot and updates the current row; older revisions, ingestions and status
   history stay. A lower or skipped revision is `CANDIDATE_REVISION_CONFLICT`,
   and since S3 a `current + 1` submission whose `updated_at` is earlier than
   the stored revision's `updated_at` is refused with the same code and the
   message `out-of-order revision` (equal or later is accepted).
6. The outcome carries `ok / candidate_id / revision / status / ingest_key /
   payload_sha256 / replayed / evidence_added`.

### CLI

```
agent-memory learning init  --root <absolute-learning-root>
agent-memory learning ingest --root <absolute-learning-root> --candidate <json|@file>
                             [--archive <absolute-archive-root> --domain <access-domain>]
agent-memory learning show  --root <absolute-learning-root> --candidate-id <id>
agent-memory learning list  --root <absolute-learning-root> [--status candidate] \
                             [--include-tasks]
agent-memory learning dedup --root <absolute-learning-root> --candidate-id <id> \
    --report <json|@file> --disposition <duplicate|related|contradicts|new> \
    --reason <text>
agent-memory learning reuse --root <absolute-learning-root> --candidate-id <id> \
    --task <task-identifier> --outcome <pass|fail> --actor <host:session> \
    [--notes <text>] [--client-seq <n>] [--idempotent]
agent-memory learning validate --root <absolute-learning-root> --candidate-id <id> \
    --reviewer <identity> --verdict <pass|fail> --report-ref <ref> [--notes <text>]
agent-memory learning gate-target --root <absolute-learning-root> \
    --candidate-id <id> [--archive <absolute-archive-root> --domain <d>]
agent-memory learning export --root <absolute-learning-root> --candidate-id <id> \
    [--out <file>] [--archive <absolute-archive-root> --domain <d>]
```

Success prints one JSON object on stdout. Failures print
`{"ok":false,"error":{"code":"...","message":"..."}}` on stderr and use the
existing exit-code table: usage/schema/conflict `2`, I/O/state `3`, lock `4`,
not found/integrity `6`. `show` returns the current candidate plus the
storage-generated `ingestions`, `revisions` and `status_history`; `list` returns
summaries only (`--status` accepts `candidate` in S1; task candidates are hidden
unless `--include-tasks`, see "Workspace tasks (stage 4)"). `init` reports both
`schema_version` (the candidate payload schema, 1) and `db_schema_version` (the
storage schema, 5). `ingest --archive/--domain` is the S3 gate precondition and
`dedup` is the S3 disposition record (both below). `reuse`, `validate`,
`gate-target` and `export` are the S5 layer (next sections); `workspace`,
`task …` and `migrate --to 3` are the stage-4 layer.

### Boundaries

The learning store is **not** long-term memory, not a recall source, not an
Archive and not a promotion path. It never promotes, never writes into any other
root and never reads a candidate list maintained by another tool. Source gating
exists only as the optional `ingest` precondition and as the separate read-only
`learning gate`; dedup results are recorded workflow state, not a semantic
dedupe engine; reuse/validation are recorded events (S5) that feed the
per-target report, but status transitions still do not exist and nothing is
ever promoted.
`tests/learning_store.rs` covers the positive round trip (library
and CLI, including `@file`), the full rejection matrix, replay and key
conflicts, concurrent same/different-key writers, same-revision evidence
appends, revision history, mid-transaction rollback and reopen, fail-closed
database checks, and the isolation of the learning root — all on synthetic
temporary roots (with the schema-version assertions updated for S3's v2).

## Source and evidence gate (stage 3 S2, `src/learning/gate.rs`, `src/learning/provenance.rs`)

A **read-only** layer over S1. `learning gate` re-reads every evidence item of
one candidate from the committed archive and reports, per item, whether the
reference resolves and whether the declaration matches what that record
structurally is. It writes nothing: no `learning.db` row, no archive byte, no
capture lock, and no status/dedupe/reuse/promotion change.

### Reference contract (gate v1)

- The only accepted reference is `archive-record:<64 lowercase hex>` — the
  `ManifestRecord.sha256` of a record committed in a manifest. Every other
  shape, including S1's illustrative `claude:session-…:line-1` style, is
  `E_REF_FORMAT`.
- A span is the complete decoded record: `span_sha256` must equal the SHA-256
  of the committed record bytes. Finer-grained sub-record spans are not
  supported in v1 and are not pretended to be.
- `archive_generation` must equal the decimal `generation` of the
  `ManifestObject` that holds the record (the committed capture generation).

### Checks (per item; the first failure is the recorded code)

| # | code | condition |
|---|---|---|
| 1 | `E_REF_FORMAT` | the reference is not `archive-record:<64 lowercase hex>` |
| 2 | `E_REF_UNRESOLVED` | the record cannot be read back through the existing archive read path (`records.json` index + object-hash verification, `ReadHandle::read_record`) — forged references, uncommitted live-source tails, denied access mappings |
| 3 | `E_REF_UNRESOLVED` | the sha does not appear in a committed manifest's `records` whose holding `ManifestObject` is the record's object (the oldest such manifest decides provider/generation) |
| 4 | `E_SPAN_MISMATCH` | `span_sha256` differs from the committed record bytes |
| 5 | `E_GENERATION_MISMATCH` | `archive_generation` differs from the holding object's committed generation |
| 6 | `E_PROVENANCE_MISMATCH` | the declaration contradicts the structured record facts (next section) |
| 7 | `E_TAINT_POLICY` | `recall_taint == true` with `evidence_kind != "recalled_material"`, or tainted material declaring `origin_class == "owner"` |

One failed item never stops the remaining items: the report covers every item
of `evidence` and `contradicting_evidence`.

### Structured provenance (Claude only)

The facts come from the committed manifest's `provider` plus the record bytes.
Absent `isMeta` / `isSidechain` read as `false` (that is how Claude Code writes
them); a non-JSON body, a missing/non-string `type`, a non-boolean flag, or a
`type == "user"` record without a usable `message.content` is a shape failure
(`parse_ok=false`, facts `unknown`). The first matching row decides, and the
`isSidechain` / `isMeta` rows take precedence over the `type` rows:

| fact | constraint |
|---|---|
| parse failure / non-Claude provider | `session_kind`, `origin_class`, `evidence_kind` must all be `unknown` |
| `isSidechain == true` | `session_kind` must be `subagent`; `origin_class` must not be `owner` |
| `isMeta == true` | `origin_class` must be `runtime`; `evidence_kind` must not be `user_statement`/`correction`/`approval` |
| `type == "user"` + `tool_result` | `origin_class` must not be `owner`; `evidence_kind` limited to `execution_result`/`test_result`/`external_material`/`unknown` |
| `type == "user"` plain text | `session_kind` must be `interactive` (`owner` is permitted here, not required) |
| `type == "assistant"` | `origin_class` must be `agent_derived`; no owner testimony kinds |
| other `type` | `origin_class` limited to `runtime`/`unknown`; no owner testimony kinds |

Only `provider == "claude"` is adjudicated structurally. Every other provider
(OpenCode, Codex, a synthetic SQLite record) is fail-closed: only an
all-`unknown` declaration passes, and the facts record `parse_ok=false` with no
`type`.

### Report and CLI

```
agent-memory learning gate --root <absolute-learning-root> \
    --archive <absolute-archive-root> --domain <access-domain> \
    (--candidate-id <id> | --candidate <json|@file>)
```

`--candidate-id` reads the current candidate from the learning store;
`--candidate` validates an un-stored draft with the same S1 v1 schema (and never
writes it). Both paths share the identical gate. One JSON object is printed:

```json
{
  "ok": true,
  "candidate_id": "cand_…",
  "owner_backed": true,
  "counts": {"passed": 1, "failed": 0},
  "items": [
    {
      "list": "evidence",
      "index": 0,
      "ref": "archive-record:<64hex>",
      "verdict": "passed",
      "error_code": null,
      "facts": {"provider": "claude", "type": "user", "isMeta": false,
                "isSidechain": false, "tool_result": false, "parse_ok": true}
    }
  ]
}
```

- `ok` is the gate verdict (every item passed), not a process status. A report
  is always produced for a well-formed request and the command exits `0`; the
  learning error table applies only to arguments/unreadable state: usage `2`,
  io/state `3`, not found/integrity `6`.
- `owner_backed` is `true` when at least one **passed** item declares
  `origin_class == "owner"`, `session_kind == "interactive"` and
  `evidence_kind ∈ {user_statement, correction, approval}`. It is a report flag
  only; it never changes the candidate's status.
- `--archive` and `--domain` are mandatory and explicit. The archive root goes
  through the same rules as the learning root: empty, relative and `~`-prefixed
  paths fail with `GATE_ROOT_INVALID` (exit 2). An unreadable committed archive
  (corrupt manifest or record index) fails with `GATE_ARCHIVE_UNREADABLE`
  (exit 6) instead of reporting a verdict it cannot prove.

### Read-only boundary

- The gate never writes `learning.db` (row counts and file mtime unchanged),
  never writes `archive/`, `state/` or `derived/`, and never takes
  `locks/capture.lock`.
- It reads through the existing paths only: `LearningStore::open` + `show` for a
  stored candidate, `Archive::manifests()` for committed/generation proof and
  `ReadHandle::read_record` for the bytes. No new object store and no new
  parser.

### Limits and the S3 precondition

- The gate is a **reporter** by default. An ungated candidate can still be
  accepted by `ingest`; S3 adds the *optional* `--archive/--domain`
  precondition (next section) — it does not make gating mandatory.
- A gate run is not serialized against capture: a manifest committed while the
  run is in progress may not be visible, and the affected item reports
  `E_REF_UNRESOLVED` (fail-closed; re-run). Nothing is claimed about evidence
  that did not exist when the run started.
- Provider rules for OpenCode/Codex are deliberately not guessed in S2, and
  finer-grained spans are out of scope.
- `tests/learning_gate.rs` (19 cases) covers the positive owner path, every
  rejection code, the sidechain/meta/assistant/tool-result rows, both recall
  taint paths, non-Claude and unparsable fail-closed behavior, `owner_backed`,
  both CLI input paths with exit codes, the unchanged `learning.db` rows/mtime
  and archive file set across a run, and the explicit-root/domain rules — all
  with synthetic temporary roots and a synthetic Claude JSONL source.

## Dedup dispositions, supersession and gated ingest (stage 3 S3, `src/learning/dedup.rs`)

S3 fills in the middle of the stage-3 chain: a candidate can now carry a
recorded dedup result, the gate can be an ingest precondition, and revisions
have an explicit ordering rule. Real candidate connection and real KB dedup
(`ask.py --check`) remain S4; everything here is proven with synthetic fixtures.

### `learning dedup`

```
agent-memory learning dedup --root <absolute-learning-root> --candidate-id <id> \
    --report <json|@file> --disposition <duplicate|related|contradicts|new> \
    [--reason <text>]
```

- `--report` is the dedup tool's machine-readable output (for the KB workflow
  the output of `ask.py --check --scope memory --json`; tests use synthetic
  JSON). Only the top level is interpreted: it must be a JSON object with a
  non-empty `query` string and a `results` array. Every `results` element is
  stored **verbatim** in `matches` — no scoring, ranking, merging or semantic
  reading. Anything else is `DEDUP_REPORT_INVALID` (usage, exit 2).
- `--reason` is mandatory after trimming (`INVALID_USAGE`, exit 2): the command
  exists so an agent must both classify a hit as one of the four dispositions
  and state why.
- One `BEGIN IMMEDIATE` transaction replaces the candidate's `dedup` with
  `{query, matches, disposition, checked_at}` (storage time, RFC 3339),
  writes the record back with a refreshed `payload_sha256` (dedup is workflow
  state, so the payload hash moves with it) and appends one `dedup_history` row
  `(seq, candidate_id, query, matches_json, disposition, reason, checked_at)`.
  History is append-only: repeating a check adds a row and never overwrites an
  earlier one. `status`, `revision`, `evidence`, `contradicting_evidence`,
  `candidate_revisions`, `ingestions` and `status_history` are untouched.
- An unknown candidate is `CANDIDATE_NOT_FOUND` (exit 6) and writes nothing.
- `contradicts` only records the disposition. It never writes
  `contradicting_evidence` (counter-evidence must be a gate-approved
  archive record), never changes `status`, and leaves the candidate waiting for
  human review.
- `dedup_history` is auditable with plain SQLite; there is no CLI reader for it
  in S3.

Result: `{"ok", "candidate_id", "revision", "status", "disposition",
"checked_at", "matches", "history_seq", "payload_sha256"}`.

### schema v2 (superseded by v3 and v4)

- S3 introduced `PRAGMA user_version = 2` with five tables (`dedup_history`
  added). S5 added the v3 `reuse_history` and `validation_history` tables;
  stage 4 adds v4 (see "Workspace tasks (stage 4)"). `learning init` creates v4
  directly.
- `open` accepts 1, 2, 3, 4 and 5 and chains the migrations (v1 -> v2 -> v3 ->
  v4 -> v5), each in one `BEGIN IMMEDIATE` transaction after the probes of its
  source version, with the version re-read under the write lock. No existing row
  is rewritten; foreign, partial and future databases still fail closed
  (exit 6).
- An older binary refuses a newer database. Downgrade is never automatic; the
  only explicit path is `learning migrate --to 3` (see "Workspace tasks
  (stage 4)").

### same-revision comparison set

`dedup` is excluded from the same-revision comparison set
(`CandidateRecord::same_revision_fields` still defines every other field; the
store equalizes the dedup block before comparing). Since S5 the same exclusion
covers `reuse` and `validation` (see the S5 section). Rationale: an event result
is workflow state, not candidate content, so a candidate that has been triaged
must still be able to receive a same-revision evidence append. Consequences:

- the append succeeds and the merged record **keeps the stored dedup result**
  (it is never reset to `pending`);
- the *input* still has to declare `dedup = pending` — the S1 v1 schema
  validation is unchanged;
- replaying the original payload of an earlier batch is still a replay: the
  decision uses the payload hash recorded in `ingestions`, which a dedup update
  never rewrites, so it stays `replayed=true` with no new ingestion.

### supersession ordering

- A submission claiming `revision = current + 1` must carry
  `updated_at >= ` the stored current revision's `updated_at` (both parsed as
  RFC 3339 instants, so mixed offsets compare correctly). Earlier is
  `CANDIDATE_REVISION_CONFLICT` (exit 2) with an `out-of-order revision`
  message and no write; equal or later is accepted.
- Lower revisions, skipped revisions and revision 0 are still refused exactly as
  in S1.
- **Guarantee**: an accepted revision is never overwritten or rolled back. Old
  evidence that arrives after a newer revision has exactly one path — a
  same-revision append to the *current* revision — and a lower revision is
  rejected. A conclusion can only be replaced by a newer revision.

### gate as an optional ingest precondition

```
agent-memory learning ingest --root <absolute-learning-root> \
    --candidate <json|@file> [--archive <absolute-archive-root> --domain <d>]
```

- With both flags, the same candidate is validated and adjudicated by the S2
  gate (`gate::evaluate`) **before** the ingest transaction starts. A report
  whose `ok` is false stops the ingest with `GATE_BLOCKED` (conflict, exit 2);
  the message carries the failed count and the first failing code, and nothing
  is written.
- With neither flag the behaviour is exactly S1 (the gate stays a reporter).
  Giving only one of the two is a usage error (exit 2).
- A gate that cannot produce a report propagates its own error unchanged: an
  unusable archive root is `LEARNING_STATE`/`GATE_ROOT_INVALID`, an unreadable
  committed index or manifest set is `GATE_ARCHIVE_UNREADABLE` (exit 6).
- **Not atomic**: the gate and the ingest are two independent reads of the
  archive. The verdict proves the committed archive state as of the gate's own
  read, not as of the ingest commit; a manifest committed in between is simply
  not part of the decision (re-run to include it). The `ingestions` row keeps
  recording the candidate payload hash; no schema field stores the gate report,
  so the gate can be re-run at any time.

### Connecting an existing candidate list (manual, read-only)

S3 adds **no** code path that reads `~/.memory/CANDIDATES.md` or any other
externally maintained candidate list. The connection is a manual procedure:

1. Read the existing entry (`claim`, `target`) by hand and draft it as a v1
   candidate. Leave `candidate_id` empty or supply the computed id —
   `candidate_id` is deterministic over
   `(normalized claim, target_kind, normalized proposed_target)`, so a later
   real extraction of the same claim naturally converges instead of minting a
   sibling candidate.
2. Ingest the draft; add archive evidence through a same-revision append (the
   same key/revision rules as any other batch) or a new revision when the claim
   itself changes.
3. The store has no knowledge of the source file: it is never copied into the
   learning root, never rewritten, and `learning init/ingest/show/list/dedup`
   leave its bytes untouched (locked by
   `tests/learning_dedup.rs::existing_candidate_list_file_is_byte_identical_after_the_whole_workflow`).

### Tests

`tests/learning_dedup.rs` (9 cases) covers: v1 -> v2 migration with data
preserved and re-entrant re-open; v2 init; v3/foreign/partial/corrupt databases
fail closed without being migrated; all four dispositions (record, history,
verbatim matches, refreshed payload, RFC 3339 `checked_at`); repeat appends and
the report/reason/disposition/candidate rejection matrix through the library and
the CLI; `contradicts` leaving counter-evidence and status alone; the
same-revision append plus original-payload replay after a dedup update;
supersession (earlier refused without a half-write, equal and later accepted,
lower/skipped still refused); gated ingest (blocked with zero writes, accepted
with the normal S1 rows, one flag missing, denied domain, and no flags behaving
exactly like S1); and the byte-identical existing candidate list. Everything
uses synthetic temporary roots and a synthetic Claude JSONL archive.

## Target routing, reuse/validation events and review export (stage 3 S5, `src/learning/{events,routing}.rs`)

S5 turns the mechanically checkable part of the six stage-3 targets into
recorded events and reports. It does **not** implement promotion: a
`ready_for_approval` verdict means "the mechanical requirements are met, so the
candidate may be submitted for human approval". The store has no promotion
command, the status stays `candidate`, no target/rule file is written and no
host skill copy is provisioned. Everything is proven with synthetic fixtures.

### `learning reuse` and `learning validate`

```
agent-memory learning reuse --root <absolute-learning-root> --candidate-id <id> \
    --task <task-identifier> --outcome <pass|fail> --actor <host:session> \
    [--notes <text>] [--client-seq <n>] [--idempotent]
agent-memory learning validate --root <absolute-learning-root> --candidate-id <id> \
    --reviewer <identity> --verdict <pass|fail> --report-ref <ref> [--notes <text>]
```

- `reuse` records one real application of a candidate to one task.
  `(candidate_id, task_id)` is unique **for a knowledge candidate**: a repeated
  task (and a blank `--task`) is `REUSE_TASK_CONFLICT` (conflict, exit 2) and
  writes nothing. A task candidate (stage 4) records reuse against itself and
  may accumulate events; `--actor` is required since v4 and
  `--client-seq`/`--idempotent` add an idempotency key (see "Idempotent reuse").
  `--outcome` must be `pass` or `fail`; `--notes` defaults to the empty string
  and is kept in `reuse_history`.
- `validate` records one independent validation round with a `pass`/`fail`
  verdict and a `report_ref`. There is no uniqueness: the same reviewer may
  review again and every round is kept. `--notes` is accepted for CLI symmetry;
  the v3 `validation_history` carries the authoritative `report_ref` and no
  notes column, so the note is not persisted.
- Each call is one `BEGIN IMMEDIATE` transaction: the candidate is read, one
  history row is appended, one event object is appended to `record.reuse[]` /
  `record.validation[]` (`{task_id, outcome, recorded_at}` /
  `{reviewer, verdict, report_ref, recorded_at}`) and the record is written
  back with a refreshed `payload_sha256` (workflow state, same rule as dedup).
  A task candidate is the exception: its events live in the history tables only
  and its payload is never rewritten (stage 4).
  `status`, `revision`, `evidence`, `contradicting_evidence`,
  `candidate_revisions`, `ingestions` and `status_history` are untouched.
- Unknown candidate: `CANDIDATE_NOT_FOUND` (exit 6), nothing written. Invalid
  `--outcome`/`--verdict` and blank reviewer/report ref: `INVALID_USAGE`
  (exit 2). History is append-only; an event never promotes and never writes
  the Archive.
- `reuse` and `validation` join `dedup` in the same-revision comparison-set
  exclusion: because they are workflow state, a same-revision evidence append
  still succeeds after an event was recorded, and the merge keeps the stored
  event lists. A pre-S5 database can never hold a non-empty list (the v1 input
  rejects it), so this adds no behaviour change for S1–S3 data.
- The event inputs stay out of the v1 candidate payload: `learning ingest`
  still rejects a non-empty `reuse` or `validation` array with
  `INVALID_CANDIDATE` (exit 2). Events are only recorded through these two
  commands.

### schema v3 (v2 -> v3)

- S5 bumped `learning.db` to `PRAGMA user_version = 3` with seven tables
  (`reuse_history`, `validation_history` added). Stage 4 adds the v4 tables and
  the global event order (see "Workspace tasks (stage 4)"); `learning init`
  creates v4 directly.
- `open` accepts 1, 2, 3, 4 and 5. A v2 database runs the v2 probes and is
  migrated in one `BEGIN IMMEDIATE` transaction: `CREATE TABLE IF NOT EXISTS`
  for both event tables and their indexes, then `user_version = 3` (and, in the
  same chained open, v3 -> v4 -> v5). A v1 database is migrated through v2 to v3
  in the same chained way. The version is re-read
  under the write lock (re-entrant; a concurrent opener makes it a no-op), no
  existing row is rewritten, and each migration runs only after the probes of
  the version it starts from. Any other version, a foreign database or a
  damaged schema still fails closed (exit 6); a v1/v2 database that fails its
  probes is never migrated.
- Downgrade is never automatic. The only explicit path is
  `learning migrate --root R --to 3`, which snapshots the store and removes task
  rows (see "Workspace tasks (stage 4)"); an older binary still refuses a newer
  database on its own.

### `learning gate-target`

```
agent-memory learning gate-target --root <absolute-learning-root> \
    --candidate-id <id> [--archive <absolute-archive-root> --domain <d>]
```

Read-only evaluation of the mechanical requirements of the candidate's target
kind. `--archive/--domain` is an optional pair: when supplied, the S2 gate runs
first and its full report is embedded as `source_gate`; when omitted,
`source_gate.status` is `skipped`. The command writes nothing and always exits
0 for a well-formed request (argument/state errors keep exit 2/3/6).

Report shape:

```json
{
  "ok": false,
  "candidate_id": "cand_…",
  "target_kind": "feedback",
  "requirements": [
    {"requirement": "owner_backed_evidence", "status": "met", "detail": "1 evidence item(s) passed …"}
  ],
  "verdict": "insufficient_evidence",
  "blocking": ["dedup_recorded"],
  "source_gate": {"status": "skipped", "report": null}
}
```

`ok` mirrors the verdict (`true` only for `ready_for_approval`); the process
still exits 0. Requirement status is `met | unmet | manual | skipped`.
`manual` marks a process gate that cannot be decided mechanically and does not
by itself block human approval; `skipped` marks a mechanical requirement that
could not be evaluated (no source gate) and therefore blocks. Verdicts are
`ready_for_approval | insufficient_evidence | proposal_only`, plus the stage-7
`rejected | deferred` when the candidate's newest qualification is one of those
(see "Rejection and deferral qualification (stage 7)"); `blocked_by_source_gate`,
`rule_requires_governance`, `qualification_rejected` and
`qualification_deferred` are `blocking` codes, not verdicts.

| target_kind | mechanical requirements (all met -> ready_for_approval) |
|---|---|
| `feedback` | at least one source-gated owner+interactive `user_statement`/`correction`/`approval`; `dedup.disposition != pending`; contradicting evidence listed (emptiness is not a failure) |
| `user_profile` | every non-counter evidence item is owner+interactive (and gated when an archive is supplied); dedup recorded; at least one `user_statement`/`correction` |
| `workflow` | at least two reuse records with distinct task ids; every outcome `pass`; non-empty `applicability`; dedup recorded |
| `skill` | all workflow requirements; at least one validation with every verdict `pass`; two `manual` items: cc-switch single-source check and "no host copy written" |
| `note` | non-empty evidence, all source-gated when an archive is supplied; dedup recorded |
| `rule` | none — the verdict is always `proposal_only`; the report states that a resident rule must go through the matching governance process and user confirmation and is never deployed directly |

When the supplied source gate fails, the report is degraded: `source_gate`
contains the failing item verdicts, `blocked_by_source_gate` leads `blocking`
and the verdict is `insufficient_evidence`. `ready_for_approval` is **not** a
promotion and grants no write path.

### `learning export`

```
agent-memory learning export --root <absolute-learning-root> --candidate-id <id> \
    [--out <file>] [--archive <absolute-archive-root> --domain <d>]
```

Prints (or writes) one review package: the show-level candidate
(`record + ingestions + revisions + status_history`, the explicit `dedup`,
`reuse` and `validation` lists, and the stage-7 `qualification` block), the
`target_report` from `gate-target`, and `exported_at` / `tool_version`
metadata. Top-level `decision_required` is fixed to `"human approval"`; a
`rule` package additionally carries `promotion_path: "none — proposal only"`.

- Without `--out` the package is pretty-printed to stdout. With `--out` it is
  written to that explicit absolute file and stdout stays empty; relative,
  empty and `~`-prefixed paths are `INVALID_USAGE` (exit 2).
- The package is a proposal document, not a deployment: export never writes
  `learning.db`, the Archive or a target. It re-reads the same store and (when
  supplied) the same read-only gate as `gate-target`.
- `tests/learning_routing.rs` (12 cases) covers: v2 -> v3 migration with data
  preserved/foreign v2/partial v2/future version fail-closed and v3 init; reuse
  and validation events (pass/fail, task conflict, unknown candidate, history
  and record sync, refreshed payload, multiple validation rounds, CLI paths);
  the six-target matrix including reuse<2, duplicate task, failed outcome,
  failed validation, missing dedup and the manual items; the gate combination
  (degraded with `blocked_by_source_gate`, `skipped` without an archive);
  export stdout/`--out`/rule `promotion_path`; read-only evaluation preserving
  revisions, status history and counters (with contradicting evidence); and
  the unchanged ingest rejection of non-empty `reuse`/`validation`.

## Workspace tasks (stage 4, schema v4, `src/learning/task.rs`)

Stage 4 makes a task a first-class candidate: `target_kind = "task"`, the fixed
`proposed_target = "task"` and always `status = candidate`. A task is never
promoted, never routed to a knowledge target and never exported. Its state is
**derived on read** from append-only event rows, so the store still has no
status transition: nothing is updated when a task becomes done, abandoned or
stale.

`learning workspace` is the only task overview entry point. It is an on-demand
query — an agent runs it when it needs the workspace — not an automatic prompt
injection. Tasks never enter recall, the live full-text index or
`memory_search` results; the evidence behind a task stays in the Archive and is
traced through the task id.

### Schema v4

- `learning.db` carries `PRAGMA user_version = 4` and nine tables. v4 adds
  `task_events` and the single-sequence `event_clock`, and rebuilds
  `reuse_history` and `validation_history` with an `event_seq` column.
- **Global event order.** The three event tables each keep their own `seq`
  primary key, and every row also carries `event_seq`. Each event write (reuse,
  validation, task claim/abandon) allocates one `event_clock` row inside the
  same `BEGIN IMMEDIATE` transaction, so `event_seq` is monotonic across the
  whole store and is the only valid order across tables. `seq` values from
  different tables are never compared.
- The v3 -> v4 migration backfills existing events ordered by `(recorded_at,
  table rank, seq)` (reuse = 1, validation = 2, task_events = 3), assigns
  `event_seq = 1..n` and advances `event_clock` by `n`, so the first new event
  is `n + 1`. The rebuild is one transactional DDL sequence; the v3 probes run
  before it and the eight v4 probes run when the store is opened.
- `open` accepts 1, 2, 3, 4 and 5 and chains 1 -> 2 -> 3 -> 4 -> 5; every step
  probes its source version first and is re-entrant, `init` creates v5 directly,
  and a foreign, partial, damaged or future database still fails closed
  (exit 6). Existing v1-v4 data is preserved; the v3 -> v4 rebuild only adds the
  new `event_seq`/actor columns, and v4 -> v5 only adds the two qualification
  tables after a `learning.db.bak-v4-<UTC>` snapshot.
- **Downgrade is explicit only:** `learning migrate --root R --to 3`. It accepts
  a v4 store only; a v3 store (already there), a v5 store and every other
  version are `INVALID_USAGE`. **v5 has no downgrade path:** rollback is
  restoring the pre-v5 `learning.db.bak-v4-<UTC>` snapshot. The command first
  writes a consistent `VACUUM INTO` snapshot to `<root>/learning.db.bak` plus
  `<root>/learning.db.bak.meta.json` (fixed names; an existing pair aborts with
  `MIGRATION_BACKUP_EXISTS` and nothing is overwritten), then in one
  `BEGIN IMMEDIATE` deletes every task candidate and its history, drops
  knowledge reuse rows whose `task_id` dangles at a deleted task
  (`dropped.orphan_task_refs`), rebuilds both event tables into the exact v3
  shape with their original `seq`, drops `task_events`/`event_clock` and sets
  `user_version = 3`. A knowledge `(candidate, task)` duplicate that the v3
  table constraint would reject is `MIGRATION_PRECHECK_FAILED` with a full
  rollback (no data loss). Report:
  `{ok, from_version, to_version, backup, sidecar, dropped{candidates,
  candidate_revisions, ingestions, status_history, dedup_history, task_events,
  reuse, validation, orphan_task_refs}, kept{candidates, reuse, validation,
  event_seq_max}}`.
- **Loss declaration.** The downgrade is lossy for task rows only; the backup
  restores them. Knowledge rows and knowledge event trunks are preserved, but
  the v4 `actor_id`/`client_seq` attribution columns are dropped by the v3
  shape (a later re-open migrates those rows back as `actor_id = "migrated:v3"`,
  `client_seq = seq`). The root purity rule is revised accordingly: a learning
  root holds `learning.db` plus, only after an explicit downgrade, the
  `learning.db.bak` + `learning.db.bak.meta.json` pair.

### `learning task create | claim | abandon | show`

```
agent-memory learning task create  --root R --claim T --actor A
agent-memory learning task claim   --root R --candidate-id ID --actor A [--note T]
agent-memory learning task abandon --root R --candidate-id ID --actor A --reason T
agent-memory learning task show    --root R --candidate-id ID [--stale-days N] [--now TS]
```

- `create` is load-first and idempotent by content: `candidate_id` is derived
  from `(claim, "task", "task")`, the write path is one `BEGIN IMMEDIATE`
  transaction, and an existing candidate returns
  `{ok:true, created:false, duplicate:true, candidate_id, claim, actor, state}`
  **without writing anything** (no ingestion, revision or event row). A new
  task is ingested (`extractor = "task"`,
  `source_checkpoint = "task:<candidate_id>"`, revision 1) and receives its
  first `claim` event in the same transaction, so a task never exists without
  an event. Retries converge on the same `candidate_id`; a re-worded duplicate
  is a different candidate — discover and merge it in `workspace` by hand.
- `claim` appends a `claim` event and moves `owner` to its actor. `created_by`
  is the first claim's actor. `abandon` appends an `abandon` event whose note
  is the mandatory `--reason` (blank is `INVALID_USAGE`).
- `claim` and `abandon` print the event they wrote
  (`{ok, candidate_id, event_kind, actor, note, recorded_at, event_seq}`);
  `create` prints the candidate summary plus the projected `state`
  (`{ok, created, duplicate, candidate_id, claim, actor, state}`).
- `claim`, `abandon` and `show` answer `NOT_A_TASK` (usage, exit 2) for a
  non-task candidate and `CANDIDATE_NOT_FOUND` (exit 6) for an unknown one.
- `show` is read-only: the candidate summary, the projection and the **whole
  unified event view** (below) ordered by `event_seq`. Each event carries
  `{source, kind, event_seq, recorded_at, actor, outcome, note}`, where
  `outcome` is the reuse outcome or validation verdict and `note` is the task
  note, reuse notes or validation `report_ref`.

### `learning workspace`

```
agent-memory learning workspace --root R [--state active|done|abandoned|stale|all] \
    [--stale-days N] [--now RFC3339]
```

- Lists every `target_kind = "task"` candidate. The `candidates` table has no
  kind column, so the row payload is parsed in Rust (JSON1 is not assumed).
  Each row is `{candidate_id, claim, state, created_by, owner,
  last_event{kind, actor, event_seq, recorded_at}, last_validation{reviewer,
  verdict, event_seq, recorded_at}|null, reuse_total, event_total}`; the report
  is `{ok, root, generated_at, stale_days, now, total, tasks}`.
- `--state` filters the projection (`all`, an empty value and an omitted flag
  all mean "no filter"); `--stale-days` is a non-negative integer (default 30);
  `--now` is an RFC 3339 instant used as the projection reference
  (`generated_at` is always the wall clock; `now` is normalized to milliseconds
  and `Z`). Bad values are `INVALID_USAGE`.
- Rows are ordered by `last_event.event_seq` **descending**, so the most
  recently touched task comes first.
- **Read-only:** `workspace` and `task show` issue selects only. They never
  write a candidate, an event or an `event_clock` row, never open a write
  transaction and never touch the Archive. `tests/learning_workspace.rs` proves
  it with per-table row counts, the connection's `total_changes`, a second
  connection's `data_version`, the database file's size/mtime and a failed write
  through a read-only handle; both surfaces are safe for audit and inspection.

### State projection

The unified event view of task `T` is `task_events(candidate_id = T)` ∪
`reuse_history(candidate_id = T OR task_id = T)` ∪
`validation_history(candidate_id = T)`, merged and sorted once by `event_seq`.
The second set makes "knowledge candidate K was applied to task T" a real
progress signal for T; the task's own reuse rows are in it too.

`project_task_state(events, now, stale_days)` is a pure function. In order:

1. If the newest event is a `task_events` `abandon` → `abandoned`.
2. Otherwise the newest `validation` decides: `pass` → `done`, `fail` →
   `active`.
3. Otherwise → `active` (a task's first `claim` guarantees an event).
4. An `active` result whose latest `recorded_at` in **this task's own view** is
   older than `stale_days` (default 30) → `stale`. TTL is evaluated only for
   `active` and is not a global clock: writes to other candidates never age this
   task.
5. `done` is lifted **only** by a later `fail` verdict. `claim` and `reuse`
   never lift it (they still update `owner` and the counters). `done` and
   `abandoned` never decay with TTL. Any new event after an `abandon` is
   re-projected, so "abandoned" is last-event intent, not a terminal status.

An unknown `event_kind` (only possible through a hand-written database)
participates as an ordinary non-abandon event. `last_event` is the newest event
of the unified view; `last_validation` is the newest validation. `owner` is the
newest `claim` actor and `created_by` the first one; reuse never moves
ownership.

### Idempotent reuse (`learning reuse`)

```
agent-memory learning reuse --root R --candidate-id ID --task T \
    --outcome pass|fail --actor A [--notes T] [--client-seq N] [--idempotent]
```

- **Breaking change (v4):** `--actor` is mandatory for `reuse` (S5 had no such
  argument). Every reuse row records `actor_id`, so provenance travels with the
  event.
- `--client-seq` is a caller-pinned, per-`(task, actor)` sequence;
  `(task_id, actor_id, client_seq)` is a unique index. When omitted the server
  allocates `max(client_seq) + 1` for that `(task, actor)` inside the same write
  transaction, so an unpinned retry necessarily gets a new key.
- `--idempotent` is accepted only together with `--client-seq` (otherwise
  `INVALID_USAGE`). With both, a key hit resolves as:
  - same candidate, `outcome` and `notes` → the stored event is returned with
    `duplicate: true`, nothing is written, exit 0;
  - any difference → `REUSE_IDEMPOTENCY_MISMATCH` (conflict, exit 2);
  - without `--idempotent` the same key is `REUSE_IDEMPOTENCY_CONFLICT`
    (conflict, exit 2).
- The idempotency lookup runs before the knowledge-pair check, so an explicit
  idempotent replay wins over the S5 conflict rule below.
- **Task candidate:** `--task` must equal the task's own `candidate_id`
  (`TASK_MISMATCH` otherwise). A task may accumulate reuse events (one per
  client sequence); its payload is never rewritten and its `reuse[]` array is
  never used for the projection.
- **Knowledge candidate:** one `(candidate_id, task_id)` pair is recorded once
  (`REUSE_TASK_CONFLICT`, exit 2, blank `--task` included). Because v4 replaces
  the old table-level `UNIQUE(candidate_id, task_id)` with the idempotency
  index, this is now a transaction invariant: the `SELECT` and the `INSERT`
  share one `BEGIN IMMEDIATE`. A write path that bypasses `record_reuse` (a
  future MCP surface, a repair script) could create a duplicate row;
  `tests/learning_routing.rs` pins the in-transaction check.
- The result is `{ok, candidate_id, revision, status, task_id, outcome, notes,
  recorded_at, history_seq, event_seq, actor, client_seq, duplicate,
  payload_sha256, reuse_total}`.

### Isolation invariants

- `learning list` **excludes** `target_kind = "task"` by default;
  `--include-tasks` includes them, and `count` follows the filtered rows.
- `gate`, `dedup`, `gate-target` and `export` never process a task:
  `gate`/`dedup` refuse with `TASK_NOT_ROUTEABLE` (usage, exit 2) before any
  archive read or write; `gate-target`/`export` print the normal target report
  with `ok:false`, `verdict:"insufficient_evidence"` and
  `blocking:["TASK_NOT_ROUTEABLE"]` and exit 0. `export` never builds a package
  and never writes `--out`.
- `learning ingest` refuses a task payload with `TASK_REQUIRES_TASK_CREATE`
  (usage, exit 2): tasks are only created by `task create`.
- A task stays `candidate` for its whole life: there is no promotion command,
  no status write and no export package.
- **Evidence exemption (S2 gate):** a task candidate carries empty `evidence`
  and `contradicting_evidence`, so it is not subject to the S2
  archive-evidence precondition. The real evidence is the Archive source
  conversation, traced through the task's `task_id` and `memory_search`, not
  duplicated into the learning store. This is a declared exemption, not a gap
  in the gate.

### Actor convention

`--actor` (and the equivalent field in the library) is an acting identity in
the free-text form `<host>:<session or agent identifier>`, for example
`claude-code:2399eb6d` or `opencode:ocsr-worker`. It is trimmed and must be
non-empty. **The convention is not authentication:** idempotency and source
attribution hold only under the assumption of an honest client, and the actor
column is not a security boundary (R14).

### Error codes

| code | class | exit | trigger |
|---|---|---|---|
| `NOT_A_TASK` | usage | 2 | `task claim/abandon/show` on a non-task candidate |
| `TASK_REQUIRES_TASK_CREATE` | usage | 2 | `learning ingest` given `target_kind = "task"` |
| `TASK_MISMATCH` | usage | 2 | `reuse` on a task with `--task != candidate_id` |
| `TASK_NOT_ROUTEABLE` | usage | 2 | `gate` / `dedup` on a task (the report form of `gate-target` / `export` exits 0 with the same code in `blocking`) |
| `REUSE_IDEMPOTENCY_CONFLICT` | conflict | 2 | `(task, actor, client_seq)` exists and `--idempotent` is absent |
| `REUSE_IDEMPOTENCY_MISMATCH` | conflict | 2 | the idempotency key exists but candidate/outcome/notes differ |
| `REUSE_TASK_CONFLICT` | conflict | 2 | blank `--task`; a knowledge candidate repeats `(candidate, task)` |
| `CANDIDATE_NOT_FOUND` | integrity | 6 | unknown candidate (`show`, `task show/claim/abandon`, `gate`, …) |
| `INVALID_USAGE` | usage | 2 | missing `--actor`, blank `--reason`, bad `--state`/`--stale-days`/`--now`, `--idempotent` without `--client-seq`, unknown action |
| `MIGRATION_BACKUP_EXISTS` | state | 3 | `migrate --to 3` found an existing `learning.db.bak`/sidecar pair |
| `MIGRATION_PRECHECK_FAILED` | conflict | 2 | downgrade would violate the v3 `(candidate, task)` uniqueness (nothing deleted) |
| `MIGRATION_SEQUENCE_UNCONTINUOUS` | state | 3 | the rebuilt v3 table would reuse an existing `seq` |

The general learning exit table is unchanged: usage/conflict `2`, io/state `3`,
lock `4`, not found/integrity `6`.

### Tests

`tests/learning_task.rs` (20 cases) covers create/claim/abandon semantics, the
load-first duplicate path, task payload validation, guards and event
attribution; `tests/learning_workspace.rs` (8 cases) covers the projection
matrix, `workspace`/`task show` output and order, `--state`/`--stale-days`/
`--now`, the isolation guards and the read-only proof (A6); the v4 migration,
global `event_seq` backfill and the `migrate --to 3` downgrade are covered in
`tests/learning_migration.rs` (11 cases). All fixtures are synthetic temporary
roots.

## Rejection and deferral qualification (stage 7, schema v5, `src/learning/qualify.rs`)

A knowledge candidate can be **qualified**: `rejected` (a counterexample
disproved it; it must not become a premise again), `deferred` (it cannot be
judged yet; a named owner must re-review it on a trigger) or `cleared` (the
previous qualification is withdrawn and the candidate is back to `open`). The
qualification of a candidate is its newest appended row; no row means `open`.
Tasks are not qualification subjects: `learning qualify` answers
`TASK_NOT_QUALIFIABLE` (exit 2) and tasks use `learning task abandon`.

### Schema v5 and migration

- `learning.db` is at `PRAGMA user_version = 5` with eleven tables. v5 adds
  `qualification_history(seq, event_seq, candidate_id, revision, state, basis,
  counterexample, counterexample_ref, owner, trigger, actor, recorded_at)` and
  `rejection_overrides(seq, event_seq, new_candidate_id, matched_candidate_id,
  reason, actor, recorded_at)`, both append-only.
- Every qualification write allocates one `event_clock` row inside its
  `BEGIN IMMEDIATE` transaction, so `event_seq` is comparable with the reuse /
  validation / task events (the per-table `seq` remains the primary key).
- `learning init` creates v5 directly. `open` accepts 1-5 and chains the
  migrations; the v4 -> v5 step first writes a consistent
  `VACUUM INTO` snapshot `learning.db.bak-v4-<UTC timestamp>` in the same root,
  then creates the two tables and bumps the version in one transaction. A
  foreign/partial v4 store is refused before the snapshot. Re-opening a v5 store
  is a no-op (no second snapshot).
- **v5 has no downgrade path.** `learning migrate --to 3` accepts a v4 store
  only; on v5 it is `INVALID_USAGE`. Rollback means restoring the pre-v5
  `learning.db.bak-v4-*` file. The explicit v4 -> v3 downgrade keeps its exact
  previous semantics (task rows are the only loss; the backup restores them).

### `learning qualify`

```
agent-memory learning qualify --root <absolute-learning-root> --candidate-id <id> \
    --state <rejected|deferred|cleared> --actor <host>:<session> \
    [--basis <text>] [--counterexample <text>] \
    [--counterexample-ref archive-record:<64hex>] \
    [--owner <identity>] [--trigger <text>] \
    [--archive <absolute-archive-root> --domain <d>]
```

| state | required | meaning |
|---|---|---|
| `rejected` | `--basis` + `--counterexample` | a concrete case contradicts the claim |
| `deferred` | `--owner` + `--trigger` | cannot be judged yet; name who re-reviews and when |
| `cleared` | `--basis` | withdraw the previous qualification back to `open` |

- Missing required fields are `INVALID_USAGE` (exit 2); an unknown candidate is
  `CANDIDATE_NOT_FOUND` (exit 6); `cleared` on a candidate with no qualification
  row is `NOTHING_TO_CLEAR` (exit 2); a task candidate is
  `TASK_NOT_QUALIFIABLE` (exit 2).
- `--counterexample-ref` has the gate v1 shape
  (`archive-record:<64 lowercase hex>`; anything else is `E_REF_FORMAT`, exit 2).
  With an explicit `--archive --domain` pair the record is read back through the
  committed archive path and its SHA-256 is verified (`E_REF_UNRESOLVED`, exit 6
  on failure; the result then carries `ref_verified: true`). Without an archive
  only the shape is checked and the result carries `ref_verified: false`.
- **Idempotency is per newest row:** the same `state` and the same `basis`
  append nothing (`duplicate: true`); every other call appends. Therefore
  `rejected -> cleared -> rejected` with the same basis is two new rows, not a
  replay. History is append-only.
- **Write authorization:** any agent with an explicit `<host>:<session>` actor
  may qualify through the skill; there is no `QUALIFIER_CONFLICT`. Auditability
  comes from the required fields, the actor/timestamp on every row, and the
  flip signal. Search results and model output never trigger a qualification
  automatically.
- `cleared` by an actor different from the cleared `rejected` row's actor
  returns `cleared_conflict: true`; 90 `AM-QUAL` and the anomaly scan also see
  it.

Result:
`{ok, candidate_id, revision, status, state, basis, counterexample,
counterexample_ref?, owner, trigger, actor, recorded_at, history_seq, event_seq,
ref_verified, duplicate, prior_state, cleared_conflict}`.

### Anti-rebirth in `learning ingest`

Inside the ingest transaction, before anything is written:

1. the target candidate's newest qualification is `rejected` (a new revision of
   the same claim) -> refused;
2. another `rejected` candidate's claim normalizes to the same string ->
   refused;

both are `REJECTED_CLAIM_MATCH` (conflict, exit 2, zero writes) unless
`--override-rejected <reason>` is given. An override writes one
`rejection_overrides` row per matched candidate and echoes
`override {reason, actor, matched_candidate_id, matched_candidate_ids,
recorded_at, seq}`; `learning show` reads it back under
`qualification.overrides[]`. `--actor` is optional for the override and defaults
to the candidate's `extractor`.

3. A claim whose character 3-gram Jaccard similarity to a rejected claim is
   `>= 0.6` is accepted with a `rejected_matches[]` warning (the claim, the
   candidate id and the similarity), never blocked.

Normalization is one function (`normalize_for_rejection`): NFKC, drop
whitespace/punctuation/symbols, ASCII lower-case. It is deliberately not the S1
identity normalization.

### Readiness, `show` and `export`

- `learning show` carries `qualification {state, latest?, history[], overrides[]}`
  (`state` is `open` without a row).
- `learning export` carries the same `qualification` block plus
  `target_report.verdict`.
- `learning gate-target` adds the verdicts `rejected` and `deferred`: a newest
  `rejected` / `deferred` row makes the verdict the same name and `ok:false`,
  with `blocking` containing `qualification_rejected` /
  `qualification_deferred`; it is never `ready_for_approval`. `open` and
  `cleared` keep the mechanical verdict. This is a contract change for
  consumers of `export` / `gate-target`.
- A `rule` target still has no mechanical ready path; a rejected rule reports
  `rejected`, not `proposal_only`.

### `learning qualified` and MCP `memory_qualified`

```
agent-memory learning qualified --root <absolute-learning-root> \
    [--state rejected|deferred|cleared] [--query <text>] [--limit <n>] \
    [--audit] [--json]
```

Read-only: one entry per candidate with a qualification row, newest first. The
entry carries the claim, target kind, newest state, basis, counterexample,
owner, trigger, actor, recorded time and `history_count`. `--query` normalizes
the query and the candidate claim plus the newest basis/counterexample and does
a substring match (trigger/owner are not searched). `--audit` prints the
`AM-QUAL` report (below). It requires a v5 store and never migrates in place.

MCP exposes the same reader as the fourth read-only tool `memory_qualified`
(`readOnlyHint: true`) with exactly `state` / `query` / `limit` (1-200, default
50), `additionalProperties: false` and no required key. **It takes no learning
root argument:** the root is the `learning` subdirectory of the directory that
holds the configured `recall.json`, i.e. `<user-home>/.agent-memory/learning` in
production. A missing root or `learning.db` returns
`LEARNING_ROOT_MISSING` / `LEARNING_DB_MISSING` as a tool error
(`isError: true`); no other path is guessed. The first three tool definitions
are byte-for-byte unchanged.

### Audit (`AM-QUAL`) and the flip signal

`learning qualified --audit --json` returns
`{ok, total_candidates, total_rows, counts{rejected,deferred,cleared},
deferred_overdue, rejected_missing_basis, rejected_missing_counterexample,
deferred_missing_owner, deferred_missing_trigger, cleared_conflicts,
recent_flips, findings[]}`; `ok` is false when any `findings[].level` is `FAIL`.

- `deferred` newest row older than 30 days: WARN.
- any `rejected` history row without basis/counterexample, or `deferred` history
  row without owner/trigger: FAIL (a normal write cannot produce it; it detects
  a direct database edit).
- `cleared` by a different actor than the rejected row it withdraws: WARN.
- at least three `rejected` <-> `cleared` flips in 7 days: WARN, and the read-only
  `learning anomalies` signal `reject_clear_flip` (anchored at the flip row's
  `event_seq`, `QUALIFICATION_FLIP_WINDOW_DAYS = 7`,
  `QUALIFICATION_FLIP_MIN = 3`).

`90-audit.ps1` grades `AM-QUAL`: FAIL findings fail the audit (exit code),
WARN-level findings are advisory. The suite module is
`assets/scripts/agent-memory-qualify.ps1`; the regression is
`assets/scripts/test-qual-audit.ps1`.

`tests/learning_qualify.rs` covers the v1-v4 -> v5 chain, the lossless v4 -> v5
migration and backup, the v6 refusal, the required-field matrix and exit codes,
idempotency, `NOTHING_TO_CLEAR`, the task refusal, ref shape/readback,
anti-rebirth (a)(b)(c) and override readback, readiness/show/export, the list
filters and query, the audit FAIL/WARN grading, the flip signal, MCP
`memory_qualified` (including the missing-root error) and the v5 downgrade
refusal — all on synthetic temporary roots and a synthetic archive.
