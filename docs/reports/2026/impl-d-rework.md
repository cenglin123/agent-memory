# AM-IMPL-D-REWORK-20261202 — 审计阻断项整改报告

对象：本地提交 `4ebe598`（`feat(recall): observe the Hermes SQLite carrier (D-1..D-4)`）相对 `aa31439`。
依据：`C:/Users/chenr/AppData/Local/hermes/cache/scratch/am-foundation-review-20261128/impl-d-audit.log` 与负责人转述的 7 个阻断项。
本报告只陈述本轮整改与实测结果，**不声称已通过复审**；审计会重跑。

## 0. 结论

- 7 个阻断项均按审计要求整改；独立评审发现的 O3/健康终检、aux 复检、读回时序问题也一并收口。
- Windows 默认与 `--features test-hooks` 的 `cargo test --no-fail-fast`：全部 target **0 failed**。
- D 矩阵（Windows）：**48 passed / 0 ignored**（原 4 个 ignored 全部改为真实用例；Unix-only 用例编译域排除）。
- `cargo clippy --all-targets --features test-hooks`：退出码 0（仅既有 warning；新增/重写文件无 clippy 命中）。
- `cargo fmt`：新增文件（`carrier.rs`、`test_hooks.rs`、`recall_hermes_carrier.rs`）与整体重写的 `hermes.rs` 已单独 rustfmt 且 `cargo fmt --check` 对这些文件无 Diff；仓库级 `cargo fmt --check` 仍因 HEAD 既有漂移失败（未在本轮全仓重排）。

## 1. 阻断项 → 修复 → 用例

