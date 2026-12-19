# Suite Recall P1–P3 主动回忆与经验治理工作流

> 这是 P1–P3 的离线实现与用户入口。P0 的触发策略、托管宿主接线和评测不在此文档范围；最终独立审计由独立会话执行。
> 相关：[Learning 权威说明](learning.md) · [合成样例](../examples/suite-recall/input.json) · [命令行入口](../scripts/suite_recall.py) · [引擎](../scripts/suite_recall_engine.py) · [本地界面](../scripts/suite_recall_ui.py)

## 定位与边界

本工作流把**显式输入**中的明确用户陈述抽取为附证据的候选，交给已有的 Learning CLI 做真实导入与资格治理，再提供本地项目/场景审核视图和默认关闭的可选偏好画像。所有实现只用 Python 标准库（离线、无远程模型、不改用户配置、不改 Rust 源码）。

- 输入、输出和持久化文件都带 `contract` 与 `version`；当前版本均为 `1`。
- `--state-dir` 必须与 `--learning-root` 都是显式绝对路径、互不重叠，且禁止 `~` 展开；不读取 `HOME`、`USERPROFILE` 或任何隐式默认根。
- 派生状态（`state.json`、`decisions.json`、`profile_controls.json`、`work/`）只写 `--state-dir`。候选导入、拒绝、延期和解除通过真实 `agent-memory learning init|ingest|qualify|qualified|show` 命令；本工具**不直接读写 `learning.db`**，不改现有 schema、MCP 或索引契约。
- 工具生成的 Learning 子进程只拿到显式根和最小系统进程变量，不继承真实 `HOME`/`USERPROFILE`。测试全部使用临时目录和合成样例。
- 批准决定只写入本地决定账本和 `state.json` 派生视图，**不会自动晋升**为规则、技能或宿主配置。
- 证据来源边界：本工具只接受显式合成输入，所有来源标签都是输入自报的声明，`provenance_verified` 恒为 `false`；不调用、也不宣称通过归档 `learning gate --archive --domain` 校验。

## 版本化输入契约 `suite-recall.input` v1

完整合成样例见 [examples/suite-recall/input.json](../examples/suite-recall/input.json)。顶层字段**全部必填，未知字段一律拒绝**：

```json
{
  "contract": "suite-recall.input",
  "version": 1,
  "created_at": "2026-12-10T00:00:00Z",
  "updated_at": "2026-12-16T00:00:00Z",
  "projects": [{"project_id": "atlas", "name": "Atlas 发布工程"}],
  "scenarios": [{"scenario_id": "atlas.release", "project_id": "atlas", "title": "发布流程", "summary": "合成场景", "expires_at": null}],
  "rules": [{"rule_id": "r_version_bump", "project_id": "atlas", "scenario_id": "atlas.release", "topic": "version_bump", "statement": "版本号只由发布脚本修改。"}],
  "messages": [{
    "message_id": "m1", "project_id": "atlas", "scenario_id": "atlas.release",
    "topic": "release_checks", "role": "user",
    "source": {
      "ref": "synthetic://atlas/release#m1", "actor": "synthetic-owner",
      "archive_generation": "synthetic-1", "session_kind": "interactive",
      "origin_class": "owner", "evidence_kind": "user_statement",
      "observed_at": "2026-12-10T01:00:00Z", "recall_taint": false
    },
    "text": "偏好: 发布前先运行离线测试。", "expires_at": null, "supersedes": []
  }]
}
```

- 时间必须带时区且为 RFC3339；所有 `observed_at` 必须落在 `[created_at, updated_at]` 内，`expires_at`（若有）必须晚于其 `observed_at`。
- `projects`/`scenarios`/`rules`/`messages` 中的 ID 必须唯一且引用存在；`scenario.project_id` 必须匹配所属项目；`rules.scenario_id` 为空表示整个项目，否则必须属于同一项目；`supersedes` 只能引用同一项目、同一场景且不晚于当前消息的更早消息，整个替代关系（消息层与派生候选层）必须是**无环有向图**，自替代、未知目标、跨项目/场景、指向更晚观测或成环替代都在写入前拒绝。
- `source.ref` 必须使用显式 `synthetic://` 命名空间；`archive-record:<64 hex>`、`https://` 等其他引用因本工具不验证归档而一律以 `INPUT_INVALID` 拒绝。
- 重复 JSON 键、`NaN`/`Infinity`、非 UTF-8、未知/缺失字段、非法枚举、控制/格式字符都导致整个同步在**任何写入之前**以 `INPUT_INVALID` 拒绝（退出码 `2`）。
- `--state-dir`/`--learning-root` 若不是绝对路径、以 `~` 开头、或互相包含/相同，分别以 `ROOT_INVALID`/`ROOT_OVERLAP` 拒绝（退出码 `2`），不创建任何目录。

