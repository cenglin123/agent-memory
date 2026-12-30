# 当前任务状态

> 只记录“人可以看到什么、接下来做什么”，不写历史流水。

## 当前任务

[Windows 0.3.9 候选](releases/0.3.9.md)已完成本机隔离复验，暂缓发布。百万向量首次检查、大归档和知识库的部分请求超时延目标，首组宿主有一处完整引用不一致。真实主从机、知识库真混合、实际调度、远端 CI 和渠道回下载等检查见[升级验收计划](plans/active/20261229-smooth-upgrade.md)。继续保留正式版本与恢复材料。

[Windows 0.3.8 阶段版本](releases/0.3.8.md)面向同一可信账户。保留现有配置，升级后刷新索引并确认撤权。
使用旧版本时请先阅读[升级与回退说明](deployment.md)。经验自动晋升和默认检索策略保持冻结。

[共享方法正式交付与小范围接入](reports/2026/20261227-workflow-rollout.md)已在两处开发项目试用。知识库只在隔离的授权副本上使用。

[多项目共用工作方法](reports/2026/20261227-workflow-release.md)可随 Windows 套件选装。按[操作指南](../scripts/workflows/README.md)绑定项目，日常按需查询。默认直接维护正文。

[索引健康检查](plans/completed/20261226-index-health.md)在 0.3.6 中提供 `source_lag_seconds`。查看 OpenCode 消息类型的源侧时间差时，请按[字段说明](recall.md)区分实时探测、搜索快照和未知值。

[回忆提示与工具校验实测](reports/2026/20261224-context-budget.md)覆盖本地模型的工具选择、按会话查证及引用传递。相关校验和提示已纳入 [0.3.6 构建](releases/0.3.6.md)。

[跨宿主决策与经验回忆](plans/active/20261217-distributable-memory.md)已纳入 Windows RC23b 的 AM 实现，并限制 evidence 的目录检查只使用进程工作目录。接收端通过 [v3 自动回忆配置](recall.md)控制来源和项目映射。RC23b 组件版本为 0.3.4。当前源码版本为 0.3.9，Windows 分发遵循[版本与构建规则](deployment.md)。三台设备的隔离回读有测试记录。候选的本机三宿主模型实测见[构建记录](releases/0.3.9.md)。其他设备和非 Windows 接收端仍需单独验证。

仓库治理与防漂移（`AM-REPO-GOVERNANCE-20261211`）：一次性报告已归档到
[docs/reports/2026/](reports/2026/)，已完成计划已移入
[plans/completed/](plans/completed/)，漂移检查见
[docs/governance/DRIFT.md](governance/DRIFT.md)。已发布 Windows 核心的版本与校验值见 [0.3.8 构建记录](releases/0.3.8.md)。

## 当前模式

小步提交、每类改动单独 commit；完工以 `cargo test --offline --tests`、
`python scripts/check_all.py --quiet`、`python scripts/audit.py check` 和
`scripts/check-drift.ps1` 为准。

## 下一步

1. 核对 0.3.9 收件及读回证据，跟踪[已按 0.3.8 使用范围分类的盲审项](releases/0.3.8.md)及原记录中的范围外风险。原记录见
   [plans/active/20261210-blind-audit-full-system.md](plans/active/20261210-blind-audit-full-system.md)。
2. 每次版本/发布/交付变更后跑 `scripts/check-drift.ps1`，FAIL 先修再继续。

## 系统形态（当前架构事实）

- **活索引**：schema 版本 `6`，内置 SQLite `3.54.1`，窄表附加二级索引；重建发布 `fts-g<N>.sqlite` 代 + `current.json` 原子指针；`mmap_size` 仅设于 AM 自有缓存；`index.lock` 以 `LockFileEx`/`flock` + `(pid, creation_time)` 认领。
- **暖 MCP 运行时**（`McpRuntime`）：配置按文件戳校验并原子重载，常驻 `VectorCache`，查询嵌入有界 LRU，每根一个专用线程 `SnapshotWatcher`，原生 loopback HTTP/1.1 keep-alive Ollama 客户端，可选 `kb-ask-worker@1` 暖 stdio worker。
- **多核确定性管线**：`index_all` / `capture_all` / `compact` / `scrub` / `audit_scan` / `replay` 按 `min(cores, cap)` 扇出、按输入序归并；线程本地复用 zstd 上下文；SQLite 基线分块流式采集；向量打分运行时分发 AVX2，可移植参考位等同（详见 [recall.md](recall.md)、[storage.md](storage.md)）。
- **发布构建**：`lto="fat"`、`codegen-units=1`、`strip="symbols"`、`panic="unwind"`；`LIBSQLITE3_FLAGS` 含 `SQLITE_THREADSAFE=1`；`mimalloc` 仅作 CLI 全局分配器，受 `/Brepro` 双构建、静态 CRT 与零 GUI DLL 门禁约束。

## 已知边界

冻结契约不动：`CONTRACT_VERSION=4`、`KB_CONTRACT_VERSION=1`、Hermes D 载体观测、只读宿主源、恢复只写副本、静态 CRT、`/Brepro` 双构建 SHA-256。