| # | 审计阻断项 | 修复 | 对应用例 / 证据 |
|---|---|---|---|
| 1 | Unix O1 包含判定：`resolve_links_manual` 把链接目标里的 `..` 原样 push，`starts_with` 会被 `../outside` 绕过 | 重写为逐 `Piece` 解析：`ParentDir` 在**已解析前缀**上 `pop`，链接目标先消解 `.`/`..` 再判包含；root 用同一解析器产生 `root_final_dos`。判定仍发生在 `Connection::open` 之前 | `a1u_relative_symlink_escape_is_outside_root_before_open`（`#[cfg(unix)]`，本机 Windows 不执行）；断言 `carrier_outside_root` 且 `hermes_sqlite_open==0` |
| 2 | 载体分类与缓存体检终检：O2/O3 未做主库最终路径包含裁决；`outside_root` 不优先；O2 `ACCESS_DENIED` 被 `.ok()?` 降级；E① 缺无基线重探；健康检查提前返回、丢证据 | 新增唯一终检 `carrier::classify(ClassifyInput)`：O1/O2/O3 逐项 `probe_outside` → `outside_root`；O2 `ACCESS_DENIED` 作为阻断 P1；aux 违规全部入账；E① 在 resolve 失败时做**仅诊断**重探并写 `current_state`。`source_health` 先完成 before/after 采样与分类，schema 失败也保留完整 `detail.carrier` 后返回失败 | `a16_identity_unsupported_…`、`a16c_missing_o2_…`、`a9b_final_target_outside_root_…`、`a13d_unhealthy_live_carrier_…`、`a15c_stable_open_path_notadb_…` |
| 3 | aux 复检丢失采样：Windows 预检 `open_probe` 会打开链接目标；before 的 `aux_violation` 未进裁决；单 `Option` 覆盖 | aux 预检改为纯元数据 `resolve_links`（不 open 目标），用 `root_final_dos` 判包含；`aux_snapshot` 返回 `Vec<CarrierError>`；`BeforeObservation`/`AfterObservation` 各存违规列表，search/read/health 全部并入 `classify`；新增 `after_open_hook` 接缝构造“before 捕获、after 恢复” | `a9c_aux_violation_seen_before_and_restored_after_is_retained`：before 的 `aux_outside_root` 在 after 恢复后仍作为 primary 保留 |
| 4 | D-2 取消与预算：缺软预算+1000ms 的独立 `sqlite3_interrupt`；prepare 中断当 DB 失败；`busy_timeout` 固定 1000ms | 新增 `InterruptWatchdog`（软预算 + 1000ms，`Drop` 先停线程再 `join`，连接关闭前完成）；`prepare`/`query`/`next` 的 `SQLITE_INTERRUPT` 统一映射 `BUDGET_TIME`；`busy_timeout` 进 `diagnostics.carrier.busy_timeout_ms`（1..=5000，默认 1000）；新增 `test_long_sql` 受控长 SQL 接缝（仅 `test-hooks` 配置解析） | `a14c2_natural_deadline_…`（首个 `progress` 到期检查点即返回非 0、前一点为 0、语句以 `BUDGET_TIME` 结束）；`a17_concurrency_pressure_…`（20 次 4s 受控到期 + 并发写者，逐次 `is_autocommit==true`，结束后 `wal_checkpoint(TRUNCATE)==0`） |
| 5 | A17b 主码被 `identity_strict` / Unix `unknown` 抢占 | `SignalSet::primary_index` 集中唯一决策：存在 `tx_not_released` 时，**只有确证的** `SIDE_EFFECT_VIOLATION`（替换/缺失/越界）可优先；其余保持 `DB_UNAVAILABLE` + `tx_not_released`。`identity` 在释放未确认时不得 `verified` | b-1/b-2/b-3 原用例 + 新增 `a17b_identity_strict_does_not_outrank_release_failure`（strict 派生信号降为 secondary） |
| 6 | D-3 在事务结束前决定 ref 新鲜度；读回预算 `ok:true`/exit 0 与 §5.6 冲突 | 查询改为 `HermesQueryOutcome`（Row/Empty/Failed/Budget），事务内只取结局与业务行；`end_read_tx` + O2/O3 终检**之后**才跑 C①–C④ 并把 `REF_*` 入账。读回预算改为 `ok:false`、`truncated:true`、exit 2。新增 `tx_commit_fail_seam` | `a20b`/`a20c`（`detail.reason` 与 signals）、`a20d_readback_budget_is_a_failure_not_a_success`、`a17b_commit_failure_does_not_keep_a_pre_release_ref_primary`（COMMIT 失败 + stale ref：primary `DB_LOCKED`，`REF_STALE` 仅 secondary） |
| 7 | 强制验收与 v3 契约未齐：A21 缺 ②/⑥、未逐例比对两份负载、MCP 非参数 exit 2 被全局改动、README 未同步 | A21② 改为跨进程：配置 `test_long_sql` 让服务端请求在途，测试在 400ms 后重指 junction，再读 `result`；A21⑥ 用 `test_statement_error_once` 走真实 recent；每个场景调用 `assert_wire` 逐字段比对 `content[0].text` 与 `structuredContent`；新增非 Hermes（memfiles + strict，exit 2）读回回归；README 补 v3/`BUDGET_ROWS`/`diagnostics`/`detail.carrier`/Unix `unknown` | `a21_mcp_is_error_matrix`（①③④⑤⑥⑦ + 读回预算）、`a21_identity_violation_over_mcp_wire`、`recall_cli_mcp::non_hermes_exit_two_read_is_an_error_result_not_a_protocol_error` |

## 2. 用例矩阵变化

- 原 4 个 ignored：
  - A14c-2 → 真实 `test_long_sql` 用例，通过（4.1s）。
  - A17 → 真实 20 次受控到期 + 并发写者；通过（82s）。
  - A21② → 跨进程长 SQL + junction 重指；通过（9.9s）。
  - A18 → 改为 `#[cfg(unix)]`（Windows 默认套件不可移植构造只读 `-shm` 权限夹具）；Unix 平台执行。
- 新增：`a1u_relative_symlink_escape_…`（Unix）、`a9c_aux_violation_seen_before_and_restored_after_…`、`a17b_identity_strict_…`、`a17b_commit_failure_…`、`a20d_readback_budget_…`、`a21_identity_violation_over_mcp_wire`、`recall_cli_mcp::non_hermes_exit_two_…`。
- Windows 上 D 文件：**48 passed / 0 ignored**。Unix-only：A1u、A4b、A18（`#[cfg(unix)]`，本机未执行）。

