# AM-PLAN-INDEX-COVERAGE-20261203 — 索引覆盖、新鲜度自检与会话导出（计划稿）

**状态**：completed（0.2.6 已发布：索引覆盖 + session export/restore）。**本阶段只写本文档：未改代码、未升版本、未装机、未重启、未写索引、未动套件仓。**

**任务**：`AM-PLAN-INDEX-COVERAGE-20261202`。排在 D 方案（`20261202-hermes-carrier-observation`）**实现并通过审计之后**执行。

**范围**：`agent-memory` 的 OpenCode `sqlite-v2` 活源索引（`cache/live/opencode/fts.sqlite`）与 `memory_search` / `memory_read` / `memory_recent` 的可见契约；以及在同一条读取路径上新增的会话级导出接口。

**一句话结论**：2026-11-23 之后 OpenCode 把 part 从 `session_message.data.content[]` 搬到了 `session_part`，而 AM 的 sidecar 读取器只取 `type='text'`；于是 sidecar 的 tool/reasoning 再没进过索引，reasoning 在内联/侧表都从未被投影，tool 只在内联时期被投影过；消息类型又被压成 user/assistant。修法是**补读取面 + 补投影规则 + 补窄表元数据**，不重建 FTS5 表；新鲜度用**按 kind 的 `MAX(ts)` 状态**在构建时算一次、查询时只读 `meta`；回补用**一次全量重建**保证幂等；导出按“活库精确 / 索引有损”两档交付，不把 AM 说成灾备。

---

## 0. 证据、根因与边界

### 0.1 本稿的实测口径

以下均为 **2026-12-01 21:5x–22:0x** 在本机只读查询的结果。索引与源库都在持续写入，数字会随会话增长；落地验收应重新取数，不以本文数字为冻结断言。

| 对象 | 读数 |
|---|---|
| `~/.local/share/opencode/opencode.db` | 8,774,422,528 B（约 8.17 GiB） |
| `~/.agent-memory/cache/live/opencode/fts.sqlite` | 4,505,616,384 B（约 4.20 GiB） |
| `session_v2` | 3,318 会话 |
| `session_message` | 122,959 行；`data` 合计 1,851,920,495 B（约 1.73 GiB） |
| `session_part` | 16,889 行；`data` 合计 74,498,699 B（约 71 MiB）；读取时仍在增长 |
| 索引 `units` | `text` 40,178；`tool_input` 131,677；`tool_output` 130,008；合计 301,863。其中 live：text 39,166 / input 128,700 / output 127,043；archive fallback：text 1,012 / input 2,977 / output 2,965 |
| 索引 `doc_keys` | 301,863 |
| `kind='text'` 的 `MAX(ts)` | `1796132864124` = 2026-12-01 21:47:44 +08 |
| `kind='tool_input'` 的 `MAX(ts)` | `1795371199453` = **2026-11-23 02:13:19 +08** |
| `kind='tool_output'` 的 `MAX(ts)` | `1795371186568` = **2026-11-23 02:13:06 +08** |
| `session_part` 最早行 | `reasoning` 2026-11-23 23:23:33；`text` / `tool` 2026-11-23 23:24:29 |
| 内联 `content` 最后一条非空 assistant | 2026-11-23 02:30:20；02:30–22:18 无消息 |
| 有 `session_part` 的会话 / 消息 / part | 133 / 7,222 / 16,889；按 tool 拆两 unit 估算 26,881 unit |
| 内联 `content` 的 part 统计 | `text` 28,032 项 / 11.2 MB；`tool` 128,700 项 / 1.27 GB（单条最大 23.3 MB）；`reasoning` 75,946 项 / 175.9 MB（单条最大 201 KB） |
| 受影响会话（有 text 且**从未**有 tool unit） | **140**；cutoff 之后 text unit 1,781 条，分布在 145 个会话 |
| 上一轮索引（增量） | 4,516 ms；读 442 MB；`rows=301,863`；`vectors.rows_reused=40,172` |

> **与反馈报告的差异**：报告写工具索引停在 `2026-11-23 16:26`；本稿在索引里读到的是 `1795371199453` = **02:13:19 +08**。两者相差约 14 小时，**原因尚未定论**（可能是报告读数时点/旧索引状态/另一台机器的时区或数据差异）；本稿只把它作为待复核事实，不据此推断“不是时区差”。落地时以 `SELECT kind, MAX(ts) FROM units GROUP BY kind` 和源库 `session_part` 的首行时间为准，并在回补报告里记录两边读数。

### 0.2 根因链（按代码路径）

1. **载体切换**：OpenCode v2 从 2026-11-23 起把消息的 part 写入 `session_part`（`message_id`、`session_id`、`ordinal`、`type`、`call_id`、`data`），`session_message.data.content` 变为 `[]`。切换前的 part 在内联 `content[]`，切换后在 sidecar。
2. **sidecar 只读 text**：`src/recall/port/sqlite_v2_parts.rs:70-92` 的 `visit_message` 固定 `type = 'text'`；`:97-126` 的 `load_part` 固定 `p.type = 'text' AND m.type = 'assistant'`。sidecar 的 `tool` 与 `reasoning` 从未进入投影；内联时期的 tool 仍被投影过（所以历史 `tool_input` 有 13 万条）。
3. **reasoning 被归类为忽略**：`src/recall/port/project.rs:56-101` 的 `classify_part` 只识别 `text` / `tool`；`reasoning` 落到 `PartOutcome::Ignored`。即使读取面放开，也产不出 unit。
4. **消息类型被压平**：`src/recall/fulltext/build.rs:2213-2217` 的 `opencode_units` 只把 `message_type == "user"` 映射成 `user`，其余全部 `assistant`。`system`（2,799 条）与 `synthetic`（944 条）的顶层 `text` 因此被标成助手发言；这正是事故恢复里 39 条系统通知错位的来源。
5. **顺序信息不在索引里**：`session_part.ordinal` 与 `session_message.seq` 都没有进入 `doc_keys`；`units` 只有 `ts`、`pointer`、`locator`。恢复只能按时间猜 part 次序。
6. **索引不是备份**：`refresh_sessions` 每次构建重建 `sessions` 表，`remove_stale_session_rows` 在会话从源库消失后删掉它的 live 行。事故当时的 782 条文本能救回，是因为删除发生在下一次索引构建之前；**下一个回合之后，索引里也不会再有这个会话**。

### 0.3 本稿不解决什么

- 不改变 OpenCode 的删除语义，不监听/拦截删除事件（见 §5）。
- 不把 AM 索引变成唯一灾备；灾备建议改成 `VACUUM INTO` 定期快照（见 §5.2）。
- 不索引 `step-start` / `step-finish` / `patch` / `snapshot` / `file` / `agent` 等非对话 part；导出在活库模式下可以原样带走它们，索引模式不承诺。
- 不改变语义向量分支的输入范围：只有 `user` / `assistant` 的 `text` 单元进向量；`tool`、`reasoning`、`system`、`synthetic` 一律不进（见 §1.5 `is_conversation_unit`、§1.9）。

### 0.4 与 D 方案的关系

D 方案改的是 Hermes 源的载体观测、事务边界、错误优先级与 `source_status` 契约，落点集中在 `read.rs` / `search.rs` / `providers/mod.rs` / `contract.rs`。本计划同样要动 `read.rs`、`contract.rs`、`fulltext/*`，且会把 `CONTRACT_VERSION` 从 D 的 3 推到 4。**先 D 后本计划**，避免在 D 的审计基线上反复改契约：

| 依赖 | 要求 |
|---|---|
| D-1…D-5 | 已实现并通过 D 的 A1–A21 审计 |
| D-6 / D-7 | 不要求；本计划不依赖 recent 的载体迁移，也不依赖缓存来源身份 |
| D 的契约版本 | 先把 `CONTRACT_VERSION=3` 的冻结键集稳定下来；本计划落地时统一升 4 |
| D 的读回结构 | `memory_read` 的 `diagnostics[]` / 顶层 `detail.carrier` 已稳定；本计划的 tool/reasoning 读回沿用同一套错误码与结构 |

### 0.5 独立复审修订记录（2026-12-03）

复审提出 9 条阻断项，本稿逐条修正；编号与落点如下。

| # | 复审阻断项（摘要） | 本稿落点 | 修法 |
|---|---|---|---|
| 1 | `part_id=ordinal` 在 `(ordinal,type)` 唯一键下会取到任意类型 | §1.2、§1.4、C8b | `Locator` 增 `part_type`；`load_part` 按 `(message_id, session, ordinal, type)` 定位；旧 ref 按 pointer 反推；无法消歧则拒绝 |
| 2 | 部件水位只追 rowid，漏原地 UPDATE（tool output 完成态） | §1.7、C11b、§7.1-15 | 增 `part_max_updated` 与 `time_updated > ?` 路；滚动切片兜底；记录成本与乱序上限 |
| 3 | 现有测试锁死“reasoning 不可检索”，回归无法全绿 | §6.2 S5、§6.4、C3/C12 | 明列要反转的 `recall_session_parts`/`recall_fulltext` 断言与新期望 |
| 4 | 查询侧不迁移，旧索引缺新列，“打开即可读/现场算”不成立 | §1.6.4、§2.4、F5 | 查询侧探测 `pragma_table_info`；缺列返回 `metadata_unavailable` 并提示先跑 `index`；F5 三档 |
| 5 | 默认导出无 `data_raw` 时 `data_sha256` 校验必然失败 | §4.3、§4.6、E6/E6b | 有 raw 才逐字节校验；无 raw 只校验重序列化字节并标 `byte_exact:false` |
| 6 | `providers/opencode.rs` 是第 5 个 `visit_message` 调用点，未列改动 | §1.2、§1.5、§8 | 补该调用点，使用 text-only 读取器，保持内联先/sidecar 后与成本说明 |
| 7 | 默认排除 reasoning 只覆盖 exact，legacy 会泄漏 | §1.9、§6.3 | 默认排除做成通道无关；legacy/hybrid 词法都丢弃；发布顺序先重建 |
| 8 | 活源上“两次重建 digest 相等”不可稳定验证 | §3.5、B4 | 改为冻结副本/`VACUUM INTO` 快照上比较；活源只断言旧行不变+允许新增 |
| 9 | `source_newest` 是索引自证，整链停摆不会告警 | §2.1–2.3、F3/F3b | 拆成 `index_newest`（通道偏科）与 `source_stale_since`（源侧文件戳）；`inactive` 只在后者为空时允许 |

补充修正：§4.4 删除“会话被删后仍可从 units 取 title”的错误表述；§0.1 的 16:26/02:13 差异改为待查结论，不推断机制。

**第二轮复审（6 条未闭环 + 1 条文档失真）落点**：§1.2（`load_part` 保留 `p.type` 条件）、§1.5/§8（`read.rs:3205-3400` 解析层闭集/pointer/`Locator` 重建；`src/providers/opencode.rs` 与 `src/recall/providers/opencode.rs` 两个文件分清）、§1.3（去重改为内联 text 优先）、§2.2/§2.4（source 侧判定在查询时合成；缺列/stale 均为 8，IO 才 3）、§3.3/B7（sidecar text 的 `doc_key` 会变，相关会话重嵌入）、§4.6/E6b（`--verify` 分 raw/非 raw）、§6.4（补 `:157-161` locator 断言）、§10（digest 限定冻结副本）。

### 0.6 开工前冻结（第三轮评审 5 条，2026-12-03）

本节是**开工基线**，与后文冲突时以本节为准；后文对应小节已同步改写。五条分别冻结身份/去重/排序、敏感内容、新鲜度证据、导出/恢复契约与切换门禁。

#### 0.6.1 Part 身份、去重与排序（冻结）

**身份**：一个 part 由 `(session_id, message_id, ordinal, part_type)` 唯一标识。`part_type ∈ {message_text, text, tool, reasoning}`：`message_text` 只用于 user/system/synthetic 的消息级文本，`ordinal=0`；sidecar 只有 `text|tool|reasoning` 三种。locator 在 `sqlite-v2` 代新增**可选** `part_type`（`skip_serializing_if = Option::is_none`），键集变为 `session_id, session_message_id, part_id, pointer, part_type?, archive_fallback?`；旧四键 ref 合法，读回/导出/`same_coordinates` 都接受。

**unit 唯一键**：仍是 `doc_key = source_id ␟ rel_path ␟ locator ␟ kind`。同一个 tool part 的两条 unit 用 `kind`（`tool_input`/`tool_output`）与 `pointer`（`/state/input`、`/state/output`）区分，**不合并 unit**；只在导出时合成一个 `parts[]` 条目。

**投影去重键**：`(message_id, ordinal, part_type, channel)`。`channel` 由 `kind` 决定：`text`/`reasoning` 共用 `text` 通道但 `part_type` 不同；tool 的 input/output 共用 `part_type=tool` 但 `channel` 不同。禁止只用 `(message_id, ordinal)` 去重。

**冲突规则（内联 vs 侧表）**：
1. 同一消息既有内联 `content[]` 又有 `session_part` 行时，**逐 part 逐通道**取内联；内联没有的 `(ordinal, part_type, channel)` 才由侧表补。
2. 内联 `content[]` 的下标就是内联 part 的 `ordinal`；侧表用行内 `ordinal`。两者同号是正常情况（OpenCode 把同一 part 搬到了侧表），不是重复。
3. 若内联与侧表在同一 `(ordinal, part_type, channel)` 都有内容，保留内联并在构建计数 `index.opencode_inline_side_conflicts`；不得两条都写，不得让侧表覆盖内联。
4. `user` 消息的 `content[]` 只取 `text`；`system`/`synthetic` 只取顶层 `text`（`part_type=message_text`）；两者都不向侧表补 tool/reasoning。

**缺 `seq` 的稳定顺序**：`seq` 列缺失或 NULL 记为 `0`；排序键固定为 `(message_seq, message_id, ordinal, part_type, channel)`，其中 `channel` 次序为 `text < tool_input < tool_output`（reasoning 与 text 同通道，用 `part_type` 在前一步已分开）。导出/恢复/测试断言都使用这个全序，不依赖 SQLite 返回顺序。

**同类型重复行的错误行为**：live schema 的 PK 保证 `(message_id, session_id, ordinal, type)` 唯一。若变体 schema 或损坏夹具出现同 identity 多行：
- 投影**失败关闭**：不产出该 identity 的任何 unit，计数 `index.opencode_duplicate_part_identity`；
- 读回返回 `REF_LOCATOR_MISSING`（不任取一行，避免 `row_sha256` 漂移）；
- 导出返回 `DUPLICATE_PART_IDENTITY` 并终止该会话导出（不产出“看起来完整”的文件）。

**验收**：同一 ordinal 的 `text` 与 `reasoning` 都能索引、读回、导出为两个 part；tool 的两条 unit 只合成一个导出 part；旧四键 ref 仍能读回；重复 identity 走失败关闭路径。

#### 0.6.2 敏感内容：访问、存储、回滚（冻结）

**授权模型**：本计划不新增 ACL；`reasoning` 沿用 `text` 的授权（同一次 `memory_search`/`memory_read` 调用、同一源作用域）。差别只在**默认可见性**：未显式 `kinds` 时 reasoning 不进入 exact/hybrid/legacy 任一通道；显式 `kinds:["reasoning"]` 才返回。`reasoning` 永不进入 `memory_recent`、brief、向量分支、`context` 前后文。

**工具凭据**：不在摄取期做“疑似密钥”正则删除——那会破坏 `row_sha256`/可读回投影/导出保真，也会造成漏删误删。冻结的是边界：索引体只含 JSON 字符串字段（二进制/blob 字段不投影）、每通道上限 20,000 字符、命中片段与诊断不回显完整正文、导出不默认带 `--raw-parts`/`--include-blobs`。命令里出现的凭据与今天 `tool_input` 的暴露面相同，不因本计划扩大；文档明确“索引与导出包含工具命令原文，按源库同等敏感对待”。

**二进制载荷**：`session_part.data` 必须是 JSON 对象；非 JSON、非对象、空行、超 64 MiB 的单行不投影（沿用 `MAX_DATA_BYTES`）。`tool.state.input/output/content` 只接受字符串或 `{type:"text",text}` 数组；其它类型视为输出损坏：input unit 照常产出，output 缺省并计数。`--include-blobs` 是本计划唯一允许二进制进入导出文件的开关，默认关闭。

**三个摘要，分别定义**：

