# AM-P0 实施报告（索引覆盖、新鲜度自检、会话导出/恢复）

任务：`AM-P0-INDEXP0-20261203`。计划基线：`docs/plans/completed/20261203-index-coverage-and-session-export.md`（已按第三轮评审 5 条冻结项修订）。

本阶段只改 `C:/Project/agent-memory`。源库保持只读；没有升版本、没有打包、没有发布、没有装机、没有推送远端。**没有对真实 live 索引执行全量回补**（原因见 §4）。

---

## 1. 计划修订差异

开工前把评审的 5 条写进计划，新增 **§0.6 开工前冻结（第三轮评审 5 条，2026-12-03）**，并同步改写冲突小节：

| 评审条目 | 计划落点 | 冻结内容 |
|---|---|---|
| 1. 统一 part 身份/去重/排序 | §0.6.1；§1.3、§1.4、§1.6.2 | part 身份 `(session_id, message_id, ordinal, part_type)`；去重键 `(message_id, ordinal, part_type, channel)`；只有同一 tool part 的 input/output 在导出时合并；内联优先/侧表只补缺；缺 `seq` 用固定全序；重复 identity 失败关闭；`part_type` 进入 sqlite-v2 locator 的可选兼容键。 |
| 2. 敏感内容访问/存储/回滚 | §0.6.2；§1.4、§1.8、§7.2 | reasoning 沿用 text 授权但默认不可见；不做密钥正则删除，冻结边界（JSON 字符串、20k/通道、诊断不回显、导出默认不带 raw/blob）；三类摘要 `row_sha256` / `range_sha256` / `index_sha256`；导出 CLI-only 与文件权限；回滚必须“旧二进制 + P0 前索引快照”。 |
| 3. 源侧证据确认漏索引 | §0.6.3；§2.1、§2.2、§2.3 | `kind_lag` 只作 `lag_only` 提示；`confirmed=true` 必须来自源侧探测（`source_rows`/`source_newest`/源会话集合）；预算 `probe_max_rows`/`probe_max_ms`；受影响会话与源会话求交；`stale_kinds` 只列确认项。 |
| 4. 冻结导出/恢复契约 | §0.6.4；§4.3、§4.6 | 单一只读事务快照；流式/NDJSON header+footer；JSON `integrity` 两类滚动 SHA-256；中断/无 footer 一律 `INCOMPLETE_EXPORT`；消息与 part 都带 `data_sha256`/可选 `data_raw`；`opencode-json` 缺 agent/model/time 的失败或 lossy 规则；官方 import 后 `--repair-parts`；raw/非 raw 两档 verify。 |
| 5. D 后切换门禁 | §0.6.5；§6.2、§6.3、§10 | D-1…D-5 / A1–A21 前置不变；切片可在夹具独立验收；`old → migrated_only → rebuild_failed → ready` 四态；单一写入者（`index.lock`）；projector 必须匹配；S7 真实回补排到 S5/S6 之后；S9 配置活库及其别名永久拒写。 |

同时把 §6.2 的 S7 移到 S6 之后，§6.3 的“S2/S3/S4 后立刻真实回补”改为“等 S5/S6”；§10 增加 5 条冻结项与旧 ref/同 ordinal/回滚验收。

---

## 2. 实现清单（S1–S9）

### S1 读取面：多类型 part、可选列、旧 ref

- `src/recall/port/sqlite_v2_parts.rs`
  - `TextPart` → `PartRow`：`ordinal`、`part_type`、`call_id`、`time_created`、`time_updated`、`bytes`。
  - `available()` 仍只要求 5 个基础列；新增 `columns()` 探测 `call_id`/时间列。
  - `visit_message(..., Policy::{TextOnly,All})`：索引投影用 `All`，readback 上下文/recent/legacy 仍 `TextOnly`。
  - `load_part(..., expected_type)`：按 `(message_id, session_id, ordinal, type)` 定位；同一 identity 多行返回 `None`（失败关闭）；`type_from_pointer()` 兼容旧四键 ref。
