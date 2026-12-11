# agent-memory 0.3.2 发布交付

## 8 行摘要

1. 0.3.2 已发布：源提交 `be83afc3d72769f8290f656208e81c564571704c`，分发提交 `9b1b60dddf97d3fa5737c600aa31adbb4d2d418e`，tag `v0.3.2`，GitHub Release <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.2>。
2. 静态 CRT 可复现双构建通过：`agent-memory.exe` 17,727,488 字节，SHA-256 `7695dd9cd65123d56c7e95d63837cf8a3aea2e6e59133bf63934d444b49d8a67`；`build-manifest.json` SHA-256 `525db062b5ef699f304fe068b5ae583eebaf566c1b5138b3d2fd6b7845953208`（1,925 字节）。
3. 构建源树 `599b3a859b498c3d0ed5edeaf855edb54fbfd3c2560a024d4c47d31a608eb64e`（130 文件），`build-release.ps1 -Verify` 返回 `VERIFY OK`（manifest commit `be83afc…` 为 HEAD 祖先）。
4. 质量门：默认测试、`test-hooks`、clippy、本次改动文件 fmt 全部通过；`contract_version` 仍为 `4`，`INDEX_SCHEMA_VERSION` 升至 `4`（会话标题索引）。
5. 本机安装：备份 `pre-0.3.2-20261207-231945`（0.3.1 exe `a079bd20…`），只停 `agent-memory.exe mcp` 子进程 PID `55420/57056`，原子替换后 `--version` 为 `agent-memory 0.3.2`，`-CheckOnly` exit 0，`install.json` 记录 0.3.2。
6. 索引：opencode 从 schema 3 重建到 4，426,685 行 / 426,947 ms；一次增量补 7 行、删 1 行到 426,691 行；`index-health --json` = `ok`。
7. 真实检索：标题人名 `沈照影` 命中 3 条、`source_status=ok`、标题通道扫描 1 个会话；`memory_read` 回读 `ok=true`、2,000 字节、`truncated=true`、`range_sha256=bcc0e4c9…`。
8. 已知限制：`scan_fallback` 下工具/思考内容与侧表正文可能漏召、大 reasoning 可能影响预算、`legacy` 不检索 reasoning；未重启宿主、未强杀、未动套件仓与部署机。

## 1. 版本与提交

| 项 | 值 |
|---|---|
| 版本 | `0.3.2` |
| 源版本提交 | `be83afc3d72769f8290f656208e81c564571704c`（`chore(release): prepare agent-memory 0.3.2`） |
| 分发提交 | `9b1b60dddf97d3fa5737c600aa31adbb4d2d418e`（`chore(release): record reproducible 0.3.2 distribution`） |
| tag | `v0.3.2` → `9b1b60d` |
| master | 已 push `origin/master` |
| GitHub Release | <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.2> |

版本位点：`agent-memory/Cargo.toml`、`Cargo.lock`、`agent-memory/README.md`、`CHANGELOG.md`、`docs/CHANGELOG.md`、`docs/releases/0.3.2.md`、`docs/STRUCTURE.md`、`INSTALL.md`。Release 资产为 `agent-memory.exe` + `build-manifest.json`。

## 2. 质量门

```text
cargo test --offline --tests                         exit 0
cargo test --offline --no-fail-fast --features test-hooks
                                                     exit 0
cargo clippy --offline --all-targets                 exit 0
cargo fmt --check（本次改动文件）                    clean（本版本未改 Rust 源码）
```

`test-hooks` 使用独立 target `D:\rust-target-testhooks`，避免 mtime 回退/旧指纹。

## 3. 构建资产

```text
build-release.ps1:
  source HEAD be83afc，构建输入 130 文件
  treeSha256 599b3a859b498c3d0ed5edeaf855edb54fbfd3c2560a024d4c47d31a608eb64e
  RUSTFLAGS=-C target-feature=+crt-static -C link-arg=/Brepro
  可复现双构建 SHA256 一致 7695dd9cd65123d56c7e95d63837cf8a3aea2e6e59133bf63934d444b49d8a67
  导入表 api-ms-win-core-synch-l1-2-0.dll, bcryptprimitives.dll, KERNEL32.dll, ntdll.dll
  冒烟 help / version / init / status 通过
build-release.ps1 -Verify:
  VERIFY OK（重建产物与 manifest 一致，静态 CRT，commit be83afc… HEAD 祖先）
```

