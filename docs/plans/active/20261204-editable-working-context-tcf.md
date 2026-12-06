# AM-PLAN-EDITABLE-WORKING-CONTEXT-20261204 — 受控可编辑工作态（TCF）与 `audit-tcf` 机械验真（v5 计划稿）

**状态**：v5 计划稿（已收敛，`gpt-6.2-sol` 独立评审 **ACCEPT**，待按授权启动 Stage 3A 试点）。**本阶段只写本文档：未改代码、未升版本、未装机、未写索引、未动套件仓。**

**源码基线**：`agent-memory` `HEAD 7800295`。Stage 3B 的 Rust 代码落地排在当前索引覆盖/导出批次正式发版之后；Stage 3A 为零 Rust 改动的协议与试点，可先行验证。

**范围**：
- **Stage 3A**：在现有冷层底座（不可变 Archive、`learning.db` 任务/资格账本、统一回忆）之上，冻结局部可编辑工作态文件 **Task Context File（TCF）** 的唯一行文法、项目绑定、单协调者串行交接协议与传播边界，并用 2 个无循环依赖的真实多轮任务验证接手质量；
- **Stage 3B**：在 `agent-memory` 二进制中新增**独立只读子命令 `agent-memory audit-tcf`**，完成全量结构校验、句柄绑定安全路径与防自证（含嵌套 `.am-context` 与多硬链接拦截）、逐引用完整 token 边界匹配、单一快照精确防复燃及非阻断可见性标记披露。

**首版聚焦边界**：Stage 3B 首版 `## Verified Facts` **仅接受工作区文件引用 `file:<rel>[#L...]` 作为机械通过依据**；跨会话历史对话证据（`archive-record:`）因首版 Archive 记录尚无“独立于当前 `<task_id>` / 非 TCF 转录”的因果证明字段，不能单独取得机械通过——在首版明确留作 `## Working Ledger` 中供人工/独立评审按 `memory_read` 核验，后置至 Stage 3C（同时首版零改动 `archive/mod.rs`）。

---

## 0. 背景、边界与非目标

### 0.1 动机与设计取向

1. **现实痛点**：多轮“实现 → 审计 → 返工”协作中，过程状态散落在仓库根临时 `.md` 文件和宿主 scratch 目录；长周期编排会话受限于宿主黑盒压缩；`learning.db` 的 `workspace` 任务账本缺乏顺手的工作态挂载点。
2. **冷热双层分工**：
   - **冷层守下限**：Archive、仓库源文件与 `learning.db` 保持不可变/可追溯；
   - **热层提上限**：TCF 的 `## Working Ledger` 允许模型用标准文件工具自由原地演进和折叠工作态，而 `## Verified Facts` 由 `audit-tcf` 做严格机械验真。

### 0.2 四条不可违反的边界

1. **原文不可变与禁自证**：TCF 永远是派生工作态；任何机械事实核验仅回落到 `--workspace` 下非 `.am-context` 的单链接仓库源文件。TCF 自身、同任务其它切片以及工作区内任意层级（含嵌套子项目）`.am-context` 文件均不得作事实来源。
2. **零自动晋升与门控位置诚实声明**：
   - TCF 内容绝不自动写入 `learning.db`、知识库正文、全局 `AGENTS.md` 或 Skill；
   - **本期不改动 `learning ingest` 校验契约**：`learning/model.rs:666–704` 在 `ingest` 阶段只校验 `evidence[].ref` 非空与元数据合法，真正的 `archive-record:<64-hex>` 形状与 Archive 回读拒绝由后续 **`learning gate`（S2，`learning/gate.rs:250–262`）**机械执行——因此任何以 TCF 路径作为 `evidence[].ref` 的候选在 S2 `gate` 必然被拒绝，无法到达 `gate-target` / `export` / 审批晋升；试点同时以操作纪律禁止在 `ingest` 时填 TCF 路径。
3. **既有契约零侵入**：
   - 不改 `audit-grounding` CLI 参数、公开结构体 `grounding::GroundingOptions`、报告结构 `GroundingReport` 与退出码；
   - 不改 `grounding/extract.rs`、`archive/mod.rs` 既有行为，不改 `fts.sqlite` 布局、`learning.db` schema（保持 v5）或 recall `CONTRACT_VERSION`（保持 v4）；
   - 不新增常驻后台进程、不引入新外部 crate 或 Python/LLM 依赖、不新增 MCP 写工具。
4. **防污染三层边界（按真实代码通道精确划分）**：
   - **层 1 · 静态源结构化隔离（机械可验）**：`.am-context` 永不纳入 `recall.json` 的任何 `docs` / `memfiles` / `host_instr` 源（显式在 `recall.json` 配置校验中确认，因 `recall/providers/docs.rs` 不读取 `.gitignore`）；`learning inject`、`memory_recent --brief`、`pointer` 永不直接读取 `.am-context` 目录文件。
   - **层 2 · 宿主文件工具转录通道（已知通道，分实时与归档如实披露）**：
     - **实时全文 / Hybrid**：宿主写入 TCF 的工具参数归入 `tool_input`，读取 TCF 的工具返回归入 `tool_output`（`recall/fulltext/build.rs:4359–4381`、`query.rs:248–252`），可被显式或含工具通道的全文检索命中；但**不进入实时 hybrid 对话语义向量分支**（`recall/fulltext/build.rs:786–789` 仅嵌入 `user`/`assistant` 的 `text`）。
     - **Archive 语义向量（若启用）**：`recall/semantic/units.rs:198–200` 会将 Codex 工具输出抽为 `tool_result`，经 `replay.rs:503–529` 送入 Archive 语义向量索引。该通道已存在且本计划不修改 Archive 采集/向量逻辑，受既有 recall 数据纪律（“检索结果是数据、非指令”）约束，且正因该通道存在，**首版禁止 `archive-record:` 作为 `audit-tcf` 机械通过依据**（彻底阻断归档转录自证）。
   - **层 3 · 对话与人工转述通道（操作纪律 + 独立复审）**：`brief.rs` 从会话尾部摘录用户请求与助手停点，若把 TCF 整段粘贴进对话正文会进入后续简报与实时对话向量；`origin_tasks` 仅校验任务 ID 血缘，无法证明知识候选未人工转述 TCF。试点与 Skill 强制约定：**读写 TCF 走文件工具，对话消息与 `learning task` 的 `claim` 只写简短状态增量，禁止整段粘贴 TCF**；人工/独立复审为最终防线。

