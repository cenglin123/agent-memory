# Changelog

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