| 名称 | 计算对象 | 用途 |
|---|---|---|
| `row_sha256` | 源行原始字节（`session_part.data` 或内联父行 `session_message.data`） | 读回严格校验；不因截断变化 |
| `range_sha256` | **完整可读回投影**（tool 的 `name+input+output`、reasoning/text 的全文），不截断 | ref 的范围校验；tool 两条 unit 共享 |
| `index_sha256` | 实际写入 FTS 的通道正文（可能截断） | 判断 `truncated`、索引体等价性测试；不进入 `hit_id` |

`truncated = index_sha256 != sha256(channel_body_before_truncation)`；`range_*` 永不因截断改变。`index_sha256` 存 `doc_keys.index_sha256`（窄列），不改变 `doc_key`/`doc_digest`。

**原始导出的授权与文件权限**：`session export` 只在 CLI，不新增 MCP 工具；导出目录 `<cache_root>/exports/`，文件先写 `.tmp` 再 rename；Unix 设 `0600`，Windows 用当前用户 ACL（尽力而为，失败只告警不阻断）；`--out` 不得落在配置的源根内。`--raw-parts`/`--include-blobs` 是显式选项，默认关闭。

**回滚规则**：新二进制写入 reasoning 后，**不允许只换回旧二进制**——旧二进制的 `Row::unit_text` 会把 `kind=reasoning` 落到 text，默认搜索会泄漏。回滚必须“旧二进制 + P0 之前的索引快照”（`VACUUM INTO` 的 `fts-pre-p0.sqlite`）。§7.2 的演练按此执行。

**验收**：伪凭据、二进制/非 JSON、超长 UTF-8 三类夹具覆盖搜索、直接 ref、导出、降级四路径；`truncated` 与三个摘要各自可复算；旧二进制 + 旧快照的默认搜索无 reasoning 泄漏。

#### 0.6.3 新鲜度：时间差提示 vs 已确认漏索引（冻结）

`kind_lag`（索引内部各 kind 的 `MAX(ts)` 差）只产生**提示**，不单独告警。确认漏索引必须来自**源侧证据**：

1. **源侧核对**（`index-health` 与构建 finalize 都做，查询热路径不做）：按 kind 打开源库只读，在预算内取该 kind 的源行数/源最新时间/源会话集合。
   - `text`：`session_message` 中 `type IN ('user','assistant','system','synthetic')` 且有 `text` 或非空 `content[]` 的行，`MAX(time_updated/time_created)`。
   - `tool`/`reasoning`：`session_part` 中对应 `type` 的行，`MAX(time_updated)`，并取 `DISTINCT session_id`（用于受影响会话）。
   - 源侧无 `session_part` 表 → 该 kind 的源证据为 `none`（不确认、不告警）。
2. **预算**：`freshness.probe_max_rows`（默认 200,000，按 `session_part` 行数上界）与 `freshness.probe_max_ms`（默认 2,000）。超预算返回 `probe="budget_exceeded"`、`state="unknown"`、`reason="probe_budget_exceeded"`，不判 stale，不误报。
3. **确认 stale**（唯一会出 `WARN_INDEX_KIND_STALE` 的情形）：
   - `source_rows > 0` 且 `index_rows == 0`；或
   - `source_newest > index_newest` 且差值超过 `kind_lag_seconds`（同一阈值，但现在有源侧时间作证）；或
   - 该 kind 的源会话集合中存在“索引有 text、却没有任何该 kind 行”的会话（源侧逐会话证据）。
4. **不确认**：休眠机器（`source_stale_since=None` 且源最新时间也旧）、长时间纯聊天（源侧没有该 kind 的新行）、新 kind 从未写过（`unestablished`）、索引刚建（`unknown`）。
5. **`index-health` 源侧核对窗口**：`freshness.probe_window_days`（默认 30）。窗口内没有源行但历史有 → 用 `index_rows>0` 判 `inactive`；窗口外不扫，避免无界。
6. **受影响会话 SQL**：不再用“text 比 kind 新”单条件，而是与源侧会话集合求交：

```sql
-- :src_sessions = 源侧该 kind 的 DISTINCT session_id（预算内）
SELECT d.session_id, MAX(d.ts) AS newest_text
FROM doc_keys d
WHERE d.kind = 'text' AND d.origin = 'live'
  AND d.session_id IN (:src_sessions)
  AND NOT EXISTS (
      SELECT 1 FROM doc_keys k
      WHERE k.session_id = d.session_id AND k.kind = :kind AND k.origin = 'live'
  )
GROUP BY d.session_id
ORDER BY newest_text DESC
LIMIT :limit;   -- 计数用 COUNT(DISTINCT)，样本 LIMIT 5
```

这覆盖“长会话以前有工具、切换后漏了”：只要源侧该会话仍有 tool 行，它就在 `:src_sessions` 里，不要求它的 text 比 kind 的 `MAX(ts)` 新。

**`source_status` 口径**：`coverage.kinds[kind]` 增加 `confirmed`（bool）、`evidence`（`source_probe|none|budget_exceeded`）、`source_rows`、`source_newest_ts`、`affected_sessions`、`sample_sessions<=5`、`lag_only`（`state=current` 但 `kind_lag` 超阈值时的提示位）。`stale_kinds` 只列 `confirmed=true` 的 kind。

**退出码**：`index-health` 0（无确认 stale；含 `lag_only`/`inactive`/`unestablished`/`unknown`）、8（确认 stale 或 `metadata_unavailable`）、3（IO/索引打不开）。`probe_budget_exceeded` 归 8 但 `status="probe_budget_exceeded"`，与 stale 分开。

**验收**：休眠/长时间纯聊天无确认告警；源有数据但索引零行确认告警；已有旧 tool 的长会话出现在计数与样本；超预算不误报且 `status` 可区分。

#### 0.6.4 导出/恢复可执行契约（冻结）

**快照**：导出在一个 SQLite **读事务**内完成（`BEGIN` + `query_only`），会话元数据、消息、part 全部来自同一快照；`source.snapshot = {mode:"read-transaction", opened_at, schema_gen}`。并发写入只会让下一次导出的快照不同，不会让单次导出前后不一致。

**内存有界**：遍历按 `seq, ordinal` 流式读取，逐消息投影、逐消息写出；JSON 模式不在内存聚合全部 `messages`，NDJSON 模式一行一条消息。单 part 超过 `--max-part-bytes`（默认 64 MiB）只写元数据 + 摘要 + `truncated:true`。

**完整性标记**：
- JSON：顶层 `integrity = {complete:true, message_count, part_count, messages_sha256, parts_sha256}`；`messages_sha256`/`parts_sha256` 分别是对“每条消息/每个 part 的 canonical JSON + `\n`”的滚动 SHA-256；写入顺序固定。
- NDJSON：首行 `{"record":"header","schema":...,"session":...,"completeness":...,"source":...}`；中间每行 `{"record":"message",...}`；末行 `{"record":"footer","integrity":{...},"complete":true}`。**没有 footer 或 footer `complete` 不为 true 的产物一律视为不完整**（`INCOMPLETE_EXPORT`），恢复端拒绝。
- `.tmp` + rename；成功写 `.sha256` 旁文件；中断只留下 `.tmp`（或未含 footer 的 NDJSON），不得被当成完整导出。

**消息/part 载荷**：每条消息都带 `data_sha256`（消息原始行字节）与 `data`（解析对象；`--raw-parts` 时另带 `data_raw`）；每个 part 带 `data_sha256`、`data`、可选 `data_raw`、`carrier`、`time`、`call_id`。消息级 `time` 保留四个字段，缺项写 `null`。tool 的 input/output 两条 unit 在导出时按 `(ordinal, part_type)` 合成一个 part，输入/输出都缺失时该 part 标 `missing`。

**`opencode-json` 的缺值处理**（仅 live）：
- 缺 `agent` 或 `model`（消息级与会话级都缺）：默认 `EXPORT_REQUIRED_FIELD_MISSING` 失败；`--allow-lossy-import` 时补 `agent="unknown"`、`model={"providerID":"unknown","id":"unknown"}`，并记 `missing[]`。
- `time.created` 缺失：默认失败；`--allow-lossy-import` 时用同消息 part 的最小 `time_created`，再无则 `0`。
- `firstToken/streamed/completed` 缺失：用 `created` 填充（导入端要求四字段；这是可逆的“推断”，记 `time_inferred[]`）。
- `text` 必须同时写 `session_part` 才能在 v2 UI 显示；`opencode-json` 只承诺导入，**不承诺 UI 可见**。

**官方 import 后的补表步骤**：`opencode session import` 只写 `session_message.data.content`。恢复流程必须再执行
`agent-memory session restore --from <export> --target <db> --repair-parts`
按消息 id 把 `text|tool|reasoning` 写成 `session_part` 行（`ordinal/type/call_id/time_created/time_updated/data`），这一步之后 UI 才可见。该子命令只写 `--target` 副本/显式允许的库，校验 `session_v2` 已存在。

**raw 往返校验**：raw 档同时校验消息 `data_sha256` 与 part `data_sha256` 两类哈希；非 raw 档只比语义 JSON（剔除 `data_sha256`/`byte_exact`/`missing`/`data_sha256_actual`），旧 ref 的 `REF_STALE` 是预期。

**验收**：并发写入时导出对应单一快照；大会话导出内存有界；截断/中断产物不判完整；raw 往返两类哈希都过；官方 import + `--repair-parts` 后 UI 可见文本。

#### 0.6.5 D 之后的可执行切换门禁（冻结）

**前置**：D-1…D-5 已合入并通过 A1–A21；`CONTRACT_VERSION` 由 D 的 3 升 4 只由本计划做一次；D 的 `read.rs`/`search.rs`/`contract.rs` 在切换前冻结。

**切片与真实切换分离**：S1–S9 可以在夹具上独立验收（每个切片自带合成 SQLite 夹具），但**真实索引/查询切换**必须等 S5（契约）、S6（健康检查）、S2/S3（新投影与窄列）全部就绪，并且满足下面四态门禁。**S7 的真实回补排在 S5/S6 之后**（§6.2 已调整顺序）。

**索引状态四态**（`index-health` 与 `session export` 启动时都探测）：

| 状态 | 判据 | 允许的动作 |
|---|---|---|
| `old` | `doc_keys` 缺 `kind`/`part_ordinal`/`part_type`/`index_sha256` 任一列 | 只读旧索引；`index-health` 返回 `metadata_unavailable`（8）；不放开新查询/导出 |
| `migrated_only` | 列齐全，但 `meta.projector_version != 当前二进制` 或 `meta.kind_stats` 缺失 | 提示先跑 `index --rebuild`；导出仅 `--mode index` 且 `level=lossy` |
| `rebuild_failed` | 最近一次构建 `status != built/updated` 或 `rebuilt=true` 但 `rows=0` 或 digest 不匹配 | 不放开；保留旧索引快照 |
| `ready` | 列齐全且 `meta.projector_version == 当前` 且 `meta.kind_stats` 存在且 `index-health` 源侧核对无确认 stale | 放开新查询/导出/恢复 |

**单一写入者**：同一索引目录同一时刻只允许一个写索引的进程。`index` 在 `open_writable` 后取 `<cache>/live/<source>/index.lock` 的独占锁（进程退出释放）；发现锁被占用返回 `INDEX_WRITER_BUSY`，不并发写。切换窗口内先停定时索引，再跑升级 `index --rebuild`，最后恢复定时任务。

**projector 版本验证**：`index-health` 输出 `projector = {expected, stored, matches}`；只有 `matches=true` 才算 `ready`。`--rebuild` 成功条件包括“重建后 `stored == expected`”。

**S9 的发布范围与目标保护**（消除“只写副本 / `--allow-live` / E7”冲突）：
1. `session restore` 默认只写 `--target` 副本；`--target` 必须已存在、可写、且 `PRAGMA integrity_check` 通过。
2. **配置里的活源库及其别名永远拒写**（无论是否给 `--allow-live`）：按规范化路径、Windows FileId/卷序列、同 inode 的硬链接、同内容的符号链接判定。E7 必须覆盖“配置活库”和“它的别名”两例。
3. `--allow-live` 只对“非配置源、但看起来正在被使用”的库生效，且必须同时给 `--i-understand-live-write`；检测到活跃 `-wal` 写锁时仍拒绝。
4. S9 随 S8 同一版本发布，但 `restore` 默认关闭（必须显式 `--target` + `--from`）；发布说明写明“恢复只写副本，配置活库拒写”。

**验收**：演练 `old → migrated_only → rebuild_failed → ready` 四态，只有 `ready` 放量；`old`/`migrated_only` 下查询/导出行为符合上表；S9 对配置活库与别名都拒绝写入；锁被占用时 `index` 不并发写。


### 0.7 第四轮审计修订（2026-12-04，开工前冻结）

本轮审计（`178e7f4` vs `0ebfede`）判定 FAIL。以下 7 条为新的冻结口径，与 §0.6 冲突时以本节为准；实现与验收同步按本节执行。

#### 0.7.1 路径与文件身份（替代 §0.6.5 的“别名”表述）

导出与恢复的**所有**落盘路径都必须校验：最终 `--out`、临时文件、`.sha256` 旁文件、恢复 `--target`。校验对象是“规范化父目录 + 文件名”与已存在文件的**文件身份**：

- Windows：卷序列号 + FileId（`GetFileInformationByHandle`）；
- Unix：`dev` + `ino`。

任一落盘路径与**任何**配置源的 `source.db` 或源根目录同身份/同路径 → `TARGET_IS_CONFIGURED_SOURCE` / `EXPORT_PATH_IN_SOURCE`，在删除、创建临时文件或 rename 之前拒绝。导出临时文件必须用 `create_new` 在同目录创建；rename 前再次校验目标身份，防止校验到打开的替换窗口。恢复在打开目标前后各做一次身份校验；目标存在非空 `-wal` 或 `-shm` 时，即使未给 `--allow-live` 也视为活动库并拒绝。配置活库及其硬链接/符号链接/相对路径别名永远拒写。

#### 0.7.2 恢复的导入契约

`load_export` 在写库前必须校验：schema、`session.id`、`messages` 数组存在、`counts` 与实际集合一致、`integrity.complete=true`、`message_count`/`part_count` 与集合一致、两套滚动 SHA-256（消息/part）逐条重算相等。任一不符 → `INCOMPLETE_EXPORT`/`INVALID_EXPORT`，不得进入 `--replace`。

恢复在**同一事务内**完成写入与逐条核对（消息 id/type/data、part identity/data、raw 档从目标读回原始字节比对 SHA），核对通过才 commit；失败整事务回滚。`--repair-parts` 遇到目标缺消息、缺 part 或内容不匹配时整事务失败，不跳过、不报告 `verified:true`。`--verify` 不再决定是否核对；它只决定报告是否附带额外的读回明细。

#### 0.7.3 导出保真

- live 的每个 part 按**源行字节**计算 `data_sha256`；`data_raw` 保留原串。无 `data_raw` 时 `data_sha256` 才是重序列化字节，且 `byte_exact=false`。
- 内联与侧表按 `(ordinal, part_type)` 合并：同名身份侧表优先；内联独有的 part 必须保留；同一载体重复身份 → `DUPLICATE_PART_IDENTITY`，终止导出。
- 任一 part 被截断、缺正文、缺 `data_raw` 或载体不可投影时，`completeness.level` 不得为 `exact`，`byte_exact=false`，并列出 `truncated`/`missing`。
- `opencode-json` 的 assistant 四时间字段：`created` 缺失默认失败；`--allow-lossy-import` 时用最小 part 时间或 0。`firstToken`/`streamed`/`completed` 缺失用 `created` 填充并记 `time_inferred[]`；`agent`/`model` 缺失规则不变。

#### 0.7.4 索引导出的快照与语义

索引模式在**单一只读事务**中读取会话元数据、`doc_keys` 与 `units`，并按消息流式写出；不聚合整会话。摘要随写随算（不读回整个文件）。保留 `doc_keys.message_type` 与消息级 `text`：user/system/synthetic 写 `text`，assistant 写 `content[]`；未知类型按原值保留并在 lossy 中可恢复为 `data`。tool 两通道合并后再算 part/message 摘要。截断必须写 `truncated=true` 且正文置 null。NDJSON 消息行不带 JSON 逗号，逐行可独立解析；恢复端必须能读完整 NDJSON 流（header/footer、逐行 message），缺 footer 或摘要不符在写库前拒绝。

#### 0.7.5 投影/读回一致性

