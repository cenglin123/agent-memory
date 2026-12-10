# agent-memory 0.2.5 发布报告

发布日期：2026-12-02（Asia/Shanghai）
发布范围：Hermes 载体级观测 D-1..D-4（审计 PASS 对象 `8f89b9a`）。

## 1. 版本与提交

| 项 | 值 |
|---|---|
| 版本 | `0.2.5` |
| 源码版本提交 | `5d70840932dd2a12b28a1cf8337ec67e7932fcfa`（`chore(release): prepare agent-memory 0.2.5`） |
| 分发提交 | `0ebfede735cdffab52f70e59deda6dcba3c958bb`（`chore(release): record reproducible 0.2.5 distribution`） |
| tag | `v0.2.5` → `0ebfede735cdffab52f70e59deda6dcba3c958bb` |
| master | 已推送至 `origin/master`（`aa31439..0ebfede`） |
| GitHub Release | <https://github.com/cenglin123/agent-memory/releases/tag/v0.2.5> |

版本与变更记录：`agent-memory/Cargo.toml`、`agent-memory/Cargo.lock` 升 `0.2.5`；新增根 `CHANGELOG.md`；`agent-memory/README.md` 增 0.2.5/Hermes D 章节；`INSTALL.md` 指向 v0.2.5 资产与哈希。

## 2. 质量门

```text
cargo test --no-fail-fast                         -> 0 failed
cargo test --features test-hooks --no-fail-fast   -> 0 failed（D 矩阵 62 passed / 0 ignored）
cargo clippy --all-targets --features test-hooks  -> exit 0
```

- 本轮新增/重写文件已单独 rustfmt；`cargo fmt --check` 对本轮文件无 Diff。全仓 fmt 仍有 HEAD 既有漂移（未改无关文件）。
- Unix-only 用例（A1u/A4b/A18）本机未执行。

## 3. 构建（静态 CRT，双构建可复现）

```text
build-release.ps1（首建）:
  source HEAD 5d70840；tree clean；124 files；treeSha256 8505727fd9a3b3b475f4c7991eb683853980c71c24c0220e5e988101f5184572
  RUSTFLAGS=-C target-feature=+crt-static -C link-arg=/Brepro
  可复现双构建：SHA256 一致 1ec0a799498be14b7ef7a07a1d211898e55ef7b8a39d72b16ab45099cc3c53d7
  导入表：api-ms-win-core-synch-l1-2-0.dll, bcryptprimitives.dll, KERNEL32.dll, ntdll.dll
  冒烟：help / version / init / status 通过
build-release.ps1 -Verify:
  VERIFY OK（重建与 build-manifest.json 一致，静态 CRT，commit 5d70840（HEAD 祖先））
```

| 资产 | 字节 | SHA-256 |
|---|---|---|
| `agent-memory.exe` | 15,888,896 | `1ec0a799498be14b7ef7a07a1d211898e55ef7b8a39d72b16ab45099cc3c53d7` |
| `build-manifest.json` | 1,768 | `4dc74cebacea97a5b94d0e458d54e1e34fcd17a3f5cde3c63d18a96a9b23c85c` |

Release 已上传这两个资产；`gh release view` 的 digest 与上表一致。

## 4. 本机安装