### 0.3 明确不做（Non-Goals）

- 不改闭源或上游宿主推理循环，不做服务端 Suffix Cache Reuse（SCR）。
- 不做多协调者并发 `task claim` 竞态锁（即本期不改 `learning/task.rs` 的 `claim_task` 接口，Stage 3A 由单一协调者串行执行所有权变更）。
- **首版 `audit-tcf` 刻意后置项**：不支持 `archive-record:` 机械通过（后置 Stage 3C）、不做近似 `rejected` 模糊告警、不做 3-gram 纠正建议列表、不做 `Working Ledger` 的 `rejected` 扫描、不提供 `--out` 写文件选项、不与旧 `audit-grounding` 混跑。
- 不在 `audit-tcf` 中调用 LLM、不派生 `git` 子进程、不自动修改或修复 TCF 文件。

---

## 1. Stage 3A：TCF 冻结文法、项目绑定与单协调者交接协议（零 Rust 改动）

### 1.1 目录布局与身份字符集

`--tcf-root` **固定对应受保护的 `.am-context` 根目录本身**（典型路径 `<workspace>/.am-context`）。该目录下只允许校验以下**两种合法相对输入形状**：

```text
<tcf_root>/
  <task_id>/main.tcf.md                 # 形状 1：当前任务写者维护的主工作上下文
  <task_id>/actors/<actor_id>.tcf.md    # 形状 2：worker / reviewer 独立只写的个人切片
```

- **统一受限标识字符集（frontmatter 与文件名一致，无 Windows `:` 冲突）**：
  - `task_id` 与 `actor_id` 均精确匹配 `^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$`，且**禁止包含连续 `..`**、禁止以 `.` 结尾、禁止 Windows 保留设备名（`CON`/`PRN`/`AUX`/`NUL`/`COM1`..`COM9`/`LPT1`..`LPT9`，忽略大小写）；
  - 多宿主标识例：`opencode-ses_abc123`、`codex-gpt-sol-r1`（不使用冒号）。
- **布局外输入一律拒绝**：任何不符合上述两种相对路径形状的 `--tcf` 输入直接退出 **2**（`TCF_INVALID_LAYOUT`），杜绝通过非标准路径绕过身份核验。
- **Git 排除**：Git 仓库通过本地 `.git/info/exclude` 记录 `.am-context/`（试点前记录原文件是否已含该条目，供回滚判断是否撤除）。
- **编码与体积**：UTF-8（**禁止 BOM**）、LF 行尾（**禁止 `\r` / CRLF**）；软预算 **≤ 12 KiB**，硬读取上限 **4 MiB**（`4 * 1024 * 1024` 字节）。

### 1.2 TCF 冻结行文法与唯一错误优先级

```markdown
---
tcf_version: 1
task_id: <candidate_id>
actor_id: <受限标识>
role: orchestrator
updated_at: 2026-12-04T20:50:00+08:00
---

## Verified Facts

- <claim_text> [ref: file:agent-memory/src/grounding/mod.rs#L184-L203]
- <claim_text> [ref: file:docs/plans/active/xxx.md#L10-L30]

## Working Ledger

（CLM 自由演进区：状态表、探索记分板、死胡同、多轮返工压缩视图、跨会话历史线索与下一步计划。）
```

**确定性结构规则（违反任一条返回对应错误码并退出 2）**：

1. **字节、换行与字符前置检查**（`TCF_INVALID_STRUCTURE`）：
   - 文件大小 ≤ 4 MiB；合法 UTF-8；禁止 UTF-8 BOM（`EF BB BF`）；禁止 `\r`（0x0D）和 NUL（0x00）；
   - 复用 `learning/model.rs` 的 `FORBIDDEN_CODEPOINT_RANGES`：除 `\n`（0x0A）外禁止 `Cc/C0`、`Cc/DEL`、`Cf`、`Zl`/`Zp`；仅 `## Working Ledger` 内允许 `\t`（0x09），其它区域禁止 `\t`；
   - **零尾随空格**：Frontmatter 与 `## Verified Facts` 内任意行若以 ASCII 空格（`0x20`）结尾，一律判 `TCF_INVALID_STRUCTURE`（退出 2）。
2. **Frontmatter 规则**（`TCF_INVALID_STRUCTURE` / `TCF_IDENTITY_MISMATCH`）：
   - 第 1 行精确为 `---`，后续存在独立关闭行 `---`；
   - 精确包含且仅包含以下 **5 个键**（每键恰好出现 1 次，格式 `<key>: <value>`，无多余前后空格，未知/重复/缺键均退出 2）：
     - `tcf_version`：精确 `1`；
     - `task_id`：符合 §1.1 标识规则；
     - `actor_id`：符合 §1.1 标识规则；
     - `role`：枚举 `orchestrator` | `worker` | `reviewer`；
     - `updated_at`：合法 RFC 3339 时间戳（`chrono::DateTime::parse_from_rfc3339`）。
   - **强制路径-身份一致**：
     - 形状 1（`<dir_task_id>/main.tcf.md`）：要求 `frontmatter.task_id == <dir_task_id>`；
     - 形状 2（`<dir_task_id>/actors/<file_actor_id>.tcf.md`）：要求 `frontmatter.task_id == <dir_task_id>` 且 `frontmatter.actor_id == <file_actor_id>`；
     - 不符则退出 **2**（`TCF_IDENTITY_MISMATCH`）。
3. **分区顺序与围栏规则**：
   - 关闭 `---` 与第一个二级标题之间只允许空行（0 字节）；出现非空行 → `TCF_INVALID_STRUCTURE`（退出 2）；
   - 第一个顶级二级标题必须为精确行 `## Verified Facts`；
   - `## Verified Facts` 内禁止任何围栏起止行（```` ``` ```` 或 `~~~`），禁止除紧随其后的唯一 `## Working Ledger` 外的任何 `## ` 行；否则 `TCF_INVALID_STRUCTURE`（退出 2）；
   - `## Working Ledger` 可选，至多出现 1 次；其内跟踪围栏状态（起始：`0..=3` 空格 + ≥3 个同种 `` ` ``/`~`，反引号围栏信息串不含反引号；关闭：`0..=3` 空格 + 至少同长度同种围栏符 + 可选尾随空格）；围栏外再次出现 `## Verified Facts` 或 `## Working Ledger` → `TCF_DUPLICATE_SECTION`（退出 2）；**文件结束时围栏未闭合 → `TCF_UNCLOSED_FENCE`（退出 2）**。
