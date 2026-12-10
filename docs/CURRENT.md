# 当前任务状态

> 只记录“人可以看到什么、接下来做什么”，不写历史流水。

## 当前任务

系统级稳定性与性能优化（Waves 0–3）：计划、授权范围与验收标准见 [plans/active/20261209-perf-stability-waves.md](plans/active/20261209-perf-stability-waves.md)。

## 当前模式

按 Wave 分包执行（OCSR 派发执行 + Codex 独立只读审计）；每包以定向验证与 `check_all` / `audit` 双门禁收口，全部 Wave 审计通过后计划移入 `plans/completed/`。

## 当前负责人

本会话 opencode `ses_da4f65371ffe3X3N4UepwH1Q0r`（接手 Antigravity 会话 `373a2c59-2ee5-46b4-824a-bc1267366ca6` 的 Waves 0–3 收口；独立审计由 codex `gpt-6.2-sol` 承担）。

## 下一步

1. Wave 3 收尾：文档与 CHANGELOG 同步，定向验证全部退出 0。
2. Codex `gpt-6.2-sol` 只读审计逐 Wave 出结论；阻断问题修复闭环。
3. 审计通过后计划移入 `plans/completed/`，状态 `done`。

## 系统形态（当前架构事实）

- **活索引**：schema 版本 `6`，内置 SQLite `3.54.1`，窄表附加二级索引；重建发布 `fts-g<N>.sqlite` 代 + `current.json` 原子指针；`mmap_size` 仅设于 AM 自有缓存；`index.lock` 以 `LockFileEx`/`flock` + `(pid, creation_time)` 认领。
- **暖 MCP 运行时**（`McpRuntime`）：配置按文件戳校验并原子重载，常驻 `VectorCache`，查询嵌入有界 LRU，每根一个专用线程 `SnapshotWatcher`，原生 loopback HTTP/1.1 keep-alive Ollama 客户端，可选 `kb-ask-worker@1` 暖 stdio worker。
- **多核确定性管线**：`index_all` / `capture_all` / `compact` / `scrub` / `audit_scan` / `replay` 按 `min(cores, cap)` 扇出、按输入序归并；线程本地复用 zstd 上下文；SQLite 基线分块流式采集；向量打分运行时分发 AVX2，可移植参考位等同（详见 [recall.md](recall.md)、[storage.md](storage.md)）。
- **发布构建**：`lto="fat"`、`codegen-units=1`、`strip="symbols"`、`panic="unwind"`；`LIBSQLITE3_FLAGS` 含 `SQLITE_THREADSAFE=1`；`mimalloc` 仅作 CLI 全局分配器，受 `/Brepro` 双构建、静态 CRT 与零 GUI DLL 门禁约束。

## 已知边界

冻结契约不动：`CONTRACT_VERSION=4`、`KB_CONTRACT_VERSION=1`、Hermes D 载体观测、只读宿主源、恢复只写副本、静态 CRT、`/Brepro` 双构建 SHA-256。
