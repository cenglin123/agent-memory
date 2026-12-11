# AM-P0 返工 2 报告（AM-P0-REWORK-2-20261204）

对象：第二轮审计 `83b8530` vs `178e7f4` 的 FAIL 裁决（`p0-audit2.log`）。  
本轮只修 5 条 (a) 放量前必修；**不声称通过审计**。未升版本、未打包、未发布、未装机、未推送。

---

## 1. 计划同步

先改计划，新增 **§0.8 第二轮审计修订（2026-12-04，放量前冻结）**：

1. 恢复目标绑定实际打开的 SQLite main 文件：打开后取 `PRAGMA database_list` 的 file，校验文件身份、等于打开前 guard 的 FileId、不等于任何配置源；事务前再校验。
2. 恢复 `data:null` 必须是 SQL NULL；区分缺失/null；读回必须比较消息 `type` 与 `data`、part 的 `type`/identity/正文；`--repair-parts` 类型不符即失败。
3. live 读取失败不得跳过；无 `data_raw` 不得标 `exact`，降级 `semantic`/`truncated` 并列出 `missing`。
4. 索引 tool 两通道先合并，再定 `truncated`/data/`data_sha256`；外层摘要覆盖最终对象。
5. `metadata_columns` 与 `index_state` 列集一致（含 `truncated`）；`old` 必须 8；文件戳只追加不覆盖已确认证据；progress 回调预算内返回 `false`、超时返回 `true`。

---

## 2. 审计条目 → 修复位置 → 用例

| 审计条目 | 修复位置 | 对应用例 |
|---|---|---|
| 1. 恢复拒写未绑定实际打开的 SQLite 文件 | `session_export.rs`：`ensure_opened_target()` 读取 `PRAGMA database_list` 的 main file；校验配置源、`file_id` 等于打开前 `expected_identity`、路径仍指向同一文件；`restore_session` 打开后、`PRAGMA integrity_check` 后、事务前各校验一次 | 现有 `export_refuses_the_live_source_and_hardlink_aliases`、`session_cli_exports_and_refuses_the_live_target`；新增 `ensure_opened_target` 路径身份逻辑（静态路径检查 + 文件身份） |
| 2. 恢复提交丢失正文；repair 假 verified；角色不同 | `message_data`/`part_data` 返回 `Option<String>`；`part.data:null + truncated` 写 SQL NULL；`insert_part`/`insert_dynamic` 区分 NULL/Text；`verify_restore` 比较消息 `type`、part `type`/identity/正文，truncated 必须 NULL；`repair_parts` 读目标 `type`，不同即 `REPAIR_TARGET_MESSAGE_MISMATCH` | `index_truncated_restores_as_sql_null`、`repair_rejects_a_target_with_a_different_message_type`、`repair_parts_fills_imported_messages_and_fails_on_missing_messages` |
| 3. live `exact` 只由截断决定；漏行跳过；无 raw 仍 exact | `sidecar_parts` 遇 NULL data → `PART_DATA_MISSING`；`export_live` 遇 NULL message data → `MESSAGE_DATA_MISSING`；`live_message`/`export_opencode_json` 非 JSON → `INVALID_MESSAGE`；`completeness_live` 无 raw/非 byte_exact → `semantic`，`missing` 含 `part_data_raw` | `live_export_refuses_missing_message_or_part_bodies`、`live_export_without_raw_is_semantic_not_exact`、`raw_export_hashes_the_source_bytes_and_merges_mixed_carriers` |
| 4. 索引 tool 合并与截断/摘要不一致 | `export_index::flush`：tool 合并时任一通道截断 → 最终 `truncated:true,data:null`；否则合并 input/output；合并后统一重算 `data_sha256`，外层 message/part 摘要覆盖最终对象 | `index_tool_merge_keeps_truncated_null_and_recomputes_sha`、`index_export_preserves_type_text_and_truncation_marker` |
| 5. `index-health` 错误返回 0 | `freshness.rs`：`metadata_columns` 增 `truncated`；`health_report` 处理 `state=="old"` → `metadata_unavailable`/8；`apply_source_stale` 对 `confirmed` 或 `probe_budget_exceeded` 只跳过不覆盖；`progress_handler` 预算内 `false`、超时 `true`；健康检查 text 时钟改 `MAX(time_created)` | `index_health_treats_old_metadata_as_unavailable`、`index_health_refuses_a_projector_mismatch`、`file_stamp_does_not_erase_confirmed_channel_evidence`、`index_health_cli_reports_confirmed_stale_with_exit_8` |

---

## 3. 自检

- `cargo test --no-fail-fast`：全部 target 通过，0 failed。
- `cargo test --no-fail-fast --features test-hooks`：全部 target 通过，0 failed。
- `cargo clippy --all-targets`：无 error（仅既有风格 warning）。
- 新增/重写文件已 `rustfmt`。
- 未执行：升版本、打包、发布、装机、远端推送、真实 live 全量回补。

---

## 4. 仍未完成/风险（不得当作已通过）

1. **真实 live 全量回补仍未执行**：审计要求放量前按 S7/§10 执行并保存数据；本会话未取得停定时索引的受权窗口。
2. `index_reasoning` 配置开关仍未实现（上一轮审计判为可接受放量）。
3. `--include-blobs` 仍显式拒绝（`UNSUPPORTED_OPTION`），未实现。
4. `ensure_opened_target` 通过 `PRAGMA database_list` 的 main 路径 + FileId 绑定；没有在测试里注入“打开后、事务前”实际链接切换的竞态（测试覆盖了配置库、硬链接、相对路径拒写）。
5. `index-health` 的 `probe_max_ms` 已修正回调语义，但没有超时夹具；`probe_window_days` 仍按 30 天窗口过滤。
6. 索引导出仍按消息聚合，单条消息的 part 数量可占内存；文件级摘要已流式计算。

---

## 5. 会话内 8 行摘要

1. 计划先补 §0.8，冻结恢复句柄绑定、NULL/类型、live 标记、tool 合并、健康检查 5 条。
2. 恢复打开后读取 `PRAGMA database_list` 的 main 文件，校验 FileId 与打开前一致且非配置源，事务前再次校验。
3. 截断 part 的 `data:null` 恢复为 SQL NULL；读回比较消息 `type` 与 part 正文，repair 类型不符整事务失败。
4. live 缺消息/part 正文直接失败；无 raw 导出降级 `semantic` 并列出 `missing`，不再假 `exact`。
5. 索引 tool 先合并双通道，再决定截断和重算 `data_sha256`，摘要覆盖最终对象。
6. `metadata_columns` 与 `index_state` 都要求 `truncated`，`old` 健康状态退出 8。
7. 文件戳只追加提示，不覆盖已确认缺 part/预算状态；progress 回调预算内返回 false。
8. 默认与 test-hooks 测试全绿，clippy 无 error；真实 live 回补仍待执行，不声称通过审计。
