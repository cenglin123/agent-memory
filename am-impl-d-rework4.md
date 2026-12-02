# AM-IMPL-D-REWORK-4-20261202 — 第四轮审计整改

对象：`63ab8fd`（基线 `9ec0f54`）。
依据：`C:/Users/chenr/AppData/Local/hermes/cache/scratch/am-foundation-review-20261128/impl-d-audit4.log` 与负责人列出的 3 条发布前必修。
本报告只列本轮修复与实测，**不声称已通过复审**。

## 0. 结论

- 审计 10 项中 7 项已判「已修复」，本轮只处理剩余 3 条：Windows O2 路径证据、A17 混合版本、`observe_root` 违规落点。
- Windows：D 矩阵 **62 passed / 0 ignored**；默认与 `test-hooks` 的 `cargo test --no-fail-fast` 均 0 failed；clippy exit 0。
- 新增/重写文件 `cargo fmt --check` 无 Diff；仓库级 fmt 仍有 HEAD 既有漂移。

## 1. 审计条目 → 修复 → 用例

| # | 审计条目 | 修复位置 | 对应用例 |
|---|---|---|---|
| 1 | Windows O2 在 File ID 不受支持/IO 错误时返回 `None`，把已取得的最终路径一起丢掉；`NotFound` 只在 File ID 成功时上传；O2 在根外时默认非 strict 可能按 `unknown` 放行 | `win::file_identity` 与 `win::final_path_from_handle` 拆分；`probe_open_handle` 改成“路径 + 可选 File ID”：路径优先取得，File ID 缺失只写 `identity_reason`（`identity_unsupported`/`carrier_access_denied`/`carrier_not_found`），路径仍保留；`classify` 对 O1/O2/O3 的 `carrier_access_denied` 都独立入账 | `a16g_o2_path_outside_survives_identity_unsupported`：O1=A（根内）、O2=根外（File ID 注入不支持）、O3=A；断言 `SIDE_EFFECT_VIOLATION` + `identity=outside_root`，证明路径证据未被 File ID 失败丢弃 |
| 2 | A17 无法识别“旧会话 + 新消息”的跨版本混合；写者只插消息，与会话字段无关联 | 写者在**同一事务**内 `DELETE` 该会话旧消息 → `UPDATE sessions.title='ver-N'` → 插入同版本消息并提交；读侧每次 Search 在 `after_snapshot_hook` 请求并等待一次提交（ack），然后断言 `sess-ver` 命中的 title 版本 == snippet 版本；混合版本必失败 | `a17_concurrency_pressure_never_lies_and_always_releases`（同事务版本标记 + 每次调用的 release/正文/哈希断言） |
| 3 | 显式 `observe_root` 的 `Window::close()` 违规被丢弃，响应没有 v6 §7.1 的 structural blocking 信号 | `hermes::search_at`：把整树 `violations` 逐条写入 `detail.carrier.signals[]`（`class:"structural"`、`code:"SIDE_EFFECT_VIOLATION"`、`reason:"root_changed"`、`blocking:true`、`target`），不进入 `violations`、不改主码；`side_effects[]` 保留 | `a1b_observe_root_violation_is_a_structural_blocking_signal`：开启 `diagnostics.carrier.observe_root`，在 `after_snapshot_hook` 修改已存在的 `noise.txt`；断言 `status=ok` 且 `detail.carrier.signals[]` 出现 structural/blocking/target=`noise.txt`，`side_effects` 也包含该路径 |

## 2. 测试可证伪性说明

- **O2 路径**：File ID 注入为 `Unsupported`，O2 的 File ID 为空；只有保留的最终路径能判出根外。删除路径保留或先判 File ID 失败都会让该用例返回 `unknown` → 失败。
- **A17 版本**：写者在同一事务更新会话标题与消息内容；`after_snapshot_hook` 在读者快照建立后触发一次提交并等待 ack。若 sessions/messages 退化为各自快照，读者会拿到旧标题 + 新消息（或反之）→ 版本断言失败。
- **observe_root**：`Window` 的前后 diff 对已存在文件的修改产生 violation；不接入信号账本则结构信号断言失败。

## 3. 验证

```text
cargo test --no-fail-fast                         -> 0 failed
cargo test --features test-hooks --no-fail-fast   -> 0 failed；D 矩阵 62 passed / 0 ignored（Windows）
cargo clippy --all-targets --features test-hooks  -> exit 0
cargo fmt --check                                 -> 新增/重写文件无 Diff；全仓仍有 HEAD 既有漂移
```

- A17 约 261s（20 次 4s 受控到期 + 40 次版本搜索 + 40 次读回）。
- Unix-only 用例（A1u/A4b/A18）本机未执行。

## 4. 仍未做 / 已知边界

1. **Unix 用例未在本机运行**：仅保证 `#[cfg(unix)]` 分支编译。
2. **A21 屏障 15s 超时路径**未单独跑满；代码会写 `error` 并记 `test_barrier_timeout`，父进程据此失败。
3. **Windows 最终路径 `NotFound`/`Other` 分支**已映射，但端到端用例只覆盖 `AccessDenied`。
4. **A17 锁时长 p50/p95** 未测；只逐次断言释放与内容/哈希一致性。
5. **全仓 `cargo fmt --check` 仍失败**：HEAD 未改动文件在当前 rustfmt 下有 Diff；本轮只格式化新增/重写文件。
6. **`observe_root` 仍不改变主码**：按 v6 §7.1 作为独立 structural blocking 信号落在 `detail.carrier.signals[]`，不覆盖已有 carrier/DB/ref 主码。

## 5. 变更文件（相对 `63ab8fd`）

```text
 agent-memory/src/recall/carrier.rs          |  83 ++++++------
 agent-memory/src/recall/providers/hermes.rs |  32 +++-
 agent-memory/tests/recall_hermes_carrier.rs | 217 +++++++++++++++++++++++----
 3 files changed, 263 insertions(+), 69 deletions(-)
```

## 6. 会话摘要（6 行内）

- O2 现在保留最终路径与可选 File ID；File ID 缺失只降级，不丢路径；根外 O2 可阻断（端到端用例）。
- A17 写者在同一事务内更新会话版本与消息版本；读者在快照后等待一次提交并断言 title/snippet 版本一致。
- `observe_root` 的整树违规写入 `detail.carrier.signals[]` 的 structural blocking 信号，并保留 `side_effects`。
- Windows D 矩阵 62 passed / 0 ignored；两套 cargo test 0 failed；clippy 0；新增文件 fmt clean。
- 未推送、未升版本；Unix-only 用例与 A21 超时路径仍未在本机执行。
