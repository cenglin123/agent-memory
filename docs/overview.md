# 概览：边界、构建与测试

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## agent-memory（crate 概览）

Headless Rust crate, CLI and stdio MCP for the Agent Memory Fabric. It provides
unified recall over read-only sources, a local append-only content-addressed evidence archive,
JSONL and SQLite capture, attachment archiving, coverage reconciliation, derived
replay and scrub. The unified session model and Claude / Codex / OpenCode
providers are ported from cc-switch v4.0.20 (MIT, see NOTICE).

Offline packaging, installer integration and audit support are included. Tests
use synthetic/sanitized fixtures and temporary runtime roots; real session
capture requires separate explicit authorization. Phase completion and fix
reports are indexed in [docs/verification/](../agent-memory/docs/verification/).

## Isolation: no default real-session-root channels

The crate has **no entry point that resolves against real agent data**:

- Scanning APIs take explicitly injected provider roots / config:
  `providers::codex::scan_sessions_in_roots_with_titles` (+ title/config via
  `load_thread_titles_from_config_dir`), `providers::claude::scan_sessions_in_root`,
  `providers::opencode::scan_sessions_in` / `scan_sessions_json` /
  `scan_sessions_sqlite`. The old no-argument `scan_sessions()` entries and the
  home-fallback config resolvers (`~/.codex`, `~/.claude`,
  `~/.local/share/opencode`) were deleted — they are compile-time unreachable,
  pinned by `compile_fail` doctests in `src/lib.rs`.
- `capture` / `read` always take explicit `--source` / `--root` paths; the CLI
  never scans defaults.
- The only ambient switch is `CC_SWITCH_TEST_HOME`, which authorizes a
  *synthetic* home for `~` expansion (and for the boundary suite's decoys).
  Without it, home resolution fails closed (`config::get_home_dir()` returns
  `None`) and home-relative paths are skipped. `OPENCODE_DB`,
  `CODEX_SQLITE_HOME`, `CODEX_HOME` and `XDG_DATA_HOME` are not honored.
- **Windows caveat**: `dirs::home_dir()` is backed by
  `SHGetKnownFolderPath(FOLDERID_Profile)` and **ignores `HOME` and
  `USERPROFILE`** — setting a "temporary HOME" is therefore *not* an isolation
  guarantee, and this crate never calls `dirs::home_dir()` at all. The only
  supported isolation proof is a bare `cargo test` (no env overrides) together
  with the reverse tests in `tests/boundary_no_default_roots.rs`, which fail
  against any reintroduced real-root channel.

## Build & test

```sh
cargo build
cargo test          # 1,564 passed (7 ignored; 1,626 with --features test-hooks): unit + 79 integration suites + 5 compile-fail doctests
cargo test --release --test p3_sqlite_scale -- --ignored --nocapture   # OpenCode-scale capture budget
cargo test --release --test recall_opencode scale_fixture_full_scan_within_latency_target -- --ignored
cargo tree          # no tauri / GUI dependency anywhere in the tree
```