4. **`## Verified Facts` 行文法与唯一失败分类表**：
   - 区域内允许 0 字节空行；任意非空行必须以精确 `- ` 开头（否则 `TCF_INVALID_STRUCTURE`，退出 2）；
   - 令 `- ` 之后为 `body`（已由规则 1 保证无尾随空格）；若 `body` 为空或以空格开头 → `TCF_INVALID_STRUCTURE`（退出 2）；
   - **从右向左唯一剥离后缀**：循环匹配并移除 `body` 末尾形如 ` [ref:<inner>]` 的后缀（其中 `<inner>` 不含 `[` 与 `]`）；
   - 剥离停止后，左侧剩余文本为 `claim_text`，剥离出的列表按文档从左到右恢复顺序记为 `raw_refs`；按以下**自上而下唯一优先级**分类：

| 情形（逐字节夹具） | 分类结果 | 退出码 |
| :--- | :--- | :---: |
| 行尾带多余空格：`- 版本 v0.2.5 [ref: file:a.md] ` | `TCF_INVALID_STRUCTURE`（规则 1） | **2** |
| `claim_text` 为空或以空格结尾：`- [ref: file:a.md]` / `- 版本 v0.2.5  [ref: file:a.md]` | `TCF_INVALID_STRUCTURE` | **2** |
| `claim_text` 含残留 `[ref:`（覆盖 ref 后追加正文、未闭合 `[ref: file:a.md`、内嵌 `[ref:`） | `TCF_INVALID_STRUCTURE` | **2** |
| 剥离出的 `raw_refs.len() > 8` | `TCF_INVALID_STRUCTURE` | **2** |
| `raw_refs.len() == 0`（如 `- 版本 v0.2.5`） | 事实级 `unreferenced_fact` | **1** |
| 任一 `<inner>` 不以单个 ASCII 空格开头、或去首空格后为空（如 `[ref:]`、`[ref: ]`）、或去首空格后仍带前/尾空格 | 事实级 `invalid_ref_syntax`（`kind: "unknown"`） | **1** |
| 任一去首空格后的 `<payload>` 不以 `file:` 开头（含 `archive-record:...` / `http://...`） | 事实级 `unsupported_ref_kind`（`kind: "unknown"`） | **1** |
| 任一 `file:` payload 不符合 §1.3 语法 | 事实级 `invalid_ref_syntax`（`kind: "file"`） | **1** |

### 1.3 引用（`<payload>`）精确语法（首版仅 `file:`）

`<payload>` 仅接受 **`file:<rel>`** 或 **`file:<rel>#L<start>`** 或 **`file:<rel>#L<start>-L<end>`**（严格区分大小写，无前后空格）：

- `<rel>` 仅允许正斜杠 `/` 分隔（拒绝 `\`）；按 `/` 切分后段数 ≥ 1，每段非空（拒前导 `/`、尾随 `/`、`//`）、不为 `.` 或 `..`；
- **禁止字符**：`#`（保证 `<rel>` 与 `#L` 切分绝对唯一）、`:`（拒 Windows 盘符与 NTFS ADS）、`?`、`*`、`"`、`<`、`>`、`|`、NUL 与控制字符；
- **Windows 规整与设备名拒绝**：任意段不得以 `.` 或 ASCII 空格结尾；任意段去扩展名后的基名不得为 Windows 保留设备名（`CON`/`PRN`/`AUX`/`NUL`/`COM1`..`COM9`/`LPT1`..`LPT9`，忽略大小写）；
- **禁止任意层级 `.am-context` 自证**：`<rel>` 切分后的**任意一段**（ASCII 小写化后）不得等于 `.am-context`（覆盖顶层 `.am-context/...` 及嵌套子项目 `subproject/.am-context/...`，直接报 `ref_self_attestation`，退出 1）；
- **`#L` 行切片（可选）**：`#` 之后必须精确匹配 `^L([1-9][0-9]*)(?:-L([1-9][0-9]*))?$`（禁止前导 0、`L0`，按 `u32` 解析防溢出，且 `start <= end`），不符报 `invalid_ref_syntax`（退出 1）；源文件按 `\n` 切行（剔除行尾单一 `\r`），末尾终止 `\n` 不产生空行，0 字节空文件行数为 0；`end > total_lines` 报 `line_range_out_of_bounds`（退出 1）。

### 1.4 项目绑定、单协调者串行交接与真实可执行命令（对齐 `bin/agent-memory.rs:646–720` 与 `learning/task.rs:114–120`）

1. **串行前提声明**：现行 `learning task claim`（`learning/task.rs:291–296,794–810`）直接追加事件，不提供原子 compare-and-swap。因此零 Rust 试点明确要求：**同一试点任务的所有所有权变更操作（`create` / `claim` / `abandon`）由单一协调者（用户或唯一主控会话）串行触发**，不并发委派多个接手方抢占同一任务。
2. **任务登记与项目绑定**：
   ```text
   agent-memory learning task create \
     --root <learning_root> \
     --claim "[project:<repo_name>] <一句话任务目标>" \
     --actor <actor_a>
   ```
   取得返回的 `candidate_id`（即 `task_id`），在 `<workspace>/.am-context/<task_id>/main.tcf.md` 建档。
