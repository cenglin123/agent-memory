# AM-IMPL-D-20261202 — 实现报告（D-1 ~ D-4）

本报告对应设计稿 `docs/plans/completed/20261202-hermes-carrier-observation.md` v6。
只改了 `C:/Project/agent-memory/agent-memory`；未升版本、未打包、未发布、未推送远端、未写 live 索引、未动套件仓与本机配置。

## 0. 结论摘要

- D-1 载体解析/身份、D-2 搜索事务与预算、D-3 读回事务与优先级、D-4 strict D1 / recent `DB_CORRUPT` / 契约 2→3 / MCP `isError` 均已落地。
- `cargo test --no-fail-fast`：全绿（0 failed）。
- `cargo test --features test-hooks --no-fail-fast`：全绿（0 failed），D 矩阵 41 passed / 4 ignored。
- `cargo clippy --all-targets --features test-hooks`：退出码 0（仅既有 warning；本次新增/重写文件无 clippy warning）。
- `cargo fmt --check`：**失败**，原因是仓库 HEAD 本身在当前 rustfmt 下就不是 clean（未改动的 `src/gate.rs`、`src/recall/text.rs` 等同样报 Diff）。为不扩大改动面，未做全仓重排；新增文件（`carrier.rs`、`test_hooks.rs`、`recall_hermes_carrier.rs`）与整体重写的 `hermes.rs` 已单独 rustfmt。选项见 §3-7。

## 1. 改动清单

| 文件 | 改动 | 切片 |
|---|---|---|
| `src/recall/carrier.rs`（新增） | 单文件探测；O1/O3 现场探测；Windows `SQLITE_FCNTL_WIN32_GET_HANDLE` + `FileIdInfo` + `FileTime/GetFinalPathNameByHandleW`（GUID 形式）；Unix 仅路径元数据且永不 `verified`；aux 预检（不跟随、普通文件判定）；`SignalSet` 优先级/去重/`suppressed`/`diagnostics[]`；`detail.carrier` 组装；`writer_activity`/`aux` | D-1 |
| `src/recall/test_hooks.rs`（新增） | `#[cfg(feature="test-hooks")]` 接缝：`before_open_hook`、`after_snapshot_hook`、`mid_query_hook`、`after_tx_release_hook`、`identity_inject`、`root_probe_inject`、`count_seams`、`progress_cancel_seam`、`progress_checkpoint_log`、`tx_release_fail_seam`、`o3_probe_capture`、`business_row_capture`、`statement_error_inject`、`rows_cap`；`reset_all()` | D-1/D-2/D-3 |
| `src/recall/providers/hermes.rs`（重写） | 搜索/读回共用 `carrier::resolve_carrier` + `open_carrier`；`BEGIN DEFERRED`；逐行 sessions/messages、`pre_next()` 检查；`progress_handler(1000)` 首个到期检查点返回非 0；`end_read_tx`（COMMIT→ROLLBACK→autocommit）；`tx_not_released`；`db_error_code` 增 `DB_CORRUPT`；`source_health` 改 `Result<CarrierHealth, SourceOutcome>`；`strict_d1_outcome`；`validate_read_request`；`open_db_legacy` | D-1/D-2/D-4 |
| `src/recall/read.rs` | `ReadResponse` 新增 `diagnostics[]`/`detail`；ref 结构校验→archive-fallback→Hermes locator 校验→strict D1 的顺序；`read_hermes_live`（事务 + E①–E④ + C①–C④ + 终检 + `detail.carrier`）；archive-fallback ref 允许 `hermes-sqlite-v1`；refusal 接缝 capture | D-3 |
| `src/recall/search.rs` | strict + Hermes 在 `effective_mode` 之前 D1；缓存命中附活库体检证据（`cache:"unverified"`/`health:"ok"`）；`INDEX_*` 不覆写已有主码；Hermes 不再传 `observe_root` | D-2/D-4 |
| `src/recall/contract.rs` | `CONTRACT_VERSION=3`；新增 `BUDGET_ROWS`（`ALL_ERROR_CODES` 36）；`DETAIL_KEYS` 15（`carrier`）；`READ_RESPONSE_KEYS` 11（`diagnostics`/`detail`）；`DiagnosticEntry`；`status_for_code(BUDGET_ROWS)` | D-4 |
| `src/recall/config.rs` | `sources[].diagnostics.carrier.{identity_strict,observe_root}`（仅 Hermes；未知键拒绝）；`SourceConfig.carrier` | D-1 |
| `src/recall/budget.rs` | `rows_cap`（默认 200,000；不是请求键） | D-2 |
| `src/mcp.rs` | `exit_code==2` 仅在 `INVALID_REQUEST`/`INVALID_OFFSET` 时转 JSON-RPC error；读回 DB 失败现在是 `result.isError=true` 的普通结果；版本断言 3 | D-4 |
| `src/recall/fulltext/{build,mod,coverage}.rs`、`snapshot.rs` | `open_db` → `open_db_legacy`；`cache_open`/`copy` 计数接缝 | D-4 |
| `tests/recall_hermes_carrier.rs`（新增） | A1–A21 的真实入口矩阵（见 §2） | 全部 |
| 既有测试 | corrupt 期望改 `DB_CORRUPT`；range 越界改 `REF_OUT_OF_RANGE`；契约版本/键数同步 | D-4 |

