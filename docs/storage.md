# 存储、快照、账本与门禁

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## Committed-manifest snapshot and object access index (implementation-005)

`Archive::manifests()` returns one shared `ManifestSnapshot` per archive
instance instead of re-reading the manifest directory. The snapshot holds the
committed manifests plus the object access index derived in the same pass:
object sha -> its committed references. The **record** index (record sha -> its
committed references, plus `capture_id -> carrier is a sqlite batch`) is built on
demand, on the first record access check, so a capture round — which reads
objects — never pays for it.

**Invalidation rule** (`src/archive/snapshot.rs`, "why" section):

| manifest directory listing | what happens |
|---|---|
| unchanged since the snapshot | reuse it, parse nothing |
| previous names plus new names appended | parse only the new manifests and extend the snapshot (the normal case: this process's own `commit_manifest`, or another process's commit) |
| anything else (a name disappeared, a file was rewritten, order changed) | rebuild from scratch |

The listing is a `read_dir` of `archive/manifests/*.json` with each file's
`(size, mtime)`; names embed the monotonic sequence and a manifest file is never
rewritten in place (a commit always creates a fresh
`NNNNNNNN-<capture_id>.json`), so name identity is enough to trust a parsed body.
A rewrite that keeps both the size and the mtime is not detected: the effect is
only that a revocation can take effect later (the old tag set is kept, never a
wider one), and the next listing change or a new process picks up the new state.

**Build path.** One build is one listing, one read+parse per manifest file and one
table insert per committed object reference:

- manifest bodies are independent, so a set of 32 or more files is read and parsed
  on scoped worker threads (bounded by `available_parallelism`, at most 8) and
  merged back in listing order — the snapshot content and the reported error (the
  lowest file index) are the ones a sequential read produces;
- the access indexes are open-addressed multimaps keyed by the FNV-1a hash of the
  sha: one 16-byte slot per reference, no allocation and no key copy per
  reference, and an insert probes a handful of slots at a load factor of at most
  one half. A hash collision between two shas is resolved by comparing the
  candidate's sha, so it costs work and never changes a decision;
- the references of one sha are put back into manifest order (`(manifest, entry)`)
  before the decision, so the strictest-intersection rule is evaluated in exactly
  the order the per-read scan used.

**Consequences.** A round of N object reads parses the manifest set once (and a
round with nothing new parses nothing), while access control is unchanged:
`object_accessible` / `record_accessible` still deny an object or record with no
committed reference, a reference with an empty access tag list, and a domain that
is not in every reference's tag list. `ReadHandle` re-evaluates access on every
read against the current snapshot, so a manifest committed mid-run can only
narrow access between two reads, never widen it.

Counters (`cost.counters`): `manifest_read.calls` (projections that asked for the
snapshot) and `manifest_read.parsed` (manifest files actually parsed);
`manifest_snapshot.lists` / `.builds` / `.extensions` / `.copies` (directory
listings, full builds, append-only extensions, and the fallback copy when a caller
still holds the previous snapshot at commit time — expected `0` on the capture
path); `manifest_index.object_refs` / `.record_refs` (references inserted into the
two indexes; the record ones only on a record index build) and
`manifest_index.record_builds`. `archive::manifest_parse_count()` and
`archive::snapshot_stats()` are the process-wide counters the tests assert on.

## Capture round: one ledger read/write and one reconcile (implementation-005)

`capture-all` opens one capture session (`Archive::begin_capture_session`) for
the whole round:

- `state/records.json` is loaded at most once each round; the round's write
  happens after the last source (`report.ledgers` reports `recordsLoads`,
  `recordsFlushes`, `recordsReadBytes`, `recordsWrittenBytes`, and the same for
  `state/sources.json`). Since implementation-006 that write is a journal
  append, not a rewrite of the whole ledger: see "Record ledger: canonical +
  journal" below.
- The per-unit reconcile is deferred: the object directory is walked **once**,
  after every source finished, and reported as `report.reconcile`
  (plus `reconcile.calls` / `reconcile.objects_on_disk` /
  `reconcile.objects_referenced` / `reconcile.orphan_objects` counters and a
  round-level `reconcile` phase). A failed reconcile sets `ok=false` and names
  `reconcile_error` — it never becomes a silent success. Per-file capture
  reports carry an empty `orphan_objects` inside a round; a single-source
  `capture` still reconciles once per command and reports its own list.