投影、读回、导出共用同一身份与角色规则：part 身份 `(session_id,message_id,ordinal,part_type)`；混合载体逐通道补缺（内联 text 优先，侧表补内联没有的 text/tool/reasoning）；重复身份先判重再读有界载荷；读回 SQL 不限定父消息必须是 assistant；sidecar 按父消息类型给 role。内联 reasoning 的非零 context 也走单段读回。缺 `seq` 视为 0；`time_created`/`time_updated` 分别探测，不能因缺一列查询另一列。

#### 0.7.6 新鲜度按通道证据

- `tool_input` 证据 = 所有可投影 tool 行；`tool_output` 证据 = `tool_part_output` 非空的行；`reasoning` 证据 = 非空 `text` 的行。空/加密 reasoning 不算源侧行。
- 源侧时钟与索引 `doc_keys.ts` 同口径：用消息/part 的 `time_created`，不用 `time_updated`。
- 逐 part 身份比较：源侧存在而索引缺失的 `(session,message,ordinal,part_type)` 计为受影响；长会话已有一条旧 unit 也不能掩盖后续缺失。
- 探测受 `probe_window_days` 与 `probe_max_ms` 约束；超时/超预算 → `unknown`，不确认，不误报。
- 文件戳变化只作整链提示（`coverage.stale_since` / `source_changed`），不再把每个 kind 标成 `confirmed=true`；kind 告警只依赖对应通道证据。`index-health` 在 projector 不匹配、`kind_stats` 缺失或重建失败时必须非 0。

#### 0.7.7 四态门禁与单一写入者

`index-health`、查询入口、`session export --mode index`、`session restore` 报告共用同一状态判定：`old` / `migrated_only` / `rebuild_failed` / `ready`。判据必须消费真实构建结果与健康证据，不能用 `rows==0 && watermark 非空` 单独推断失败；`rebuild_failed` 至少要求“源侧有可投影数据但索引零行”或投影器/契约不匹配。`index-health` 在非 `ready` 时退出 8。`old` 禁止索引导出；`migrated_only` 仅允许标 `lossy` 的索引导出并提示重建；`rebuild_failed` 禁止放量并保留旧快照。

所有写索引入口（CLI 与库函数）共用同一把进程持有的独占锁：锁文件不因时间自动删除（运行中的写者不能失去锁），进程退出由 `Drop` 释放；崩溃遗留的锁由人工确认后删除。重复写者返回 `INDEX_WRITER_BUSY`。

**窄表补充**：doc_keys.truncated 记录通道是否截断，NARROW_LAYOUT_VERSION=3（v2 文件升级时补列，默认 0）；index_state 的 old 判定包含该列。

**验收**：配置库本体、相对路径、符号链接、硬链接、活动目标均拒写；删除 `messages`/改摘要/改计数/raw 字节不符均拒绝；混合载体、同 ordinal 异类型、重复行、非规范 JSON、截断都有往返用例；索引导出在并发写入下只对应一个快照且 NDJSON 多消息可解析；真实回补按 S7/§10 执行并保存数据。


### 0.8 第二轮审计修订（2026-12-04，放量前冻结）

第二轮审计（`83b8530`，基线 `178e7f4`）仍判 FAIL，剩余 5 条放量前必修。以下为冻结口径，覆盖 §0.7 对应表述：

1. **恢复目标绑定实际打开的 SQLite 文件。** 仅校验路径/预先 `file_id` 不够。打开后必须读取 SQLite 实际使用的 main 数据库路径（`PRAGMA database_list`），对其做文件身份校验：不得等于任何配置源；必须等于打开前 guard 捕获的 `FileId`；无法取得身份则失败关闭。事务开始前再次校验。连接持有的物理文件与 guard 必须是同一个。
2. **恢复的 NULL、类型与正文校验。** `data:null` 必须恢复为 SQL NULL，不得写成字符串 `"null"`；缺失 `data` 与显式 `null` 必须区分。读回校验消息的 `type` 与 `data`、part 的 `type`/identity/正文；`part.data` 为 null 时目标也必须是 NULL；任何不一致整事务回滚。`--repair-parts` 的目标消息 `type` 与导出不一致即失败，不报告 `verified:true`。
3. **live 完整性标记。** 消息/part 的 `data` 读取失败（NULL/非 JSON/侧表 NULL）不得跳过：要么失败关闭，要么计入 `missing` 并降级；不允许仍输出 `exact`。默认无 `data_raw` 的导出 `level` 不得为 `exact`（`semantic`/`truncated`），`byte_exact=false`，并在 `missing` 列出 `part_data_raw`。
4. **索引 tool 两通道合并。** 先合并 input/output，再定最终 `truncated`、data 与 `data_sha256`；任一通道截断则最终 part `truncated=true,data:null`；都未截断则 data 为合并对象且哈希按最终对象重算。外层消息/part 滚动摘要必须覆盖最终对象。
5. **`index-health` 非 ready 出口与证据保留。** `metadata_columns` 与 `index_state` 的列集一致（含 `truncated`）；`index_state=="old"` 必须 `metadata_unavailable`/退出 8。`apply_source_stale` 只追加整链提示，不覆盖已确认的缺 part 或 `probe_budget_exceeded`。rusqlite progress 回调返回 `true` 表示**中断**，预算内必须返回 `false`，超时/超预算才返回 `true`。 已确认的源侧 missing identity 必须优先于 `min_kind_rows`/`established_days` 以及 `no_index_clock` 等时间戳缺失分支，直接 `stale` 并退出 8；索引有行但 `MAX(ts)=0` 也必须阻断。

**验收**：链接/父目录切换后目标仍拒写；截断 `data:null` 往返为 SQL NULL；角色不同的同 ID 消息被 repair 拒绝；live 无 raw/漏行不标 exact；索引 tool 双通道截断与哈希夹具；`old` 状态与文件戳变化保留已确认证据；预算内探测完整执行、超预算中断。


---

## 1. P0-1：工具与思考索引

### 1.1 目标

1. `session_part.type='tool'` 的 part 产出**两条** unit：`tool_input` 与 `tool_output`（有输出才产出后者）。
2. `session_part.type='reasoning'` 产出 `kind='reasoning'` 的 unit。
3. 内联 `session_message.data.content[]` 里的 `tool` / `reasoning` 也走同一套投影，补上 2026-10-08…11-23 的内联窗口。
4. `system` / `synthetic` 消息的顶层 `text` 保留，但 `role` 如实标成 `system` / `synthetic`，不再冒充 `assistant`。
5. 每个 unit 携带 `message_seq`、`part_ordinal`、`part_type`、`call_id`、`tool_name`、`agent`、`model`，足以支撑 §4 的索引态导出。
6. 除新增的 tool input 字符上限外，不改变既有 `text` / `tool_input` / `tool_output` 单元的文本投影，避免无谓的 hit 漂移；上限只影响超过 20k 字符的极少数 tool input。

### 1.2 读取面：sidecar 不再只认 text

**现状**：`sqlite_v2_parts.rs` 的 `TextPart` 同时承担“行定位”和“必须是 text”的双重职责，`value()` 还二次过滤 `type == "text"`。

**改法（设计）**：

- 把行读取与内容分类拆开：
  - `PartRow { ordinal: i64, part_type: String, call_id: Option<String>, time_created: i64, time_updated: i64, bytes: Vec<u8>, value: Value }`；
  - `visit_message` 的 SQL 改为 `type IN ('text','tool','reasoning')`，`ORDER BY ordinal`；是否投影由分类器决定，**不在这里预先筛掉 tool/reasoning**。
  - `load_part` **保留** `p.type` 条件：按 `part_type`（新 ref）或 `pointer` 反推（旧 ref）得到期望 type，再以 `(message_id, session_id, ordinal, type)` 定位；不再固定 `p.type='text'`，但绝不能只按 `(message_id, ordinal)` 任取一行。保留 `m.id / m.session_id` 关联；父消息类型允许 `assistant`（sidecar 的 part 只挂 assistant；若未来出现 system part，读回按分类器处理，不在这里拒绝）。
- `visit_message` 的调用点有四处、跨两个 `opencode.rs`：`port/sqlite_v2.rs`（读回/上下文）、`fulltext/build.rs`（索引投影）、`recall/recent.rs`（最近一轮）、`src/providers/opencode.rs`（消息投影，**不是** `src/recall/providers/opencode.rs`；后者只有 legacy 扫描的 `classify_part`）。前两处用多类型版本；后两处用 **text-only** 版本（或显式策略参数），避免 tool/reasoning 进入 recent/legacy 的正文，也避免 legacy 每条 assistant 都多打一次 sidecar 查询却没有投影收益。
- `available()` 目前只校验 5 列。新增可选列探测：`call_id`、`time_created`、`time_updated`。缺 `call_id` 时从 `data.id` / `data.callID` 解析；缺时间列时回退父消息的 `time_created`。**不能**因为可选列缺失把整个 sidecar 判为不可用。

### 1.3 映射表（unit 的唯一投影规则）

记号：`M` = `session_message` 行；`P` = `session_part` 行；`C[i]` = 内联 `data.content[i]`；`seq` = `M.seq`（缺列时 0）；`ord` = `P.ordinal` 或内联数组下标；消息级 `text` 的 `ord=0`。

| 源位置 | part_type | units.kind | units.role | 索引通道 | pointer | locator 关键字段 | 指纹 |
|---|---|---|---|---|---|---|---|
| `M.type='user'`，`M.data.text` | `message_text` | `text` | `user` | `text` | `/text` | `v2(session, message, "/text")` | `row_sha256=sha256(M.data)`；`range_*` 取 text |
| `M.type='assistant'`，`C[i].type='text'` | `text` | `text` | `assistant` | `text` | `/content/{i}` | `v2(...)` | `row_sha256=sha256(M.data)` |
| `M.type='assistant'`，`C[i].type='tool'` | `tool` | `tool_input` | `assistant` | `tool_input` | `/content/{i}` | `v2(...)` + `call_id` | 同上；`range_*` 取**整块 tool 投影** |
| 同上，且有可投影输出 | `tool` | `tool_output` | `tool` | `tool_output` | `/content/{i}` | 同上 | 同上 |
| `M.type='assistant'`，`C[i].type='reasoning'` | `reasoning` | `reasoning` | `assistant` | `text` | `/content/{i}` | `v2(...)` | 同上 |
| `P.type='text'` | `text` | `text` | `assistant` | `text` | `/text` | `v2_part(..., part_type=text)` | `row_sha256=sha256(P.data)` |
| `P.type='tool'` | `tool` | `tool_input` | `assistant` | `tool_input` | `/state/input` | `v2_part(..., part_type=tool)` + `call_id` | 同上；`range_*` 取整块 tool 投影 |
| 同上，且有可投影输出 | `tool` | `tool_output` | `tool` | `tool_output` | `/state/output` | 同上 | 同上 |
| `P.type='reasoning'` | `reasoning` | `reasoning` | `assistant` | `text` | `/reasoning` | `v2_part(..., part_type=reasoning)` | 同上 |
| `M.type='system'`，`M.data.text` | `message_text` | `text` | `system` | `text` | `/text` | `v2(...)` | `row_sha256=sha256(M.data)` |
| `M.type='synthetic'`，`M.data.text` | `message_text` | `text` | `synthetic` | `text` | `/text` | `v2(...)` | 同上 |
| 其它 `M.type`（`idle` / `model-switched` / …）且无文本 | — | 不产出 | — | — | — | — | — |

补充规则：

- **tool/reasoning 只对 assistant 消息投影**：`user` 消息的 `content[]` 只取 `type='text'`；即使出现 tool/reasoning 块也不索引（避免把用户附件/引用误标成 assistant 工具）。`system`/`synthetic` 只取顶层 `text`。
- **role 由消息类型决定，不由“是否 assistant”决定**：`user`→`user`，`assistant`→`assistant`，`system`→`system`，`synthetic`→`synthetic`；未知但有文本的消息类型统一 `system`，`part_type='message_text'`，原始 `message_type` 存入 `doc_keys.message_type` 以便导出还原。
- **tool 的输入与输出是两条独立 unit**：输入投影为 `"{name}\n{compact_json(input)}"`，输出投影为 `tool_part_output(state)`。输出损坏（不是字符串、不是 `{type:"text"}` 数组）不再让输入一起消失：输入照常入索引，输出缺省并计入 `index.opencode_tool_output_unresolved`。
- **reasoning 为空但带加密载荷**（`native.reasoningEncryptedContent`）时**不产出 unit**；part 行仍在源库，导出（活库模式）原样带走。不要用密文占位生成 unit。
- **`system` / `synthetic` 的顶层 `text` 是消息级文本，不是 part**：`part_type='message_text'`、`ord=0`；导出时写回消息的 `text` 字段，而不是塞进 `content[]`。
- **去重**：同一 `(message_id, ordinal, part_type, channel)` 只允许一条 unit（§0.6.1）。若某条消息既有内联 `content` 又有 sidecar part：text 通道以**内联**为准，sidecar 只补内联没有的 `tool`/`reasoning`；不要两条都写，也不要让 sidecar text 覆盖内联 text。
- **`is_fallback` 不要全局改语义**：读回/recent 的 `parts_for_session`（`sqlite_v2.rs:144-163`）依赖“assistant 且内联为空才走 sidecar”；若把它改成“所有 assistant 都走 sidecar”，sidecar 没有行时 `continue` 会跳过内联内容，旧消息直接读空。做法是：
  - 读回/recent 保持 `is_fallback` 现有谓词；
  - 索引投影器保持**内联 text 优先**（现有 `inline_content_takes_precedence_over_side_table_text` 回归不能被破坏）：先按现有规则投影内联 `content[]`；sidecar 可用时，内联为空则投影 sidecar 的全部 part，内联非空则**只补 sidecar 的 `tool`/`reasoning`**，并按 `(ordinal, part_type, channel)` 跳过内联已产出的通道。这样既保留 text 优先级，又补上内联 text + sidecar tool 的混合形态。
- **读取顺序**：先按内联规则产出 text/tool/reasoning unit；sidecar 只补“内联没有的通道”。不要“先投影内联、再追加 sidecar”后不做键去重，否则同一 part 会生成两份；也不要把 sidecar 的 text 覆盖到内联 text 上。

### 1.4 locator / pointer / 指纹字段

- **locator**：sidecar unit 用 `Locator::v2_part(session, message, part_id=ordinal, part_type, pointer)`；内联 unit 用 `Locator::v2(session, message, pointer)`。
  - `part_id` 仍是 `ordinal.to_string()`（源 schema 的 part 身份是 `(ordinal, type)`，见下）；新增可选 `part_type` 字段（`serde(skip_serializing_if = Option::is_none)`），新 sidecar ref 一律写 `text` / `reasoning` / `tool`。
  - `pointer`：text 用 `/text`；reasoning 用 `/reasoning`；tool input 用 `/state/input`；tool output 用 `/state/output`。
  - **旧 ref 兼容**：旧 sidecar text ref 没有 `part_type`，读回按 `pointer` 反推（`/text`→text、`/reasoning`→reasoning、`/state/*`→tool）；两者都没有时，live schema 的 `(message_id, ordinal)` 唯一，按 ordinal 取；测试 schema 的 `(message_id, ordinal, type)` 不唯一，此时必须拒绝而不是任取一行（`REF_LOCATOR_MISSING`），避免 `row_sha256` 随命中行漂移。
  - `call_id` 不放进 `Locator`（避免改变既有 tool ref 的坐标与 `hit_id`）；放进窄表 `doc_keys.call_id`（见 §1.6）。
  - `same_coordinates` 比较时**忽略 `part_type`**（坐标仍由 `part_id` + `pointer` 决定），否则旧 ref（无 `part_type`）与重建后的 unit（有 `part_type`）在上下文窗口里对不上。
- **指纹**：
  - `row_sha256`：sidecar = `sha256(P.data)`；内联 = `sha256(M.data)`。读回时 sidecar ref 走严格行校验（`read.rs:1068-1074` 的 `strict_row` 分支），行被改写/截断即 `REF_STALE`。
  - `range_len` / `range_lines` / `range_sha256`：取**整块可投影内容**（tool 的 name+input，输出可投影时再加 output；reasoning 的 text；text 的 text），不是截断后的索引体。这样 tool input 与 tool output 两条 unit 共享同一组 range，读回任一通道都能重算整块投影并通过范围校验；输出损坏时“整块”就是 name+input，input ref 仍可读。
  - `truncated`：索引体被截断时为 true；`range_*` 仍是整块。沿用现有 tool_output 的语义。