`recent.rs` 未改打开路径：`hermes::db_error_code` 的 `DB_CORRUPT` 映射直接进入既有分支，满足 §7.3。

## 2. 用例矩阵结果

> 入口均为 `ops::execute`（`memory_search`/`memory_read`/`memory_recent`）或真实 stdio `mcp` 子进程；未用合成 SignalSet 代替端到端断言（A15a 的排序单测保留，另有 A15b/A15c 真实入口）。

| 用例 | 测试名 | 结果 | 说明 |
|---|---|---|---|
| A1 | `a1_unrelated_log_changes_do_not_block` | 通过 | 写日志/心跳并发；`side_effects` 不含它们；Windows `identity=verified` |
| A1u | `a1u_unix_identity_is_unknown_in_search_and_read` | 未执行（平台） | `#[cfg(unix)]`；本机 Windows 不编译。覆盖搜索/读回两个出口，未覆盖五个出口 |
| A2a | `a2a_checkpoint_is_busy_while_a_reader_holds_a_snapshot` | 通过 | 三列结果 `busy=1` / 释放后 `busy=0, done=log` |
| A2b | `a2b_search_holds_a_snapshot_and_releases_it` | 通过 | `after_snapshot_hook` 内 checkpoint `busy=1`；调用结束前释放后可 TRUNCATE |
| A2c | `a2c_old_reader_keeps_its_snapshot_after_a_commit` | 通过 | 持快照读者跨提交仍见旧行数 |
| A3 | `a3_commit_during_the_read_is_invisible_to_that_snapshot` | 通过 | 快照内看不到新 session/message；`data_version.changed=true` 且 `observed=["commit"]`；第二次请求可见 |
| A4 | `a4_search_and_read_are_blocked_when_the_junction_is_repointed` | 通过 | `business_rows` 取到 A 行；S `SIDE_EFFECT_VIOLATION`/命中 0/exit 4；R `segments:[]`/exit 2/`replaced`；旧路径仍读 A |
| A4b | `a4b_unix_replaced_is_proven_by_o1_o3_only` | 未执行（平台） | `#[cfg(unix)]`；rename 夹具；`db_probe_open==0` |
| A5 | `a5_missing_junction_is_missing` | 通过 | S/R 均 `identity=missing`；结果清空 |
| A6 | `a6_equal_length_rewrite_is_ref_stale` | 通过 | 等长改写；`REF_STALE`/exit 5；`diagnostics` 省略 |
| A7 | `a7_locked_db_is_degraded_without_errors` | 通过 | `degraded`/`DB_LOCKED`；`errors[]` 空；`sources_incomplete` 不含；`next_offset=null`；exit 4 |
| A8a | `a8a_non_sqlite_content_is_db_corrupt` | 通过 | `DB_CORRUPT`/exit 4 |
| A8b | `a8b_truncated_database_is_corrupt_or_unavailable_but_never_a_violation` | 通过 | 截断 512B；`DB_CORRUPT`/`DB_UNAVAILABLE` 二者之一，绝不是 `SIDE_EFFECT_VIOLATION` |
| A8c | `a8c_recent_initial_corruption_is_source_level` | 通过 | 真实 `memory_recent`；整源 `DB_CORRUPT`/`unavailable`/无 session；`isError=false` |
| A8d | `a8d_recent_tail_corruption_keeps_other_sessions` | 通过 | 单会话一次性注入 `messages` 损坏；其余 2 个会话与 tail 保留；`partial`/`RECORD_SKIPPED`；`isError=false` |
| A9a | `a9a_repoint_is_replaced_and_old_path_comparison_misses_it` | 通过 | O1=A/O2=A/O3=B；旧解析路径对照仍“一致” |
| A9b | `a9b_final_target_outside_root_is_refused_before_open` | 通过 | `carrier_outside_root`；`hermes_sqlite_open/cache_open/copy` 均 0 |
| A9c | `a9c_auxiliary_directory_is_not_a_file_and_is_refused_before_open` | 通过（降级夹具） | 目录变体 `aux_not_a_file`；符号链接越界变体需开发者模式，未执行 |
| A10a | `a10a_strict_legacy_refuses_before_opening_anything` | 通过 | D1；三个计数器 0 |
| A10b | `a10b_strict_disables_a_cache_hit_that_non_strict_returns` | 通过 | 非 strict 命中并带 `cache/health`；strict 0 命中、无 `detail.exact`、计数器 0 |
| A10c | `a10c_strict_bad_ref_reports_p0_before_the_refusal` | 通过 | 坏 ref → `REF_LOCATOR_MISSING`/exit 5；不复制 |
| A10d | `a10d_strict_valid_ref_is_refused_with_d1` | 通过 | D1 `DB_UNAVAILABLE`/exit 2；refusal capture 证明走 D1 分支 |
| A10e | `a10e_archive_fallback_keeps_its_own_strict_refusal` | 通过 | refusal capture = `fallback_unsupported_strict_snapshot`（读回键集无 message，故用接缝取证） |
| A11a | 既有 `recall_kb_device::kb_telemetry_writes_are_contract_violations` | 通过 | 断言未改 |
| A11b | 同上（`writes-log` 新建 `.meta/usage-log.jsonl`） | 通过 | 已存在的 Added 分支用例 |
| A11c | — | 未覆盖 | KB stub 只会写 `usage-log.jsonl`，不会新建 `escalation-stats.jsonl`；见 §3-5 |
| A12 | 既有 `kb_runtime_cache_is_only_a_c_level_side_effect` | 通过 | 白名单未改 |
| A13a | `a13a_no_cache_uses_the_legacy_scan_with_evidence` | 通过 | `resolved_mode=legacy`；Windows `verified` |
| A13b | `a13b_index_false_still_queries_the_cache_with_health_evidence` | 通过 | `resolved_mode=hybrid`；`cache=unverified`/`health=ok` |
| A13c | `a13c_cache_hit_describes_the_new_live_carrier_only` | 通过 | 调用前替换；旧缓存命中仍返回；`identity` 只描述新活库 |
| A13d | `a13d_unhealthy_live_carrier_hides_a_usable_cache` | 通过 | 活库缺失 → 不返回缓存命中 |
| A14a | `a14a_row_budget_truncates_and_keeps_partial_hits` | 通过 | `BUDGET_ROWS`/truncated/部分命中/exit 10 |
| A14b | `a14b_byte_budget_truncates_with_partial_hits` | 通过 | `BUDGET_BYTES` |
| A14c-1 | `a14c1_injected_cancel_maps_to_budget_time` | 通过 | 注入取消 → `BUDGET_TIME`；checkpoint log 有 `progress` 且 returned |
| A14c-2 | `a14c2_natural_deadline_requests_cancel_at_the_first_expired_checkpoint` | **ignored** | 见 §3-1 |
| A15a | `a15a_signal_order_and_dedup` | 通过 | primary=identity；重复 REF 折叠 `suppressed=1`；`sum+len=secondary 总数` |
| A15b | `a15b_real_read_keeps_ref_stale_secondary_under_identity_primary` | 通过 | `business_row` 取到 A 的 v2 行；primary=SE；`diagnostics` 含 `REF_STALE`；`segments:[]` |
| A15c | `a15c_stable_open_path_notadb_and_independent_o3_observation` | 通过 | `hermes_sqlite_open==1`（打开 B）；`DB_CORRUPT` 原文进 diagnostics；O3 观测到 C |
| A16① | `a16_identity_unsupported_is_unknown_and_strict_blocks` | 通过 | `unknown` + 非阻断；`identity_strict` → `DB_UNAVAILABLE`/exit 4 |
| A16② | 同上 | 通过 | `carrier_root_unverifiable`/exit 4；`hermes_sqlite_open==0` |
| A16③ | `a16c_missing_o2_does_not_excuse_o1_o3_abnormal` | 通过 | O2 不可用 + O1=A/O3=B → `replaced` |
| A17 | `a17_concurrency_pressure_never_lies_and_always_releases` | **ignored** | 见 §3-2 |
| A17b b-1 | `a17b_release_not_confirmed_without_other_errors` | 通过 | 主码 `DB_UNAVAILABLE`/`tx_not_released`；`identity=unknown`；`after_sampling=in_transaction`；读回 `diagnostics[]` 不含该主信号 |
| A17b b-2 | `a17b_release_failure_outranks_db_locked` | 通过 | `DB_LOCKED` 降为 secondary，不顶掉 `tx_not_released` |
| A17b b-3 | `a17b_identity_verdict_outranks_release_failure` | 通过 | P1 胜出；`tx_not_released`/`DB_LOCKED` 进 secondary；O3 捕获 B |
| A18 | `a18_readonly_wal_records_its_actual_outcome` | **ignored** | 见 §3-3 |
| A19 | `a19_other_provider_response_keys_are_unchanged` | 通过 | docs 响应无 `carrier`/`diagnostics`/`detail`；仅 `contract_version=3` 差异 |
| A20a | `a20a_query_failure_does_not_write_ref_freshness` | 通过 | 无 `ref` 类信号、无 `ref_freshness` |
| A20b | `a20b_confirmed_missing_row_is_locator_missing` | 通过 | `detail.reason="row_missing"`/exit 5 |
| A20c | `a20c_projection_filtered_is_locator_missing` | 通过 | `detail.reason="projection_filtered"`/exit 5 |
| A21① | `a21_mcp_is_error_matrix` | 通过 | `DB_LOCKED`：`false`/errors 空/不含 incomplete |
| A21③ | 同上 | 通过 | `DB_CORRUPT`：`false`/一条 primary |
| A21④ | 同上 | 通过 | strict D1：`false`/`DB_UNAVAILABLE`+reason |
| A21⑤ | 同上 | 通过 | recent 初始损坏：`false`/`DB_CORRUPT` |
| A21⑦ | 同上 | 通过 | 损坏库上的读回（exit 2）：`result.isError=true`/`code=DB_CORRUPT`，不是 JSON-RPC error |
| A21② | `a21_identity_violation_over_mcp_wire` | **ignored** | 见 §3-4 |
| A21⑥ | — | 未走线格式 | recent 尾部 `RECORD_SKIPPED` 只在 A8d 进程内断言 |

