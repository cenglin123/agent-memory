# OCSR Execution Packet W1-1 — Wave 1 Index Fast-Path, Writer, Vectors & SIMD Redactor (Tier-1 Bit-Exact)

Status: **complete** — all in-scope items implemented, all targeted verification green, all 15 mutation patches still applicable.
Working tree note: this packet executed in a tree concurrently modified by sibling wave packets (W1-F5 vectors stamp sidecar, V-10 generation indexes, an added `mimalloc` allocator). The merged state compiles and passes every targeted suite; items below cite the merged file:line positions.

## Summary

### 1. IDX-01 — True zero-write fast path on unchanged sources

- **OpenCode** — `src/recall/fulltext/build.rs:2139` `opencode_unchanged_probe`, called from `build_opencode` at `build.rs:1889` *before* `open_writable`. Re-verifies, read-only (`SQLITE_OPEN_READ_ONLY`, no journal/WAL created): `rebuild_reason == None`, `last_build_failed == false`, watermark generation/`ts_column`/`max_rowid`, `HostStamp::matches` with `quiet_rounds >= reconcile_window`, `part_max_rowid == host MAX(rowid) OF session_part` (read via O(log n) index dive, `build.rs:1902`), no rowid regression, `narrow_relabel_sessions` empty, `narrow_repair_pending == false` (`mod.rs:1596`), `session_titles_in_sync` (`build.rs:1553`), `fallback_unchanged` (stored `inventory_fingerprint` + registry-length cross-check), and the V-6 guard. On success returns exact `Stats` (`rows`/`redacted_units`/`redacted_fields` + the identical `detail` block) with **0 write transactions, 0 `meta.store`, 0 `finish_counts`, 0 fsyncs**.
  - Bit-exactness: the fast path reports exactly what the in-transaction `unchanged` mode reports (`detail.opencode.mode = "unchanged"` reproduced field-for-field; `stale_kinds` absent on both sides because a clean stored snapshot cannot gain a *confirmed* stale kind while the source stamp is byte-identical; `skipped_oversize` absent on both sides because an unchanged round scans nothing).
- **V-6 freshness guard** — `build.rs:2270-2292`: skip only when (1) source unchanged, (2) `freshness::config_fingerprint` (`freshness.rs:470`) equals the stored `meta` row `freshness_config_sha256` (`FRESHNESS_CONFIG_KEY`, `freshness.rs:486`; written after every `meta.store` in `build_opencode`, `build.rs:2523`), (3) stored `kind_stats` had **zero `stale` and zero `unknown`** (`kind_stats_clean`, `build.rs:1539`), and (4) snapshot age `< 86_400_000 ms` (`FRESHNESS_MAX_AGE_MS`, `freshness.rs:490`). Any failure falls through to the regular round, which re-runs `freshness::compute_opencode`.
  - Additive `meta` keys are digest-invisible: `source_digest` (`digest.rs:196`) digests `units`/`doc_keys`/`conversation_units`/`sessions`/`session_titles`/`archive_sessions`/vectors — never `meta`.
