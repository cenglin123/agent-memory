# agent-memory 0.3.3 发布交付

## 8 行摘要

1. 0.3.3 已发布：源提交 `5f860416b2405df19af44d58493d551de6977117`，分发提交 `5c2a7386d8a7c005d7cda9863e5d55fa47197f0a`，tag `v0.3.3`，GitHub Release <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.3>。
2. 静态 CRT 可复现双构建通过：`agent-memory.exe` 17,835,008 字节，SHA-256 `fad671747e1772474e9bfd4911255157e5bd4849e81cfc619e49afd7ef36d561`；`build-manifest.json` 1,925 字节，SHA-256 `ffa04cfe2ec97e59edf548b9a237d5c4368c399466dde8e46ca0cad4e5022d32`。
3. 构建源树 `242031e028237b0381aab80162cd8009ebdc7d22a2aaf8596d87203f85dac497`（131 文件），`build-release.ps1 -Verify` 返回 `VERIFY OK`。
4. 质量门：默认测试、`test-hooks`、clippy 全部通过；本版本未改 Rust 源码，`cargo fmt --check` 无本次改动差异。`CONTRACT_VERSION=4`，`INDEX_SCHEMA_VERSION=5`（脱敏身份 `redact-2`）。
5. 本机安装：备份 `pre-0.3.3-20261208-111558`（0.3.2 exe `7695dd9c…`），只停 `agent-memory.exe mcp` 子进程 PID 65356；首次原子替换遇到瞬时文件锁（宿主机 `agy.exe` 提示，但无 agent-memory 进程），未强杀、未重启宿主，重试成功。
6. 安装后 exe = 17,835,008 B / `fad671747e1772474e9bfd4911255157e5bd4849e81cfc619e49afd7ef36d561`；manifest = `ffa04cfe…`；`--version` = `agent-memory 0.3.3`；`-CheckOnly` exit 0。
7. opencode 索引 schema 4 → 5 重建：429,375 行 / 284,052 ms，掩码 263 units / 263 fields；一次增量补 7、删 1 到 429,381 行 / 264 units，`index-health --json` = `ok`。
8. 脱敏实测：源码中发现一个 299 字符 JWT（仅用于查询，未打印），`memory_search` 返回 0 条、`source_status=empty`；普通词 `surface` 返回 3 条、`source_status=ok`。

## 1. 版本与提交

| 项 | 值 |
|---|---|
| 版本 | `0.3.3` |
| 源版本提交 | `5f860416b2405df19af44d58493d551de6977117`（`chore(release): prepare agent-memory 0.3.3`） |
| 分发提交 | `5c2a7386d8a7c005d7cda9863e5d55fa47197f0a`（`chore(release): record reproducible 0.3.3 distribution`） |
| tag | `v0.3.3` → `5c2a738` |
| master | 已 push `origin/master` |
| GitHub Release | <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.3> |

版本位点：`agent-memory/Cargo.toml`、`Cargo.lock`、`agent-memory/README.md`、`CHANGELOG.md`、`docs/CHANGELOG.md`、`docs/releases/0.3.3.md`、`docs/STRUCTURE.md`、`INSTALL.md`。

## 2. 质量门

```text
cargo test --offline --tests                         exit 0
cargo test --offline --no-fail-fast --features test-hooks
                                                     exit 0
cargo clippy --offline --all-targets                 exit 0
cargo fmt --check（本次改动文件）                    clean（本版本仅版本/文档，无 Rust 源码改动）
```

`test-hooks` 使用独立 target `D:\rust-target-testhooks`，避免 mtime 回退/旧指纹。

## 3. 构建资产

```text
build-release.ps1:
  source HEAD 5f86041，构建输入 131 文件
  treeSha256 242031e028237b0381aab80162cd8009ebdc7d22a2aaf8596d87203f85dac497
  RUSTFLAGS=-C target-feature=+crt-static -C link-arg=/Brepro
  可复现双构建 SHA256 一致 fad671747e1772474e9bfd4911255157e5bd4849e81cfc619e49afd7ef36d561
  导入表 api-ms-win-core-synch-l1-2-0.dll, bcryptprimitives.dll, KERNEL32.dll, ntdll.dll
  冒烟 help / version / init / status 通过
build-release.ps1 -Verify:
  VERIFY OK（重建产物与 manifest 一致，静态 CRT，commit 5f86041… HEAD 祖先）
```

| 资产 | 字节 | SHA-256 |
|---|---:|---|
| `agent-memory.exe` | 17,835,008 | `fad671747e1772474e9bfd4911255157e5bd4849e81cfc619e49afd7ef36d561` |
| `build-manifest.json` | 1,925 | `ffa04cfe2ec97e59edf548b9a237d5c4368c399466dde8e46ca0cad4e5022d32` |

