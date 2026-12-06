# agent-memory 项目入口

本仓是 **agent-memory**（AM）：本机会话证据归档与统一回忆（`memory_search` / `memory_read` / `memory_recent` / brief）的 Rust 实现，通过 MCP 暴露给 Claude Code、OpenCode、Codex、DSH、Hermes 等宿主。运行时只读，不写入宿主源数据。

## 快速开始

要求：Windows x64、Rust 1.99.0（`agent-memory/rust-toolchain.toml`）、Python 3.11+、PowerShell 5.1/7。`--offline` 需要本机已有 Cargo 依赖缓存；fresh clone 首次可去掉 `--offline` 让 Cargo 拉取。

### 源码测试（仓库根）

```powershell
Push-Location agent-memory
cargo fmt --check
cargo test --offline --tests
cargo test --no-fail-fast --features test-hooks
cargo clippy --all-targets
Pop-Location
```

### 构建分发物（仓库根）

```powershell
powershell -ExecutionPolicy Bypass -File agent-memory/build/build-release.ps1
```

`assets/dist/agent-memory/` 的 exe 不入 Git；fresh clone 只有 manifest。获取/校验方式见 [INSTALL.md](INSTALL.md)。

### 安装与安装后校验（仓库根）

顺序必须是 **准备分发物 → 安装 → `-CheckOnly`**。`-CheckOnly` 检查的是已安装文件与运行时根，空安装根返回 1 属预期。

```powershell
# 1) 先按上节构建，或从 Release/套件取得匹配 manifest 的 exe
# 2) 安装
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1
# 3) 安装后校验
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1 -CheckOnly
```

安装目标：`%USERPROFILE%\.agent-memory\bin\agent-memory.exe`，运行时根 `%USERPROFILE%\.session-evidence`，配置 `%USERPROFILE%\.agent-memory\recall.json`。单组件安装不采集真实会话；真实采集须另行明确授权。

`62`/`63` 虽是本仓脚本，但依赖完整套件的 `90-audit.ps1` 等文件，只在**完整套件根**运行；本仓的 `61` 是单组件安装入口。完整边界见 [INSTALL.md](INSTALL.md)“与完整套件的边界”，宿主接线见 [docs/deployment.md](docs/deployment.md)。

## CLI 摘要

```text
agent-memory init|capture|capture-all|status|coverage|read|scrub|replay
agent-memory index|index-digest|index-health
agent-memory memory_search|memory_read|memory_recent
agent-memory session export|session restore
agent-memory learning ...|tasks ...|mcp|pointer|eval-recall
```

完整参数见 [docs/cli.md](docs/cli.md)；连接、导出/恢复见 [docs/deployment.md](docs/deployment.md)。

## 文档

- 文档索引与文件治理：[docs/STRUCTURE.md](docs/STRUCTURE.md)
- 系统边界与设计取舍：[docs/overview.md](docs/overview.md)
- 当前任务状态：[docs/CURRENT.md](docs/CURRENT.md)
- 变更记录：[docs/CHANGELOG.md](docs/CHANGELOG.md)
- 审计清单：[docs/audit-checklist.md](docs/audit-checklist.md)
- 部署与宿主接入：[docs/deployment.md](docs/deployment.md)
- 治理合同：[docs/governance.md](docs/governance.md)
- 计划：[docs/plans/](docs/plans/)
- 迁移映射：[docs/migration-map.md](docs/migration-map.md)
- 迁移报告：[docs/migration.md](docs/migration.md)
- 主题章节：`docs/{capture,recall,learning,grounding,transports,cli,storage}.md`；发布说明：`docs/releases/`

## AI Agent 协作

任何 AI Agent 先读 [AGENTS.md](AGENTS.md)（唯一行为入口），再按导航读取专题；README 只保留人类入口。

## 许可

见 `agent-memory/LICENSE` 与 `agent-memory/NOTICE`（上游 cc-switch v4.0.20 session_manager，MIT）。
