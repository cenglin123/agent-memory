1. **CLOSED · TCF lookback geometry.** The fixture computes `raw_end` from the generated line using the same UTF-8 rounding helper as production. It asserts `raw_end == WINDOW_BYTES` and measures the separator against `raw_end - 512`. In the comma case, replacing the ASCII suffix with repeated `码` moves the rounded boundary from 16,384 to 16,382 and the first lookback byte from 15,872 to 15,870. The first assertion catches that shift. Production splitter · Fixture assertions

2. **CLOSED · Mutation documentation.** Plan item 6 and the CHANGELOG both identify the comma case and record the resulting offsets. Both attribute the directly observed stride-floor failure to the complete-token assertion for `TokenLines::try_build`. That assertion precedes the fallback call. Restoring the stride floor starts the next window at the comma, leaving `1,234` split across windows for both consumers because they share the splitter. The documents describe the fallback failure as a consequence of that logic and explicitly say its assertion was never separately executed under the mutation. The comment above `let mut pos` matches the overlap-bounded pullback and `pos + 1` forward-progress floor. Plan item 6 · CHANGELOG · Window advance · Assertion order

**Previously closed items**

- **CLOSED · Archive.** Phase 3 checks the budget before any early `continue`, checks the clock immediately before semantic scoring, and accounts for expiry at the chunk tail even if the final decode fails. The last-unit fixture selects B’s object by set difference and asserts that A’s hit survives, B counts as corrupt, and the budget reports `BUDGET_TIME`. The corrupt-only fixture separately asserts `DB_CORRUPT` and `BUDGET_TIME` in the budget detail. Phase-3 entry · Pre-scoring check · Chunk tail · Last-unit fixture · Corrupt-only fixture
- **CLOSED · SQLite watermark.** The compatibility writer strips `db_header` and `shm_header` from the root. The schema-5 fixture checks exact JSON equality and independently checks field absence at the root and within the stamps. Root strip · Fixture assertions
- **CLOSED · AVX2.** The production dispatch branches write `DOT_BACKEND_SELECTED`, and the test checks the recorded selection via `dot_dispatch_backend()`. Production dispatch · Test

**Frozen contracts.** Against `HEAD`, `carrier.rs` and `contract.rs` have no diff, and the contract versions remain `4` and `1`. The Archive manifest format and schema-5-and-below watermark shapes are preserved. The reviewed paths retain read-only host access and the restore target guard. The release script retains static CRT, `/Brepro`, and dual-build SHA-256 comparison. The working-tree diff separately adds `libsqlite3Flags` to the release `build-manifest.json` metadata. Contract versions · Archive manifest · Watermark compatibility writer · Read-only SQLite opener · Restore guard · Release flags · Dual-build comparison · Release metadata

## Overall Audit Verdict

PASS

The remaining documentation issue is closed. The recorded comma-case offsets match the fixture, and the stride-floor evidence distinguishes the observed index failure from the fallback failure inferred from shared code. The previously closed checks still hold on source inspection. No files were modified and no builds, tests, or mutations were run.

- No remaining audit follow-ups.