## 2.1 独立评审（新上下文 subagent）与修复

评审结论最初为“非 ACCEPT”，5 个阻断项已全部处理并回归：

| 评审阻断项 | 处理 | 回归证据 |
|---|---|---|
| O3 探测失败被误判为 `replaced` | `identity_differs` 只在两侧都携带身份/最终路径时比较；`failed_probe` 把 `NotFound` 归 `absent`，`AccessDenied` 归 `carrier_access_denied`（阻断），能力/I/O 失败归 `unknown`（非阻断）。不会再出现“探测失败 → 替换” | A16①/A16③、A4/A5、A17b 全通过 |
| `annotate_index_required` 覆写已有主码 | 仅在 `outcome.code.is_none()` 时写 `INDEX_REQUIRED`；已有主码时只保留 `detail.exact/hybrid.reason` 与 `detail.reason`（不覆盖） | A10 系列、A7 |
| 读回缺 `detail.reason` | 读回 `detail` 现在为 `{carrier, reason}`；`reason` 取 primary 的 reason | A20b/A20c/A17b |
| A8d 错误地断言“整源清空” | 新增一次性语句注入接缝 `set_statement_error_once`；只坏第一个会话，断言其余 2 个会话与 tail 保留、`partial`/`RECORD_SKIPPED` | A8d |
| A21⑦ 未覆盖 exit 2 的读回分支 | 改为“损坏库 + 真实 `memory_read`”，走 `exit_code==2` 的新分支，断言 `result.isError=true`/`DB_CORRUPT` | A21⑦ |

