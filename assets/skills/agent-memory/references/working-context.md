# 受控可编辑工作态（TCF）与 `audit-tcf`

Task Context File（TCF）用于在多轮「实现 → 审计 → 返工」任务中承接可原地演进的工作态，与不可变冷层（Archive、仓库源码、`learning.db`）分工协作。TCF 永远是派生工作态，不替代原文、不自动晋升入学习库或知识库。

## 目录布局与编码约定

`--tcf-root` 固定指向受保护的 `.am-context` 根目录本身（典型位置 `<workspace>/.am-context`，不可为符号链接或其它目录名），只允许两种相对布局：

```text
<workspace>/.am-context/
  <task_id>/main.tcf.md                 # 当前任务写者维护的主工作上下文
  <task_id>/actors/<actor_id>.tcf.md    # worker / reviewer 独立只写的个人切片
```

- **受限标识字符集**（`task_id` 与 `actor_id` 通用，避免 Windows `:` 冲突）：匹配 `^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$`，禁止连续 `..`、禁止以 `.` 结尾、禁止 Windows 保留设备名（`CON`/`PRN`/`AUX`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`，忽略大小写）。例：`opencode-ses_abc123`、`codex-gpt-r1`（注意：`learning task` 的 `--actor` 仍沿用 `<host>:<session>`，写进 TCF frontmatter 与文件名时改用 `-`）。
- **编码与体积**：UTF-8 **无 BOM**、**LF** 行尾（禁 `\r` / NUL）、Frontmatter 与 `## Verified Facts` 禁止 `\t` 与行尾空格；软预算 **≤ 12 KiB**，硬读取上限 **4 MiB**。
- **Git 与索引隔离**：Git 仓库在本地 `.git/info/exclude` 追加 `.am-context/`；`recall.json` 的 `docs` / `memfiles` / `host_instr` 源不得包含 `.am-context`。

## TCF 冻结行文法

```markdown
---
tcf_version: 1
task_id: <candidate_id>
actor_id: <受限标识>
role: orchestrator
updated_at: 2026-12-04T20:50:00+08:00
---

## Verified Facts

- 阈值在 7ms 与 2026-12-04 锁定 [ref: file:src/config.rs#L10-L25]
- 版本 v0.2.6 共 7 条校验 [ref: file:docs/spec.md#L1-L40]

## Working Ledger

（自由演进区：当前状态、探索记分板、死胡同、折叠后的返工记录、跨会话 `memory_read` 线索与下一步计划。）
```

**结构规则（任一违反触发 `audit-tcf` 退出 2）**：

1. **Frontmatter**：首行与闭合行精确为 `---`，精确包含 5 个键：`tcf_version`（`1`）、`task_id`、`actor_id`、`role`（`orchestrator` | `worker` | `reviewer`）、`updated_at`（RFC 3339），且必须与实际打开句柄对应的磁盘真实目录/文件名大小写精确一致。
2. **`## Verified Facts` 结构**：紧跟 frontmatter（中间仅允许 0 字节空行），不允许围栏代码块或除紧随其后的唯一 `## Working Ledger` 外的任何 `## ` 标题；每条非空行必须以 `- ` 开头，后接非空 claim 与至多 8 个尾置 `[ref:<inner>]`，不得有行尾空格、空 claim、未闭合 `[ref:` 或在 ref 后追加正文。
3. **`## Working Ledger` 结构**：可选且至多出现 1 次；允许 `\t`、尾随空格与自由草稿，但围栏代码块必须成对闭合（未闭合退出 2，`TCF_UNCLOSED_FENCE`），围栏外禁止再次出现精确行 `## Verified Facts` 或 `## Working Ledger`（重复退出 2，`TCF_DUPLICATE_SECTION`）。

**事实与引用核验规则（任一不通过触发 `audit-tcf` 退出 1，仍输出完整 JSON 报告）**：

