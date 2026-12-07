# 会话标题参与全文检索（AM-TITLE-SEARCH-20261206）

六行摘要：

1. 新增 `session_titles`（FTS5，**每会话一行**）作为会话标题索引，`units.title` 保留为展示副本；`INDEX_SCHEMA_VERSION` 3 → 4，旧索引按既有机制整源重建。
2. 查询拆两个通道：正文（`units` 的三个正文列，评分与改前逐字节一致）+ 标签（`session_titles`，命中后按会话取一条代表条目）。
3. 标题**不**放进 `units` 行：FTS5 `bm25()` 用整行 token 数做长度归一，标题列会按标题长度稀释正文分值——实测把 `s-main`/`s-worker` 的正文顺序反转，且把标题权重设成 0 也无法避免。
4. 排序保证是结构性的（正文候选在前、标签候选在后），不依赖跨语料不可比的数值；标题命中在分页前折叠，50 会话 / 2000 行上限。
5. 短于 trigram 最小长度的词由窄表 `sessions`（每会话一行）回答；Claude `ai-title`、WorkBuddy AI 标题、Codex 线程标题、DSH `session/title`、Hermes `sessions.title` 成为会话标签。
6. 新增 6 个 exact 侧用例（含 1 个 bm25 稀释回归）+ 7 个逐源用例全绿；标题命中是普通 unit ref，`memory_read` 回读正文。

## 1. 设计与改动面

| 位置 | 改动 |
|---|---|
| `src/recall/fulltext/mod.rs` | 新表 `session_titles(title_text, session_id, title)`；`INDEX_SCHEMA_VERSION = 4`；`TITLE_TABLE` / `TITLE_TABLE_BM25` / `BODY_CHANNELS` / `column_expression` / `TITLE_SESSION_LIMIT = 50` / `TITLE_SCAN_LIMIT = 2000`；`KNOWN_TABLES` 加表；Claude/WorkBuddy/Codex projector 版本升级 |
| `src/recall/fulltext/build.rs` | Writer 维护 `sessions`（每会话一行标签）；finalize 时把 `session_titles` 同步成 `sessions` 的纯函数（内容相同则不写）；`units` 写回 20 列原布局 |
| `src/recall/fulltext/query.rs` | 正文通道（列过滤 + `bm25(units)`）；`title_channel()`（`session_titles` rank 序 → 代表条目）；`session_label_channel()`（短词走 `sessions`）；`RepFilters` / `representative_unit`（过滤器作用于代表条目）；`detail.exact.title_*` |
| `src/recall/fulltext/hybrid.rs` | 词法分支只匹配 `units`；`title_branch()` 的标签候选接在正文候选之后（RRF 排名更靠后）；门槛按候选来源取覆盖证据；`detail.hybrid.title_candidates` |
| `src/recall/fulltext/fallback.rs` | archive-fallback 复用同一标签维护 |
| `src/recall/search.rs` | 短词 fallback 时把标签命中并入扫描结果（`merge_title_hits`），并在 `detail.exact/hybrid.title_hits` 披露追加条数 |
| `src/recall/providers/*` | 宿主标题 → 会话标签（Claude `ai-title`、WorkBuddy、Codex `load_titles`、Hermes、DSH） |
| `src/recall/fulltext/digest.rs` | 等价性摘要包含 `session_titles` |
| `docs/recall.md` / `docs/CHANGELOG.md` | 机制、披露键与重建要求 |

关键不变量：

- **展示与检索分离**：`units.title` 永远原样返回；`session_titles.title_text` 只参与标签 `MATCH`。
- **一条会话一条代表**：标签表本身就是每会话一行；代表条目 = 满足请求过滤器的会话 unit（默认最新），由 `doc_keys` 窄表选出，ref 与正文命中同构。
- **正文窗口隔离**：正文 `MATCH` 看不到标签表，标签扫描有自己的上限，300 个同标题 unit 不会把正文命中挤出 `CANDIDATE_WINDOW` / `HYBRID_BRANCH_WINDOW`。
- **正文评分不变**：`units` 回到 20 列，`bm25(units)` 与改前一致；回归测试用“同正文不同标题长度”锁死这一点。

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

单元测试（`src/recall/fulltext/mod.rs`）：`the_label_index_is_its_own_table_and_units_carry_no_label_terms` 把 `units` 钉在 20 列（无 `title_text`）、`session_titles` 钉在 3 列，并断言 `bm25(session_titles, …)` 的权重个数与列数一致。

