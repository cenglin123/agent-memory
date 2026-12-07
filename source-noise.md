# AM-SOURCE-NOISE-20261206 — `KB_TIMEOUT` / `BUDGET_BYTES` 噪音诊断

只读复现 + 语义收敛。默认值（18 s KB 硬超时、20 s 源时间预算、32 MiB 源字节预算）
全部保持不变；未升产品版本、未发布、未装机。下文复现数据来自已安装的 0.3.1
（`<user-home>\.agent-memory\bin\agent-memory.exe`），源码改动尚未安装。

## 1. 复现数据（本机实测）

### 1.1 `kb` / `KB_TIMEOUT`

`memory_search` 只查 `kb`，同一查询 `memory_search 预算`：

| 次序 | 用时 | 结果 |
|---|---|---|
| 第 1 次（冷） | 18 331 ms | `truncated` / `KB_TIMEOUT`，`detail.budget.elapsed_ms=18014`，`errors[]` 一条 `KB_TIMEOUT`，exit 4 |
| 第 2 次（热） | 5 912 ms | 返回 3 条命中；`partial` / `CONTENT_UNRESOLVED`（15 条 chunk 无法唯一定位），无超时，exit 10 |

不限源（线上 0.3.1 二进制，`limit=3`）：

| 用时 | `kb` 状态 | `errors[]` |
|---|---|---|
| 21 490 ms | `truncated` / `KB_TIMEOUT` | 2 条：`KEY_MISSING`（`opencode_instr`，与本次无关）+ `KB_TIMEOUT` |

全源并发扫描会同时读 OpenCode/Codex/Claude/DSH 等大源，磁盘竞争会放大 KB 的启动
延迟；这也是“单独查 KB 偶尔超时、全源查询更常见”的原因之一。

直接调用 `<vault>/.meta/scripts/ask.py --json --no-log --top-k 20`（8 个查询，热态）：

| n | min | median | max | >15 s | >18 s |
|---|---|---|---|---|---|
| 8 | 2 575 ms | 2 750 ms | 5 600 ms | 0 | 0 |

结论：典型耗时 2.6–5.6 s；18 s 只被**冷启动**踩中。该 vault 位于 OneDrive
（`embeddings.sqlite` 111.6 MB，带 reparse point），冷态要现场读索引/向量；
子进程被杀后缓存不保留，下一次查询仍可能再冷一次。全源并发时还要叠加其它
provider 的大文件扫描竞争。

`KB_TIMEOUT` 不是远端服务超时：`ask.py` 是本机子进程（查询向量走本地 Ollama），
超时点由 AM 的硬超时决定。硬超时公式为
`max(1000, min(18000, max_elapsed - 2000))`，**无论请求把
`max_elapsed_ms_per_source` 调到多大都封顶 18 s**（600 000 ms 请求仍是 18 000 ms）。

### 1.2 `archive` / `BUDGET_BYTES`

线上 `recall.json` 里 `archive.enabled=false`，用只读临时配置副本启用后查询
（未改线上配置、未写 archive）：

| 指标 | 实测 |
|---|---|
| `archive/` 对象体量 | 3.201 GB（12 153 个文件） |
| `source_status.detail.archive.records` | 728 240 条 record |
| `searched` | 5 615 条（0.77%） |
| `budget.consumed_bytes` | 33 578 380 B（预算 33 554 432 B） |
| 用时 | 1 378 ms，`session_mapping=absent` |
| 状态 | `truncated` / `BUDGET_BYTES`，exit 10，`errors[]` 一条 `BUDGET_BYTES` |

扫描吞吐约 24 MB/s。即使把字节预算提到 1 GiB，20 s 时间预算也会先在约
480 MB 处触发 `BUDGET_TIME`；扫完整 3.2 GB 约需 130 s。因此 archive 的问题是
**没有索引的按条扫描 + 默认预算只覆盖 0.77% 语料**，不是预算算错。

## 2. 根因

| 现象 | 根因 | 性质 |
|---|---|---|
| `KB_TIMEOUT` | 固定 18 s 上限 + 冷启动（云盘 hydration / 索引冷读）；请求预算无法把上限调高 | 配置口径，不是实现缺陷 |
| `BUDGET_BYTES` | archive 是 manifest 驱动的逐条扫描；32 MiB 默认预算面对 3.2 GB 语料必然截断，且无 archive 索引 | 设计口径（预算/覆盖率），不是计算错误 |
| 两者出现在 `errors[]` | `errors[]` 原按六种 incomplete 状态生成，`truncated` 也在内 | 语义过宽：把“有意截断”当成“失败” |

### 关键澄清：`errors[]` 不影响退出码，也不影响 `isError`

- CLI 退出码由 `source_status` 的状态集合决定（`search_exit_code`），不是由
  `errors[]` 决定；
- MCP `isError` 由 `IS_ERROR_CODES` 决定，`BUDGET_*` / `KB_TIMEOUT` 本就不在其中；
- 所以把这两类移出 `errors[]` **不会**改变 exit 4/10，也不会改变 `isError:false`，
  只是让 `errors[]` 回到“需要处理的失败”。