1. **首版仅接受 `file:` 引用**：每条 fact 须带 1..=8 个合法 `[ref: file:<rel>[#L<start>[-L<end>]]]`；无引用报 `unreferenced_fact`，空/畸形 payload 报 `invalid_ref_syntax`，非 `file:`（如 `archive-record:`、`http://`）报 `unsupported_ref_kind`，路径逃逸/缺失/越界/多硬链接/指向 `.am-context` 自证均记为引用失败。跨会话历史线索（`archive-record:`）留于 `## Working Ledger` 由人工/独立评审按 `memory_read` 核验。
2. **实体锚点与精确防复燃**：每条 fact 须至少抽出 1 个机械实体（日期、版本、带单位数值、计数、标识符或裸数值），纯中文无锚点行报 `zero_extracted_items`（退出 1）；每个实体须在至少 1 个单条 ref 内独立命中（不跨 ref 拼接）；传入 `--learning-root` 时若归一化 claim 精确命中当前 `rejected` 结论报 `rejected_claim_match`（退出 1）。

## 单协调者串行四步交接协议

`learning task claim` 为追加式事件、不带并发 CAS 锁，因此同一任务的所有权变更须由单一协调者串行触发：

1. **登记任务**（`--root` 显式传 `<learning_root>`，如 `<user-home>/.agent-memory/learning`）：

```bash
"<user-home>/.agent-memory/bin/agent-memory" learning task create \
  --root "<learning_root>" \
  --claim "[project:<repo_name>] <简短任务目标>" \
  --actor "<host>:<session_a>"
```

取返回的 `candidate_id` 作为 `task_id`，创建 `<workspace>/.am-context/<task_id>/main.tcf.md`。

2. **步 1（交出冻结）**：写者 `actor_a` 完成最后一次原子保存，计算 `expected_tcf_sha256 = sha256(main.tcf.md)`，并读取 `task show` 的顶层 `.owner` 与 `.last_event.event_seq`，随后冻结自身写入：

```bash
"<user-home>/.agent-memory/bin/agent-memory" learning task show \
  --root "<learning_root>" \
  --candidate-id "<task_id>"
```

3. **步 2（接手前核验）**：接手方 `actor_b` 收到 `(learning_root, workspace_root, task_id, expected_owner, expected_event_seq, expected_tcf_sha256)` 后，复查 `task show` 与磁盘 `sha256(main.tcf.md)`；任一不符立即暂停交回用户。

4. **步 3（接手登记与后验）**：

```bash
"<user-home>/.agent-memory/bin/agent-memory" learning task claim \
  --root "<learning_root>" \
  --candidate-id "<task_id>" \
  --actor "<host>:<session_b>" \
  --note "handoff_from=<actor_a> seq=<expected_event_seq> tcf=.am-context/<task_id>/main.tcf.md sha256=<expected_tcf_sha256>"
```

记下返回的 `claimed_seq = .event_seq`，立即复读 `task show` 并同时核验三项：
- 顶层 `.owner == <actor_b>`；
- 顶层 `.last_event.event_seq == claimed_seq`、`.last_event.kind == "claim"` 且 `.last_event.actor == <actor_b>`；
- 目标任务自身 `.events[]` 中，严格位于 `(expected_event_seq, claimed_seq)` 开区间内的事件为空。

> **全局序号跨任务示例（`seq 8 → 10`）**：`event_clock` 由整个 `learning.db` 共享。若任务 A 交出时 `expected_event_seq = 8`，期间无关任务 B 写入 1 条事件占去 `seq = 9`，随后任务 A 的 `task claim` 返回 `claimed_seq = 10`（`10 > 8 + 1`）。此时复读任务 A 的 `task show`，其 `.events[]` 仅含 `8` 与 `10`、开区间 `(8, 10)` 内无夹入事件，**后验正常通过**；仅当任务 A 自身 `.events[]` 在 `(8, 10)` 内出现其它事件（如意外抢占 `seq = 9`）才判定失败暂停。

5. **步 4（复用记账与回滚）**：实际产出验证结果后，治理/协调侧按 `learning reuse --root "<learning_root>" --candidate-id "<task_id>" --task "<task_id>" --outcome <pass|fail> --actor "<actor_b>" --client-seq <n> --idempotent --notes "tcf=.am-context/<task_id>/main.tcf.md sha256=<new_tcf_sha256>"` 记账；取消任务则执行 `learning task abandon --root "<learning_root>" --candidate-id "<task_id>" --actor "<actor>" --reason "<原因>"`。

## `audit-tcf` 只读机械验真

```bash
"<user-home>/.agent-memory/bin/agent-memory" audit-tcf \
  --tcf "<workspace>/.am-context/<task_id>/main.tcf.md" \
  --tcf-root "<workspace>/.am-context" \
  --workspace "<workspace>" \
  --learning-root "<learning_root>" \
  --json
```