评审的非阻断项中又顺手修了两项：缓存体检路径现在检查 `after.aux_violation`；`detail.carrier.aux[].state` 会在实际变化时输出 `"changed"`。其余未修项见 §3。

## 3. 未实现项、偏差与选项

1. **A14c-2（自然到期首个检查点）**：生产 SQL 是索引扫描（无递归 CTE/大交叉连接），无法在不改业务 SQL 的前提下构造“单条语句 CPU 时间远超 4s”的夹具；用 20 万行只能触发 `pre_next` 的 `Time`，按设计 §8.4 应记“夹具未命中”。当前保留 `#[ignore]` 用例与完整断言骨架。选项：(a) 增加一个仅测试用的受控长 SQL 接缝（需设计补一条 seam）；(b) 接受忽略并保留 A14c-1 + A2b/A17b 的证据。
2. **A17（100 次并发压力）**：要求 ≥20 次 4s 受控到期，实测 >80s，且依赖 §3-1 的受控长 SQL。保留 `#[ignore]` 骨架与 `expiry_observed>=20` 断言。选项：(a) 等 A14c-2 夹具确定后夜间跑；(b) 降为 20 次但仍需长 SQL。
3. **A18（只读 WAL）**：需要把 `-shm` 设为不可写/删除的 POSIX 权限夹具，Windows 本地无法可移植构造；保留 `#[ignore]` 与实际结果记录逻辑。选项：只在 Linux CI 跑。
4. **A21②（MCP 身份违规）**：身份注入接缝在进程内，MCP 服务是独立进程；跨进程只在“调用进行中重指 junction”的竞态下可构造，非确定。其余 5 个场景（①③④⑤⑦）已走真实 `tools/call` 线格式。选项：(a) 给 MCP 子进程加一个显式测试配置接缝（会进入发布面，不推荐）；(b) 接受 ② 由 A4/A15b 的进程内真实入口覆盖。
5. **A11c**：KB stub 只写 `.meta/usage-log.jsonl`，不会新建 `.meta/escalation-stats.jsonl`。选项：扩展 `tests/fixtures/recall/kb_stub/ask.py` 增加一个 `writes-escalation` 分支（测试夹具改动，一行分支即可）。
6. **`observe_root` 诊断开关**：实现了“显式开启后产出 C-level `side_effects[]`”，但整树 diff 的 `violations` 没有提升为 `detail.carrier.signals[]` 的 `class:"structural", blocking:true`（设计 §7.1 第二点）。该开关默认关闭、无验收用例；按“不扩范围”先留缺口。
7. **`cargo fmt --check`**：仓库 HEAD 在 `rustfmt 1.10.0-stable (2026-09-28)` 下本来就不 clean（未改动文件也报 Diff，约 2.4 万行）。为不把 146 个文件卷进本次改动，未做全仓格式化。选项：(a) 单独一个 `chore: rustfmt` 提交（推荐，评审与实现解耦）；(b) 只对本任务文件格式化并接受 `fmt --check` 仍红。
8. **契约行为变更（有意）**：`CONTRACT_VERSION 2→3`；`memory_read` 在 Hermes 失败时新增 `diagnostics[]`/`detail`；搜索身份违规清空命中（10→4）；MCP 的读回 DB 失败从 JSON-RPC error 变为 `result.isError=true` 的普通结果（A21⑦ 要求）。这些都在设计 §5.7/§9.1 记录范围内。
9. **E① 的 `observe_after_without_baseline`**：resolve 失败时没有再做一次“仅诊断”的重探测（搜索侧连 `detail.carrier` 都没有）；读回侧有 `detail.carrier`。不影响主码，属诊断完整性缺口。选项：补一个不参与裁决的 `detail.carrier_current_state`。
10. **`observe_root` 的整树违规**：显式开启后只产出 C-level `side_effects[]`，没有把 `violations` 提升为 `detail.carrier.signals[]` 的 `class:"structural", blocking:true`（§7.1）。选项：补该提升（默认关闭，无验收用例）。
11. **O2 `ACCESS_DENIED`**：`probe_open_handle(...).ok()?` 把句柄上的 `ACCESS_DENIED` 折叠成 O2=None（`identity_unsupported`），而 §2.6 要求映射 `ACCESS_DENIED`。目前不影响 O1/O3 的判定。选项：把 O2 采样改为 `Result` 并上抛该错误。
12. **O3 越界标签**：O3 最终路径越界目前会以 `replaced`（仍是阻断）出现，而不是冻结值 `outside_root`；根因是 `probe_carrier` 不做包含判定。选项：把 root final path 存进 `Carrier` 并在裁决时判越界。
13. **`diagnostics[]` 的 `suppressed` 分配**：截断时把丢弃总数加到最后一条代表上，而不是按类分配；`sum(suppressed)+len` 恒等式成立，但“按类 suppressed”不完全符合 §5.6 规则 4。选项：按类累计。
14. **文档/夹具**：README 未同步 `contract_version 3`、`diagnostics[]`、`detail.carrier`、`BUDGET_ROWS`、Unix `unknown`（§5.7/§9.1 要求）；`db_probe_open` 计数器从未自增，Unix“零次普通句柄探测”断言目前是空断言；`busy_timeout` 固定 1000ms，未做配置上限；读回预算用 `Budget::default()` 而非请求派生。选项：分别补 README、在 Unix `final_path` 路径显式计数、按 §4.1 加配置。