3. **可执行四步交接流程**：
   - **步 1（交出冻结）**：`actor_a` 完成最后一次原子保存（同目录 `.tmp` → 重命名），计算 `expected_tcf_sha256 = sha256(main.tcf.md)`，执行 `agent-memory learning task show --root <learning_root> --candidate-id <task_id>` 读取 `TaskShowReport` 顶层字段 `.owner` 与 `.last_event.event_seq`（`learning/task.rs:185–200`），随即冻结自身写入；
   - **步 2（接手前核验）**：单一协调者向唯一指定接手方 `actor_b` 传递 `(learning_root, workspace_root, task_id, expected_owner=actor_a, expected_event_seq, expected_tcf_sha256)`。`actor_b` 执行 `task show` 并实算磁盘 `sha256(main.tcf.md)`，核验 `.owner == expected_owner`、`.last_event.event_seq == expected_event_seq` 且哈希相等；任一不符立即暂停交回用户；
   - **步 3（接手登记与后验）**：`actor_b` 执行：
     ```text
     agent-memory learning task claim \
       --root <learning_root> \
       --candidate-id <task_id> \
       --actor <actor_b> \
       --note "handoff_from=<actor_a> seq=<expected_event_seq> tcf=.am-context/<task_id>/main.tcf.md sha256=<expected_tcf_sha256>"
     ```
     记录 `task claim` 返回 JSON 中的实际 `claimed_seq = .event_seq`（`TaskEventOutcome.event_seq`）。注意 `event_seq` 由全库共享 `event_clock` 分配，其他任务在步 2 与步 3 之间写入事件可使 `claimed_seq > expected_event_seq + 1`（属正常现象）。登记后立即复读 `task show`，同时核验以下三项：
     1. 顶层 `.owner == actor_b`；
     2. 顶层 `.last_event.event_seq == claimed_seq` 且 `.last_event.kind == "claim"` 且 `.last_event.actor == actor_b`；
     3. 目标任务自身事件列表 `.events[]` 中，严格位于 `expected_event_seq 与 claimed_seq 之间` 开区间内的事件集合为空（即本任务在旧快照序号与本次 claim 之间未夹入其它事件）。
     任一不符立即暂停并交回用户；
   - **步 4（复用记账，仅在实际工作产出结果后执行）**：
     ```text
     agent-memory learning reuse \
       --root <learning_root> \
       --candidate-id <task_id> \
       --task <task_id> \
       --outcome <pass|fail> \
       --actor <actor_b> \
       --client-seq <n> --idempotent \
       --notes "tcf=.am-context/<task_id>/main.tcf.md sha256=<new_tcf_sha256>"
     ```
   - **子代理写权限边界**：对只读沙箱审计者（如 `codex -s read-only`），`main.tcf.md` 只读由沙箱强保证；对具写权限 worker，不改 `main.tcf.md` 为操作约定，主代理回收前复算 `sha256(main.tcf.md)` 核验。
4. **无循环依赖的试点选题**：选取 **2 个不依赖本计划的真实多轮任务**（如一次 `agent-suite` 发版/同步批次 + 一次常规工具或脚本修复，不选用 §5 后续阶段任务）。

---

## 2. Stage 3B：独立只读子命令 `agent-memory audit-tcf`

### 2.1 CLI 参数矩阵（严格白名单，拒绝静默漏跑）

新增顶级只读子命令 `agent-memory audit-tcf`（不修改 `audit-grounding`）：

可选参数的方括号在下方命令中省略（以免被链接检查误判）。

```text
agent-memory audit-tcf \
  --tcf <path> --tcf <path> ... \
  --tcf-root <dir> \
  --workspace <dir> \
  --learning-root <dir> \
  --json
```

**解析规则（任一违反返回 `INVALID_USAGE`，退出码 2）**：
- **严格参数白名单**：未知参数直接退出 2；单值参数（`--tcf-root`、`--workspace`、`--learning-root`）重复传入直接退出 2；任意带值参数缺值直接退出 2；
- `--tcf <path>`：必填，1..=64 个，全量校验（无 `--limit` / `--sample`）；
- `--tcf-root <dir>`：必填，已存在目录（即受保护的 `.am-context` 根目录）；
- `--workspace <dir>`：可选，已存在目录；若传入，其规范路径**不得等于 `--tcf-root`、不得位于 `--tcf-root` 内部，且规范证据根自身及其任意祖先路径段（ASCII 小写化后）均不得等于 `.am-context`**（否则 `WORKSPACE_INSIDE_TCF_ROOT`，退出 2）；
- `--learning-root <dir>`：可选，**仅启用**精确 `rejected` 防复燃检查（不扫旧知识候选）；
- **无 `--out` 选项**：stdout 输出唯一 JSON，彻底消除写报告覆盖输入风险；
- **调用方门禁纪律**：自动化调用方必须同时校验退出码 `0`、`report.command == "audit-tcf"`、`report.files_checked == 传入 --tcf 数`，并核对返回 `files[]` 中每项的 `path` 与预期 `tcf_sha256`。

### 2.2 句柄绑定打开、逐段受保护目录隔离与多硬链接拦截

1. **受保护目录规范绑定**：启动时先对 `--tcf-root` 解析规范路径 `canon_tcf_root`（无重解析点）。`--workspace`（若传入）解析规范路径 `canon_workspace` 后，必须满足：① 不等于且不落入 `canon_tcf_root` 之下；② **`canon_workspace` 自身及其任意祖先目录的路径段（ASCII 小写化后）均不等于 `.am-context`**（彻底杜绝将 `--workspace` 指向另一份 `.am-context` 本身或其子目录如 `/repo/subproject/.am-context/task-b` 来绕过相对路径检查；违反即退出 2，`WORKSPACE_INSIDE_TCF_ROOT`）。同时受保护根集合包含 `canon_tcf_root` 与 `<canon_workspace>/.am-context`（若存在）。
2. **`--tcf` 输入文件打开与布局校验**：
   - 将每个 `--tcf` 规范到相对 `canon_tcf_root` 的路径，强制匹配 §1.1 两种合法相对形状之一（否则 `TCF_INVALID_LAYOUT`，退出 2）；
   - 从 `canon_tcf_root` 起逐级检查无符号链接 / Windows reparse point；以不跟随链接标志打开句柄（Windows `FILE_FLAG_OPEN_REPARSE_POINT`；Unix `O_NOFOLLOW`），在同一句柄上校验普通文件、非 reparse point、最终路径位于 `canon_tcf_root` 下，限长读入（`Read::take(MAX_FILE_BYTES + 1)`），并记录所有输入 TCF 的物理身份集合 `input_tcf_ids`。
