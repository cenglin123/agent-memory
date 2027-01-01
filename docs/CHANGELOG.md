# 变更记录

## 2027-01-01

### Windows 0.3.10 持续写入期间的升级与查证

#### 变更内容
- 针对 #3，OpenCode 旧布局使用一致视图、断点前缀核查、原子切换及分批追平。回读、近期记录和归档补缺均核对当前授权。构建输入 f3b6adb。变更、校验值与实测范围见 [0.3.10 记录](releases/0.3.10.md)。

#### 迁移影响
- 用户可保持源应用运行并关闭已移交后台的向导。保留 0.3.9 的有效恢复点及旧包，按现有定时设置继续更新。详见[操作步骤](deployment.md)。

---

## 2026-12-30

### Windows 0.3.9 发布核对

#### 变更内容
- 构建输入 b803927。保留索引兼容性、断点、当前授权和向量复试的校验。独立验收 PASS 覆盖程序谱系、隔离升级、恢复、按授权逐键核对和三种宿主的合成会话。详见 [0.3.9 发布记录](releases/0.3.9.md) 和 [后续验收](plans/active/20261229-smooth-upgrade.md)。
- 主机实际升级后完成检索和原文回读，关窗后后台自行完成。两项既有调度设置保持一致，定时增量已核对系统事件与程序回执。另一个设备仍待实机确认。

#### 迁移影响
- 当前授权限制旧索引和原文引用。未选目录中的旧条目继续排除，原件不变。保留升级前的备份和可用旧包。
- 保留知识库冷进程延迟例外和原目标。以下同日候选记录只描述各阶段的结果。

### Windows x64 0.3.9 候选升级与恢复

#### 变更内容
- 核验旧索引兼容性，按来源保存可续接的迁移进度，限制向量异常影响，报告已观察到的坏行与权限缺口。保留现有接入和历史，实际从机与正式渠道待验。

- DSH 完整行解析失败时保留缺口，复查旧载体，避免追加时沿用已改写的记录。修复大归档影响其他来源补充、长会话检索与回读不一致的问题。

#### 迁移影响
- 使用完整配套向导，先核对来源与可用空间。程序更新后另查各来源覆盖。恢复时保留当前授权，详见 docs/deployment.md。

- 大向量库的独立进程按行解码和打分，降低首次检索时的峰值内存。索引格式、检索范围和排序规则保持不变。
- 当前为 9d3a331 本地候选，未放行。性能、覆盖和恢复边界见 docs/releases/0.3.9.md。
- 首次独立复核 FAIL。百万条真向量首次检查为 7.095 秒，已将计划中误勾选的 5 秒验收项改回待验，保留首次与后续记录。
- 新上下文复核本地候选记录 PASS。核对两仓 5 秒项均待验，清单与独立复建摘要一致，默认测试和启用 test-hooks 的测试均无失败。实际设备、冷启动性能和正式分发仍待验。

### 减少 Windows 知识库冷启动等待并限制失败清理时间

#### 变更内容
- 构建工具链固定为 Rust 1.100.0。Windows 受控子进程在作业绑定后只恢复自有主线程，提前退出时立即取结果。启动和输入失败的回收等待有上限。保留旧工具链编译路径和主机授权校验。独立代码复核 PASS，候选实物、最低版本及放行情况分列于 0.3.9 记录。

#### 迁移影响
- 不改配置、授权或索引。正式发布前保留 0.3.8 和恢复材料。

### 核对 Windows 0.3.9 原文回读候选与兼容升级

#### 变更内容
- 新上下文独立核对受控子进程、收件、设备检查包与计时复算，范围内 PASS。两次构建与独立重建的程序一致。隔离环境四轮正常向导均在关窗后自行完成，6,528 次计时有 18 组 P95 超限。发布验收 FAIL，保留百万向量首次超限和首组宿主完整引用不一致，实际主从机与正式渠道待验。详见 docs/releases/0.3.9.md。

#### 迁移影响
- 暂缓发布，继续保留原版本、权限与恢复材料。

### 减少百万行新库与大归档的重复工作

#### 变更内容
- 只在构造私有临时库时分批写入有限数量的已脱敏会话元数据，不重排存量索引。大归档补缺可在正常刷新中补记可选清单摘要。回读先核实全体清单再限定原文，保留跨路径引用、域和撤权检查。新增恢复、旧库、同名替换和并发收权回归。性能数字与局限见升级验收计划。当前仅为 Windows 候选，未发布。

#### 迁移影响
- 旧库仍可走原校验。缺少辅助信息时只允许经验证的刷新补齐，回退不恢复先前授权。

### 核对新库和大归档的候选实现

#### 变更内容
- 独立静态复核 PASS，覆盖私有库批次边界、清单摘要与当前授权、原文引用和缓存复核。Windows 本地普通测试通过 2,048 项，带故障注入的测试通过 2,125 项。两组各有 8 项按原设置忽略，重叠用例不相加。格式、只读边界与 Clippy 退出正常。既有警告仍在。

#### 迁移影响
- 仅为源码检查，跨文件同时变化时不承诺原子快照。正式构建、安装和验收结论单列。

### 复核 Windows 0.3.9 候选构建与隔离收件