## 4. 风险

- Windows 才承诺 `verified`；Unix 一律 `unknown`，不阻断（`identity_strict` 才阻断）。没有伪造 verified。
- 时间点采样上限：O1 之后被替换且 O3 之前换回检测不到；aux 在事务中途被改指检测不到（设计 §2.9 已写明）。
- 缓存命中只承诺“活库体检”，不承诺缓存来源（`cache:"unverified"`）。
- `rows_cap` 不是请求键，只能通过配置/测试接缝调整；生产固定 200,000。
- `tx_not_released` 的清理依赖 `sqlite3_close` 最终回滚；本实现只保证“如实上报 + 不输出 verified”，不假装已释放。
- 读回 `diagnostics[]` 上限 8 条，低优先级 secondary 可能只以 `suppressed` 计数出现。

## 5. 关键 diff 摘要

本地提交：`HEAD feat(recall): observe the Hermes SQLite carrier (D-1..D-4)`（未推送远端）。
`git show --stat`：25 个文件，+6041 / −311。

```text
 agent-memory/Cargo.toml                      |    7 +-
 agent-memory/src/mcp.rs                      |   14 +-
 agent-memory/src/recall/budget.rs            |    5 +
 agent-memory/src/recall/carrier.rs           | 1735 ++++++++++++++++++++  (新增)
 agent-memory/src/recall/config.rs            |   52 +
 agent-memory/src/recall/contract.rs          |   50 +-
 agent-memory/src/recall/fulltext/{build,coverage,mod}.rs | 6 +
 agent-memory/src/recall/mod.rs               |    3 +
 agent-memory/src/recall/providers/device.rs  |    3 +
 agent-memory/src/recall/providers/hermes.rs  | 1142 ++++++++++++++++---
 agent-memory/src/recall/read.rs              |  524 +++++---
 agent-memory/src/recall/search.rs            |   66 +-
 agent-memory/src/recall/snapshot.rs          |    2 +
 agent-memory/src/recall/test_hooks.rs        |  254 ++++  (新增)
 agent-memory/tests/recall_hermes_carrier.rs  | 2274 ++++++++++++++++++++++++++  (新增)
 tests 契约/版本/期望同步（7 个文件）          |   26 +-
 am-impl-d.md                                 |  189 +++  (本报告)
```