- **上限**（新增，防止单条 23 MB 的 tool state 把索引撑爆）：
  - `tool_input` 索引体上限 20,000 字符；
  - `tool_output` 保持 20,000 字符（`TOOL_OUTPUT_MAX_CHARS`）；
  - `reasoning` 索引体上限 20,000 字符；
  - 截断按字符边界，不切 UTF-8；`truncated=true`；`range_*` 仍按完整投影计算。
  - 上限只影响检索体，不影响导出：导出读源库原始 part。

### 1.5 投影器改造点（设计）

| 位置 | 改动 |
|---|---|
| `recall/refs.rs:46-164` | `Locator` 增加可选 `part_type`；`v2_part`/`v2_part_at` 写入；`is_empty`/构造点同步；旧 ref 无该字段仍反序列化 |
| `port/project.rs:10-18` | `PartOutcome` 增加 `Thinking { projection: String }`；`projection()` / `is_legal_empty()` 覆盖它 |
| `port/project.rs:56-101` | `classify_part` 识别 `type == "reasoning"`：有非空 `text` → `Thinking`；空 → `Thinking { projection: "" }`（合法空），读回按空投影拒绝但可导出 |
| `port/project.rs:135-163` | `project_tool` 拆成“输入投影”和“输出投影”两个函数；输出损坏**不再**返回 `Unresolved`，而是返回 name+input 的 `Text`，由投影器单独决定输出 unit 是否产出（否则 input ref 会因输出坏掉而读不回） |
| `recall/read.rs:1075-1095` | 读回 `match classify_part` 增加 `Thinking` 分支：按文本投影处理，空投影 `REF_OUT_OF_RANGE` |
| `recall/read.rs:3205-3400` | **请求解析层**：`parse_ref`/`parse_locator` 的 SQLITE_V2 闭集键表加 `part_type`；`part_id` 存在时不再强制 `pointer=="/text"`，允许 `/reasoning`、`/state/input`、`/state/output`；`parse_content_pointer` 对 sidecar ref 不再要求解析 content 下标；`Locator::v2_part` 重建时保留 `part_type`/`pointer`。不改这里，新 ref 会在 `load_part` 之前被 `INVALID_REQUEST` 拒掉 |
| `recall/providers/opencode.rs:232-250` | legacy 扫描读取器的 `match classify_part` 处理 `Thinking`：**默认跳过**（legacy 不支持 `kinds` 过滤，混入 reasoning 会改变扫描结果）；只保证不编译失败，不把思考塞进 assistant 正文 |
| `src/providers/opencode.rs:479,526-541` | **另一个文件**（不是 `src/recall/providers/opencode.rs`）：`visit_message` 的第五个调用点，内联 parts 先入、sidecar 后追加；改用 **text-only** 读取器（或策略参数），保持“内联先/sidecar 后”的顺序与去重；legacy 搜索的额外 sidecar 查询计入成本预算。`TextPart → PartRow` 会打破这里的 `part.value()` 与 `PartLocator::Sqlite{base:""}`，必须同步 |
| `recall/fulltext/fallback.rs:2310-2335` | archive fallback 的 part 分类同样处理 `Thinking`；索引态证据不因新增变体丢行 |
| `fulltext/build.rs:2201-2263` | `opencode_units`：message_type→role 映射；内联 `content[]` 按 §1.3 逐项投影；不再只产出 text |
| `fulltext/build.rs:2267-2292` | `opencode_part_unit` 返回 `Vec<Unit>`（0/1/2 条），并接收父消息的 `message_type`/`seq`/`agent`/`model`（用于 `doc_keys` 元数据）；不再 `.next()` 只取第一条 |
| `fulltext/build.rs:2304-2408` | `opencode_block_units` 增加 `Thinking` 分支；tool 的 input/output 各自独立产出；加入上限与 `truncated` |
| `fulltext/build.rs:1829-2029,2143-2190` | 消息读取 `SELECT` 增加 `seq`（缺列时 0）；`OpencodeRow` 携带 `message_seq`，供 sidecar/inline unit 写入 `doc_keys` |
| `fulltext/build.rs:934-1004` | `project_opencode_buffer` 展开 `Vec<Unit>`；内联 text 优先；sidecar 在内联为空时补全部 part、内联非空时只补 tool/reasoning；按 (ordinal, part_type, channel) 去重 |
| `fulltext/build.rs:756-758` | `is_conversation_unit` 保持“text + user/assistant”；`reasoning` / `system` / `synthetic` / tool 不进向量 |
| `recall/recent.rs:1088-1148` | 先保持 text-only：`opencode_part_unit` 改为接收“只要 text”的策略参数，recent 不把 tool/reasoning 混进“最近一轮”正文 |

### 1.6 schema：ordinal 与类型放在哪里

#### 1.6.1 为什么不改 `units`（FTS5）表

`units` 是 FTS5 虚表（`fulltext/mod.rs:640-662`），**SQLite 不支持 `ALTER TABLE ... ADD COLUMN`**。要给它加列只能建新表、复制、删旧表、改名，等于一次全量重写 4.2 GiB 索引，且会让所有 provider 一起重建。ordinal/type 是**定位与导出元数据**，不是全文检索列；把它们放进窄表更便宜，也不改变 `MATCH` 语义。

**结论**：`units` 的列集**保持不变**；新增的 `kind='reasoning'` 复用现有 `kind` 列，新增的 `role='system'/'synthetic'` 复用现有 `role` 列，`ordinal` 由 `locator.part_id` + `locator.part_type`（或 `pointer`）表达。

#### 1.6.2 `doc_keys` 增加窄列（提案）

`doc_keys` 是普通表（`fulltext/mod.rs:602-613`），`ALTER TABLE ADD COLUMN` 成本与表大小线性、可放在事务里一次完成。新增：

```sql
kind          TEXT    NOT NULL DEFAULT ''   -- 与 units.kind 同步，供按 kind 统计
message_type  TEXT    NOT NULL DEFAULT ''   -- user / assistant / system / synthetic / ...
part_type     TEXT    NOT NULL DEFAULT ''   -- text / tool / reasoning / message_text
part_ordinal  INTEGER NOT NULL DEFAULT -1   -- part 在消息内的序号；消息级文本为 0
message_seq   INTEGER NOT NULL DEFAULT 0    -- session_message.seq；缺列时为 0
agent         TEXT    NOT NULL DEFAULT ''   -- 消息级 agent（assistant）
model         TEXT    NOT NULL DEFAULT ''   -- 消息级 model（provider/id）
tool_name     TEXT    NOT NULL DEFAULT ''   -- tool 名；非 tool 为空
call_id       TEXT    NOT NULL DEFAULT ''   -- tool 调用 id；非 tool 为空
index_sha256  TEXT    NOT NULL DEFAULT ''   -- 实际入索引的通道正文 sha256；截断也会变
```

新增索引：

```sql
CREATE INDEX IF NOT EXISTS doc_keys_kind_ts      ON doc_keys(kind, ts);
CREATE INDEX IF NOT EXISTS doc_keys_session_kind ON doc_keys(session_id, kind);
CREATE INDEX IF NOT EXISTS doc_keys_export       ON doc_keys(session_id, message_seq, part_ordinal);
```

**`Unit` 结构**：增加 `message_type: String`、`part_type: &'static str`、`part_ordinal: i64`、`message_seq: i64`、`agent: Option<String>`、`model: Option<String>`、`tool_name: Option<String>`、`call_id: Option<String>`。非 OpenCode provider 的构造点填默认值（`""` / `0` / `None`）；`doc_digest` **不包含**这些字段，避免只改元数据就重写全部行。`Writer::insert` 把它们写入 `doc_keys`。注意：`doc_digest` 相同则 `Writer::insert` 跳过，元数据列只在“首次插入/重建”时写；旧行的 `kind`/`part_ordinal` 由迁移回填，其余列保持默认，直到该源重建（§1.6.4）。

**排序键与唯一键**：`(message_seq, part_ordinal, part_type)` 是恢复/导出的主序，part 身份是 `(session_id, message_id, part_ordinal, part_type)`（§0.6.1）；同一 ordinal 的 tool input/output 用 `kind` 固定次序（`tool_input` 在前，`tool_output` 在后）打破平局；测试夹具允许 text 与 reasoning 共享 ordinal，因此 `part_ordinal` **不能单独作为唯一键**，必须带 `part_type`。消息级文本 `part_ordinal=0`，与 assistant 的第一个 part 可能同为 0，但消息类型不同，导出按消息分组，不跨消息排序。

**为什么不是新表**：`Writer::insert` 已经是“一条 unit 两条 insert”（`units` + `doc_keys`）；再加一张 `unit_meta` 会变成三条，且导出要三表 join。把元数据挂在 `doc_keys` 上只增加一次行宽，写放大最小。若未来列继续膨胀，再拆表。

**为什么 `kind` 要重复**：`doc_keys` 目前没有 `kind`，而按 kind 的 `MAX(ts)` 若直接扫 `units`，在 4.2 GiB 的 FTS5 表上是一次全表读（`fulltext/mod.rs:691-703` 已经为 `ts`/`title` 做过同样的窄表理由）。`doc_keys(kind, ts)` 让统计变成覆盖索引上的 4 次范围扫描。

#### 1.6.3 迁移方式

1. `NARROW_LAYOUT_VERSION` 从 `1` 升到 `2`；`migrate_narrow_columns` 在**同一事务**里：
   - `ALTER TABLE doc_keys ADD COLUMN ...`（逐列判断，已存在则跳过）；
   - 一次性回填：
     - `kind`：从 `doc_key` 的最后一个 `\x1f` 段解析（`doc_key = source_id \x1f rel_path \x1f locator \x1f kind`，见 `fulltext/mod.rs:357-365`），**不读 `units`**；
     - `part_ordinal`：从 `locator` JSON 的 `part_id` 解析；没有 `part_id` 时从 `pointer` 的 `/content/{n}` 解析；消息级 `/text` 记 0；
     - `part_type`：旧行按 `kind` 反推（`text`→`text`、`tool_input`/`tool_output`→`tool`、`reasoning`→`reasoning`，其余空）；不读 `units`；
     - `index_sha256`：旧行留 `''`（由下一次该源重建/重投影写入，不拿 `units.text` 反算）；
     - `message_type` / `message_seq` / `agent` / `model` / `tool_name` / `call_id`：旧行无来源，保留默认值；由下一次该源的投影写入。
   - 写入 `PRAGMA user_version = 2`；崩溃则整体回滚，下次重新迁移，不会留下半填状态。
2. 回填在 Rust 里逐行处理 `SELECT rowid, doc_key, locator FROM doc_keys`，批量 `UPDATE`；302k 行窄表，预计秒级。**禁止**在回填里 `SELECT ... FROM units`，否则会把一次迁移变成 FTS 全表读。
3. `repair_narrow_columns` 的指纹逻辑保持不变；新增列的默认值不参与指纹，避免旧写入者触发误修。

#### 1.6.4 版本与旧库重建策略

| 版本 | 处理 |
|---|---|
| `INDEX_SCHEMA_VERSION` | **保持 3**。`units` 形状未变，不需要全源重建 |
| `OPENCODE_PROJECTOR_VERSION` | `projector-3-opencode-session-part` → **`projector-4-opencode-parts`**。`rebuild_reason` 命中 `projector_version_changed`，opencode 自动全量重建；其它源不受影响 |
| `NARROW_LAYOUT_VERSION` | `1` → `2`；只影响窄表列（含 `kind`/`part_ordinal`/`part_type`/`index_sha256`），不触发全源重建 |
| `CONTRACT_VERSION` | D 落地后为 3；本计划因新增 kind/role/warning 升 **4** |

窄表列的布局由 `NARROW_LAYOUT_VERSION` 管，不占用 `INDEX_SCHEMA_VERSION`：`schema_version` 的语义是 `units` 的 FTS5 形状，改它会让所有 provider 一起全量重建；本次 `units` 不变，只有 opencode 的投影规则变。

**旧库（当前 302k 行）**：

- **查询侧只读打开不会迁移**：`create_schema` / `migrate_narrow_columns` 只在可写索引回合（`open_writable`）里跑；升级二进制后、第一次 `index` 之前，`doc_keys` 仍没有 `kind`/`part_ordinal`/`message_seq` 等新列。
- 因此升级后**必须先跑一次 `index`**（至少 `--source opencode`）完成窄表迁移；在此之前：
  - `coverage.kinds` 从 `meta.kind_stats` 读不到 → `unknown`，不告警；
  - `index-health` 与 `session export --mode index` 必须先用 `pragma_table_info('doc_keys')` 探测列：缺列时返回 `status="metadata_unavailable"`（`index-health` 退出 8，提示先跑 `index`），**不得**直接执行依赖新列的 SQL 而报 `no such column`；
  - 如要“只读降级”出报告，只能在 Rust 里按 `doc_key` 末段解析 `kind`、按 `locator` 解析 `part_ordinal`，其余标 `missing`；这属于诊断输出，不作为导出契约。
- 迁移完成后，`projector_version` 不匹配 → 下一次 `index` 对 opencode 做全量重建；重建完成后所有新列才完整。
- 在重建完成前，索引态导出对旧行只能给出 `part_ordinal`（可从 locator 恢复）与 `kind`，`message_seq`/`agent`/`model`/`call_id` 为空；导出必须把这些标成 `missing`（§4.4），不能猜。

**新库被旧二进制读**：

- 额外列被忽略；`kind='reasoning'` 在旧 `Row::unit_text` 里落到 `_ => &self.text`，不会崩，但默认搜索会把它当 text 返回（行为差异）；
- 旧二进制看到 `projector_version` 不匹配会按旧规则重建，**工具/思考覆盖会退回**。因此降级等价于“重建回旧行为 + 再升级再重建”，必须在回滚预案里写明（§7.2）。

### 1.7 sidecar 的增量水位（否则修好了也要等 48 轮）

**问题**：现有增量依赖 `session_message` 的 `MAX(rowid)` 尾部（`build.rs:1380-1398`）。一条旧消息后来新增 `session_part` 行时，`session_message` 的 rowid 不变，尾部看不到；只能等滚动切片轮到它，而切片是 `ceil(sessions/48)`，本机 3,318 会话约 70/轮，最坏 48 轮。文本现在能更新，是因为大多数新 part 属于新消息（尾部先读到），但这不是保证。

**设计**：

- `SqliteWatermark` 增加 `#[serde(default)] part_max_rowid: Option<i64>` 与 `#[serde(default)] part_max_updated: i64`（`fulltext/mod.rs:1639-1686`）。旧水位缺这两个字段 → `None` / `0`，走一次“部件升级轮”。
- 每轮在 `session_part` 可用时：
  1. `SELECT COALESCE(MAX(rowid), 0) FROM session_part`（O(log n) 的 rowid 尾部）；
  2. `SELECT DISTINCT session_id FROM session_part WHERE rowid > ?1`（rowid 范围扫，行数很小）；
  3. **原地更新**：`SELECT COALESCE(MAX(time_updated), 0) FROM session_part` 与 `SELECT DISTINCT session_id FROM session_part WHERE time_updated > ?2`（只扫 `time_updated` 列；本机 16.9k 行、预计 <10 ms）。rowid 不变但 `time_updated` 前进的行（流式 text/reasoning、tool state 更新）靠这一路发现；没有 `time_updated` 列的旧 schema 只做 rowid 路。
  4. 对 (2)∪(3) 的会话调用 `reproject_opencode_session`（与滚动切片同一投影器），计数 `index.opencode_part_tail_rows` / `_sessions` / `_updated_rows`；
  5. 写入新的 `part_max_rowid` 与 `part_max_updated`。
- 若 `time_updated` 前进但 `rowid` 未变，仍然重投影整个会话；这是正确的，因为一行 part 更新可能改变整条消息的投影（例如 tool 输出从 running 变 completed）。
- 残留：若写入者用**回退的** `time_updated`（乱序）更新旧 part，水位会漏掉；滚动切片仍是最终兜底。这个上限写进 §2.5/§7.1，不宣称“零延迟”。
- `session_part` 超过约 1,000,000 行时，`time_updated` 无索引的全列扫描成本上升；退化为“rowid 尾 + 滚动切片”，在 `index-health` 披露 `part_watermark_updated="degraded"`，不静默改变新鲜度承诺。
- `MAX(rowid)` 小于记录值（VACUUM 重排 / 库被替换）→ 与消息尾同样的 `rowid_regression` 处理：置空 `part_max_rowid`，本轮全量重建或下一轮保守重投影。
- 若 `session_part` 是 `WITHOUT ROWID` 或 `SELECT MAX(rowid)` 失败（未来 schema 变体），**不要**把整个源判坏：记 `index.opencode_part_watermark_unsupported=1`，退回滚动切片，并在 `index-health` 里披露“部件尾不可用”。
- 顺序：先消息尾、再部件尾、再滚动切片；部件尾命中的会话从切片里跳过（同一轮不重复读）。
- 成本：新增一次 `MAX(rowid)` + 一次小范围 `SELECT DISTINCT` + 一次 `MAX(time_updated)`/范围扫，对本机 16.9k part 行是毫秒级；不扫描 `data`。这些查询只在**非 `unchanged`** 轮执行：源 stamp 未变时走快速路径，不碰 `session_part`。

