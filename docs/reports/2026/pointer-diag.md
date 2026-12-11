# AM-POINTER 诊断（AM-POINTER-DIAG-20261208）

> 只读诊断。未改源码、未升版本、未改 `recall.json`、未重启宿主、未强杀任何宿主进程。
> 临时脚本与临时 config 只落在 `%TEMP%\opencode\am-pointer-diag\`，未提交。
> 诊断期间唯一被我终止的进程是我自己启动后挂住的 `memory_search` 子进程（PID 11236）：我的临时测量脚本先 `WaitForExit` 再读管道，而 `memory_search` 的完整 JSON（含 `source_status`/watermark）超过了管道缓冲，造成测量脚本自身死锁；与 AM 行为无关。后续与 r7 同款的脚本改为异步排空 stdout/stderr，不再出现。

## 0. 六行摘要

1. **无法在本机复现 29.6 s**：同一二进制（0.3.3，SHA256 `FAD67174…D561`，与 r6 验收的 `fad67174…` 一致）、同一脚本/参数，本机官方 `90-audit -AgentMemoryOnly` 的 AM-POINTER = **335 ms**；手工连续 5 次 = **301–986 ms**（首跑偏冷，其余约 300 ms）。
2. **探针没有 MCP 握手**：它是一次性 `agent-memory.exe pointer`。构成约为「进程启动 2–8 ms + 配置加载 3–9 ms + 指针检索 285–325 ms」；3 个常驻 `agent-memory.exe mcp` 子进程全程保持 3 个，未参与、未新增。
3. **不是 0.3.3 回归**：同一份 schema 5 索引上，0.3.2 中位 **2,125 ms**、0.3.3 中位 **294 ms**，0.3.3 反而快约 7 倍（0.3.2 还多读约 32% 的索引字节）。
4. **冷/热是最大变量**：同机清空 standby 后首跑 **1,350 ms**，随后热跑 **294 / 304 / 367 ms**，冷比热多约 1.05 s；每次 pointer 逻辑读 **约 200 MB / 约 43,000 次读**。
5. **结论：90 的 29.6 s 是「冷缓存 + 慢存储 / 索引重建争用」**，不是代码回归、不是 CPU/扫描负载、不是 MCP。`-AllowArchivedData` 根本不进入 pointer 分支，5.3 / 19.4 / 29.6 s 之间的差异是运行时刻的缓存与 IO 环境差异，不是确定性代码行为。
6. **建议**：r7 的探针超时已是 60 s（r6 是 30 s），**不必再抬阈值**；给探针加「先预热一次再计时」或「索引锁在时 SKIP」，并把 >5 s 记为 WARN。若要真正把 90 的冷启动延迟降下来，需要减少 pointer 每次约 200 MB 的读（hermes 未建索引占约 48 MB、opencode 约 83 MB），那是检索路径改动，另立计划。

---

## 1. 环境与测量口径

| 项 | 值 |
|---|---|
| 机器 | `desktop-cd8nhi3`，i7-14700K（20C/28T），128 GB RAM，测时空闲 88.8 GB |
| C: 盘 | ZHITAI TiPlus7100 2 TB NVMe，测时剩余 81 GB |
| AM 版本 | 0.3.3，`agent-memory.exe` SHA256 `FAD671747E1772474E9BFD4911255157E5BD4849E81CFC619E49AFD7EF36D561` |
| 0.3.2 备份 | `~/.agent-memory/backup/pre-0.3.3-20261208-111558/agent-memory.exe`，SHA256 `7695DD9C…8A67` |
| 索引 schema | 全部 `5`；opencode 429,668 行 / fts 5.2 GB；codex 108,868 / 1.8 GB；claude_code 61,919 / 1.6 GB；dsh 20,741 / 200 MB；workbuddy 746；hermes `index:false` |
| pointer 源 | opencode、codex、claude_code、workbuddy、dsh、hermes（`RECENT_SOURCE_KINDS`，共 6 个） |
| 探针命令 | `agent-memory.exe pointer --config ~/.agent-memory/recall.json --request @<json>` |
| 探针请求 | `query="开场指针自检 synthetic pointer probe"`、`session_id="agent-memory-audit-probe"`、`host="audit"`、`now=<UTC>` |
| 计时方式 | 与 r7 `Invoke-AgentMemoryPointerProbe` 一致：Stopwatch 包住 `Process.Start` → `WaitForExit(60000)`，异步排空 stdout/stderr；墙钟含进程启动 |
| 后台对照 | 3 个常驻 `agent-memory.exe mcp`（父进程 `opencode-cli serve`，全程 3→3）；无 `agent-memory index`；中途有一次 `90-audit -AgentMemoryOnly` 派生的 `audit-scan`（扫 `~/.session-evidence` 3.15 GB，约 7 min，约 1 核）在跑，正好用作负载对照 |

> 说明：AM-POINTER 探针是「真实跑一次 pointer 并计时」，不是 MCP 调用。任务里提到的「MCP 握手」在这条路径上是 **0 ms**；宿主侧的 3 个 mcp 进程是长驻服务，探针不会新建也不会握手。系统负载除 CPU% 外，另抽样了 `PhysicalDisk(_Total)` 的读速率与队列长度：空闲时队列 0.00、读约 3–8 MB/s；`audit-scan` 期间磁盘读持续但队列仍未打满，pointer 未受显著影响（见 §2.3）。

---

## 2. 五次耗时表

### 2.1 主表：连续 5 次（r7 同款 `@file` 请求，测前一段空闲）

| # | 墙钟 ms | 响应内 `elapsed_ms` | 进程+配置开销 ms | reason | candidates | mcp | index 进程 | CPU% | 空闲 MB |
|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|
| 1 | **986** | 977 | 9 | below_threshold | 1 | 3→3 | 0 | 9 | 88,538 |
| 2 | 318 | 312 | 6 | below_threshold | 1 | 3→3 | 0 | 20 | 88,510 |
| 3 | 304 | 298 | 6 | below_threshold | 1 | 3→3 | 0 | 34 | 88,494 |
| 4 | 310 | 304 | 6 | below_threshold | 1 | 3→3 | 0 | 28 | 90,949 |
| 5 | 301 | 295 | 6 | below_threshold | 1 | 3→3 | 0 | 1 | 90,984 |

首跑 986 ms 是「上一轮测试把索引页挤掉后重新读盘」的冷态；第 2 次起回到约 300 ms。这本身就说明**探针值强烈依赖测量前的缓存状态**。

### 2.2 另一组 5 次（已完全热缓存）

| # | 1 | 2 | 3 | 4 | 5 |
|---|---:|---:|---:|---:|---:|
| 墙钟 ms | 302 | 300 | 330 | 321 | 301 |
| 响应内 ms | 294 | 294 | 325 | 315 | 295 |

### 2.3 负载对照：同一探针，在 `audit-scan`（3.15 GB 扫描、约 1 核）运行期间连续 5 次

| # | 1 | 2 | 3 | 4 | 5 |
|---|---:|---:|---:|---:|---:|
| 墙钟 ms | 332 | 315 | 298 | 321 | 304 |
| CPU%（采样） | 85 | 9 | 20 | 31 | 15 |

**CPU/扫描负载不是决定因素**：扫描把一颗核打满时，pointer 仍是约 300 ms。

### 2.4 官方 90-audit 的同一项

本机 `90-audit.ps1 -AgentMemoryOnly`（r7）日志：

```
AM-POINTER  PASS  开场指针可用：判决 below_threshold（无候选不注入）；耗时 335 ms
```

这一轮正是与 `audit-scan` 同一次审计，AM-POINTER 仍为 335 ms。

---

## 3. 耗时构成拆解

| 组成 | 实测 | 说明 |
|---|---:|---|
| 进程启动 | 2–8 ms | `agent-memory.exe --version` 5 次：8/4/3/3/2 ms；`surface --json` 5–8 ms |
| 配置加载 + 早退 | 3–9 ms | `pointer` 用模板查询（`介绍一下这个仓库`）走 `template_opening` 早退：墙钟 3–9 ms，内部 `elapsed_ms=0` |
| 指针检索 | 285–325 ms | 响应自带 `elapsed_ms`；含 6 源 hybrid 检索（词法 + 语义 RRF）、BM25 判别、对选中会话的一次 `memory_recent` 元数据读取 |
| 管道/收尾开销 | 5–9 ms | 墙钟 − 响应内 `elapsed_ms` |
| **MCP 握手** | **0 ms** | 探针不经过 MCP；宿主 3 个 mcp 进程为长驻，探针前后恒为 3 |
| **单次逻辑读** | **约 196–215 MB / 42–47k 次读** | `GetProcessIoCounters` 采样；冷热都读同样的字节量，差别只在命中缓存还是落盘 |

热态下 1 次 pointer 的读量按源拆分（单源临时 config，只读、不动生产配置）：

| 源 | 逻辑读 MB | 读次数 | 热态墙钟 ms | 备注 |
|---|---:|---:|---:|---|
| opencode | 83.0 | 16,884 | 357 | 429,668 行 / 5.2 GB，主导项 |
| hermes | 48.5 | 12,507 | 68 | `index:false`，走 state.db 扫读 |
| codex | 34.3 | 6,827 | 238 | 108,868 行 |
| claude_code | 17.6 | 3,445 | 191 | 61,919 行 |
| dsh | 7.9 | 1,697 | 153 | 20,741 行 |
| workbuddy | 1.5 | 393 | 141 | 746 行 |
| **6 源合计** | **约 200** | **约 43,000** | **约 300** | 源间并行，墙钟接近最大值而非求和 |

> 单源数字含进程启动与配置加载（约 10 ms），源间并行，所以合计不严格等于分项相加。
> 查询变短不会显著减读量：`远程桌面`/`指针` 单查仍约 110 MB / 约 20k 次读，`synthetic pointer probe` 约 201 MB。也就是说约 110 MB 是「六源 hybrid 检索」的固定底噪，长查询再加约 90 MB。

**结论**：热态 300 ms 是「读约 200 MB 命中缓存 + 一次混合检索」；90 的 29.6 s 中，CPU 只占很小一部分，绝大部分是**等存储**。

> 旁证：单独跑 `memory_search`（同 6 源、同查询、异步排空管道）墙钟约 300 ms、返回 10 条，`hermes` 报 `degraded`（未建索引）；与 pointer 内部 `elapsed_ms` 同量级，说明 pointer 的约 294 ms 就是检索本身，pointer 只额外做了 BM25 判别和对选中会话的一次元数据读取。此前我遇到的一次 66 s / 超时，是临时脚本未排空管道与审计扫描叠加，不是 AM 常态。

---

## 4. 0.3.2 vs 0.3.3 对照

同一份 schema 5 索引、同一 `recall.json`、同一探针，交替跑 3 轮（避免时间漂移）：

| 轮次 | 0.3.2 墙钟 ms | 0.3.2 reason / cand | 0.3.3 墙钟 ms | 0.3.3 reason / cand |
|---|---:|---|---:|---|
| a | 3,991 | no_candidate / 0 | 301 | below_threshold / 1 |
| b | 2,108 | no_candidate / 0 | 294 | below_threshold / 1 |
| c | 2,125 | no_candidate / 0 | 291 | below_threshold / 1 |
| 中位 | **2,125** | — | **294** | — |

- 读量：0.3.2 约 **264 MB / 30.3k 次读**；0.3.3 约 **200 MB / 43k 次读**。
- 0.3.2 冷跑一次 3,302 ms；0.3.3 冷跑 1,350–1,494 ms。
- 差异**稳定且方向相反**：0.3.3 更快。**不存在「0.3.3 变慢」的回归证据**。
- 口径说明：0.3.2 是在 0.3.3 建的 schema 5 索引上跑的，读量与索引路径同量级（264 MB / 30.3k 次，未见退化为全量扫 JSONL）；它返回 `no_candidate` 而 0.3.3 返回 `below_threshold`，说明二者结果集/通道路径有差异，但慢的是 0.3.2 自身路径。这个对照足以排除「0.3.3 引入 29.6 s 回归」，不构成反向证据。

---

## 5. 索引冷热对照（opencode 429,668 行 / 全 6 源）

方法：用 `NtSetSystemInformation(SystemMemoryListInformation=80, MemoryPurgeStandbyList=4)` 清 standby list（需 `SeProfileSingleProcessPrivilege`，本机为管理员；只清缓存，不杀进程、不改配置），随后立即跑一次（冷），再连续跑（热）。

| 状态 | 墙钟 ms | 响应内 ms | 逻辑读 MB | 读次数 |
|---|---:|---:|---:|---:|
| 冷（purge 后首跑） | **1,350** | 1,312 | 214.8 | 47,355 |
| 热 1 | 294 | 285 | 196.7 | 42,709 |
| 热 2 | 304 | 291 | 195.2 | 42,333 |
| 热 3 | 367 | 320 | 197.3 | 42,875 |

单源冷热（同样 purge 后测）：

| 源 | 冷 ms | 热 ms | 逻辑读 MB | 冷态有效吞吐（约） |
|---|---:|---:|---:|---:|
| opencode | 1,494 | 390 | 83.0 | 约 75 MB/s |
| hermes | 994 | 76 | 48.5 | 约 53 MB/s |
| 6 源合计 | 1,350 | 294 | 约 200 | 约 190 MB/s（并行，opencode 主导） |

**冷态只多约 1.05 s**，因为本机是 NVMe + 88 GB 空闲内存，索引基本能被缓存接住。

> 这是冷态的**下限**：standby 清理只赶走文件缓存，不清其它进程的工作集；真实重启后的冷启动只会更冷。
> 如果 90 的可用内存小于索引工作集（本机 6 源 fts 合计约 8.6 GB，加 vectors 与宿主），缓存就接不住，**每次 pointer 都会部分落盘**——这也解释了为什么 90 的复跑仍是 29.6 s，而不是回落到 0.3 s。

### 对 90 的定量外推（推断，非 90 实测）

- 90 的 r6 验收记录：opencode 索引 **2,244.6 s**；本机同源一次索引更新（同为 `finalize` 读约 62 GB）**90.2 s** → 约 **25 倍**差距。
- 本机 pointer 冷读增量约 **1.05 s / 约 200 MB**（约 190 MB/s）。按 25 倍折算 → **约 26 s**，再加约 0.3 s 热态工作，落在 **26–30 s**，与观测的 **29.6 s** 吻合。
- 5.3 s（首跑）≈ 部分命中；19.4 s（`-AllowArchivedData`）与 29.6 s（复跑）≈ 更冷 / 与索引重建或其它审计争用更重。**`-AllowArchivedData` 不经过 pointer 分支**（它只影响 P6 运行根策略），所以这三次的差异不能用该开关解释，只能解释为运行时刻的缓存/IO 环境不同。
- 90 的存储若在随机 4K 上更弱（HDD、USB、网络盘或队列受限），6 源并行读不会像 NVMe 那样重叠，总时间会接近各源之和；本机分项读量之和正好约 193 MB，与 29.6 s / 约 6.5 MB/s 的有效吞吐一致。

> 外推的边界：90 的 2,244.6 s 是整源构建，本机 90.2 s 是增量更新，两者的工作量不完全同构；25 倍是数量级指示，不是严格同口径。但「冷读约 200 MB、有效吞吐低一个数量级」足以解释 30 s 量级的观测，不需要假设代码回归。

---

## 6. 结论

| 假设 | 判定 | 依据 |
|---|---|---|
| 0.3.3 代码回归 | **排除** | 同哈希二进制本机 300 ms；0.3.3 比 0.3.2 快约 7 倍；0.3.3 读量更少 |
| CPU / 后台扫描负载 | **排除为主因** | `audit-scan` 打满约 1 核时仍 298–332 ms；官方审计同轮 335 ms |
| MCP 握手 / mcp 子进程 | **排除** | 探针是一次性 CLI，无 MCP；mcp 进程数全程 3→3 |
| 冷缓存 + 慢存储 / 索引重建争用 | **最可能** | 同机冷 1,350 ms vs 热 294 ms；90 索引操作慢约 25 倍，按冷读量外推 26–30 s，与 29.6 s 吻合 |
| 阈值本身过紧 | **是放大因素** | r6 为 30 s，29.6 s 已贴线；r7 已改为 60 s |

一句话：**90 的 AM-POINTER 29.6 s 是「冷索引 + 慢盘/重建争用」下的 I/O 等待，不是 0.3.3 回归；本机同二进制同脚本为 300–335 ms。**

---

## 7. 建议（含代价）

### A. 阈值：不改，或只做「r6 → r7 的 60 s」

- r7 的 `90-audit.ps1` 默认已是 `$pointerTimeoutMs = 60000`，并支持 `AM_POINTER_TIMEOUT_MS` 覆盖；r6 的 30 s 才是贴线的那一版。
- **建议**：继续用 r7 的 60 s，不再往上抬。
  - 代价：真挂起时最多等 60 s 才判失败（比 30 s 多等 30 s）。
  - 不建议抬到 90 s+：回归会更晚暴露，且没有证据表明 60 s 不够。
- 可加软档：`>5 s` 记 WARN（可见但不失败），`>60 s` 才 FAIL。代价：验收对「慢但正确」更宽容，需在回执里保留 `耗时` 字段以便看趋势。

### B. 探针预热（推荐，成本最低）

- 先跑一次**不计时**的同参数 pointer（上限 60 s），再计时第二次。
- 本机实测：第二次稳定在 **294–367 ms**；首跑冷态 986–1,350 ms。
- 代价：探针总时长在最坏情况约翻倍（冷机首次最多 60 s），但**被测数字稳定、跨机可比**。
- 判定规则：若预热后仍 >10 s，才说明是环境持续争用或真回归，应 FAIL/WARN，而不是把冷启动记成回归。

### C. 等空闲 / 等索引锁（针对「重建期间跑审计」）

- 探测前检查是否已有 `agent-memory index` 进程或索引锁；重建/审计扫描期间 **SKIP 或 WARN**，不计入耗时判定。
- 代价：90 安装后重建 opencode 要 37 min，验收需等待或延后；但这能避免「把重建争用当成回归」，也避免重建被探针进一步拖慢。

### D. 长期降延迟（需单独计划，不在本次改）

pointer 每次约 **200 MB / 43k 次读**，其中：

- opencode **83 MB**（429k 行，主导）；
- hermes **48 MB**，且 `index:false` 走扫读——给 hermes 建索引或把 hermes 从 pointer 源里去掉，可省约 1/4 读量；
- 其余 codex 34 MB、claude_code 18 MB、dsh 8 MB、workbuddy 1.5 MB。

可选方向：先查 `session_titles` 再查正文、只对 top-k 取正文、限制 FTS 短语集合。收益是把冷读降一个量级，代价是改检索路径，需独立评审 + 回归矩阵。**本次不建议顺手改。**

相关入口（只读定位，未改）：

- `agent-memory/src/recall/pointer.rs:220-231` — pointer 选择全部 6 个会话源（含未建索引的 hermes）；
- `agent-memory/src/recall/pointer.rs:236-251` — 构造 6 源 hybrid 检索并调用 `memory_search_with`；
- `agent-memory/src/recall/fulltext/mod.rs:1936-1947` — `match_expression` 把每个长词作为 AND 短语，决定 FTS 读放大的上限。

### E. 不建议

- 不建议靠继续抬阈值掩盖 30 s 延迟（用户侧开场指针仍会慢）。
- 不建议把探针查询改短来「变快」：短查询仍约 110 MB，收益有限，且降低覆盖。

---

## 8. 复现命令（临时脚本，未提交）

脚本在 `%TEMP%\opencode\am-pointer-diag\`：

- `probe4.ps1`：r7 同款 5 连跑（`@file` 请求、60 s 超时、墙钟 + 内部 `elapsed_ms` + mcp/index 计数）。
- `probe3.ps1`：带 `GetProcessIoCounters` 的逻辑读量与读次数（支持 `-Purge` 冷态）。
- `probe-src.ps1`：按源拆分的临时 config（只读生产索引，只写临时 config）。
- `purge-standby.ps1`：`NtSetSystemInformation(80, 4)` 清 standby list（管理员）。

关键结论只依赖生产二进制与生产 `recall.json`，临时脚本不进入仓库，也不改变任何运行时配置。未对 AM 插桩：耗时取自进程墙钟与响应自带的 `elapsed_ms`，读量取自 `GetProcessIoCounters`，冷态用系统 standby-list 清理构造。