### 自动抽取规则（确定性、可解释）

只接受同时满足以下条件的消息：`role = "user"`、`source.session_kind = "interactive"`、`source.origin_class = "owner"`、`source.recall_taint = false`、`source.evidence_kind ∈ {user_statement, correction, approval}`，且 `source.actor` 不得声明与 owner/user 证词矛盾的助手、智能体、工具、系统、外部、定时、运行期等身份（如 `synthetic-assistant`、`synthetic-ai`、`synthetic-llm`、`synthetic-model`、`synthetic-helper`、`助手`、`tool`，命中 `contradictory_source_labels`）。随后文本必须命中明确标记：

| 标记（行首） | 抽取 `target_kind` |
|---|---|
| `我明确偏好:` / `明确偏好:` / `偏好:` / `I explicitly prefer ...` / `Preference: ...` | `user_profile`（明确偏好） |
| `记住:` / `规则:` / `以后请始终...` / `请始终...` / `Remember: ...` / `Always ...` | `feedback` |
| `更正:` / `纠正:` / `Correction: ...` | `feedback` |

其它消息不会成为候选，而是在 `skipped` 中带原因记录：`non_user_role`、`synthetic_source`、`tainted_source`、`untrusted_source`、`non_interactive_source`、`non_testimony_evidence_kind`、`contradictory_source_labels`、`speculative`（中文/英文推测词，如“可能/也许/猜测/if/maybe/probably”等）、`question_not_explicit_statement`、`no_explicit_marker`、`claim_too_long`、`claim_invalid_text`、`claim_empty_after_normalization`。非用户、合成、被召回污染、外部/代理来源、自相矛盾标签和推测内容都不会进入 Learning，也不会进入画像。

问句判定不依赖问号：先去掉末尾句号/感叹号等标点，再拒绝结束于 `吗/嗎/麼/么/呢` 的中文疑问尾词、常见中文疑问结构（是否、是不是、能不能、为什么、怎么、什么等）以及英文助动词/疑问词开头的问句结构；因此 `偏好: 使用 pytest 好吗`、`偏好: 使用 pytest 好么。`、`Preference: do you use pytest` 都不会被当作明确偏好提取。画像纠正与画像输出使用同一问句/推测判定。

### 证据与 Learning 映射

每条被接受的消息生成一条 Learning 证据：`ref`、`actor`、`archive_generation`、`session_kind`、`origin_class`、`evidence_kind` 原样来自输入（仅作为自报标签，不被视为已验证事实）；`span_sha256 = SHA256(text UTF-8)`（对显式输入文本的摘要，不是归档记录摘要）。同一 `(claim, target_kind, proposed_target)` 的后续证据合并到同一候选（证据按规范 JSON 去重）；候选 ID 由现有 Learning 算法一致计算。`learning ingest` 使用 schema v1 严格候选载荷（`dedup = pending`、空 `reuse`/`validation`、`promotion` 三项均为 null）；`learning qualify` 负责拒绝/延期/解除。

`state.json`、`query`/`review` 视图、`profile` 输出和 `explain` 输出及每条候选/画像来源都携带 `provenance_verified: false`（视图、画像与解释含 `provenance_boundary`）；来源解释明确写为 self-declared source labels、`provenance_verified=false`，不把 `owner/interactive/user_statement` 表述为已验证事实。本工具只处理**显式合成输入的结构化声明**，不读取归档、不调用 `learning gate --archive/--domain`，不宣称归档级 gate 已通过；真实归档证据应使用带显式归档/域门禁的独立工作流。

同步对输入文件只读取一次字节：同一字节串同时完成 UTF-8/严格 JSON 解析与 `sha256` 计算，`state.input.sha256` 与解析内容不会因读取后文件被替换而不一致。