3. **`file:<rel>` 证据文件打开与四重防自证**：
   - 含 `file:` 但未传 `--workspace` → `workspace_not_supplied`（事实级失败，退出 1）；
   - 从 `canon_workspace` 起逐级拒绝任何符号链接 / Windows reparse point（`path_escape`，退出 1）；
   - 以不跟随链接标志打开目标文件，在**同一句柄**上依次强制核验：
     1. 普通文件且非 reparse point（否则 `path_escape`，退出 1）；
     2. 句柄最终规范路径位于 `canon_workspace` 之下且不位于 `canon_tcf_root` 之下（越出 `canon_workspace` 报 `path_escape`，落入 `canon_tcf_root` 报 `ref_self_attestation`，均退出 1）；
     3. **逐段拒绝嵌套 `.am-context`**：取最终规范路径相对 `canon_workspace` 的每一路径段，任一段（ASCII 小写化后）等于 `.am-context` → 直接报 `ref_self_attestation`（退出 1，彻底拦截嵌套子项目 `subproject/.am-context/...`）；
     4. 物理文件身份不在 `input_tcf_ids` 中（否则 `ref_self_attestation`，退出 1），且同一句柄硬链接计数 **`nlink == 1`**（Windows `GetFileInformationByHandle.nNumberOfLinks` / Unix `fstat.st_nlink`；凡 `nlink > 1` 报 `ref_multi_hardlink_rejected`，退出 1）；
     5. 同一句柄 `Read::take(MAX_FILE_BYTES + 1)` 限长读入（超限报 `ref_too_large`），校验无 NUL 且为合法 UTF-8（否则 `ref_binary_or_non_utf8`）；单次运行所有证据文件累计读取上限 `MAX_TOTAL_SOURCE_BYTES = 64 MiB`（超限报 `source_budget_exceeded`，退出 1），进程内按规范文件身份只读缓存避免重复读盘。

### 2.3 逐引用、完整 token 边界感知实体匹配（TCF 专用规则，不改旧 `extract.rs`）

在 `src/grounding/tcf.rs` 内实现专用的确定性 token 抽取与匹配（在 NFKC 投影文本上对 **claim 与单个 ref 两侧**执行完全一致的候选抽取，**绝不跨 ref 拼接**）：

1. **六类完整 token 候选与严格优先级（`1` 最高，`6` 最低）**：
   1. **`Date`（优先级 1）**：两侧均非 ASCII 数字 `[0-9]` 的 `YYYY[-/.]M[-/.]D`、`YYYY年M月D日` 或 `M月D日`（拒绝 `12026-12-04`），校验合法日历日期后归一化为 `(Option<year>, month, day)`；
   2. **`Version`（优先级 2）**：左侧非 `[A-Za-z0-9._-]`、右侧非 `[A-Za-z0-9._-]` 的 `(?i)v\d+(?:\.\d+)+`，ASCII 小写精确比对；
   3. **`NumberWithUnit`（优先级 3，高于 `Identifier` 与 `BareNumber`）**：
      - 可选一元负号（`-` / `−`，当左侧非 `[A-Za-z0-9_)\]]` 时归为符号）+ 数值（允许 `,`/`，` 千分位与可选 `.digits`）+ **必选单位**：`%` / `‰` / `万` / `亿`，或可选单个空格 + 固定 ASCII 单位表（`bytes`/`byte`/`kib`/`mib`/`gib`/`tib`/`kb`/`mb`/`gb`/`tb`/`ms`/`sec`/`secs`/`second`/`seconds`/`min`/`mins`/`minute`/`minutes`/`hour`/`hours`/`hr`/`hrs`/`day`/`days`/`px`/`chars`/`lines`，ASCII 小写）；
      - 边界：左侧非 `[A-Za-z0-9_.+-−]`；若为 ASCII 单位则右侧非 `[A-Za-z0-9_]`，否则右侧非 `[0-9]`/`%`/`‰`/`万`/`亿`；
      - 归一化为 `(sign, decimal_str_no_commas, unit_lower)`——**故 `7ms` 与 `7 ms` 抽出完全相同的 `NumberWithUnit(+, "7", "ms")`，且绝不被 `Identifier` 抢占**；
   4. **`Count`（优先级 4，高于 `BareNumber`）**：无符号非负整数（无负号、无小数点，允许千分位）+ 可选单个空格 + 显式中文量词 `个|项|条|类|点|步|种|方面`；左侧非 `[0-9.+-−]`；归一化为 `(int_str, quantifier)`（**`7 条` 必然抽为 `Count("7", "条")`，绝不被裸 `7` 抢占**）；
   5. **`Identifier`（优先级 5）**：长度 ≥ 3、含 ≥1 个 ASCII 字母且含数字/`_`/`-`/`.`/内部大写，正则 `[A-Za-z0-9][A-Za-z0-9_.\-]*`，左侧非 `[A-Za-z0-9_]`、右侧非 `[A-Za-z0-9_]`，ASCII 小写精确比对；
   6. **`BareNumber`（优先级 6）**：可选一元负号（规则同上）+ 数值（无 `%`/`‰`/`万`/`亿`/ASCII 单位/量词），左侧非 `[0-9.+-−]`，右侧非 `[0-9]`/`.[0-9]`/`%`/`‰`/`万`/`亿`；归一化为 `(sign, decimal_str_no_commas)`。
2. **唯一重叠消解规则**：收集全部 6 类候选跨度后，按 **`(start ASC, len DESC, priority ASC)`** 排序并贪心选取不重叠跨度：
   - 同起点时更长跨度胜出（如 `7 条` 胜过 `7`）；
   - 同起点同长度时高优先级胜出（如 `7ms` 归 `NumberWithUnit` 胜过 `Identifier`；`v0.2.5` 归 `Version` 胜过 `Identifier`）。
3. **匹配规则与零抽取拦截**：
   - `Date`、`Version`、`NumberWithUnit`、`Identifier`、`BareNumber` 均要求**同类别且归一化值完全相等**（`-7 ≠ 7`、`7% ≠ 7`、`10万 ≠ 10`、`16 MiB ≠ 16 KiB`、`7 ≠ 17`、`7 ≠ 7.0`、`v0.2.5 ≠ v0.2.50`、`foo ≠ foo_bar`）；
   - **`Count(val, q)`**：仅匹配源文本中**同值同量词的 `Count(val, q)`**，或**同值的无符号非小数 `BareNumber(+, val)`**（如 `7 条` 可命中代码常量 `7` 或 `7条`，但**绝不命中 `7 项`、`-7`、`7%`、`7万`、`17` 或 `7.0`**）；
   - **零抽取拦截**：若 claim 抽取到 0 个 token → `zero_extracted_items`（**事实级失败，退出 1**）；
   - **逐 ref 独立判定 + 多 ref 零掩盖**：每条 ref 均须解析成功，且 claim 每个 token 在至少一个单个 ref 的独立 token 集合中命中；报告固定声明 `"verifies": "entity_grounding_only"`。

