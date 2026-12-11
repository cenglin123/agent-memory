# AM-IMPL-D-REWORK-3-20261202 — 第三轮审计整改

对象：`9ec0f54`（基线 `d31bad8`）。
依据：`C:/Users/chenr/AppData/Local/hermes/cache/scratch/am-foundation-review-20261128/impl-d-audit3.log` 与负责人列出的 10 项。
本报告只列本轮修复与实测，**不声称已通过复审**。

## 0. 结论

- 第 1 组（Unix 根 `..` 与打开计数）与第 5 组「COMMIT 失败不产生 `REF_*` 的主判定」审计已判修复；本轮保留并为第 5 组补了“保留原查询错误”的回归。
- 其余 8 项已按审计补齐：Windows 最终路径错误映射、health E② aux 证伪力、aux 链接权限分类、看门狗独立证据、COMMIT 保留查询信号、截断计数、A21 `IS_ERROR_CODES`、A17 无撕裂夹具、A21 屏障时限、E① 相对化。
- Windows：D 矩阵 **60 passed / 0 ignored**；默认与 `test-hooks` 的 `cargo test --no-fail-fast` 均 0 failed；clippy exit 0。
- 新增/重写文件 `cargo fmt --check` 无 Diff；仓库级 fmt 仍有 HEAD 既有漂移。

## 1. 审计条目 → 修复 → 用例

| # | 第三轮条目 | 修复位置 | 对应用例 |
|---|---|---|---|
| 1 | Windows `GetFinalPathNameByHandleW` 两次调用失败被压成 `None`，不查 `GetLastError`；File ID 成功时可空路径继续，拒绝访问不入分类器甚至 `verified` | `win::final_path_from_handle` 改为 `Result<PathBuf, ProbeError>`：两次调用均查 `GetLastError`（`AccessDenied`/`NotFound`/其它）；`win::file_identity` 拆分；`probe_carrier`/`probe_open_handle` 分别处理 identity 与 path 错误：路径拒绝访问 → `AccessDenied`，其它路径失败 → 保留 identity 但 `identity_reason="final_path_unavailable"`，永不 `verified` | `a16f_windows_final_path_access_denied_is_classified`（在真实 `final_path_from_handle` 内部按第 4 次调用注入拒绝，覆盖 O3 映射；断言 `DB_UNAVAILABLE`/`carrier_access_denied`/非 `verified`） |
| 2 | health E② 只断言 `observed`/`released`，删 aux 终检仍通过 | `health_open_failed` 已把 path-only 的 aux 违规并入 `classify`；新增用例在同一 E② 中同时注入打开失败与 aux 拒绝，断言 `carrier_access_denied` 信号存在 | `a13d_health_open_failure_keeps_aux_violation`（删掉 aux 检查即无该信号 → 失败） |
| 3 | aux 是链接时 `comparison_final_path` 的权限拒绝被 `Err(_) => true` 吞成 `outside_root` | `aux_snapshot` 的 reparse 分支区分 `Ok`/`AccessDenied`/其它；`aux_precheck` 同样把 `AccessDenied` 映射为 `CarrierError::AccessDenied` | `a9c_aux_link_permission_denied_is_not_outside_root`：真实 I/O 夹具（junction aux + `icacls` 拒绝链接句柄），断言 `carrier_access_denied` 且不含 `aux_outside_root` |
| 4 | 看门狗独立验收不可证伪：禁用看门狗后有限 CTE 自然结束仍可由后续 `pre_next` 给 `BUDGET_TIME`；未直接捕获 `SQLITE_INTERRUPT`，未在释放钩子断言 `TRUNCATE==0` | `run_long_sql` 在测试接缝记录 `long_sql_result {ok, interrupted}`；A14c-2/A14c-2b 断言该长语句自身 `interrupted=true`；两例在 `after_tx_release_hook` 内对同一库执行 `wal_checkpoint(TRUNCATE)` 并断言 `busy==0`；A14c-2b 禁用 progress，只有看门狗能产生该中断 | `a14c2_*`、`a14c2b_*` |
| 5 | COMMIT 失败分支跳过 ref 判定时也丢掉已有 `DB_CORRUPT`/预算信号，P2 主码选错 | 新增 `judge_after_commit_failure`：`Row`/`Empty` 只禁用 ref 判定；`Failed(e)`/`Budget` 仍把原错误/预算信号入账。读回在 `commit_failed` 时调用它 | `a17b_commit_failure_does_not_keep_a_pre_release_ref_primary`（无 `REF_*`）+ 新增 `a17b_commit_failure_keeps_the_previous_query_error`（先 `DB_CORRUPT`、后 `DB_LOCKED`，主码仍 `DB_CORRUPT`） |
| 6 | 截断时被丢弃的去重代表按 `1` 计，丢掉其已有 `suppressed`；测试只查全局总数、只让 REF 截断 | `diagnostics()` 的 `total` 改为 `Σ(1 + suppressed)`；丢弃计数按 `1 + signal.suppressed` 累加到所属类别代表 | `a15a_diagnostics_are_failure_only_and_counted_by_class`：DB 重复 3 次（suppressed=2）+ REF 9 类各重复 1 次；断言 DB 代表 2、REF 代表 5（自身 1 + 两个被丢代表各 2），`sum+len=21`；全堆到最后一条会失败 |
| 7 | A21 缺 `IS_ERROR_CODES` 九项断言 | 在矩阵开头逐项断言 9 个码都在集合内，并断言 `DB_LOCKED`/`DB_CORRUPT`/`DB_UNAVAILABLE`/`SIDE_EFFECT_VIOLATION`/`RECORD_SKIPPED` 都不在其中 | `a21_mcp_is_error_matrix` |
| 8 | A17 夹具不足以证明无撕裂：普通 S/R 不比正文/哈希、不逐次验释放、WAL 设置随 setup 关闭、未预置非零 WAL、`busy=1` 不能归因 | 种子连接保持打开并插入 100 行、断言 `-wal` 非空；写者/checkpointer 各自设 `wal_autocheckpoint=0` 并发送 ready（主线程等待握手）；每次调用对应 `tx_release_state`（计数 100、全部 autocommit）；普通搜索断言每条 snippet 含标记、读回断言 `text` 含标记且 `range_sha256` 等于 ref；每个长调用窗口重置 `saw_busy`，checkpointer 在该窗口看到 `busy=1` 才通过 | `a17_concurrency_pressure_never_lies_and_always_releases`（100 calls，约 234s） |
| 9 | A21 屏障：子进程 15s 静默继续、父进程未确认 `go` 被消费、`read_id` 无时限 | `barrier_wait` 超时写 `error` 并返回 `Err`，调用方记 `test_barrier_timeout`；成功消费后写 `go_ack`；父进程等 `ready`/`go_ack` 并在发现 `error` 时失败；`read_id`/`request` 用带 30s 超时的读线程，超时 kill 子进程 | `a21_identity_violation_over_mcp_wire`（ready→repoint→go→go_ack→回包） |
| 10 | health E① 词法越界时 `aux[].rel` 回退为整个配置路径（可为绝对） | 新增 `external_rel`：失败时输出 `<external>/<file>`；`resolve_carrier`、`diagnostic_path_state`、`aux_precheck` 统一使用；不再回退绝对路径 | `a19_e1_diagnostic_does_not_leak_absolute_aux_rel`（手工 `SourceConfig` 指向根外 db，断言 `<external>/...` 且不含根路径/盘符） |