- Write order at flush is records -> sources, the same order the per-unit path
  uses. A crash before the flush leaves committed manifests without ledger
  entries **and** without advanced watermarks, so the next round re-captures
  the same bytes (idempotent objects, `contains_key` dedupe); a crash between
  the two writes leaves ledger entries that no watermark claims, which the
  existing `after_manifest_before_state` recovery re-adopts.
- `read_record` resolves the ledger through the same snapshot (one load per
  archive instance, invalidated by the file stamp), so a readback loop does not
  re-parse `records.json` per record.

## Record ledger: canonical + journal (implementation-006)

The record ledger (`record sha -> object span`) has **two on-disk forms of the
same ledger**, not two indexes:

```text
<root>/state/records.json    canonical: the whole ledger, one JSON document
<root>/state/records.jsonl   journal: one JSON line per record appended since
                             the last compaction, in append order
```

A regular round **appends** its new records to the journal — one `write_all`
plus `flush` + `sync_all`, independent of how large the ledger is. The canonical
file is rewritten only by a **compaction**. On the production store that removes
the ≈135 MB rewrite per round (≈148 MB including the temp copy); the write cost
follows the change instead of the total.

`src/archive/records.rs` is the format, `Archive::load_records` the view:

- **Merge order: first writer wins.** The canonical entries are taken first,
  then the journal's lines in file order, each only when the sha is *not*
  already present. Every existing reader (`load_records`, `records_contains`,
  `record_ref`, `read_record`, `grounding`, the learning gate and qualification,
  the CLI `read` / `status`) keeps its signature and gets that merged
  `RecordsFile`.
- **Cache invalidation** keys on the stamp of **both** files, so a round that
  only appended is seen by the next load instead of being served stale.
- **First-writer mapping.** A record that is already committed is stored with
  the **earliest** committed manifest's mapping
  (`ManifestSnapshot::earliest_record_ref`), not this capture's. A record
  re-captured after a crashed round would otherwise be recorded with the new
  capture id and carrier object, and the ledger would stop equalling "replay
  the manifests in capture order, first writer wins". The cost is one record
  index build (~50–110 ms on a 5 000-manifest store) per round that appends
  records; `records_first_writer.resolved` reports how many mappings were
  replaced (normally `0`).

### Crash windows

| window | what is on disk | on reopen |
|---|---|---|
| crash **during** an append | complete lines + a prefix of the last line | the unterminated remainder is the **only** ignored content (`records_tail.incomplete_lines`); the next append truncates it away first, and the next round re-captures the record its watermark never claimed → the ledger converges on the manifest replay |
| crash **after** the canonical write, before the journal was removed | a complete canonical plus a journal that only repeats it | canonical keys win, the duplicate lines are skipped (`records_tail.duplicate_lines`), the ledger is unchanged |

The order is always **canonical first, journal second**; the reverse would lose
the journal's entries. A *complete* journal line that does not parse, carries a
sha that is not 64 lowercase hex characters, or misses a field is **fail-closed**
(`ArchiveError::Corrupt`, `status` exits 3) — a complete line is never silently
dropped. Deleting `state/records.jsonl` by hand is safe (it is a journal of the
same ledger), but it loses the entries not yet compacted.

### Compaction

A compaction rewrites the canonical from the merged ledger and then removes the
journal. It is due when the journal exceeds `RECORDS_TAIL_COMPACT_BYTES`
(1 MiB ≈ 5 000 record lines), when its last append is older than
`RECORDS_TAIL_COMPACT_MAX_AGE_MS` (7 days — measured **before** this round's
append, because the append itself refreshes the mtime, so a journal left behind
by an idle period is compacted by the next round that appends), or when the
canonical does not exist yet (a fresh root gets its canonical on the first
flush).

```powershell
agent-memory compact-records --root <runtime-root> [--dry-run]
```

reports `recordsBefore` (what an old binary sees: canonical only),
`recordsAfter` (merged), `tailBytes`, `tailLines`, `tailIncompleteLines`,
`tailDuplicateLines`, `bytesWritten`, `performed`, `tailRemoved`,
`tailKeptBecauseChanged` and `tailKeptBecauseLocked`; `--dry-run` writes
nothing. Exit codes: `0` ok, `3` I/O, `4` another compaction holds
`locks/records-compact.lock`.

### Concurrency: an append, a compaction and a reader

Three things touch the same ledger, and the guarantees are per pair:

- **Two compactors.** Compaction serialises on `locks/records-compact.lock` for
  its whole run (read → canonical write → journal removal): the loser skips
  (automatic path, `records_compact.skipped_locked`) or exits `4` (explicit
  command) and never interleaves a second rewrite. After taking the lock it
  re-reads the ledger from disk, so entries another process appended before the
  lock are included.