- `src/recall/port/sqlite_v2.rs`：`load_part` 接受 `/text`、`/reasoning`、`/state/input`、`/state/output`；`parts_for_session` 保持 text-only，ref 带 `part_type=text`。
- `src/recall/refs.rs`：`Locator.part_type`（可选、`skip_serializing_if`）；`v2_part(session, message, part_id, part_type, pointer)`；`same_coordinates` 忽略 `part_type`；旧四键仍可反序列化。
- `src/recall/read.rs`：解析层接受 `part_type` 与三种 pointer；旧 ref 由 pointer 反推；tool/reasoning ref + `context>0` 返回单段而不是 `REF_LOCATOR_MISSING`。

### S2 投影器：role、tool 拆分、reasoning、上限、去重

- `src/recall/port/project.rs`
  - `PartOutcome::Thinking { projection }`；`reasoning` 的空/加密载荷是合法空。
  - `project_tool` 拆出 `tool_input_projection()`；输出损坏不再让整块变 `Unresolved`，input 仍可投影/读回。
- `src/recall/fulltext/build.rs`
  - `Unit` 增加 `message_type/part_type/part_ordinal/message_seq/agent/model/tool_name/call_id`；`doc_digest` 不含这些字段。
  - role 如实映射 `user/assistant/system/synthetic`，未知有文本类型归 `system`。
  - 内联 `content[]` 逐块投影 text/tool/reasoning；tool 产出 input/output 两条 unit；reasoning 单条（20k 上限）；tool input/output 各 20k。
  - 侧表补全：内联为空补全部；内联非空只补 tool/reasoning；按 `(ordinal, part_type, channel)` 去重；重复 identity 删掉该 identity 并计数。
  - `opencode_part_units` 返回 `Vec<Unit>`；sidecar tool 的 output ref 使用 `/state/output`，input 使用 `/state/input`。
- `src/recall/recent.rs`：sidecar 读取改 `TextOnly`；reasoning 永不成为 recent turn；inline tool 的既有 `tail_roles:["tool"]` 行为保留。
- `src/providers/opencode.rs`：消息投影用 `TextOnly` + `has_usable_text()`。
- `src/recall/fulltext/fallback.rs`：V1 archive fallback 传入同样的 part 元数据；V1 locator 不会被错误加 `/state/output`。

### S3 窄表：`doc_keys` 新列、迁移、回填

- `src/recall/fulltext/mod.rs`
  - `doc_keys` 新增：`kind`、`message_type`、`part_type`、`part_ordinal`、`message_seq`、`agent`、`model`、`tool_name`、`call_id`、`index_sha256`。
  - `NARROW_LAYOUT_VERSION=2`；v1→v2 在同一事务里加列并从 `doc_key` 的 locator 段回填 `kind/part_ordinal/part_type`（不读 `units`）；`index_sha256` 旧行留空，重建时写入。
  - 新索引 `doc_keys_kind_ts`、`doc_keys_session_kind`、`doc_keys_export`；`repair_narrow_columns` 在需要时重算 part 元数据。
- `Writer::insert` 写入全部新列（`index_sha256 = sha256(unit.text)`）。

### S4 部件水位

- `SqliteWatermark` 增加 `part_max_rowid`、`part_max_updated`（`serde(default)` 兼容旧水位）。
- 增量轮在消息尾之后：
  - rowid 尾：`SELECT DISTINCT session_id FROM session_part WHERE rowid > ?`；
  - 原地更新：`time_updated > ?`（宿主有该列时）；
  - 命中的会话并入 `work` 重投影；`rowid` 回退时从 `-1` 全量重扫；`unchanged` 轮不碰 `session_part`。
- full/legacy 轮写入当前 host 水位。

### S5 契约

- `CONTRACT_VERSION=4`。
- `ROLE_SYSTEM/ROLE_SYNTHETIC`，`ALL_ROLES` 6 项；`UNIT_KIND_REASONING`，`ALL_UNIT_KINDS` 4 项。
- `WARN_INDEX_KIND_STALE`，`SEARCH_WARNING_CODES` 6 项。
- 默认搜索在 exact/hybrid 词法通道追加 `kind <> 'reasoning'`；`detail.exact.reasoning_excluded=true`；legacy 扫描跳过 `Thinking`。
- MCP `roles`/`kinds` 枚举同步；`mcp` 契约版本断言更新。

