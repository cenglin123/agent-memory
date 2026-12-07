# 会话标题参与全文检索（AM-TITLE-SEARCH-20261206）

六行摘要：

1. 新增 `session_titles`（FTS5，**每会话一行**）作为会话标题索引，`units.title` 保留为展示副本；`INDEX_SCHEMA_VERSION` 3 → 4，旧索引按既有机制整源重建。
2. 查询拆两个通道：正文（`units` 的三个正文列；同一正文语料、同一命中行下 BM25 与改前一致）+ 标签（`session_titles`，命中后按会话取一条代表条目）。
3. 标题**不**放进 `units` 行：FTS5 `bm25()` 用整行 token 数做长度归一，标题列会按标题长度稀释正文分值——实测把 `s-main`/`s-worker` 的正文顺序反转，且把标题权重设成 0 也无法避免。
4. 时间序先把正文与标签候选合并再切页；标签通道没有固定会话上限，返回全部合格会话，页由 `limit`/`offset` 在合并后切一次。Hybrid 的正文候选先进入词法列表，但 RRF 仍可能被语义 rank 反超，文档按实际行为表述。
5. 短于 trigram 最小长度的词由窄表 `sessions`（每会话一行）回答；Claude `ai-title`、WorkBuddy AI 标题、Codex 线程标题、DSH `session/title`、Hermes `sessions.title` 成为会话标签。标题记录即使不产生 unit 也会刷新标签；无变化轮次不写索引。
6. 审计返工见 §7：B1 标题持久化、B2 限额与披露、B3 时间页、B4 原子迁移，均带可证伪回归用例。

## 1. 设计与改动面

| 位置 | 改动 |
|---|---|
| `src/recall/fulltext/mod.rs` | 新表 `session_titles(title_text, session_id, title)`；`INDEX_SCHEMA_VERSION = 4`；`TITLE_TABLE` / `TITLE_TABLE_BM25` / `BODY_CHANNELS` / `column_expression`；`KNOWN_TABLES` 加表；Claude/WorkBuddy/Codex projector 版本升级；迁移单事务 + `migration_state=half_migrated` |
| `src/recall/fulltext/build.rs` | Writer 维护 `sessions`（每会话一行标签）；`refresh_session_labels` 在 unit 无变化时也持久化观察到的标题；finalize 时把 `session_titles` 同步成 `sessions` 的纯函数（内容相同则不写）；`units` 写回 20 列原布局 |
| `src/recall/fulltext/query.rs` | 正文通道（列过滤 + `bm25(units)`）；`title_channel()`（`session_titles` rank 序 → 代表条目）；`session_label_channel()`（短词走 `sessions`）；`RepFilters` / `representative_unit`（过滤器作用于代表条目）；`detail.exact.title_*` |
| `src/recall/fulltext/hybrid.rs` | 词法分支只匹配 `units`；`title_branch()` 的标签候选接在正文候选之后（RRF 排名更靠后）；门槛按候选来源取覆盖证据；`detail.hybrid.title_candidates` |
| `src/recall/fulltext/fallback.rs` | archive-fallback 复用同一标签维护 |
| `src/recall/search.rs` | 长/短词 fallback 在所有索引状态（缺失/损坏/完好）先过滤扫描命中，再并入标签结果（`merge_title_hits`）；短词拒绝用 `short_terms_unfiltered`，长词用 `long_terms_unfiltered`；`partial`/`truncated` 与 `sources_incomplete` 不变 |
| `src/recall/providers/*` | 宿主标题 → 会话标签（Claude `ai-title`、WorkBuddy、Codex `load_titles`、Hermes、DSH） |
| `src/recall/fulltext/digest.rs` | 等价性摘要包含 `session_titles` |
| `docs/recall.md` / `docs/CHANGELOG.md` | 机制、披露键与重建要求 |

关键不变量：

