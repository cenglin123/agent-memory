# agent-memory 0.3.4 发布交付

## 8 行摘要

1. 0.3.4 已发布：源提交 `27a1c087fad07d8277b497771284a9f1e459b2d4`，分发提交 `ff1e2afee062fc53f855c9457a2a66bb6ae5bc46`，tag `v0.3.4`，GitHub Release <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.4>。
2. 静态 CRT 可复现双构建通过：`agent-memory.exe` 18,649,088 字节，SHA-256 `ddf42c6d1cc8c761e353d76578accf286a9ecdcb3e303ca9c388aa11df75680b`；`build-manifest.json` 2,101 字节，SHA-256 `31c0320ec2ce582ba86d74511d7e75779dbba86b452e554a4fe23a9c1bc90567`。
3. 构建源树 `d117aa54df9afbcf94f4467bb85a5c65751a5e3cf8de343a37936cebeb53ddbd`（134 文件），`build-release.ps1 -Verify` 返回 `VERIFY OK`。
4. 质量门：`cargo test --offline --tests` 与 `--no-fail-fast --features test-hooks` 全部 0 failed；`cargo clippy --offline --all-targets` 0；`cargo fmt --check` 0。`CONTRACT_VERSION=4`，`INDEX_SCHEMA_VERSION=6`。
5. 本机安装：备份 `agent-memory-0.3.3-2375b0da-20261211-090544.exe`，只停 3 个 `agent-memory.exe mcp` 子进程，`61-install-agent-memory.ps1` 安装成功，未重启宿主。
6. 安装后 `--version` = `agent-memory 0.3.4`；exe = `ddf42c6d…`；持久化 manifest = `31c0320e…`；`61 -CheckOnly` 的 6 项 AM 检查全过，唯一 FAIL 是单组件仓缺少套件专属 `test-suite-secrets.ps1`（预期，不属于 AM 失败）。
7. 运行时抽查：`memory_search "agent-memory"` 返回 2 条，`opencode`/`codex`/`kb` 源 `status=ok`；本机索引已是 schema 6，因新会话数据为 `stale`，属正常待增量。
8. 部署通知：共享 `release/handoffs/` 已写 `notice-ccwm-as-cr-am-034.md`；`inbox/20261211-am-034/` 已投放 `task.json` + `payload.zip`（7,139,477 B / `bb198d2d…`）+ `READY`。

## 1. 版本与提交

| 项 | 值 |
|---|---|
| 版本 | `0.3.4` |
| 源版本提交 | `27a1c087fad07d8277b497771284a9f1e459b2d4`（`chore(release): prepare agent-memory 0.3.4`） |
| 分发提交 | `ff1e2afee062fc53f855c9457a2a66bb6ae5bc46`（`chore(release): record reproducible 0.3.4 distribution`） |
| 文档修正提交 | `aaf80302a4e49fad8cd48adcd95aa29de60ab83b`（`docs(release): clarify bounded readback scope for 0.3.4`） |
| tag | `v0.3.4` → `ff1e2af` |
| master | 已 push `origin/master` |
| GitHub Release | <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.4> |

版本位点：`agent-memory/Cargo.toml`、`Cargo.lock`、`agent-memory/README.md`、`CHANGELOG.md`、`docs/CHANGELOG.md`、`docs/releases/0.3.4.md`、`docs/STRUCTURE.md`、`INSTALL.md`。

## 2. 质量门

```text
cargo test --offline --tests                          exit 0
cargo test --offline --no-fail-fast --features test-hooks
                                                       exit 0
cargo clippy --offline --all-targets                   exit 0
cargo fmt --check                                      clean
python scripts/check_all.py --quiet                    exit 0
python scripts/audit.py check                          exit 0
```

`test-hooks` 使用独立 target `D:\rust-target-testhooks`，避免 mtime 回退/旧指纹。

## 3. 构建资产

```text
build-release.ps1:
  source HEAD 27a1c08，构建输入 134 文件
  treeSha256 d117aa54df9afbcf94f4467bb85a5c65751a5e3cf8de343a37936cebeb53ddbd
  RUSTFLAGS=-C target-feature=+crt-static -C link-arg=/Brepro
  可复现双构建 SHA256 一致 ddf42c6d1cc8c761e353d76578accf286a9ecdcb3e303ca9c388aa11df75680b
  导入表 ADVAPI32.dll, api-ms-win-core-synch-l1-2-0.dll, bcryptprimitives.dll,
          KERNEL32.dll, ntdll.dll, WS2_32.dll
  冒烟 help / version / init / status / FTS5 / learning 通过
build-release.ps1 -Verify:
  VERIFY OK（重建产物与 manifest 一致，静态 CRT，commit 27a1c08…（HEAD））
```