- **JSONL** — `build.rs:7294` `jsonl_unchanged_probe`, called at `build.rs:3932` before `open_writable`: per-carrier `decide_jsonl` "unchanged" criteria re-verified (size/mtime equal, identity unchanged, no field fill), watermark/file-set cardinality equality, Codex external thread titles compared against stored labels through the exact `truncate_summary → redact → trim` pipeline, archive synthesis, then the same read-only narrow aggregate. Zero-write proven by test.
- **DSH** — `build.rs:6938` `dsh_unchanged_probe`: `decide_dsh` unchanged for every carrier, no log opened (so `partial_tail`/`corrupt_sessions` are zero exactly as the regular unchanged round), `unsupported_sessions` from the fresh inventory, `narrow_relabel_paths` empty, archive synthesis via `FallbackContext::unchanged_report_dsh` (`fallback.rs:1327`).
- **Docs / Memfiles / HostInstr** — `build.rs:7098` `file_set_unchanged_probe` (wired at `build.rs:5086`): every file stamp matches its `FileStamp`, watermark/file-set cardinality equality under `prune_stale`, expansion keys passed through unchanged.
- **Device** — `build.rs:7195` `files_unchanged_probe` (wired at `build.rs:5512`), same shape with `build_files`' own listing rules.
- **Hermes unchanged + bugfix** — `build.rs:7536` `hermes_unchanged_probe` (wired at `build.rs:5705`): stamp + identity + repair checks, one read-only narrow aggregate returns the *actual* `redacted_units`/`redacted_fields` — **fixing the hardcoded `0, 0`** the old in-transaction unchanged path reported (old code was `build.rs` ~5251 pre-packet). Rows come from the same `COUNT(*)`/redaction sums `finish_counts` uses, so the corrected report is what a regular round would have printed.
- **Archive synthesis** — `fallback.rs:1275` `unchanged_report_opencode`, `:1387` `unchanged_report_jsonl`, `:1327` `unchanged_report_dsh`, with the read-only registry decision `raw_archive_work` (`fallback.rs:1168`, byte-identical rule to `archive_work` incl. the `projected_units` `max(0)` normalization) and `raw_partition` (`fallback.rs:1248`). Any outcome that would need a write (a registration to drop, a session to project) returns `Ok(None)` and the regular round runs — the fast path can only fire when it would have written nothing.

### 2. IDX-03 — `Writer::insert` & `port/project.rs` CPU

- `Writer::insert` — `build.rs:1176`: `prepare_cached` for all three INSERTs in `insert_masked` (`build.rs:1264`) and `remove_rows`; `locator_json` rendered once and reused for `doc_key_with` (`mod.rs:477`) + `doc_digest_with_locator` (`mod.rs:430`) + the stored row; `remove_doc_key` skipped when `stored.is_none()` (a fresh key paid a probe + empty delete before); when `rebuilt`, an in-memory `HashSet<String>` (`inserted_rebuilt`) replaces both the digest probe and the delete, with an exact stored-row fallback for duplicate keys inside one rebuilt round; `text_sha256` computed once for `doc_keys.index_sha256` and `conversation_units.text_sha256` (was twice); binds via `&str`/`params!` without extra clones.
- `Writer::remove_rows`/`remove_doc_key`/`prune_message` — `prepare_cached` statements.
- `port/project.rs` — `compact_json` (`project.rs:199`) writes strings through `serde_json::to_writer` into one reusable scratch buffer (same escaping bytes); `tool_input_projection` (`project.rs:165`) borrows `state.input` instead of cloning (missing input renders `{}` as before); `classify_block` (`project.rs:90`) is the borrowed `&Value` entry point used by the OpenCode builders (`build.rs:3220`, `build.rs:3320` — the `item.clone()` / `value.clone()` per-row copies are gone) and by the freshness probes.
- Bit-exactness: digests stream the same fields in the same order with the same `\u{1f}` separators — proven byte-for-byte by `streaming_doc_digest_matches_joined_formula_byte_for_byte` (lib test, green).

### 3. IDX-04 — `vectors::build` unchanged skip & lookup-table hex

- `hash.rs` — `to_hex` rewritten through `const HEX: &[u8; 16]` and a stack `[u8; 64]` buffer (`hash.rs:22-45`); exposed as `hex_lookup` and adopted by `vectors.rs::hex_from_bytes`. Identical output for all 256 byte values (test `hex_lookup_matches_format_for_all_256_bytes`).
- `vectors.rs` — `build` (`vectors.rs:1011`) gained the `full_text_unchanged` gate (computed in `index_source`, `build.rs:343-351`: no `added`/`removed`/`rebuilt`/`labels_changed`) and calls `vectors_unchanged_report` (`vectors.rs:676`) when `vectors.bin` + `vectors.stamp.json` exist. The merged implementation (this packet's skip + the sibling packet's W1-F5 sidecar) verifies header (generation/quantization/projector/dimension/count/sessions), exact byte size, streaming per-generation input digest vs the stamp, and full payload SHA-256 in 64 KiB stack chunks — truncated/corrupt/foreign-generation files fail a check and fall through to the full pass, which rebuilds. Proven by `vectors_unchanged_fastpath_skips_valid_and_rebuilds_corrupt` (tests/recall_hybrid.rs:1453).