- **展示与检索分离**：`units.title` 永远原样返回；`session_titles.title_text` 只参与标签 `MATCH`。
- **一条会话一条代表**：标签表本身就是每会话一行；代表条目 = 满足请求过滤器的会话 unit（默认最新），由 `doc_keys` 窄表选出，ref 与正文命中同构。
- **正文窗口隔离**：正文 `MATCH` 看不到标签表，标签扫描有自己的结果上限，300 个同标题 unit 不会把正文命中挤出 `CANDIDATE_WINDOW` / `HYBRID_BRANCH_WINDOW`。
- **正文评分不变（限定条件）**：`units` 回到 20 列，同一正文语料、同一命中行下 `bm25(units)` 与改前一致；回归测试用“同正文不同标题长度”锁死这一点。不同正文语料之间不比较分值。

## 2. 实测排名对比

夹具：`tests/recall_fulltext.rs` 的 `build_title_fixture`（OpenCode，3 会话）：
`s-body` 正文含 `zebrakey`、标签无关；`s-title` 标签含 `zebrakey`、30 个 unit 正文都不含；`s-both` 标签与正文都含。

| 查询 / 顺序 | 改前（schema 3，标签不可检索） | 改后（schema 4） |
|---|---|---|
| `zebrakey`，`order=newest` | `s-both`、`s-body`（2 条） | `s-both`、`s-title`、`s-body`（3 条，标签 1 条） |
| `zebrakey`，`order=relevance` | `s-both`、`s-body` | `s-body` −1.7617、`s-both` −1.6927（正文），`s-title`（标签表自身 bm25，排在最后） |

读数说明：

- 正文两行分值与改前一致（同一 `bm25(units)`），标签命中排在所有正文命中之后；标签分值是另一张表的 bm25，**不与正文分值比较**，排序不依赖它。
- 改前的“标签不可检索”是实测：`an_index_from_the_previous_layout_is_stale_and_rebuilt` 把索引 `schema_version` 改回 3，查询报 `INDEX_STALE`（`detail.exact.cause = "index_schema_version"`）并回落扫描，`s-title` 不在结果里；重建后恢复。
- **为什么不用列权重**：先行实现把 `title_text` 放进 `units` 并给权重 0.25，`hybrid_applies_filters_before_semantic_candidates` 立即失败——正文没有任何变化，名次却因标题长短反转。用 Python 复现同一 FTS5 计算：20 列时 `s-worker`（短标签）−1.1399e-6 优于 `s-main`（长标签）−8.9069e-7；加了 `title_text` 列后变成 `s-main` −1.0386e-6 优于 `s-worker` −9.6414e-7，把标题权重设成 `0.0` 结果不变。原因是 FTS5 bm25 的行级长度归一算整行 token 数。于是改表结构，而不是调权重。
- `newest`/`oldest` 下两类命中共用同一时间序（契约不变）；只有 `relevance` 与 hybrid 词法序体现“正文在前”的通道优先级。短词 fallback 同理：标签命中并入扫描结果后按请求顺序排列，`relevance` 时接在扫描命中之后。

## 3. 测试矩阵

`tests/recall_fulltext.rs`（exact 侧，与既有套件同文件）：

| 测试 | 断言 |
|---|---|
| `exact_finds_a_session_by_its_title_without_flooding_it` | 仅标签含词可命中；30 unit 只出 1 条；`title_sessions_scanned=2 / title_sessions=2 / title_hits=1`；snippet 取正文 |
| `a_title_only_hit_reads_back_through_memory_read` | 标签命中的 ref 回读正文，标签不进入可读文本 |
| `relevance_ranks_body_matches_above_a_label_match` | `relevance` 下正文在标签之前；每条 `score_kind=bm25`、分值为负 |
| `a_body_score_does_not_depend_on_its_session_title_length` | 同正文、不同标题长度的两个会话分毫不差（锁死 bm25 稀释回归） |
| `title_matches_respect_group_by_session_and_never_repeat_a_session` | `group_by_session` 每会话一行（含标签会话，`session_hits=1`），正文会话不重复 |
| `an_index_from_the_previous_layout_is_stale_and_rebuilt` | 旧布局报 `index_schema_version` 且扫不到标签；`index` 重建 `reason=index_schema_changed` 后恢复 |

`tests/recall_title.rs`（逐源 + 泛洪 + 短词）：

