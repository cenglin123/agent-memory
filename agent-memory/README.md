# agent-memory（Rust crate）

本目录是 **agent-memory** 的 Rust 实现：本机会话证据归档、统一回忆与检索（`memory_search` / `memory_read` / `memory_recent`），通过 MCP 暴露给 Claude Code、OpenCode、Codex、DSH、Hermes 等宿主。安装与项目级说明见仓库根 [README](../README.md)；专题文档在 [../docs/](../docs/)。

当前版本 **0.3.0**（Stage 3B：`audit-tcf` 只读工作上下文校验 + TCF Skill）。完整发布说明在 [docs/releases/0.3.0.md](../docs/releases/0.3.0.md)。

## 隔离边界

- 不提供默认真实会话根：每条源路径必须显式配置；测试只使用临时根。
- 运行时只读宿主源库/日志；`capture`/`index`/`export` 不写入源库。
- `memory_read` 只读回显式 ref；`session restore` 只写副本，配置活库及其别名拒写。
- 凭据不进入交付物与运行时配置；对象扫描只报计数，不输出匹配内容。

## 构建与测试

```powershell
cargo fmt --check
cargo test --offline --tests
cargo test --no-fail-fast --features test-hooks
cargo clippy --all-targets
```

工具链：`rust-toolchain.toml`（1.99.0 / x86_64-pc-windows-msvc，静态 CRT）。发布构建：

```powershell
powershell -ExecutionPolicy Bypass -File build/build-release.ps1
```

产物：`../assets/dist/agent-memory/agent-memory.exe` + `build-manifest.json`（记录源码提交与 SHA-256）。

## 目录

```text
agent-memory/          Rust crate（src、tests、build、docs、Cargo.*）
../assets/skills/      宿主 Skill（agent-memory）
../assets/scripts/     安装、审计、校验与共享脚本
../assets/dist/        预编译分发物
../docs/               项目文档体系（由根 README/AGENTS 导航）
```

## 快速使用

```powershell
& "$HOME\.agent-memory\bin\agent-memory.exe" memory_search --config "$HOME\.agent-memory\recall.json" --request "@request.json"
& "$HOME\.agent-memory\bin\agent-memory.exe" memory_recent --config "$HOME\.agent-memory\recall.json"
```

完整 CLI、请求字段、索引/导出/恢复见 [../docs/cli.md](../docs/cli.md)、[../docs/recall.md](../docs/recall.md)、[../docs/deployment.md](../docs/deployment.md)。

## 文档

- [../AGENTS.md](../AGENTS.md)：AI Agent 唯一行为入口
- [../docs/overview.md](../docs/overview.md)：系统边界与设计
- [../docs/STRUCTURE.md](../docs/STRUCTURE.md)：文档索引
- [../docs/deployment.md](../docs/deployment.md)：安装、宿主、发布
- [../docs/audit-checklist.md](../docs/audit-checklist.md)：审计清单
- [../docs/CURRENT.md](../docs/CURRENT.md) / [../docs/CHANGELOG.md](../docs/CHANGELOG.md)：状态与变更

## 许可

见 `LICENSE`、`NOTICE`；上游 cc-switch v4.0.20 session_manager（MIT）。