Windows PowerShell 用调用符 `&`：

```powershell
& "$HOME\.agent-memory\bin\agent-memory.exe" audit-tcf `
  --tcf "<workspace>\.am-context\<task_id>\main.tcf.md" `
  --tcf-root "<workspace>\.am-context" `
  --workspace "<workspace>" `
  --learning-root "$HOME\.agent-memory\learning" `
  --json
```

- **严格白名单**：
  - `--tcf <path>`：必填，**可重复传入 1..=64 次**（全量校验）；
  - `--tcf-root <dir>`：必填单值（不可重复），必须为非链接的真实 `.am-context` 目录；
  - `--workspace <dir>`：可选单值（不可重复），不得等于/落入 `--tcf-root` 或任意 `.am-context` 祖先；
  - `--learning-root <dir>`：可选单值（不可重复），仅启用精确 `rejected` 防复燃；
  - `--json`：可选无值标志（不可重复）；
  - 无 `--out` / `--limit` / `--sample`；未知参数、重复单值参数、缺值（含紧跟以 `-` 开头的选项）或非 UTF-8 参数均直接退出 2。
- **退出码合同**：
  - `0`：全部 fact 通过（`ok: true`，`verifies: "entity_grounding_only"`；可见性标记与超 12 KiB 提醒仅写入 `warnings[]`，不阻断）。
  - `1`：至少 1 条 fact 失败（含无引用 `unreferenced_fact`、坏引用 `invalid_ref_syntax` / `unsupported_ref_kind` / `unresolvable_ref` / `workspace_not_supplied` / `path_escape` / `ref_self_attestation` / `ref_multi_hardlink_rejected` / `line_range_out_of_bounds` / `ref_too_large` / `ref_binary_or_non_utf8` / `source_budget_exceeded`、零抽取 `zero_extracted_items`、实体未命中 `items_ungrounded` 或精确命中已否决 `rejected_claim_match`）；stdout 输出完整自洽 JSON 报告。
  - `2`：仅限参数、布局、结构、身份不一致、重复分区、未闭合围栏或后端/IO 错误（`INVALID_USAGE` / `WORKSPACE_INSIDE_TCF_ROOT` / `TCF_INVALID_LAYOUT` / `TCF_INVALID_STRUCTURE` / `TCF_IDENTITY_MISMATCH` / `TCF_DUPLICATE_SECTION` / `TCF_UNCLOSED_FENCE` / `LEARNING_DB_ERROR` / `IO_ERROR`）；stdout 为空，stderr 输出单行结构化 JSON `{"ok":false,"command":"audit-tcf","code":"...","error":"..."}`。
- **调用方门禁核对**：自动化调用方必须同时校验：
  1. 退出码 `0`、`report.command == "audit-tcf"`、`report.files_checked == 传入 --tcf 数`；
  2. 逐项比对 `report.files[]` 中每项的 `(path, tcf_sha256)` 与预期输入清单完全一一配对，且无重复项或静默替换。

## 实战提示与防污染纪律

1. **读写 TCF 走文件工具，禁用 shell heredoc / 重定向**：PowerShell 重定向易写入 UTF-16 或 UTF-8 BOM 与 CRLF，shell heredoc 易转义破坏格式；一律使用宿主文件读写工具，确保无 BOM、纯 LF、无尾随空格。
2. **接手时原地覆盖并折叠旧待办**：每次迭代在 `## Working Ledger` 原地更新状态、合并已完成项与过时分支，将 `main.tcf.md` 控制在 12 KiB 软预算内，避免当成追加日志越写越长。
3. **`learning task create --claim` 建议 ≤ 40 字**：使用 `[project:<repo>] <一句话目标>`，只记任务标题；交接 `--note` 与对话消息只写简短增量与 `sha256`，禁止把 TCF 整段粘贴进对话正文或 `claim`（防止污染 `memory_recent --brief` 与实时对话语义向量）。
4. **注意三层防污染边界**：`.am-context` 不进入静态 `docs` / `memfiles` / `host_instr` 源；文件工具读写 TCF 会按宿主转录进入实时 FTS5 的 `tool_input` / `tool_output`（不进入实时对话语义向量）；禁止在 `learning ingest` 中以 TCF 路径作为 `evidence[].ref`。
