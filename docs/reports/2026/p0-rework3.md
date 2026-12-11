# AM-P0 返工 3 报告（AM-P0-REWORK-3-20261204）

对象：第三轮审计 `3e9d525` 的 FAIL 裁决（`p0-audit3.log`）。  
本轮只处理剩余 3 条：连接实际文件身份、sidecar 探测失败降级、`index-health` confirmed 出口。**不声称通过审计**。未升版本、未打包、未发布、未装机、未推送。

---

## 1. 计划同步

新增/修订 **§0.8 第二轮审计修订**：

- 恢复必须从**连接本身**取文件身份：Windows `sqlite3_file_control(..., SQLITE_FCNTL_WIN32_GET_HANDLE, ...)` + `GetFileInformationByHandle`；Unix `SQLITE_FCNTL_HAS_MOVED`（SQLite 对打开 fd 的 fstat）+ 路径身份。校验连接身份 ≠ 配置源且 = 获准副本；事务前、`--repair-parts` 写入前各一次。
- sidecar schema 探测失败视为“未知”，不得当作“不存在”；`missing` 记 `sidecar_probe_failed`，`level` 降级。
- 已确认的源侧 missing identity 优先于 `min_kind_rows`/`established_days`，直接 `stale` 并退出 8。

---

## 2. 审计条目 → 修复位置 → 用例

| 审计条目 | 修复位置 | 对应用例 |
|---|---|---|
| 1. 恢复拒写未绑定连接实际持有的文件 | `src/session_export.rs`：新增 `connection_file_id()`（Windows 从 SQLite 连接取真实 HANDLE，再取 FileId；Unix 先 `SQLITE_FCNTL_HAS_MOVED` 再取路径身份）；`ensure_opened_target` 改为连接身份与打开前 `expected` 比较；打开后、完整性检查后、`--repair-parts` 分支前、事务前均校验 | `connection_file_identity_is_the_physical_file`（lib 单测，连接身份 = 文件身份）；`export_refuses_the_live_source_and_hardlink_aliases`、`session_cli_exports_and_refuses_the_live_target`（配置库/硬链接/相对路径拒写） |
| 2. sidecar 探测失败被当成“没有 sidecar”仍可 exact | `probe_table_columns()` 区分 `None`（表不存在）与 `Err`（探测失败）；`sidecar_parts` 返回 `(parts, probe_failed)`；`live_message` 写 `sidecar_probe_failed` 标记；`completeness_live` 增加 `probe_failed`，强制 `level=semantic`、`missing` 含 `sidecar_probe_failed`；opencode-json 同样记 missing | `sidecar_shape_probe_failure_never_exports_exact`、`live_export_without_raw_is_semantic_not_exact`、`live_export_refuses_missing_message_or_part_bodies` |
| 3. `index-health` 确认漏索引仍可能 0 | `freshness.rs::compute_one` 把 `confirmed` 分支移到 `min_kind_rows`/`established_days` 之前；已确认 missing identity 直接 `stale` | `confirmed_missing_identity_outranks_low_row_thresholds`（CLI 退出 8、`stale`、`confirmed=true`、`affected_sessions>=1`，且配置移除小阈值改用默认 50/3） |

---

## 3. 自检

- `cargo test --no-fail-fast`：全部 target 通过，0 failed。
- `cargo test --no-fail-fast --features test-hooks`：全部 target 通过，0 failed。
- `cargo clippy --all-targets`：无 error（仅既有 `Ordering` warning）。
- 新增/重写文件已 `rustfmt`。
- 未执行：升版本、打包、发布、装机、远端推送、真实 live 全量回补。

---

## 4. 仍未完成/风险（不得当作已通过）

1. **真实 live 全量回补仍未执行**：需受权窗口按 S7/§10 执行并保存数据。
2. `index_reasoning` 未实现；`--include-blobs` 仍显式拒绝。
3. 连接身份的 Unix 分支依赖 `SQLITE_FCNTL_HAS_MOVED`（SQLite 对打开 fd 的 fstat）再解析路径；Windows 分支使用真实 HANDLE。未在 Unix 实机跑测试。
4. sidecar 探测失败测试覆盖了“表结构缺 data 列导致查询失败”；`PRAGMA table_info` 自身失败路径由 `probe_errors_are_not_reported_as_missing_tables` 单测覆盖。
5. `confirmed` 优先于阈值的 CLI 用例已加入；`probe_max_ms` 仍无超时夹具。

---

## 5. 会话内 8 行摘要

1. 计划补 §0.8：连接真实文件身份、sidecar 探测未知、confirmed 优先阈值。
2. 恢复改为从 SQLite 连接取 Windows HANDLE/Unix HAS_MOVED 身份，不再按路径重取。
3. 打开后、完整性检查后、repair 写入前、事务前均校验连接身份。
4. sidecar 探测失败不再返回空列表；导出降级 semantic 并记 `sidecar_probe_failed`。
5. `index-health` 的 confirmed 分支提前到 min rows/established days 之前，确认即 stale/8。
6. 新增连接身份单测、探测失败用例、confirmed CLI 端到端断言。
7. 默认与 test-hooks 测试全绿，clippy 无 error。
8. 真实 live 回补仍待执行，不声称通过审计。
