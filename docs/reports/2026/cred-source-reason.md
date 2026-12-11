# 源级 reason 标注（AM-CRED-SOURCE-MARK-20261208）

- 日期：2026-12-08
- 范围：只改 AM 仓；未升版本、未发布、未装机
- 约束：旧配置行为不变，未知键仍拒绝

## 摘要（6 行）

1. `sources[]` 新增可选 `reason`（1–200 字符，所有 `kind` 接受），仅记录配置意图，不改变索引与查询行为。
2. `index-health --json` 顶层输出 `reason`；`memory_search` 的 `source_status[]` 新增可省略的 `reason`。
3. 配置侧 `reason` 与运行时 `detail.reason` 分开，前者是“为什么这样配”，后者是“这次为什么失败/回退”。
4. 空白、非字符串、超长分别报 `empty_value` / `invalid_type` / `too_long`；安装器同步接受并保留该字段；未加 `reason` 时旧配置和输出不变。
5. `codex` 源只读 `<root>/sessions`、`<root>/state_5.sqlite`、`<root>/session_index.jsonl`，不读 `~/.codex/auth.json`；因 `auth.json` 关闭 codex 索引属于理由错位。
6. `kb` 源本就不可索引，`index:false` 对它无效；若容器内确有 `sk-`，`index:false` 不阻止 `ask.py` 实时读取，需 `enabled:false` 或轮换/清除凭据。

## 1. 改动

### 1.1 配置解析与校验

- `agent-memory/src/recall/config.rs`
  - `SourceConfig` 增加 `reason: Option<String>`。
  - `sources[]` 的已知键集合加入 `reason`（所有 `kind` 通用，不再按 kind 单独放行）。
  - 新增 `parse_source_reason`：
    - 非字符串 → `sources[n].reason` / `invalid_type`
    - 空白（含全空格）→ `empty_value`（省略该键即可，不写空字符串）
    - 超过 200 个字符 → `too_long`（按字符数，不按字节；200 个汉字可通过）
    - 其余按原样保存，不做裁剪。
  - 未知兄弟键仍走原有 `reject_unknown`，没有放宽为任意键。

### 1.2 查询侧可见

- `agent-memory/src/recall/contract.rs`
  - `SourceStatus` 增加 `reason: Option<String>`，`skip_serializing_if = "Option::is_none"`；未配置时键不出现。
  - 新增 `with_reason`。
- `agent-memory/src/recall/search.rs`
  - 组装 `source_status` 时按 `source_id` 取配置中的 `reason` 并写入；未配置则不写。
  - 显式请求一个 `enabled:false` 的源时，`unconfigured` 条目同样保留其 `reason`。
- `agent-memory/src/recall/fulltext/freshness.rs`
  - `health_report_with_path`（`index-health --json` 的实现）在 `source_id`/`source_kind` 之后写入顶层 `reason`；不存在则整段输出不变。

### 1.3 安装器校验

- `assets/scripts/recall_onboarding.py`
  - `sources[]` 的允许键加入 `reason`，否则重装/升级会在 `load_config` 处把含 `reason` 的配置判为 `unknown keys` 而失败。
  - 同步校验：非字符串、空白、超过 200 字符分别拒绝；长度按 Python 字符数，与 Rust 的字符数一致。
  - 重写配置时保留既有 `reason`（`build_config` 复制现有 source 字典后 `update`，不会删除该键）。

### 1.4 文档与变更记录

- `docs/recall.md`：在 `agent-memory index` 的源配置一节加入 `reason` 说明、推荐值与示例，并说明它和 `detail.reason` 的区别。
- `docs/CHANGELOG.md`：新增 2026-12-08「源级 reason 标注」。

### 1.5 测试

- 新增 `agent-memory/tests/recall_source_reason.rs`（6 个测试）。
- `agent-memory/tests/recall_config_v2.rs`：新增 `onboarding_accepts_and_preserves_source_reason`，验证安装器接受、保留 `reason`，并拒绝空白/超长值。
- `agent-memory/tests/recall_opencode.rs`：`source_status` 形状白名单加入 `reason`；原断言“未配置时键集合仍为 `source_id/status/detail`”保留，直接验证兼容性。
- `agent-memory/src/recall/providers/device.rs`、`agent-memory/tests/recall_hermes_carrier.rs`：结构体字面量补 `reason: None`。

## 2. 兼容性

- **旧配置**：`recall.json` 无 `reason` 时可正常加载，`reason = None`。
- **旧输出**：`index-health --json` 不添加键；`source_status[]` 不添加键，序列化结果与改前一致（`recall_opencode.rs` 的精确键集合断言仍通过）。
- **契约**：`reason` 是新增可选键，不放宽任何已冻结的 `detail` 键集合；`DETAIL_KEYS` 未改。`CONTRACT_VERSION` 保持 4：未配置时新键不出现，既有精确键集合断言通过。
- **安装器**：`recall_onboarding.py` 与 Rust 校验同步；含 `reason` 的配置可重装，字段在重写后保留。
- **校验**：未知键仍拒绝；`reason` 只在源对象内被接受。
- **行为**：`reason` 不参与索引、搜索、过滤、排序或退出码。

## 3. 测试矩阵