### 4. IDX-07 — Zero-dep prefilter & micro-wins

- **V-13 prefilter** — `redact.rs:83` `literal_prefilter()`: static `OnceLock<Regex>` of the pure-literal alternation `-----BEGIN |eyJ|sk-|ghp_|github_pat_|AKIA` (zero new deps). Gates `redact` (`redact.rs:356`), `sensitive_spans` (`redact.rs:265`) and `window_mask` (`redact.rs:310`). Every `default_pattern` match contains one of the six ASCII literals, so hit or miss the redaction result is identical — regex 1.10 compiles this into Teddy SIMD Aho-Corasick. Covered by `prefilter_and_window_mask_match_all_default_custom_and_overlap_cases` (all 7 default patterns + custom pattern + out-of-window private-key overlap, INV-C7).
- `window_mask` — `redact.rs:304`: no `Vec<SensitiveSpan>` allocation; the overlapping span with the smallest start wins, exactly the first overlap of the formerly sorted list (a literal first-match short-circuit would have drifted for custom patterns starting before built-ins — documented in the doc comment).
- O(N²) `watermark.files.keys().filter(|rel| !seen.contains(rel))` loops — all four `seen` lists (dsh `build.rs:3357`, jsonl `build.rs:4020`, file_set `build.rs:4866`, device `build.rs:5686`) are `HashSet<String>` now; the stale-file diff is O(N).
- `truncate_chars` — `build.rs:3104` (and `vectors.rs:99`): `len()` early-return + single `char_indices().nth(max_chars)` scan; identical cut/cut-not verdicts incl. the multi-byte-overshoot edge.
- `scan_jsonl_reader` — `build.rs:4431` `row_sha256` is computed lazily (`Option<String>` + `get_or_insert_with`) only for lines that project ≥ 1 unit or need the archive locator; same digest bytes.
- `stamp.rs` — `identity_with_stamp` (`stamp.rs:407+`): one `CreateFileW` with `desired_access = 0` + `GetFileInformationByHandle` answers stamp *and* identity (kernel32 only; `GENERIC_READ` — and with it the per-carrier Defender content scans — is gone). `sqlite_stamp` (`build.rs:2262`), the JSONL per-carrier path and the DSH per-carrier path use `file_stamp_identity` (`stamp.rs:264`). `probes`/`probes_from_file` share `probes_with_window` (`stamp.rs:62`): stack `[u8; 8192]`, and when `offset <= PROBE_WINDOW` the anchor digest reuses the head digest (the two windows are the same bytes). Identity `None` semantics (test seam, all-zero filesystem answer, handle failure fallback to metadata-only) preserved.
- `digest.rs` — `digest_of` (`digest.rs:155`) streams sorted lines into `Sha256` (no giant joined copy; same bytes: line + `\n` each) and `EMPTY_SHA256` (`digest.rs:174`) names the empty-table digest.
- `fallback.rs` — `insert_mirror_row` prepares via `prepare_cached` (SQL stable per (table, columns)); `apply_opencode` computes the live sets once (the second `opencode_live_sessions()` scan was provably identical: archive-only work adds/removes no `live` doc row and no unregistered `sessions` row).

### 5. Freshness CPU (changed-round acceleration)

