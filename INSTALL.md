# agent-memory 单组件安装指南

本目录是 agent-memory 的**单组件根**：CLI/MCP 源码、预编译分发物与最小安装脚本。
它不是完整 agent 套件——统一回忆接入（64）、完工审计（90）、宿主开场简报插件、
语义/知识库的 Python 依赖都在套件侧，不在本仓库。

## 前置

- Windows x64，PowerShell 5.1 或 7；目标机不需要 Rust/Python/Node（只消费预编译二进制）。
- `assets/dist/agent-memory/agent-memory.exe` 必须本地就位。**exe 不入 Git**
  （.gitignore 排除），fresh clone 只有 build-manifest.json、LICENSE、NOTICE。
  单独安装时，从 [GitHub Release v0.3.5](https://github.com/cenglin123/agent-memory/releases/tag/v0.3.5)
  下载 `agent-memory.exe` 到上述目录，或从同版完整套件的对应目录复制。
  文件应为 18,939,392 字节，SHA-256 为
  `73a0ef9f13e8b43fb0e0067ded046ae1e38825c516e2ea360c926bedfbfd0fda`。
  在仓库根目录运行 `Get-FileHash -Algorithm SHA256 .\assets\dist\agent-memory\agent-memory.exe` 核对后再运行。

## 更新技能

- 同版核心也可以单独更新技能。独立使用时，从上述 Release 下载 `agent-memory-skill-0.3.5.zip`，校验后解压。将含 `SKILL.md` 和 `references` 的整个 `agent-memory` 目录作为技能来源，按宿主方式加载。
- 使用套件或 cc-switch 管理技能时，通过原有管理入口同步。运维托管的设备通过运维客户端更新。不要用独立技能包覆盖受管目录。

## 升级与回滚注意（0.3.5 / 0.3.4 / 0.3.3 / 0.3.2 / 0.3.1 / 0.3.0 / 0.2.6）

- **从 0.3.4 升级至 0.3.5** 时，回忆接口仍为 4，全文索引仍为 6。原有 v1、v2 配置可继续使用。启用 [v3 来源与项目绑定](docs/recall.md)前先备份配置，回滚到旧程序时一并恢复旧配置。

- **从 0.3.3 升级至 0.3.4**：`INDEX_SCHEMA_VERSION` 由 5 升至 6，FTS 布局改为
  代际版本（`fts-g<N>.sqlite` + `current.json`）；首次普通 `index` 会整源重建
  （`index_schema_changed`），重建完成前需要索引的检索报 `INDEX_REQUIRED` /
  `INDEX_STALE` 并回落扫描。`contract_version = 4`、`learning.db` 与源文件格式
  不变。整对象读取上限 `MAX_OBJECT_DECODE_BYTES`（64 MiB）只影响显式
  `memory_read` / 附件读取；记录窗口读回为流式，不受 carrier 大小限制。

- **从 0.3.2 升级至 0.3.3**：`INDEX_SCHEMA_VERSION` 升至 5，并加入 `redact-2`
  脱敏身份；首次普通 `index` 会整源重建（`index_schema_changed` /
  `redaction_changed`），清除旧索引中可能存在的明文，重建完成前需要索引的
  检索报 `INDEX_REQUIRED` / `INDEX_STALE` 并回落扫描。`contract_version = 4`、
  `learning.db` 与源文件格式不变，无需数据迁移；修改 `redact` /
  `redact_patterns` 同样触发整源重建。

- **从 0.3.1 升级至 0.3.2**：`INDEX_SCHEMA_VERSION` 升至 4（新增
  `session_titles` 标题索引）；首次普通 `index` 会按既有机制整源重建
  （`index_schema_changed`），重建完成前需要索引的检索报 `INDEX_REQUIRED` /
  `INDEX_STALE` 并回落扫描。`contract_version = 4`、`learning.db` 与源文件格式
  不变，无需数据迁移。

- **从 0.3.0 升级至 0.3.1**：新增 `workbuddy` 源（`workbuddy-jsonl-v1`）及载体/回读加固；
  既有 recall（`contract_version = 4`）、OpenCode `fts.sqlite`、`learning.db` schema 不变。
  普通增量 `index` 不会因升级本身强制重建；新增 WorkBuddy 源首次索引只写该源自己的索引。

- **从 0.2.6 升级至 0.3.0**：0.3.0 仅新增只读 `agent-memory audit-tcf` 校验器与 TCF 工作态
  Skill 指南，不修改既有 grounding / recall（`contract_version = 4`）/ OpenCode `fts.sqlite`
  （`doc_keys` v3）/ `learning.db` schema 与契约；与 0.2.6 之间升降级无需重建索引。
- **从 0.2.5 直接升级至 0.2.6/0.3.0**：首次运行普通增量 `agent-memory index`（含后台定时任务）
  会对旧版 OpenCode V2 `fts.sqlite` 原位迁移 `doc_keys` 至 v3，并因
  `projector_version_changed` 自动触发全量重建、写入 `reasoning` 单元（不会拒绝或提示
  `--rebuild`）。
- 如需保留降级回 0.2.5 的能力，**必须在换装或首次运行 0.2.6/0.3.0 `index` 之前**，先用 SQLite
  `VACUUM INTO` 留存 P0 之前的 OpenCode 一致性索引快照 `fts-pre-p0.sqlite`。
- 降级回 0.2.5 时须**同时恢复旧二进制与 `fts-pre-p0.sqlite` 快照**（不能只换回旧二进制）。

## 安装与校验

```powershell
# 先安装
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1
# 检查已安装的核心，版本应为 agent-memory 0.3.5
& "$env:USERPROFILE\.agent-memory\bin\agent-memory.exe" --version
& "$env:USERPROFILE\.agent-memory\bin\agent-memory.exe" --help
```

- 安装目标 `%USERPROFILE%\.agent-memory\bin\agent-memory.exe` 与语义辅助脚本
  `recall_embedding.py`；空运行时根 `%USERPROFILE%\.session-evidence`；学习底座
  `.agent-memory\learning`。不采集、不绑定知识库、不改 PATH。
- 完整套件提供额外的安装后检查，在套件根目录运行 `powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1 -CheckOnly`。单组件源码缺少 `test-suite-secrets.ps1`，该检查会报告失败。上面的版本与帮助命令只验证核心能否启动。
  未安装或哈希失配的 UserRoot 也会使检查返回 1。`-UserRoot <临时绝对路径>` 可指向隔离根。
- `-SuiteRoot` 缺省即本仓库根；本文件（INSTALL.md）是 61 要求的根目录契约标记。
- 替换被宿主进程占用的二进制时安装器拒绝并列出占用者；退出宿主后重跑，不强杀。

## 与完整套件的边界

- 生产机推荐用**完整套件**的 61 安装：套件安装器带版本/构建身份判定
  （同哈希幂等；降级与同版本异哈希默认拒绝，显式 -AllowDowngrade 才覆盖），
  并把分发物清单原件持久化到 `.agent-memory/build-manifest.json`。
  本仓库 assets/scripts/ 是 vendored 快照，可能滞后于套件；同步走套件
  sync-agent-memory.ps1，属另行任务。
- recall.json 生成、宿主 MCP/简报接线、语义侧车与知识库依赖：运行套件 64/15/90。
- 62 离线验收依赖 90 与宿主模块，只在完整套件根运行；本根不运行 62。
- 目标机不现场构建 Rust；安装期不采集真实会话（采集须另行授权）。