| 测试 | 断言 |
|---|---|
| `opencode_title_only_hit_reads_back_and_short_name_is_found` | 长标签走 `session_titles`；2 字词走 `sessions` 窄表；两者都回读正文；`detail.exact.title_hits` 披露 |
| `codex_thread_title_is_searchable` | 线程标题（state db / session_index）成为标签 |
| `claude_ai_title_record_is_searchable` | `ai-title` 记录成为会话标签且不作为正文行 |
| `dsh_session_title_event_is_searchable` | `session/title` 事件成为标签 |
| `workbuddy_ai_title_record_is_searchable` | AI 标题记录成为标签 |
| `hermes_session_title_is_searchable` | `sessions.title` 成为标签 |
| `a_repeated_title_does_not_flood_the_page` | 300 个同标题 unit → 1 条；正文命中仍在页内；页长仍受 `limit` 约束 |
| `codex_thread_title_change_reaches_an_unchanged_rollout` | rollout 不变、外部线程标题改 → `labels_changed=1`、新标题命中、旧标题消失；再跑一轮 `unchanged` |
| `claude_title_only_append_reaches_the_label_index` | 只追加 `ai-title`（无 unit）→ 新标题命中、旧标题消失 |
| `workbuddy_title_only_append_reaches_the_label_index` | 只追加 AI 标题（无 unit）→ 新标题命中、旧标题消失 |
| `a_late_valid_label_is_not_lost_to_a_raw_scan_limit` | 2001 个标签、前 2000 个被 `since` 过滤掉，第 2001 个唯一合格 → 必须命中 |
| `short_label_channel_returns_every_qualified_session` | 51 个短词标签 → exact/hybrid 都返回 51 条，无固定 50 上限 |
| `title_channel_has_no_fixed_fifty_session_ceiling` | 60 会话同标签；`newest/oldest limit=1` 都取全局端点 `s-59`；`offset=50` 取到 10 条 |
| `relevance_keeps_title_only_sessions_behind_fifty_body_hits` | 50 正文 + 10 标题独有 + `relevance limit=100` → 60 条 |
| `short_role_filter_keeps_a_qualified_title_representative` | 标题+正文双命中 + `roles:["user"]` → 保留 1 条标题代表；`assistant` → 0 |
| `short_filters_apply_when_the_index_is_missing_or_corrupt` | 缺失/损坏索引 × 短词 × `since`/`roles`：合规源记录保留、违规排除；标签表损坏仍披露 `title_query_failed` |
| `short_filter_does_not_downgrade_a_partial_scan` | 短词 + `roles` 过滤后 `status=partial` 不变，`sources_incomplete` 保留 |
| `long_term_fallback_honours_filters_when_the_index_is_missing` | 缺失索引 × 长词 × `since`/`roles`/`kinds`/`session_kinds`：违规 0 条、合规命中保留 |
| `long_term_fallback_honours_filters_when_the_label_index_is_corrupt` | 损坏标签表同样按源记录核验并保留合规命中 |
| `long_term_filter_does_not_downgrade_a_partial_scan` | 长词 + `roles` 过滤后 `partial`/`sources_incomplete` 不变 |
| `fallback_filters_keep_compliant_source_records` | 完好/缺失/损坏 × 长短词 × 第 1/64/65 条 × roles/kinds/session_kinds/since 正反矩阵：合规保留、违规排除 |
| `scan_metadata_reads_real_message_role` | V1/legacy 读取父消息 `role`；缺失索引时 user 0、assistant 1，不得默认 user |
| `scan_metadata_marks_tool_channels_and_titleless_session_kind` | V2 工具 input/output 分别为 `tool_input`/`tool_output`；title=NULL 顶层会话为 `interactive`；索引与回退结论一致 |
| `newest_page_keeps_a_newer_title_only_session` | `newest limit=1` 返回标题独有且最新的会话 |
| `oldest_page_keeps_an_older_title_only_session` | `oldest limit=1` 返回标题独有且最旧的会话 |
| `a_v3_index_is_not_healthy_and_rebuilds_explicitly` | `index-health` 报 `schema_stale`，查询报 `index_schema_version`，重建恢复 |
| `a_half_migrated_index_is_reported_and_recovers` | `schema_half_migrated` + `index_schema_half_migrated`，重建恢复 |

