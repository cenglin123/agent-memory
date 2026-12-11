# agent-memory 0.3.1 发布交付

## 8 行摘要

1. 0.3.1 已发布：源提交 `b89a242617dd61473163d93d354b0478471084b0`，分发提交 `973e0c1206c851b27a3fe9d7666b49fd6ec9bc34`，tag `v0.3.1`，GitHub Release <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.1>。
2. 静态 CRT 可复现双构建通过：`agent-memory.exe` 17,281,024 字节，SHA-256 `a079bd20753adfd3580a8e63104f2a07f74f4b082076213e5992267404ad6157`；`build-manifest.json` SHA-256 `ba65e0b418ea248eafcc5d04dcb413bd83c1bf68471422597f502901f45b277e`（1,925 字节）。
3. 构建树 `b064c1dcafa54a639553c607762b91ca56158fbbb6222f565607d835dacef3b5`（129 个构建输入），`build-release.ps1 -Verify` 输出 `VERIFY OK`。
4. 质量门：默认测试、`test-hooks`、clippy、新文件 fmt 全部通过；`contract_version` 仍为 `4`，既有源 schema/契约未改。
5. 本机安装：备份 `pre-0.3.1-20261207-091459`（0.3.0 exe `e8f3f5b5…`），只停 `agent-memory.exe mcp` 子进程 PID `15352/32956/17828/28464/61028`，原子替换后 `--version` 为 `agent-memory 0.3.1`，`-CheckOnly` exit 0。
6. 已在 `~/.agent-memory/recall.json` 增加 `workbuddy`（`enabled: true`、`index: true`、root `<user-home>/.workbuddy`）；其余源条目逐字段未变。
7. WorkBuddy 索引：`status=built`、11 个文件、746 行、3,091 ms、115 个向量；exact 查询 `source_status=ok`、`contract_version=4`，命中一条 `tool_output`（session 前缀 `01a24ab5`，snippet 400 字节，已脱敏）。
8. 未做：套件仓同步、部署机更新、宿主重启；未重启/重配任何宿主，MCP 子进程由宿主按需再拉起。

## 1. 版本与提交

| 项 | 值 |
|---|---|
| 版本 | `0.3.1` |
| 源版本提交 | `b89a242617dd61473163d93d354b0478471084b0`（`chore(release): prepare agent-memory 0.3.1`） |
| 分发提交 | `973e0c1206c851b27a3fe9d7666b49fd6ec9bc34`（`chore(release): record reproducible 0.3.1 distribution`） |
| tag | `v0.3.1` → `973e0c1` |
| master | 已 push `origin/master` |
| GitHub Release | <https://github.com/cenglin123/agent-memory/releases/tag/v0.3.1> |

版本变更：`agent-memory/Cargo.toml`、`Cargo.lock`；发布说明
`docs/releases/0.3.1.md`；根 `CHANGELOG.md`、`docs/CHANGELOG.md`、README、
`docs/STRUCTURE.md` 和 `INSTALL.md` 已同步。Release 资产为
`agent-memory.exe` + `build-manifest.json`。

## 2. 质量门

```text
cargo test --offline --tests                         exit 0
cargo test --offline --no-fail-fast --features test-hooks
                                                     exit 0
cargo clippy --offline --all-targets                 exit 0
rustfmt --check 新增源/测试文件                       clean
```

新增 WorkBuddy 测试覆盖：正常会话、reasoning/tool 通道、空/损坏/权限/缺失
路径、超长输出、worker、载体链接与 reparse、身份替换、位置 ref、旧 ref
上下文预算与大文件计数读取。

## 3. 构建与资产

```text
build-release.ps1:
  source HEAD b89a242，tree clean，129 files
  treeSha256 b064c1dcafa54a639553c607762b91ca56158fbbb6222f565607d835dacef3b5
  RUSTFLAGS=-C target-feature=+crt-static -C link-arg=/Brepro
  可复现双构建 SHA256 一致 a079bd20753adfd3580a8e63104f2a07f74f4b082076213e5992267404ad6157
  导入表 api-ms-win-core-synch-l1-2-0.dll, bcryptprimitives.dll, KERNEL32.dll, ntdll.dll
  冒烟 help / version / init / status 通过
build-release.ps1 -Verify:
  VERIFY OK（重建产物与 build-manifest.json 一致，静态 CRT，commit b89a242）
```