- **An append vs. a compaction's journal removal.** Every journal **write** and
  every journal **removal** takes `locks/records-tail.lock`: the append (half-line
  repair + `write_all` + `sync_all`) on one side, the compacting side's stamp
  check, content check and `remove_file` on the other. A flushed line therefore
  cannot land between the journal's check and its `remove_file`, which is the one
  interleaving that could delete an entry that was never merged. "Still my
  journal" is a content claim, not just a size claim: the compaction compares the
  journal's stamp **and** the digest of the exact bytes it merged (a size +
  millisecond-mtime pair can be reproduced by a different journal, e.g. after a
  half-line repair followed by a line of the same length in the same
  millisecond). The hold is short on both sides: an append holds it for one
  half-line repair + one `write_all` + `sync_all` (milliseconds), a compaction
  only for one `stat`, one read of the whole journal (at most 1 MiB — the content
  check) and one `remove_file` (never across the canonical rewrite, which is the
  expensive part). So a capture round can wait at most one other append's
  `fsync` per flush — not for a compaction.
  Three consequences worth knowing:
  - a journal a compaction cannot lock is **kept** (`tailKeptBecauseLocked`,
    `records_compact.tail_kept_locked`): the canonical already holds every
    merged entry, the journal is only duplicates, and the next compaction
    removes it. "Cannot lock" includes a lock file that another writer is
    deleting at that instant — Windows reports that `create_new` as
    access-denied rather than "already exists" — so a lock the budget could not
    take is classified as held (`records_compact.tail_kept_denied` counts that
    shape) instead of failing a compaction that has nothing left to lose;
  - a flush that cannot take the lock within its budget
    (`records_tail.lock_timeout`, e.g. a lock file left behind by a hard kill)
    **never writes the journal unlocked** — a line written without the lock can
    be deleted inside a compaction's removal window. It **promotes** the staged
    entries into the canonical instead (`records_promotions`,
    `records_write.promoted`), under `locks/records-compact.lock`: every journal
    removal holds that lock for its whole run, so no removal can be concurrent
    with the write, and this path never removes the journal (a line another
    writer appends after the read stays in the journal and is still merged). The
    price is a full canonical rewrite instead of an append, so a stale lock file
    costs one bounded wait per process plus one rewrite per round until it is
    removed. The promotion waits at most the same short budget for the
    compaction lock (a live compaction holds it for its whole run); if it cannot
    be taken, the flush fails with its entries still staged; the round fails
    before the source watermark is written, so the next round re-captures the
    same bytes and re-stages them;
  - **Appends are additive but not lock-free.** Writing a line is additive; the
    half-line repair before it (`set_len`) and the removal it must not race are
    not. Two *cooperating* writers are now serialised by the same lock; a second
    process writing the journal outside this protocol is still outside the
    contract (capture is single-writer).
- **A reader vs. any writer.** A read samples the stamp of **both** files before
  it reads the first byte and again after the last one, and only accepts the
  result when the two samples are equal — so the merged view is one state the
  ledger had, never "the canonical from before the rewrite plus a journal that is
  already gone". A stamp that moves restarts the read (`records_read.retries`, 8
  attempts, 1 ms apart); if the files never settle the read returns its merge
  under the **older** stamp (`records_read.unstable`), which costs one more
  reload and makes a compaction keep the journal — the safe direction. That merge
  is a best effort (the two files were read at different moments), not one state
  the ledger had, but every entry in it is on disk. One shape escapes the stamp
  altogether: a journal rewritten to the **same length in the same millisecond**.
  That is why "the journal is still the one I merged" also compares the digest of
  the exact bytes merged; cache invalidation has no digest, so such a rewrite can
  keep a cached view alive for one more load (any real stamp move heals it).
- **Append vs. an outside writer.** If a flush finds a stamp moved since its
  load (a CLI compaction, or another process), it reloads the merged ledger
  first and keeps the on-disk mapping for any sha the disk already holds
  (`records_tail.stale_reloads`), instead of overwriting it.
- **Automatic compaction never fails a round.** The journal is already durable,
  so the evidence is complete; a failure is counted (`records_compact.errors`,
  `ledger.records_compact_errors`) and its message surfaces as
  `capture-all`'s `records_compact_error` field.
