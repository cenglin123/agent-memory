# 部署与宿主接入

> 安装、发布与宿主接线的事实入口。构建与测试命令以根 README/`AGENTS.md` 为准；本文件只管“装到哪里、如何接”。

## 本机运行时

| 对象 | 位置 |
|---|---|
| 二进制 | `%USERPROFILE%\.agent-memory\bin\agent-memory.exe` |
| 运行时根 | `%USERPROFILE%\.session-evidence`（archive/state/logs/locks） |
| 配置 | `%USERPROFILE%\.agent-memory\recall.json` |
| 文档/学习库 | `%USERPROFILE%\.agent-memory\learning\learning.db` |

安装脚本（仓库根；顺序：准备分发物 → 安装 → 安装后校验）：

```powershell
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1 -CheckOnly
```

`-CheckOnly` 检查已安装文件与运行时根；空安装根返回 1 属预期。安装脚本拒绝覆盖运行中的同名二进制；需要替换时先停止相关进程。`62`/`63` 虽在本仓，但依赖完整套件的 `90-audit.ps1` 等文件，只在**完整套件根**运行，不在单组件根运行。

## 发布构建

```powershell
powershell -ExecutionPolicy Bypass -File agent-memory/build/build-release.ps1
```

产物：`assets/dist/agent-memory/agent-memory.exe` + `build-manifest.json`（记录源码提交、哈希与构建参数）。谱系校验要求构建输入一致且 `source.commit` 是当前 HEAD 的祖先（允许发布记录提交在构建提交之后）；发布说明放 `docs/releases/`。

## 宿主接线

> 以下插件/脚本属于**完整套件**或宿主自身配置；本单组件仓只提供 AM 二进制与 MCP。

- **Claude Code**：SessionStart hook 注入 brief/recent；脚本与配置见 `docs/transports.md`。
- **OpenCode**：插件 `assets/opencode/plugins/agent-memory-brief/`；MCP 配置在宿主侧，AM 只读。
- **Codex**：`recall_brief_hook.py` + hooks.json；信任记录在宿主 config。
- **DSH**：首 prompt 插件 `assets/dsh/plugins/agent-memory-brief/`。
- **WorkBuddy / Hermes**：各自 brief hook/plugin；见 `docs/transports.md`。
- **MCP**：`agent-memory mcp --config <recall.json>`；`memory_search` / `memory_read` / `memory_recent` / `memory_qualified` / `tasks_*` 只读。

## 多源配置

同一份 `recall.json` 可显式加入 OpenCode、Codex、Claude Code、DSH、Hermes 等源。`sources[].index` 默认 true；设为 false 时定时/手动 `index` 跳过该源的全文与向量缓存（`skipped_index_opt_out`），不改变读取权限、`memory_recent` 与 `memory_read`。

## 发布边界

文档迁移、源码通过测试、发布构建、装机与部署是四个独立状态；本仓文档任务只验证前两者，不自动发布或替换运行时。