#### 变更内容
- 更新 149 个构建输入对应的清单、升级计划和分组计时。独立完成审计 PASS 限于本地候选记录。程序与清单摘要、百万行兼容迁移、关窗后台续作及三宿主拒读证据见 docs/releases/0.3.9.md。日常 0.3.8 与候选存在版本和摘要差异。使用隔离向导实际安装的记录和程序检查，通过脚本、工作流和审计。部分知识库冷进程超限，双机、真实调度和正式分发仍待验，不放行。






---

## 2026-12-29

### Windows x64 0.3.8 阶段版本

#### 变更内容

- [构建摘要与盲审处置](releases/0.3.8.md)列出 11 个遗留问题的实测范围、配套修复和信任限制。核对选择范围和回读原件，处理 Windows 采集中断、索引健康探测与向量失效。
- [阶段交付](plans/completed/20261229-windows-checkpoint.md)经新上下文独立审计 PASS，核实构建输入、三个分发文件、授权边界和故障恢复。使用合成记录复核三个宿主命令行的六次模型调用会话。
- 以合成记录核实升级、回读、回退和重装。独立复核发现的路径重定向、旧标题与禁用源探测缺口已补回归，修复后专项审计 PASS。

#### 迁移影响

- 保持现有授权。按[升级说明](deployment.md)先备份，升级后刷新索引并重启使用旧配置的助手。旧版仅在相容的隔离环境验证回退。

## 2026-12-27

### 0.3.7 Windows 核心和项目选装

#### 变更内容

- [0.3.7 构建与校验](releases/0.3.7.md)让 Learning 导出只读打开，包含兼容性与独立程序验证。构建清单使用仓库约定的 LF，保证源码、套件和分发文件的字节一致。双构建和两套临时接收端的升级与回滚均已验证。
- 项目绑定和撤回单一目录文件时也备份原件。预览发现待处理的同名临时文件就停止，避免先改项目。配套知识库查询按当前可见范围再次过滤旧索引，使用经过验证的整套工具。30 项工作方法测试通过。
- 同步 IKB 的 Windows 路径修复。查询工具按新摘要绑定，已定制的方法仍由维护者核对。宿主守卫由项目单独确认。
- [正式交付与现场核查](reports/2026/20261227-workflow-rollout.md)记录 32 次业务会话及 8 次诊断。方法正文区分宿主只读授权与项目工具许可，明确离线记忆与正文检索的边界。
- 独立现场审计 PASS。两处项目提交树与预演一致，三份提示词逐字节复原后重新启用。已装程序和清单与发布物一致。保留索引年龄与未验证入口等限制。
- [交付计划](plans/completed/20261227-workflow-rollout.md)分开核实四个来源、套件、设备与实际应用。独立技能内容未改动。

#### 迁移影响

- 按需安装和授权。已有配置和直接维护的正文可继续使用，没有项目绑定时沿用本地方法。未授权材料和包含其派生数据的索引仍须隔离。授权撤回仅影响后续查询。

### 共享工作方法随 Windows 套件选装

#### 变更内容

- 为直接维护的目录提供安装记录、兼容升级、保留定制与撤回、短查询和备份。增加交付与收件复验。[安装和使用](../scripts/workflows/README.md) · [接入与实测](reports/2026/20261227-workflow-release.md) · [计划](plans/completed/20261227-workflow-release.md)。
- 48 个真实主任务含四次双子代理交付。改进后的短入口在 18 个适用样本中提前读到 15 次。两仓实际改变验证顺序。输入未稳定减少，早期对照暴露合成私密标记，保留原始反例。收紧解释器和检索范围后复验工具，未再推断模型收益。

- Windows 选装候选 `39caf44` 独立实物审计 **AUDIT: PASS**。预览写入 WAL 辅助文件的 `9d03c32`、夹带本机发布根的 `0a6e742` 均被独立审查拒绝。`9b3867c` 的解压检查暴露缺链接和无 Git 问题。重建后核验四仓、向导包 942 项与命令行包 101 项，核对 48 组实际任务回执。Windows 方法 29 项、Suite 25 项、两版 PowerShell 各 23 项收件回归通过。六宿主检查仍为 PARTIAL，DeepSeek Harness 和 WorkBuddy 待现场复核。验收限本机 Windows 候选。

#### 迁移影响

- 已有项目先预览，核对工具与本地规则。不自动启用助手提示。正式 Windows 0.3.6 只能用直接维护路径，Learning 需另验只读构建。处理私密内容要用实际权限隔离。未发布、部署或升级生产项目。

### 在新旧代码仓和知识库选装共享工作方法

#### 变更内容
- 新增项目外的只读方法查询、按实际项目绑定及人工批准的 Learning 引用。IAD、IKB 来源提供可选入口和旧项目预览升级。AM 的 `learning export` 复用只读打开方式，防止在导出时补索引或迁移库。
- [现场报告](reports/2026/20261227-workflow-delivery.md)记录了 36 次新主控和一次双子代理协作。集中换一次建议后，新旧代码仓都执行了逐项合入和中间验收。四组同题观察没有整体提速。未启用自动学习。
- 独立完成审计 PASS。复算 36 份[主控回执](../tests/workflows/field-results.jsonl)，核对六个工具摘要、十二份旧版文件、121 项试用包清单及主线更新。临时批准前、批准后、否决后分别有 0、3、0 个代码仓可读，三个知识库不受影响。AM 工作流 22 项通过，check_all、audit 及三仓差异检查通过。防漂移检查三项通过，工作树未提交一项提醒。未验证其他宿主、真实库或向量检索。