重建与修订：同步在写入前用只读 `learning show` 预检所有候选。已有候选沿用 Learning 中首次写入的 `created_at` 与当前 `revision`；同一原始内容只追加证据/刷新 `updated_at`。若同一规范化身份下原始 `claim`、`proposed_target` 或 `applicability` 发生变化，则以 `current + 1` 提交新修订，且 `updated_at` 取输入与原记录中较晚者，不倒退。同步开始写入候选前原子写入 `sync_in_progress.json` 哨兵，全部候选成功并原子替换 `state.json` 后才清除哨兵；中途失败时哨兵保留，`load_state` 及所有查询/审核/画像命令以 `SYNC_IN_PROGRESS`（退出码 `3`）拒绝使用旧状态，重新成功执行 `sync` 即可恢复并清除哨兵。

## 命令

以下命令在仓库根运行。`<repo-root>` 指本仓目录，`<temp-root>` 指独立临时目录；不要用真实会话或真实 HOME 作为根。不传 `--learning-bin` 时使用仓库内 `assets/dist/agent-memory/agent-memory.exe`（可用显式参数覆盖）。`--now` 用于可复现的过期判断；省略时使用当前 UTC 时间。

### P1：同步、查询与解释

```powershell
python scripts/suite_recall.py sync `
  --input examples/suite-recall/input.json `
  --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --now 2026-12-16T00:00:00Z

python scripts/suite_recall.py query `
  --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --now 2026-12-16T00:00:00Z --project atlas --status conflict --explain

python scripts/suite_recall.py query `
  --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --now 2026-12-16T00:00:00Z --source m10 --conflict authority

python scripts/suite_recall.py explain `
  --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --now 2026-12-16T00:00:00Z --candidate-id <candidate_key-or-learning-id>
```

- `sync` 先完整校验输入、单次读取并计算输入摘要、计算全部候选载荷，然后执行真实 `learning show` 预检、`learning init` 和逐候选 `learning ingest`；全部成功后原子写 `state.json` 并清除 `sync_in_progress.json` 哨兵。失败后旧 `state.json` 不再可用，重跑 `sync` 收敛。输出 `contract = suite-recall.sync`，含 `counts`、`actions`、`skipped`、`candidate_key`/`learning_candidate_id`、`provenance_verified: false`。
- `query` 只读派生状态并查询 Learning 当前资格；输出 `contract = suite-recall.query`，字段含 `provenance_verified`、`provenance_boundary`、`filters`、`total`、`count`、`counts`、`candidates`、`skipped`，`--explain` 追加 `explanation`。筛选：`--project`、`--status`（`pending|approved|rejected|deferred|expired|superseded|conflict`）、`--source`（匹配消息 ID、ref 或 actor，大小写不敏感）、`--conflict`（`none|peer|authority|superseded`，别名 `conflict`→`peer`、`rule`→`authority`）。
- `explain` 输出 `suite-recall.explanation`，含 `provenance_verified: false`、`provenance_boundary`，逐条列出抽取来源（自报标签及未验证边界）、状态原因、同伴冲突、权威规则冲突、Learning 资格与最新决定。
- 状态判定顺序：`rejected`（Learning 资格 rejected 或决定账本 reject）→ `superseded`（显式更正）→ `expired`（`--now >= expires_at`）→ `conflict`（同项目/场景/主题下存在不同活跃主张，或与权威规则同一主题但要求不同）→ `approved`（本地批准、批准资格基线仍有效且非上述状态）→ `deferred` → `pending`。

### P2：审核决定与重建保护

```powershell
python scripts/suite_recall.py review --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --candidate-id <candidate_key> --action approve --actor local-ui:alice --reason "明确偏好已确认"

python scripts/suite_recall.py review --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --candidate-id <candidate_key> --action reject --actor local-ui:alice `
  --reason "模板要求已变化" --counterexample "新模板没有待办区"

python scripts/suite_recall.py review --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --candidate-id <candidate_key> --action defer --actor local-ui:alice `
  --owner docs-owner --trigger "模板 v3 发布" --reason "等待模板"