### 1.8 读回、recent 与上下文语义

- **`memory_read`**：
  - tool ref：`load_part` 返回整块 part；`classify_part` 得到 `Text { is_tool: true }` 的整块投影；范围校验用整块 `range_*`；返回内容包含 name + input + output。与索引体可能不同（索引体截断），这是既有 tool_output 的语义。
  - reasoning ref：`classify_part` 返回 `Thinking`；读回把它当文本投影；空投影返回 `REF_OUT_OF_RANGE`（与空 text 一致）。
  - 严格行校验：`part_id` 存在时 `row_sha256` 必须匹配；不匹配 `REF_STALE`，不降级为警告。
- **上下文窗口**：`parts_for_session`（`sqlite_v2.rs:113-213`）**保持 text-only**，tool/reasoning 不进入“前后文”列表。因为 sidecar 读取面会返回多类型，`read.rs:1134-1141` 的 eligible 过滤必须显式只收 `Text { is_tool: false }` 且忽略 `Thinking`；否则 tool 输出会被算进上下文、体积暴涨。对 tool/reasoning ref 且 `context > 0` 的请求：
  - 不返回 `REF_LOCATOR_MISSING`（那会让恢复流程无法读单条）；
  - 改为只返回该 part 的单段，并在读回 `detail` 标 `context_scope:"part_only"`；
  - 这是新增的读回 detail 子键，随 `CONTRACT_VERSION=4` 一起锁。
- **`memory_recent`**：保持 text-only。recent 的“一轮”仍是 assistant 的文本投影；tool/reasoning 不进入 recent 正文，避免响应体积与语义突变。注意 `recent.rs:1045-1064` 目前把非 text unit 映射成 `ROLE_TOOL` 并可能纳入；投影器扩展后必须在 recent 的循环里显式 `if unit.kind != UNIT_KIND_TEXT { continue; }`（或传 text-only 策略），否则 reasoning 会以 tool 身份混进 recent。recent 的 sidecar 路径只改“读取面接受多类型”，但投影策略仍是 text。
- **`search` 结果**：`Row::unit_text` 对 `reasoning` 走 `_ => text`，无需改；`Row::locator_for` 对 sidecar tool 解析存储的 locator JSON 即可，pointer 不参与定位。

### 1.9 搜索契约的增量

| 项 | 现状 | 本计划 |
|---|---|---|
| `ALL_UNIT_KINDS` | `text`, `tool_input`, `tool_output` | 增加 `reasoning`（4 项） |
| `ALL_ROLES` | `user`, `assistant`, `tool`, `doc` | 增加 `system`, `synthetic`（6 项） |
| `memory_search.kinds` 枚举 | `text|tool_input|tool_output` | 增加 `reasoning` |
| `memory_search.roles` 枚举 | 同上 | 增加 `system|synthetic` |
| **默认 kinds** | 不过滤 | **默认排除 `reasoning`**：未显式传 `kinds` 时，SQL 追加 `kind <> 'reasoning'`；显式 `kinds:["reasoning"]` 才返回 |
| 默认 roles | 不过滤 | 不变；`system`/`synthetic` 仍会出现，只是 role 如实 |
| legacy 扫描 / hybrid 词法分支 | 无 kinds 过滤（legacy） | **通道无关地丢弃 `kind=reasoning`**：legacy 扫描跳过 `Thinking`，hybrid 词法分支同样默认排除；只有 exact 且显式 `kinds:["reasoning"]` 才返回。这样 `mode:auto` 在索引 Stale、降级 legacy 的窗口内也不会突然暴露 reasoning |
| 向量分支 | text + user/assistant | 不变；但 `system`/`synthetic` 改为非 user/assistant 后会**退出**向量（此前被当 assistant 嵌入），语义搜索少这些行，这是有意修正 |
| `detail.exact` / `detail.hybrid` | 现有子键 | 增加 `reasoning_excluded: true`（仅在默认排除时出现） |

理由：思考块体量大（175.9 MB）、含内部推理，默认混进检索会改变现有结果集与信噪比；但恢复/审计需要能显式取到。

### 1.10 P0-1 验收用例

| ID | 场景 | 断言 |
|---|---|---|
| C1 | sidecar `tool` part 有 input+output | 产出 2 条 unit；`kind` 分别为 `tool_input`/`tool_output`；`role` 为 assistant/tool；`part_type='tool'`；`part_ordinal=ordinal`；`message_seq` 正确；两条 `row_sha256` 都等于 `sha256(P.data)` |
| C2 | sidecar `tool` 的 output 是损坏类型 | 仍产出 `tool_input`；不产出 `tool_output`；计数 `tool_output_unresolved=1`；读回 input ref 成功 |
| C3 | sidecar `reasoning` 有 text | 产出 1 条 `kind='reasoning'`、`role='assistant'`、`part_type='reasoning'`；总 unit 数比旧规则 +1；默认搜索不返回 `hiddenneedle`；`kinds:["reasoning"]` 返回 |
| C4 | sidecar `reasoning` 只有加密载荷 | 不产出 unit；不报错；导出（活库）仍能带走该 part |
| C5 | 内联 `content` 的 tool/reasoning（切换前数据） | 与 sidecar 同规则产出；既有 97k tool 消息的文本投影不变（抽样比对） |
| C6 | `system` / `synthetic` 顶层 text | `role` 分别为 system/synthetic；`part_type='message_text'`；`part_ordinal=0`；`roles` 过滤可命中 |
| C7 | 一条消息同时有内联 text 与 sidecar tool/reasoning | text 以**内联**为准；tool/reasoning 从 sidecar 补；同 `(message_id, ordinal, channel)` 只有一条 unit；不重复 |
| C8 | `memory_read` tool ref | 返回 name+input+output；改写 `P.data` → `REF_STALE`；删除 part → `REF_LOCATOR_MISSING` |
| C8b | 同一消息的 text 与 reasoning 共享 ordinal（测试夹具 PK 含 type） | `locator.part_type` 明确；两条 ref 各自读回正确行；无 `part_type` 且 pointer 不明 → 拒绝，不任取。注：API 层的 `pointer` 是必填字符串，“pointer 不明”只能用直接构造 `Locator` 的单测覆盖，不能走 `parse_ref` |
| C9 | `memory_read` reasoning ref | 返回 text；空 text → `REF_OUT_OF_RANGE`；加密载荷 → 不产出 ref（索引里没有） |
| C10 | tool/reasoning ref + `context>0` | 返回单段 + `detail.context_scope="part_only"`；不报 `REF_LOCATOR_MISSING` |
| C11 | 旧消息后来追加 sidecar part | 下一轮（部件尾）索引可见；不需等 48 轮；`part_max_rowid` 前进 |
| C11b | 已有 part 原地更新（`time_updated` 前进、rowid 不变） | 下一轮（部件更新时间路）重投影该会话；索引体更新；`part_max_updated` 前进 |
| C12 | 契约 | `ALL_UNIT_KINDS`/`ALL_ROLES`/MCP 枚举/`SEARCH_WARNING_CODES` 同步；`CONTRACT_VERSION=4`；关闭集测试更新 |

---

## 2. P0-2：新鲜度自检

### 2.1 指标与阈值

**本节以 §0.6.3 为准**：`kind_lag` 只产生提示（`lag_only`），确认漏索引必须由源侧核对给出 `confirmed=true`。以下阈值描述的是 `lag_only` 的触发条件；`WARN_INDEX_KIND_STALE` 与 `stale_kinds` 只在 `confirmed=true` 时出现。

**指标**：对每个 `kind`，取 `rows` 与 `newest_ts`；以所有 kind 的 `newest_ts` 最大值作为 `index_newest`（**索引自己在动**的最新证据，不是源证据），计算 `kind_lag = index_newest - newest_kind`。另外取既有 `coverage.stale_since` 的源侧证据（`opencode_source_changed_at` 的 `db_stamp`/`wal_stamp`，`coverage.rs:125-142`）作为 `source_stale_since`：它回答“源文件已经变了、索引还没跟上”。

**两层判定**：

1. **源是否落后**：`source_stale_since = Some(t)` 时，无论 kind 之间是否齐平，都必须报 `stale`（`reason="source_changed"`），不能因为“所有 kind 一起冻结”而判 `current`。
2. **通道之间是否偏科**：只有 `source_stale_since = None` 时才比较 `kind_lag`；否则 `kind_lag` 只作辅助信息。

一个 kind 被标 `stale`（`reason="kind_lag"`）当且仅当：

1. `freshness.enabled = true`（默认 true）；
2. `rows >= freshness.min_kind_rows`（默认 50）；
3. 该 kind 在最近 14 天内至少 `freshness.established_days` 天有写入（默认 3 天）——避免把“偶尔用一次”的 kind 误报；
4. `source_stale_since = None`（源侧没有“已变但索引未跟上”的证据）；
5. `index_newest` 距当前不超过 `freshness.activity_window_seconds`（默认 7 天）——索引整体不活跃时不按偏科告警；
6. `kind_lag > freshness.kind_lag_seconds`（默认 **259,200 秒 = 72 小时**）——满足时只置 `lag_only=true`，不是 `stale`；`stale` 需要 §0.6.3 的源侧确认。

不满足前置条件时按原因标 `unestablished` / `inactive` / `disabled` / `unknown`，都不告警。**`inactive` 只在 `source_stale_since = None` 时允许**：如果源已经变了而索引没动，必须报 `stale`（`reason="source_changed"`），不能把“坏了”读成“源不活跃”。`disabled` 只用于配置显式关闭的 kind（如 `index_reasoning=false` 时的 `reasoning`）。

阈值取值理由：事故的空白是 8 天，72 小时足以在第二天就暴露；24 小时会在“周末只用聊天、不跑工具”时误报，故默认 72 小时并允许配置到 6 小时…30 天。`established_days` 是防误报的关键：只有“平时每天都在写”的 kind 才要求它持续写。

**配置形态**（`recall.json`，新增 `freshness` 顶层对象；缺省全部默认，不写也能工作）：

```json
"freshness": {
  "enabled": true,
  "kind_lag_seconds": 259200,
  "min_kind_rows": 50,
  "established_days": 3,
  "activity_window_seconds": 604800
}
```

### 2.2 查询与成本

**构建时算 kind 统计，查询时合成源侧状态**：

- `IndexMeta` 增加 `kind_stats: BTreeMap<String, KindStat>`，序列化到 `meta` 的 `kind_stats` 键（与 `rows`、`newest_unit_ts` 同一处写入）。
- `KindStat`：

```rust
struct KindStat {
    rows: u64,
    newest_ts: i64,
    lag_seconds: i64,
    state: String,              // current | stale | unestablished | inactive | disabled | unknown
    reason: String,             // kind_lag | source_changed | ""
    affected_sessions: Option<u64>,
    sample_sessions: Vec<String>, // 最多 5 个
}
```

- 构建 finalize 时执行：

```sql
SELECT kind, COUNT(*), COALESCE(MAX(ts), 0)
FROM doc_keys
WHERE origin = 'live'
GROUP BY kind;
```

走 `doc_keys(kind, ts)` 覆盖索引，**不读 `units`**，4 个 kind 约 4 次索引扫描；本机 302k 行预计 <10 ms。另执行一次“14 天活跃天数”：

```sql
SELECT kind, COUNT(DISTINCT date(ts / 1000, 'unixepoch')) AS active_days
FROM doc_keys
WHERE origin = 'live' AND ts >= ?1
GROUP BY kind;
```

`?1 = index_newest - 14d`，仍是索引范围扫。`source_stale_since` **不在构建时存**：`coverage_block` 每次调用既有的 `opencode_source_changed_at(db_path, watermark)`（`coverage.rs:125-142`，文件戳判据，不读表）；`index-health` 同样现场算。

- 判定顺序：finalize 只按 `kind_lag`/established 写 `state`/`reason`（`reason="kind_lag"` 或空）；`coverage_block` 读 `meta` 后再用**实时** `source_stale_since` 覆盖：`Some` 则所有 kind 统一 `state=stale, reason=source_changed`（`affected_sessions` 可为 null）。`inactive` 只在 `source_stale_since=None` 时允许。`index-health` 同样现场算，不信任构建时的 source 快照。

- 仅当某 kind 判为 `stale` 时，再算受影响会话（一次查询；不 stale 不付这个成本）：

```sql
SELECT COUNT(DISTINCT d.session_id)
FROM doc_keys d
WHERE d.kind = 'text'
  AND d.origin = 'live'
  AND d.ts > ?kind_newest
  AND NOT EXISTS (
      SELECT 1 FROM doc_keys k
      WHERE k.session_id = d.session_id AND k.kind = ?kind AND k.origin = 'live'
  );
```

样本：

```sql
SELECT DISTINCT d.session_id
FROM doc_keys d
WHERE d.kind = 'text' AND d.origin = 'live' AND d.ts > ?kind_newest
  AND NOT EXISTS (SELECT 1 FROM doc_keys k
                  WHERE k.session_id = d.session_id AND k.kind = ?kind AND k.origin = 'live')
ORDER BY d.session_id
LIMIT 5;
```

成本由 `doc_keys_session_kind(session_id, kind)` 支撑；本机 140 个受影响会话，预计 <20 ms。**只在构建/体检时跑，不在每次搜索时跑。**

### 2.3 输出字段

`meta.kind_stats` → `source_status[].detail.coverage.kinds`：

```json
{
  "coverage": {
    "indexed_at": "2026-12-01T13:47:57Z",
    "newest_unit_ts": "2026-12-01T13:47:44Z",
    "rows": 301863,
    "kinds": {
      "text": {
        "rows": 40178,
        "newest_ts": "2026-12-01T13:47:44Z",
        "lag_seconds": 0,
        "state": "current"
      },
      "tool_input": {
        "rows": 131677,
        "newest_ts": "2026-11-22T18:13:19Z",
        "lag_seconds": 770550,
        "state": "stale",
        "reason": "source_lag",
        "confirmed": true,
        "evidence": "source_probe",
        "source_rows": 1204,
        "affected_sessions": 140,
        "sample_sessions": ["<ses_example>"]
      }
    },
    "stale_kinds": ["tool_input", "tool_output"]
  }
}
```

- 时间字段一律 RFC3339 UTC（与 `coverage.indexed_at` 一致）；`lag_seconds` 为整数。
- `source_stale_since` **不存进 `kind_stats`**（构建时快照会过期）：`coverage_block` 每次用既有的 live `stale_since`（`coverage.rs:101-142`）计算；为 `Some` 时把所有 kind 的 `state` 覆盖为 `stale`、`reason="source_changed"`，并保留原 `kind_lag` 数值。`index-health` 同样现场算。
- `affected_sessions` 只在 `stale` 时出现；`sample_sessions` 最多 5 个，用于人工定位。
- `state` 的取值固定为 `current|stale|unestablished|inactive|disabled|unknown`，不新增别的字符串。

### 2.4 在 `memory_search` 还是独立命令暴露

**三层都做，各承担不同成本**：

| 层 | 何时 | 内容 | 成本 |
|---|---|---|---|
| **1. `index` 构建报告**（`index-last.json` / `refresh-history.jsonl`） | 定时索引每轮 | `kind_freshness` 摘要 + `warnings:["index_kind_stale"]` | finalize 已算，零额外 |
| **2. `memory_search` / `source_status[].detail.coverage.kinds`** | 每次搜索 | 从 `meta.kind_stats` 读，含 `stale_kinds` 与受影响会话数 | 只读 `meta`，无表扫描 |
| **3. `agent-memory index-health --config <file> [--source <id>] [--threshold-hours <n>] [--json]`** | 人工/巡检 | 先探测 `doc_keys` 列；有列则重新计算（不信任 `meta`），无列则 `status="metadata_unavailable"` 并提示先跑 `index`；输出阈值、每 kind 状态、受影响会话与样本、`ok`/退出码 | 4 次索引扫描 + 每 stale kind 1 次查询 |

