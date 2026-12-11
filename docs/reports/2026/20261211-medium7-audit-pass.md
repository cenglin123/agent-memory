1. **CLOSED — Plain non-batch short read.** `read_record` counts bytes actually read and returns `ArchiveError::Corrupt` when `filled < len`. For the original record `a\x00` with the carrier truncated after `a`, the first read sets `filled = 1` and the next read reaches EOF. The guard returns `read 1 of 2` before the zero-padded buffer can reach hash verification. archive/mod.rs:4046

2. **CLOSED — Deleted helper referenced by library tests.** Commit `36c5860` removes all three tests that called `decompress_all_bounded`. A commit-wide search of Rust source found zero remaining references. Production full-object reads still enforce the decoded-size limit for Plain and Zstd. zstd_pool.rs:310 · archive/mod.rs:2347

The prior safeguards remain in place:

- Access is checked before carrier I/O. The SQLite batch flag comes from capture metadata independently of storage encoding. Batch reads unwrap storage encoding before applying the app-zstd window. Non-batch Plain seeks directly and non-batch Zstd streams through the window. archive/snapshot.rs:828 · archive/mod.rs:3990
- Cache admission decodes against the remaining budget and clears the cache at most once before retrying. Window arithmetic is bounded, search uses the shared decode ceiling, and JSONL capture borrows the committed span from the chunk. recall/read.rs:3999 · zstd_pool.rs:234 · recall/providers/archive.rs:1221 · capture_jsonl.rs:544
- The slice wrapper is gated by `#[cfg(test)]` and has two test call sites. Both production paths call `decompress_skip_take_from`. zstd_pool.rs:191 · zstd_pool.rs:297 · archive/mod.rs:4025

The round-5 handoff reports formatting exit code `0` and 600 library tests passed for `36c5860`. This read-only audit independently confirmed both source fixes and the prior safeguards. Compilation, formatting, and test status rely on the handoff report because this audit ran no builds or tests and made no file changes.

AUDIT: PASS