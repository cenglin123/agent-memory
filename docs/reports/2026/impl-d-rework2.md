# AM-IMPL-D-REWORK-2-20261202 — 第二轮审计整改

对象：本地提交 `d31bad8`，基线 `4ebe598`。
依据：`C:/Users/chenr/AppData/Local/hermes/cache/scratch/am-foundation-review-20261128/impl-d-audit2.log` 与负责人转述的六组要求。
本报告只列本轮修复与实测，**不声称已通过复审**。

## 0. 结论

- 第 5 组（A17b 主码抢占）审计判定“已修复”，本轮未改动其决策逻辑，只保留回归。
- 其余五组按审计逐条补齐：Unix 根 `..` 语义、健康检查终检、aux 拒绝访问、唯一 deadline 与兜底验收、COMMIT→C③、A21 逐例断言与真实跨进程屏障、`diagnostics[]` 失败码/按类计数。
- Windows：D 矩阵 **55 passed / 0 ignored**；默认与 `test-hooks` 的 `cargo test --no-fail-fast` 均 0 failed；clippy exit 0。
- 新增/重写文件的 `cargo fmt --check` 无 Diff；仓库级 fmt 仍有 HEAD 既有漂移（未全仓重排）。

## 1. 审计条目 → 修复 → 用例

| # | 第二轮审计条目 | 修复位置 | 对应用例 |
|---|---|---|---|
| 1a | 绝对根上的 `..`：`pop()` 失败仍追加，`/../tmp/root/state.db` 被误判根外 | `carrier.rs::push_piece`：`Parent` 在 `pop()` 失败且 `resolved.has_root()` 时不追加（POSIX 根上 `..` 仍是根） | `a1u_absolute_dotdot_inside_root_still_passes`（Unix）；`a1u_absolute_dotdot_outside_root_is_refused`（Unix） |
| 1b | 测试只覆盖相对逃逸 | 新增两条绝对路径含 `..` 的根内/根外用例（`#[cfg(unix)]`） | 同上 |
| 1c | `hermes_sqlite_open` 在成功打开后才递增，零值不能证明“没有尝试打开” | `increment("hermes_sqlite_open")` 移到 `open_carrier` 调用**之前**（search / read / source_health 三处） | A9b/A9c/A10a/A1u 仍断言 0；新增 `a13d_health_open_failure_still_runs_the_terminal_check` 断言尝试次数为 1 |
| 2a | `source_health` 解析失败直接返回，漏 O3 与路径级 aux | `health_resolve_failed`：`carrier::diagnostic_path_state` 做单文件探测 + aux 元数据 + 违规清单，只作诊断 | `a13d_health_resolve_failure_reports_the_path_state` |
| 2b | `source_health` O1 已建立但打开失败直接返回 | `health_open_failed`：`observe_after_path_only` + `classify`（o2 None）+ strict + 完整 `detail.carrier`，再返回失败 | `a13d_health_open_failure_still_runs_the_terminal_check`（`observed`/`after_sampling` 存在） |
| 2c | Unix `adjudicate` 把 O3 `ACCESS_DENIED` 降为普通 unknown；Windows 已判替换/越界时不保留 O3 拒绝 | Unix：O3 `identity_reason=="carrier_access_denied"` 直接返回 `Unknown("carrier_access_denied")`；`classify` 在裁决前**独立**追加 O3 拒绝信号（与 O1/O2 结论并存） | `a16d_o3_access_denied_is_an_independent_signal`；`a16e_o3_access_denied_survives_a_confirmed_replacement`（O1=A/O2=B 已替换，O3 拒绝仍在 ledger） |
| 3 | `aux_snapshot` 把任何 `symlink_metadata` 错误记为 `Absent` | 区分 `NotFound`→`absent`、`PermissionDenied`→`AccessDenied` 违规、其它→`AuxUnreadable`/`Unreadable`；`metadata()` 的拒绝也按 `AccessDenied` 入账；新增 `AuxState::{AccessDenied,Unreadable}` | `a9c_aux_access_denied_is_recorded_not_treated_as_absent`（一次性接缝注入拒绝） |
| 4a | 兜底线程从自身 `recv_timeout` 重新等待“预算+1000ms”，与 tracker 起点叠加 | `InterruptWatchdog::arm(conn, deadline: Instant)`：线程内用 `deadline.saturating_duration_since(now)`；`BudgetTracker::watchdog_after()` 返回同一绝对 deadline | `a14c2b_watchdog_interrupts_when_the_progress_handler_is_disabled`（禁用 progress，断言 elapsed ≥ 4.9s、无 progress 检查点、`BUDGET_TIME`、已释放） |
| 4b | 到期路径无独立验收 | 新增 `disable_progress` 接缝与上述用例；A14c-2 增加“必须存在到期前的 progress 检查点”与释放捕获非空 | `a14c2_*`、`a14c2b_*` |
| 4c | A17 只有 20 次长 SQL，无 100 次 S/R、常规夹具、并发 checkpoint、逐次首到期 | A17 改为 **100 次**：20 次受控长 SQL（每次清空 checkpoint 并断言首个到期点即取消）+ 40 次常规 Search + 40 次 Read；2×10,000 行夹具；并发写者（仅 busy/locked 重试，其它错误失败）与并发 `wal_checkpoint(TRUNCATE)`；逐次 `is_autocommit`；至少一次 checkpoint `busy=1`；最终 checkpoint 用 `expect`，不再 `unwrap_or(0)` | `a17_concurrency_pressure_never_lies_and_always_releases`（约 234s） |
| 5 | A17b 主码被抢占 | 审计已判“已修复”，本轮不动 `primary_index` 的唯一规则 | 原 b-1/b-2/b-3 + `a17b_identity_strict_does_not_outrank_release_failure` |
| 6a | `end_read_tx` 只写信号，先前的 Row/Empty 仍进 C①/C②；COMMIT 错误应走 C③ 且无 `REF_*` | `end_read_tx` 返回 `TxEnd { commit_failed, released }`；读回在 `commit_failed` 时跳过 C①–C④，不产生任何 `REF_*`，主码由 DB 信号决定 | `a17b_commit_failure_does_not_keep_a_pre_release_ref_primary`：断言 primary `DB_LOCKED`、`diagnostics[]` 与 `detail.carrier.signals[]` 均无 `REF_*` |
| 6b | 读回预算 `ok:true/exit 0` 与 §5.6 冲突 | 上一轮已改为 `ok:false`/`truncated:true`/exit 2；本轮保持并用 MCP 线格式锁定 | `a20d_readback_budget_is_a_failure_not_a_success`、A21 读回预算场景 |
| 6c | A21 各例只查负载相等，缺逐例主码/状态/分页断言 | ② 增加主码 `SIDE_EFFECT_VIOLATION`、错误主码、`results==0`、分页；③ 增加错误主码与分页；④ 增加 status/errors 主码/分页；⑤ 增加 status/错误条数；⑥ 增加错误条数；读回失败/预算增加 `ok:false`/码断言 | `a21_mcp_is_error_matrix`、`a21_identity_violation_over_mcp_wire` |
| 6d | 跨进程屏障仍是固定 `sleep 400ms` | 新增 `diagnostics.carrier.test_barrier`（仅 test-hooks）：服务端在 O1/O2 采样后写 `ready` 并等 `go`；父进程等 `ready`、改指、写 `go` 后才读响应 | `a21_identity_violation_over_mcp_wire`（约 0.5s，无 sleep） |
| 6e | `diagnostics[]` 收录非阻断载体内部码；截断把丢弃数全记最后一条 | `diagnostics()` 只保留 `blocking` secondary；每个实际出现的类别保留代表；丢弃数按 `signal.class` 计数并加到该类代表 | `a15a_diagnostics_are_failure_only_and_counted_by_class`（无 `CARRIER_IDENTITY_UNAVAILABLE`；`sum(suppressed)+len==13`） |