**选择理由**：事故的教训是“正常的那部分掩盖了坏掉的那部分”，只做独立命令等于没人会跑；只做搜索告警又给不出受影响会话。因此：**搜索里放廉价、常驻的 `coverage.kinds` + warning；独立命令放完整、可复核的报告**。

**warning 码**：新增 `WARN_INDEX_KIND_STALE`，加入 `SEARCH_WARNING_CODES`（5→6）。`memory_recent` 不加（recent 只读 text，tool 停更不影响它；避免无意义的告警噪音）。`DETAIL_KEYS` 不变（`coverage` 是已有顶层键，`kinds` 是其子键）。

**退出码与 `status` 映射**：`ok`（全部 current/inactive/unestablished/disabled）= `0`；任一 `stale` = `8`（`EX_COVERAGE`）；缺新列/无法判定 = `status="metadata_unavailable"`、**同样 8**（提示先跑 `index`，不与 stale 混淆）；只有索引打不开/损坏/IO 失败 = `3`（`EX_IO`）。`--json` 与人类可读两种输出，`--json` 走 `print_json`。

### 2.5 误报与边界

| 情况 | 行为 | 说明 |
|---|---|---|
| 周末只用聊天，不跑工具 | 72h 内不报；超过 72h 会报 | `established_days` 只能降低频率，不能消除；需要更宽松时调 `kind_lag_seconds` |
| 新增 kind 从未写过（`rows=0`） | `state=unestablished`，不报 | 不把“没有”当“坏了” |
| 源整体停用一周 | `state=inactive`，不报 | 仅当 `source_stale_since=None`；若源文件已变则报 `stale/source_changed` |
| 全通道一起冻结（调度死/索引没跑） | `state=stale`、`reason=source_changed` | 由 `stale_since` 文件戳发现；不能因为 kind 之间齐平就判 current |
| 索引刚重建，`meta.kind_stats` 缺失 | `state=unknown`，不报 | 旧索引兼容；下一次构建补齐 |
| `tool_output` 天然比 `tool_input` 晚几秒 | 同一轮内差值远小于阈值 | 不按秒级比较 |
| 某个 kind 被配置为不索引（如关闭 reasoning） | `unestablished` 或 `disabled` | 增加 `reasoning_enabled` 配置；disabled 不报 |
| 时钟回拨/未来时间 | `lag_seconds` 为负 → 按 0 处理 | 不让未来时间触发告警 |

### 2.6 P0-2 验收用例

| ID | 场景 | 断言 |
|---|---|---|
| F1 | 夹具：text 比 tool 新 100h，tool 有 100 行、14 天内 5 天活跃 | `tool_input`/`tool_output` 为 `stale`；`affected_sessions` 等于夹具会话数；`coverage.stale_kinds` 含两者；`warnings` 含 `WARN_INDEX_KIND_STALE` |
| F2 | 同上但差距 10h | 全部 `current`；无 warning |
| F3 | 源文件已变（索引 watermark 旧、当前 `db`/`wal` stamp 新；不手写 `meta.kind_stats`）但所有 kind 齐平 | `coverage_block` 现场 `stale_since=Some`；所有 kind 覆盖为 `state=stale`、`reason=source_changed`；不得判 `current`，不得判 `inactive` |
| F3b | 源文件未变、索引整体 10 天无写入 | `state=inactive`；无 warning；仅当 `stale_since=None` |
| F4 | tool 只有 10 行 | `state=unestablished`；无 warning |
| F5 | 旧索引三档：缺新列 / 有新列无 `kind_stats` / 有 stats | 缺列：`index-health` 返回 `metadata_unavailable`、退出 8、提示先跑 `index`，不报 `no such column`；无 stats：`coverage.kinds` 省略或 `unknown`；有 stats：正常判定 |
| F6 | `index-health` 健康/陈旧/缺列/IO | 0 / 8（stale）/ 8（`metadata_unavailable`）/ 3（`EX_IO`）；JSON 字段齐全；`samples<=5`；`status` 区分 stale 与 metadata_unavailable |
| F7 | 搜索热路径成本 | `EXPLAIN QUERY PLAN` 断言不出现 `SCAN units`；`coverage` 构造只读 `meta`；400 次搜索无线性增长 |
| F8 | 时间字段 | `newest_ts`/`indexed_at` 为 RFC3339 UTC；`lag_seconds` 为非负整数 |

---

## 3. P0-3：回补

### 3.1 回补范围（按实测）

- 有 `session_part` 的会话 **133** 个、消息 **7,222** 条、part **16,889** 条；按 tool 拆两条 unit 估算 **26,881** unit。
- 内联 `reasoning` 从未被索引：**75,946** 项、约 **176 MB**；这部分不是“11-23 之后”的缺口，而是**全历史缺口**。本计划一并补，否则 2026-10-08…11-23 的思考仍不可检索。
- 合计新增约 **103k** unit；索引从 301,863 → 约 **405k** 行。
- 既有 `text` / `tool_input` / `tool_output` 行保持原投影；不因回补改变文本（除 role 修正涉及少量 system/synthetic 行）。

### 3.2 方式：一次全量重建，不做“只回补 11-23 之后”

**推荐**：

```text
agent-memory index --config <recall.json> --source opencode --rebuild
```

理由：

1. `OPENCODE_PROJECTOR_VERSION` 已变，`rebuild_reason` 本来就会对 opencode 全量重建；绕过它做“只回补”会让索引处于“旧规则行 + 新规则行”混合态，digest oracle 无法判定。
2. 内联 reasoning 需要重扫全部 110k assistant 消息；只回补 sidecar 会话仍会留下 10-08…11-23 的洞。
3. 全量重建在**单事务**里 `reset()` + 重插，天然原子；中途失败旧索引不变。
4. 幂等：`doc_key` 由 `(source_id, rel_path, locator, kind)` 决定；`doc_digest` 由内容决定；重复重建产出相同键与相同摘要，第二次 `index-digest` 应完全相等。

**不推荐**：按会话列表逐个 `reproject_opencode_session` 的“定向回补”。它适合增量修复（§1.7 的部件尾），不适合规则变更；且无法覆盖内联 reasoning。

**定向增量 vs 全量的代价对照**（回答“只补 11-23 之后”的选项）：

| 方式 | 读取 | 写入 | 预计 | 结论 |
|---|---|---|---|---|
| 定向：133 个有 `session_part` 的会话，逐会话 `reproject_opencode_session` | 7,222 条消息 + 74 MB part | ~26.9k unit | 秒级到数分钟 | 能补 sidecar tool/reasoning；**补不到**内联 reasoning（75,946 项）与 `system/synthetic` role 修正；索引进入“旧规则 + 新规则”混合态，digest oracle 无法判定 |
| 全量：`--source opencode --rebuild` | 1.73 GiB 消息 + 71 MiB part | ~405k unit | 10–30 分钟（待实测） | 一次覆盖 sidecar、内联 reasoning、role 修正与窄表列；单事务、幂等、可审计 |

因此：**如果只想要“11-23 之后的工具/思考”且接受内联缺口，定向增量是可行的临时手段；本计划的规则变更要求全量。** 本稿按全量设计，不提供“只补某段时间”的开关，避免留下半新半旧的索引。

### 3.3 代价

| 项 | 估算 |
|---|---|
| 读 | `session_message.data` 约 1.73 GiB + `session_part.data` 约 71 MiB；另加索引自身的写读 |
| 写 | 约 405k 条 FTS5 行（trigram） + 405k 条 `doc_keys`；索引体积预计 +1–2 GiB |
| 时间 | **待实测**。参照：当前增量轮读 442 MB / 4.5 s（含向量 3.5 s）；全量重建的主要成本在 FTS5 trigram 写入与向量阶段。预估 **10–30 分钟**，必须以本机实测为准，不在计划里承诺更窄的区间 |
| 磁盘 | 重建期间 WAL 会增长；要求空闲空间 ≥ 2× 当前索引（≥ 9 GiB），建议 ≥ 15 GiB |
| 向量 | 约 39k 内联 text 单元的 `doc_key` 不变；约 1,273 条 sidecar text 因 `Locator` 增 `part_type` 而改变 `doc_key`，其所在约 133 个会话的向量指纹会变，需重新嵌入这些会话的 text 单元（预计几千条，不是 0）。重建后核对 `vectors.rows_reused` 接近 40k、`vectors.embedded` 为“相关会话的 text 数”而非 0；tool 行无向量，不受影响 |
| 源库 | 只读打开；不写入 `opencode.db`；不 checkpoint；不阻塞 OpenCode 写入 |

**执行窗口**：选择 OpenCode 空闲、无长会话写入时执行；先 `VACUUM INTO` 一份 `fts.sqlite` 快照（§5.2），再重建；重建后核对 §3.5。

### 3.4 幂等与崩溃安全

- **单事务**：`writer.reset()` 与全部 insert 在同一个 `tx`；崩溃 → SQLite 回滚 → 旧索引完整。
- **确定性键**：`doc_key` 只含 source/rel_path/locator/kind；`locator` 的 JSON 字段顺序由 serde 固定；不含时间、不含 `built_at`。
- **摘要比较**：`Writer::insert` 在 `digest` 相同时跳过；全量重建因 `reset` 后为空，实际都会插入，但第二次重建的 `index-digest` 必须逐行相等。
- **重复执行**：源 stamp 未变的第二次 `index` 走 `unchanged`；显式 `--rebuild` 第二次仍全量，但结果 digest 相同。
- **失败分类**：源库不可读 → `Unavailable`，不动索引；投影单行失败 → 只跳过该行/该通道，计数，不让整轮失败；超限行 → `SkippedRow`，删除其旧 unit，计数 `skipped_oversize`。

### 3.5 回补后的验证查询

```sql
-- 1) 每 kind 的时间与行数
SELECT kind, COUNT(*), MAX(ts) FROM doc_keys WHERE origin='live' GROUP BY kind;

-- 2) 受影响会话应为 0
SELECT COUNT(DISTINCT d.session_id)
FROM doc_keys d
WHERE d.kind='text' AND d.ts > (SELECT MAX(ts) FROM doc_keys WHERE kind='tool_input')
  AND NOT EXISTS (SELECT 1 FROM doc_keys k
                  WHERE k.session_id=d.session_id AND k.kind='tool_input');

-- 3) 事故会话应有 tool/reasoning
SELECT kind, COUNT(*) FROM doc_keys
WHERE session_id='<ses_...>' GROUP BY kind;

-- 4) 同一 part 不重复（ordinal 不是唯一键，必须带 part_type）
SELECT session_id, message_id, part_ordinal, part_type, kind, COUNT(*)
FROM doc_keys WHERE origin='live'
GROUP BY session_id, message_id, part_ordinal, part_type, kind
HAVING COUNT(*) > 1;   -- 期望 0 行
```

`index-digest --config <file> --source opencode --json` 在**同一冻结副本**（`VACUUM INTO` 快照或 strict snapshot）上比较：重建前 / 重建后 / 再重建后；后两次必须相等，第一次允许差异（规则变更）。**不要**在持续写入的活源上要求“后两次相等”：两次重建之间新增的会话/part 会让 digest 必然不同，验收会假红。

### 3.6 P0-3 验收用例

| ID | 场景 | 断言 |
|---|---|---|
| B1 | 重建后 kind 统计 | `tool_input` / `tool_output` 的 `MAX(ts)` ≥ 文本窗口；`reasoning` 行数 >0 |
| B2 | 受影响会话 | §3.5 查询 2 返回 0 |
| B3 | 事故会话 | 该会话的 tool unit >0、reasoning unit >0、text unit 不减少 |
| B4 | 幂等（冻结副本） | 在 `VACUUM INTO` 快照/冻结夹具上连续两次 `--rebuild` 的 `index-digest` 完全相等；`rows` 相等；`built_at` 只影响 meta。活源上只断言“旧行集合不变 + 允许新增”，不要求全量 digest 相等 |
| B5 | 崩溃安全 | 在重建中途 kill；重新打开索引，旧 rows/digest 不变；再跑一次成功 |
| B6 | 无重复 | §3.5 查询 4 为 0 行；`doc_keys` 主键无冲突 |
| B7 | 向量复用 | 内联 text 大部分复用；sidecar text 所在会话因 `part_type` 改变 `doc_key` 会重嵌入（预计几千条），`vectors.embedded` 不应为 0；语义搜索仍可用，抽样验证 |
| B8 | 读回 | 抽 100 条旧 text ref + 100 条新 tool/reasoning ref，`memory_read` 全部成功，range/row 校验通过 |

---

## 4. P1：会话级导出

### 4.1 原则

1. **只读源库**：`mode=ro`，不写 `opencode.db`，不 checkpoint，不碰 WAL。
2. **文件交付**：导出可能上百 MB（单条 tool state 最大 23 MB），不适合塞进 MCP 响应；CLI 写文件并返回路径/摘要。
3. **两档诚实**：`live` 模式从源库读，保真；`index` 模式从 AM 索引重建，有损，必须标 `completeness`。
4. **恢复不等于导入**：OpenCode 的 `session import` 只写 `session_message.data.content`，不写 `session_part`；真正的恢复需要一个写 v2 三表的 restore 路径（§4.6）。
5. **不把 AM 当灾备**：索引行随源库删除而删除；导出只在“还在索引里”的窗口内有效（§4.7）。

### 4.2 接口形态

**CLI（本期唯一交付面）**：

```text
agent-memory session export --config <recall.json> --source opencode \
    --session <ses_...> [--mode live|index|auto] [--format am|opencode-json] \
    [--out <file>] [--stream] [--raw-parts] [--max-part-bytes <n>] [--include-blobs] [--allow-lossy-import]

agent-memory session restore --config <recall.json> --source opencode \
    --from <export.json> --target <copy.db> [--session-id <id|new>] [--project-id <id>] \
    [--replace] [--allow-live] [--i-understand-live-write] [--verify]
```

- `--mode auto`（默认）：源库存在且会话存在 → `live`；否则 → `index`；两者都没有 → `NOT_FOUND`。
- `--out` 缺省时写 `<cache_root>/exports/<session>-<timestamp>.json`；`--stream` 写 NDJSON（一行一条 message），用于超大会话。
- `--max-part-bytes` 默认 **64 MiB**（与源库单行上限一致；`0` 表示不限制）：超过的 part 只写元数据 + `sha256` + `truncated:true`，不写正文；需要更小文件时显式降低；`--include-blobs` 才带二进制。默认值必须能覆盖本机最大 23 MB 的 tool part，否则“exact”导出会在不知不觉中丢正文。
- 输出成功后附带 `.sha256` 旁文件；写入用 `.tmp` + rename，避免半文件。
- **不新增 MCP 工具**：MCP 面在 D 之后已经冻结，导出是大载荷文件操作；如未来需要，另立 `memory_session_export` 返回文件句柄，不在本期。

### 4.3 AM 导出契约（`agent-memory/session-export@1`）

```json
{
  "schema": "agent-memory/session-export@1",
  "exported_at": "2026-12-01T14:05:00Z",
  "source": {
    "source_id": "opencode",
    "kind": "opencode",
    "schema_gen": "sqlite-v2",
    "root_sha256": "…"
  },
  "completeness": {
    "mode": "live",
    "level": "exact",
    "byte_exact": true,
    "missing": [],
    "truncated_parts": 0,
    "index_built_at": null,
    "notes": []
  },
  "session": {
    "id": "ses_...",
    "project_id": "<project_id>",
    "workspace_id": null,
    "parent_id": null,
    "slug": "…",
    "version": "2.4.3",
    "title": "…",
    "directory": "C:\\…",
    "agent": "Full-Auto",
    "model": { "providerID": "deepseek", "id": "deepseek-flash", "variant": "default" },
    "time": { "created": 1796133266859, "updated": 1796133319884 },
    "cost": 0.0,
    "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
  },
  "integrity": {
    "complete": true,
    "message_count": 1363,
    "part_count": 2369,
    "messages_sha256": "…",
    "parts_sha256": "…"
  },
  "counts": {
    "messages": 1363,
    "parts": 2369,
    "by_type": { "text": 674, "tool": 1007, "reasoning": 688 }
  },
  "messages": [
    {
      "id": "msg_...",
      "type": "assistant",
      "seq": 42,
      "time": {
        "created": 1796133266859,
        "updated": 1796133319884,
        "firstToken": 1796133268763,
        "streamed": 1796133268984,
        "completed": 1796133319884
      },
      "agent": "Full-Auto",
      "model": { "providerID": "deepseek", "id": "deepseek-flash", "variant": "default" },
      "text": null,
      "parts": [
        {
          "ordinal": 0,
          "type": "tool",
          "call_id": "call_...",
          "time": { "created": 1796133268664, "updated": 1796133269000 },
          "carrier": "session_part",
          "data_sha256": "…",
          "data": { "type": "tool", "id": "call_...", "name": "shell", "state": { "status": "completed", "input": { "command": "…" }, "output": "…" } }
        }
      ]
    }
  ]
}
```