#### 迁移影响
- 按[操作指南](../scripts/workflows/README.md)先在临时项目演练。直接维护无需升级 AM 程序，Learning 引用须等配套构建核验。见[完成计划](plans/completed/20261227-workflow-delivery.md)。当前仅本地来源与隔离验证，无版本变更、发布、宿主部署或生产库接入。

## 2026-12-26

### 精简 AM 回忆提示并用程序验证调用和回读

#### 变更内容
- 删除重复全局参数表和技能字段表。六项 MCP 参数仍采用同一合同，校验任务未知字段、类型及边界。程序按已选序号原样传递引用。CI 检查新增行、工具、示例和审计模板。独立复核 PASS，已用同词双会话修正日期范围例并验证两种构建。两款本地模型的 320 条主试验记录经独立重算。结果与失误见 [实测报告](reports/2026/20261224-context-budget.md)。已发布 0.3.5 未替换。

#### 迁移影响
- 构建与检查命令见 [部署说明](deployment.md)。字段、默认值和宿主调用方式从 agent-memory surface --json 获取，适用条件见技能的 references/requests.md。按需参考和模板经过合成夹具回读，旧范例可在 4b5cd98 核对。[计划](plans/completed/20261224-context-budget.md) 已归档。

### 区分源库领先时间与索引内时间差

