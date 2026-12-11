# Archive 缺口收口（方案 D · 收尾）

- 任务：AM-ARCHIVE-GAP-CLOSE-20261207
- 日期：2026-12-07
- 前置：`archive-gap-stats.md`（archive-only 186 = 已补录 124 + 空载体 60 + 未注册 2）
- 口径：只读实测本机 live 索引（`immutable=1`）与 archive 证据；未改 live 索引、未升版本、未发布

## 0. 五行摘要

1. 先前统计的“2 个未注册 OpenCode 会话”不是 D 漏掉：它们是**活源仍持有、但正文为空**的会话（session 行在、message/part 为 0），D 按 live-first 正确地没有把它们当 archive-only。
2. 这 2 个会话的“补齐后 unit 数 = 0”：live DB、OpenCode `storage/`、archive 三代 baseline 都查过，任何位置都没有正文，因此不存在可检索/可回读的内容；能做的是**把分类显式化**，不再显示为“未注册”。
3. 60 个空载体经逐类抽样确认是**元数据存在、正文确实为空**（Claude：仅 last-prompt/mode/system/attachment；Codex：注入的 environment_context、加密 compaction、超大 session_meta；DSH：仅 session/permission/sandbox 等会话级事件），**不是投影规则漏读**。
4. 新增 `unretrievable_reason=empty_carrier` 登记（`archive_sessions` 追加列，就地迁移、不重建索引）与 `detail.archive` 计数：`empty_carriers`、`unretrievable`、`live_metadata_only`、`duplicate_sessions`，全部不报错。
5. 去重断言：补录始终只处理 `archived − live`；实测与新增回归均为 `duplicate_sessions = 0`，archive-only 未覆盖数从 62 降到 **0**（60 个空载体有明确原因 + 2 个归为活源空会话）。

## 1. 两个 OpenCode 会话（为什么没被注册）

| 会话 | 前 8 位 | live DB 行 | archive 证据 | 补齐后 unit |
|---|---|---|---:|---:|
| `ses_0ccba82f0ffefMBaiPbjJaJ5et` | `ses_0ccb` | session=1, session_v2=1, message=0, part=0, session_message=0 | 三代 baseline 只有 session/session_v2 各 1 行，无任何正文行、无 delta 引用 | **0** |
| `ses_f26878424ffeRV23SiHrgwhTHH` | `ses_f268` | session=1, session_v2=1, message=0, part=0, session_message=0 | 同上 | **0** |

结论：**既不是 manifest 缺字段，也不是 provider 判定错误。**

- 两个 id 都在 archive 的 `session`/`session_v2` baseline 里，但**没有 message/part/session_message 行**；`storage/message/<id>`、`storage/part/<id>` 目录也不存在。
- 活源 OpenCode 仍持有它们的 session 行（标题 `New session - 2026-07-05…` / `2026-09-25…`），所以 live 扫描会把它们写进索引的 `sessions` 表（0 unit）。
- D 的 `opencode_live_sessions()` 把“`sessions` 表里的非注册会话”也算作 live，因此 `wanted = archived − live` 不含它们——这是 live-first 的正确行为，而不是遗漏。
- 旧统计用 `units.origin='live'` 定义 live，看不到“有会话行、无 unit”的 live 会话，才把它们误报成“完全未注册”。

处理：不伪造内容；新增 `detail.archive.live_metadata_only` 明示这类会话（本机实测 = 2），并新增用例锁定“活源空会话不注册为 archive、不产生重复投影”。

## 2. 60 个空载体（真实空 vs 投影漏读）

逐类抽样（本机真实载体，非合成）：

| provider | 数量 | 抽样事实 | 判定 |
|---|---:|---|---|
| claude | 6 | 每个文件 9–11 行，类型仅 `last-prompt`/`mode`/`permission-mode`/`system`/`attachment`/`cost-state`/`continued-in`/`session-owner`，无 user/assistant 消息 | 元数据空载体 |
| codex | 36 | ① 5 个仅 `session_meta` + 一条 `response_item.message`（内容是注入的 `<environment_context>` / `<user_instructions>`）；② 30 个仅 `session_meta` + `response_item.compaction`（`encrypted_content` 不透明）+ 事件；③ `01a070f0`/`01a09f84` 等大文件也只是 `session_meta` 的 `base_instructions`/`dynamic_tools` 或加密 compaction | 元数据空载体；**加密 compaction 无可读正文** |
| dsh | 18 | 解压后仅 `session`/`permission/preset`/`sandbox/mode`/`approval/policy`/`subagent/model-selection-policy`/`agent-preset/selected`/`plugin…`/`command/run`/`session/end-seed`/`activity/status` 等会话级事件，无 user/assistant/tool 内容 | 元数据空载体 |

- 这 60 个此前已由 D 注册为 `projected_units=0`；`skipped_registered_empty` 已在不报错地计数。
- 本次新增：同一次登记写 `unretrievable_reason='empty_carrier'`，`detail.archive` 增加 `empty_carriers` 与按原因的 `unretrievable` 直方图。
- 未发现投影漏读，因此**没有修改投影规则**；`01a070ea` 的活源文件已不在，但其 archive 载体同为仅元数据（抽样确认）。

## 3. 去重保证