python scripts/suite_recall.py review --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --candidate-id <candidate_key> --action clear --actor local-ui:alice --reason "新模板已接受该说明"
```

- `approve` 要求候选当前为 `pending` 且给出原因，只写 `decisions.json`；决定记录写入批准时通过只读 `learning show` 取得的资格基线 `learning_event_seq`（无资格行为 `0`，清后重新批准为最新事件序号）。`conflict`/`expired`/`superseded`/`rejected`/`deferred` 状态不可直接批准（退出 `2`，`DECISION_NOT_ELIGIBLE`）。
- `reject` 强制 `reason` 与 `counterexample`，真实调用 `learning qualify --state rejected`；`defer` 强制 `owner` 与 `trigger`，调用 `--state deferred`；`clear` 需要原因并调用 `--state cleared`（仅对 `rejected`/`deferred`，或对已由声明级本地拒绝标记且无自身 Learning 资格行的候选记录本地解除，不伪造 Learning 行）。
- 决定以追加历史写入 `decisions.json`（`suite-recall.decisions` v1），按 `candidate_key` 和 `rejection_key` 关联。精确 `candidate_key` 决定（approve/reject/defer/clear）与同 `rejection_key` 的声明级 `reject`/`clear` 按同一全局序号裁决：拒绝跨项目/场景的同规范化声明生效，之后的 `clear` 同样跨该声明生效，不再留下无法解除的旧拒绝；`approve`/`defer` 不会跨候选泄漏。候选自身 Learning 资格仍为 `rejected` 时不会被其他候选的本地 `clear` 伪装成 `pending`，必须解除该候选自身的 Learning 资格；`clear` 才可解除其 Learning 拒绝并写入资格历史。
- 外部 Learning 资格会独立变化：若批准后该候选出现新的资格事件（外部 `rejected`、`deferred`、`cleared` 等），旧 `approve` 的 `learning_event_seq` 基线不再匹配，视图以 `approval_invalidated: true`、原因与 `profile_blockers` 标记失效并回到 `pending`/`rejected` 等实际状态，不恢复已撤销的旧批准；必须重新显式批准，新批准绑定最新资格事件序号。批准失效时画像不包含该偏好。
- 拒绝/延期/解除以 Learning 返回的 `duplicate` 为权威：若 Learning 判定幂等重复但请求的 `counterexample`、`actor`、`owner`、`trigger` 或 `basis` 与其已存行不一致，返回 `REVIEW_CONFLICT`（退出 `2`，HTTP `409`）且不追加本地决定；只有字段完全一致时才返回 `duplicate: true`，改换 `basis` 才会追加新的 Learning 资格行和本地决定。删除 `state.json` 后重新 `sync` 只重建派生视图，不删除决定账本；拒绝项仍为 `rejected`。Learning 侧由真实反重生校验（`REJECTED_CLAIM_MATCH`）阻断同规范主张的新候选，`sync` 将该情况记录为 `blocked_by_rejection`。
- 输出 `contract = suite-recall.review` v1；失败输出 `contract = suite-recall.error` v1 到 stderr，退出码 `2`（用法/输入/决定冲突）、`3`（状态/I/O）、Learning 子进程失败等保留 `LEARNING_COMMAND_FAILED` 及 `details.learning_code`。

### P3：可选偏好画像

```powershell
python scripts/suite_recall.py profile show --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --now 2026-12-16T00:00:00Z

python scripts/suite_recall.py profile enable --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --actor local-ui:alice --reason "显式启用本地偏好画像"
python scripts/suite_recall.py profile correct --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --candidate-id <candidate_key> --claim "代码注释使用简体中文。" --actor local-ui:alice --reason "纠正措辞"
python scripts/suite_recall.py profile withdraw --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --candidate-id <candidate_key> --actor local-ui:alice --reason "不再需要"
python scripts/suite_recall.py profile disable --state-dir <temp-root>/state --learning-root <temp-root>/learning `
  --actor local-ui:alice --reason "停用画像以隐藏条目"
```

- `profile` 默认关闭：`profile show` 输出 `enabled: false`、`projects: []`，不输出任何偏好；即使已有批准偏好也如此。
- 只有显式启用后，才汇总**已批准且批准基线仍有效**、`target_kind = "user_profile"`、来自明确偏好标记、未过期、未被替代、无同伴冲突、不与权威规则冲突且未被单项撤回的偏好；`feedback` 候选和外部 Learning 变更后失效的旧批准永不进入画像。
- 项目权威规则单独列在 `authoritative_rules`，画像条目 `authority = "advisory_preference_not_a_rule"`；纠正若与权威规则冲突以 `AUTHORITATIVE_RULE_CONFLICT` 拒绝（退出 `2`），不覆盖规则。
- `profile correct` 仅允许已批准且画像已启用的明确偏好；纠正内容再次拒绝推测/问句，并校验与其它已批准偏好不冲突。`profile withdraw` 持久撤回单个偏好（保留在控制历史中，重新启用画像也不会恢复该项）。`profile disable` 是停用整个画像的开关：输出立即变为空并隐藏全部条目，但保留未单项撤回的已批准偏好；再次显式 `profile enable` 会恢复这些偏好，已单项撤回的偏好仍不恢复。`profile_controls.json`（`suite-recall.profile-controls` v1）保存 `enabled`、追加历史、纠正和单项撤回记录。