- **`save_records`** keeps its whole-ledger replacement semantics: it writes the
  canonical and then drops the journal, so a replacement really is the whole
  ledger. It takes the compaction lock *and* the journal lock; a held journal
  lock fails the replacement instead of leaving a journal that would resurrect
  the entries it was asked to drop.

### Lock files left behind by a hard kill

On Windows the capture and derived writers hold open a newly created
lock with delete-on-close. A process exit closes its handles even if a Rust
guard never unwinds. Another open handle can delay deletion. Neither writer
steals a lock by age or by a PID check.

A lock left by an earlier release, a non-Windows writer or a records
journal/compaction operation may survive its owner. Stop scheduled work,
confirm that the owner is gone and keep a recovery copy before removing
only the confirmed abandoned sentinel. If in doubt, leave it in place.

| lock | while it sits there |
|---|---|
| `capture.lock` | every capture / scrub / compact run refuses with `LockHeld` (exit `4`) |
| `derived.lock` | every derived replay refuses; the evidence layer is unaffected |
| `records-compact.lock` | automatic compaction is skipped (`records_compact.skipped_locked`, the journal grows), `compact-records` exits `4` |
| `records-tail.lock` | flushes promote their entries into the canonical after one bounded wait (no journal write; one canonical rewrite per round), compaction keeps the journal (`tailKeptBecauseLocked`); `save_records` retries once, then fails with `LockHeld` (it must drop the journal, so keeping it is not an option) |

None of them loses evidence on its own: the journal and the canonical stay
readable in every case.

## Live full-text cache: schema, publication and runtime

The live cache is a schema-`6` SQLite database compiled from the bundled
amalgamation (SQLite `3.54.1`; the release build sets `LIBSQLITE3_FLAGS` with
`SQLITE_THREADSAFE=1`). Lexical queries run on narrow tables behind additive
secondary indexes (`doc_keys(session_id, message_id)`, `doc_keys(rel_path)`,
`doc_keys(ts|kind|origin|rowid…)`, `conversation_units(session_id|doc_key)`,
plus the OpenCode `session`/`message`/`part` indexes), so a scan is a covering
index range, never a table walk. A rebuild stages into a temporary file,
runs `PRAGMA quick_check`, and publishes either over the legacy `fts.sqlite`
(when no `current.json` pointer exists and no reader holds it) or as an
immutable `fts-g<N>.sqlite` generation plus an atomic `current.json` pointer;
readers open the published generation `query_only`, and `mmap_size` is set
only on AM's own verified non-link `fts*.sqlite` — host databases are never
memory-mapped.

The `agent-memory mcp` server runs warm (`src/mcp_runtime.rs`): the
configuration is cached behind a full file stamp and reloaded atomically when
the stamp moves; `vectors.bin` is parsed once into a resident
`Arc<VectorCache>` served until its stamp changes; query embeddings are
memoized in a bounded LRU; one dedicated `SnapshotWatcher` thread per root
makes an unchanged vault cost a single kernel wait; the `ollama` embed backend
speaks native loopback HTTP/1.1 with keep-alive reuse across queries; and the
KB backend keeps an opt-in warm `kb-ask-worker@1` stdio worker instead of
paying a cold `ask.py` start per query.

The heavy pipelines (`index_all`, `capture_all`, `compact`, `scrub`,
`audit_scan`, `replay`) fan out through `src/parallel.rs`: at most
`min(cores, cap)` workers and results merged in input index order — never
completion order — so every report stays byte-identical to a serial run.
zstd contexts are reused per thread, and the SQLite baseline capture streams
rows in bounded whitelist chunks without materializing the whole document.

The release profile (`[profile.release]` in `Cargo.toml`) is `lto = "fat"`,
`codegen-units = 1`, `strip = "symbols"`, `panic = "unwind"` (`catch_unwind`
in `recall/brief.rs` and `recall/recent_hook.rs` defers cleanup through
unwinding). The CLI binary alone installs `mimalloc` as its global allocator
(the library stays linkable by any host binary); the release gate proves the
`/Brepro` dual-build SHA-256, static CRT and zero GUI DLL imports.

### Live index cache writer lock (`index.lock`)

`agent-memory index` serialises writes to every live-source full-text cache with
`<cache_root>/index.lock`. Acquisition takes a non-blocking OS advisory lock over
the whole file (`LockFileEx` with `LOCKFILE_EXCLUSIVE_LOCK |
LOCKFILE_FAIL_IMMEDIATELY` on Windows, `flock(LOCK_EX | LOCK_NB)` elsewhere) and
writes a structured holder record `{pid, creation_time_100ns}`. A second writer
receives `INDEX_WRITER_BUSY` (`BuildReport.reason`) and touches no cache file.

