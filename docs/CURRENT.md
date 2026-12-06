# 当前任务状态

> 只记录“人可以看到什么、接下来做什么”，不写历史流水。

## 当前任务

AM-DOCS-IAD-20261206：按 init-agent-docs（IAD）重建文档体系；把 `agent-memory/README.md` 的 5,677 行迁移到 `docs/` 专题；README/AGENTS 收敛，脚本与独立入口验收。

## 当前模式

分阶段（文档迁移 + 验收）；初始化进度唯一源为 [plans/completed/initialization.md](plans/completed/initialization.md)。

## 当前负责人

AM 负责人会话 `ses_dc153d947ffe8eXQseOVLyufI8`。

## 下一步

1. 机械检查已完成：`check_all` / `audit` / `maintain --check` 均退出 0。
2. 独立入口已完成：`cargo test --offline --tests` 退出 0，`cargo run --offline -- --version` = `agent-memory 0.3.0`。
3. 独立 reviewer 已完成复核（PASS）；证据与结论见 [docs/migration.md](migration.md)。
4. 初始化计划已移到 `plans/completed/initialization.md`，状态 `done`。

## 已知边界

不升版本、不发布、不装机；不改 Rust 源码逻辑；不删除历史内容。