| 资产 | 字节 | SHA-256 |
|---|---:|---|
| `agent-memory.exe` | 17,281,024 | `a079bd20753adfd3580a8e63104f2a07f74f4b082076213e5992267404ad6157` |
| `build-manifest.json` | 1,925 | `ba65e0b418ea248eafcc5d04dcb413bd83c1bf68471422597f502901f45b277e` |

GitHub Release 资产 digest 已核对：exe 与 manifest 均与上表一致。

## 4. 本机安装

| 项 | 值 |
|---|---|
| 备份 | `<user-home>\.agent-memory\backup\pre-0.3.1-20261207-091459\`（旧 exe 17,186,816 B / `e8f3f5b5…`、manifest、install.json、recall.json） |
| 停止范围 | 仅 `agent-memory.exe mcp` 子进程 PID 15352 / 32956 / 17828 / 28464 / 61028；未停止/重启宿主 |
| 替换 | 61 安装脚本 staged + hash 校验 + `Move-Item` 原子替换 |
| 安装后 exe | 17,281,024 B / `a079bd20753adfd3580a8e63104f2a07f74f4b082076213e5992267404ad6157` |
| 安装后 manifest | `~/.agent-memory/build-manifest.json` = `ba65e0b418ea248eafcc5d04dcb413bd83c1bf68471422597f502901f45b277e`（version 0.3.1） |
| install.json | `version=0.3.1`、`sourceTag=v0.3.1`、`sourceCommit=b89a242…`、`releaseManifestSha256=ba65e0…`、`previous=0.3.0` + 备份路径 |
| 版本确认 | `agent-memory --version` → `agent-memory 0.3.1` |
| 安装校验 | `61-install-agent-memory.ps1 -CheckOnly` → exit 0（资产/已安装二进制/辅助脚本/运行时根全部 Ok） |

## 5. WorkBuddy 源启用与索引

`~/.agent-memory/recall.json` 新增：

```json
{"source_id": "workbuddy", "kind": "workbuddy",
 "root": "<user-home>/.workbuddy", "enabled": true, "index": true}
```

`source_order` 追加 `workbuddy`；与启用前备份逐字段比较：仅新增
`workbuddy`，其余源条目未变。

`agent-memory index --config <recall.json> --source workbuddy`：

```json
{"ok":true,"sources":[{"source_id":"workbuddy","source_kind":"workbuddy",
 "status":"built","rows":746,"added":746,"removed":0,"rebuilt":true,
 "duration_ms":3091,"detail":{"files":11,
 "vectors":{"status":"built","units":115}}}]}
```

## 6. 验收命中（脱敏）

```text
memory_search mode=exact sources=["workbuddy"] query="Read"
contract_version = 4
source_status = [("workbuddy", "ok", null)]
results = 1
hit: source_kind=workbuddy, role=tool, kind=tool_output,
     session_kind=interactive, session_id_prefix=01a24ab5,
     record_index=5, pointer="/output/text",
     rel_path_suffix="c-.../01a24ab5-...jsonl",
     snippet_len=400, range_sha256_prefix=751696a77c11
```

`memory_recent` 全源状态：`opencode=ok`、`claude_code=ok`、`dsh=ok`、
`hermes=ok`、`workbuddy=ok`、`codex=empty`；`contract_version=4`。

## 7. 未做项

- 套件仓（`C:/Project/agent-suite`）的 dist 同步与提交由另一任务负责。
- 部署机未更新；未执行远端发布。
- 未重启、未重配任何宿主；安装时只停止了 `agent-memory.exe mcp` 子进程。
- 未把本机 `credential-triage.md` 等未跟踪运维记录提交到公开仓库。