单元测试（`src/recall/fulltext/mod.rs`）：`the_label_index_is_its_own_table_and_units_carry_no_label_terms` 把 `units` 钉在 20 列（无 `title_text`）、`session_titles` 钉在 3 列，并断言 `bm25(session_titles, …)` 的权重个数与列数一致；`layout_migration_rolls_back_when_interrupted_after_a_drop` 在第一次 `DROP` 后注入中断，断言事务回滚、版本号与表都还在。

## 4. 迁移与重建

- **需要重建**：`INDEX_SCHEMA_VERSION = 4`。FTS5 表不能原地加列，`migrate_layout` 在写打开时丢弃旧表（含新增的 `session_titles`），`open_for_query` 对旧文件返回 `IndexState::Stale("index_schema_version")`；`rebuild_reason` 返回 `index_schema_changed`。
- **原子迁移**：DROP 与 `meta(schema_version=4, migration_state=half_migrated)` 在同一事务提交；提交前中断 → 旧文件原样、下次重试；提交后中断 → 查询 `index_schema_half_migrated`、`index-health` `schema_half_migrated`，下一次 `index` 清理并重建后清除标记。v3 索引不再被 `index-health` 判健康（`schema_stale`）。
- **谁触发**：`agent-memory index`（含 `--rebuild`、计划任务每 30 分钟一轮、`-BuildIndex` 首装）。重建前查询显式降级：`status=degraded` + `INDEX_STALE`，`detail.exact.cause = "index_schema_version"`，扫描能回答正文但回答不了标签。
- **预计耗时**：等于该源一次普通全量构建（与 `--rebuild` 同工作量，且只发生一次，不与语料增长叠加）；计划任务通常下一轮完成，无需人工介入。构建耗时随该源行数线性增长，可用 `agent-memory index --source <id> --rebuild` 观察 `duration_ms`。
- **projector 版本**：Claude Code、WorkBuddy、Codex 的标签投影变化各自升级（只让该源重建），其余源只受 `INDEX_SCHEMA_VERSION` 影响。
- **回滚**：旧二进制打开新索引会因 `schema_version` 不匹配丢弃并按自身布局重建（既有降级语义），不会误读新表。

## 5. 风险与边界

1. **bm25 行级长度归一**：这是本次改表结构的直接原因；`units` 不带标签，同一正文语料、同一命中行下正文评分与改前一致，并由回归测试锁死。若将来有人把标签加回 `units`，该测试会立刻失败。
2. **代表条目是会话级选择**：标签命中的 `timestamp`/`snippet` 来自代表 unit（默认该会话最新一条），不是“标题时间”；同一会话只出一条，宁可少而准，不铺满页面。
3. **代表条目受过滤器约束**：`since`/`until`/`roles`/`kinds`/`session_kinds` 在选代表条目时生效（`doc_keys` 分页 + 载入后校验，直到找到合格 unit）；一个会话若所有 unit 都不满足过滤器则该命中缺失，这是有意为之。
4. **短词通道成本**：`sessions` 每会话一行，扫描是 O(会话数)；代表条目按过滤器分页挑一条，没有固定 64 行截断，第 65 条才合格的 `user` 也能命中。
5. **标签来源差异**：宿主没有标题时标签回落为 session id；这类会话不写标签行（与 `sessions` 的既有规则一致），只能按正文命中。
6. **每轮写入**：`session_titles` 在 finalize 时由 `sessions` 同步；两张小表内容相同则不写，因此“无变化轮次不写索引”的既有性质保留（只多一次 O(会话数) 的读取）。
7. **无固定会话上限**：标签通道返回全部合格会话，页由 `limit`/`offset` 在合并后切；`title_sessions_clipped`/`title_scan_clipped` 当前不会出现，保留给未来显式上限。
8. **本机 live 索引未动**：本任务只改代码与文档，未重建、未发布、未装机；重建留在装机批次。

## 6. 验证记录