GitHub Release 资产 digest 已核对：`sha256:fad67174…` / `sha256:ffa04cfe…`，与上表一致。

## 4. 本机安装

| 项 | 值 |
|---|---|
| 备份 | `<user-home>\.agent-memory\backup\pre-0.3.3-20261208-111558\`（旧 exe 17,727,488 B / `7695dd9c…`、manifest、install.json、recall.json） |
| 停止范围 | 仅 `agent-memory.exe mcp` 子进程 PID 65356；未停止/重启宿主 |
| 替换 | `61-install-agent-memory.ps1` staged + hash 校验 + `Move-Item` 原子替换；首次遇到瞬时文件锁，exclusive-open 确认无锁后重试成功 |
| 安装后 exe | 17,835,008 B / `fad671747e1772474e9bfd4911255157e5bd4849e81cfc619e49afd7ef36d561` |
| 安装后 manifest | `~/.agent-memory/build-manifest.json` = `ffa04cfe2ec97e59edf548b9a237d5c4368c399466dde8e46ca0cad4e5022d32`（version 0.3.3） |
| install.json | `version=0.3.3`、`sourceTag=v0.3.3`、`sourceCommit=5f86041…`、`releaseManifestSha256=ffa04cfe…`、`previous=0.3.2` + 备份路径 |
| 版本确认 | `agent-memory --version` → `agent-memory 0.3.3` |
| 安装校验 | `61-install-agent-memory.ps1 -CheckOnly` → exit 0（资产/二进制/辅助脚本/运行时根全部 Ok） |

## 5. 索引重建与脱敏验证

opencode 索引升级前 schema 4；0.3.3 要求 schema 5（`redact-2` 身份）。

```text
agent-memory index --config <recall.json> --source opencode --rebuild --json
  status built, reason index_schema_changed, rows 429375,
  redacted_units 263, redacted_fields 263, duration_ms 284052, exit 0
agent-memory index --config <recall.json> --source opencode --json
  status updated, added 7, removed 1, rows 429381,
  redacted_units 264, redacted_fields 264, duration_ms 41719, exit 0
agent-memory index-health --config <recall.json> --source opencode --json
  status = ok, rows = 429381, redacted_units = 264, redacted_fields = 264
```

脱敏验证（源码中发现一个 299 字符 JWT，仅作为查询输入，未打印）：

```text
memory_search <JWT> {"sources":["opencode"],"limit":3}
  exit 0, results 0, source_status "empty"
memory_search {"query":"surface","sources":["opencode"],"limit":3}
  exit 0, results 3, source_status "ok"
```

临时查询文件（含 JWT）已删除。

## 6. 0.3.3 内容

- 索引期脱敏：写入 `text` / `tool_input` / `tool_output` / `session_titles.title_text` 等正文与标题通道前，掩码 `sk-`、`ghp_`、`github_pat_`、`AKIA[0-9A-Z]{12,20}`、JWT、PEM/PGP 私钥块；`redact` 默认 `true`，`redact_patterns` 可追加正则。
- 输出脱敏：索引、`scan_fallback`、`legacy`、独立 archive 扫描与 workbuddy/hermes/dsh 直接扫描的 `snippet`/`title` 在返回前按全文敏感区间掩码；窗口与私钥块相交即整段替换；`memory_read` 仍返回源原文。
- 索引身份：`INDEX_SCHEMA_VERSION=5`，`redact-2` 规则指纹参与索引身份；`redact`/`redact_patterns` 变化触发 `redaction_changed` 整源重建，旧明文索引不可查询。
- 源级 `reason`：`recall.json` 接受可选 `reason`（≤200，推荐枚举），`index-health` 与 `source_status[]` 带出；未知键仍拒绝。
- 统计：`index --json` 与 `index-health --json` 输出 `redacted_units` / `redacted_fields`，不打印命中内容。

## 7. 已知限制

- `memory_read` 返回源原文，因为它是显式 ref 读取。
- 按凭据原文检索不到（预期）：索引只保存固定掩码；相邻普通词仍可检索。
- 历史 freelist/rollback journal 页不做取证级擦除；保证的是重建后索引 live 页为掩码。
- 本机只重建了 opencode 索引；其它源会在各自下次 `index` 时按 schema 5 自动重建。

## 8. 未执行

- 未重启宿主、未强杀任何进程；安装时只停止一个 `agent-memory.exe mcp` 子进程。
- 未改套件仓 `C:/Project/agent-suite`，未同步 dist/文档，未执行远端部署。
