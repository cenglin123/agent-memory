# 文档与工程审计清单

> 定期或完工前按本清单核对；深度审计由独立视角执行。候选/债务在“审计记录”之前登记。

## 1. 机械检查

- [ ] `python scripts/check_all.py --quiet` 全部通过。
- [ ] `python scripts/audit.py check` 无 dead link / structure orphan。
- [ ] `python scripts/maintain.py --check` 通过；记忆索引已刷新。
- [ ] `AGENTS.md` ≤250 行；README ≤250 行。
- [ ] 所有 docs 文件在 `STRUCTURE.md` 登记（plans/bugfix 例外）。

## 2. 内容与命令

- [ ] README/AGENTS 的构建、测试、安装命令与仓库事实一致。
- [ ] 迁移内容无删改；原命令、路径、契约仍在对应专题。
- [ ] 没有指导注释、未填 `[占位符]` 或指向未生成文件的链接。
- [ ] 发布说明在 `docs/releases/`，与版本/提交一致。

## 3. 安全与边界

- [ ] 文档任务未改 Rust 逻辑、未升版本、未发布、未装机。
- [ ] 未写入真实会话根/源库；未提交生成物。
- [ ] 无真实凭据；用户路径使用 `<user-home>`。

## 4. 独立验收

- [ ] 重要发布和研究阶段的[开发档案](governance/development-archive.md)从入口可达，恢复路径指向隔离副本。未验或受限项目已在交接中说明。

- [ ] 新上下文 reviewer 仅看 `AGENTS.md` 能回答：项目做什么、不能改什么、完工做什么、复杂任务去哪。
- [ ] 按 README 从零构建/运行一次；命令成功。
- [ ] reviewer 核对内容丢失、链接失效、命令失真；结论随交付记录。

## 审计记录

- [0.3.6 Windows 构建](releases/0.3.6.md)的公开源码范围和向导核心升级路径通过独立只读复核。测试复核发现 Windows 进程可能提前返回，回归用例要求 PowerShell 和 Bash 都返回完整的索引成功报告。

- 2026-12-06：IAD 文档迁移完成机械检查与独立入口测试；独立复查 **PASS**，结论与哈希证据见 [docs/migration.md](migration.md)。

- OpenCode 索引健康检查的时差、时间缺失、探测超限和恢复通过独立源码复核。合成数据和三机验收范围见[验收记录](plans/completed/20261226-index-health.md)。

- [开发归档与接手恢复](plans/completed/20261230-development-archive.md)文档增量独立复核 PASS。索引与全量摘要、试恢复和跨仓交接入口已核对。日常仓的原有构建差异见记录。