`README.md` 的 4 行改动在本次开工前就已存在，未纳入本次提交。

关键逻辑点：

- `carrier::resolve_carrier`：O1 越界/不可判定在 `Connection::open` 之前返回；aux 预检不跟随、不 open 目标。
- `hermes::end_read_tx`：COMMIT→ROLLBACK→`is_autocommit()`；失败时 `after_sampling="in_transaction"` 且 `tx_not_released` 为 P2 首项。
- `carrier::SignalSet::primary_index`：只有 blocking 信号（与预算类）参与主码，`CARRIER_IDENTITY_UNAVAILABLE` 不会被误当主码。
- `read::read_hermes_live`：内容判定 C①–C④ 先产生 ref 信号，身份裁决在后；primary 为 SE 时 `segments:[]`，其余 secondary 进 `diagnostics[]`。
- `search::run_source_inner`：strict + Hermes 在 `effective_mode` 之前拒绝；缓存命中附体检证据；`INDEX_*` 不覆写已有主码。
- `mcp::call_tool`：仅 `INVALID_REQUEST`/`INVALID_OFFSET` 走 JSON-RPC error。

## 6. 验证命令与结果

```text
cargo test --no-fail-fast                                  -> 所有 target 0 failed
cargo test --features test-hooks --no-fail-fast            -> 所有 target 0 failed；D 矩阵 41 passed / 4 ignored
cargo clippy --all-targets --features test-hooks           -> exit 0（仅既有 warning）
cargo fmt --check                                          -> FAIL：仓库级既有格式漂移（见 §3-7）
```

测试纪律：全部使用合成 SQLite 库；Windows 用目录 junction（无需管理员）；未读写真实 Hermes home；未 checkpoint/删除/写入真实库；未动 RAG 与部署机。

## 7. 会话摘要（8 行内）

- D-1 载体层：`carrier.rs`，Windows O1/O2/O3 `FileIdInfo`，Unix 只 O1/O3 且 `unknown`。
- D-2 搜索：`BEGIN DEFERRED` + 逐行预算 + `progress_handler` + 载体观测 + 主码/次级信号。
- D-3 读回：ref 校验上移、事务、E①–E④/C①–C④、`diagnostics[]` + `detail.carrier`。
- D-4 strict D1、recent `DB_CORRUPT`、契约 2→3、MCP `isError` 线格式。
- 测试：41 通过 / 4 ignored（A14c-2、A17、A18、A21②），原因与选项已列。
- 全量 `cargo test`（默认与 `test-hooks`）0 failed；clippy exit 0；fmt 因仓库既有漂移未过。
- 本地提交 `HEAD`（未推送远端）；14 个实现/契约文件 + 7 个测试同步文件 + 3 个新文件 + 本报告。