#### 变更内容
- 按 [#2](https://github.com/cenglin123/agent-memory/issues/2) 在各类型的健康报告与搜索覆盖快照中提供可空的 source_lag_seconds。明确实时探测、构建快照、缺少时间和预算耗尽的差别，见 [索引健康说明](recall.md)。

#### 迁移影响
- 向后兼容。现有索引可直接读取，保留 lag_seconds、原退出码和可配置的探测预算。未发布新二进制。

### AM 0.3.6 核心与 Windows 升级

#### 变更内容
- 公开分支完成 0.3.6 可复现双构建。索引滞后报告、回忆请求校验和精简提示随核心交付。两套隔离接收端验证升级、回滚和 CLI、MCP 回读。Windows 命令测试校验实际 JSON 结果，避免环境变量缺失造成进程提前返回。独立复核范围及附件校验值见 [0.3.6 发布记录](releases/0.3.6.md)。


---

## 2026-12-24

### AM 技能优先检索当前会话，随 0.3.5 分发

#### 变更内容
- 回忆对话时先在当前会话内检索并核对原文，减少多次上下文压缩造成的遗漏。遵守拒查与指定范围，证据不足时仅在获准范围内补查。更新 0.3.5 下载、校验、技能同步与回滚说明。

---

## 2026-12-19

### Windows RC23b 项目映射、自动回忆与历史引文

#### 变更内容
- 纳入接收端 v3 来源批准、项目映射和 evidence CLI，补充 DSH、WorkBuddy 等来源的会话过滤与索引覆盖检查。项目引文使用进程工作目录，避免解析请求提供的任意物理路径。配置示例见 [召回与索引](recall.md)，构建谱系和验收边界见 [分发计划](plans/active/20261217-distributable-memory.md)。
- 独立复核通过。Windows 路径确认对实际目录和请求目录均拒绝尾点、尾空格和保留设备名，工作目录边界回归测试通过。

### 本地实验与归档

#### 变更内容
- 在 docs/STRUCTURE.md 记录实验目录、归档核验和私有材料边界。

### 0.3.5 发布与 Windows 图形向导

#### 变更内容
- AM 版本与可执行文件一一对应。升级保护较新及未知构建，单包向导先显示本机检测和操作方案，确认后执行。见 [发布说明](releases/0.3.5.md)。
- 独立审查与三机验收见 [Windows 向导记录](plans/completed/20261219-windows-wizard.md)。



---

## 2026-12-17

### 设备事件有效性、替代依据与隔离分发验收

#### 变更内容
- 设备搜索和关联标题提示已替代、已弃用、到期复核、尚未核验、索引过期或状态未知。显式 superseded_by 通过同根单跳关联提供可回读的后继依据。严格查询隔离原目录，索引补读受分页和预算限制。分发验收脚本见 docs/deployment.md。独立新上下文静态复审 PASS，覆盖旧索引非法名称、严格快照、补读限制、缩进示例、零字节目标及回滚重查。仅涉及本地源码与隔离验证，未发布或装机。

### 本地项目边界与原文回读指引

#### 变更内容
- AM 以路径语义区分 POSIX 和 Windows 项目键。工作树仅在主仓结构、登记目录、反链及共享范围均匹配时归并。会话指针按标识是否完整提示使用 memory_search，随后用命中 ref 调 memory_read。与套件 DSH 协同的独立静态复审通过。全量语义候选重排及短查询诊断见核心召回研究报告，未放宽注入阈值。跨设备授权仅在隔离副本开发。


---

## 2026-12-16

### Suite Recall P1–P3 离线经验治理

#### 变更内容
- 新增 scripts/suite_recall.py、suite_recall_engine.py、suite_recall_ui.py：严格版本化输入 v1、显式抽取与跳过原因、真实 Learning init/ingest/qualify/qualified 通道、状态/冲突/过期/替代解释查询。
- 新增本地回环管理界面（CSRF+Cookie、Host/Origin 校验、CSP、全量转义），支持项目场景浏览、证据/冲突查看、审批决定持久化与重建保护。
- 新增默认关闭的可选偏好画像：仅汇总已批准明确偏好，支持显式启用、纠正、单项撤回与整体撤回，权威规则不可覆盖。
- 新增合成样例 examples/suite-recall/input.json、用户文档 docs/suite-recall.md 与 tests/suite_recall 端到端/交互测试。
- P1 独立审计整改：输入引用限定显式 `synthetic://` 并以 `provenance_verified=false` 标明自报来源边界；抽取拒绝无问号中英文问句及 actor/owner 标签矛盾；替代关系无环校验。
- 跨项目/场景同规范化声明的本地 `reject`/`clear` 按统一序号裁决；批准绑定 `learning show` 资格事件基线，外部拒绝/清除后旧批准失效并要求重新批准；Learning 幂等重复但字段不一致返回 `REVIEW_CONFLICT`。
- 重建沿用首次 `created_at` 与当前 `revision`，原始内容变化提交 `current+1` 且 `updated_at` 不倒退；同步单次读取输入并写 `sync_in_progress.json` 哨兵，失败后旧状态以 `SYNC_IN_PROGRESS` 拒绝，重跑 `sync` 恢复；新增对应回归测试。
- 本地界面响应改为 `Referrer-Policy: same-origin`，同源浏览器表单 POST 携带真实 `Origin`；POST 仍拒绝 `null`、跨源及与 `Host` 不一致的源并保留 CSRF 校验；新增可选 Playwright + Edge/Chrome 真实浏览器回归（缺失自动跳过），覆盖批准、启用、纠正、撤回与刷新持久化。
- 界面证据边界整改（最终独立只读审计 `auditlearn.md` 的唯一阻断 B1）：总览页、项目页、候选卡片与偏好画像页（关闭与启用两种状态）在非折叠可见区域统一声明“输入仅声明来源”：`owner / interactive / 无召回污染` 等来源标签仅是显式合成输入的自报声明，未对归档或 Learning gate 独立核验，`provenance_verified=false`；移除“显式用户来源（owner / interactive / 无召回污染）”与“从显式、可追溯的用户来源抽取候选”等超出材料的表述。来源证据区、可解释轨迹、审核操作（批准/延期/拒绝/解除）与画像操作（启用/纠正/单项撤回/整体撤回）均附未验证提示，画像来源保留 `synthetic://` 引用；既有 `Referrer-Policy: same-origin`、精确同源 `Origin` 校验、CSRF/Cookie 与真实浏览器回归保持不变。`TestUiInteraction` 与 `TestUiRealBrowserOptional` 增加折叠外可见文本、操作表单提示及操作/刷新后边界持续可见的断言。
- 交付收口与独立审计证据：`auditlearn.md` 总体 FAIL 仅剩界面 B1，`auditone2.md` 原列第 4、5、8、11、12、13、14、15 项在机器输出/真实 Learning/账本/测试层面已实质修复；非阻断残留为 actor 矛盾词表覆盖不完整、整体撤回实为停用开关（再次显式启用会恢复未单项撤回的已批准偏好）、多进程并发/崩溃持久性未验证（UNCERTAIN）、真实浏览器回归可选、P0 主动召回/评测/宿主接线不在 AM 本实现内。本次修复后实测 `python -B -m unittest discover -s tests/suite_recall -v`：`Ran 22 tests in 28.265s` / `OK`（退出码 0），其中 `TestUiInteraction... ok`、`TestUiRealBrowserOptional.test_real_browser_approve_enable_correct_withdraw_reload... ok` 均实际运行非跳过；仓内文档门禁结果见交付报告。计划已归档至 `docs/plans/completed/20261216-suite-recall.md`（仅移本次计划，保留原历史内容）。本记录是执行者整改与自测证据，最终独立复审尚未执行（`UNCERTAIN`），不宣称最终复审已通过；未改 Rust、Cargo、schema、MCP、索引契约、用户配置或真实数据，未部署、未提交、未推送。
- **非阻断收口：独立复审 PASS（补丁前快照）与数字同步**：`finalaudit.md` 对审计时点 `2026-12-15T18:21:58Z` 的最终快照（AM HEAD `72d77014a76e67637103eff16dee05ee9ef89f0f`）给出总体 PASS：AM 完整 unittest `Ran 22 tests in 28.684s` / `OK`（真实 Learning 与真实浏览器非跳过），独立探针合计 166/166（p0-independent 34/34、dir-safety-independent 28/28、am-independent 93/93、browser-reject-clear 11/11）；套件侧 Node 插件测试 `tests 141 / pass 141 / fail 0 / skipped 0`、PowerShell 宿主回归 `PASS all 259 assertions (24 cases)`、真实 AM 隔离 E2E exit 0（正确指针 4/12：h01/h09/h14/h15；漏召回 8；误注入 0；重复 0；注入字符 `[358,359,360,362]`；插件耗时 `[35,34,35,34]` ms）。该独立 PASS 是本次非阻断收口补丁（actor 词表、画像停用/撤回文案与说明、套件夹具路径前缀、计划/变更记录同步）前的快照，不冒充对补丁后状态的独立复审；历史条目原文保留，本项仅追加收口记录。
- **actor 矛盾标签回归**：`NON_OWNER_ACTOR_TOKENS` 增加 `ai`、`llm`、`model`、`helper`，并增加中文子串标记 `助手`；`synthetic-ai`、`synthetic-llm`、`synthetic-model`、`synthetic-helper`、`助手` 以及大小写/下划线组合均归为 `contradictory_source_labels` 跳过负例，owner 正例与原有判定顺序不变。
- **画像停用/单项撤回界面与说明**：不改后端语义——整体 `profile disable` 仍是可再次启用的停用开关，重新启用恢复未单项撤回的已批准偏好；单项 `profile withdraw` 持久移除，重新启用和刷新后仍不恢复。界面按钮/标题/通知/正文改为“停用整个画像（可再次启用）”并同时明示两种语义，原动作名、通知代码与存储契约不变；同步 `docs/suite-recall.md` 与 `TestProfile`、`TestUiInteraction`、`TestUiRealBrowserOptional`。真实浏览器回归新增第二项合成已批准偏好，实跑确认停用后重新启用恢复未单项撤回项、单项撤回项持续不恢复。
- **本次补丁后执行者自测（非独立复审）**：隔离合成临时根下 `python -B -m unittest discover -s tests/suite_recall -v` -> `Ran 22 tests in 28.850s` / `OK`（退出码 0，`TestUiRealBrowserOptional... ok` 实际运行）；仓内文档门禁 `python -B scripts/check_all.py --quiet`、`audit.py check`、`maintain.py --check`（`memory index up to date`、`维护完成：无异常`）、`changelog.py titles --limit 5`（首条 `2026-12-16 / Suite Recall P1–P3 离线经验治理`）均退出码 0；未改 Rust、Cargo、schema、MCP、索引契约、用户配置或真实数据，未部署、未提交、未推送。

### DSH 后续轮本机 BGE 配对验收

#### 变更内容
- 真实向量合成测试固定集 5/12 → 8/12，留出集 0/12 → 1/12。独立回归 57/57，限定范围通过。实现位于 agent-suite，未部署。

#### 迁移影响
- docs/plans/active/20261216-real-vector.md → docs/plans/completed/20261216-real-vector.md

### AM 核心指针候选与评分对照研究

#### 变更内容
- 真实 BGE 合成实验与独立复核完成。项目优先和评分校准均出现新增误注入，未采纳。见 docs/reports/2026/20261216-core-recall-study.md。

#### 迁移影响
- docs/plans/active/20261216-core-study.md → docs/plans/completed/20261216-core-study.md



---

## 2026-12-11

### 0.3.4 发布：稳定性/性能整改与读回内存上界

#### 变更内容
- Wave 0：锁诊断带平台 errno（Unix `EWOULDBLOCK` / Windows 等价码）与损坏详情；`index.lock` 增加 `(pid, creation_time)` 身份，区分陈旧锁与活锁。
- Wave 1–2：FTS 索引改为 `fts-g<N>.sqlite` + `current.json` 指针（`INDEX_SCHEMA_VERSION` 由 5 升至 6，内置 SQLite 3.54.1）；首次普通 `index` 整源重建（`index_schema_changed`）；`mmap_size` 不再与 AM 缓存冲突；warm MCP 运行时驻留向量缓存、LRU 约束查询嵌入，并运行单一 `SnapshotWatcher` 线程。
- Wave 3：`index_all` / `capture_all` / `compact` / `scrub` / `audit_scan` / `replay` 使用 `min(cores, cap)` 工作池；AVX2 打分与标量参考按位一致，dispatch 决策可观测。
- 可复现构建：`lto="fat"`、`codegen-units=1`、`strip="symbols"`、静态 CRT 与 `/Brepro`，双构建 SHA-256 一致。
- 审计整改（十轮 codex，PASS）：内容校验的分批 archive 授权与两阶段 chunk 门控、确定性 hybrid 排序与 score-alias 计划钉、单事务 V1 镜像投影、按 watermark variant 的形状守卫与结构剥离、四种边界几何的 TCF 窗口拒绝、hybrid 延迟门（实测 40.9 ms / 500 ms 预算）。
- 盲审 MEDIUM 7：显式 `memory_read` 整对象读取以 `MAX_OBJECT_DECODE_BYTES`（64 MiB）+ 计数 sink 限界；记录读回直接对 carrier 做 skip-then-take 流式窗口，内存为 O(记录长度)，与 carrier 大小无关；SQLite delta batch 先解存储层、再流式解应用层 zstd 窗口；读回对象缓存按剩余 128 MiB 预算准入并在单次驱逐后重试一次；capture 借用 committed span，不再复制。

### 仓库治理与防漂移

- 根目录 32 份一次性报告归档到 docs/reports/2026/，文件名去掉 `am-` 前缀；删除 0 份。
- docs/plans/active/ 只保留未完成的全系统盲审；4 个已完成计划移入 docs/plans/completed/，10 份审计报告归档。
- .gitignore 补 *.exe、*.zip、*.sqlite、*.tmp；删除 2 个已合并分支（本地 + 远端）。
- 新增 docs/governance/DRIFT.md、scripts/check-drift.ps1，并接入 scripts/check_all.py；docs/STRUCTURE.md 登记 reports/completed/governance 入口。
- 13 个 tag 均已有对应 GitHub Release；0.1.x–0.2.4 的 docs/releases/ 历史说明不补写，以 Release 为权威。
- 完成后由两个新上下文子代理独立复核：Round 1 AUDIT: FAIL（控制字符/路径/计数等 6 项），修复后 Round 2 AUDIT: PASS。

## 2026-12-10

### 审计清单 ①–⑨ 整改（codex `gpt-6.2-sol` 一轮审计后的阻断与要求，含二/三/四轮复审修正）

#### 变更内容
- FIN-F06：`index_v1_session_rows` 改为一次 `open_readonly` 连接 + 一个 `BEGIN DEFERRED` 读事务，session info、message roles、part rows 走同一快照；受控替换测试证明投影钉在起始代际（红→绿）。二轮复审 CLOSED。
- 水印形状（冻结契约）：`IndexMeta::store` 对 `schema_version < 6` 的写入**按 watermark variant 在字段实际位置**剥离 v2 键——`files` 剥 `file_identity`+`change_time_ns`，`jsonl`/`dsh` 剥 `change_time_ns`+`full_sha256`，`sqlite-v2` 在**根级**剥 `db_header`+`shm_header`、stamps 内剥 `change_time_ns`（根级 header 位置由四轮复审纠正）；剥离不递归删 map key（路径键碰撞条目存活）；测试用 typed 结构构造 production-shaped 水印并做精确 JSON 等同断言，含四个 variant 与 schema 6 完整往返。
- KB 驱逐：deadline 检查移到驱逐调用之前；冷成功分支注释改为真实 lifecycle。二轮复审 CLOSED。
- 归档扫描预算语义：授权后的 chunk 完整产出（对象读取与词法比较不因过期中断）；预算检查在 phase 3 循环顶部与 chunk 尾各记一次；向量评分前最后一次时钟检查；确定性时间注入测试五个（收拢中段过期 / 授权期间过期 / decode 失败 corrupt-only（`DB_CORRUPT` fail-loud）/ **decode 失败发生在最后一个 unit**（混合结果：A 的 hit 产出 + `corrupt_objects` 计数断言 + `BUDGET_TIME`；对象选择用 captured identity 集合差）——红验证：移除 chunk-tail 记账、或 corrupt 误分类为 missing，都会失败）。
- AVX2 门等同测试：位等同断言（无排除带）、参考 norms 独立重算、**`DOT_BACKEND_SELECTED` 由生产 dispatch 分支写入并由 `dot_dispatch_backend()` 读取**（AVX2 机器断言 `"avx2"`，强制 scalar dispatch 即失败——红验证）、每阈值二分近界候选（int4 量化步长内）、one-to-two support 过渡钉扎。四轮复审 CLOSED。
- `W1-F24`：切点判定 `token_may_continue` 四条 grammar 规则（identifier run、digit-comma、digit-空格-unit、digit-切点-comma）；`next_pos` 的零重叠前进仅在 token 不可跨时发生，回撤以 overlap 为界（stride floor 移除）；**分隔符精确放在 lookback 首字节的 fixture**（comma case 的 `码` 后缀替换使 rounded raw_end 移到 16_382、首 lookback 字节移到 15_870，生产取整 helper 的几何断言即失败——红验证）覆盖 snap+stride 组合的 complete token 丢失回归。stride-floor mutation 的观察：**index consumer 的 complete-token 断言直接失败**（fixture 内第一个断言）；fallback consumer 共用同一 splitter，其失败是该共享 advance 逻辑的必然后果（fallback 断言在 index 断言之后，mutation 下未单独执行，不声称单独观察）；八个字节位置 × 完整 token/fragment 双侧。
- `call_surface` 诊断：`LockFailure` 区分争用与 OS 错误；Unix `EWOULDBLOCK` 按平台常量（Linux 11 / BSD 35，硬编码 Linux 值会把 macOS 争用误报为环境故障）+ 常量钉扎测试；`run_json` 失败保留 args/config/cache_root。三轮复审 CLOSED（macOS lock contention）。
- hybrid 性能门禁：`ORDER BY score` 别名消除 `bm25` 双算（EXPLAIN 断言求值一次）；2000 命中 × 8 KiB 载荷实测窗口延迟 40.9 ms，通过线 500 ms——达标发布。二轮复审 CLOSED。

---

## 2026-12-09

### Tier-2 AVX2 向量打分与文档同步

#### 变更内容
- 语义打分运行时分发 AVX2（v6 评分精度升级）：int8 点积每项 f32 舍入、8 路 f64 定序归并（无 FMA），范数 f64 平方；可移植参考与 AVX2 路径在所有有限输入位等同，排序等价由对照旧版串行 f32 基准的测试验证，生产验收门（`relevance.rs` 各阈值与 support-unit 聚合）的判定等同由 `production_acceptance_gates_classify_identically_under_both_scoring_paths` 测试覆盖。docs/CURRENT、recall、storage 同步活索引 schema 6、暖 MCP 运行时、多核确定性管线与发布构建形态。

---

## 2026-12-08

### agent-memory 0.3.3

#### 主要内容
- **索引期脱敏**：写入 `text` / `tool_input` / `tool_output` / `session_titles.title_text` 等正文与标题通道前，掩码 `sk-`、`ghp_`、`github_pat_`、`AKIA[0-9A-Z]{12,20}`、JWT、PEM/PGP 私钥块；`redact` 默认 `true`，`redact_patterns` 可追加正则。
- **输出脱敏**：索引、`scan_fallback`、`legacy`、独立 archive 扫描与 workbuddy/hermes/dsh 直接扫描的所有 `snippet`/`title` 在返回前按全文敏感区间掩码；窗口与私钥块相交即整段替换；`memory_read` 仍返回源原文。
- **索引身份**：`INDEX_SCHEMA_VERSION=5`，`redact-2` 规则指纹参与索引身份；`redact`/`redact_patterns` 变化触发 `redaction_changed` 整源重建，旧明文索引不可查询。
- **源级 `reason`**：`recall.json` 接受可选 `reason`（≤200，推荐枚举），`index-health` 与 `source_status[]` 带出；未知键仍拒绝。
- **统计**：`index --json` 与 `index-health --json` 输出 `redacted_units` / `redacted_fields`，不打印命中内容。
- **已知限制**：`memory_read` 返回源原文（显式读取）；按密钥原文检索不到（预期）；掩码后相邻普通词仍可检索。
- 详见 `docs/releases/0.3.3.md` 与 `docs/reports/2026/release-0.3.3.md`。

### 索引期凭据脱敏

#### 变更内容
- 索引写入前掩码凭据：`units` 三通道、`sessions` 全部标题写入路径（含 `refresh_sessions` / `refresh_session_labels` / 归档回退）、`session_titles`、`conversation_units.title` 只保存定长掩码；默认覆盖 `sk-`、`ghp_`、`github_pat_`、`AKIA`、JWT 与 PEM/PGP 私钥块，`redact_patterns` 只可追加
- `recall.json` 新增 `redact`（默认 `true`）与 `redact_patterns`；`redact:false` 为显式风险开关；开关或 patterns 变化写入索引身份，触发 `reason=redaction_changed` 的整源重建
- `doc_digest` / `index_sha256` / `text_sha256` 按掩码文本计算，重复索引幂等；`range_sha256` / `row_sha256` 仍按源文本计算以支持 `memory_read` 回读原文
- `index --json`（每个 source 与顶层）与 `index-health --json` 输出 `redacted_units` / `redacted_fields`，不打印命中内容
- `memory_search` 的所有结果路径（索引、`scan_fallback`、`legacy`、归档与各 provider 直接扫描）在返回 `snippet` / `title` / `related.title` 前统一掩码；片段窗口按完整文本的敏感区间校验，窗口与私钥块相交时整段替换为掩码；`memory_read` 仍按 ref 返回源原文
- `AKIA` 规则放宽为 `[0-9A-Z]{12,20}`，短样本（12/14 位）也掩码，单独 `AKIA` 不误伤
- `INDEX_SCHEMA_VERSION` 升到 5：旧索引自动重建，清掉此前可能写入的明文；文档见 `docs/recall.md`「索引期脱敏」

### 源级 reason 标注

#### 变更内容
- `sources[]` 新增可选 `reason`（1–200 字符，所有 `kind` 均接受；空白、非字符串、超长分别报 `empty_value` / `invalid_type` / `too_long`）；仅作文档说明，不改变索引与查询行为，未知键仍拒绝
- `index-health --json` 顶层带出 `reason`；`memory_search` 的 `source_status[]` 增加可省略的 `reason`，与运行时 `detail.reason` 分开
- 旧配置（无该字段）解析与输出不变；`CONTRACT_VERSION` 保持 4，因为未配置时新键不出现；文档见 `docs/recall.md`「agent-memory index」
- 安装器 `assets/scripts/recall_onboarding.py` 的配置校验同步接受并校验 `reason`，重装不会拒绝或丢弃该字段

## 2026-12-07

### agent-memory 0.3.2

#### 主要内容
- **会话标题参与检索**：独立 `session_titles` 标签索引 + 正文/标题双通道，融合后再分页；`units.title` 仅为展示副本，正文 BM25 不受标题长度影响；标题独有命中返回 `ok`。
- **调用面自解释**：`surface --json` 从真实 `inputSchema` 派生完整约束；错误带可执行 hint；`command_args` 优先，PowerShell 无法保真的字面量（`%VAR%`、尾随 `\`、`"`、弯引号）不输出 shell 形式，改给 argv + `command_note`。
- **回退正确性**：短词/长词回退遵守 `since/until/roles/kinds/session_kinds`；无法核验时披露 `short_terms_unfiltered` / `long_terms_unfiltered`，不静默声称覆盖。
- **分页与排序**：`next_offset` 一致；`auto` 按源内有效模式排序；空源不影响全局时间序与分页代表项。
- **截断不是错误**：`truncated`/`BUDGET_*`/`KB_TIMEOUT` 只进 `source_status` 与 `sources_incomplete`，不进 `errors[]`；KB 超时可用 `interpreter.kb.timeout_ms`（1000–120000）配置；`partial` 且内容未解析仍算错误。
- **archive 缺口收尾**：空载体标记 `empty_carrier`、仅缓存重建标记 `live_metadata_only`，重复投影为 0。
- **损坏索引隔离**：非 SQLite 索引先改名为 `.corrupt-<时间戳>` 再重建；`index-health` 给出可执行修复命令。
- **索引迁移**：`INDEX_SCHEMA_VERSION` 升到 4（`session_titles`），升级后首次 `index` 自动整源重建；详见 `docs/releases/0.3.2.md` 与 `docs/reports/2026/release-0.3.2.md`。
- **已知限制**：`scan_fallback` 下工具/思考内容与侧表正文可能漏召；大 reasoning 可能影响预算；`legacy` 不检索 reasoning。

### 会话标题参与全文检索

#### 变更内容
- 新增 `session_titles`（FTS5，每会话一行）作为会话标题索引，`units.title` 保留为展示副本；`INDEX_SCHEMA_VERSION` 升到 4，旧索引按既有机制整源重建（`index_schema_changed`），重建前查询报 `INDEX_STALE` 并回落扫描
- 查询拆正文通道（`units` 的三个正文列）与标签通道（`session_titles`），标题命中在分页前按会话取一条代表条目；标签通道没有固定 50 会话上限，按全量合格会话取时间端点，`offset` 可翻过任意页；`newest`/`oldest` 先合并正文与标签再切页
- 标题不放进 `units` 行：FTS5 的 bm25 用整行 token 数做长度归一，标题列会按标题长度稀释正文分值（实测把 `s-main`/`s-worker` 的顺序反转，权重 0 也避免不了），因此同一正文语料、同一命中行下正文评分与改前一致
- 短于 trigram 最小长度的词由窄表 `sessions`（每会话一行，索引写入时维护）回答；Claude Code `ai-title`、WorkBuddy AI 标题、Codex 线程标题等宿主标题成为会话标签。标题记录即使不产生 unit 也会刷新标签；无变化轮次不写索引
- 布局迁移改为单事务 DROP + `migration_state=half_migrated` 标记；v3/half 状态在查询与 `index-health` 中一致报告为需重建，不再出现 `index_meta_missing` 或假健康
- 审计返工 B1–B5 与逐条回归见 `docs/reports/2026/title-search.md` §7；文档见 `docs/recall.md`「Session labels are searchable」
- R5：`auto` 的全局时间排序只受有命中的源影响，健康空源不再把顺序拉回轮询；标题代表条目按 `roles`/`session_kinds` 分页选取，不再有固定 64 行截断
- 长/短词回退在索引缺失/损坏/完好三种状态下都遵守 `since`/`until`、`roles`/`kinds`/`session_kinds`；过滤按源记录元数据核验，合规命中保留、违规排除，仅无法核验时披露 `short_terms_unfiltered`/`long_terms_unfiltered`，`partial`/`truncated` 与 `sources_incomplete` 不被改写
- 扫描元数据与索引投影对齐：V1/legacy 读取真实 `role`（缺失不默认 user），OpenCode 工具通道按 `tool_input`/`tool_output` 分类并区分 `tool_output` 的 tool 角色，V2 `session_part` 工具记录参与回退扫描，title=NULL 顶层会话复用 `interactive` 分类
- 回退扫描维持完整扫描投影（不引入 `fallback_scope="text_only"`）；索引缺失/损坏时可能漏召工具/思考内容、内联正文之外独立序号的侧表 `type='text'` 正文，且可能受大 reasoning 字节影响；已知限制见 `docs/recall.md`「scan_fallback 已知限制」
- 损坏索引可修复：`index` 打开缓存前把非 SQLite 内容移为 `<fts.sqlite>.corrupt-<时间戳>` 后重建；`index-health` 的 `index_unreadable` 给出带 `--config`/`--source`/`--rebuild` 的可执行提示，实跑退出 0 并恢复索引

### agent-memory 0.3.1

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`，支持 message / reasoning / function_call / function_call_result、worker 会话与 `memory_recent`
- 统一载体受保护 open（symlink/reparse、Windows 句柄路径、Unix dev+ino），回读增加位置/身份/上下文预算加固，旧 ref 超预算返回 `REF_LEGACY_UNBOUNDED`
- IAD 文档体系与凭据/发布分包闸门文档同步更新；详见 `docs/releases/0.3.1.md` 与 `docs/reports/2026/release-0.3.1.md`

### 预算截断与 KB 超时语义

#### 变更内容
- `truncated`（`BUDGET_*`、`KB_TIMEOUT`）不再进入 `errors[]`：仍由 `source_status`、`pagination.sources_incomplete` 与退出码 4/10 表达，`isError` 不变；预算截断是覆盖率限制，不是失败。`partial`（如 `CONTENT_UNRESOLVED`）仍保留在 `errors[]`。
- KB 子进程硬超时上限可配：`interpreter.kb.timeout_ms`（默认 18000，范围 1000–120000），仍受 `max_elapsed_ms_per_source - 2000` 约束；超时 `detail.budget` 带 `truncated`、`retryable`、`retry_after_ms`。
- archive 预算截断 `detail.budget` 增加 `truncated`、`scanned_records`、`total_records`；默认 32 MiB 与 20 s 预算不变。
- 实测与取舍记录：`docs/reports/2026/source-noise.md`。

## 2026-12-06

### 初始化文档体系

#### 变更内容
- 按 IAD large+git 拆分 README 到 docs 专题；新增 AGENTS/STRUCTURE/治理/审计/脚本；迁移映射见 docs/migration-map.md

### WorkBuddy 会话源

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`：索引 message / reasoning / function_call / function_call_result，支持 lexical、full-text exact、readback、`memory_recent` 与 worker 会话分类；格式与差异见 `docs/recall.md`，实现与测试矩阵见 `docs/reports/2026/workbuddy-provider.md`
- 审计修复：统一载体校验（symlink/reparse/布局/worker 文件名），ref 增加 `record_offset`/`record_len` 并直接定位，回读校验 session/message 身份并按 `max_bytes` 限制上下文；详见 `docs/reports/2026/workbuddy-rework1.md`
- 第二次审计修复：所有读入口共用受保护 open（Windows 句柄最终路径、Unix fstat dev+ino），上下文回读增加累计扫描预算并只读取目标附近区域；详见 `docs/reports/2026/workbuddy-rework2.md`
- 第三次审计修复：旧格式 ref 的上下文回读同样受累计扫描预算约束，无法在预算内定位返回 `REF_LEGACY_UNBOUNDED`，不退回全文件扫描；详见 `docs/reports/2026/workbuddy-rework3.md`

---