| 步骤 | 结果 |
|---|---|
| 从 Release 取资产 | `agent-memory.exe` 15,888,896 B / `1ec0a799…53d7`；manifest `4dc74ceb…c85c`，下载后哈希复核一致 |
| 备份 0.2.4 | `<user-home>\.agent-memory\backup\pre-0.2.5-20261202-092517\`（exe 15,853,568 B + build-manifest.json + install.json） |
| 停止进程 | 只停 `agent-memory.exe mcp`：PID 34132 / 36712 / 44860；未动 python/opencode-cli，未重启宿主 |
| 安装 | 套件 61 原子替换（staged + hash + Move-Item）；安装 exe 哈希 `1ec0a799…53d7` |
| manifest/install.json | 复制 0.2.5 `build-manifest.json` 到 `~/.agent-memory/build-manifest.json`；`install.json` 写 `version=0.2.5`、`sourceTag=v0.2.5`、`sourceCommit=5d70840…`、`previous=0.2.4 + backup` |
| 版本确认 | `agent-memory --version` → `agent-memory 0.2.5` |

安装后哈希：`<user-home>\.agent-memory\bin\agent-memory.exe` = `1ec0a799498be14b7ef7a07a1d211898e55ef7b8a39d72b16ab45099cc3c53d7`。

**MCP 重生**：三个旧 MCP 子进程已停止；随后从已安装的 0.2.5 启动了一个新的 MCP stdio 子进程并完成 `initialize` + `memory_search` + `memory_recent`，响应 `contract_version=3`、`isError=false`。宿主下一次 MCP 调用会自动重生 0.2.5 子进程。

## 5. 冒烟与 `source_status` 对比

### 5.1 Hermes（0.2.4 基线，同一查询 `agent`，仅 hermes）

```json
{"contract_version":2,"source_status":[{"source_id":"hermes","status":"ok","detail":{"sessions":2246,"messages":853,"resolved_mode":"legacy"}}]}
```

0.2.4 在该瞬时窗口未产生 `SIDE_EFFECT_VIOLATION`（无并发写），但也没有载体证据。

### 5.2 Hermes（0.2.5，同一查询）

```json
{
  "source_id": "hermes",
  "status": "ok",
  "detail": {
    "carrier": {
      "identity": "verified",
      "carrier": "state.db",
      "expected": {"volume_serial": 14469614188065519787, "file_id": "e44c3a00000017000000000000000000", "final_path": "//?/Volume{...}/Users/chenr/AppData/Local/hermes/state.db", "identity": "verified"},
      "signals": [],
      "observed": {"volume_serial": 14469614188065519787, "file_id": "e44c3a00000017000000000000000000", "final_path": "//?/Volume{...}/Users/chenr/AppData/Local/hermes/state.db", "identity": "verified"},
      "writer_activity": {"data_version": {"before": 2, "after": 2}, "changed": false, "observed": []},
      "after_sampling": "released",
      "aux": [
        {"rel": "state.db-wal", "state": "present"},
        {"rel": "state.db-shm", "state": "present"},
        {"rel": "state.db-journal", "state": "absent"}
      ]
    },
    "sessions": 2246,
    "messages": 853,
    "resolved_mode": "legacy"
  }
}
```

`hermes` 不再报 `SIDE_EFFECT_VIOLATION`：`status=ok`，`identity=verified`，`signals=[]`，`after_sampling=released`。

### 5.3 全源搜索（0.2.5）

`contract_version=3`，`results=2`，退出码 10（kb `partial/CONTENT_UNRESOLVED`，非 AM 回归）：

| source_id | status | code | reason | carrier.identity |
|---|---|---|---|---|
| opencode_instr | unavailable | KEY_MISSING | key_missing | — |
| kb | partial | CONTENT_UNRESOLVED | — | — |
| opencode | ok | — | — | — |
| codex | ok | — | — | — |
| claude_code | ok | — | — | — |
| dsh | ok | — | — | — |
| device | ok | — | — | — |
| hermes | ok | — | — | verified |

`opencode_instr` 仍为 `KEY_MISSING`（本机 `opencode.jsonc` 无 `instructions` 键，预期，不是回归）。

### 5.4 `memory_recent`

`contract_version=3`，`sessions=2`，`errors=0`；`hermes` 源 `status=ok`。

## 6. 套件 dist 同步

- 套件：`C:\Project\agent-suite`
- 同步 `assets/dist/agent-memory/`：manifest `4dc74ceb…c85c`、exe `1ec0a799…53d7`（exe 仍 gitignored，不入库）、LICENSE/NOTICE。
- `61-install-agent-memory.ps1 -SuiteRoot C:/Project/agent-suite -CheckOnly` → **exit 0**（二进制/辅助脚本/运行时/已持久清单全部一致）。
- 套件提交：`afad1dc dist: AM 0.2.5 (binary from public release, not tracked)`，已 push `main`。
- `64-install-recall.ps1 -CheckOnly`：AM 相关项通过；本机既有 `opencode-brief` 源/目标哈希不一致等 FAIL 与本次 0.2.5 无关（发布前已存在）。
- `90-audit.ps1` 未因本次发布额外执行；部署侧按通知运行。

## 7. 部署侧通知

`C:\Project\agent-suite\release\handoffs\notice-ccwm-as-cr-am025.md`（`/release/` 在套件中 gitignored，本地交付）。

内容包含：资产/哈希、只停 `agent-memory.exe mcp` 的升级方式、回滚到 0.2.4（`67993995…` + 本机备份路径）、验收点（hermes 无 `SIDE_EFFECT_VIOLATION`、61/64/90 基线）。

## 8. 约束遵守

- 未重启宿主；只停止 3 个 `agent-memory.exe mcp` 子进程，未强杀其它进程。
- 未改 RAG、未改知识库绑定、未执行真实采集。
- 未在部署机执行升级；部署机升级等待单独指令。