| 场景 | 断言 | 用例 | 结果 |
|---|---|---|---|
| `reason` 被接受并出现在 `memory_search.source_status[]` | `reason == "credential-bearing"`，同条目 `detail.reason == "INDEX_REQUIRED"`，两者不互相覆盖 | `reason_reaches_memory_search_source_status` | PASS |
| 显式请求已禁用源 | `status == unconfigured`，`reason == "manual-opt-out"` | `a_disabled_source_explicitly_requested_keeps_its_reason` | PASS |
| 动机配置：kb/codex + `index:false` | 两个源都接受并保存 `reason`，codex `index == false` | `the_motivating_kb_and_codex_entries_accept_reason` | PASS |
| `index-health --json` 带出 `reason` | `status == missing_index`，顶层 `reason == "credential-bearing"` | `index_health_json_carries_the_configured_reason` | PASS |
| 无 `reason` 时输出不变 | `index-health` 无 `reason` 键；`source_status` 无 `reason` 键 | `output_is_unchanged_when_reason_is_absent` | PASS |
| 安装器重装含 `reason` 的配置 | 退出 0，重写后 `reason`/`index:false` 保留 | `onboarding_accepts_and_preserves_source_reason` | PASS |
| 安装器拒绝非法值 | 空白 → `must not be blank`；201 字符 → `at most 200 characters` | 同上 | PASS |
| 未知键仍拒绝 | `sources[0].note` → `unknown_key` | `reason_validation_keeps_unknown_keys_rejected` | PASS |
| 空/空白/非字符串/超长 | `empty_value` / `empty_value` / `invalid_type` / `too_long` | 同上 | PASS |
| 200 字符边界 | 200 个汉字接受，201 个拒绝 | 同上 | PASS |
| `source_status` 旧形状 | 未配置时仍只有 `source_id/status/detail` | `recall_opencode.rs` 既有断言 | PASS |

执行结果：

```powershell
cargo test --offline --test recall_source_reason
# 6 passed; 0 failed

cargo test --offline --test recall_config_v2
# onboarding 3 个测试通过

cargo test --offline --tests
# 全量测试各目标均 test result: ok，无 failed
```

说明：仓库基线在本机 `rustfmt 1.10.0-stable` 下原本就有大量与本次无关的格式差异（`src/archive/mod.rs`、`src/attachment.rs`、`tests/support/*` 等），因此 `cargo fmt --check` 不是本次可用的通过门禁；新增测试文件已单独用 `rustfmt` 格式化，改动片段按周围风格手写。

独立复核发现并已修复：安装器 `recall_onboarding.py` 的源键白名单未同步 `reason`，会导致重装/升级把合法配置判成未知键；现已加入白名单与同等校验，并补了回归测试。第二轮独立复核结论为 PASS。

## 4. 判断一：codex 不读 `auth.json`

**结论：确认不读。把 `auth.json` 里有 JWT 作为关闭 codex 索引的理由，属于理由错位（过度保守，且没打到真实风险点）。**

代码路径：

- `src/recall/providers/codex.rs:305` `codex_storage_dir`：显式 `storage` 做根内 remap，否则只取 `<root>/sessions`。
- `src/recall/providers/codex.rs:312` `codex_db_path`：显式 `db` 做根内 remap，否则仅当 `<root>/state_5.sqlite` 存在时读取。
- `src/recall/providers/codex.rs:330` `load_titles`：只读 `<root>/session_index.jsonl` 与上述 db。
- `src/recall/providers/codex.rs:342` `collect_rollout_files`：只递归 `storage` 下的文件，并用 `codex_rollout_file::is_rollout_file` 过滤（`*.jsonl` / `*.jsonl.zst`）；`auth.json` 既不位于 `sessions` 下，扩展名也不是 `.jsonl`。
- `src/codex_rollout_file.rs:36`：`is_rollout_file` 只接受 `jsonl` 或 zst 载体。

夹具：

- `tests/recall_codex.rs:882` 的 `strict_snapshot_is_refused_without_copying_the_home` 在 Codex home 根写入 `auth.json`（含 `secret`），随后 search/readback 只从 rollout 与 state db 产出，`tree_state` 证明没有复制任何文件。这是已有的、直接覆盖该路径的夹具。

真实风险提示：codex 的 **rollout 会话正文**可能包含用户粘贴或工具 dump 的凭据（`credential-triage.md` 已统计到案例）；该风险与 `auth.json` 无关。若因此决定不建索引，应把 `reason` 写成 `credential-bearing`，并明确“风险来自会话正文，不是 auth.json”。

另一个关键事实：`index:false` 只停缓存构建，不停实时扫描。想从召回面彻底移除，需 `enabled:false`；仅 `index:false` 只能避免凭据再落一份本地 FTS 副本。

## 5. 判断二：kb 维持 `index:false`

**结论：`index:false` 对 kb 没有实际作用，不能作为“防 `sk-` 进入召回”的控制；维持它不错误但也不正确——它既不伤害也不保护。**

依据：

- `SourceKind::Kb` 不在 `is_indexable()` 列表中（`src/recall/config.rs:77`），`agent-memory index` 对它始终是 `skipped_not_indexable`，`index` 字段根本不会被消费。
- KB provider 的 `search` 路径（`src/recall/providers/kb.rs:94`）不检查 `source.index`，实时调用 `ask.py` 并从容器返回片段。
- 因此，若主容器确实命中 2 处 `sk-`，`index:false` 既不会阻止 `memory_search` 返回包含该字符串的片段，也不会阻止 `memory_read` 回读。

建议：

1. 若这 2 处是真实凭据：轮换并清除/脱敏原文；这是唯一根治。
2. 若必须先从召回面隔离：`enabled:false`（并从 `source_order` 移除），而不是 `index:false`。
3. 若只是保留配置备注：可以写 `"reason": "credential-bearing"`，但不要把它当成安全边界。

## 6. 未做

- 未改 `memory_recent` 的 `source_status`（任务只要求 `memory_search`）。
- 未改 `agent-memory index` 的 `BuildReport.reason`（该字段已有“skip 原因”语义，避免与配置意图混淆）。
- 未改部署侧实际 `recall.json`，未重启 MCP，未重建索引。