- A file that is not this structured record — including an operator sentinel such
  as `b"other"` or non-UTF-8 bytes — is never reclaimed automatically; the writer
  stays busy.
- A structured record is reclaimed only after the OS lock is free *and* the
  recorded process is provably gone (or, on Windows, the PID now names a process
  whose creation time differs from the recorded one).
- On normal release, the holder truncates the metadata under the OS lock and
  unlocks without unlinking `index.lock` by path, eliminating inode-split and
  delete-pending races.
- The lock guards writes only. Queries keep their read-only handles and are
  never blocked by an in-flight index run.
- Rebuilds publish an immutable `fts-g<N>.sqlite` generation plus an atomic
  `current.json` pointer when the previous `fts.sqlite` is held by a reader, so a
  reader on one generation and an index writer on the next do not contend for the
  same file name.


## Heavy-job gate (§E, `src/gate.rs`)

`agent-memory gate --job <grounding|verify> --state <file>` decides whether a
**heavy** maintenance job may run now and keeps its deferral bookkeeping. It is
read-only for evidence; the only write is the named state file.

| signal | Win32 call | blocks when |
|---|---|---|
| user idle | `GetLastInputInfo` + `GetTickCount` | idle < `--idle-minutes` (default 10) |
| full-screen app | `SHQueryUserNotificationState` | `QUNS_BUSY` / `QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_PRESENTATION_MODE` |
| power | `GetSystemPowerStatus` | `ACLineStatus == 0` (battery) |

**These calls are resolved at run time, never linked.** `GetLastInputInfo`
(`user32.dll`) and `SHQueryUserNotificationState` (`shell32.dll`) are looked up
with `LoadLibraryW` + `GetProcAddress` — both `kernel32.dll` exports — on first
use and cached for the life of the process, so the release binary has no GUI DLL
in its PE import table (the suite refuses such a binary:
`Assert-AgentMemoryBinaryHardened` in `assets/scripts/agent-memory-common.ps1`).
`GetTickCount` and `GetSystemPowerStatus` are `kernel32` exports and stay
statically linked. A host where the library cannot be loaded, or where the DLL
does not export the symbol, reports the affected signal as `null` with
`detection.<signal>` = `unavailable: user32.dll could not be loaded` /
`unavailable: GetLastInputInfo is not exported by user32.dll` — disclosed and
not blocking, exactly like a failing call.

The report carries `action` (`run` / `run_forced` / `defer`), `blocked`,
`forced`, `reasons[]`, the raw signals (`idleMs`, `fullscreen`,
`notificationState`, `onAcPower`), `detection` (the call behind each signal),
`deferrals` (consecutive blocked rounds including this one), `deferralsBefore`,
`deferredMs`, `maxDeferMs` and `idleRequiredMs`.

- **Deferral ceiling.** A blocked job is deferred to the next round and runs
  unconditionally once the block outlasts `--max-defer-hours` (default 48); the
  block start is kept in the state file.
- **A probe that cannot answer is disclosed, never silent.** A call that cannot be
  resolved or that fails (or a non-Windows host) yields `null` plus a `detection`
  label naming the reason and does **not** block: a broken probe must not starve
  maintenance. Conversely a real "unknown" is never reported as "idle".
- **Light paths are never gated.** Session-start injection, `memory_recent` /
  `memory_search` / `memory_read`, and the 30-minute index refresh (including
  the OpenCode tail observation and the rolling reconciliation) do not call this
  module; `--background` only lowers their priority.
- **Automatic 7-day verification.** `capture_sqlite` gates the automatic
  full-table pass (7-day cycle or the first capture after a crash-adopted
  baseline) and publishes the verdict as `sqlite.verifyGate`; a deferred round
  leaves `lastVerifyAtMs` untouched and records `verify_gate.deferred`. An
  explicit `--verify` is an operator request and is never gated (`verifyGate`
  absent). The deferral block lives in `state/sqlite/<hash32>.gate-verify.json`
  (scheduling state, deletable, rebuilt by normal operation).
- **Test seam.** `AM_GATE_TEST_OBSERVATION` replaces the three probes with fixed
  JSON values for tests; every signal it replaces is labelled
  `test_override: AM_GATE_TEST_OBSERVATION` in `detection`, so a report can
  never pass an injected observation off as a real measurement. Unset in
  production; a malformed value is ignored.