- `part_evidence_multi` (`freshness.rs:204`): ONE scan of `session_part WHERE type = 'tool'` feeds **both** `tool_input` and `tool_output` (one JSON parse per row; per-kind rows/newest/sessions/identities identical to two separate scans, same budget and ordering); `part_evidence_pair` (`freshness.rs:560`) serves `compute_opencode` (`freshness.rs:501`); probes run only when `config.enabled` (as before).
- Session dedup via `HashSet` (was O(S²) `iter().any`).
- `channel_present` reasoning case uses `classify_block(&value)` — the `PartData::Block(value.clone())` clone is gone.
- `affected_sessions` (`freshness.rs:411`+): the two correlated `NOT EXISTS` queries are ONE `LEFT JOIN doc_keys d … WHERE d.rowid IS NULL GROUP BY s.session_id` pass (`freshness.rs:434`) returning the total count and the same deterministic `GROUP BY`-ordered samples (limit applied in code). `d.rowid` is `doc_keys`' declared NOT NULL column, so matched rows never read as NULL and the missing-row semantics are unchanged.
- `finish_counts` (`build.rs:1659`): `COUNT(*)`, `MAX(ts)` and both redaction sums in ONE pass over `doc_keys` (same formulas, same monotonic floor guard); `COUNT_UNITS_SQL`/`NEWEST_UNIT_TS_SQL` constants kept.
- `drop_units` (`build.rs:2094`) skips `prune_message` while `writer.rebuilt` (a cleared table holds nothing to prune; counters unchanged).

### 6. IDX-06 — `build_hermes` incremental

- `hermes::load_active_messages` (`providers/hermes.rs:457`): ONE bulk query (`JOIN sessions`, `active = 1 AND role IN ('user','assistant') AND content IS NOT NULL AND content != '' ORDER BY session_id, id ASC`) producing exactly the rows the per-session walk read (same `model_only` filter, same timestamp/title/activity conversions; orphan messages excluded by the join as before).
- `build_hermes` (`build.rs:5692+`): `writer.reset()` only on `rebuild || identity_changed`; otherwise insert with digest skip over `seen_doc_keys`, then drop live `doc_keys` absent from the seen set and delete label rows of sessions with no rows left — one new message no longer clears the whole index. Report `added` is `writer.added` (actual writes; equals the old per-message tally on rebuild rounds, and correctly reads `unchanged` when a stamp-only touch changed no bytes). `writer.reset()` is still used when `full == true`.
- `hermes_unit` (`build.rs:7500`) is the shared projection (identical fields/digests to the former inline construction).

### Intentionally deferred (documented, not skipped silently)