## 本地管理界面

```powershell
python scripts/suite_recall.py serve --state-dir <temp-root>/state --learning-root <temp-root>/learning --port 0
```

启动后在 stdout 输出 `SUITE_RECALL_URL=http://127.0.0.1:<port>/`。界面只绑定 `127.0.0.1`，无外部资源、无内联脚本、无远程模型；所有动态值经 HTML 转义。安全措施：

- 拒绝非回环 `Host`；带 `Origin` 的 POST 必须与请求 `Host` 的精确回环源一致（`http://127.0.0.1:<port>` 或 `http://localhost:<port>`，且与 `Host` 同名同端口）；`Origin: null`、其他主机/端口/scheme 一律以 `403 ORIGIN_REJECTED` 拒绝。缺少 `Origin` 的非浏览器请求仍必须通过 CSRF 校验；
- 响应发送 `Referrer-Policy: same-origin`：跨源请求不携带 Referer，同时浏览器对同源表单 POST 发送真实 `Origin`（`no-referrer` 会让 Chromium 把同源 POST 的 `Origin` 序列化为 `null`）；
- 所有写操作必须 POST，并同时携带进程级随机 CSRF 隐藏字段与 `HttpOnly; SameSite=Strict` 会话 Cookie；
- `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'`，外加 `nosniff`、`DENY`、`no-store`；
- 限制表单大小（64 KiB），不记录查询、正文或 Token 日志。

页面：`/` 项目总览；`/project?project_id=...` 按项目浏览场景/候选/证据/状态/冲突，支持状态、冲突类型与来源筛选，并在页面内提交批准/拒绝/延期/解除（同 CLI 的 Python 核心与 Learning 通道）；`/profile` 查看画像状态、显式启用、纠正条目、持久撤回单项，或停用/再次启用整个画像。界面按钮与通知明确区分两种语义：单项“从画像撤回该项”持久移除该偏好，重新启用画像也不会恢复；整体“停用整个画像（可再次启用）”只隐藏输出，再次显式启用会恢复未被单项撤回的已批准偏好。

来源边界在每个页面直接可见：总览页、项目页、候选卡片与 `/profile`（关闭与启用两种状态）的页头横幅和正文在非折叠区域明确写出“输入仅声明来源”；`owner / interactive / 无召回污染` 等标签是显式合成输入的自报声明（self-declared），未对归档或 Learning gate 独立核验，`provenance_verified=false`。候选卡片的来源证据区与可解释轨迹保留同一未验证边界；审核操作（批准、延期、拒绝、解除）与画像操作（显式启用、纠正、单项撤回、整体停用与重新启用）的表单内均附未验证提示，批准仅表示本地审核决定，不使自报标签成为已验证事实；画像来源列表保留 `synthetic://` 引用。界面实际交互测试覆盖恶意合成文本转义、跨项目隔离、CSRF/来源拒绝、决定重载、单项撤回持久性、整体停用与重新启用恢复，以及上述可见边界文案（含折叠区域外的可见断言）。

## 测试与复现

```powershell
python -B -m unittest discover -s tests/suite_recall -v
```

测试完全离线，使用临时根并显式调用 `assets/dist/agent-memory/agent-memory.exe` 的真实 Learning 通道（`init`、`ingest`、`qualify`、`qualified`、`list`、`show`）：