## 3. 两个方案与建议

### 3.1 `KB_TIMEOUT`

| | A. 提高/放开默认上限 | B. 上限可配 + 明确可重试（采用） |
|---|---|---|
| 做法 | 把 18 s 默认改成 30–60 s | 新增 `interpreter.kb.timeout_ms`（默认 18 000，范围 1 000–120 000）；仍受 `max_elapsed - 2000` 约束；超时 detail 给 `retryable` / `retry_after_ms` |
| 收益 | 冷启动少截断 | 默认行为不变；冷启动按“立即重试一次”处理；确有慢查询时按配置放宽 |
| 代价 | 每个冷查询都可能阻塞到 20 s；掩盖真实慢子进程 | 仍可能冷启动截断一次；需要调用方读 hint |
| 建议 | 不采用 | **采用**：先重试一次；连续超时才调 `timeout_ms` |

`retry_after_ms = 0` 表示允许立即重试：子进程被杀不会保留热量，但它的索引/向量
文件已被这次冷读带热，第二次通常 2.6–5.6 s。

### 3.2 `BUDGET_BYTES`（archive）

| | A. 提高默认预算 | B. 截断显式化、不进 `errors[]`（采用） |
|---|---|---|
| 做法 | 默认 32 MiB → 512 MiB/1 GiB | 默认不变；`detail.budget` 给 `truncated:true` + `scanned_records`/`total_records`；`source_status` 保留 `truncated`，`errors[]` 移除 |
| 收益 | 单次覆盖更多 | 不增加单次延迟；调用方能判断覆盖率；不再把预算当错误 |
| 代价 | 1 GiB 仍扫不完，20 s 时间预算先行；每次查询更慢 | 默认覆盖率仍只有 0.77% |
| 建议 | 不采用（除非先做 archive 索引） | **采用**；完整覆盖应走 archive 索引/`session_id` 收窄，另立计划 |

### 3.3 `errors[]` 口径（两类共同）

采用“`errors[]` 只放失败”：

- `truncated`（`BUDGET_BYTES` / `BUDGET_TIME` / `BUDGET_ROWS` / `KB_TIMEOUT`）：
  只进 `source_status`、`pagination.sources_incomplete` 和退出码，不进 `errors[]`；
- `partial`（如 `CONTENT_UNRESOLVED`）：仍在 `errors[]`——它表示内容完整性受损，
  不只是“少扫了一点”；
- `degraded`：维持原规则，不进 `errors[]`，但影响退出码。

没有升 `CONTRACT_VERSION`：信封键集不变，只是 `errors[]` 少一类“非失败”条目；
若评审认为这属于消费者可见契约变更，可随后统一升 5（见“待确认”）。

## 4. 已改

| 文件 | 改动 |
|---|---|
| `agent-memory/src/recall/contract.rs` | 新增 `ERROR_ENTRY_STATUSES`（5 态，不含 `truncated`）与 `is_error_status`；新增 `DEFAULT_KB_HARD_TIMEOUT_MS` / `MAX_KB_HARD_TIMEOUT_MS` / `kb_hard_timeout_ms_with`；`kb_hard_timeout_ms` 保持原默认公式 |
| `agent-memory/src/recall/search.rs` | `errors[]` 过滤改用 `is_error_status`；`sources_incomplete` 仍用 `is_incomplete` |
| `agent-memory/src/recall/recent.rs` | 同上，保持 search/recent 一致 |
| `agent-memory/src/recall/config.rs` | `interpreter.kb.timeout_ms` 可选键（默认 18 000，范围 1 000–120 000） |
| `agent-memory/src/recall/providers/kb.rs` | 使用配置上限；超时 detail：`reason=kb_hard_timeout`、`budget.{timeout_ms,truncated,retryable,retry_after_ms}`；message 给可执行 hint |
| `agent-memory/src/recall/providers/archive.rs` | `detail.budget` 增加 `truncated:true`、`scanned_records`、`total_records`（字节/时间两种停止都带） |
| `docs/recall.md` | KB 超时公式与配置、archive 覆盖率语义、`errors[]` 口径 |
| `assets/skills/agent-memory/references/requests.md` | 预算耗尽的 `truncated` 语义与 KB 配置说明 |

未改任何默认值：KB 18 s、源时间预算 20 s、源字节预算 32 MiB、`rows_cap` 200 000。

### 源码构建的端到端验证（未安装）

用源码构建的二进制（`<cargo-target>\debug\agent-memory.exe`，非已安装 0.3.1）跑真实源：

| 请求 | 结果 |
|---|---|
| `kb`，`max_elapsed_ms_per_source=4000` | 2 781 ms；`truncated`/`KB_TIMEOUT`；`detail.budget={timeout_ms:2000, truncated:true, retryable:true, retry_after_ms:0}`；`errors=[]`；`sources_incomplete=["kb"]`；exit 4 |
| `archive`（临时只读配置启用），`max_bytes_per_source=8192` | 2 803 ms；`truncated`/`BUDGET_BYTES`；`budget={consumed_bytes:16133, truncated:true, scanned_records:9, total_records:728240}`；`errors=[]`；`sources_incomplete=["archive"]`；exit 4 |