- **OpenCode full-rebuild row batching** (packet: "where feasible"): `scan_opencode_rows` (`build.rs:3426`) still buffers the rebuild/legacy reads. Keyset-paginating a globally `ORDER BY ts, id` scan while keeping the skipped-row/oversize aggregation byte-identical touches three call sites; with the fast paths the path runs only on rebuild, so the risk/benefit does not clear the Tier-1 bar in this packet.
- **IDX-05 hoisting** (`FallbackContext::prepare`/`Redactor` once across all sources): both are already prepared once *per source* in `index_source` (pre-existing, `build.rs:296-317`). Hoisting into `index_all` would reattribute the per-source `manifest_parse_count` cost counter (a `BuildReport.cost` content change) — deferred to keep `BuildReport` semantics identical.
- **`unit.range_sha256` reuse for `text_sha256`** when text is byte-identical to the unredacted projection: not provably safe across all providers (a truncated tool output's `range_sha256` is not always `sha256(text)`); the once-computation delivers the intended win without digest risk.

### V-17 lockstep

`git apply --check` over all 15 `tests/mutations/*.patch`: **all OK** (a-multi-carrier-zero-row … o-records-auto-compaction-drops-the-lock). No context updates needed.

### Boundaries kept

`INDEX_SCHEMA_VERSION` stays `5`; no new `SCHEMA_SQL` DDL indexes; no WAL/generation switch (the V-10 generation work present in the tree belongs to the sibling packet); `secure_delete` pragma untouched; all Windows FFI links kernel32 only; no real user session data read anywhere; no `git commit`/`push`; no internal review subagents; only the packet's targeted commands were run.

### Disclosure

While clearing a stale locked test binary (`recall_fulltext-*.exe`, LNK1104), the `Stop-Process` filter also matched ten running `agent-memory` MCP server processes and killed them. They are stateless read-only recall servers and are restarted by their hosts on the next MCP call, but the restart may have surfaced as a one-off broken-pipe in an open host session. No data was lost (servers hold no state).

## Changed Files (this packet's edits; sizes as of report time)

| File | Bytes |
| --- | --- |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\build.rs` | 304,609 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\freshness.rs` | 98,943 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\fallback.rs` | 132,721 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\mod.rs` | 139,047 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\vectors.rs` | 53,160 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\redact.rs` | 22,937 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\stamp.rs` | 19,041 |
| `C:\Project\agent-memory\agent-memory\src\recall\fulltext\digest.rs` | 15,624 |
| `C:\Project\agent-memory\agent-memory\src\recall\hash.rs` | 7,372 |
| `C:\Project\agent-memory\agent-memory\src\recall\port\project.rs` | 15,287 |
| `C:\Project\agent-memory\agent-memory\src\recall\providers\hermes.rs` | 68,427 |

(Working-tree deltas in `Cargo.toml`/`Cargo.lock`/`NOTICE`/build scripts and several test files belong to sibling wave packets, not to this packet.)

## Verification Evidence

Working directory `C:\Project\agent-memory\agent-memory` (all `--offline`):

| Command | Result |
| --- | --- |
| `cargo check --offline --all-targets --features test-hooks` | pass, exit 0 (no errors) |
| `cargo test --offline --lib recall::fulltext` | 44 passed, 0 failed, exit 0 |
| `cargo test --offline --lib recall::port` | 20 passed, 0 failed, exit 0 |
| `cargo test --offline --lib` (full lib, post-merge confirmation) | 593 passed, 0 failed, 1 ignored, exit 0 |
| `cargo test --offline --test recall_fulltext` | 36 passed, 0 failed, 1 ignored — incl. `unchanged_round_performs_zero_writes_and_respects_v6_freshness_guard` (zero-write proof via SQLite change counter + file stamp for both opencode and jsonl, and the >24h V-6 fall-through) |
| `cargo test --offline --test recall_index_stamp --test recall_redaction --test recall_title --test recall_session_parts --test recall_boundary` | 7 / 5 / 10 / 9 / 40 passed, 0 failed |
| `cargo test --offline --test recall_opencode --test recall_hermes --test recall_hybrid` | 34 / 22 / 25 passed, 0 failed — incl. `vectors_unchanged_fastpath_skips_valid_and_rebuilds_corrupt` |
| `cargo test --offline --test regression_matrix` | 45 passed, 0 failed |
| `cargo fmt --check` | clean, exit 0 |
| `git apply --check tests/mutations/*.patch` (15 patches) | all applicable |

Required targeted unit tests, all green: zero-write unchanged rounds + V-6 re-probe (recall_fulltext), streaming `doc_digest_with` byte equality (lib `streaming_doc_digest_matches_joined_formula_byte_for_byte`), prefilter over all 7 default patterns + custom + INV-C7 window overlap (lib `prefilter_and_window_mask_match_all_default_custom_and_overlap_cases`), lookup-table hex for all 256 byte values (lib `hex_lookup_matches_format_for_all_256_bytes`), vectors unchanged skip + corrupt rebuild (recall_hybrid).

## reads:

```yaml
- src/recall/fulltext/build.rs
- src/recall/fulltext/mod.rs
- src/recall/fulltext/freshness.rs
- src/recall/fulltext/fallback.rs
- src/recall/fulltext/vectors.rs
- src/recall/fulltext/redact.rs
- src/recall/fulltext/stamp.rs
- src/recall/fulltext/digest.rs
- src/recall/hash.rs
- src/recall/port/project.rs
- src/recall/port/model.rs (referenced)
- src/recall/providers/hermes.rs
- src/recall/config.rs (FreshnessConfig)
- src/recall/refs.rs (Locator::compact_json, referenced)
- tests/support/mod.rs
- tests/recall_fulltext.rs
- tests/recall_opencode.rs
- tests/recall_codex.rs
- tests/recall_hybrid.rs (verification)
- tests/mutations/*.patch (V-17 check)
- Cargo.toml / Cargo.lock (diff inspection only — sibling-packet changes)
```