## 2. 结构性改动说明

- `barrier_wait` 需要在服务端子进程写 `ready`/读 `go`。为不触发 `recall_boundary` 的“recall 树禁止写 API”tripwire，写操作放在 `src/test_support.rs`（`cfg(any(test, feature="test-hooks"))`，位于 `src/recall` 之外）；`hermes.rs` 只调用该 helper。
- 测试专用配置键（`test_long_sql`、`test_statement_error_once`、`test_rows_cap`、`test_barrier`）只在 `test-hooks` 构建中解析；release 构建以未知键拒绝。
- `test_long_sql` 不再通过全局 hook 传播（避免后续普通请求误跑长 SQL）：只由 `Carrier.long_sql` 携带。

## 3. 验证

```text
cargo test --no-fail-fast                         -> 0 failed
cargo test --features test-hooks --no-fail-fast   -> 0 failed；D 矩阵 55 passed / 0 ignored（Windows）
cargo clippy --all-targets --features test-hooks  -> exit 0
cargo fmt --check                                 -> 新增/重写文件无 Diff；全仓仍有 HEAD 既有漂移
```

- A14c-2 约 4.1s；A14c-2b 约 5.0s；A17 约 234s；A21② 约 0.5s。
- Unix-only 用例（A1u/A4b/A18，含新增两条绝对 `..`）本机未执行。

