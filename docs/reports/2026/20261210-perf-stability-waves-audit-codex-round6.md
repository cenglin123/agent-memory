### 1. Archive deadline and corruption — CHANGES_REQUIRED

The hook is correctly placed after the phase-3 entry checks and immediately before the bounded object read. A corrupt read then takes the early `continue`. If that read belongs to the final unit and the deadline expires there, the chunk-tail check is the only remaining check that can record the stop. Phase-3 entry · Decode hook and corrupt branch · Chunk-tail accounting

The fixture asserts `BUDGET_TIME`, `truncated: true`, and a hit containing the shared needle. It omits the requested `status.code == DB_CORRUPT` assertion. With A’s hit emitted, `counters.searched` is positive, so the current status selection skips `DB_CORRUPT` and returns `BUDGET_TIME`. As a concrete failure scenario, if B’s corrupt read were misclassified as missing, the same early `continue` would leave all current assertions passing. The mtime sort also leaves object selection ambiguous on a filesystem where A and B receive the same timestamp. Fixture object selection · Assertions · Status selection

### 2. TCF first lookback byte — CHANGES_REQUIRED

Both consumers check the complete token and reject the listed fragments. The `7| ms` case is covered, and the snapped-space fixture places its space at the first lookback byte. The snapped-comma fixture places the comma at byte `15872`, but its nine-byte body ends at byte `15878`. With the three-byte `码` suffix, `16384` falls inside a character and rounds down to `16382`. The actual lookback starts at `15870`, so the comma is two bytes inside it. The test pins the body offset while leaving the rounded lookback offset unchecked. A regression that skips only the first lookback byte could strand an exact-boundary `1,234` while this comma fixture still passes. Splitter and UTF-8 rounding · Fixtures and both consumers

### 3. Documentation reconciliation — CHANGES_REQUIRED

The TCF stride comment matches the implementation. The KB reader code sets the cancellation flag, uses a no-op blocked-read cancellation function off Windows, and detaches an unfinished reader after the bounded wait. A Unix descendant holding the pipe open can therefore leave the reader blocked as the caller returns. The plan and changelog still claim first-lookback-byte coverage for both separators, which the comma fixture does not establish. Their Archive entries also present fail-loud and final-unit budget coverage together without recording that the final-unit test leaves the corruption outcome unasserted. TCF stride comment · KB grace-period comment · KB reader cleanup · Plan checklist · Changelog

### Frozen contracts

The working-tree comparison against `HEAD` shows no diff in `carrier.rs` or `contract.rs`. The source retains `CONTRACT_VERSION=4`, `KB_CONTRACT_VERSION=1`, archive manifest `@1`, and the schema-5-and-below watermark shape. The host-open, restore, and build implementations have diffs. The reviewed paths still open host SQLite read-only, guard the restore target before writing, and retain static CRT, `/Brepro`, and the default dual-build SHA-256 comparison. Recall version · KB version · Archive manifest · Legacy watermark serialization · Host SQLite open · Restore guard · Build flags · Dual-build comparison

## Overall Audit Verdict

FAIL — BLOCKING ISSUES FOUND

The Archive fixture leaves the corruption outcome unverified, the TCF comma fixture misses the exact first-lookback-byte geometry, and the plan and changelog overstate fixture coverage. This verdict is based on source reading. No files were changed and no builds, tests, or mutation runs were performed.

1. **Archive.** Select B’s object by its captured identity and assert that the emitted hit belongs to A. Resolve the status requirement explicitly. If mixed-result status precedence is intentional, assert the corruption detail in this fixture and verify `DB_CORRUPT` separately in a corrupt-only fixture.
2. **TCF.** Align the comma fixture’s suffix so the rounded `raw_end` is `16384`. Assert `separator_offset == rounded_raw_end - overlap` for both snapped cases, then rerun the stride-floor mutation against both consumers.
3. **Docs.** Reconcile the plan and changelog with the exact assertions and mutation results.