- **Known limits** (documented, not fixable through these APIs): a borderless
  full-screen game is not always reported by `SHQueryUserNotificationState`, and
  gamepad input does not reset the keyboard/mouse idle timer.

## Regression foundation (§G)

Any change to an incremental/skip path must prove "faster but nothing lost".

- **Equivalence oracle.** `agent-memory index-digest` (above) plus
  `tests/regression_matrix{,_archive,_capture}.rs`: every scenario reads one
  frozen input twice (incremental rounds vs a fresh `--rebuild` cache) and
  compares normalised digests; capture scenarios additionally run `--verify`
  and the record-ledger oracle.
- **Cost assertions.** Each scenario also asserts the §A counters stay
  proportional to the change (for example an append round has zero
  `index.full_rescan.*`; a truncation has exactly one
  `index.full_rescan.size_regression`). Since implementation-004b the OpenCode
  round is pinned by `index.opencode_unchanged` (an idle round reads no host
  table), `index.opencode_tail_rows` (an append reads the appended rows) and
  `index.opencode_slice_sessions` / `index.opencode_reconcile_*` (a rotation
  reads one slice, never the corpus). `index.opencode_unprojectable_rows` /
  `_units_removed` pin the emptied-row prune: the row is still in the host, so
  the prune (not the id-set diff) is what removes its units.
- **Known gaps** live in `tests/regression_matrix.rs::KNOWN_GAPS` as constants
  and are asserted to still differ, never silently accepted. The list is empty
  since implementation-004b (the OpenCode in-place edit is now covered by the
  rolling reconcile, and `no_scenario_is_a_known_gap_anymore` pins the closure).
