### 1. Archive — CLOSED

The mixed fixture selects B’s object by `after_b − after_a`, requires exactly one new object, and tampers with that object. It requires exactly one hit containing `alpha` and `corrupt_objects >= 1`. Equal capture timestamps cannot change which object is tampered with, and misclassifying B’s read as `Missing` fails the corruption assertion. Object selection · Mixed-result assertions

The provider selects `DB_CORRUPT` when no record was searched and corruption was observed. With A searched and a time stop recorded, it selects `BUDGET_TIME`. The corrupt-only fixture directly pins `status.code == DB_CORRUPT` and independently requires the time stop in `detail.budget`. The mixed fixture documents its top-level status precedence and asserts the nested budget reason. Provider precedence · Corrupt-only assertions

### 2. TCF — CHANGES_REQUIRED

Both fixtures now have the correct geometry. The ASCII suffix puts the rounded `raw_end` at byte `16384`, and the comma and space sit at byte `15872`. Both consumers use the same splitter and require the complete token. Restoring the stride floor would start the next window at the separator, stranding `1,234` across the two windows. Both consumers depend on recovering that token, although the index assertion runs first and would stop the fixture before the fallback assertion executes. Splitter · Window advance · Consumer assertions

The geometry assertion still compares the separator offset with the nominal `WINDOW_BYTES - 512`. It never computes the rounded `raw_end`. If the comma case’s suffix changes back to `码`, `raw_end` returns to `16382` and the separator moves two bytes inside the actual lookback, while the geometry assertion still passes. That is the round-six failure scenario the assertion was meant to catch. Fixture construction and geometry assertion

### 3. Documentation — CHANGES_REQUIRED

The Archive plan and changelog correctly distinguish the mixed fixture’s corruption detail from the corrupt-only `DB_CORRUPT` pin. The TCF stride comment matches the implementation. The KB grace-period and `finish_reader` docs capture the relevant behavior. The flag is set, blocked-read cancellation is a no-op off Windows, and a reader that remains unfinished after the bounded wait is detached. Archive checklist · Changelog · TCF stride comment · KB grace period · KB cleanup

The TCF changelog says the assertion checks `separator_offset == raw_end - overlap`. The fixture checks against the nominal window size, so the UTF-8 rounding regression above can pass that assertion. The plan shows the literal expression correctly, but its claim that the assertion pins the first lookback byte depends on the suffix staying ASCII. Plan checklist · TCF changelog · Actual assertion

### Frozen contracts

`carrier.rs` and `contract.rs` have no working-tree diff against `HEAD`. `CONTRACT_VERSION=4`, `KB_CONTRACT_VERSION=1`, and the archive manifest format `agent-memory/manifest@1` are retained. The reviewed implementation still strips schema-6 keys on schema-5-and-below watermark writes, opens host SQLite read-only, guards restore targets and rechecks their identity before writing, and retains static CRT, `/Brepro`, and the default dual-build SHA-256 comparison. The watermark, restore, and release implementations have diffs. This confirmation concerns the frozen behavior, including the **archive** manifest format. The separate distribution build manifest gained `libsqlite3Flags`. Contract versions · KB version · Archive manifest · Watermark store · Host open · Restore guard · Build flags · Distribution manifest · Dual-build comparison

## Overall Audit Verdict

FAIL — BLOCKING ISSUES FOUND

The Archive follow-up is closed, and the TCF inputs currently exercise the intended first lookback byte. The remaining blocker is that the TCF assertion can pass when UTF-8 rounding moves the actual lookback boundary, leaving the changelog’s claim stronger than the assertion. This was a read-only source audit. No files were changed, and no builds, tests, or mutation runs were performed.

1. Compute `raw_end` from the generated line with the production rounding helper. Assert that it equals `WINDOW_BYTES` and that both separators sit at `raw_end - overlap`.
2. Align the plan and changelog with the resulting assertions and the recorded mutation evidence.