- `cargo test --offline --test recall_fulltext --test recall_title --test recall_hybrid`：`recall_fulltext` 31 passed（1 ignored 为 200k 行性能用例）、`recall_hybrid` 21 passed、`recall_title` 23 passed。
- `cargo test --offline --test regression_matrix`：45 passed（增量索引与重建的等价性、滚动切片窗口、标签表 `session_titles` 的摘要一致）。
- 全量 `cargo test --offline --tests --no-fail-fast`：所有测试目标 `ok`，0 failed、0 error（`recall_title` 23、`recall_fulltext` 31、`recall_hybrid` 21、`regression_matrix` 45）。
- `cargo clippy --offline --all-targets`：EXIT=0（仅基线已有的 `GetFileInformationByHandle` 重复声明与 `hermes.rs` 未用 import 等 warning，无 error）。
- 真实 CLI（合成 OpenCode 夹具，脱敏）：
  - 长词 `欧阳慕白` / `order=newest`：`s-new`、`s-body`、`s-long`；`title_hits=2`。
  - 短词 `苏黎` / exact：`s-short`，`status=ok`，`detail.exact.mode=scan_fallback`、`title_hits=1`。
  - 短词 `苏黎` / hybrid：`s-short`，`detail.hybrid.title_candidates=1`、`title_candidates` 披露。
  - 长词 `newest limit=1`：`s-new`（标题独有且最新）；`oldest limit=1`：`s-long`（标题独有且最旧）。
  - 对长词命中的 `memory_read`：`ok=true`，回读正文 `普通正文，不含标题中的名字。`。
- 文档门禁 `python scripts/check_all.py --quiet`：EXIT=0（CHANGELOG、行数、记忆、死链）。
- 说明：验证在 `0a4215e` 之上的独立 worktree 完成，避免主工作树里另一条未提交工作流（call-surface / source-noise）污染编译面。

## 7. 审计返工（B1–B4）

审计结论为 FAIL，本条逐条对应修复与回归。

### B1 标题持久化缺口

- 修复：新增 `refresh_session_labels`，在每个 JSONL 构建轮次结束后把本轮观察到的标签映射写回 `sessions`，与 unit 是否新增无关。Codex 从 `session_index.jsonl`/state db 读取标题后立即刷新；Claude `ai-title`、WorkBuddy AI 标题即使只追加一行、不产生 unit，也会被扫描到并刷新。比较现有 `sessions` 后只在真实变化时写，未变化轮次仍然零写。
- 披露：`BuildReport.status` 在 `labels_changed > 0` 时为 `updated`，`detail.labels_changed` 给出条数。
- 回归：`codex_thread_title_change_reaches_an_unchanged_rollout`（rollout 不变）、`claude_title_only_append_reaches_the_label_index`、`workbuddy_title_only_append_reaches_the_label_index`；每例都断言新标题命中、旧标题消失，Codex 例还断言下一轮 `unchanged`。

### B2 限额静默漏召回

- 修复：`title_channel` 去掉 `LIMIT 2000` 与 `TITLE_SESSION_LIMIT=50`，扫描全部匹配标签；先做短词校验、再做代表条目过滤，返回全部合格会话。短词 `session_label_channel` 同样返回全部合格 `sessions` 行。页由 `limit`/`offset` 在正文与标签合并后切。
- 披露：exact 索引路径写 `title_sessions_scanned` / `title_sessions` / `title_hits`；短词 exact 走 `FallbackReason` 携带同名键；hybrid 的 `title_branch` 同时覆盖长词与短词。无固定上限时 `title_sessions_clipped`/`title_scan_clipped` 不出现。
- 回归：`a_late_valid_label_is_not_lost_to_a_raw_scan_limit`（2001 个标签，前 2000 个被 `since` 过滤，第 2001 个唯一合格必须命中）；`short_label_channel_returns_every_qualified_session`（51 个短词标签全部返回）；`title_channel_has_no_fixed_fifty_session_ceiling`（60 会话，`newest/oldest limit=1` 取全局端点，`offset=50` 可取第 51+）；`relevance_keeps_title_only_sessions_behind_fifty_body_hits`（50 正文 + 10 标题独有 → 60 条）。

### B3 时间序丢最新/最旧标题独有会话

