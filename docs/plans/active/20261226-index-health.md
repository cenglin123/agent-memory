# 索引滞后与健康检查

状态：in_progress

## 目标与授权

按用户要求处理 [agent-memory #2](https://github.com/cenglin123/agent-memory/issues/2) 并与套件共同验收。保留现有 lag_seconds 的含义、状态和退出码，给每类索引增加可空的 source_lag_seconds，分开表示源侧差距、仅文件戳变化、已确认缺失和探测预算耗尽。沿用现有探测预算配置。无新依赖，不改索引布局、持久化结构、契约版本或宿主权限。

## 文件范围与验收

修改 agent-memory/src/recall/fulltext、相关测试、docs/recall.md 与交付记录。仅发布基于公开 master 的本次修复。先用合成 OpenCode 库复现长短时差、缺失证据和预算耗尽，再验证兼容性和恢复。在家用机、Windows 10 和 Windows 11 虚拟机核对相同程序及套件的故障、更新和恢复结果。不给真实会话建索引，不改日常任务。独立复核通过后推送，核对远端再关闭 issue。

## 未完成项

三机联合验收与完工审计。
