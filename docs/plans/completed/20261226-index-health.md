# 索引滞后与健康检查

状态：done

## 目标与授权

按用户要求处理 [agent-memory #2](https://github.com/cenglin123/agent-memory/issues/2) 并与套件共同验收。保留现有 lag_seconds 的含义、状态和退出码，给每类索引增加可空的 source_lag_seconds，分开表示源侧差距、仅文件戳变化、已确认缺失和探测预算耗尽。沿用现有探测预算配置。无新依赖，不改索引布局、持久化结构、契约版本或宿主权限。

## 文件范围与验收

修改 agent-memory/src/recall/fulltext、相关测试、docs/recall.md 与交付记录。仅发布基于公开 master 的本次修复。先用合成 OpenCode 库复现长短时差、缺失证据和预算耗尽，再验证兼容性和恢复。在家用机、Windows 10 和 Windows 11 虚拟机核对相同程序及套件的故障、更新和恢复结果。不给真实会话建索引，不改日常任务。独立复核通过后推送，核对远端再关闭 issue。

## 实现与核验

`source_lag_seconds` 在格式化输出时根据同一类型的两个可用时间计算。缺时间或探测不完整时输出 `null`。不改持久化统计。独立复核要求说明工具时间与消息时间的口径差异，已在[检索文档](../../recall.md)逐项列明并复核通过。

- `cargo fmt --check` 通过。`cargo test --offline --tests` 通过 1961 项，`cargo test --no-fail-fast --features test-hooks` 通过 2037 项。两轮各忽略 7 项，统计范围有重叠。`cargo clippy --all-targets` 正常退出，保留与此次修改无关的既有警告。
- 从干净提交 `023d21dd3b8818a63b42006cf89442dd9b7a4a73` 构建 Windows x64 验收程序，SHA-256 为 `67d43367cc3beaa2fdeb25ca881ad292b71008d0ce220cbbf829e8cf495dde0e`。家用机和两台虚拟机核对同一摘要，家用机覆盖 Windows PowerShell 5.1 和 PowerShell 7。
- 合成 OpenCode 数据在三台机器均复现 707 秒时差和 346 小时停更，分别返回 707 和 1245600。索引内部时间差均为 0。前者没有确认缺失，退出 0。后者退出 8，刷新后时差归零。限制探测行数时，未完成的类型返回空值并退出 8。恢复预算后退出 0。
- 旧库仍在但当前代目标缺失时，核心退出 3，套件警告。仅保留有效的第 42 代后，核心退出 0，套件识别到 `fts-g42.sqlite`。联合验收仅操作隔离根、合成数据和临时任务。
- 交付范围为源码。没有更换已发布的安装包、标签或设备上的常用二进制。
