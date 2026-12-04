# AM-P0 返工报告（AM-P0-REWORK-1-20261204）

对象：审计 `178e7f4` vs `0ebfede` 的 FAIL 裁决（`p0-audit.log`）。  
本报告只记录本轮修复；**不声称通过审计**。没有升版本、没有打包、没有发布、没有装机、没有推送远端。

---

## 1. 计划先行修订

已先改计划再改代码：新增 **§0.7 第四轮审计修订（2026-12-04，开工前冻结）**，覆盖 7 条口径：

- §0.7.1 路径与文件身份：最终输出/临时文件/摘要旁文件/恢复目标统一校验；Windows 卷序列+FileId、Unix dev/inode；拒写配置库及别名；默认模式也检查活动 WAL/SHM。
- §0.7.2 恢复导入契约：结构/计数/两套滚动 SHA 写入前校验；同一事务内逐条核对后提交；`--repair-parts` 缺行即失败。
- §0.7.3 导出保真：raw 字节哈希、按 identity 合并载体、重复即终止、截断不得标 `exact/byte_exact`、opencode-json 四时间字段规则。
- §0.7.4 索引导出：单一读事务、逐消息流式、保留消息类型/文本、tool 两通道合并后算摘要、截断标记、NDJSON 逐行。
- §0.7.5 投影/读回一致：混合载体逐通道补缺、重复先判重、不限定 assistant、内联 reasoning 非零 context、缺 seq/可选时间列。
- §0.7.6 新鲜度按通道：input/output/reasoning 分别取证、同用 `time_created`、逐 part identity、窗口与执行预算、文件戳仅提示。
- §0.7.7 四态门禁：共享 `index_state`、`last_build_failed`、库入口锁、非 ready 不放量。

另补：`doc_keys.truncated`、`NARROW_LAYOUT_VERSION=3`（v2→v3 补列）。

---

## 2. 审计条目 → 修复位置 → 用例

| 审计阻断项 | 修复位置 | 对应用例 |
|---|---|---|
| 1. 导出/恢复路径绕过，可改写活库 | `agent-memory/src/session_export.rs`：`file_id()`（Windows FileId/Unix dev-inode）、`normalized()`、`conflicts_with_configured_source()`、`validate_output_path()`、`target_guard()`、`write_output()`（create_new 临时文件、rename 前复检、摘要旁文件校验）；`export_session` 删除旧字符串前缀判断；打开目标后再次校验 | `export_refuses_the_live_source_and_hardlink_aliases`、`session_cli_exports_and_refuses_the_live_target`、`restore_to_a_copy_is_byte_exact_and_refuses_the_live_source` |
| 2. 恢复接受摘要失配/先提交后校验/repair 跳过 | `load_export`/`validate_export`（schema、session、messages、counts、integrity、两套滚动 SHA）；`verify_restore` 移入提交前；`repair_parts` 缺消息/缺 part/不匹配即整事务失败；raw 从目标读回逐字节比对 | `restore_rejects_tampered_payloads_before_writing`、`repair_parts_fills_imported_messages_and_fails_on_missing_messages`、`ndjson_without_a_footer_is_rejected` |
| 3. 导出丢内容仍标 exact | `part_payload` 按 raw 字节哈希；`sidecar_parts` 重复 identity → `DUPLICATE_PART_IDENTITY`；`merge_parts` 按 identity 合并（内联独有保留）；`completeness_live` 截断/非 raw 降级；`message_time_import` 四时间字段与 `time_inferred` | `raw_export_hashes_the_source_bytes_and_merges_mixed_carriers`、`duplicate_part_identity_aborts_the_export`、`index_export_preserves_type_text_and_truncation_marker`、`opencode_json_export_carries_agent_model_time_and_content` |
| 4. 索引导出混快照/丢类型/NDJSON 逗号/整文件摘要 | `export_index`：`BEGIN` 单读事务、逐消息 `flush`、保留 `message_type`/`text`、tool 合并后写入、`truncated` 列；NDJSON 逗号只出现在 JSON 分支；`DigestWriter` 随写算 SHA，不再读回整文件 | `index_export_preserves_type_text_and_truncation_marker`、`ndjson_multi_message_round_trip_uses_one_line_per_message`、`index_export_is_lossy_and_keeps_all_three_channels` |
| 5. 投影命中无法读回/混合载体/旧 schema | `sqlite_v2_parts.rs`：`Columns` 拆 `time_created`/`time_updated`、去掉长度过滤（重复先判重）、`select_columns` 动态生成；`sqlite_v2.rs` 探测 `seq`；`build.rs` 混合载体按 identity 补 text/tool/reasoning、sidecar role 随父消息；`read.rs` 内联 tool/reasoning 非零 context 走单段 | `session_part_units_survive_full_and_part_only_incremental_indexing`、`sidecar_tool_yields_input_and_output_refs_that_read_the_whole_part`、`system_and_synthetic_text_keep_their_role`、`legacy_four_key_sidecar_ref_still_reads`、`duplicate_part_identity_fails_closed` |
| 6. 新鲜度误报/漏报/预算 | `freshness.rs`：按通道投影取证（tool_input/tool_output/reasoning 分别判断）、改 `time_created` 对比、源 identity 与 `doc_keys` 逐 part 差集、`probe_window_days`、`progress_handler` 执行 `probe_max_ms`；`apply_source_stale` 仅提示不 confirmed | `freshness_confirms_source_rows_missing_from_the_index`、`a_tool_with_only_input_does_not_confirm_output_stale`、`index_health_cli_reports_confirmed_stale_with_exit_8` |
| 7. 四态门禁误放行/锁失效 | `fulltext/mod.rs`：共享 `index_state`、`IndexMeta.last_build_failed`；`open_for_query` 对 opencode 拒绝非 ready；`index-health` projector/kind_stats/rebuild_failed 均非 0；`index_source` 获取 `IndexLock`（不按时间删除，库入口同样受限）；`session_export` 复用状态，restore 报告真实状态 | `index_health_refuses_a_projector_mismatch`、`the_library_index_entry_is_locked_against_a_second_writer`、`index_health_cli_reports_confirmed_stale_with_exit_8` |