## 3. 验证命令

```text
cargo test --no-fail-fast                                   -> 0 failed
cargo test --features test-hooks --no-fail-fast             -> 0 failed；D 矩阵 48 passed / 0 ignored（Windows）
cargo clippy --all-targets --features test-hooks            -> exit 0
cargo fmt --check                                           -> 新增/重写文件无 Diff；全仓仍因 HEAD 既有漂移失败
```

说明：A17 单次约 82s，A21② 约 10s；默认套件不包含 D 文件（`test-hooks` 门），带 feature 的套件约 4 分钟。

## 4. 仍未做 / 已知偏差（不冒充已解决）

1. **Unix 用例未在本机执行**：A1u/A4b/A18 只在 `#[cfg(unix)]` 下编译；本机 Windows 无 Unix 目标，未做交叉运行。Unix 代码路径（`resolve_links` 的 `ParentDir`、`adjudicate` Unix 分支）未在真实 Unix 上跑过。
2. **`observe_root` 的整树违规**仍未提升为 `detail.carrier.signals[]` 的 `class:"structural"`；该开关默认关闭，无验收用例。
3. **`diagnostics[]` 截断**仍把丢弃总数加到最后一个代表，而不是按类分配 `suppressed`；恒等式 `sum(suppressed)+len == secondary 总数` 成立。
4. **E① 的诊断字段**叫 `detail.carrier.current_state`，不是设计里的某个正式键名；它明确不参与裁决。
5. **全仓 `cargo fmt --check` 仍失败**：HEAD 的未改动文件（如 `src/gate.rs`）在当前 rustfmt 下就有 Diff；本轮只格式化新增/重写文件，避免把 146 个文件卷入。
6. **README** 追加了 v3 契约段；该文件在 `4ebe598` 之前已有 4 行未提交改动，本次提交会一并带上。
7. **测试专用配置键**（`test_long_sql`/`test_statement_error_once`/`test_rows_cap`）只在 `test-hooks` 构建中解析；release 构建会以未知键拒绝。

## 5. 变更文件（相对 `4ebe598`）

```text
 README.md                                   |  13 +
 agent-memory/src/recall/carrier.rs          | 360 +++++++++++++++++---------
 agent-memory/src/recall/config.rs           |  62 ++-
 agent-memory/src/recall/providers/hermes.rs | 295 +++++++++++++---------
 agent-memory/src/recall/read.rs             | 454 ++++++++++++++++++++-------
 agent-memory/src/recall/test_hooks.rs       |  23 +
 agent-memory/tests/recall_cli_mcp.rs        |  54 +++
 agent-memory/tests/recall_hermes_carrier.rs | 419 +++++++++++++++++++++++--
 8 files changed, 1338 insertions(+), 342 deletions(-)
```

## 6. 会话摘要（8 行内）

- Unix 链接 `..` 已消解后再判根内；越界在 SQLite 打开前拒绝。
- 统一 `classify`：O1/O2/O3 包含、O2 ACCESS_DENIED、aux before/after 违规、E① 诊断全部入账。
- aux 预检改为纯元数据；before 捕获、after 恢复的违规仍保留。
- 软预算 + 1000ms `sqlite3_interrupt` 兜底；prepare/query 中断统一为 `BUDGET_TIME`；busy_timeout 可配 1–5000。
- 释放未确认时只有确证 SE 可抢主码；strict/Unix unknown 一律降级。
- 读回 C①–C④ 移到事务结束和终检之后；读回预算改为 `ok:false`/exit 2。
- A21②/⑥ 走真实线格式，逐例比对两份负载；非 Hermes exit 2 回归已加；README 同步 v3。
- Windows D 矩阵 48 passed / 0 ignored；两套 cargo test 0 failed；clippy 0；新增文件 fmt clean。