| 资产 | 字节 | SHA-256 |
|---|---:|---|
| `agent-memory.exe` | 17,727,488 | `7695dd9cd65123d56c7e95d63837cf8a3aea2e6e59133bf63934d444b49d8a67` |
| `build-manifest.json` | 1,925 | `525db062b5ef699f304fe068b5ae583eebaf566c1b5138b3d2fd6b7845953208` |

GitHub Release 资产 digest 已核对：`sha256:7695dd9c…` / `sha256:525db062…`，与上表一致。

## 4. 本机安装

| 项 | 值 |
|---|---|
| 备份 | `<user-home>\.agent-memory\backup\pre-0.3.2-20261207-231945\`（旧 exe 17,281,024 B / `a079bd20…`、manifest、install.json、recall.json） |
| 停止范围 | 仅 `agent-memory.exe mcp` 子进程 PID 55420 / 57056；未停止/重启宿主 |
| 替换 | `61-install-agent-memory.ps1` staged + hash 校验 + `Move-Item` 原子替换 |
| 安装后 exe | 17,727,488 B / `7695dd9cd65123d56c7e95d63837cf8a3aea2e6e59133bf63934d444b49d8a67` |
| 安装后 manifest | `~/.agent-memory/build-manifest.json` = `525db062b5ef699f304fe068b5ae583eebaf566c1b5138b3d2fd6b7845953208`（version 0.3.2） |
| install.json | `version=0.3.2`、`sourceTag=v0.3.2`、`sourceCommit=be83afc…`、`releaseManifestSha256=525db062…`、`previous=0.3.1` + 备份路径 |
| 版本确认 | `agent-memory --version` → `agent-memory 0.3.2` |
| 安装校验 | `61-install-agent-memory.ps1 -CheckOnly` → exit 0，资产/已安装二进制/辅助脚本/运行时根全部 Ok |

## 5. 索引重建与检索验证

opencode 索引升级前 schema 3（`fts.sqlite` meta `schema_version=3`），0.3.2 要求 schema 4。

```text
agent-memory index --config <recall.json> --source opencode --rebuild
  total_rows 426685, duration_ms 426947, exit 0
agent-memory index --config <recall.json> --source opencode
  added 7, removed 1, rebuilt false, duration_ms 55935, total_rows 426691, exit 0
agent-memory index-health --config <recall.json> --source opencode --json
  status = ok, rows = 426691
```

真实检索（标题含人名 `沈照影`，opencode）：

```text
memory_search {"query":"沈照影","sources":["opencode"],"limit":3}
  contract_version = 4
  source_status = [("opencode","ok",null)]
  results = 3
  hybrid.title_sessions_scanned = 1
  hybrid.lexical_candidates = 200, semantic_candidates = 200
memory_read <first ref> {"max_bytes":2000}
  ok = true, segments = 1, text bytes = 2000, truncated = true
  range_sha256 = bcc0e4c9aafda4c8788a97a99aa0af5df785617161ea9fc837941c422e40aff8
```

另用标题独有 token `ocsr-blind1`（标题命中 6、正文 0）确认标题通道：`hybrid.title_sessions_scanned=6`、`title_sessions=6`、`title_candidates=6`，`source_status=ok`。

## 6. 0.3.2 内容

- 会话标题参与检索：独立 `session_titles` 标签索引 + 正文/标题双通道，融合后再分页；`units.title` 仅展示，正文 BM25 不受标题长度影响。
- 调用面自解释：`surface --json` 从真实 schema 派生；错误带可执行 hint；`command_args` 优先，PowerShell 无法保真的字面量不输出 shell 形式。
- 短词/长词回退遵守 `since/roles/kinds/session_kinds`，无法核验时明确披露。
- 分页 `next_offset`、`auto` 按源内有效模式排序、空源不影响全局时间序。
- 源截断不计入 `errors[]`；KB 超时可配 `interpreter.kb.timeout_ms`。
- archive 缺口收尾（`empty_carrier` / `live_metadata_only`，重复投影为 0）。
- 损坏索引先隔离为 `.corrupt-<时间戳>` 再重建。

## 7. 已知限制

- `scan_fallback` 下工具/思考内容与侧表正文可能漏召；响应会披露 fallback scope。
- 大 reasoning 仍可能影响每源字节预算。
- `legacy` 模式不检索 reasoning。
- 本机只重建了 opencode 索引；其它源会在各自下次 `index` 时按 schema 4 自动重建。

## 8. 未执行

- 未重启宿主、未强杀任何进程；安装时只停止两个 `agent-memory.exe mcp` 子进程。
- 未改套件仓 `C:/Project/agent-suite`，未同步 dist/文档，未执行远端部署。