- `TestValidationAndExtraction`：严格输入契约、重复 JSON 键、未知/缺失字段、非法时间/来源/引用、伪造 `archive-record:` 引用拒绝、非法根与重叠根在写入前拒绝，抽取正反例及跳过原因（含无问号问句、英文问句、标签矛盾，后者覆盖 `ai`、`llm`、`model`、`helper`、`助手` 及大小写/下划线组合作跳过负例，并保留 owner 正例），替代环拒绝。
- `TestLearningWorkflow`：真实导入、幂等重放、证据去重、状态/冲突/过期/替代解释与筛选、未验证来源边界、批准/拒绝持久化、派生状态重建不复活拒绝项、Learning `REJECTED_CLAIM_MATCH` 反重生、延期/解除与错误契约、跨项目同规范声明拒绝/清除/重建一致性、外部 Learning 拒绝→清除后旧批准失效与重新批准、拒绝仅换反例/换 actor 的 `REVIEW_CONFLICT`、大小写 claim 与 `created_at` 变化重建（固定首次 `created_at`、`current+1` 修订、不倒退 `updated_at`）、同步中失败哨兵阻断旧状态与重跑恢复、输入单次读取摘要。
- `TestProfile`：默认关闭、仅批准明确偏好、规则冲突不可纠正/覆盖、纠正持久化、单项撤回持久性（重新启用不恢复）、整体停用开关及重新启用恢复未单项撤回的已批准偏好。
- `TestUiInteraction`：真实启动本地服务并经 HTTP 完成页面浏览、筛选、审核决定、服务重启/状态重建后的重载、画像启用/纠正/单项撤回/整体停用与重新启用，以及转义与 CSRF、Host、Origin（含 `null`、跨源、异端口、异主机与异 scheme 拒绝和同源接受）、格式/大小校验。断言新文案“停用整个画像（可再次启用）”及停用/单项撤回通知，单项撤回后重新启用不恢复该项，整体停用后重新启用恢复未被单项撤回的已批准偏好。可见边界断言覆盖总览、项目、候选卡片、批准后的项目页、关闭/启用画像、纠正后、撤回后、整体停用与重载/重新启用：去掉全部 `<details>` 折叠内容后仍须出现“输入仅声明来源 / 显式合成输入 / 自报 / 未独立核验 / provenance_verified=false”，旧的无条件“显式用户来源”表述不得出现；每个渲染的审核/画像操作表单自身也须包含未验证提示，画像来源保留 `synthetic://` 引用。
- `TestUiRealBrowserOptional`：可选真实浏览器回归。仅在 Playwright 与本机 Edge/Chrome 可用时运行，缺失时自动跳过，不是强制依赖；在合成临时根上实际完成两项合成偏好的批准、刷新、显式启用画像、纠正、单项撤回、整体停用及重新启用与各自刷新后的持久化验证：验证新按钮/通知/说明文案，单项撤回的偏好重新启用后仍不恢复，整体停用后重新启用恢复未单项撤回的已批准偏好；并在真实浏览器可见文本中断言页头未验证横幅、审核/画像表单提示、`synthetic://` 来源引用及操作/刷新后的边界文案持续可见。单独运行：`python -B -m unittest discover -s tests/suite_recall -p "test_suite_recall.py" -k RealBrowser -v`。

## 输出契约与限制

- 成功输出统一含 `contract`、`version: 1`、`ok: true`；错误输出到 stderr 为 `{"contract":"suite-recall.error","version":1,"ok":false,"error":{"code","message",...}}`，退出码 `2`/`3` 符合本地用法与状态错误。`sync`/`query`/`explain`/`review`/`profile` 的输出契约分别是 `suite-recall.sync`/`.query`/`.explanation`/`.review`/`.profile`。除既有错误码外，资格重复冲突为 `REVIEW_CONFLICT`（`2`/`409`），同步未完成哨兵为 `SYNC_IN_PROGRESS`（`3`/`409`）。
- 抽取是确定性标记规则，不做语义理解；同主题不同措辞的冲突是保守检测，需人工审核。过期判断使用 `--now`（服务使用启动时 `--now`，未传时使用请求时 UTC）。
- 本工具不对现有 Learning 数据库做 schema 变更；它调用现有 CLI。若指向已有 Learning 根，由 CLI 按其既有迁移/资格规则工作；建议始终使用隔离的临时/专用 Learning 根。
- 证据只接受显式 `synthetic://` 输入与自报标签，`provenance_verified=false`，不提供归档 gate 验证；不作线上召回收益推断。P0 的主动召回触发、评测和宿主接线未在此实现（由 P0 工作流负责）。
- 本地界面是单用户回环工具，不是多用户认证服务；不要反向代理到公网。Learning 侧每个候选的 `learning ingest` 与每次 `qualify` 各自事务化，不做跨候选的全局回滚；同步中途失败由 `sync_in_progress.json` 哨兵使旧派生状态失效，重跑 `sync` 幂等收敛并恢复，期间不会展示与 Learning 不一致的旧视图。