### S6 新鲜度

- `src/recall/fulltext/freshness.rs`（新）
  - `KindStat` 存入 `meta.kind_stats`；构建 finalize 计算（index 窄表统计 + 源侧探测）。
  - text 用构建轮观察到的源时钟（无需额外全表读）；tool/reasoning 读 `session_part`，按预算取行数/最新时间/会话集合。
  - 确认 stale 的三条证据；`affected_sessions` 与源会话求交，覆盖“长会话以前有工具、切换后漏了”。
  - `apply_source_stale` 用文件戳覆盖 `source_changed`；`kinds_value` 输出 `confirmed/evidence/source_rows/source_newest_ts/stale_kinds`。
- `coverage.rs`：`coverage.kinds` 来自 `meta.kind_stats`，查询路径不扫源表。
- `query.rs`：`stale_kinds` 非空时追加 `WARN_INDEX_KIND_STALE`。
- `index-health` CLI：只读；探测新列；输出 `projector{expected,stored,matches}`、每 kind 状态、受影响会话/样本；退出 0/8/3；`probe_budget_exceeded` 单独 status。
- `index` CLI 构建报告在 `detail.stale_kinds` 非空时追加 `index_kind_stale`。

### S7 回补

- `index --rebuild` 路径 + `OPENCODE_PROJECTOR_VERSION=projector-4-opencode-parts` 触发 opencode 全量重建。
- 夹具验证：`rebuild_on_a_frozen_fixture_is_idempotent`（两次全量重建 digest 相等、rows 相等）。
- **真实 live 全量重建未执行**（见 §4）。

### S8 会话级导出

- `src/session_export.rs`（新，放在 `src/` 而非 `src/recall/`，避免破坏 recall 的“无任意物理路径解析/无写文件”边界）
  - CLI：`session export --config --source --session [--mode live|index|auto] [--format am|opencode-json] [--out] [--stream] [--raw-parts] [--max-part-bytes] [--include-blobs] [--allow-lossy-import]`。
  - live：单只读事务；消息一条条流式写出；sidecar 优先，内联回退；tool input/output 两条 unit 合成一个导出 part；消息与 part 都带 `data_sha256`、可选 `data_raw`。
  - JSON：`integrity{messages_sha256,parts_sha256,...}`；NDJSON：header/message/footer，footer 才表示完整。
  - index：`doc_keys`+`units` 分组；`level=lossy`、`missing[]`；同 ordinal tool 两通道合并；`message_text` 回到消息 `text`。
  - `opencode-json`：`{info,messages[]}`；assistant 内容来自 parts；缺 agent/model 默认失败、`--allow-lossy-import` 才补 unknown；时间缺字段按 `created` 填。
  - `.tmp` + rename、`.sha256` 旁文件、Unix 0600；`--out` 不得在配置源根内。

### S9 恢复

- `session restore --config --source --from --target [--session-id] [--project-id] [--replace] [--allow-live] [--i-understand-live-write] [--verify] [--repair-parts]`。
- 默认只写副本；配置活源（规范化路径/符号链接/相对路径别名）永久拒写；`--allow-live` 仅对非配置源生效且需二次确认。
- 三表直写，按目标实际列自适应（合成夹具缺 `project_id`/`time_updated` 也能恢复）。
- `--verify` 做语义逐消息/逐 part 比对；raw 档写入时逐字节校验 `data_sha256`。
- `--repair-parts`：官方 `opencode session import` 之后补写 `session_part`，UI 才可见文本。

### 切换门禁

- `session_export::index_state()`：`old`（缺列）/`migrated_only`（projector 或 kind_stats 不匹配）/`ready`。
- `IndexWriteLock`：`index` CLI 在 `<cache_root>/index.lock` 上 `create_new`；占用返回 `EX_LOCK(4)`；6 小时以上视为陈旧；进程退出 `Drop` 删除。
- `index-health` 输出 projector 匹配；只有 `ready` 放量（`migrated_only` 的 index 导出标 lossy）。

