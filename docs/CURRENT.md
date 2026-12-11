# 当前任务状态

> 只记录“人可以看到什么、接下来做什么”，不写历史流水。

## 当前任务

仓库治理与防漂移（`AM-REPO-GOVERNANCE-20261211`）：一次性报告已归档到
[docs/reports/2026/](reports/2026/)，已完成计划已移入
[plans/completed/](plans/completed/)，漂移检查见
[docs/governance/DRIFT.md](governance/DRIFT.md)。0.3.4 已发布。

## 当前模式

小步提交、每类改动单独 commit；完工以 `cargo test --offline --tests`、
`python scripts/check_all.py --quiet`、`python scripts/audit.py check` 和
`scripts/check-drift.ps1` 为准。

## 当前负责人

本会话 opencode `ses_da4f65371ffe3X3N4UepwH1Q0r`。

## 下一步

1. 全系统盲审剩余 11 项（#1–#6、#8–#12）：见
   [plans/active/20261210-blind-audit-full-system.md](plans/active/20261210-blind-audit-full-system.md)。
2. 每次版本/发布/交付变更后跑 `scripts/check-drift.ps1`，FAIL 先修再继续。

## 系统形态（当前架构事实）

- **活索引**：schema 版本 `6`，内置 SQLite `3.54.1`，窄表附加二级索引；重建发布 `fts-g<N>.sqlite` 代 + `current.json` 原子指针；`mmap_size` 仅设于 AM 自有缓存；`index.lock` 以 `LockFileEx`/`flock` + `(pid, creation_time)` 认领。
- **暖 MCP 运行时**（`McpRuntime`）：配置按文件戳校验并原子重载，常驻 `VectorCache`，查询嵌入有界 LRU，每根一个专用线程 `SnapshotWatcher`，原生 loopback HTTP/1.1 keep-alive Ollama 客户端，可选 `kb-ask-worker@1` 暖 stdio worker。
- **多核确定性管线**：`index_all` / `capture_all` / `compact` / `scrub` / `audit_scan` / `replay` 按 `min(cores, cap)` 扇出、按输入序归并；线程本地复用 zstd 上下文；SQLite 基线分块流式采集；向量打分运行时分发 AVX2，可移植参考位等同（详见 [recall.md](recall.md)、[storage.md](storage.md)）。
- **发布构建**：`lto="fat"`、`codegen-units=1`、`strip="symbols"`、`panic="unwind"`；`LIBSQLITE3_FLAGS` 含 `SQLITE_THREADSAFE=1`；`mimalloc` 仅作 CLI 全局分配器，受 `/Brepro` 双构建、静态 CRT 与零 GUI DLL 门禁约束。

## 已知边界

冻结契约不动：`CONTRACT_VERSION=4`、`KB_CONTRACT_VERSION=1`、Hermes D 载体观测、只读宿主源、恢复只写副本、静态 CRT、`/Brepro` 双构建 SHA-256。