---

## 3. 关键实现说明

- **文件身份**：Windows 使用 `GetFileInformationByHandle`（卷序列 + FileId），Unix 使用 `dev/ino`；`normalized()` 对不存在的输出文件规范化最近存在的父目录。`write_output` 先校验最终路径，再 `create_new` 临时文件；rename 前再次校验，摘要旁文件也校验后再 `create_new`。
- **严格导入**：`validate_export` 独立重算 `messages_sha256`/`parts_sha256` 并核对 `counts`、`integrity`；NDJSON 逐行解析 header/message/footer，缺 footer 直接 `INCOMPLETE_EXPORT`。
- **恢复事务**：`verify_restore` 在 `tx.commit()` 之前执行；消息/part 集合计数与逐条 identity/data（raw 时字符串逐字节）都必须一致；`repair_parts` 先清空该会话 part，再写入并核对，失败回滚。
- **索引导出**：`BEGIN` → title/存在性/所有 `doc_keys`+`units` 行都在同一快照；逐消息合并、写出、算摘要；`doc_keys.truncated` 决定 part 的 `truncated` 与正文 null。
- **投影**：混合消息不再“有侧表就丢弃全部内联”；内联 identity 优先保留，侧表补内联没有的 identity；重复 identity 在投影/读回/导出都失败关闭。
- **新鲜度**：`tool_input`/`tool_output`/`reasoning` 分别解析源行；只有可投影通道计入 `source_rows`；受影响会话用源 identity 与 `doc_keys` 逐 part 差集。
- **门禁**：`last_build_failed` 由失败构建写入 meta、成功构建清除；`index_state` 的 `rebuild_failed` 不再仅靠 `rows==0 && watermark`。

---

## 4. 自检

- `cargo test --no-fail-fast`：全部 target 通过，0 failed。
- `cargo test --no-fail-fast --features test-hooks`：全部 target 通过，0 failed。
- `cargo clippy --all-targets`：无 error（仅既有风格 warning）。
- 新增/重写文件已 `rustfmt`。
- 未执行：升版本、打包、发布、装机、远端推送、真实 live 全量回补。

---

## 5. 仍未完成/风险（不得当作已通过）

1. **真实 live 全量回补未执行**：审计要求“修复健康检查与门禁后按 S7/§10 执行并保存数据”，本会话仍未取得停定时索引窗口；必须由后续受权窗口执行。夹具重建/幂等已通过，但不等于 live 回补。
2. `index_reasoning` 配置开关仍未实现（审计判定可接受放量，但需明确 reasoning 会持久化并以默认隐藏 + 旧快照回滚验收）。
3. `--include-blobs` 现在**显式拒绝**（`UNSUPPORTED_OPTION`），不再静默忽略；这是按审计“撤下或明确拒绝”处理。
4. 索引导出仍按 `doc_keys` 行做消息聚合，单消息内为常量级，但“跨消息并发写入”的夹具尚未单独构造；实现路径是单一读事务，测试缺口需在独立审计中补。
5. live 导出的 `sidecar_parts` 仍使用固定 `call_id/time_created/time_updated` 列；真实 OpenCode schema 具备，但更老变体缺列会失败。
6. `probe_max_ms` 已用 `progress_handler` 实现；`probe_window_days` 已参与过滤。
7. 最新本地 commit 见交付说明；审计仍由独立 reviewer 执行，不把本报告当作 PASS。

---

## 6. 会话内 8 行摘要

1. 计划先补 §0.7 冻结 7 条（路径身份、严格导入、导出保真、索引导出、投影读回、按通道新鲜度、四态门禁）。
2. 导出/恢复统一用规范化路径 + Windows FileId/Unix dev-inode，配置活库、硬链接、符号链接、活动目标均拒写。
3. 恢复写库前校验结构/计数/两套滚动 SHA；写库后、提交前逐条核对，失败回滚。
4. live 导出按源行字节算 hash、按 identity 合并内联/侧表、重复即终止、截断降级；opencode-json 补四时间字段。
5. 索引导出改为单读事务逐消息流式，保留 message_type/text，NDJSON 不再写错逗号，摘要随写计算。
6. 投影/读回修混合载体、重复 identity、缺 seq、可选时间列、内联 reasoning context。
7. 新鲜度按 input/output/reasoning 通道取证、同用 time_created、逐 part 差集，预算/窗口生效。
8. 门禁共享 `index_state` + `last_build_failed` + 库锁；默认与 test-hooks 测试全绿，真实 live 回补仍待执行。