约定：

- `messages` 按 §0.6.1 的全序 `(seq, message_id, ordinal, part_type, channel)`；同一 `(session_id, message_id, ordinal, part_type)` 的多条 unit 只在导出时合并为一个 part（仅限同一 tool part 的 input/output 合成一个 `state`）。`text` 与 `reasoning` 即使共享 `ordinal` 也必须是两个 part。
- `parts[].data` 是**解析后的 JSON 对象**（语义保真：字段、类型、嵌套结构不丢）；`data_sha256` 是源行原始字节的 SHA-256，用于“恢复前后是否同一行”的校验。需要逐字节恢复时加 `--raw-parts`，额外输出 `data_raw`（原始 JSON 字符串）；默认不输出，避免文件膨胀与转义噪音。
- `parts[].time` 用 part 行自己的 `time_created/time_updated`（sidecar）或父消息时间（内联）；消息级 `time` 保留 `data.time` 的**四个字段**（`created`/`firstToken`/`streamed`/`completed`），缺哪个就写 null，不伪造。
- `agent` / `model`：消息级取 `session_message.data.agent/model`；会话级取 `session_v2.agent/model`；缺失写 null。
- `text`：仅 user / system / synthetic 消息有顶层 `text`；assistant 的文本在 `parts[]` 里。
- `missing` 列出索引态缺失的字段/类型（如 `tool.state.status`、`part.time`、`snapshot`、`blob`）；`truncated_parts` 计数。`byte_exact` 只在 `--raw-parts` 的 live 导出为 true；默认 live（无 raw）为 false，因为 JSON 对象重新序列化不保证逐字节一致。

### 4.4 `live` vs `index` 的保真度

| 字段/能力 | `live` | `index` |
|---|---|---|
| 会话元数据（title/directory/parent/time） | 源库 `session_v2` 全量 | `sessions` 表还在时可用；**会话被删后，下一个索引回合会同时删 `sessions` 行与 live units，索引态通常直接 `NOT_FOUND`**（与 E5 一致）；只有“删除发生后、下一轮构建前”的窗口内才可能导出，title 从仍存在的 unit 冗余字段取 |
| 消息 id / type / seq / time | 全量 | id/type/seq（重建后）/ts；`firstToken`/`streamed`/`completed` 只能从 ts 推断或 null |
| 文本 part | 原文 | unit 文本（未截断的 text 单元逐字；被截断的标 `truncated`） |
| tool input | 原文 JSON（语义等价 + `data_sha256`） | 索引体是 `name + compact_json(input)`；可解析回 JSON，但字段顺序/空白已归一化；超过 20k 字符被截断 |
| tool output | 原文 | 索引体最多 20k 字符；超出部分丢失，标 `truncated` |
| tool status/metadata/exit/time | 全量 | **缺失**（索引不存这些） |
| reasoning | 原文（含 `native`） | 索引体 text；加密载荷不可恢复 |
| 非对话 part（patch/file/snapshot/step） | 全量 | **缺失** |
| 图片/附件 | 可选 `--include-blobs` | **缺失**，只可能有 blob hash |

`index` 模式的 `completeness.level` 固定为 `lossy`，`missing` 至少包含 `["tool.state.metadata","tool.state.status","part.time","non_conversation_parts"]`；`notes` 写明“索引在会话删除后的下一个构建回合会清空，本导出仅在窗口内有效”。

### 4.5 能否直接产出 OpenCode 可导入格式

**能，但只对 `live` 模式承诺**：

- `opencode session export` 的实际形状是 `{info, messages[]}`；assistant 消息含 `id/time/type/agent/model/content/finish/rawFinish/cost/tokens`，`content[]` 里是 `text`/`tool`/`reasoning` 块。AM 的 `--format opencode-json` 从活库可以逐字段复现这个形状（本稿已用 `opencode session export <ses_example>` 核对：它确实把 `session_part` 合并回了 `content[]`）。
- `index` 模式**不能**可靠产出该格式：缺 `snapshot`、`finish`、`rawFinish`、`cost`、`tokens`、`firstToken/streamed`、tool `state.status/metadata/time`；即使 `--allow-lossy-import` 也应在文件里写明 `lossy`，并预期导入端拒绝或降级。

**从 AM 契约到 `opencode-json` 的字段映射**（仅 live 模式）：

| OpenCode 导出字段 | 来源 |
|---|---|
| `info` | `session`（id/projectID/agent/model/time/title/location） |
| `messages[].id/type` | 消息 id/type |
| `messages[].time` | `data.time` 四字段；缺则 null |
| `messages[].agent/model` | 消息级 `data.agent/model` |
| `messages[].text` | user / system / synthetic 的顶层 `text` |
| `messages[].content[]` | assistant 的 `parts[]`，按 `ordinal` 排序；text→`{type:"text",text}`，tool→原 part `data`，reasoning→原 part `data` |
| `messages[].finish/rawFinish/cost/tokens/snapshot` | 源消息 `data` 原字段；索引模式没有，必须报 lossy |

**已知坑（按事故复盘与本次核对）**：

1. **assistant 必须带 `agent` 与 `model`**：`model` 至少 `{providerID, id}`（有 `variant` 就带）；缺了导入端会跳过或渲染异常。
2. **assistant 的 `time` 要四个字段**：`created`、`firstToken`、`streamed`、`completed`；只写 `created` 会导致排序/耗时/流式状态缺失。
3. **文本必须写 `session_part`**：`opencode session import` 把文本写进 `session_message.data.content`，而 v2 UI 读 `session_part`；导入后“数据库有、界面空白”就是这条。恢复流程必须补 part 行（`ordinal`、`type`、`call_id`、`time_created/time_updated`、`data`）。
4. **`session_v2` 行必须先存在**：只写 `session_message`/`session_part` 会撞 FK；`project_id` 必须在目标库存在，不能凭空造项目。
5. **会话 id 冲突**：`import` 可能生成新 id；要保留原 id 只能直接写库，并先确认目标 id 不存在。
6. **`blob` / `blob_ref` 不在 JSON 里**：图片/file 引用可能指向目标库不存在的 hash；`--include-blobs` 只在本期设计里预留，不默认做。
7. **`seq` 必须单调**：恢复时若目标会话已有消息，按 `max(seq)+1` 重排；不要与现有行冲突。
8. **WAL/活动库**：不要对正在运行的 `opencode.db` 直接写；恢复目标必须是副本，停服后替换，或走 `--allow-live` + 明确风险确认。

### 4.6 恢复路径（设计，不实现）

**推荐：写副本三表，而不是 `session import`**

```text
1. 复制 opencode.db 到 `<target>.db`（停服后文件复制，或在线 `sqlite3_backup` / `VACUUM INTO`；不要直接对活动库做文件复制）
2. agent-memory session restore --from export.json --target <copy.db>
3. 校验：PRAGMA foreign_keys=ON; PRAGMA integrity_check; 计数比对
4. 停 OpenCode → 替换 opencode.db → 启动 → 验证 UI/搜索
```

写入顺序与字段：

1. `session_v2`：`id, project_id, workspace_id, parent_id, fork_session_id, slug, directory, path, title, version, agent, model, time_created, time_updated, cost, tokens_*`；`project_id` 必须存在，`--project-id` 可覆盖。
2. `session_message`：`id, session_id, type, seq, time_created, time_updated, data`；`data` 优先用导出里的 `data_raw`（`--raw-parts`），其次用 `data` 对象序列化；若只有 parts，则按类型重建 `data`（assistant 的 `content[]`、user/system/synthetic 的 `text`）。**只保留语义对象时，恢复行的 `row_sha256` 与原行不同，旧 ref 会 `REF_STALE`；需要旧 ref 继续可读时，导出与恢复都必须用 `--raw-parts`。**
3. `session_part`：`message_id, session_id, ordinal, type, call_id, time_created, time_updated, data`；**每个 part 都写**，包括 text；`data` 用 `data_raw`（有则逐字节），否则用 `data` 对象序列化。校验分两档：
   - 有 `data_raw`：写入后逐字节 sha256 必须等于 `data_sha256`，否则整事务失败；恢复报告 `byte_exact:true`。
   - 无 `data_raw`：计算**重序列化字节**的 sha256 并记为 `data_sha256_actual`，**不要求**等于源 `data_sha256`；恢复报告 `byte_exact:false`、`missing:["byte_exact_carrier"]`，旧 ref 的 `REF_STALE` 是预期。
   索引态导出缺 `part.time` 时，用父消息的 `time_created/time_updated` 填充，并在 `--verify` 报告里标 `part_time_inferred`。
4. `blob` / `blob_ref`：仅 `--include-blobs` 且目标库缺 hash 时写；否则记 `missing_blobs`。
5. 单事务；`--replace` 才删除目标会话的旧三表行；默认已存在即拒绝。
6. `--verify` 分两档：**raw 档**（导出含 `data_raw`）逐字节比较 `data_sha256`，任何差异即失败；**非 raw 档**从 canonical 比对里剔除 `data_sha256`、`byte_exact`、`missing`、`data_sha256_actual`，只比较语义 JSON（message/part 集合、type、ordinal、文本、tool input/output 语义），差异非空才失败。非 raw 恢复允许 `row_sha256` 变化与旧 ref `REF_STALE`，E6b 明确允许 `--verify` 通过。
7. 安全门（§0.6.5）：`--target` 与**任何配置源**的 `source.db` 同规范化路径/FileId/硬链接/符号链接 → **永远拒绝**，给不给 `--allow-live` 都一样；`--allow-live` 只对“非配置源、但看起来在运行”的库生效，且必须同时给 `--i-understand-live-write`，检测到 `-wal` 活跃写锁时仍拒绝。E7 必须覆盖配置活库与其别名。

### 4.7 索引保留窗口（必须写进文档与输出）

- 删除会话后，下一次 opencode 索引构建会：
  - `refresh_sessions` 删掉 `sessions` 行；
  - `remove_stale_session_rows` 删掉该会话的 live units。
- 本机刷新计划约 **30 分钟一轮**（以 `refresh-history.jsonl` 为准），所以 `index` 模式的导出窗口通常 ≤ 1 轮。
- 因此 P1 的准确定位是：**“在线导出 / 删除后窗口内抢救”**，不是“长期灾备”。真正的灾备是 §5.2 的 `VACUUM INTO` 快照；若要在 AM 内长期保留已删会话，只能启用 archive 源（S5 fallback），那是另一个范围。

### 4.8 P1 验收用例

| ID | 场景 | 断言 |
|---|---|---|
| E1 | live 导出一个含 tool/reasoning 的会话 | 消息数/part 数/by_type 与源库一致；`completeness.mode=live/level=exact`；`parts[].data_sha256` 与源行逐字节 sha256 一致；`data` 与源 JSON 语义相等；`--raw-parts` 时 `data_raw` 逐字节一致 |
| E2 | 同会话 `--format opencode-json` | 能被 `opencode session import` 接受（在副本/测试目录验证）；assistant 四时间字段、agent/model 齐全；导入后补 part 行，UI 可见 |
| E3 | index 模式导出仍存在的会话 | `level=lossy`；`missing` 含 tool.state/tool.time/非对话 part；tool output 截断标记正确；不伪造 status |
| E4 | 删除后窗口内 index 导出 | 成功；`notes` 写明保留窗口；样本会话可打开 |
| E5 | 删除后下一轮 index 导出 | `NOT_FOUND`，错误信息说明“索引已随源库删除，建议使用快照/archive” |
| E6 | restore 到副本（raw） | `--raw-parts` 导出 → 三表行数、ordinal、type、call_id 与导出一致；`byte_exact:true`；`integrity_check=ok`；`--verify` 通过；UI 读得到 text part；旧 ref 仍可读 |
| E6b | restore 到副本（非 raw） | 只有 `data` 对象 → 恢复成功；`byte_exact:false`、`missing` 含 `byte_exact_carrier`；`--verify` 在“剔除 data_sha/byte_exact/missing”的语义档通过；旧 ref 预期 `REF_STALE`；UI/内容语义一致 |
| E7 | restore 安全门 | 目标=活库 → 拒绝；已存在 id 未 `--replace` → 拒绝；FK 失败 → 整事务回滚 |
| E8 | 大 part | 23 MB tool part 在 `--max-part-bytes 8MiB` 下只写元数据+hash+truncated；`--include-blobs` 才带正文 |
| E9 | 只读性 | 导出前后 `opencode.db` 的 mtime/大小不变（WAL 由 OpenCode 自身活动导致的变化除外）；导出进程无写句柄 |

---

## 5. 不做的事

### 5.1 不做删除前拦截

| 项 | 决定 | 原因 |
|---|---|---|
| 监听 `session.delete`、在删除前落快照 | **不做** | AM 是只读旁路；要拦截就得挂在 OpenCode 生命周期里，增加耦合、权限与竞态；删除是宿主职责 |
| 删除后写“墓碑”并在搜索里提示 | **不做（本期）** | 会改变搜索语义（已删会话仍返回），与现有 `refresh_sessions` 的“镜像活源”设计冲突；需要另立保留策略 |
| 自动恢复/自动导入 | **不做** | 恢复是高风险写操作，必须人工确认目标、停服、备份 |

### 5.2 不把 AM 当唯一灾备；改为建议 `VACUUM INTO`

**明确写进 README/计划**：AM 索引是**派生检索缓存**，不是备份。它的生命周期跟随源库；会话删除后的下一个索引回合，行就会被清掉。

**建议的灾备**：

```text
sqlite3 <opencode.db> "VACUUM INTO '<backup-dir>/opencode-YYYYMMDD-HHMM.db'"
```

- 在 OpenCode 空闲时执行；`VACUUM INTO` 读一致性快照（包含已提交的 WAL 内容），并把空闲页压掉，通常比原库小。
- 目标文件必须不存在；失败不会破坏源库。
- 保留：7 份日备 + 4 份周备；放在与源库不同的物理盘/卷；每次备份后跑 `PRAGMA integrity_check` + 关键表计数。
- 若不想依赖 `sqlite3` CLI，可在 `agent-memory` 里加一个只读 `snapshot` 子命令（用 rusqlite backup/VACUUM INTO），但**本期不做**；先用手工/计划任务。
- 8.17 GiB 的源库做全量 `VACUUM INTO` 需要目标盘至少同等空闲；如果磁盘不够，退化为 `sqlite3_backup` 增量/分卷策略，另立任务。

### 5.3 其它不做

- 不做实时事件流摄取（OpenCode event → AM）；仍是定时 `index`。
- 不做 blob/图片/附件的默认备份；导出只预留 `--include-blobs`。
- 不做跨源导出（codex/claude/dsh 的会话导出）；P1 只承诺 opencode。
- 不做 `step-start`/`step-finish`/`patch`/`snapshot` 的索引；它们只在 live 导出里原样带走。
- 不把 `system`/`synthetic`/`reasoning` 放进语义向量；只做词法索引。
- 不因为本次改动调整 `memory_recent` 的 turn 语义；recent 仍只读 text。

---

## 6. 排期、依赖与切片

### 6.1 总门禁

**开始条件**：D-1…D-5 已合入，D 的 A1–A21 审计通过，`CONTRACT_VERSION=3` 的响应冻结；D 的 `read.rs`/`search.rs`/`contract.rs` 不再大改。

**结束条件**：本计划 §10 的验收清单全绿；独立 subagent 复审通过；README/CHANGELOG 更新；在开发机完成一次真实回补并记录前后数字。

### 6.2 切片（相对 D 完成后的工作日，非绝对日期）