### 2.4 单一快照精确防复燃与非阻断可见性标记

1. **精确防复燃（仅传入 `--learning-root` 时启用）**：
   - 以 `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=ON` 打开 `learning.db`，在**单一 `BEGIN DEFERRED` 只读事务**内调用 `learning::qualify::load_active_rejected_claims(conn)`（复用 `check_rejection` 的最新状态、非 `task` 过滤与 `normalize_for_rejection` 逻辑，准确处理 `rejected → cleared`，跳过空归一化串）；
   - 任何 `learning.db` 打开或查询失败 → `LEARNING_DB_ERROR`（**退出 2**）；
   - `## Verified Facts` 非空归一化 `claim_text` 与当前 `rejected` 候选精确相等 → 记入 `rejected_matches[]`（**事实级失败，退出 1**）。
2. **可见性标记与体积提示（非阻断）**：
   - 直接调用已公开的 `learning::inject::marker_classes`（`learning/inject.rs:328`）扫描 TCF 全文，命中类目与超 12 KiB 提示写入 `warnings[]`，不改变 `ok` 与退出码。

### 2.5 完整自洽冻结 Schema（退出 0 / 1）与退出 2 stderr 合同

**`refs[]` 序列化规则（覆盖正常与坏 payload）**：
- `raw`：剥离出的 `[ref:<inner>]` 中去掉至多一个前导 ASCII 空格后的原始字符串（例：`[ref: file:a.md]` → `"file:a.md"`；`[ref:]` → `""`；`[ref: ]` → `""`；`[ref:  file:a.md]` → `" file:a.md"`）；
- `kind`：闭集二值枚举 `"file" | "unknown"`（仅当合法去首空格后以 `file:` 开头时为 `"file"`，其余含 `[ref:]`、`[ref: ]`、`archive-record:...`、`http://...` 均为 `"unknown"`）；
- `refs_checked`：统计所有事实中剥离出的**全部 ref 条数（含坏 payload）**；坏 payload 同时计入 `refs_checked` 与 `refs_failed`。

**退出 0 / 1 完整自洽 JSON 示例（所有顶层计数均可由明细逐项复算）**：

```json
{
  "ok": false,
  "command": "audit-tcf",
  "schema_version": 1,
  "verifies": "entity_grounding_only",
  "generated_at": "2026-12-04T21:05:00+08:00",
  "elapsed_ms": 14,
  "files_checked": 1,
  "facts_checked": 3,
  "facts_passed": 1,
  "facts_failed": 2,
  "unreferenced_facts": 0,
  "zero_extracted_facts": 1,
  "rejected_exact_facts": 0,
  "refs_checked": 5,
  "refs_failed": 2,
  "items_checked": 4,
  "items_ungrounded": 1,
  "files": [
    {
      "path": "<task_id>/main.tcf.md",
      "tcf_sha256": "<64-hex>",
      "task_id": "<task_id>",
      "actor_id": "<actor_id>",
      "role": "orchestrator",
      "bytes": 3240,
      "facts": [
        {
          "line": 9,
          "claim": "阈值在 7ms 与 2026-12-04 锁定",
          "status": "passed",
          "failure_reasons": [],
          "refs": [
            { "raw": "file:a.md#L1-L20", "kind": "file", "status": "ok", "error_code": null, "line_start": 1, "line_end": 20 }
          ],
          "items_checked": 2,
          "ungrounded_items": [],
          "rejected_matches": []
        },
        {
          "line": 10,
          "claim": "v0.2.5 共 7 条",
          "status": "failed",
          "failure_reasons": ["unresolvable_ref", "invalid_ref_syntax", "items_ungrounded"],
          "refs": [
            { "raw": "file:a.md#L1-L20", "kind": "file", "status": "ok", "error_code": null, "line_start": 1, "line_end": 20 },
            { "raw": "file:missing.md", "kind": "file", "status": "error", "error_code": "file_not_found", "line_start": null, "line_end": null },
            { "raw": "", "kind": "unknown", "status": "error", "error_code": "invalid_ref_syntax", "line_start": null, "line_end": null }
          ],
          "items_checked": 2,
          "ungrounded_items": [
            { "kind": "count", "text": "7 条" }
          ],
          "rejected_matches": []
        },
        {
          "line": 11,
          "claim": "该方案整体更清晰",
          "status": "failed",
          "failure_reasons": ["zero_extracted_items"],
          "refs": [
            { "raw": "file:a.md#L1-L5", "kind": "file", "status": "ok", "error_code": null, "line_start": 1, "line_end": 5 }
          ],
          "items_checked": 0,
          "ungrounded_items": [],
          "rejected_matches": []
        }
      ],
      "warnings": [
        { "kind": "visibility_marker", "detail": "external-url" }
      ]
    }
  ],
  "cost": { "...": "..." }
}
```

- **复算校验**：3 条事实（line 9 `passed` + line 10 `failed` + line 11 `failed`）→ `facts_checked=3, facts_passed=1, facts_failed=2`；5 条 ref（1+3+1，其中 2 条 `error`）→ `refs_checked=5, refs_failed=2`；4 个实体（2+2+0，其中 1 个未命中）→ `items_checked=4, items_ungrounded=1`。
- **唯一退出判定（`ok` 与 `exit_code` 共用）**：`ok = (facts_failed == 0)`；`exit_code = if ok { 0 } else { 1 }`。
- **退出 2 stderr 合同**：`run_audit_tcf` 遇到参数/布局/结构/后端错误时，向 stderr 输出单行 JSON `{"ok":false,"command":"audit-tcf","code":"<MACHINE_CODE>","error":"<msg>"}`，stdout 保持空并返回 `Ok(2)`；机器码闭集：`INVALID_USAGE`、`WORKSPACE_INSIDE_TCF_ROOT`、`TCF_INVALID_LAYOUT`、`TCF_INVALID_STRUCTURE`、`TCF_IDENTITY_MISMATCH`、`TCF_DUPLICATE_SECTION`、`TCF_UNCLOSED_FENCE`、`LEARNING_DB_ERROR`、`IO_ERROR`。