| 资产 | 字节 | SHA-256 |
|---|---:|---|
| `agent-memory.exe` | 18,649,088 | `ddf42c6d1cc8c761e353d76578accf286a9ecdcb3e303ca9c388aa11df75680b` |
| `build-manifest.json` | 2,101 | `31c0320ec2ce582ba86d74511d7e75779dbba86b452e554a4fe23a9c1bc90567` |

GitHub Release 资产 digest 已核对：`sha256:ddf42c6d…` / `sha256:31c0320e…`，与上表一致。

## 4. 本机安装

| 项 | 值 |
|---|---|
| 备份 | `<user-home>\.agent-memory\backup\agent-memory-0.3.3-2375b0da-20261211-090544.exe`（旧 exe 18,637,824 B / `2375b0da…`） |
| 停止范围 | 仅 3 个 `agent-memory.exe mcp` 子进程（PID 67364/42776/12924）；未停止/重启宿主 |
| 替换 | `61-install-agent-memory.ps1` staged + hash 校验 + `Move-Item` 原子替换；自检通过后提交 install.json 与持久化清单 |
| 安装后 exe | 18,649,088 B / `ddf42c6d1cc8c761e353d76578accf286a9ecdcb3e303ca9c388aa11df75680b` |
| 安装后 manifest | `~/.agent-memory/build-manifest.json` = `31c0320ec2ce582ba86d74511d7e75779dbba86b452e554a4fe23a9c1bc90567`（version 0.3.4） |
| install.json | `version=0.3.4`、`sourceTag=v0.3.4`、`binarySha256=ddf42c6d…`、`releaseManifestSha256=31c0320e…` |
| 版本确认 | `agent-memory --version` → `agent-memory 0.3.4` |
| 安装校验 | 6 项 AM 检查全过；唯一 FAIL = 缺少 `assets\scripts\test-suite-secrets.ps1`（单组件仓预期） |

## 5. 运行时抽查

```text
memory_search {"query":"agent-memory","limit":2}
  exit 0, results 2
  source_status: kb=ok, opencode=ok, codex=ok,
                 opencode_instr=unavailable, device=empty
```

本机在 0.3.4 安装前已运行 schema 6 的预发布构建，索引无需再迁移；`index-health`
因新会话数据报 `stale`，属正常增量状态，不是升级失败。

## 6. 0.3.4 内容

- Waves 0–3：锁诊断与 `(pid, creation_time)` 身份、代际 FTS
  （`fts-g<N>.sqlite` + `current.json`）、warm MCP 运行时、AVX2 打分、并行工作池。
- 审计整改（十轮 codex，PASS）：内容校验的分批 archive 授权与两阶段 chunk 门控、
  确定性 hybrid 排序与 score-alias 计划钉、单事务 V1 镜像投影、watermark 形状守卫、
  四种边界几何的 TCF 窗口拒绝、hybrid 延迟门（40.9 ms / 500 ms 预算）。
- 盲审 MEDIUM 7：`memory_read` 整对象读取 64 MiB 上限 + 计数 sink；记录读回
  skip-then-take 流式窗口（内存 O(记录长度)）；SQLite batch 双层解码；读回缓存
  128 MiB 预算准入 + 单次驱逐重试；capture 借用 committed span。

## 7. 部署通知

| 项 | 值 |
|---|---|
| 通知文件 | `<shared>\release\handoffs\notice-ccwm-as-cr-am-034.md` |
| 下发目录 | `<shared>\release\handoffs\inbox\20261211-am-034\` |
| task.json | `task_id=batch_id=20261211-am-034`，`payload_sha256=bb198d2d64e323d42a306b7fef18a44820e366fe2b9612af308a954696884615` |
| payload.zip | 7,139,477 B，含 exe、manifest、notice |
| READY | 0 B，最后落盘 |
| 目标机 | `ccwm-as-cr`（`C:\AgentSuite` + `~/.agent-memory`） |
| 回传 | `POST http://10.34.122.243/api/agent-feedback`，`matter=am-0.3.4/20261211-am-034` |

开发机没有到部署机的直连消息通道；通知以共享目录投放为准，需要人把
`notice-ccwm-as-cr-am-034.md` 转发到部署侧会话。

## 8. 已知限制

- `memory_read` 整对象读取超过 64 MiB 会明确报错；记录窗口读回不受 carrier 大小限制。
- 附件读取受采集期 `DEFAULT_MAX_ATTACHMENT_BYTES`（32 MiB）约束。
- 单组件仓的 `61 -CheckOnly` 缺套件专属凭据扫描脚本，故退出码为 1；完整套件根应为 0。
- 部署侧需先完成 schema 5→6 索引重建，重建前检索回落扫描。

## 9. 未执行

- 未重启宿主、未强杀非 MCP 进程；安装时只停止 3 个 `agent-memory.exe mcp` 子进程。
- 未改套件仓 `C:/Project/agent-suite`，未同步 suite dist，未执行部署机上的安装与索引重建。