- 修复：正文候选不再先填满 `needed` 再追加标签；标签通道先返回全部合格会话，正文与标签再合并、按 `newest`/`oldest` 排序并截断到 `needed`。因此时间端点是全量合格候选的端点，`offset` 也能翻过任意数量的标签会话。
- 回归：`newest_page_keeps_a_newer_title_only_session`、`oldest_page_keeps_an_older_title_only_session`；新增 `title_channel_has_no_fixed_fifty_session_ceiling`（60 会话同标签，`newest/oldest limit=1` 都断言 `s-59`，`offset=50` 取 10 条）、`relevance_keeps_title_only_sessions_behind_fifty_body_hits`（50 正文 + 10 标题独有 → 60 条）。

### B4 v3→v4 半迁移

- 修复：`migrate_layout_inner` 把全部 `DROP` 与
  `meta(schema_version=4, migration_state=half_migrated)` 写入放在同一事务；提交前中断回滚旧文件，提交后中断留下可解释的 half 标记。`open_for_query` 对 half 标记返回 `index_schema_half_migrated`；`index_state`/`index-health` 对 v3 返回 `schema_stale`、对 half 返回 `schema_half_migrated`（exit 8 + rebuild hint），不再把查询会拒绝的 v3 判健康。下一次 `index` 清理并重建后，`IndexMeta::store` 重写 meta 清除标记。
- 回归：单元 `layout_migration_rolls_back_when_interrupted_after_a_drop`（第一次 DROP 后中断，断言回滚）；集成 `a_v3_index_is_not_healthy_and_rebuilds_explicitly`、`a_half_migrated_index_is_reported_and_recovers`。

### B5/P4 长/短词回退绕过过滤条件

- 修复：`run_source_inner` 在**所有索引状态**（完好、`INDEX_MISSING`、`INDEX_CORRUPT`/`title_query_failed`）对长词与短词 fallback 都调用 `apply_short_term_filters`，并且先过滤扫描命中、再 `merge_title_hits`。`since`/`until` 用每条命中的 `sort_time` 按来源单位（会话毫秒、设备秒）过滤，被过滤条数写入 `detail.exact.filtered_out`。`roles`/`kinds`/`session_kinds` 优先按 `SourceHit.scan_meta`（源记录里的 role/kind/session_kind）核验：合规保留、违规排除；只有既无源记录元数据、也无标题代表条目时才拒绝，短词报 `short_terms_unfiltered`、长词报 `long_terms_unfiltered`，并附改写提示。Hermes 的扫描器自行应用过滤，不重复拒绝。
- 覆盖状态：过滤只会把 `ok`/`empty` 变成 `degraded`/`empty`；`partial`/`truncated` 与 `sources_incomplete` 保持不变。
- 区分：标签表损坏仍是 `title_query_failed`；确实无法核验的命中按查询长度分开披露，不混用。
- 回归：`fallback_filters_keep_compliant_source_records`（完好/缺失/损坏 × 长短词 × 第 1/64/65 条 × roles/kinds/session_kinds/since 正反矩阵）、短/长词各自的缺失/损坏索引用例、`long_term_filter_does_not_downgrade_a_partial_scan`。

### R4-B1 Hybrid 跨源翻页

- 修复：`hybrid::search` 不再在源内 `skip(offset)`；源内返回 `offset+limit+1` 的前缀，`offset` 只在最终跨源合并层应用一次。`next_offset` 连续翻页与一次取 `limit+offset` 的顺序、内容一致。
- 回归：`hybrid_cross_source_pagination_uses_the_offset_once`（双源）、`hybrid_single_source_pagination_uses_the_offset_once`（单源）。

### R4-B2 auto 的时间序

- 修复：跨源时间排序不再只看请求字面 `mode == exact`；当所有源实际 `resolved_mode == "exact"` 时（含 `auto` 解析成 exact），同样按 `newest`/`oldest` 全局排序。
- 回归：`auto_time_order_uses_each_source_effective_mode`（`auto`/`exact` × `newest`/`oldest` × 正反 `source_order`）。

### F 文档与实现对齐