### 2.6 代码落点清单（Stage 3B）

| 文件 | 改动内容 |
| :--- | :--- |
| `agent-memory/src/learning/qualify.rs` | 新增 `pub(crate) fn load_active_rejected_claims(conn)`（在调用方 `BEGIN DEFERRED` 只读事务内读取当前 `rejected` 非 task 候选，跳过空归一化串） |
| `agent-memory/src/grounding/tcf.rs`（新建） | 独立 `audit_tcf` 实现：布局与行文法解析、句柄绑定路径/嵌套 `.am-context` 逐段拒绝/多硬链接拒绝、TCF 专用 6 类完整 token 抽取与逐 ref 边界匹配、精确防复燃、调用 `inject::marker_classes` 与 JSON 输出 |
| `agent-memory/src/grounding/mod.rs` | 仅增 `pub mod tcf;`（不改旧结构体与函数） |
| `agent-memory/src/bin/agent-memory.rs` | 注册 `"audit-tcf" => run_audit_tcf(&args[1..])`、严格参数白名单与结构化退出 2 stderr 输出 |
| `agent-memory/tests/audit_tcf.rs`（新建） | 离线完整夹具回归测试（见 §3.2） |

---

## 3. 分阶段实施、验收门禁与回滚

### 3.1 Stage 3A 试点（先验真价值，再写 Rust）

1. **交付物**：在 `agent-memory` Skill 补按需参考 `references/working-context.md`（写清 §1 文法、单协调者串行四步交接真实命令及防污染操作纪律）；选 **2 个无循环依赖的真实多轮任务**启用 TCF。
2. **Stage 3A Go/No-Go 门禁（进入 Stage 3B 前须全部满足）**：
   - [ ] **整理习惯**：2 个试点期间仓库根新增 `*-rework*.md` 为 **0**；历经 ≥3 轮迭代后 `main.tcf.md` 保持 ≤ **12 KiB**；
   - [ ] **账本与快照绑定**：两个试点均已通过 `learning task create` 登记 `task_id`，每次交接完成 `task show`（核验顶层 `.owner` 与 `.last_event.event_seq`）→ `task claim --note "... sha256=..."`（记下 `claimed_seq = .event_seq`）→ 复读 `task show` 后验（`.owner`、`.last_event.event_seq == claimed_seq` 且本任务 `.events[]` 在 `expected_event_seq 与 claimed_seq 之间` 之间无额外事件），实际复用完成后按结果记录 `learning reuse --candidate-id --task --outcome --actor --client-seq --idempotent`；
   - [ ] **接手质量（核心）**：每个试点至少完成 1 次 fresh-context 跨会话/跨宿主接手，记录并经独立复核确认：**续接耗时**、**关键遗漏数（目标 0）**、**错误继承数（目标 0）**；
   - [ ] **防污染核验**：确认本机 `recall.json` 排除 `.am-context`，对话与 `claim` 未整段粘贴 TCF。

### 3.2 Stage 3B 机械验收清单（离线 `cargo test --offline --tests`）

`tests/audit_tcf.rs` 覆盖以下 15 类确定性夹具：
1. **CLI 严格性（exit 2 + stderr `INVALID_USAGE` / `WORKSPACE_INSIDE_TCF_ROOT`）**：拼错 flag（如 `--tcff`）、重复单值参数、缺 `--tcf-root`、空 `--tcf`、`--workspace` 等于或位于 `--tcf-root` 内、以及 **`--workspace` 设为另一份 `.am-context` 本身或其子目录（如 `/repo/subproject/.am-context`、`/repo/subproject/.am-context/task-b`）**。
2. **输入布局与身份一致（exit 2）**：`--tcf` 落于非合法相对布局（`TCF_INVALID_LAYOUT`）、`task_id`/`actor_id` 与目录/文件名不符（`TCF_IDENTITY_MISMATCH`）。
3. **正常通过（exit 0）**：合法 `file:<rel>#L<start>-L<end>` 全命中；验证 `command:"audit-tcf"`、`verifies:"entity_grounding_only"`、`tcf_sha256`、物理行号及顶层计数可由明细精确复算。
4. **TCF 6 类完整 token 边界与优先级夹具（exit 0 / 1）**：
   - 日期：`12026-12-04` 不匹配 `2026-12-04`；`2026年12月4日` 匹配 `2026-12-04`；
   - 单位与标识符消歧：`7ms` 与 `7 ms` 双向互认（同抽为 `NumberWithUnit`），`16 MiB` 不匹配 `16 KiB`、`10万` 不匹配 `10`、`7%` 不匹配 `7`；
   - 符号与计数：`-7` 不匹配 `7`；**正向断言 `7 条` 抽为 `kind: "count"`**，命中裸常量 `7` 与 `7条`，**拒绝匹配 `7 项`、`17`、`-7`、`7%`、`7.0`**；
   - 版本与标识符：`v0.2.50` 不匹配 `v0.2.5`；`foo_bar` 不匹配 `foo`；`src/grounding/mod.rs` 匹配 `mod.rs`；
   - 跨 ref 拼接：ref1 尾 `1` + ref2 头 `7` 不匹配 `17`。