## 5. 测试矩阵

| 用例 | 断言 | 状态 |
|---|---|---|
| `kb_hard_timeout_is_truncated_not_empty` | status `truncated`、code `KB_TIMEOUT`、`budget.{reason,timeout_ms,truncated,retryable,retry_after_ms}`、`errors[]` 为空、`sources_incomplete=["kb"]`、exit 4、结果为空 | 通过 |
| `kb_timeout_ceiling_is_configurable_without_changing_defaults` | `timeout_ms=2500` 在 15 s 内返回；`detail.budget.timeout_ms=2500`；`errors[]` 为空 | 通过 |
| `hard_timeout_formula`（lib） | 默认 18 000；`kb_hard_timeout_ms_with` 受 `max_elapsed-2000` 与 120 000 双重约束 | 通过 |
| `kb_timeout_defaults_and_range`（lib） | 缺省 18 000；30 000 被接受；999 / 120 001 / 字符串被拒绝 | 通过 |
| `archive_budget_truncation_is_explicit_and_not_an_error` | `truncated`/`BUDGET_BYTES`；`budget.truncated=true`；`scanned_records<total_records`；已得结果保留；`errors[]` 为空；`sources_incomplete=["ar"]`；exit 10 | 通过 |
| `budget_exhaustion_is_truncated_without_an_error_entry`（hermes） | 同口径（预算截断不进 `errors[]`），防单源回退 | 通过 |
| `recall_contract` / `recall_codex` / `recall_opencode` / `recall_hermes_carrier` / `recall_cli_mcp` / `recall_config_v2` / `recall_recent` | 全量回归；`isError`、退出码、`sources_incomplete`、响应键集不变 | 通过 |

回归口径：`isError` 仍只由 `IS_ERROR_CODES` 决定；exit 4/10 仍由状态集合决定；
`truncated` 仍出现在 `source_status` 与 `pagination.sources_incomplete`。

全量 `cargo test --offline --tests` 在 `recall_hybrid` 处失败并停止；该 crate 仅下列
2 例失败：

- `the_default_mode_degrades_only_the_source_without_an_index`：期望旧文案
  `run agent-memory index`，而调用面硬化提交 `aeb0c8e` 已把 hint 改成
  `run \`agent-memory index --source dev\` ...`；这一例的归因是调用面提交，
  不是标题检索。
- `hybrid_applies_filters_before_semantic_candidates`：标题通道/RRF 排序变化使
  `s-main` 排在 `s-worker` 前（这一例来自标题检索）。

两例都不触碰本任务的 `errors[]` 过滤；失败响应里 `errors[]` 也已是空数组。当时未修改
这两个用例，避免跨任务串线；调用面返工后来只更新了第一条的 hint 断言。其余已运行 crate 全部通过；本任务涉及的
`recall_kb_device`、`recall_archive`、`recall_hermes`、`recall_contract`、
`recall_config_v2`、`recall_recent`、`recall_codex`、`recall_opencode`、
`recall_hermes_carrier`、`recall_cli_mcp`、`skill_entry` 均已单独复跑通过。

## 6. 待确认

1. **archive 完整覆盖**：是否立项做 archive 索引（FTS/derived 索引）。不做索引时，
   调大默认字节预算只会更快撞上 20 s 时间预算。
2. **是否升 `CONTRACT_VERSION` 5**：本次只改 `errors[]` 内容、未改键集；若按
   “消费者可见契约变更”处理，可统一升 5 并同步硬编码断言。
3. **`partial` 是否也移出 `errors[]`**：建议保留（`CONTENT_UNRESOLVED` 是完整性
   信号）；若确认“只有 error/unavailable/unsupported/unconfigured 才算错误”，再收紧。
4. **KB 默认上限是否从 18 s 提高**：建议先积累一周冷启动样本；连续冷超时才调
   `interpreter.kb.timeout_ms`，不直接改默认。
5. **每源配置预算**：`max_bytes_per_source` 目前只能按请求传；若要按源固定，
   属于配置 schema 变更（需计划与授权）。

## 6 行摘要

1. `KB_TIMEOUT` 只在冷启动出现：冷 18.3 s 撞 18 s 上限，热 5.9 s；8 次直接调用 2.6–5.6 s。
2. 18 s 上限与请求预算无关（600 s 请求仍封顶 18 s），已改为 `interpreter.kb.timeout_ms` 可配，默认不变。
3. archive 3.2 GB / 728 240 条 record，32 MiB 预算只扫到 5 615 条（0.77%），不是预算算错。
4. 调大 archive 字节预算会被 20 s 时间预算先截断；完整覆盖需要索引，不是调默认值。
5. 两类都是“有意截断”而非失败：已从 `errors[]` 移除，保留在 `source_status`、`sources_incomplete` 与 exit 4/10；`isError` 不变。
6. 新增 `truncated`/覆盖率计数与 `retryable` 提示；默认值、产品版本、发布与装机均未变。