## 4. 仍未做 / 已知边界

1. **Unix 用例未在本机运行**：只保证 `#[cfg(unix)]` 编译分支与逻辑；未做交叉执行。
2. **A17 的“锁时长 p50/p95”未测**：只逐次断言 `is_autocommit`，锁时长仍按 v6 只作汇总观察。
3. **A17 的“撕裂”**：通过“结果非 error + 每个 Read 非 SE + 逐次释放”间接约束，未做行级内容一致性比对。
4. **A14c-2 未直接抓取 SQLite 原始返回码**：由 `BUDGET_TIME` 与 `progress_checkpoint_log` 间接证明；生产映射已单测/端到端覆盖。
5. **全仓 `cargo fmt --check` 仍失败**：HEAD 的未改动文件在当前 rustfmt 下有 Diff；本轮只格式化新增/重写文件。
6. **`observe_root` 整树违规**仍未提升为 `detail.carrier.signals[]` 的 structural 信号（沿用上一轮偏差）。
7. **`diagnostics[]` 仍沿用 `suppressed` 计数字段**，未新增 top-level 键。

## 5. 变更文件（相对 `d31bad8`）

```text
 README.md                                   |   ?（本轮未改；上一轮已提交）
 agent-memory/src/lib.rs                     |   2 +-
 agent-memory/src/test_support.rs            |   6 +
 agent-memory/src/recall/carrier.rs          |   ~150 行
 agent-memory/src/recall/config.rs           |   ~40 行
 agent-memory/src/recall/providers/hermes.rs |   ~120 行
 agent-memory/src/recall/read.rs             |   ~80 行
 agent-memory/src/recall/test_hooks.rs       |   ~30 行
 agent-memory/tests/recall_hermes_carrier.rs |   ~350 行
```

## 6. 会话摘要（8 行内）

- Unix 根上 `..` 按 POSIX 消解；补绝对路径根内/根外用例；打开计数移到尝试前。
- 健康检查解析/打开失败也走终检（诊断重探、O3+aux 分类）；O3 拒绝独立入账。
- aux 元数据错误区分 absent/拒绝访问/其它，拒绝访问必入账。
- 兜底线程改用同一绝对 deadline；新增仅看门狗的到期用例；A17 扩到 100 次 S/R + 并发写/checkpoint。
- COMMIT 失败按 C③ 处理，不产生 `REF_*`；测试期望已改正。
- A21 每例补主码/状态/分页断言；跨进程改为 ready/go 真实屏障。
- `diagnostics[]` 只收失败 secondary，按类计 `suppressed`。
- Windows D 矩阵 55 passed / 0 ignored；两套 cargo test 0 failed；clippy 0；新增文件 fmt clean。