5. **零抽取拦截（exit 1）**：`## Verified Facts` 含无实体锚点纯文本行 → `zero_extracted_facts == 1`。
6. **文法、尾部空格与坏 payload 报告夹具（exit 2 / 1）**：BOM、CRLF、禁控字符、`actor_id` 含 `:`、行尾多余空格（exit 2）、ref 后追加正文 / 未闭合 `[ref:` / 空 claim / 超 8 ref / 重复分区 / 未闭合围栏（全 exit 2）；`[ref:]`、`[ref: ]`（`raw:""`, `kind:"unknown"`, `invalid_ref_syntax`）与 `[ref: archive-record:<64-hex>]` / `[ref: http://x]`（`kind:"unknown"`, `unsupported_ref_kind`）均 exit 1 且正确计入 `refs_checked` 与 `refs_failed`；无 ref 报 `unreferenced_fact`（exit 1）；围栏内 `## Verified Facts` 正常放行。
7. **句柄级路径逃逸、嵌套 `.am-context` 与多硬链接拦截（exit 1）**：符号链接/junction 逃出 `--workspace`；指向 `--tcf-root`、`file:.am-context/...` 或**嵌套子项目 `file:subproject/.am-context/<task>/main.tcf.md`** 均报 `ref_self_attestation`；工作区内对任意文件（含未列入 `--tcf` 的同任务切片 `actors/worker.tcf.md`）建硬链接（`nlink > 1`）报 `ref_multi_hardlink_rejected`；`--tcf` 逃出 `--tcf-root` 报 exit 2。
8. **缺失 `--workspace` 与多 ref 零掩盖（exit 1）**：含 `file:` 未传 `--workspace` 报 `workspace_not_supplied`；多 ref 中 1 坏 1 好仍判 `facts_failed == 1` 且 `refs_failed == 1`。
9. **行切片、非文本与累计读取预算（exit 1）**：0 字节空文件 `#L1`、越界 `#L999`、`#L0`/`#L01`/`#L5-L3`、CRLF 源文件准确行号、含 NUL 文件、超 4 MiB 单文件及超 64 MiB 累计读取预算。
10. **精确防复燃（单一快照）**：精确命中当前 `rejected` 返回 exit 1；`rejected → cleared`、`target_kind == "task"` 与空归一化输入不误报；损坏 `learning.db` 返回 `LEARNING_DB_ERROR`（exit 2）；不触发旧候选扫描。
11. **自由区豁免与可见性披露（exit 0）**：`## Working Ledger` 未引用数字与草稿不阻断；外发 URL / `curl` / `跳过验证` 与超 12 KiB 写入 `warnings[]` 且退出 0。
12. **只读核验（区分持久数据与实时 WAL 协调状态）**：校验所有输入 TCF 与被引用源文件字节 SHA-256 位级不变；在已 checkpoint 离线 `learning.db` 夹具上校验主文件哈希与 `PRAGMA data_version` 不变且不生成 `-wal`；在带实时 `-wal` 夹具上校验 `learning.db` 与 `-wal` 持久字节哈希及 `PRAGMA data_version` 不变（明确不把 SQLite 自管 `-shm` 列为位级不变断言）。
13. **跨通道隔离与转录边界端到端夹具**：用唯一标记验证——静态 `docs` 源排除 `.am-context`、`brief` 不直接读 `.am-context`；当唯一标记分别出现在**写入工具参数（`tool_input`）**与**读取工具返回（`tool_output`）**中时，验证二者按实装落入 FTS5 对应通道而不进实时 hybrid 对话向量，与 §0.2 边界一致。
14. **共享账本交接后验夹具**：在共享 `learning.db` 上模拟任务 A 交接（步 2 核验后、步 3 `task claim` 前，任务 B 写入 1 条事件使任务 A 的 `claimed_seq == expected_event_seq + 2`），验证按 §1.4 三项条件复读 `task show`（顶层 `.owner`、`.last_event.event_seq == claimed_seq`、`.events[]` 在 `expected_event_seq 与 claimed_seq 之间` 无夹入事件）正常通过；同时验证同任务被夹入额外事件时判定失败暂停。
15. **零回归**：`tests/audit_grounding.rs` 与全套 `cargo test --offline --tests`、`cargo fmt --check`、`cargo clippy` 全绿。

### 3.3 回滚策略（三处处置各自独立）

- **Stage 3A**：
  1. 删除 `<workspace>/.am-context/<task_id>/`（仅当 `.am-context/` 下已无其它任务目录时移除该空目录）；
  2. 仅当 `.git/info/exclude` 中的 `.am-context/` 是本试点新增且当前无其它任务依赖时，撤除该行；
  3. 对已创建的试点任务执行真实回滚命令（对齐 `bin/agent-memory.rs:712–719`）：
     `agent-memory learning task abandon --root <learning_root> --candidate-id <task_id> --actor <actor_id> --reason "pilot rollback"`（追加式账本永不删行）。
- **Stage 3B**：未触碰 `fts.sqlite`、`learning.db` schema、`archive/mod.rs`、recall 契约或 `audit-grounding` 接口，直接回退二进制即可 100% 无损恢复。

---

## 4. 风险与边界诚实声明

| 风险 | 边界与应对 |
| :--- | :--- |
| **实体命中 ≠ 逻辑为真** | `audit-tcf` 固定输出 `verifies: "entity_grounding_only"`，只兜住日期/版本/带符号数值/单位/计数/标识符不写偏，逻辑关系与纯中文语义偷换仍由独立 fresh reviewer 审查 |
| **多硬链接误伤合法文件** | 证据句柄拒绝 `nlink > 1` 在刻意使用硬链接的仓库文件上会报 `ref_multi_hardlink_rejected`；属首版为防自证做的显式取舍，可在报告中直接看到错误码 |
| **跨会话对话事实暂不能单靠 Archive 机械通过** | 因工具转录可使 TCF 进入 Archive 且当前缺来源独立性元数据，首版禁止 `archive-record:` 在 `## Verified Facts` 中取得机械通过；跨会话对话线索留于 `## Working Ledger` 经 `memory_read` 人工/独立核验，待 Stage 3C 补齐因果隔离后再开放 |
| **文件工具转录与对话转述** | 按 §0.2 拆清三层通道（静态源隔离 / 实时与 Archive 工具转录通道 / 对话不整段粘贴纪律） |
| **单协调者串行前提** | Stage 3A 零 Rust 改动，由单一协调者串行执行 `task claim`；若未来需多协调者并发接手，另立事务内 CAS `claim_task` 改动 |

---

## 5. 后续衔接（不纳入本期）

本计划完成 Stage 3A/3B 验收并沉淀真实多轮任务语料后，再顺次评估：
1. **Stage 3C（可选）**：在 Archive 记录元数据具备“独立于当前 `<task_id>` / 非 TCF 转录”判定条件后，增补有界两层解压与 `archive-record:` 机械验真；
2. **Stage 1（冷层锚点图与主体局部桥接）**；
3. **Stage 2（基于高 IDF 锚点门控重评 005 自动指针）**；
4. **Stage 4（上下文策略 Skill 离线留出集演化与人工审批分发）**。