---

## 3. 用例矩阵（计划条目 → 用例）

| 计划项 | 用例 / 位置 |
|---|---|
| C1 tool 两通道 | `sidecar_tool_yields_input_and_output_refs_that_read_the_whole_part`（`tests/recall_session_parts.rs`） |
| C2 输出损坏仍产 input | `damaged_rows_are_partial_and_visible`（`tests/recall_opencode.rs`，`CONTENT_UNRESOLVED=1`） |
| C3/C4 reasoning 索引/空载荷 | `reasoning_projects_as_thinking_and_stays_out_of_text`（`port/project.rs` 单测）；`session_part_units_survive...` 默认不可见、显式 `kinds:["reasoning"]` 可见 |
| C5 内联 tool/reasoning | 现有 `tests/recall_fulltext.rs` V2 内联夹具 + `inline_content_takes_precedence...` |
| C6 system/synthetic | `system_and_synthetic_text_keep_their_role` |
| C7 内联+侧表去重 | `inline_content_takes_precedence_over_side_table_text`；增量末段同 ordinal text+reasoning 共 3 行 |
| C8/C8b 读回/旧 ref/重复身份 | `part_ref_reads_one_row_and_detects_raw_data_changes`；`legacy_four_key_sidecar_ref_still_reads`；`duplicate_part_identity_fails_closed` |
| C9 reasoning 读回 | C3 用例中显式 `kinds:["reasoning"]` 后 `memory_read` |
| C10 tool/reasoning + context | 实现为 part-only（`read.rs` non_text 分支）；无独立断言（见 §4） |
| C11/C11b 部件水位 | `part_watermark_sees_appended_and_updated_parts_outside_the_slice`（50 会话，尾部/原地更新均在滚动切片外） |
| C12 契约 | `tests/recall_contract.rs`（6 个搜索警告；6 roles/4 kinds）；`tests/recall_cli_mcp.rs` v4 |
| F1/F3/F4/F6 新鲜度 | `freshness_confirms_source_rows_missing_from_the_index`；`index_health_cli_reports_confirmed_stale_with_exit_8` |
| F2/F5/F7/F8 | 部分由实现覆盖（`lag_only`、缺列 8、热路径只读 meta、RFC3339）；无独立夹具（见 §4） |
| B1–B8 | `rebuild_on_a_frozen_fixture_is_idempotent`；`live_export_merges...`；`index_export...`；`restore_to_a_copy...`；现有 `failed_rebuild_rolls_back...` |
| E1/E3/E6/E7/E8/E9 | `live_export...`、`index_export...`、`restore_to_a_copy...`、`session_cli_exports_and_refuses_the_live_target`、`ndjson_export...` |
| E2 opencode-json | `opencode_json_export_carries_agent_model_time_and_content` |
| E4/E5 删除窗口 | 未单独构造（逻辑在 `export_index` 的 `NOT_FOUND`/`notes`，见 §4） |

---

## 4. 未实现项、限制与原因

