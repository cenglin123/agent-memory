# AM-P0 返工 4 报告（AM-P0-REWORK-4-20261204）

对象：第四轮审计 `0c67eda` 的 FAIL 裁决（`p0-audit4.log`）。  
本轮只剩 1 条 (a)：`index-health` 在“已确认缺失 + 索引 `MAX(ts)=0`”时仍返回 `ok/0`。**不声称通过审计**。未升版本、未打包、未发布、未装机、未推送。

---

## 1. 计划同步

更新 §0.8 第 5 条：已确认的源侧 missing identity 优先于 `min_kind_rows`/`established_days` 及 `no_index_clock` 等时间戳缺失分支；索引有行但 `MAX(ts)=0` 也必须阻断并退出 8。

---

## 2. 条目 → 修复位置 → 用例

| 审计条目 | 修复位置 | 对应用例 |
|---|---|---|
| `confirmed` 缺失状态被 `no_index_clock` 提前返回掩盖，`index-health` 退出 0 | `src/recall/fulltext/freshness.rs::compute_one`：把 `if confirmed { state=stale; reason=...; return }` 移到 `index_newest <= 0`（`no_index_clock`）之前；确认缺失不再依赖时间戳分支 | `confirmed_missing_identity_outranks_a_missing_index_clock`：索引有行、`doc_keys.ts` 全为 0、源侧 identity 缺失 → CLI 退出 8、`status=stale`、`confirmed=true`、`affected_sessions>=1`；原有 `confirmed_missing_identity_outranks_low_row_thresholds` 与休眠/低行数用例保留 |

---

## 3. 自检

- `cargo test --no-fail-fast`：全部 target 通过，0 failed。
- `cargo test --no-fail-fast --features test-hooks`：全部 target 通过，0 failed。
- `cargo clippy --all-targets`：无 error（仅既有 `Ordering` warning）。
- 修改文件已 `rustfmt`。
- 未执行：升版本、打包、发布、装机、远端推送、真实 live 全量回补。

---

## 4. 仍待跟进（不阻断本轮）

- **Unix 恢复身份**：`SQLITE_FCNTL_HAS_MOVED`（SQLite 对打开 fd 的 fstat）与路径取身份分两步，弱于 Windows 的真实 HANDLE；审计列为 (b)，后续可改为直接 fstat 连接 fd。
- 真实 live 全量回补仍未执行；需受权窗口按 S7/§10 执行并保存数据。
- `index_reasoning` 未实现；`--include-blobs` 仍显式拒绝；`probe_max_ms` 无超时夹具。

---

## 5. 会话内 6 行摘要

1. 计划更新：confirmed 优先于 `min_kind_rows`/`established_days`/`no_index_clock`。
2. `compute_one` 把 confirmed 的 stale 返回移到缺时间戳检查之前。
3. 新增 CLI 回归：索引有行但 `MAX(ts)=0` + 源侧确认缺失 → 退出 8、stale、受影响会话。
4. 原有低行数与休眠/纯聊天误报用例保留并通过。
5. 默认与 test-hooks 测试全绿，clippy 无 error。
6. Unix 身份与真实 live 回补仍按 (b)/后续窗口跟进，不声称通过审计。