- `title-search.md` 摘要删除“所有通道都披露 `title_sessions_clipped`”的过时承诺；当前实现没有固定 50 会话上限，`title_sessions_clipped`/`title_scan_clipped` 在 >50 会话时也不会出现。
- 保留可证伪断言：`short_label_channel_returns_every_qualified_session` 在 51 个短词标签时断言 exact/hybrid 都返回 51 条，且 `title_sessions_clipped`、`title_scan_clipped` 均缺席；若字段悄悄回来，测试会红。

### R5-D1 空源不得改变全局时间序

- 修复：全局时间排序只看**有命中的源**的实际 `resolved_mode`；健康空源（无命中）不再把 `auto` 拉回轮询顺序。未知/错误源不参与排序，但仍保留在 `source_status`/`errors`。
- 回归：`healthy_empty_sources_do_not_defeat_auto_time_order`（2 exact + 1 空 KB × newest/oldest × 正反源序 × auto/exact）、`empty_and_unknown_sources_keep_global_order_and_status`。

### R5-D2 标题代表条目的角色分页

- 修复：`representative_unit` 不再 `LIMIT 64` 后筛角色/session kind；改为每批 64 行继续分页，直到找到满足 `roles`/`session_kinds` 的 unit 或会话耗尽。第 65 条才合格的 `user` 仍能命中；`kinds` 仍在 SQL 中先过滤。
- 回归：`title_role_filter_reaches_a_representative_past_sixty_four`（长标题，exact/auto/hybrid）、`two_character_title_role_filter_reaches_a_representative_past_sixty_four`、`title_kind_filter_reaches_a_representative_past_sixty_four`。

### R8 扫描元数据真实性

- V1/legacy 读取父消息的真实 `role`；缺失 role 标记为不可核验，不再默认 `user`；V2 `type=''` 按索引的 `system` 规则处理。
- OpenCode 工具 part 按真实通道拆为 `tool_input`/`tool_output`，`tool_input` 角色 assistant、`tool_output` 角色 tool；会话 kind 复用 `opencode_session_kind`，title=NULL 顶层为 `interactive`。
- 扫描通过 `session_part` 读取与索引相同的侧表工具记录（助手 `content:[]` 时）。
- 回归：`scan_metadata_reads_real_message_role`、`scan_metadata_marks_tool_channels_and_titleless_session_kind`、`scan_unknown_role_is_disclosed_not_defaulted`、`scan_v2_empty_message_type_matches_index_system_role`、`fallback_text_only_scope_ignores_side_table_tools`。

### R9 回退=仅正文

- 架构决策：回退（`scan_fallback`）不再复刻索引的工具/思考投影，只扫描正文（内联 `content` 的 `type:"text"` 与 `/text`）。`reasoning` 与 `session_part` 工具行在回退中不读取、不参与检索、不占预算。
- 披露：`detail.exact`/`detail.hybrid` 携带 `mode="scan_fallback"`、`fallback_scope="text_only"`、`fallback_reason`（`INDEX_MISSING|INDEX_STALE|INDEX_CORRUPT`）和可执行的索引提示；`source_status` 保持 `degraded`，不影响既有 `partial` 语义。
- `memory_read` 的上下文档位只在正文段落间取邻居，工具行不当作段落；`context_after/context_before` 不会把工具内容带进正文窗口。
- 回归：`fallback_read_context_skips_tool_lines`（正文/工具/正文三段，`context_after:1` 返回第二段正文）、`fallback_budget_ignores_large_reasoning`（34 MB reasoning + 小正文仍命中且无 `budget`）、`fallback_text_only_scope_ignores_side_table_tools`（侧表工具只在索引命中，回退 0 条并披露 `text_only`）。

### 建议项

- 非 ASCII 大小写：trigram 与短词校验只折叠 ASCII；已在 `docs/recall.md` 与本文写明限制（`Éx` 不匹配 `éx`）。
- 短词错误吞掉：`session_label_channel` 错误现在返回 `INDEX_CORRUPT` fallback（`title_query_failed`），不再变成空标题结果。
- Hybrid 正文优先：文档改为“正文候选先进入词法列表，但 RRF 仍可能与语义 rank 融合后反超”，不再声称结构性保证。
- “逐字节一致”措辞：收窄为“同一正文语料、同一命中行下正文 BM25 不变”。
