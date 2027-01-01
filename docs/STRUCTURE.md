# 文档结构与文件治理

> 本文件只解决“文档在哪、为何这样分”。AI Agent 行为入口以 [../AGENTS.md](../AGENTS.md) 为准。

## 索引

| 要了解 | 文件 |
|---|---|
| 系统边界与构建 | [overview.md](overview.md) |
| 采集 | [capture.md](capture.md) |
| 召回与索引 | [recall.md](recall.md) |
| 学习库/任务 | [learning.md](learning.md) |
| 多项目共用工作方法 | [接入、维护和撤回](../scripts/workflows/README.md) · [正式交付与现场核查](reports/2026/20261227-workflow-rollout.md) · [套件与真实任务](reports/2026/20261227-workflow-release.md) · [早期试点](reports/2026/20261227-workflow-delivery.md) |
| Suite Recall P1–P3 离线经验治理 | [suite-recall.md](suite-recall.md) |
| Grounding | [grounding.md](grounding.md) |
| 传输与宿主接线 | [transports.md](transports.md) |
| 治理实现 | [governance-impl.md](governance-impl.md) |
| CLI | [cli.md](cli.md) |
| 存储/账本/门禁 | [storage.md](storage.md) |
| 部署与发布 | [deployment.md](deployment.md) |
| 查开发经历、复现实验、找回工作树与回退包 | [开发归档与恢复](governance/development-archive.md) |
| 治理合同 | [governance.md](governance.md) |
| 当前状态 | [CURRENT.md](CURRENT.md) |
| 变更记录 | [CHANGELOG.md](CHANGELOG.md) |
| 审计清单 | [audit-checklist.md](audit-checklist.md) |
| README 迁移映射 | [migration-map.md](migration-map.md) |
| 文档迁移报告 | [migration.md](migration.md) |
| 发布 0.3.10 | [持续写入中的升级与验证](releases/0.3.10.md) · [验收计划](plans/completed/20270101-live-upgrade.md) · [维护与恢复](deployment.md) |
| 发布 0.3.9 | [构建、升级和验收边界](releases/0.3.9.md) · [迁移计划](plans/active/20261229-smooth-upgrade.md) · [归档补缺与回读](recall.md) |
| 发布 0.3.8 | [releases/0.3.8.md](releases/0.3.8.md) |
| 发布 0.3.7 | [releases/0.3.7.md](releases/0.3.7.md) |
| 发布 0.3.6 | [releases/0.3.6.md](releases/0.3.6.md) |
| 发布 0.3.5 | [releases/0.3.5.md](releases/0.3.5.md) |
| 发布 0.3.4 | [releases/0.3.4.md](releases/0.3.4.md) |
| 发布 0.3.3 | [releases/0.3.3.md](releases/0.3.3.md) |
| 发布 0.3.2 | [releases/0.3.2.md](releases/0.3.2.md) |
| 发布 0.3.1 | [releases/0.3.1.md](releases/0.3.1.md) |
| 发布 0.3.0 | [releases/0.3.0.md](releases/0.3.0.md) |
| 发布 0.2.6 | [releases/0.2.6.md](releases/0.2.6.md) |
| 发布 0.2.5 | [releases/0.2.5.md](releases/0.2.5.md) |
| 计划 | [plans/](plans/) |
| 已完成计划 | [plans/completed/](plans/completed/) |
| 防漂移治理 | [governance/DRIFT.md](governance/DRIFT.md) |
| 完成审计清单 | [governance/COMPLETION-AUDIT.md](governance/COMPLETION-AUDIT.md) |
| 治理盘点（2026-12-11） | [governance/inventory-20261211.md](governance/inventory-20261211.md) |
| 回忆提示验证、对照题与程序检查 | [reports/2026/20261224-context-budget.md](reports/2026/20261224-context-budget.md) |
| 一次性报告 | [reports/](reports/) |
| Bugfix 模板 | [problems/bugfix/](problems/bugfix/) |

## 文件治理

- 新事实先判断归属：行为约束 → AGENTS；设计原因 → overview/专题；命令 → deployment/cli；历史 → CHANGELOG。
- 一个事实只保留一个权威位置；重复内容合并到权威位置，其他位置留链接。
- 专题按主题聚合（capture/recall/learning/grounding/transports/cli/storage），不按日期堆流水。
- 删除前确认已迁移；不留“已废弃”标注；历史由 CHANGELOG 与 git log 承担。
- 每个 docs 文件必须有明确读者问题；无法回答“为什么”的文件不保留。
- 一次性报告/草稿放 `docs/reports/<year>/`，文件名去掉 `am-`/`suite-` 前缀；根目录只保留白名单文件。
- 计划完成后立即移入 `docs/plans/completed/`，`docs/plans/active/` 只留未完成项。
- 版本/发布/交付改动后运行 `scripts/check-drift.ps1`；规则见 [governance/DRIFT.md](governance/DRIFT.md)。

## 历史追溯

- 文件级：`git log -- <path>`；行级：`git blame <path>`。
- 发布/契约变化：`docs/CHANGELOG.md` 与 `docs/releases/`。

## 本地实验与归档

- 正式源码保留在各自的 Git 仓库。跨仓实验用独立的本地工作目录，在 lab 下按日期和主题分组，记录基线提交、命令和结果。
- 重要发布或研究阶段收尾按[开发归档与恢复](governance/development-archive.md)执行。在维护机核对私有归档盘，再从 `<archive-drive>/Project-Archives/agent-memory/README.md` 进入对应快照。
- 工具、虚拟机交换目录与实验分开管理。清理前检查工作树、计划任务、挂载及运行引用。私有归档、历史会话、凭据与本机路径不得进入发布包或 Git。