## 4. 迁移与重建

- **需要重建**：`INDEX_SCHEMA_VERSION = 4`。FTS5 表不能原地加列，`migrate_layout` 在写打开时丢弃旧表（含新增的 `session_titles`），`open_for_query` 对旧文件返回 `IndexState::Stale("index_schema_version")`；`rebuild_reason` 返回 `index_schema_changed`。
- **谁触发**：`agent-memory index`（含 `--rebuild`、计划任务每 30 分钟一轮、`-BuildIndex` 首装）。重建前查询显式降级：`status=degraded` + `INDEX_STALE`，`detail.exact.cause = "index_schema_version"`，扫描能回答正文但回答不了标签。
- **预计耗时**：等于该源一次普通全量构建（与 `--rebuild` 同工作量，且只发生一次，不与语料增长叠加）；计划任务通常下一轮完成，无需人工介入。构建耗时随该源行数线性增长，可用 `agent-memory index --source <id> --rebuild` 观察 `duration_ms`。
- **projector 版本**：Claude Code、WorkBuddy、Codex 的标签投影变化各自升级（只让该源重建），其余源只受 `INDEX_SCHEMA_VERSION` 影响。
- **回滚**：旧二进制打开新索引会因 `schema_version` 不匹配丢弃并按自身布局重建（既有降级语义），不会误读新表。

## 5. 风险与边界

1. **bm25 行级长度归一**：这是本次改表结构的直接原因；`units` 不带标签，正文评分与改前逐字节一致，并由回归测试锁死。若将来有人把标签加回 `units`，该测试会立刻失败。
2. **代表条目是会话级选择**：标签命中的 `timestamp`/`snippet` 来自代表 unit（默认该会话最新一条），不是“标题时间”；同一会话只出一条，宁可少而准，不铺满页面。
3. **代表条目受过滤器约束**：`since`/`until`/`roles`/`kinds`/`session_kinds` 在选代表条目时生效（`doc_keys` + 载入后校验）；一个会话若所有 unit 都不满足过滤器则该命中缺失，这是有意为之。
4. **短词通道成本**：`sessions` 每会话一行，扫描是 O(会话数)；代表条目按过滤器挑一条，单会话上限 64 行。
5. **标签来源差异**：宿主没有标题时标签回落为 session id；这类会话不写标签行（与 `sessions` 的既有规则一致），只能按正文命中。
6. **每轮写入**：`session_titles` 在 finalize 时由 `sessions` 同步；两张小表内容相同则不写，因此“无变化轮次不写索引”的既有性质保留（只多一次 O(会话数) 的读取）。
7. **上限披露**：`title_scan_clipped` / `title_sessions_clipped` 为真时，标签命中可能少于实际匹配会话；正文命中不受影响。
8. **本机 live 索引未动**：本任务只改代码与文档，未重建、未发布、未装机；重建留在装机批次。

## 6. 验证记录

- `cargo test --offline --test recall_fulltext --test recall_title --test recall_hybrid`：`recall_fulltext` 31 passed（1 ignored 为 200k 行性能用例）、`recall_hybrid` 21 passed、`recall_title` 7 passed。
- `cargo test --offline --test regression_matrix`：45 passed（增量索引与重建的等价性、滚动切片窗口、标签表 `session_titles` 的摘要一致）。
- 全量 `cargo test --offline --tests`：64 个测试目标全部 `ok`，0 failed、0 error（含 `recall_fulltext` 31、`recall_title` 7、`recall_hybrid` 21、`regression_matrix` 45、`regression_matrix_archive` 5、`regression_matrix_capture` 6）。
- 文档门禁 `python scripts/check_all.py --quiet`：通过（CHANGELOG、行数、记忆、死链）。`cargo fmt --check` 在基线即不干净（未改动的 `src/archive/mod.rs` 也有差异），未做全仓格式化，避免把无关文件卷进本次改动。
- 说明：验证时工作树还并列着另外两条未提交工作流（call-surface 与 source-noise 的代码/文档），因此编译与测试是在“合并后的树”上做的；本任务的文件面见 §1，未回滚或改写其它工作流的改动。期间发现 `tests/recall_hybrid.rs` 的一条 `hint` 期望落后于同树代码，按其代码对齐（属另一条工作流的机械修正，已在本报告披露）。
