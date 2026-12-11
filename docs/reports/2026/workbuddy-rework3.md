# WorkBuddy rework 3 (`AM-WB-REWORK-3-20261206`)

Audit target: `df5c9d8` (base `f813f51`), third-round verdict `FAIL` with one
remaining blocker: legacy refs without `record_offset`/`record_len` still
scanned the whole file when context was requested. Carrier reads and identity
were already closed.

## 4-line summary

1. Legacy WorkBuddy refs now use the same 8 MiB cumulative scan budget and `max_bytes` retention as positioned refs, for both preceding and following context.
2. If the target cannot be reached within the budget, readback returns `REF_LEGACY_UNBOUNDED` and tells the caller to rebuild the index; it never falls back to a whole-file scan.
3. If the target is reached but context exceeds the budget, the target/partial context is returned with `truncated` (`context_truncated`), and oversized following lines are not fully read.
4. Counterexamples cover an old ref behind a 9 MiB prefix (`REF_LEGACY_UNBOUNDED`), an old ref followed by a 9 MiB line (`truncated`), and a counting-reader unit test asserting the 8 MiB read ceiling.

## Implementation

- `agent-memory/src/recall/contract.rs`: adds `REF_LEGACY_UNBOUNDED` to the
  error-code table, `IS_ERROR_CODES` and exit-code mapping.
- `agent-memory/src/recall/read.rs`
  - `scan_workbuddy_sequential` counts cumulative scan bytes whenever context
    is requested. The line reader is capped by the remaining budget and does
    not drain an oversized remainder; a missed target returns
    `REF_LEGACY_UNBOUNDED`; a reached target with an over-budget context
    returns partial segments with `truncated`.
  - A counting-reader unit test keeps a shared byte counter and asserts the
    sequential read stays at or below the 8 MiB context budget plus one line
    allowance.
- `agent-memory/tests/recall_workbuddy.rs`: adds the two legacy-ref
  counterexamples and strips `record_offset`/`record_len` from refs produced
  by a real search.
- `docs/recall.md` and `workbuddy-provider.md` document the legacy-ref rule and
  the new code.

## Verification

Run from `agent-memory/`:

```text
cargo test --offline --test recall_workbuddy       21 passed
cargo test --offline --lib recall::providers::workbuddy
                                                   9 passed
cargo test --offline --lib recall::read::workbuddy_budget_tests
                                                   1 passed
cargo test --offline --lib recall::recent::tests::workbuddy_candidate_rejects_a_root_outside_link
                                                   1 passed
cargo test --offline --test recall_contract        14 passed
cargo test --offline --test recall_boundary         7 passed
cargo test --offline --tests                       all binaries passed
cargo test --offline --no-fail-fast --features test-hooks
                                                   all suites passed
cargo clippy --offline --all-targets               finished; no new WorkBuddy warnings
```

## Notes

- `REF_LEGACY_UNBOUNDED` is additive; `contract_version` remains `4`.
- Positioned refs continue to read only their bounded target region; the new
  rule affects only refs produced before byte positions were added.
- No version bump, release, install or live `recall.json` change.