- **Mutation check.** `assets/scripts/mutation-check.ps1` (PS 5.1, UTF-8 BOM)
  creates a throw-away worktree at `-BaseCommit` under `-WorkParent` (default
  `C:\wt\perf2-dispatch\tmp`), overlays the current working tree, applies each
  patch in `tests/mutations/` and asserts the mapped regression test **fails**.
  It first proves the base passes every mapped test, and never touches the main
  working tree. Exit `0` = every mutation caught, `1` = a hole
  (`-KeepWorktree` keeps the worktree for inspection).

  `-BaseCommit` is **required** and must be the batch's parent commit — the
  commit the working tree sits on. The script overlays `git diff HEAD` onto
  that base, so any other base would test a different tree; a hard-coded or
  guessed default is exactly the silent-wrong-base failure this check exists to
  prevent. Per-batch maintenance rule:
  - point `-BaseCommit` at the new parent commit every batch;
  - if the batch changes a region a patch is written against, rewrite that
    patch in the same batch and re-run `mutation-check.ps1`; report the run;
  - a `git apply` failure caused by context drift is never bypassed (no fuzz,
    no skip, no hand-applied hunk) — fix the patch and re-run.

  The overlay is the uncommitted working tree, so the script runs before the
  batch is committed. To check an already committed batch, recreate that state
  in a scratch clone first: `git checkout --detach <parent>` then
  `git checkout <batch-commit> -- .`, and pass `-BaseCommit <parent>`.
  `tests/mutations/*.patch` apply with `git apply` from the suite root on the
  parent commit (`b4d0afe` for this batch; patch `d` pins the carrier
  classification (`decide_jsonl` in `build.rs`), patch `e` the vector reuse
  decision (`build` in `vectors.rs`) and patches `g` / `h` / `i` the OpenCode
  rolling reconcile — `g` turns it append-only, `h` keeps it reading but never
  deletes stale rows, `i` keeps it reading unprojectable rows but never drops
  their units. implementation-004a rewrote the regions behind `d` and `e`;
  implementation-004b added `g` and `h`, and its rework added `i`;
  implementation-005 added `j` (the manifest snapshot is dropped before every
  `manifests()` call, restoring the per-object re-parse), **rewrote `b`** (the
  per-carrier re-parse is only reachable now by also dropping the shared
  snapshot, so the patch carries both hunks), and added the capture-round cost
  assertions (`tests/capture_round_cost.rs`, `tests/archive_manifest_cache.rs`)
  that pin specs 1–4. implementation-006 added `k` (the journal is parsed but
  never merged) and `l` (the journal is removed *before* the canonical write);
  its rework rewrote `l` (the removal now sits inside the journal lock and the
  report carries `tail_kept_because_locked`) and added `m` (the append stops
  taking that lock) and `n` (a merged read accepts its first attempt whatever
  the stamps did). The 006 second rework rewrote `m` — it now restores the
  **degraded** write (a flush that cannot take the journal lock appends to the
  journal without it, inside a compaction's removal window) — and added `o`
  (an automatic compaction drops `locks/records-compact.lock` before its
  rewrite, so two of them can interleave).

  A mutation entry may set `Target = 'lib'` to run a crate unit test
  (`cargo test --release --lib <filter>` instead of `--test <Suite>`). That is
  the only way to pin a defect whose window can only be opened from a
  `#[cfg(test)]` seam — mutation `n` drives the ledger's interleaving hook in
  `src/archive/mod.rs::journal_concurrency_tests`.

  Patch files are pinned to LF checkout (`agent-memory/tests/mutations/*.patch
  text eol=lf` in `.gitattributes`): `git apply` rejects CRLF hunk contexts, so
  a CRLF checkout makes every patch report `corrupt patch`.
- **Cumulative checklist.** [docs/verification/regression-checklist.md](../agent-memory/docs/verification/regression-checklist.md) lists
  every historical P1/P2, every scenario, every mutation and every known gap;
  each batch's verifier ticks it item by item.

## Runtime root layout (created by `init`, temp roots in tests)

```
<root>/archive/objects/<sha[0..2]>/<sha[2..4]>/<sha256>       object, plain encoding
<root>/archive/objects/<sha[0..2]>/<sha[2..4]>/<sha256>.zst   object, zstd encoding (level 3)
<root>/archive/manifests/<seq>-<capture_id>.json          committed manifests (P1-P4)
<root>/archive/staging/                                   in-flight object + snapshot temp files
<root>/state/sources.json    per-source watermark + capture counters + P4 attachment health
<root>/state/records.json    record-sha -> object span dedupe index (canonical)
<root>/state/records.jsonl   append-only journal of that same ledger (implementation-006)
<root>/state/schema.json     archive schema + derived-layer versions
<root>/state/device_id       install-stable device id
<root>/state/sqlite/<hash32>.obs.zst   P3 last observation (collector state)
<root>/state/sqlite/<hash32>.gate-verify.json  §E verification gate bookkeeping (deletable, rebuilt)
<root>/state/capture-all.json  capture-all driver skip ledger (deletable; rebuilt by a full rescan)
<root>/state/scrub.json      P5 scrub ledger (last run + current corruption)
<root>/derived/state.json    P5 parser-generation checkpoint index
<root>/derived/generations/g<N>/sources/<key>.json   per-source derived artifact
<root>/derived/generations/g<N>/retrieval/index.json identity + access + artifact hashes
<root>/derived/generations/g<N>/retrieval/units.bin compact unit table (hashes, types, turns, access)
<root>/derived/generations/g<N>/retrieval/vectors.bin int4 unit vectors (P3 embedding only)
<root>/derived/tmp/          replay scratch (removed after each run)
<root>/locks/capture.lock    single-writer capture/scrub lock
<root>/locks/derived.lock    single-writer derived replay lock
<root>/locks/records-compact.lock  single compactor (merged read + canonical write + journal removal)
<root>/locks/records-tail.lock     one journal writer at a time (append vs. journal removal)
<root>/logs/
```

A manifest records capture facts only: the object range it covers
(`sourceOffset`, `rangeStart`), `captureReason` (`initial|append|
forced_recapture|baseline|delta|attachment`), `generation`, the source
fingerprint, each record's offset inside both the object and the source file,
reference-level access tags, and (SQLite) the `captureSeq` / `baselineGeneration`
/ `schemaFingerprint` / `snapshotReason` facts plus — for a baseline — the
`baselineSchema` / `baselineDigest` / `baselineBytes` / `baselineChunks[]` /
`baselineColumns` / `baselineDdl` / `baselineWatermarks` chunk facts, and for a
delta the `deltaSchema` tag and `verifyCorrection` flag. P4 adds
`attachments[]`: the verbatim `ContentRef`, the materialization mode, the
normalized path (file targets), media type, the explicit status, the object
content address, bytes (archived and observed), frozen access tags, dedupe flag
and the applied limit. `state/sources.json` holds the current watermark plus
the last attachment run's health; generation and attachment history are derived
from the manifests (`Archive::source_captures` and `Archive::attachment_entries`),
never duplicated in state. Attachment manifests use `source.kind = "attachment"`,
are excluded from the watermarked capture history, and are reported by the
attachment coverage block instead.

## Atomicity contract

1. Objects are staged, hashed, renamed into the content-addressed store, then
   read back and re-verified against their content address (incremental path).
   A compressed encoding is additionally decode-verified from the staging file
   before it is renamed (S2.5); the manifest commit order is unchanged.
2. The manifest commit (`archive/manifests/`) is the commit point.
3. Only then do the record index and the per-source watermark advance.

A crash before step 2 leaves orphan objects (reported by `reconcile`, never
auto-deleted) and an untouched watermark; re-running capture recovers by
adopting the already-landed object (same content address, no duplicate).

Inside a `capture-all` round steps 3 and the watermark are staged in memory and
written once at the end (records first, then `state/sources.json`; see "Capture
round" above), so a crash mid-round leaves committed manifests without ledger
entries **and** without an advanced watermark: the next round re-captures the
same bytes instead of skipping them. A single-source `capture` still writes
both after every file, exactly as before.

For SQLite the order is: baseline chunk / delta object → read-back verification
→ manifest commit → record index → observation state → source watermark. A
crash between the manifest commit and the state write is detected on the next
run (the manifest already occupies the next `captureSeq`) and the committed
unit is adopted (`change=recovered_after_crash`) instead of being written a
second time — baselines from manifest facts (chunk list, watermarks), deltas by
recomputing the observation and comparing it with the committed lines.

For attachments the order is: resolve the reference (read-only) → stream the
bytes into a content-addressed object (limit enforced while writing) → stream the
stored object again to re-verify its hash → manifest commit (the mapping is the
commit point) → last-run health state. A rejected reference still commits a
manifest entry with its explicit status and no object, so the outcome is
evidence, not a log line. A crash before the commit leaves at most an orphan
object (reported, never auto-deleted) and no mapping.

For interrupted jobs see [writer locks](#lock-files-left-behind-by-a-hard-kill).
A busy lock does not certify that a capture completed. Check the ledger
and the outcome for each source before relying on its freshness.

## Access model (fail-closed)

This is one trusted user's evidence store. An authorized archive writer
can replace a manifest. A digest detects byte changes but does not identify
that writer. A client on the local MCP connection can select a domain for
each request. Keep writers, clients and their inputs under the same trust
boundary. Use separate accounts, roots and processes for other users.

Raw archives, derived mirrors and backups can contain pasted keys, private
messages and identifying metadata. Search redaction does not rewrite those
bytes. Keep them in private, access-controlled storage. Enabling capture
requires separate permission. If a credential was exposed, revoke or rotate
it at the issuer. Pausing capture or disabling an index cannot undo disclosure.

A record read must match a committed capture, record digest, carrier and
byte span. Both the record and the backing object must allow the requested
domain, including the context returned around the target. If replicas of
one carrier cannot be separated safely, archive fallback omits that carrier.

Every object/record reference carries access tags frozen at capture time. A
read handle is bound to one domain; a reference is visible to the domain only
if ALL committed references to the same content include it (strictest
intersection). Empty (missing) access mappings and unreferenced objects deny
every domain. Handles are never shared across domains. P4 attachment entries
carry their own access tags: readback first checks the entry's tags, then the
strictest intersection over every reference to the shared object, so a
content-addressed dedupe hit across two domains is readable by neither. An empty
requesting domain is denied even before the lookup.

The decision is evaluated against the committed-manifest snapshot (see
"Committed-manifest snapshot and object access index" above) on **every** read,
so it follows the manifests on disk: a manifest appended by another process
narrows access immediately, and a rewritten manifest is re-read instead of
served from a stale cache. The snapshot is a parse cache, never a decision
cache.

## Format-generation support matrix (P0 contract)

| Provider | Generation | Supported |
|---|---|---|
| codex | rollout `*.jsonl` (current default) | yes |
| codex | rollout `*.jsonl.zst` (zstd single frame) | yes |
| claude | `projects/**/*.jsonl` (current default) | yes |
| claude | injected (system-reminder / task-notification …) | yes (flagged, original kept) |
| claude | sidecar `tool-results/` ContentRef semantics | yes (model-level; referenced objects archived by `src/attachment.rs`, P4) |
| claude | compact boundary events | yes (EventKind::Compaction) |
| opencode | legacy JSON storage | yes |
| opencode | SQLite V1 (`session`/`message`/`part`) | yes |
| opencode | SQLite V2 (`session_v2`/`session_message`, current default) | yes |

The same list is exposed programmatically via `agent_memory::format_support_matrix()`
and asserted by `tests/p0_formats.rs`.