1. **真实 live 索引回补未执行**：S7 的夹具重建/幂等已验证；对 `~/.local/share/opencode/opencode.db` 的 4.2 GiB live 索引做 10–30 分钟全量重建需要停定时索引的窗口，本会话未取得该窗口，也不应在未确认时改写其他 agent 正在使用的 live 索引。计划 §0.6.5/§6.2 已把真实回补放到 S5/S6 之后；建议按“`VACUUM INTO` 快照 → `index --rebuild` → `index-health` → 放量”的门禁单独执行。
2. **S9 的目标别名保护只覆盖规范化路径/符号链接/相对路径**；Windows 硬链接（同 FileId、不同路径）未检测。计划冻结写的是“FileId/硬链接/符号链接”，实现受现有依赖限制只做了 canonical path。未新增依赖（要求不新增依赖面）。
3. **`probe_max_ms` 未强制超时**：源侧探测只按 `probe_max_rows` 限行；`probe_max_ms` 进入阈值输出但未接 `progress_handler` 计时。风险是极端慢盘下 `index-health` 变慢，不会误报 stale。
4. **`index_reasoning` 配置开关未实现**：reasoning 总是索引、默认不返回；`disabled` 状态只作为契约值存在。关闭通道需要额外配置/重建语义，超出本轮 5 条冻结的最小实现。
5. **`--include-blobs` 只解析、不实现**：当前不导出二进制；AM 导出默认不带 blob 与 raw，符合“默认安全”，但选项尚未接线。
6. **NDJSON 只导出、不支持 restore**：`load_export` 只接受 AM JSON。NDJSON 的完整性由 header/footer 表达；若中断，没有 footer。恢复端对 NDJSON 返回 `INVALID_EXPORT`，不是 `INCOMPLETE_EXPORT`。
7. **index 模式导出按整会话分组**：`doc_keys` 行先按消息分组到内存，未做到严格“单消息常量内存”；大会话（尤其大量 tool 行）会占用与该会话索引行数成正比的内存。live 模式是逐消息流式。
8. **F5/F7/E4/E5 没有独立夹具**：缺列/`metadata_unavailable` 与热路径只读 meta 由实现保证，但没有专测；删除窗口的 `NOT_FOUND` 逻辑未构造端到端用例。
9. **C10 的 `detail.context_scope` 未加**：tool/reasoning + context 已返回 part-only 且不报 `REF_LOCATOR_MISSING`，但没有新增 read `detail` 子键（避免扩大 `READ_RESPONSE_KEYS`/D 契约面）。
10. **live 导出的 `session_part` 读取使用固定列**：真实 OpenCode schema 有 `call_id`/`time_created`/`time_updated`；读取面已探测这些可选列，但 `sidecar_parts` 的导出 SQL 没有按探测结果降级，更老的变体缺列会报错。
11. **`index.lock` 只在 CLI `index` 分支获取**：库函数 `index_all` 仍可被程序化并发调用；生产定时任务走 CLI，因此受锁保护。

---

## 5. 自检结果

执行的命令与结果：

- `cargo test --no-fail-fast` → 全部 target 通过，0 failed。
- `cargo test --no-fail-fast --features test-hooks` → 全部 target 通过，0 failed。
- `cargo clippy --all-targets` → 通过（仅既有风格类 warning 与新增函数的 `too_many_arguments`；无 error）。
- `rustfmt --edition 2021` 应用于新增/重写的 `src/session_export.rs`、`src/recall/fulltext/freshness.rs`、`src/recall/port/sqlite_v2_parts.rs`、`tests/recall_session_export.rs`。
- 未执行：升版本、打包、发布、装机、远端推送、真实 live 回补。

测试覆盖的关键行为：tool 两通道、reasoning 默认隐藏/显式可见、旧四键 ref、重复 identity 失败关闭、内联优先、system/synthetic role、部件 rowid/时间水位、源侧确认 stale、index 导出 lossy、live/raw/NDJSON/opencode-json 导出、副本恢复与活库拒写、冻结夹具重建幂等。

---

## 6. 会话内 8 行摘要

1. 计划已补第三轮 5 条冻结项（§0.6），并同步改写冲突小节与 S7 顺序。
2. S1/S2：sidecar 读取支持 text/tool/reasoning，tool 拆 input/output，reasoning 成独立 kind，内联优先去重。
3. S3：`doc_keys` 增 10 个窄列 + 迁移/回填 + 3 个索引，旧库可打开。
4. S4：新增 `session_part` rowid/`time_updated` 水位，滚动切片外的追加与原地更新可在一轮内看到。
5. S5：契约升 4，新增 reasoning kind、system/synthetic role、`WARN_INDEX_KIND_STALE`，默认搜索隐藏 reasoning。
6. S6：`kind_stats` + 源侧探测 + `index-health`，区分时间差提示与确认漏索引，预算超限不误报。
7. S8/S9：live/index/opencode-json/NDJSON 导出、完整性标记、副本恢复、`--repair-parts`、活库拒写。
8. 自检：默认与 `test-hooks` 测试全绿，clippy 无 error；真实 live 回补未执行，留待切换窗口。