- 补录路径固定为 `wanted = archived sessions − live sessions`（JSONL/DSH：`live_sessions()`＝`doc_keys.origin='live'`；OpenCode：`opencode_live_sessions()`＝live units ∪ 非注册 `sessions` 行）；注册表只对 `wanted` 增删，`remove_archive_session` 只删 `origin='archive'` 行。
- 新增 `detail.archive.duplicate_sessions`：= 进入本轮时“已登记且已被 live 行支撑”的会话数（在清理前用内存集合求交），正常为 0；非 0 表示发现并在本轮清掉的双 origin 会话，绝不静默忽略。
- 本机只读断言（当前索引）：`duplicate_sessions = 0`（184 个注册会话：124 有行 + 60 空载体；4154 个 live 会话，交集为空）。
- 新增回归用例：
  - `repeated_archive_projection_never_duplicates_rows`：连续 3 轮对 4 个 source 全量索引，断言每轮 `duplicate_sessions=0`、`COUNT(*) = COUNT(DISTINCT doc_key)`，且每个 archive 会话的登记 `projected_units` 与 `doc_keys` 实际行数一致。
  - `a_registration_on_a_live_session_is_reported_and_cleaned`：人为制造双 origin 登记，断言本轮 `duplicate_sessions=1`、登记被清理、live 行保留（证明该指标不是恒为 0 的空断言）。

## 4. 测试

`agent-memory/tests/archive_registry.rs`（14 项全过）：

- `zero_row_sessions_are_registered_and_skipped_on_the_next_run`：新增断言 `unretrievable_reason='empty_carrier'`、`empty_carriers=1`、`unretrievable.empty_carrier=1`、`duplicate_sessions=0`。
- `live_metadata_only_opencode_session_is_reported_and_never_archived`（新）：活源空会话 `live_metadata_only=1`、不注册、不报错、`sessions` 标签仍在。
- `opencode_empty_carrier_is_registered_with_reason`（新）：archive-only 空会话登记 `projected_units=0` + `empty_carrier`，第二轮 `skipped_registered_empty=1` 且不重建载体。
- `repeated_archive_projection_never_duplicates_rows`（新）：见上。
- `a_registration_on_a_live_session_is_reported_and_cleaned`（新）：见上。
- `archive_sessions_gains_the_reason_column_in_place`（新）：旧形状的 `archive_sessions` 打开后就地加列，并把无原因的零行登记回填为 `empty_carrier`（非零行保持 NULL）。

同批回归：`recall_archive_fallback`(19)、`archive_manifest_cache`(9)、`capture_dsh`(4)、`recall_fulltext`(31)、`p6_cli_surface`(4) 全过。

## 5. 代码改动与统计

改动（仅 D 的记账面，不触投影规则、不改 live 索引）：

- `src/recall/fulltext/mod.rs`：`archive_sessions` 增列 `unretrievable_reason`；`migrate_archive_sessions` 就地 `ALTER TABLE` 并把“无原因的零行登记”回填为 `empty_carrier`（不升 schema 版本、不重建）。
- `src/recall/fulltext/build.rs`：登记读写带 `unretrievable_reason`；新增 `archive_unretrievable_counts()`；常量 `UNRETRIEVABLE_EMPTY_CARRIER`。
- `src/recall/fulltext/fallback.rs`：零行投影登记 `empty_carrier`；`Report`/`detail.archive` 增 `empty_carriers`、`unretrievable`、`live_metadata_only`、`duplicate_sessions`。
- `tests/archive_registry.rs`：上述用例。

前 / 后统计（本机只读实测；“原因”在下一次 `index` 打开索引时就地回填）：

| 项 | 前 | 后 |
|---|---:|---:|
| archive-only 会话（按 unit 口径） | 186 | 186 |
| `detail.archive.archive_only_sessions`（注册数） | 184 | 184 |
| 已补录有 unit | 124 | 124 |
| 空载体（0 unit） | 60（无标签/`unknown`） | 60（`empty_carrier`） |
| 活源空会话（非缺口，不注册） | 2（误报“未注册”） | 2（`live_metadata_only`） |
| **未覆盖且无原因** | **62** | **0** |
| 重复投影（进入本轮时的双 origin） | 0 | 0 |

说明：`archive-only 186` 是“按 live unit 判定的归档独有会话”；`detail.archive.archive_only_sessions=184` 是**注册表行数**（124 有行 + 60 空载体），2 个活源空会话不是缺口、无需注册，两者口径不同不是矛盾。本次遵守“不改本机 live 索引”，未在真实索引上执行 `index`；迁移/回填、计数与不变量均由合成测试覆盖，真实索引的 60 个零行登记会在下一次 `index` 打开时被回填为 `empty_carrier`。

## 6. 复现口径

- archive 清单：`~/.session-evidence/archive/manifests/*.json`
- 会话清单缓存：`~/.agent-memory/cache/archive-inventory/current.json`
- live 索引：`~/.agent-memory/cache/live/{opencode,claude_code,codex,dsh}/fts.sqlite`（`mode=ro&immutable=1`）
- 2 个会话的正文核实：live `opencode.db` 的 `message`/`part`/`session_message`、`storage/{message,part}/<id>`、archive gen1–gen3 baseline chunks。