## 2. 结构说明

- 测试接缝新增 `FinalPathInjection`（按“成功调用次数”注入），使 Windows 路径错误在**真实探测函数内部**发生，而不是事后替换 O3。
- `test_support`（位于 `src/recall` 之外）提供 `write_file`/`create_dir_all`，避免触发 recall 边界 tripwire。
- A17 的发布契约仍只承诺“逐次释放确认”；锁时长 p50/p95 仍只作汇总观察。

## 3. 验证

```text
cargo test --no-fail-fast                         -> 0 failed
cargo test --features test-hooks --no-fail-fast   -> 0 failed；D 矩阵 60 passed / 0 ignored（Windows）
cargo clippy --all-targets --features test-hooks  -> exit 0
cargo fmt --check                                 -> 新增/重写文件无 Diff；全仓仍有 HEAD 既有漂移
```

- A14c-2 约 4.1s；A14c-2b 约 5.0s；A17 约 234s；A21② 约 0.5s。
- Unix-only 用例（A1u/A4b/A18，含绝对 `..`）本机未执行。

## 4. 仍未做 / 已知边界

1. **Unix 用例未在本机运行**：只保证 `#[cfg(unix)]` 分支编译；未交叉执行。
2. **A21 屏障超时路径未单独跑满 15s**：代码会写 `error` 并记 `test_barrier_timeout`，父进程会据此失败；为控制套件时长未加 15s 超时用例。
3. **Windows 最终路径的 `NotFound`/`Other` 分支**已实现映射，但端到端用例只覆盖 `AccessDenied`。
4. **A17 的锁时长 p50/p95** 未测；只逐次断言释放与内容/哈希一致性。
5. **全仓 `cargo fmt --check` 仍失败**：HEAD 的未改动文件（如 `tests/recall_read.rs`）在当前 rustfmt 下有 Diff；本轮只格式化新增/重写文件。
6. **`observe_root` 整树违规**仍未提升为 structural 信号（沿用前两轮偏差）。

## 5. 变更文件（相对 `9ec0f54`）

```text
 agent-memory/src/recall/carrier.rs          | 233 +++++++++++++-----
 agent-memory/src/recall/providers/hermes.rs |  54 +++++-
 agent-memory/src/recall/read.rs             |  67 +++++-
 agent-memory/src/recall/test_hooks.rs       |  27 +++
 agent-memory/tests/recall_hermes_carrier.rs | 406 ++++++++++++++++++++++++--
 5 files changed, 674 insertions(+), 113 deletions(-)
```

## 6. 会话摘要（8 行内）

- Windows 最终路径错误按 `GetLastError` 映射，O2/O3 空路径不再可能 `verified`；真实函数内注入用例。
- health E② 保留 aux 违规（删检查即失败）；aux 链接权限拒绝与越界分开，补真实 `icacls` 夹具。
- 看门狗测试直接捕获长语句 `SQLITE_INTERRUPT`，并在释放钩子断言 `TRUNCATE==0`。
- COMMIT 失败只禁用取行/取空的 ref 判定，保留原 `DB_CORRUPT`/预算信号。
- 截断计数保留去重 `suppressed` 并按类累加，测试可抓住“全堆最后一条”。
- A21 补 `IS_ERROR_CODES` 九项；屏障加 `go_ack`/错误文件/超时，RPC 回包 30s 上限。
- A17 预置非零 WAL、写者/checkpoint 握手、逐次释放与正文/哈希断言、按窗口归因 `busy=1`。
- Windows D 矩阵 60 passed / 0 ignored；两套 cargo test 0 failed；clippy 0；新增文件 fmt clean。