| 切片 | 内容 | 依赖 | 预估 | 产出/验收 |
|---|---|---|---|---|
| S0 | 冻结契约：kind/role/warning/导出 schema；确认 `CONTRACT_VERSION=4`；确认 `doc_keys` 列与迁移 | D 完成 | 0.5 d | 本文档评审通过；无代码 |
| S1 | 读取面：`sqlite_v2_parts` 多类型；`load_part` 去 text 限制；可选列探测 | S0 | 1 d | C1/C3/C8 单测；旧 text ref 回归 |
| S2 | 投影器：role 映射、tool 拆分、reasoning、上限、去重 | S1 | 1.5 d | C1–C7/C9；内联抽样回归 |
| S3 | 窄表：`doc_keys` 新列、`NARROW_LAYOUT_VERSION=2`、回填、索引 | S0 | 1 d | 迁移单测；旧库打开；回填后 kind 正确 |
| S4 | 部件水位：`part_max_rowid` + 会话重投影 | S1/S2 | 0.5 d | C11；一轮内可见；rowid 回归 |
| S5 | 契约：`ALL_UNIT_KINDS`/`ALL_ROLES`/warning/默认排除 reasoning；同步 MCP/测试；**反转** `recall_session_parts` 的 `hiddenneedle` 不可检索断言与 rows=3 断言，改为“默认不可见、`kinds:["reasoning"]` 可见” | S2 | 1 d | C12/C3；关闭集测试；`CONTRACT_VERSION=4` |
| S6 | 新鲜度：`kind_stats`、`coverage.kinds`、`index-health`、源侧核对、构建警告 | S3/S4/S5 | 1.5 d | F1–F8 |
| S7 | 回补：四态门禁演练 + 全量重建、验证脚本、数字记录（**真实回补在 S5/S6 之后**） | S2/S3/S4/S5/S6 | 0.5 d + 运行时间 | B1–B8 |
| S8 | 导出 CLI：契约、live/index、opencode-json、流式、hash | S2/S3 | 2 d | E1–E5/E8/E9 |
| S9 | 恢复写库 + verify（可独立发布） | S8 | 2 d | E6/E7；副本往返 |
| S10 | 文档/README/CHANGELOG、独立复审、修阻断 | 全部 | 1 d | 审计通过 |

合计约 **12–13 人日**（不含 S7 的实际重建等待与复审修复）。

### 6.3 顺序与并行

- S1→S2→S4 必须串行（读取面 → 投影 → 水位）。
- S3 可与 S1/S2 并行（窄表迁移独立），但 S6 依赖 S3。
- S5 必须在 S2 之后、S6 之前（warning/枚举）。
- S8 依赖 S2/S3；S9 依赖 S8。
- S7 的夹具演练可在 S2/S3/S4 后做；**真实回补必须等 S5/S6 通过**，并按 §0.6.5 的四态门禁放量，再进 S8。
- **发布顺序**：升级二进制后先跑 `index --source opencode --rebuild`，确认 `index-health` 退出 0，再放开查询/导出；不要在同一窗口里让 `mode:auto` 长时间降级到 legacy（虽然 legacy 默认丢弃 reasoning，但 tool/reasoning 覆盖尚未建立）。

### 6.4 验收用例清单（总表）

| 组 | ID | 数量 |
|---|---|---|
| P0-1 投影 | C1–C12 + C8b + C11b | 14 |
| P0-2 新鲜度 | F1–F8 | 8 |
| P0-3 回补 | B1–B8 | 8 |
| P1 导出/恢复 | E1–E9 | 9 |
| 回归 | 现有 `tests/recall_session_parts.rs`、`tests/recall_fulltext.rs`、`tests/recall_read.rs`、`tests/recall_contract.rs`、`tests/p3_sqlite_*` 全绿 | — |

**回归重点**：现有 `recall_session_parts` 的 text 行为、`recall_fulltext` 的 doc_key/digest 稳定性、`recall_read` 的精确键集、`recall_contract` 的关闭集与版本。**必须点名反转/更新的现有断言**：`tests/recall_session_parts.rs:57,275,286`（reasoning 行从 3 变 4；默认搜索仍为空；`kinds:["reasoning"]` 命中 `hiddenneedle`）、`:157-161`（sidecar ref 的 locator 精确等于四键，需加 `"part_type":"text"`）、`:123-124`（内联 ref 无 `part_id`，应保持不变）与 `tests/recall_fulltext.rs:157`（内联 reasoning 标记不再随默认 text 返回，显式 reasoning 才返回）；`tests/support/mod.rs:535` 的夹具同步。

---

## 7. 风险与回滚

### 7.1 风险

| # | 风险 | 影响 | 缓解 |
|---|---|---|---|
| 1 | 索引体积增长（+~103k 行、reasoning 176 MB、tool sidecar 71 MB） | 磁盘 +1–2 GiB；FTS 写入变慢 | 上限（input/output/reasoning 均 20k）；reasoning 默认不返回；`index_reasoning:false` 可关；回补前测空闲空间 |
| 2 | 全量重建期间 WAL 膨胀 | 源盘/缓存盘压力；可能失败 | 单事务；空闲窗口；预留 ≥2× 索引空间；失败自动回滚；重建前 `VACUUM INTO` 快照 |
| 3 | 默认搜索行为变化 | 现有调用方看到 system/synthetic role、reasoning 默认不返回 | `CONTRACT_VERSION=4`；`reasoning_excluded` 明示；回归测试锁 text/tool 结果集不变 |
| 4 | 契约关闭集漂移 | MCP enum/测试/消费者不识别新值 | S5 统一同步 `contract.rs`/`mcp.rs`/测试；发布说明列出新增值 |
| 5 | 读回 pointer 变化 | 旧 sidecar text ref 失效 | `load_part` 按 `part_type`/pointer 消歧；旧 `/text` ref 保留；**旧 sidecar text 的 `hit_id` 会因 locator 增 `part_type` 而变**，但旧 ref 仍可读；C8b 回归 |
| 6 | 内联 + sidecar 双投影 | 重复 unit、命中翻倍 | 同 `(message_id, ordinal, channel)` 去重；内联 text 优先、sidecar 只补 tool/reasoning；C7 |
| 7 | 部件水位 rowid 重排（VACUUM） | 水位错位、漏读 | 与消息尾同样的 `rowid_regression` 回退；C11 + 回归 |
| 8 | 导出把 AM 当灾备 | 删除后下一轮导不出，用户误判 | §4.7 明写窗口；输出 `completeness.notes`；README 建议 `VACUUM INTO` |
| 9 | index 模式导出有损 | 恢复后缺 status/时间/非对话 part | `level=lossy` + `missing[]`；禁止无 `--allow-lossy-import` 的 opencode-json |
| 10 | restore 写活库 | 损坏/锁/丢数据 | 只写副本；路径/FileId 比对；`--allow-live` 二次确认；单事务 + verify |
| 11 | 窄表迁移中断 | 半填列 | 单事务 + `user_version` 同事务；崩溃回滚重跑 |
| 12 | 旧二进制降级重建 | 工具/思考覆盖退回 | 回滚预案要求“旧二进制 + 旧索引快照”；不要只换二进制 |
| 13 | `kind_stats` 被旧写入者删掉 | 新鲜度显示 unknown | 下一次构建重算；`index-health` 现场算；不误报 |
| 14 | 23 MB 单 part | 内存/索引膨胀 | `MAX_DATA_BYTES` 已有 64 MB 上限；新增 channel 上限；导出 `--max-part-bytes` |
| 15 | 部件更新乱序/时间回退 | 部件水位漏读，索引短暂滞后 | 滚动切片兜底；`kind_lag` 只判通道相对滞后，整链停摆由 `source_stale_since` 判 `stale/source_changed`；C11b 覆盖正常前进的情形 |

### 7.2 回滚

**分层，逐层可回退**：

1. **配置层（无需回滚代码）**
   - `freshness.enabled=false`：关闭告警与 `index-health` 的 stale 判定；`coverage.kinds` 仍展示统计。
   - `freshness.kind_lag_seconds` 调大：临时放宽。
   - `index_reasoning=false`（若实现该开关）：停止写 reasoning unit；下一次**显式 `--rebuild`** 会清掉 reasoning 行；P0-1 的 tool 索引不受影响。
2. **代码层**
   - S1/S2（读取面+投影器）可单独 revert：回到“只读 text”，tool/reasoning 再次缺失；`doc_keys` 新列留着无害。
   - S3（窄表迁移）**不需要回滚 SQL**：旧二进制忽略新列；`user_version=2` 大于旧常量，旧迁移会跳过。
   - S4（部件水位）可单独 revert：`part_max_rowid` 留在水位里被忽略；不影响消息尾。
   - S5（契约）revert 时把 `CONTRACT_VERSION` 回 3、枚举回 3 值；需要同步消费者。
   - S6（新鲜度）可单独 revert：`kind_stats` 留在 meta 里被忽略。
   - S8/S9（导出/恢复）是新增子命令，不调用即无影响。
3. **数据层**
   - 索引是派生数据：回滚 = 用上一版二进制重建。
   - **重建前必须** `VACUUM INTO` 一份 `fts.sqlite` 快照（例如 `<cache>/snapshots/fts-pre-20261203.sqlite`）；若新索引异常，直接替换回快照，不等重建。
   - 源库**从不写入**；回滚不涉及 `opencode.db`。
4. **回滚验收**
   - 旧二进制能打开新索引（额外列/新 kind 不崩）；
   - `memory_search` 的 text/tool 结果集与回滚前一致（抽样）；
   - `memory_read` 旧 ref 全绿；
   - `index-digest` 与回滚前快照一致（若未重建）。

---

## 8. 代码定位索引

| 主题 | 位置 |
|---|---|
| sidecar 表探测 / 行读取 / 严格行 | `src/recall/port/sqlite_v2_parts.rs:9-20,38-67,70-92,97-126` |
| part 分类 / tool 投影 / 注入谓词 | `src/recall/port/project.rs:10-18,35-46,56-101,104-133,135-163` |
| OpenCode unit 投影 / 缓冲 / 去重 | `src/recall/fulltext/build.rs:934-1004,2201-2263,2267-2292,2304-2408` |
| 向量子集 | `src/recall/fulltext/build.rs:756-758` |
| sidecar 读取 / 读回定位 / part 记录 | `src/recall/port/sqlite_v2.rs:113-213,215-240,304-322` |
| legacy 扫描的 `classify_part` | `src/recall/providers/opencode.rs:232-249` |
| 消息投影的 `visit_message` 调用点 | `src/providers/opencode.rs:479,526-541`（与上面的 `recall/providers` 是两个文件） |
| 读回严格行 / 上下文窗口 | `src/recall/read.rs:1068-1095,1126-1151` |
| ref 解析层：闭集键表 / pointer 校验 / locator 重建 | `src/recall/read.rs:3205-3400`（`parse_ref`/`parse_locator`）；`tests/recall_session_parts.rs:196-203` |
| Locator 结构 / 新增 `part_type` / `v2_part` | `src/recall/refs.rs:46-164` |
| recent 的 part 轮 | `src/recall/recent.rs:1088-1148` |
| 索引 schema / 窄表迁移 / 指纹 | `src/recall/fulltext/mod.rs:597-671,673-744,754-807` |
| 水位结构 | `src/recall/fulltext/mod.rs:1639-1686` |
| 索引版本 / 投影器版本 | `src/recall/fulltext/mod.rs:60,81-93,107-114` |
| 重建原因 / 全量 / 尾部 / 增量 | `src/recall/fulltext/build.rs:820-844,1278-1300,1378-1398,1401-1420` |
| coverage 块 / OpenCode 陈旧判定 | `src/recall/fulltext/coverage.rs:55-107,131-142` |
| `IndexMeta` / `kind_stats` / finalize | `src/recall/fulltext/mod.rs:452-495,519-590`；`build.rs:797-807` |
| 契约：warning / detail / kinds / roles | `src/recall/contract.rs:176-184,188-216,266-279` |
| 查询过滤 / 通道映射 | `src/recall/fulltext/query.rs:197-215,245-249` |
| 行读取 / locator 回退 | `src/recall/fulltext/row.rs:20-45,78-116` |
| `memory_search.kinds` 文档 | `src/recall/search.rs:529` |
| MCP kinds 枚举 | `src/mcp.rs:167` |
| `index` CLI | `src/bin/agent-memory.rs:1938-2021` |
| `index-health` CLI（新增） | 同文件，`index` 分支之后；只读打开索引，退出码 0/8/3 |
| `session export` / `session restore` CLI（新增） | 同文件，新 `session` 分支；导出只读，恢复只写 `--target` 副本 |
| 索引 digest oracle | `src/bin/agent-memory.rs:2022-2057` |
| 版本/退出码 | `src/bin/agent-memory.rs:59-67` |

---

## 9. 开放决策（附建议）

| # | 问题 | 本稿建议 | 仍未定 |
|---|---|---|---|
| 1 | reasoning 默认是否进检索 | **默认排除**，显式 `kinds:["reasoning"]` 才返回 | 若用户希望“搜代码时也能命中思考”，改为默认包含并把 reasoning 权重降级 |
| 2 | reasoning 索引体上限 | 20,000 字符（与 tool output 一致） | 若磁盘吃紧，降到 8,000；导出不受影响 |
| 3 | ordinal/type 放 `doc_keys` 还是新表 | **放 `doc_keys`**，写放大最小 | 若未来列超过 ~12 个，拆 `unit_meta` |
| 4 | `call_id` 放 locator 还是窄表 | **窄表**，保持 locator 坐标稳定、旧 tool ref 不变 | 若导出/关联需要更强坐标，再进 locator（会改 hit_id） |
| 5 | 新鲜度阈值 | **72h + established_days=3** | 若误报多，调 7d；若要求更早发现，调 24h |
| 6 | 告警落点 | **搜索 warning + coverage.kinds + index-health 三层** | 若消费者不接受新 warning 码，先只上 coverage + index-health |
| 7 | 会话导出是否走 MCP | **本期只 CLI** | 后续可加 `memory_session_export` 返回文件路径 |
| 8 | 恢复方式 | **副本三表直写 + 替换**，`session import` 仅作可移植格式 | 若坚持只用官方 import，需要接受 text 不可见 + 手动补 part |
| 9 | 是否保留已删会话（tombstone） | **不做**；要保留就启用 archive 源或用 `VACUUM INTO` | 若治理要求 AM 内可查已删会话，另立保留策略与搜索语义 |
| 10 | `index_reasoning` 配置 | 默认 true；允许关 | 关掉后 coverage 会把 reasoning 标 `disabled`，不告警 |

---

## 10. 验收清单（发布门禁）

- [ ] C1–C12（含 C8b、C11b）全绿；`tests/recall_session_parts.rs`、`recall_fulltext.rs`、`recall_read.rs`、`recall_contract.rs` 回归全绿。
- [ ] F1–F8 全绿；`index-health` 在真实索引上给出 `stale=[]`（回补后）并退出 0。
- [ ] B1–B8 全绿；开发机真实回补报告记录：回补前后 `kind` 行数/`MAX(ts)`/受影响会话数/索引体积/耗时/`vectors.rows_reused`。
- [ ] E1–E9 全绿；至少一次“导出 → 副本恢复 → `opencode session export` 比对”的端到端证据。
- [ ] `CONTRACT_VERSION=4`；`ALL_UNIT_KINDS`/`ALL_ROLES`/`SEARCH_WARNING_CODES`/MCP enum/关闭集测试同步。
- [ ] `index-digest` 幂等：按 B4 的口径，在 `VACUUM INTO` 快照/冻结夹具上两次重建相等；活源只断言旧行集合不变 + 允许新增。
- [ ] 独立 subagent 复审：重点查“旧 ref 是否仍可读”“默认搜索是否不变”“索引态导出是否诚实标注”“恢复是否只写副本”。
- [ ] §0.6 五条冻结项各有真实入口用例：part 身份/重复行、敏感内容四路径、源侧确认 vs 时间差提示、导出完整性/中断/快照、四态门禁与活库别名拒写。
- [ ] 同 ordinal 的 text/reasoning 可索引、读回、导出；tool 两 unit 只合成一个导出 part；旧四键 ref 读回通过。
- [ ] 旧二进制 + P0 前索引快照的默认搜索无 reasoning 泄漏（§0.6.2 回滚口径）。
- [ ] README 写明：AM 不是灾备；建议 `VACUUM INTO`；索引保留窗口；reasoning 默认不返回。
- [ ] 回滚演练：旧二进制打开新索引、抽样搜索/读回通过；`VACUUM INTO` 快照可替换。

---

**再次声明**：本阶段只写本文档；未改一行代码、未升版本、未装机、未重启、未写索引。文中的函数名、字段名、列名、命令名为设计提案，落地时以评审通过的契约为准。
