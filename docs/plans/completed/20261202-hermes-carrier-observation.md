# AM-DESIGN-D-20261202 — Hermes 载体级观测（D 方案）设计稿 **v5**

**状态**：completed（0.2.5 已发布；本稿保留 v5 设计基线）。v4 复审为 **ACCEPT WITH CHANGES**（四组中第 2、3 组已解决，第 1、4 组各剩一条，共 3 个阻断项）。v5 **只**解决这三个阻断项（见 §0.6），不改动已判定解决的部分、不新增章节结构。**本阶段只出设计与文档：未改一行代码、未升版本、未装机、未写索引、未动套件仓。**

**范围**：`agent-memory` 的 `hermes` 源在 legacy 扫描下的观测与读回路径。目标不是"让告警消失"，而是把观测对象从"整棵 Hermes home"收敛到"真正被打开的 SQLite 载体"，并把并发、身份、数据库错误三类信号分开处理。

**背景**：0.2.4 的 `hermes` 源报 `SIDE_EFFECT_VIOLATION`（`observed root changed outside the C-level runtime artifacts`）。诊断稿 `../../reports/2026/hermes-sideeffect-diag.md` 记录了复现与代码路径；独立评议（`gpt-6.2-sol`）否决了诊断稿推荐的 C（取消整树窗口），指出其事实错误，并推荐 D。本稿落实 D，并按评审的五条必修项改到 v3。

## 本期平台承诺（先读这一条）

- **Windows（NTFS/ReFS，win32 VFS）**：只有 O1=O2=O3 由 `FileIdInfo`（卷序列号 + 128 位 File ID）逐项相等时，才输出 `identity:"verified"`。这是本期唯一的 `verified` 承诺。
- **Unix（所有 unix-family VFS）**：**不承诺 `verified`**。本期只承诺由 O1/O3 两个路径探测对象能确认的三类结论：`replaced`（O1 与 O3 的 inode/最终路径不同）、`missing`（O3 缺失）、`outside_root`（最终路径越界）；其余一律 `identity:"unknown"` + `carrier_identity_unverified_unix`，不阻断（`identity_strict` 可转阻断）。
  - 原因是证据强度不足：`HAS_MOVED==0` 只说明 SQLite 自己记的 `zPath` 在调用当刻未报变化，`pInode==NULL` 时它同样返回 0；`unix-none`/`unix-dotfile` 与默认 VFS 共用 `unixFileControl` opcode，不能凭"共用 opcode"当作绑定证据；`HAS_MOVED==1` 同时包含 `stat` 失败，不能等价于 `Bound(B)`。
  - **禁止**用普通文件句柄 open/close 去探测 Unix 数据库：POSIX `fcntl` 锁可能在进程关闭该文件的任一 fd 时被释放，探测本身会扰动 SQLite 的锁。Unix 只使用不扰动锁的**路径元数据**探测（`symlink_metadata`/`stat`，不 open 目标文件）。
- Unix 的 `unknown` **不阻断** D 的实现；Unix 的身份绑定另立设计（§11-11），本期 README 与本文都如实写明。

**一句话取舍**：观测要保留，但只观测载体；一致性由 SQLite 只读事务保证，不由 stat 差分保证；错误必须按固定优先级组合，不能用一个码盖掉另一个；**"看到同一个文件"必须由三个对象（配置入口、SQLite 实开句柄、结束时重解析）共同证明，不能由同一个句柄自比较代替**。Unix 本期只有两端对象，因此只降级为 `unknown`，不冒充 `verified`。

---

## 0. 修订记录（v1 → v2 → v3）

### 0.1 五条必修项与落点

| 编号 | 评审必修项 | v2 落点 | 结论摘要 |
|---|---|---|---|
| R1 | 身份比较的三个对象与平台边界 | §2.2、§2.5–§2.9、§3.2、§3.4、§3.6 | 新增**单文件探测**（不复用 `Window`）；比较 O1（open 前配置入口探测）/ O2（SQLite 实开主库句柄）/ O3（结束时从配置入口重走解析）；Windows 用 `SQLITE_FCNTL_WIN32_GET_HANDLE` + `FileIdInfo`（卷序列号 + 128 位 File ID），写清返回码/生命周期/降级；Unix 写清 `HAS_MOVED` 的范围与失败语义（**v3 已改为不把 `HAS_MOVED` 当绑定证据，Unix 只降级为 `unknown`**）；路径别名用同一 API 的最终路径逐组件比较；reparse 越界在 `Connection::open` 之前 fail closed；`NOT_FOUND`/`ACCESS_DENIED`/`identity_unsupported` 分开；写明"两次采样之间被恢复"的检测上限 |
| R2 | 事务结束点、预算、并发信号可执行化 | §4.2、§4.3、§4.6 | 删除 `SELECT 1`；`BEGIN DEFERRED` 后由 `load_sessions` 首次 step 建快照，逐会话 `load_messages` 同事务；**先 COMMIT，再在连接仍打开时做身份终检**；预算改为「行数/字节边界 + 取消请求 + 释放确认」（v4 修正：不再声称 `sqlite3_interrupt` 能抢占阻塞 VFS 或给墙钟上界）；撤销 `commits > 0`；删除 `SQLITE_BUSY_SNAPSHOT` 归因；空消息列表不重试；身份违规只增不减 |
| R3 | 错误优先级按真实执行路径落地 | §5.1–§5.4、§5.8 | 去掉会绕过终检的 `?`（改为分阶段记录 + 单一 finalize）；打开前建基线，各阶段失败都保留已有信号；内容校验在身份裁决之前，取得行时 `REF_STALE` 可降为 secondary，未取得行时 ref 新鲜度=未评估（不写"通过"）；fallback 注解不得覆写 Hermes 已选主码；验收从真实 S/R 入口构造组合 |
| R4 | strict、索引路径与共享调用方边界 | §6.2、§6.5、§7.2、§7.3 | 本期明确 **D1**：搜索在 `run_source_inner` 内、`effective_mode` **之前**拒绝；读回在**结构校验之后、`StrictSnapshot::create` 之前**拒绝（须把 ref 结构校验上移）；`open_db` 的另外两个调用方（全文索引构建、`memory_recent`）本期**保留兼容入口**，`DB_CORRUPT` 结论=**进入 recent 契约**；§7.2 修正 `index:false` 与缓存可被查询的事实，并选定"缓存命中只做活库健康检查" |
| R5 | 冻结响应、退出码、隔离其它 provider | §5.4–§5.7、§9.1 | secondary 落点：读回新增 `diagnostics[]`（契约版本升级），搜索只落 `detail.carrier.signals[]`（**不进 `errors[]`**，故 `isError` 不变）；不把 `degraded` 加入 `INCOMPLETE_STATUSES`；记录"清空命中 10→4"；锁住 `REF_STALE`=5 / 身份=2 / DB=2；KB/Device/Docs 与其它 provider 加响应回归 |
| R6 | 验收矩阵改写 | §8 | A2/A3/A17 拆"事务期间 checkpoint 尝试"与"读者结束后成功截断"；A4/A5/A9/A16 端到端阻断证据；A6 同长度改写；A8 确定性 `NOTADB`；A7 用 DELETE + `BEGIN EXCLUSIVE`；A10/A13/A14 按缓存/命中拆分并验证事务已释放；A11 补 A/B 路径 `Added` |

### 0.2 v1 中删除的内容（评审要求）

1. `search_inner` 伪代码里的 `SELECT 1 FROM sessions LIMIT 1`（`load_sessions` 第一次 step 已建立快照）。
2. §4.2 对 `SQLITE_BUSY_SNAPSHOT` 的归因（它通常来自 WAL 读事务试图升级为写事务，不是读快照被破坏）。
3. §3.3 与 A3 的 `detail.carrier.commits` 计数与「`commits > 0`」必达条件（两次采样算不出提交次数，也不能证明发生了 checkpoint）。
4. §4.2 的"重试一次新连接"（本期不做自动重试；若将来做，信号只合并不覆盖）。
5. 搜索侧"同一 `source_id` 多条 `errors[]`"（改为 primary-only，secondary 落 `detail.carrier.signals[]`）。
6. 把 `degraded` 纳入"有诊断条目"范围的方案（只在 Hermes 输出路径解决，见 §5.4）。

### 0.3 v3 修订记录（评审第 1–5 条 → 落点）

| 评审条 | 必修内容 | v3 落点 | v3 处理 |
|---|---|---|---|
| 1 | 身份/路径约束/采样时点写成可执行规则 | §2.2–2.9、§3.2、§3.4 | `VOLUME_NAME_GUID` 定为唯一比较形式；UNC、缓冲区、失败处理写死；O1 越界在 open 前拒绝；"打开前越界"与"路径复用竞态"拆成两个承诺；承认 aux 按路径打开无法被采样约束；修正 FCNTL 返回码；`schema_version` 独立记账；单文件三对象探测、结束时重走配置入口 |
| 2 | Windows 侧细节 | §2.2、§2.6、§2.8、A4b | `HANDLE*` 借用生命周期与 FFI 返回码写死；`WIN32_GET_HANDLE` 不支持 → `identity_unsupported`，不静默放行；写明 win32 VFS 无 `HAS_MOVED`；共享模式与读快照锁分开表述；ReFS 不回退 64 位索引；短名/大小写/别名给出可执行判定 |
| 3 | 事务、预算与取消/释放 | §3.3、§4.2–4.6、A2a–c/A3/A17 | 改为逐行/逐批预算 + `sqlite3_progress_handler` 请求取消 + `is_autocommit` 释放确认；固定清理顺序；`data_version` 同连接跨提交；允许单独 `data_version` 变化报提交；A17 逐次验释放 |
| 4 | 错误路径与优先级 | §4.2、§5.1–5.5、A15/A20 | §5.3 改掉"跳到内容校验"的绕过；执行路径 E①–E④ 与内容判定 C①–C④ 分开；主码扫描只写 fallback reason；同级顺序/去重/`suppressed` 保留规则；A15c 只断言 secondary |
| 5 | 消费者可见行为冻结 | §6.2/6.5、§7.2/7.3、§5.4–5.7 | 记录 strict exact/hybrid 缓存命中被 D1 取消；读回结构校验后、复制前拒绝；archive-fallback 先行裁决保留；非 strict 缓存命中附体检证据；`recent` 只共享错误映射并列契约变更；A7 分开断言 `errors[]` 与 `sources_incomplete`；A19 允许版本差异并锁其余字段；补 `src/mcp.rs:864` |

### 0.4 v3 明确降级或不做

| 项 | 决定 | 原因 / 后续 |
|---|---|---|
| Unix 身份 `verified` | **本期不做**，一律 `unknown` + `carrier_identity_unverified_unix` | 证据不足（见"本期平台承诺"）；不阻断实现；Unix 绑定设计单列（§11-11） |
| Unix 用普通句柄 open/close 探测 | **禁止** | 可能释放 SQLite 的 POSIX 锁 |
| Win32 64 位文件索引回退 | **不做** | ReFS 不保证 64 位索引唯一；不可得即 `unknown` |
| strict + Hermes 的缓存命中 | **主动取消**（兼容性变更） | D1 在 `effective_mode` 前拒绝；见 §6.2 |
| `diagnostics[]` 新增 `ref_freshness:"not_evaluated"` 字段 | **不做** | 避免冻结键集再扩张；只保证不写"通过"（§3.7） |
| Unix `HAS_MOVED` 作为绑定证据 | **不做** | 共享 opcode 不等于绑定；`pInode==NULL` 返回 0 |
| 完整覆盖"aux 在事务中途被改指" | **不做** | 只能在 before/after 两个时点探测；上限写入 §2.9 |

### 0.5 v4 修订记录（复审四组 → 落点）

| 组 | 复审要求（摘要） | v4 落点 |
|---|---|---|
| 1 | 取消请求与事务释放分开验收；承认 progress 粒度≠墙钟、interrupt 不能抢占阻塞 VFS；生产只承诺"何时请求取消 / 何时确认释放"及未确认释放的报告方式 | §4.2（检查点前移、三类查询记账、清理顺序）、§4.3（实测目标 vs 生产契约、未释放报告）、§8.2 A2b/A3/A17、§8.4 A14a/A14c-1/A14c-2 |
| 2 | 「成功取到投影行」独立成路，四路显式；`REF_STALE` 必须来自实际读回的 A 库行 | §5.3（内容判定四路 C①–C④）、§8.3 A15b |
| 3 | 证据必须来自实际业务语句；共享钩子前置条件在 Unix 可满足；A15c 解决"重指 junction 不会改变已解析路径"的冲突 | §2.2–2.3（`resolved_db` 是稳定打开路径、O1 另记最终目标）、§8.0（钩子改按业务阶段与新增 `business_row_capture`）、§8.1 A4/A4b、§8.3 A15c |
| 4 | 补齐消费者可直接观察的断言：Unix 出口、D1/recent/版本、MCP `isError` 与分页 | §3.6（各出口序列化落点）、§5.4（删 next_offset 归因、isError 矩阵）、§5.6–5.7（读回新增 `detail` 键）、§7.2–7.3（D1 对照、recent 两种损坏）、§8.1 A1/A1u/A13a/A13c、§8.3 A7/A8c/A8d/A21、§8.4 A10b |

### 0.6 v5 修订记录（三阻断项 → 落点）

| # | 阻断项（复审原文摘要） | v5 落点 | 结论 |
|---|---|---|---|
| 1 | A14c-2 只断言「取消时刻 ≥ deadline」，回调可在多个到期检查点继续返回 `0` 后取消也能通过 | §4.3（「首个到期检查点」契约）、§8.0（`progress_checkpoint_log` 接缝）、§8.4 A14c-2、§8.2 A17 | 改为按**同一业务语句**记录**首个到期检查点**及其回调返回值，断言**该次回调即请求取消**；再分期断言该语句返回 `SQLITE_INTERRUPT`、事务已释放 |
| 2 | §4.2 同时写「禁止未释放做 O3」与「释放失败仍做 O3」，且搜索主码固定 `DB_UNAVAILABLE`，与已有 `DB_LOCKED`／O3 检出替换冲突 | §4.2（唯一条件 + 唯一主码）、§5.2（P2 子序新增最高位 `tx_not_released`、P1 仍优先）、§5.3（固定顺序第 7/8 步）、§3.4（一句引用）、§8.0（`tx_release_fail_seam`/`o3_probe_capture`）、§8.2 A17b | 明确「释放未确认时 O3 是否执行」的**唯一条件**；给出「释放失败 + `DB_LOCKED` + O3 检出替换」的**唯一主码与排序依据**；从**实际调用入口**加「释放未确认」负例，断言 `after_sampling="in_transaction"`、`tx_not_released` 落点、最终 `status`/`code`、结果清空、O3 是否执行 |
| 3 | A21 验的是内部 `is_error`；MCP 封装漏写或写成常量仍会通过 | §5.4（矩阵改为 MCP 线格式断言）、§8.3 A21 | A21 改走**实际 MCP `tools/call`**，对**序列化后的响应**断言 `result.isError`，并在同一响应内检查适用的 `errors[]` 与 `pagination.sources_incomplete`；覆盖单源 `DB_LOCKED`、搜索身份违规、`DB_CORRUPT`、D1 的 `DB_UNAVAILABLE`、读回 `ok:false` 五种 |

### 0.7 v6 修订记录

- v6 **仅修 §8.2 A17b 的主次落点**：b-1/b-2 统一断言 `tx_not_released` 为 primary（`DB_UNAVAILABLE` + `detail.reason="tx_not_released"`，读回 `diagnostics[]` 不含该主信号）、`DB_LOCKED` 为 secondary 诊断；b-3 由 `SIDE_EFFECT_VIOLATION` 胜出后才把 `tx_not_released` 与 `DB_LOCKED` 一并作 secondary。**未改其它章节。**

---

## 1. 现状与要修的五个问题

以下均为当前 0.2.4 代码事实（行号对应本仓 `agent-memory/src/recall/`，bundled SQLite 3.45.0，`libsqlite3-sys 0.28`）。

### 1.1 观测范围是整棵 home

- 搜索：`search.rs:1413-1424` 非 strict 路径 `dispatch(..., Path::new(&source.root), true, ...)`；`providers/hermes.rs:355-359` 对 `source.root` 开 `Window`；`snapshot.rs:85-119` 递归 `read_dir` 全树，键是 `相对路径 → (len, mtime_nanos)`。
- 读回：`read.rs:459-472` 的排除名单只有 Codex / ClaudeCode / Dsh / Memfiles / HostInstr，**不含 Hermes**；`read.rs:488-511` 在读完后再关窗。
- 结果：Hermes 的日志、心跳、cron、cache、锁文件全部进入 diff；`snapshot.rs:143-166` 把已存在文件的 `Modified/Removed` 判为违规。整树约 43 万条目，成功路径前后各遍历一次，单次调用被拉长约 3 秒。

### 1.2 观测路径与实际打开路径不一定是同一条

- `providers/hermes.rs:56-74` 的 `open_db` 先 `remap_configured(read_root, source.root, source.db)`；`read.rs:3354-3365` 在映射失败时返回 `None`，`open_db` 随后 `unwrap_or_else(|| source.db.clone().unwrap_or_default())`（`hermes.rs:60-62`）—— **strict snapshot 下如果重映射失败，会静默打开活库**，而观测（如果有）看的是副本。
- `search.rs:968-972` 的 `source_health` 固定用 `Path::new(&source.root)`：strict 或索引模式下它检查活库，而扫描回退读副本（hybrid/exact 读派生缓存），三者不是同一载体。
- `recent.rs:2561-2593` 自己重做了一遍 `remap_configured` + `is_file` + `Connection::open_with_flags`，与 `open_db` 是两条独立路径，只共享错误映射；`fulltext/build.rs:4245-4258` 又用 `open_db(source, Path::new(&source.root))` —— 全文构建与搜索共享 `open_db`，`recent` 自己打开库；三条路径对"打开哪个文件"的决定不一致。
- 没有统一的符号链接/reparse 处理：配置字符串、`canonicalize`、打开句柄三者可能指向不同目标。

### 1.3 多条查询不在同一快照内

`providers/hermes.rs:386-409` 的 `search_inner` 先 `load_sessions(&conn)`（`hermes.rs:240-264`），再对每个会话 `load_messages(&conn, &session.id)`（`hermes.rs:149-185`）。每条语句各自是一个隐式读事务；如果 Hermes 在两次查询之间提交，**sessions 列表与 messages 可能来自不同快照**。

### 1.4 三类错误互相遮蔽

- **读回**：`read.rs:488-512` 先 `window.close()`，只要 `violations` 非空就立刻返回 `SIDE_EFFECT_VIOLATION`，**在检查 `outcome` 之前**。因此 `REF_STALE`、`DB_LOCKED`、`DB_CORRUPT` 都可能被违规码盖掉。
- **搜索**：`providers/mod.rs:152-166` 的 `exit_status()` / `effective_code()` 只要 `violations` 非空就强制 `ERROR` + `SIDE_EFFECT_VIOLATION`，把 `code` 一起盖掉；而 `search.rs:361-364` 的 DB 错误走 `map_db_error` 提前返回，**既不关窗也不带已有信号**。
- **DB 错误映射**：`hermes.rs:83-95` 只把 Busy/Locked 映射为 `DB_LOCKED`，其余全部映射为 `DB_UNAVAILABLE`，`DB_CORRUPT` 从不产生（现有测试 `tests/recall_hermes.rs:1096-1107` 因此断言 `corrupt_db_is_db_unavailable`，v3 会改这条期望）。
- **fallback 注解**：`search.rs:1169`、`1260-1262`、`1292-1294` 会在扫描回退时直接改写 `outcome.code`，存在覆盖 Hermes 主码的分支。

### 1.5 strict snapshot 不是 SQLite 一致快照

- `snapshot.rs:203-279` 的 `StrictSnapshot::create` 逐文件 `fs::copy`，跳过 symlink，条目上限 200,000、字节上限 512 MiB。
- 逐文件复制不是原子操作：主库、`-wal`、`-shm` 分别复制，可能得到"主库是旧的、WAL 是新的"或"WAL 缺一段"的组合；SQLite 没有机会参与。
- 本机 Hermes home 约 43 万条目，**已经超过 200k 条目上限**；按当前实现，`--strict-snapshot` 对 hermes 会直接失败，而不是得到一致副本。
- 叠加 §1.2 的映射回退，失败路径还可能变成"复制失败/映射失败 → 开活库"。

### 1.6 本期依赖的四个新事实（v2/v3 补充）

1. **`Snapshot::capture` 不能用于单文件**：`snapshot.rs:85-119` 以 `read_dir` 遍历目录，对单文件路径得到空观测；键里没有身份。单文件探测必须新写（§2.2）。
2. **预算检查发生在整批物化之后**：`hermes.rs:409` 一次 `load_messages` 就把整个会话的行 `collect` 进内存（`hermes.rs:159-168`），预算只在拿到 `Vec` 之后按消息累加（`hermes.rs:410-420`）；`busy_timeout` 只管锁等待，不管持锁时长。按 v1 伪代码会"跨过预算并持锁到排名结束"。
3. **`busy_timeout` 与读快照是两件事**：前者是等锁上限，后者是 `BEGIN DEFERRED` 后由 SQLite 持有的读快照；默认 win32 VFS 以 `FILE_SHARE_READ|FILE_SHARE_WRITE` 打开主库（bundled `sqlite3.c` 的 `winOpen`），**没有** `FILE_SHARE_DELETE`，因此通常能在句柄打开期间阻止改名/删除，但这是 VFS 的共享模式，不是读快照锁，二者不得混为一致保证。
4. **Windows 实测（本机 NTFS）**：持有主库句柄（`FileShare.ReadWrite`，无 Delete）时，`Rename-Item` 其**父目录**返回 `Access denied`；但把路径中的 **junction 目录删除并重指向另一个目录**是成功的，且旧句柄继续读到旧目标的内容。这既证明"文件本身在句柄期间通常换不掉"，也证明**O3 必须从配置入口重走解析**（只重查旧解析结果会完全漏掉 junction 改指），同时给 A4/A5/A9 提供了确定性夹具。

---

## 2. 载体解析统一

### 2.1 目标

保证 **观测的路径 = 实际打开的路径 = 用于身份校验的路径**，并且 strict snapshot 下要么映射成功，要么显式拒绝（本期 D1 直接拒绝，见 §6）。

### 2.2 单一入口 + 单文件探测

新增（设计，不实现）`src/recall/carrier.rs`：

```rust
pub(crate) struct Carrier {
    /// 配置里的 root 原文；root_sha256 与 ref 身份继续用它，不改成 canonical。
    pub configured_root: PathBuf,
    /// 配置里的 db 原文。
    pub configured_db: PathBuf,
    /// 打开的**稳定路径**：remap 后的配置 db（保留 junction/symlink 组件，不做
    /// canonicalize）。SQLite 按它打开；最终目标另由 O1.final_path 记录。
    pub resolved_db: PathBuf,
    /// 相对 configured_root 的路径，用于 side_effects[].target 与诊断。
    pub rel: String,
    /// 本期只有 Live；StrictSnapshot 变体保留给 D2。
    pub scope: CarrierScope,
    /// 打开前探测（O1），含 stat 与文件身份。
    pub baseline: CarrierProbe,
}

/// 单文件探测：一次 `symlink_metadata` + （Windows）一次只读句柄打开 + 一次身份查询。
/// Unix 不 open 数据库文件，只用路径元数据（§2.7）。
/// 不遍历目录，不复用 `Snapshot`/`Window`。
pub(crate) struct CarrierProbe {
    pub path: PathBuf,
    pub stat: FileStat,             // len, mtime_nanos, file_type
    pub identity: IdentityState,    // Verified(FileIdentity) | Unknown(reason) | Absent
}

pub(crate) enum ProbeError {
    NotFound,                   // NOT_FOUND：路径不存在（含父目录不存在）
    AccessDenied,               // ACCESS_DENIED：打开或 stat 被拒绝
    Unsupported(&'static str),  // identity_unsupported：能力不可用（身份查询/最终路径）
    Io(std::io::Error),
}

pub(crate) fn resolve_carrier(source: &SourceConfig, read_root: &Path)
    -> Result<Carrier, CarrierError>;
pub(crate) fn probe_carrier(path: &Path) -> Result<CarrierProbe, ProbeError>;
```

**为什么必须新写**：`Snapshot::capture` 走 `read_dir`（`snapshot.rs:85-119`），传入单文件路径得到空 map，既没有身份也没有大小/时间；把它当探测用会静默"看不见文件"。`Window` 的语义是"整树前后 diff"，也不能表达"一个文件在 open 前后是否是同一个 inode"。

调用方必须只有这一个入口：

| 调用方 | 现在 | D 之后 |
|---|---|---|
| `hermes::search_inner` | `open_db` + 静默回退 | `resolve_carrier` → `open_carrier` |
| `read_hermes` | 同上 | 同上 |
| `hermes::source_health` | 固定 `Path::new(&source.root)`，成功返回 `None` | 传入与查询相同的 `read_root`，返回带证据的 `CarrierHealth`（§7.2） |
| 载体观测 | 无（整树 `Window`） | 用 `Carrier.resolved_db` 及其兄弟文件 |
| `open_db` 的另一个调用方（`fulltext/build.rs`） | 直接调用 `open_db` | 本期保留 `open_db_legacy`（§7.3），不改变行为 |
| `memory_recent`（不是 `open_db` 调用方） | 自己解析 + `Connection::open_with_flags` | 保留自己的打开路径，只接收新错误映射（§7.3） |
| strict snapshot 映射 | `remap_configured` + 静默回退 | 删除回退；strict 在更早处拒绝（§6.2） |

### 2.3 解析规则（可执行）

1. **配置校验**：`db` 必须存在且在 `source.root` 内。`config.rs:773-785` 的字符串级校验保留；解析时再用路径解析复核一次，防止 `..`、junction、大小写/短名造成"看起来在里面、实际在外面"。
2. **身份字符串与运行路径分离**：
   - `root_sha256`、`ref.rel_path` 继续使用配置原文（`hash.rs` 的 `root_sha256` 不变），避免破坏已有 ref；
   - `side_effects[].target` 与诊断用 `rel`（相对 `source.root`、`/` 分隔），与 `snapshot.rs:104-110` 的输出一致；
   - `resolved_db` 是**打开的稳定路径**（配置 `db` 经 remap 后的路径字符串，**保留 junction/符号链接组件**，不做 canonicalize）；SQLite 按它逐组件解析并打开。**打开之前**，O1 用 `probe_carrier(resolved_db)` 记录当时解析出的最终目标 `O1.final_path`；O1 的身份（`FileIdInfo`/`(st_dev, st_ino)`）与 `final_path` 描述的是"此刻这条路径指向谁"，而 `resolved_db` 本身保持不变。因此配置入口的 junction 被重指后，SQLite 下一次按 `resolved_db` 打开会落到新目标——这正是 A15c 的构造基础，也是 O1 必须单独记录最终目标的原因。
3. **reparse 越界必须在 SQLite 访问之前生效**：解析阶段先 `symlink_metadata` 判定是否 reparse/symlink；Windows 再用 `CreateFileW` 以 `FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE` **跟随最终组件**打开（**不得**用 `FILE_FLAG_OPEN_REPARSE_POINT` 取最终路径；该 flag 只可用于单独读取 reparse 标志），句柄只用于 `GetFinalPathNameByHandleW` 与 `FileIdInfo`（探测本身不挡住别人的改名/删除）；Unix 只用路径元数据，不 open 目标。若最终路径能证明在 root 外 → `OUTSIDE_ROOT`；若 O1 的最终路径不可得、无法证明包含关系 → `ROOT_UNVERIFIABLE`。两者都**直接返回，根本不调用 `Connection::open`**。只有"文件身份能力缺失"（不是包含关系缺失）才可以按 `identity_strict` 决定是否放行（§3.6）。不允许"先打开 SQLite 再检查"。
4. **两个独立承诺，不得合并**：
   - **承诺 A（打开前越界）**：O1 在 SQLite 打开之前完成；越界或包含关系不可判定 → 拒绝，SQLite 从未按该路径打开数据库。
   - **承诺 B（路径复用竞态）**：O1 之后、SQLite 按路径打开主库或辅助文件之前，路径（含父目录 junction）可能被改指。本设计**不声称能阻止或完全检测**这一竞态；O3 只证明"结束时配置入口指向谁"，不证明"事务期间 SQLite 每次按路径打开的都是同一个目标"。
5. **辅助文件如何解析、何时检查**：`-wal`、`-shm`、`-journal` 一律取 `resolved_db` 的兄弟路径，不用配置里另写的路径，也不单独 canonicalize 到别处。解析阶段先对**已存在**的 aux 兄弟路径做一次 `symlink_metadata` 预检，并用 `read_link` 逐级解析最终目标（**不打开目标文件**）；若发现 reparse 且最终目标在 root 外，**在 `Connection::open` 之前拒绝**（A9c）；若 aux 已存在但不是普通文件（目录/设备/FIFO），返回 `aux_not_a_file`，同样在 open 前拒绝。SQLite 打开后，before/after 两个时点再复检（§3.1、§3.4 判据 5）。SQLite 在需要时**按该路径自行 open**；若改指发生在两次探测之间、SQLite 已按新目标打开 → **本期检测不到**，如实写入 §2.9 的上限。辅助文件的 len/mtime 只作并发信号，不作"同一载体"证据。
6. **strict snapshot 映射**：本期 D1 拒绝，不进入映射；D2 复用 §6.3。
7. **大小写与短名**：Windows 的身份判定用 `FileIdInfo`，包含判定用统一形式的 `GetFinalPathNameByHandleW` 最终路径（§2.8）；Unix 用字节比较 + `(st_dev, st_ino)`。详见 §2.8 的可执行判定，不再在 §2.6 与 §2.8 各写一套。

### 2.4 解析失败的错误分类

内部把"读不到"拆成多态，避免把访问拒绝误报成"文件不存在"（会误导排障），也避免把能力缺失误报成配置错误：

| 内部状态 | 触发 | code | status | detail.reason | 阻断 |
|---|---|---|---|---|---|
| `NOT_FOUND` | 路径不存在、父目录不存在 | `DB_UNAVAILABLE` | `unavailable` | `carrier_not_found` | 是（本次无结果） |
| `ACCESS_DENIED` | 打开/stat 返回 `PermissionDenied`、Windows `ERROR_ACCESS_DENIED` | `DB_UNAVAILABLE` | `unavailable` | `carrier_access_denied` | 是 |
| `identity_unsupported` / `carrier_identity_unverified_unix`（**不是**解析失败） | 身份能力不可用（Windows `FileIdInfo`/HANDLE、Unix 无绑定证据），**不包含**"root 包含关系无法证明" | 无（信号，不改主码） | 维持成功状态 | `identity_unsupported`（Unix：`carrier_identity_unverified_unix`） | 默认否；`identity_strict` 时转 `DB_UNAVAILABLE` + `unavailable` |
| `ROOT_UNVERIFIABLE` | O1 的最终路径/包含关系无法证明（≠ 文件身份能力缺失） | `DB_UNAVAILABLE` | `unavailable` | `carrier_root_unverifiable` | 是（open 前拒绝，`identity_strict` 不能放行） |
| `OUTSIDE_ROOT` | 规范化/最终路径不在 root 内 | `DB_UNAVAILABLE` | `unavailable` | `carrier_outside_root` | 是 |
| `AUX_OUTSIDE_ROOT` | aux 是 reparse 且最终目标在 root 外 | `DB_UNAVAILABLE` | `unavailable` | `aux_outside_root` | 是（open 前拒绝） |
| `AUX_NOT_A_FILE` | aux 已存在但不是普通文件 | `DB_UNAVAILABLE` | `unavailable` | `aux_not_a_file` | 是（open 前拒绝） |
| 未配置 `db` / 空路径 | — | `DB_UNAVAILABLE` | `unavailable` | `db_unconfigured` | 是 |
| 路径不是普通文件 | 目录、设备、FIFO | `DB_UNAVAILABLE` | `unavailable` | `carrier_not_a_file` | 是 |

解析失败不是 `SIDE_EFFECT_VIOLATION`：它是"读不到/配置不对"，不是"窗口内有人改了东西"。表中 `code` 列指顶层/`errors[]` 码；`CARRIER_IDENTITY_UNAVAILABLE` 只是 `detail.carrier.signals[].code`，不改主码。

### 2.5 身份比较的三个对象（必修一核心）

| 对象 | 定义 | 采集点 | 作用 |
|---|---|---|---|
| **O1** | open 前，从**配置入口**重新解析并探测到的文件 | `resolve_carrier` 内，`open_carrier` 之前 | 基线；证明"我要开的那个文件"是谁 |
| **O2** | SQLite **实际打开的主库** | `open_carrier` 成功后：Windows 借 `SQLITE_FCNTL_WIN32_GET_HANDLE` 的句柄取 `FileIdInfo` + `GetFinalPathNameByHandleW`；Unix 本期**不采 O2 绑定证据** | 证明"真正被读的载体"是谁；Unix 无此项 |
| **O3** | 结束时，从**同一配置入口重走解析**并探测到的文件 | 读事务结束（`is_autocommit()` 为 `true`）时；若释放未确认，则在确认失败**之后**、连接仍打开时采样（标 `after_sampling="in_transaction"`，§4.2） | 证明"现在配置入口仍指向同一个载体" |

三条不可违反的规则：

1. **Windows 必须比较 O1↔O2 与 O2↔O3**。句柄身份只采一次（同一个句柄两次采样等于自比较，永远不会变），所以不能用它代替任何一侧。Unix 本期只比较 O1↔O3，不得用 `HAS_MOVED` 补出 `verified`。
2. **O3 必须从原配置入口重走解析**：`configured_db` → `source.root` join → 逐级最终路径 → 探测。只对"规范化后的旧路径"重查 `stat` 会漏掉 junction/父目录改指：旧路径可能仍然存在并被换成了另一个文件，也可能已被恢复。
3. **O1/O3 都是现场重新探测**（Windows 新开句柄；Unix 重新 `symlink_metadata`/`read_link`，不 open 目标），不是缓存下来的句柄或 `canonicalize` 结果。

**Windows 判定矩阵**（`Verified(X)` = `FileIdInfo` 的 `(volume_serial, file_id)` 与最终路径均相等）：

| O1 | O2 | O3 | 结论 |
|---|---|---|---|
| Verified(A) | Verified(A) | Verified(A) | `identity:"verified"` **仅当** `after_sampling=="released"`；释放未确认时为 `identity:"unknown"` + `tx_not_released`（§4.2） |
| Verified(A) | Verified(A) | Verified(B) | `replaced`：读取期间配置入口改指 / 同名文件被替换 |
| Verified(A) | Verified(B) | 任意 | `replaced`：open 与解析之间被换（TOCTOU） |
| Verified(A) | Unknown | Verified(A) | `identity:"unknown"` + `CARRIER_IDENTITY_UNAVAILABLE`（reason `identity_unsupported`，**不写 verified**，§3.6） |
| Verified(A) | Unknown | Verified(B) | `replaced`（O1↔O3 仍可判；O2 缺失只降低证据强度，不豁免） |
| Verified(A) | 任意 | `Absent` | `missing` |
| Verified(A) | 任意 | `OUTSIDE_ROOT` | `outside_root` |
| `Absent`（解析时） | — | — | 早退 `NOT_FOUND`，不打开 |
| `OUTSIDE_ROOT`（解析时） | — | — | 早退 `outside_root`，不打开 |

**Unix 判定矩阵**（`Inode(X)` = O1/O3 探测到的 `(st_dev, st_ino)` + 最终路径；**没有 O2 绑定列，永不 `verified`**）：

| O1 | O3 | 结论 |
|---|---|---|
| Inode(A) | Inode(A)，路径相同 | `identity:"unknown"` + `carrier_identity_unverified_unix`（非阻断） |
| Inode(A) | Inode(B) | `replaced` |
| Inode(A) | `Absent` | `missing` |
| Inode(A) | `OUTSIDE_ROOT` | `outside_root` |
| `Absent`（解析时） | — | 早退 `NOT_FOUND`，不打开 |
| `OUTSIDE_ROOT`（解析时） | — | 早退 `outside_root`，不打开 |

O3 与 O1 不同时**必须保留阻断结果**：本次结果作废（搜索清空该源命中、读回不返回 segments），即使 SQLite 仍能经旧句柄读到旧行。Unix 的 `unknown` 行不阻断。

> 平台差异：Windows 的 O2 是句柄上的 `FileIdInfo`，可直接与 O1/O3 比较；Unix 没有可用的 O2 绑定证据（§2.7），不能把 `HAS_MOVED==0` 当成 O2。两者都不得退化成"同一句柄两次自比较"。

**`detail.carrier.identity` 的取值集（冻结）**：`"verified"`（仅 Windows）、`"unknown"`、`"replaced"`、`"missing"`、`"outside_root"`。不引入 `moved`；"移动/改指"归入 `replaced`。

### 2.6 Windows：借 SQLite 真实句柄取 `FileIdInfo`

**取得句柄**

```rust
// conn: &rusqlite::Connection，已至少执行过一次需要主库的语句，pager 已打开 main。
let db = unsafe { conn.handle() };                     // *mut sqlite3
let mut handle: HANDLE = std::ptr::null_mut();
let rc = unsafe {
    ffi::sqlite3_file_control(
        db,
        c"main".as_ptr(),
        ffi::SQLITE_FCNTL_WIN32_GET_HANDLE,            // 29
        &mut handle as *mut HANDLE as *mut c_void,
    )
};
```

返回码语义（`sqlite3.h` 3.45 的约定 + win32 VFS 实现）：

| rc | 含义 | 处理 |
|---|---|---|
| `SQLITE_OK` (0) | `handle` 被写入，指向 win32 VFS 当前打开的 main 文件句柄 | 继续取 FileIdInfo 与最终路径 |
| `SQLITE_NOTFOUND` (12) | 两种来源：①`sqlite3OsFileControl` 在 fd 的 `pMethods==0`（main 尚未被 pager 打开）时直接返回它；②该 VFS/opcode 不支持（非 win32 VFS、`vfs=` 参数、内存库） | 先确认已执行过 `PRAGMA schema_version`；仍为 `SQLITE_NOTFOUND` 则判 `identity_unsupported` |
| `SQLITE_ERROR` (1) | `sqlite3_file_control` 找不到该 db 名（`sqlite3DbNameToBtree` 失败：没有 `main`、schema 未加载、名字拼错） | 实现缺陷，`unknown` + 日志（不要当成"文件被换"） |
| 其它 | 内部错误 | `unknown` + 保留原始 rc |

**句柄生命周期（借用，不拥有）**：这是 SQLite 拥有、**借出**的句柄。禁止 `CloseHandle`，禁止保存到任何跨调用/跨线程结构体，禁止在 `sqlite3_close`/`DETACH main` 之后使用；只在 `conn` 存活且 main 文件仍 attach 期间做只读查询（`GetFileInformationByHandleEx`/`GetFinalPathNameByHandleW` 都不移动文件指针）。设计上 O2 只在 open 之后、close 之前采样一次；采样函数接收 `&Connection`，返回拥有所有权的 `FileIdentity`/`PathBuf`，**不返回 `HANDLE`**。

**取身份**

```rust
#[cfg(windows)]
#[repr(C)] struct FileId128 { identifier: [u8; 16] }
#[cfg(windows)]
#[repr(C)] struct FileIdInfo { volume_serial: u64, file_id: FileId128 }   // 8 + 16 = 24 字节

extern "system" {
    fn GetFileInformationByHandleEx(h: HANDLE, class: i32, buf: *mut c_void, len: u32) -> i32;
    fn GetFinalPathNameByHandleW(h: HANDLE, buf: *mut u16, len: u32, flags: u32) -> u32;
    fn GetLastError() -> u32;
}

const FILE_ID_INFO_CLASS: i32 = 18;              // FileIdInfo
const VOLUME_NAME_GUID: u32 = 0x1;               // 唯一比较形式：\\?\Volume{GUID}\...
const VOLUME_NAME_DOS: u32 = 0x0;                // 只用于展示，不参与比较
const GETFINALPATH_MAX_WCHARS: u32 = 32767;      // Windows 路径上限
const ERROR_INVALID_PARAMETER: u32 = 87;         // 卷不支持 FileIdInfo（FAT/exFAT 等）
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_ACCESS_DENIED: u32 = 5;
```

**FFI 返回码必须逐项检查（写死）**：

1. `sqlite3_file_control` 返回非 `SQLITE_OK`：按上表处理，**不得沿用** `handle` 的初值（初值必须是 `null_mut()`，使用前断言非空）。
2. `handle` 为空/`INVALID_HANDLE_VALUE`：`identity_unsupported`（`reason="win32_get_handle_null"`），不查询身份。
3. `GetFileInformationByHandleEx` 返回 0：读 `GetLastError()`；`ERROR_INVALID_PARAMETER`/`ERROR_NOT_SUPPORTED` → `identity_unsupported`；`ERROR_ACCESS_DENIED` → `ACCESS_DENIED`；`ERROR_INVALID_HANDLE` → `identity_unsupported` + 日志；其它 → `identity_unsupported` + 原始错误码。
4. `GetFinalPathNameByHandleW` 的两次调用（取长度/取内容）都要检查；任一步失败 → O2 有身份但无路径，判据 3 降级为 O1/O3 路径比较。
5. 任何一步失败都**只影响 O2**，不回滚 O1/O3，也不把 `unknown` 写成 `verified`。

- 成功：`FileIdentity::Win32 { volume_serial: u64, file_id: [u8; 16] }`。NTFS 上 128 位 ID 的高 64 位为 0，ReFS 上为完整 128 位；比较用 `(volume_serial, file_id)` 这个 8+16 字节的元组，不按"17 字节"拼接。
- **O2 的最终路径**：同一个借用句柄再调 `GetFinalPathNameByHandleW(..., VOLUME_NAME_GUID)`，得到 `O2.final_path`（缓冲区协议见 §2.8-2）。它用于 §3.4 判据 3（"移动/改指"）与诊断；句柄关闭后该路径不再有意义，所以与 `FileIdInfo` 在同一次采样里取。展示用的 `expected.final_path` 可另用 `VOLUME_NAME_DOS`，但**不参与比较**。
- **不使用 `nFileIndexHigh/Low`（`GetFileInformationByHandle` 的 64 位索引）做身份**：ReFS 明确不保证 64 位文件索引唯一。若卷不支持 `FileIdInfo`，结论是 `unknown`，不是"退回 64 位照样算 verified"。
- 失败：`ERROR_INVALID_PARAMETER`/`ERROR_NOT_SUPPORTED` → `identity_unsupported`；`ERROR_ACCESS_DENIED` → `ACCESS_DENIED`（探测打开成功但查询被拒，按 §2.4 阻断）；`ERROR_INVALID_HANDLE` → `identity_unsupported` + 日志（句柄生命周期 bug，不当成"文件被换"）。`GetFinalPathNameByHandleW` 返回 0 视为"最终路径不可得"，此时 O2 仍有身份但**没有路径**，判据 3 降级为 O1/O3 路径比较。

**降级语义（写死）**：非 win32 VFS、opcode 不支持、卷不支持 128 位 ID、句柄为空，全部归 `identity_unsupported`，走 §3.6：默认 `identity: "unknown"` + 非阻断信号；`carrier.identity_strict: true` 时 `DB_UNAVAILABLE`（detail `identity_unsupported`）。**任何情况下都不能把 `unknown` 写成 `verified`，也不能在 opcode 不支持时静默放行成"一致"。**

**边界（写实）**：

- win32 VFS **没有实现 `SQLITE_FCNTL_HAS_MOVED`**（bundled `sqlite3.c` 的 `winFileControl` 无该 case，落到默认 `SQLITE_NOTFOUND`）；该分支在 Windows 上不提供证据，不得当作"未移动"。
- 默认 win32 VFS 以 `FILE_SHARE_READ|FILE_SHARE_WRITE` 打开主库，省略 `FILE_SHARE_DELETE`：另一个进程通常无法在我们的句柄打开期间删除/改名**文件本身**。这是"通常"，不是契约：允许 delete-share 的 VFS/网络盘/其它打开方式都能绕过；而 SQLite 的读快照锁是另一套机制（WAL 下靠 `-shm` 的读标记与 WAL 头），**不能因为共享模式挡住了改名就宣称快照锁也成立**。
- **但路径上的 junction 可以被重指向**（§1.6-4 实测）：文件打不开并不等于"配置入口不会改指"。删掉 junction 目录、重建到另一个目录，旧句柄仍指向旧主库，而配置入口已经指向新库。这是 O3 不可省略的直接原因，也是 A4/A5/A9a 的夹具。
- 正常 checkpoint 会改变主库 size/mtime；在身份稳定的文件系统上 File ID 不变，因此只能记并发信号，不能记违规（§3.3）。

### 2.7 Unix：只做路径元数据，不承诺绑定

- **能力边界（写死）**：本期 Unix 不使用 `HAS_MOVED` 作为绑定证据，也不 open 数据库文件做探测。
  - `HAS_MOVED==0` 只说明 SQLite 记录的 `zPath` 在调用当刻 `stat` 成功且 inode 与 `pInode` 相同；`pInode==NULL`（尚未打开/已关闭）时它同样返回 0，没有证据。
  - `unix-none`/`unix-dotfile` 与默认 VFS 共用 `unixFileControl`；共用 opcode 不构成"绑定到同一个打开文件"的证据。
  - `HAS_MOVED==1` 同时包含 `stat` 失败（`ENOENT`/`EACCES`）与 inode 变化两种，不能等价于"路径已绑定到 B"。
  - `fcntl` 锁是进程级的：关闭该文件的任一 fd 可能释放锁。普通 `File::open` + `drop` 探测会扰动 SQLite 的 POSIX 锁，**禁止**。
- **本期允许的探测**：只对配置入口做 `symlink_metadata`/`stat` + `readlink`（不 open 目标），得到 `(st_dev, st_ino, final_path)`；用它比较 O1↔O3。`read_dir` 仍不能用于单文件（§1.6-1）。
- **结论**：Unix 只输出 `replaced`/`missing`/`outside_root` 三类身份结论；其余 `identity:"unknown"` + `carrier_identity_unverified_unix`（非阻断，`identity_strict` 转 `DB_UNAVAILABLE`）。**Unix 永不输出 `verified`。**
- **不做的事**：不伪造 fd 级 `fstat`（rusqlite 不暴露 VFS 的 `sqlite3_file*`），不把 `HAS_MOVED` 的 0/1 映射成 `Bound(A)`/`Bound(B)`。
- **后续**：若未来要 Unix verified，需要能证明"读到的字节来自该 inode"的稳定证据（受控 VFS 或平台特定句柄查询），单列设计（§11-11）。本期 Unix 的 `unknown` 不阻断实现。

### 2.8 路径比较（Windows 别名全覆盖，可执行）

1. **唯一比较形式**：所有包含关系与最终路径比较只用 `GetFinalPathNameByHandleW(h, buf, len, VOLUME_NAME_GUID)` 的结果。`VOLUME_NAME_DOS` 只允许用于面向用户的 `expected.final_path` 展示，**不得**参与身份/包含判定。
2. **缓冲区协议**：先 `len=0` 取所需 wchar 数（含 NUL）；分配后重调；若所需 > `GETFINALPATH_MAX_WCHARS` → 对 O1/O3 的包含判定一律映射 `ROOT_UNVERIFIABLE`（不是 `identity_unsupported`），O2 记 `identity_unsupported`；返回 0 → 按 `GetLastError` 映射 `ACCESS_DENIED`/`ROOT_UNVERIFIABLE`/`Io`。`identity_unsupported` 只覆盖"身份能力不可用"，不覆盖"包含关系无法证明"。
3. **前缀归一**：`\\?\Volume{GUID}\...` 与 `\\?\UNC\server\share\...` 统一剥离 `\\?\`（UNC 还原为 `\\server\share\...`）后按 `\` 逐组件比较；不改变访问路径。UNC 的服务器/共享名按不区分大小写处理是 Windows 语义，但**我们仍逐字节比较**；若两侧仅大小写不同，先各自用 `GetLongPathNameW` 规范化再用 `FileIdInfo` 定身份。
4. **短名**：若任一侧组件是 8.3 别名，先用 `GetLongPathNameW` 展开；展开失败 → `identity_unsupported("short_name_unresolved")`，不猜。身份仍以 `FileIdInfo` 为准。
5. **大小写敏感目录**：逐组件**字节精确**比较，不做大小写折叠；大小写不同但指向同一文件时，`FileIdInfo` 相同、最终路径也相同；指向不同文件时 `FileIdInfo` 不同。逐目录开启大小写敏感（`fsutil file setCaseSensitiveInfo`）不会改变这条判定。若仅因大小写差异导致包含判定失败，先对两侧 `GetLongPathNameW` 规范化后再比一次；仍失败则拒绝（fail closed），不把"看起来像"当成"在里面"。
6. **junction/符号链接**：最终路径已解析到目标；O1/O2/O3 的路径比较因此能发现"配置入口改指"；不要用 `canonicalize` 的旧结果代替重新解析。
7. **Unix**：`Path` 字节比较 + `(st_dev, st_ino)`；不做 Unicode 归一化（不改变"这是哪个文件"的判断）。

### 2.9 检测能力的上限（必须与承诺一起写）

1. **两次采样之间被恢复**：攻击者在 O1 之后替换、在 O3 之前换回原文件，O2 指向的是"当时打开的那个"（若替换发生在 open 之后，O2 仍是原文件，O3 也是原文件 → 检测不到，但**读到的是原文件**，数据可信）；若替换发生在 open 之前并已换回，O1/O2/O3 全部一致 → 检测不到。**结论：本设计保证"读到的字节来自 O2 这个载体"，不保证"该载体从未被替换过"。** 这是时间点采样的固有上限，不接受用"看起来一致"来宣称更强保证。
2. **Windows 上没有 `HAS_MOVED`**，共享模式只是"通常挡住"，不作为证据。
3. **Unix 没有可用的 O2**：只比较 O1/O3 的路径元数据；`HAS_MOVED` 不当绑定证据，Unix 永不 `verified`（§2.7）。
4. **网络文件系统/虚拟盘**：File ID 可能不稳定或不可得 → `identity:"unknown"` 路径（§3.6），需要 `identity_strict` 才阻断。
5. **配置文件本身在调用中被改写不检测**：`SourceConfig` 在请求开始时固定，末尾的 O3 重走的是同一份内存配置的解析过程（路径 → 最终目标），不是重新读配置文件。配置一致性是另一个问题，列入 §9.1 残留风险。
6. **辅助文件的路径竞态**：`-wal/-shm/-journal` 由 SQLite 在需要时按路径自行打开；我们只能在解析预检与 before/after 两个时点探测（§2.3-5）。如果改指正好发生在这些时点之间、SQLite 已按新目标打开辅助文件，**本期检测不到**；这不会把主库身份 `verified` 变成假，但意味着"辅助文件来自同一载体"不是强承诺。
7. **`schema_version` 失败不推断身份**：它是一次普通 SQL 读取，可能先报锁/损坏；失败时只记 `schema_probe` 信号，**不据此改写 O2**。O2 仍按打开后的句柄独立采样：句柄可用就取 `FileIdInfo`，只有 `pMethods==0`/`SQLITE_NOTFOUND` 才把 O2 记 `unknown`。不得据 `schema_probe` 判 `replaced` 或 `verified`。

---

## 3. 观测语义：只观测载体，三类信号分开

### 3.1 观测对象

只观测 `Carrier.resolved_db` 及其必要辅助文件：

| 对象 | 是否观测 | 说明 |
|---|---|---|
| `state.db`（主库） | 是 | 身份（O1/O2/O3）、存在性、len、mtime |
| `state.db-wal` | 是 | 存在性、len、mtime；增长/截断/消失都是合法并发信号 |
| `state.db-shm` | 是 | 存在性、len、mtime；出现/消失都是合法并发信号 |
| `state.db-journal` | 是 | 回滚日志；出现/消失 |
| Hermes 的 `logs/`、`state/`、`cron/`、`cache/` | **否** | 与本次读取的载体无关；它们是整树误报的来源 |
| 其它 SQLite 库（如 `kanban.db`） | **否** | 不是本次打开的载体 |

观测成本：4 个路径的 stat + 2 次探测（O1/O3）+ Windows 1 次句柄身份（Unix 0 次）+ 2 次 `PRAGMA data_version`，O(1)，与 home 文件数无关。

`side_effects[].target` 一律用 `rel`（相对配置 root、`/` 分隔），例如 `state.db-wal`，**不用绝对路径**。

**辅助文件观测是路径级的**：它按 `resolved_db` 的兄弟路径 stat，路径中的 junction 被重指向后会 stat 到新目标。因此 aux 的 len/mtime 只能当并发/诊断信号，**不能作为"同一个载体"的证据**；身份只由 O1/O2/O3（Windows）或 O1/O3（Unix）决定（A4 里 aux 会指向 `payload_b` 的 `-wal`，仍必须由身份判 `replaced`）。SQLite 在事务中按路径自行打开 aux 的瞬间不受 before/after 采样约束（§2.3-5、§2.9-6）。

### 3.2 观测时点（v3 固定顺序）

```text
resolve_carrier            → O1（配置入口解析 + 探测）
                              O1 越界/包含关系不可判定 → 直接拒绝，不 open
open_carrier               → Connection::open_with_flags(READ_ONLY)
schema_probe               → PRAGMA schema_version：独立记账，失败按 Database 信号
before 采样                → O2（Windows 借句柄取 FileIdInfo + 最终路径；Unix 无）、main/aux stat、data_version(v0)
BEGIN DEFERRED             → 只读事务
load_sessions              → 首次 step 建立 WAL 读快照（逐行预算）
逐会话 load_messages       → 同一事务；逐行预算；行复制进内存
COMMIT/ROLLBACK            → end_read_tx：读事务结束（无写入）
after 采样（连接仍开）     → data_version(v1)、aux stat、O3（重走配置入口解析 + 探测）
身份裁决 + 信号汇总        → §5
close
```

- **修正 FCNTL 断言**：main 尚未被 pager 打开时，`sqlite3_file_control` 走 `sqlite3OsFileControl` 的 `pMethods==0` 分支返回 `SQLITE_NOTFOUND`（bundled 3.45.0 `sqlite3.c:25859`），**不是** `SQLITE_ERROR`。`SQLITE_ERROR` 只在 `sqlite3DbNameToBtree` 找不到 db 名时出现（`sqlite3.c:182146`）。因此 v2 §3.2 的括号注释是错的，v3 改为"`schema_probe` 迫使 pager 打开 main；否则 O2 是 `SQLITE_NOTFOUND`"。
- **`schema_version` 独立记账**：它是一次 SQL 读取，可能先触发 `SQLITE_BUSY/LOCKED` 或 `SQLITE_CORRUPT/NOTADB`；`schema_probe` 的结果只作为 Database 信号，不参与身份判定，也不因为失败就把身份写成 `verified` 或 `replaced`。**O2 采样与 `schema_probe` 结果解耦**：打开后即尝试 `sqlite3_file_control`，成功就取 `FileIdInfo`；只有 `pMethods==0`/`SQLITE_NOTFOUND` 才记 O2=`unknown`（`schema_probe_failed` 只作解释，不是 O2 的替代结果）。
- `before` 必须在第一次业务查询之前；`after` 必须在**事务结束之后**、`close` 之前：先释放快照锁，再取"世界现在是什么样"，避免把终检本身拖进长事务（释放未确认时 `after`/O3 仍执行，但标 `after_sampling:"in_transaction"`，主码按 §5.2 唯一规则）。身份裁决与信号组合也在 `close` 之前完成；`close` 本身不产生证据。
- `data_version` 的第二次采样放在 `COMMIT` 之后；**v0/v1 必须来自同一条读连接**（§4.6）。
- **即使任何阶段返回 `Err`，也必须走 after 与 close**（§5.3 的 finalize）。

### 3.3 信号一：合法并发提交（非阻断）

**判据**（满足任一；身份结论另由 §3.4 决定）：

- `data_version(v0) != data_version(v1)`：且 v0/v1 来自**同一条读连接**、v1 在该连接跨过提交之后采样。单独这一条即可报"期间有他人提交"。
- `-wal` 的 len/mtime 变化，或从存在变为不存在（checkpoint/truncate）；
- `-shm` 出现或消失；
- `-journal` 出现或消失；
- 主库 len/mtime 变化，且没有身份异常（§3.4）——只作观测，不判违规。

**输出**：

- `side_effects[]` 追加 C-level 条目：`{level:"C", kind:"runtime_artifact", target:"state.db-wal", note:"window_only"}`；
- `detail.carrier.writer_activity = { data_version: {before, after}, changed: bool, observed: ["commit"|"checkpoint"|"aux"], aux: [...] }`；
- **不改变 status、不写 `errors[]`、不影响退出码、不阻断**。

**删除 `commits` 计数**：两次采样既算不出提交次数，也证明不了发生了 checkpoint（`data_version` 只说明"有他人提交被本连接观察到"）。测试改为「写者提交屏障 + 读者 `data_version`」组合（A3）。

**边界（写死）**：

- 只有 `data_version` 变化 → 报 `observed:["commit"]`；这是提交信号，不是违规。
- 只有 aux（`-wal/-shm/-journal`）变化 → 报 `observed:["checkpoint"|"aux"]`；checkpoint 不一定改变 `data_version`，**不要求**它变化。
- 只有主库 len/mtime 变化、既无 aux 也无 `data_version` → `carrier_unexplained_change`（`detail.carrier.signals[]`，`blocking:false`），保留 before/after 数值；不得升级为身份违规。
- **后启动的请求**：它没有"提交前"的 v0，只能证明"当前快照是新的"，不能证明"调用期间发生过提交"；不得据此报 commit。

### 3.4 信号二：载体身份异常（阻断）

**判据**（满足任一）：

1. **缺失**：O1 存在，O3 为 `Absent`；
2. **替换**：Windows 上 O1↔O2 或 O2↔O3 的 `FileIdentity` 不同（§2.5 矩阵）；Unix 上 O1↔O3 的 `(st_dev, st_ino)` 不同；
3. **移动/改指**：Windows 上 `O2.final_path != O3.final_path`（路径中的 junction 被重指向）；Unix 上 `O1.final_path != O3.final_path`（配置入口已改指）——两者都与"同一文件只是别名不同"区分开，因为路径比较用的是同一 API/同一解析规则展开后的最终路径（§2.8）；
4. **越界**：O1/O2/O3 任一最终路径不在配置 root（或 D2 的副本根）内；
5. **辅助文件越界**：`-wal/-shm/-journal` 是 reparse/symlink 且其最终路径在 root 外——不跟随、直接判 `aux_outside_root`（阻断）。辅助文件做探测时一律用 `symlink_metadata`，不用 `metadata`（后者跟随链接）。辅助文件只在 before/after 两个时点探测；事务中途被改指检测不到（§2.9-6），不得把"没看到"写成"没发生"。

**明确不作为身份依据**：单独的 `len`、`mtime`、`-wal` 大小、`data_version` 变化、`HAS_MOVED` 在 `pInode==0` 时的 0 值、`schema_probe` 的成功/失败。

**平台差异**：见 §2.6/§2.7。Windows 上**不要**用"改名父目录"构造（实测返回 Access denied，`§1.6-4`），夹具改为：`root/current.db` 是指向 `root/payload_a` 的 junction，主库路径是 `root/current.db/state.db`；读者开库后把该 junction 删除并重指向 `root/payload_b`。旧句柄仍读 `payload_a`，O3 解析到 `payload_b`。删除 junction 而不重建即 A5 的"缺失"。端到端阻断证据见 §8。

**输出**：

- 读回：`ok:false`，`code:SIDE_EFFECT_VIOLATION`，`exit_code:2`，`segments:[]`，`diagnostics[]` 保留其它信号，顶层 `detail.carrier` 给出身份证据（§5.6）；
- 搜索：该源 `status:error`、`code:SIDE_EFFECT_VIOLATION`、**该源本次命中清空**（不返回未验证载体的数据；其它源不受影响）；有其它源结果时退出码 `10`，全无结果时 `4`；
- `detail` 统一形状（不另设 `detail.signal` 顶层字段）：

```json
"detail": {
  "carrier": {
    "identity": "replaced",
    "carrier": "state.db",
    "signals": [
      {"class": "identity", "code": "SIDE_EFFECT_VIOLATION", "reason": "carrier_replaced", "blocking": true}
    ],
    "expected": {"volume_serial": 123456789, "file_id": "…", "final_path": "…"},
    "observed": {"volume_serial": 987654321, "file_id": "…", "final_path": "…"},
    "writer_activity": {"data_version": {"before": 41, "after": 43}, "changed": true},
    "after_sampling": "released",
    "aux": [{"rel": "state.db-wal", "state": "changed"}]
  }
}
```

`after_sampling` 只有两个值：`"released"`（读事务已结束，终检在锁外）与 `"in_transaction"`（`COMMIT`+`ROLLBACK` 都没能释放，§4.2 `end_read_tx`）。后者意味着**释放确认失败**，不允许悄悄当作正常终检：主码按 §5.2 的释放失败规则唯一决定——存在 P1 身份结论时为 `SIDE_EFFECT_VIOLATION`，否则为 `DB_UNAVAILABLE` + `detail.reason="tx_not_released"`。

缓存命中的 exact/hybrid 另带 `detail.carrier.cache = "unverified"` 与 `detail.carrier.health = "ok"`（§7.2）；它们只描述活库体检，不承诺缓存来源。

**为什么复用 `SIDE_EFFECT_VIOLATION` 而不新造码**：现有契约、KB/device 测试、README 都已把"载体被改"表达为这个码；D 只是把"整树任意已存在文件"收窄为"载体身份"。若后续需要 `CARRIER_IDENTITY_VIOLATION`，作为独立契约变更（§11）。

**实现落点（重要）**：Hermes 不再把载体违规塞进 `SourceOutcome.violations`。该字段会让 `providers/mod.rs:152-166` 强制改写 status/code，正好会盖掉已选主码。Hermes 改为直接设置 `status` 与 `code`，证据放 `detail.carrier.signals[]` + `side_effects[]`；KB/Device 的 `violations` 路径原样保留（A11/A12 锁住）。

### 3.5 信号三：读取期间的数据库错误（原样上抛，不吞）

**判据**：`open` / `prepare` / `step` / `commit` 任一步返回 `rusqlite::Error`。

**映射**（重写 `hermes.rs:83-95`）：

| SQLite 情况 | code | 搜索 status | 读回 |
|---|---|---|---|
| `SQLITE_BUSY` / `SQLITE_LOCKED` | `DB_LOCKED` | `degraded` | `ok:false`，exit 2 |
| `SQLITE_CORRUPT` / `SQLITE_NOTADB` | `DB_CORRUPT` | `unavailable` | `ok:false`，exit 2 |
| `SQLITE_CANTOPEN` / `SQLITE_IOERR` | `DB_UNAVAILABLE` | `unavailable` | `ok:false`，exit 2 |
| `SQLITE_READONLY` / `SQLITE_READONLY_CANTINIT` | `DB_UNAVAILABLE`（detail `sqlite_readonly`） | `unavailable` | `ok:false`，exit 2 |
| `SQLITE_INTERRUPT`（预算看门狗触发） | 不是 DB 错误 | `truncated` | `ok:true + truncated` |
| 其它 | `DB_UNAVAILABLE`（detail 原码） | `unavailable` | `ok:false`，exit 2 |

**输出**：`error_message` 保留原始 SQLite 文本（`hermes db query failed: {error}`），**不得改写成 `observed root changed...`**；不得因为同时看到并发提交信号就把 DB 错误吞掉；不得把 DB 错误转成 `SIDE_EFFECT_VIOLATION`。

**只读连接仍可能遇到的 `SQLITE_READONLY`**：

- WAL 数据库的只读连接可能仍需打开/创建 `-shm`；权限不允许时 SQLite 返回 `SQLITE_READONLY_CANTINIT`/`SQLITE_CANTOPEN`。3.22+ 的只读 WAL 回退（堆内 wal-index）是否可用取决于打开标志与锁条件，**本期不依赖它**：按 `DB_UNAVAILABLE` 上抛，**不要**因此改用 `immutable=1`。A18 记录实测结论。
- 如果 `-shm` 因此出现，作为 C-level `runtime_artifact` 记录，不作为违规。

### 3.6 身份能力不可用（`identity_unsupported` / Unix `unverified`）的策略

- Windows：`identity: "unknown"`，`detail.carrier.signals[]` 追加**非阻断**信号 `{class:"identity", code:"CARRIER_IDENTITY_UNAVAILABLE", reason:"identity_unsupported", blocking:false}`；它只存在于 `detail.carrier.signals[]`，**不进 `errors[]`、不进 `warnings[]`**（后者是 closed set，§5.7）。
- Unix：`identity: "unknown"` + `reason:"carrier_identity_unverified_unix"`；同为非阻断信号。Unix 的 `replaced`/`missing`/`outside_root` 仍按阻断处理。
- 默认不阻断（避免 SMB/网络盘/Unix 误杀）；`carrier.identity_strict: true` 时改为 `DB_UNAVAILABLE` + `reason = identity_unsupported`（Unix `reason = carrier_identity_unverified_unix`）。
- **不允许**"身份 unknown 就悄悄当作一致"而不留痕：`detail.carrier.identity` 必须是 `"unknown"`，不能省略成 `"verified"`。

**各出口的可序列化落点（写死；Unix 逐项覆盖）**：

| 出口 | 落点 | Unix 期望 |
|---|---|---|
| 活库搜索（legacy 扫描） | `source_status[].detail.carrier`（`DETAIL_KEYS` 15 项） | `identity:"unknown"` + `signals[]` 含 `{code:"CARRIER_IDENTITY_UNAVAILABLE", reason:"carrier_identity_unverified_unix", blocking:false}` |
| 搜索缓存命中（非 strict exact/hybrid） | 同上 + `detail.carrier.cache="unverified"`、`health="ok"` | 同上；`identity` 描述活库体检，不承诺缓存来源 |
| 读回成功 | **顶层 `detail.carrier`**（§5.6） | `identity:"unknown"` + 同一 Unix 信号；`ok:true` |
| 读回失败 | 顶层 `detail.carrier` | 若采样到身份则给 `replaced`/`missing`/`outside_root`；否则 `unknown` + 信号；主码仍在顶层 `code` |
| 健康检查（`source_health`/`CarrierHealth`） | `source_status[].detail.carrier`（与搜索同一形状） | `identity:"unknown"` + 信号；不因 `unknown` 返回失败 |
| `identity_strict: true` | 主码 `DB_UNAVAILABLE`（`status=unavailable`），`detail.reason="carrier_identity_unverified_unix"` | 不再输出 `unknown` 作为成功状态；信号保留 |

- 上表各出口的 `unknown` 都必须是**实际可序列化字段**，不能只在设计文字里出现。读回出口之所以要新增顶层 `detail`，是因为 v3 的读回键集只有 `diagnostics[]`，无法承载 `identity`；v4 把它纳入键集（§5.6–5.7），不再"承诺键集不变"却无字段可放。
- Windows 的对应出口用 `identity:"verified"`（或 `replaced`/`missing`/`outside_root`），例外是 `identity_unsupported`（`unknown` + `CARRIER_IDENTITY_UNAVAILABLE`）。

### 3.7 读回的 ref 新鲜度（未评估 ≠ 通过）

- 取到行并完成内容校验：`REF_STALE`/`REF_OUT_OF_RANGE` 是 P3 信号，身份正常时可作主码（exit 5）；身份违规时降为 secondary。
- **查询完整但目标不存在**（内容判定 C②）：投影查询为空后，**同一读事务内**的无投影存在性探测确认行不存在 → **必须产生 `REF_LOCATOR_MISSING`**（P3 主码，若 P1/P2 不存在；`detail.reason="row_missing"`）；这是"评估后确认缺失"，与"未评估"不同。
- **投影过滤为空**：存在性探测确认目标行存在，但被 `active=1 AND role IN ('user','assistant') AND content != ''` + `model_only` 过滤掉 → **同样产生 `REF_LOCATOR_MISSING`**（`detail.reason="projection_filtered"`）：ref 在当前投影视图里已无法解析。与 `row_missing` 共码不同 reason，不改变退出码（5）。
- **没取到行**（open/查询失败/预算截断，内容判定 C③/C④）：ref 新鲜度**未被评估**。此时不产生任何 `REF_*` 信号，也不写任何"fresh/verified"字段；响应里只有 P1/P2/P4 主码与 `diagnostics[]`。是否新增显式 `ref_freshness:"not_evaluated"` 字段列入 §11（默认不加，避免冻结键集再扩张）。
- 空消息列表不得据以重试、不得据以判快照失稳（删除 v1 §4.2 的"自相矛盾行集合"判据）；它可能是 C②，也可能是投影过滤，按上面的规则分开判定 reason，但都归 `REF_LOCATOR_MISSING`。

---

## 4. 一致性：显式只读事务

### 4.1 连接设置

`open_carrier` 在现有 `SQLITE_OPEN_READ_ONLY` 之上：

| 设置 | 值 | 理由 |
|---|---|---|
| `SQLITE_OPEN_NO_MUTEX` | **`open_carrier` 去掉**（用默认 FULLMUTEX；`open_db_legacy` 不变） | 预算看门狗要跨线程 `sqlite3_interrupt`；NOMUTEX 下并发调用不受支持 |
| `busy_timeout` | 默认 1000 ms（可配，上限 5000） | Hermes 提交通常很短；避免 CLI 长时间挂住 |
| `PRAGMA query_only` | `ON` | 连接级兜底：任何误写语句直接 `SQLITE_READONLY`，不碰文件 |
| `PRAGMA foreign_keys` | 不改 | 与读取无关 |
| `PRAGMA journal_mode` | 不设置 | 设置会尝试写/改模式；只读连接不应做 |
| `immutable=1` | **禁止** | 见 §4.5 |

**URI 语义**：默认继续用 OpenFlags，不构造 `file:` URI。Windows 路径里的空格、`#`、非 ASCII、盘符都需要百分号编码；引入 URI 会多一层可错的解析。若将来必须用 `mode=ro` URI，必须同时设 `SQLITE_OPEN_URI`、做路径编码测试（空格/`#`/中文/UNC），并保持与 OpenFlags 相同的身份校验。**本设计不采用 URI。** 注意：一旦使用 URI 或 `vfs=` 参数，win32 VFS 可能被替换，`WIN32_GET_HANDLE` 会返回 `SQLITE_NOTFOUND`（§2.6 降级）。

### 4.2 事务边界（可执行规则）

**固定顺序（不可交换）**：

```text
resolve_carrier → O1（越界/不可判定则拒绝，不 open）
open_carrier
schema_probe（独立记账）
observe_before → O2 + aux + data_version(v0)
BEGIN DEFERRED
  sessions（逐行预算）
  逐会话 messages（同一事务，逐行预算）
  存在性探测（仅读回：投影为空时，同事务按 ref 行标识查无投影行）
end_read_tx（COMMIT → ROLLBACK）
observe_after → data_version(v1) + aux + O3（连接仍开）
身份裁决 + 信号组合
close
```

```rust
let mut sig = SignalSet::default();

// ── 1. 解析 + O1：不打开 = 不持锁
let carrier = match resolve_carrier(source, read_root) {
    Ok(c) => c,
    Err(e) => {
        sig.push(carrier_error(e));
        // 尚未建立 O1：没有基线，不能判身份；不打开任何东西。
        // 仍从配置入口重探测一次，只作诊断，不据此改判。
        sig.extend(observe_after_without_baseline(source, read_root));
        return finish(None, None, sig, Stage::Resolve);
    }
};

// ── 2. 打开 + O2（失败不返回，继续走终检）
let conn = match open_carrier(&carrier) {
    Ok(c) => Some(c),
    Err(e) => { sig.push(db_error(e)); None }
};
if let Some(conn) = &conn {
    sig.extend(schema_probe(conn));                   // 独立记账，不参与身份
    sig.extend(observe_before(conn, &carrier));       // O2 + aux + data_version(v0)
}

// ── 3. 读事务：逐行预算 + 可取消长 SQL；已收行保留
let mut batch = Batch::default();
let mut budget = Budget::new(&request.budget);           // rows_cap / bytes / deadline
if let Some(conn) = &conn {
    let cancel = install_progress_handler(conn, &budget);   // n=1000 VM 指令
    if let Err(e) = conn.execute_batch("BEGIN DEFERRED") {
        sig.push(db_error(e));
    } else {
        match run_readers_streaming(conn, &mut sig, &mut batch, &cancel, &budget) {
            // 三类停止原因分别记账，不合并
            ReaderStop::Budget(stop) => sig.push(budget_signal(stop)),  // Rows/Time/Bytes → 各自码
            ReaderStop::Db(e) => sig.push(db_error(e)),
            ReaderStop::Done => {}
        }
    }
    // 清理顺序（写死，不可交换）：
    // ① 业务 statements/rows 已由 run_readers_streaming 的作用域 drop；
    // ② 解除取消源（progress handler）；
    // ③ 结束读事务（COMMIT → ROLLBACK）；
    // ④ 确认 autocommit 恢复（end_read_tx 内检查并记 tx_not_released）；
    // ⑤ 之后才做身份终检；释放未确认时**仍做**，但标 after_sampling=in_transaction（见下）。
    remove_progress_handler(conn, cancel);
    end_read_tx(conn, &mut sig);                     // ③+④：先释放快照，并确认释放
}

// ── 4. 终检：无论上面哪一步失败都执行；此时业务 statements 与取消源都已销毁
if let Some(conn) = &conn {
    sig.extend(observe_after(conn, &carrier));        // data_version(v1) + aux + O3
} else {
    sig.extend(observe_after_path_only(&carrier));    // 打开失败也要 O3：判 O1↔O3
}
// ── 5. 身份裁决 + 信号组合（连接仍开，行都在内存里）
let verdict = finalize(identity_evidence(&carrier, &sig), sig, Stage::After);
drop(conn);
verdict
```

`run_readers_streaming`（逐行/逐批，**不整批物化**）：

```text
fn run_readers_streaming(conn, sig, batch, cancel, budget) -> ReaderStop {
    // 记账口径（写死）：
    //   sessions：每会话 1 行，只计 rows_cap，不计 content 字节；
    //   messages：每行计 1 行 + (content.len()+64) 字节；
    //   读回存在性探测：只取 0/1 行，计 1 行、0 字节。
    let mut sessions = Vec::new();
    {
        let mut stmt = match conn.prepare(SESSIONS_SQL) { Ok(s) => s, Err(e) => return Db(e) };
        let mut rows = match stmt.query([]) { Ok(r) => r, Err(e) => return Db(e) };
        loop {
            // 行数与 deadline 都在 next() 之前检查；返回 Rows 或 Time
            if let Some(stop) = budget.pre_next() { return Budget(stop) }
            match rows.next() {
                Ok(Some(s)) => sessions.push(s),
                Ok(None) => break,
                Err(e) => return Db(e),
            }
        }
    } // stmt/rows 在此 drop（业务 statements 先于取消源与事务销毁）
    for session in sessions {
        if cancel.is_cancelled() { return Budget(BudgetStop::Time) }
        let mut stmt = match conn.prepare(MESSAGES_SQL) { Ok(s) => s, Err(e) => return Db(e) };
        let mut rows = match stmt.query([session.id]) { Ok(r) => r, Err(e) => return Db(e) };
        loop {
            if let Some(stop) = budget.pre_next() { return Budget(stop) }
            match rows.next() {
                Ok(Some(m)) => {
                    batch.push(session, m);
                    if let Some(stop) = budget.account_bytes(&m) { return Budget(stop) }  // 只归 BUDGET_BYTES
                }
                Ok(None) => break,
                Err(e) => return Db(e),
            }
        }
        drop(rows);
        drop(stmt); // 逐会话语句在下一个会话之前销毁
    }
    Done
}

fn end_read_tx(conn, sig) {
    if conn.is_autocommit() { return }
    if let Err(e) = conn.execute_batch("COMMIT") { sig.push(db_error(e)); }
    if !conn.is_autocommit() { let _ = conn.execute_batch("ROLLBACK"); }
    if !conn.is_autocommit() {
        // 唯一不能安静继续的情形：读快照确实没释放。仍然终检，但如实标注。
        sig.push(database_signal(DB_UNAVAILABLE, "read transaction could not be released", true)); // reason=tx_not_released
        sig.mark_after_sampling("in_transaction");
    }
}
```

要点：

- **`BEGIN DEFERRED`**：WAL 模式下第一个 `SELECT` 建立快照；不能用 `BEGIN IMMEDIATE`/`EXCLUSIVE`（会拿写锁，阻塞 Hermes 写入）。
- **删除 `SELECT 1 FROM sessions LIMIT 1`**：sessions 的第一条真实查询已建立快照。若 sessions 表为空，事务一次读都没发生，一致性平凡成立，终检照做。
- **sessions 与逐会话 messages 必须同一事务**：这是修 §1.3 的核心。任何一条查询失败、预算提前结束，都先结束事务再返回；不允许"一半旧快照、一半新快照"的结果。
- **逐行预算，不整批物化**：**行数检查与 deadline 检查都在每次 `rows.next()` 之前**（`budget.pre_next()`），字节在 `batch.push` 之后累加；任何一项超限立即停，已收行保留（A14a）。**不再**先把整个会话 `collect` 成 `Vec` 再检查。三类查询分别记账：sessions 每会话 1 行、0 字节；messages 每行 1 行 + `content.len()+64` 字节；读回存在性探测 1 行、0 字节。所有 DB 错误都显式返回 `ReaderStop::Db`，不会用 `?` 跳过调用方的 `end_read_tx`；`end_read_tx` 无条件执行。
- **取消只决定"何时请求"，不决定"何时停"**：`sqlite3_progress_handler(conn, 1000, cb, ctx)` 的 1000 是**VM 指令检查粒度**，不是墙钟时间，也不能换算成毫秒；`cb` 返回非 0 后，SQLite 只在**下一个可中断点**把语句变成 `SQLITE_INTERRUPT`。**阻塞在 VFS 调用（I/O、锁等待、网络盘）里时 `sqlite3_interrupt` 无法抢占**，事务释放被推迟到该调用返回后的第一个检查点。因此设计只承诺"何时请求取消"（软预算到期后的**首个**检查点，§4.3）与"何时确认释放"（`is_autocommit`），不承诺墙钟上界；`cb` 只读原子 deadline/行计数，不执行 SQL、不做大分配。FULLMUTEX（§4.1）是前提。
- **预算中断按触发原因归码，不一律 `BUDGET_TIME`**：`budget.pre_next()` 返回 `Rows`（行数已达 `rows_cap`）→ `BUDGET_ROWS`；返回 `Time`（`now >= deadline` 或 `cb` 因 deadline 返回非 0 → `SQLITE_INTERRUPT`）→ `BUDGET_TIME`；`account_bytes` 返回 `Bytes` → `BUDGET_BYTES`。`SQLITE_INTERRUPT` 只在"取消源是 deadline"时归 `BUDGET_TIME`，若它由 `progress_cancel_seam` 或其它原因触发，仍按同一映射记为预算类，但不得伪装成 DB 错误（§3.5）。
- **存在性探测（读回专用）**：投影查询取空时，在**同一读事务内**执行一条不带投影谓词的 `SELECT 1 FROM messages WHERE session_id=?1 AND id=?2`（列名以实际 schema 为准），只取 0/1 行；计入 `rows_cap` 的 1 行，不计字节预算。探测**之前**同样先走 `budget.pre_next()`（行数 + deadline）；deadline 已过或行数已达上限 → 返回 P4 截断，**ref 新鲜度按"未评估"处理**（内容判定 C④），不得转为 `REF_LOCATOR_MISSING`。它必须在 `end_read_tx` 之前完成，用于区分 reason：行不存在 → `REF_LOCATOR_MISSING`（`row_missing`）；行存在但被投影过滤 → 同样 `REF_LOCATOR_MISSING`（`projection_filtered`）。**不允许**在事务外补查，也不允许用投影查询的空结果直接推断缺失。若探测本身返回 DB 错误或 `SQLITE_INTERRUPT`：按内容判定 C③/C④ 处理（P2/P4 + ref 未评估），**不得**据此判 `REF_LOCATOR_MISSING`。
- **两个 `?` 的替代**：`resolve_carrier` 与 `open_carrier` 的失败都只记录信号并落到同一个 `finalize`，不会被 `?` 直接抛出；`open_carrier` 失败时仍执行 `observe_after_path_only`，所以"打开失败 + 配置入口已改指"仍会被判 `replaced`。
- **清理顺序写死**：① 业务 statements（含 `rows`）先销毁——它们借用连接，且可能持有句柄/游标；② 解除取消源（`remove_progress_handler`）；③ `end_read_tx` 结束事务（`COMMIT` 失败再 `ROLLBACK`）；④ 确认 `is_autocommit()==true`；⑤ 以上全部完成后才做身份终检（`observe_after`/O3）。**不得**在 handler 仍安装时做 O3；**释放未确认不是跳过 O3 的理由**——O3 的**唯一执行条件**是「O1 基线存在」（`resolve_carrier` 成功），与打开成败、释放成败都无关；但释放未确认时它必须标 `after_sampling="in_transaction"`，且**不得**据此输出 `identity:"verified"`（见下一条）。这里**不依赖** rusqlite 事务对象的 drop：`execute_batch("BEGIN")` 自行管理，必须自己收尾。
- **未确认释放怎么报（唯一规则）**：
  - **唯一条件**：③/④ 之后 `is_autocommit()` 仍为 `false` ⇒ 释放未确认。
  - **唯一主码与排序依据**（与 §5.2 一致，两句话）：
    1. 若 O3（或 O1↔O2）产生 P1 身份结论（`replaced`/`missing`/`outside_root`）→ 主码 `SIDE_EFFECT_VIOLATION`。依据是 §5.2 **P1 高于 P2**；`tx_not_released`、`DB_LOCKED`、`DB_CORRUPT` 全部进 secondary（不丢）。
    2. 否则主码固定 `DB_UNAVAILABLE` + `detail.reason="tx_not_released"`。依据是 §5.2 的 **P2 子序最高位**：`tx_not_released`(`DB_UNAVAILABLE`) > `DB_CORRUPT` > `DB_LOCKED` > 其它 `DB_UNAVAILABLE`；这条子序是显式例外——释放未确认是**合同级失败**（观测无法证明自己在锁外结束），与"哪个 SQLite 错误更具体"无关，因此不被 `DB_LOCKED`/`DB_CORRUPT` 顶掉。
  - **身份字段**：即使 O1=O2=O3 且其间无异动，释放未确认时 `identity` 只能写 `"unknown"`，并在 `detail.carrier.signals[]` 附 `tx_not_released`（blocking）；`"verified"` 额外要求 `after_sampling=="released"`。
  - **消费者可见形态**：读回 `ok:false`/`exit 2`/`segments:[]`；搜索该源 `status=unavailable`、`code=DB_UNAVAILABLE`、`errors[]` 一条 primary、命中按该源失败清空、`pagination.sources_incomplete` 含该源、`isError=false`（§5.4）。**不得**只写日志、不得把 `after_sampling` 留成 `"released"`、不得因为"结果已读到"而返回成功。
- **`data_version` 同连接**：v0 在 `BEGIN` 前、v1 在 `COMMIT` 后，均由 `conn` 采样；换连接或换请求不得比较（§4.6）。
- **不做自动重试**：若将来加，必须满足"信号只合并不覆盖"（§5.1）：后一次成功不得清掉前一次的违规。
- **失败路径**：任何 `SQLITE_BUSY`/`CORRUPT`/`IOERR` → 按 §3.5 映射 → 不返回 segments/hits；若同时有身份信号，按 §5.2 选主码。
- **执行路径 E① 的终检**：`resolve_carrier` 失败时仍调用 `observe_after_without_baseline(source, read_root)`，从配置入口重走解析并记录 `current_state`；因为**没有 O1 基线**，它只作诊断，不产生 `replaced`/`missing`，也不改 P1 主码。
- **`source_health`**：不读行，只做"活库健康检查"（§7.2）；打开后用与查询相同的 `resolve_carrier`，并采样 O1/O2/O3 中的可用部分。
- **`memory_recent`**：本期不改打开路径（§7.3），它没有事务、没有观测，也不参与 D 的阻断承诺。

### 4.3 预算与持锁边界（必修二）

现状问题（§1.6）：两个 loader 整批物化，预算在物化后检查，`busy_timeout` 只覆盖锁等待。本节选定**逐行/逐批预算 + 可取消长 SQL**，并把"取消请求"与"事务释放"分开验收：

| 边界 | 值（可配） | 执行方式 | 超限行为 |
|---|---|---|---|
| 行数硬上限 `rows_cap` | 200,000 行/源（默认；与 `STRICT_SNAPSHOT_MAX_ENTRIES` 同量级） | 每个 `rows.next()` 前计数（sessions + messages + 读回存在性探测的 1 行） | 立即停，已收行保留，`truncated` + `BUDGET_ROWS` |
| 字节硬上限 | 现有 `budget.max_bytes_per_source`（默认 32 MiB） | 每行累加 `content.len()+64` | 立即停，已收行保留，`truncated` + `BUDGET_BYTES` |
| 时间软预算 | 现有 `budget.max_elapsed_ms_per_source`（默认 20 s，请求范围 4 s–600 s，`budget.rs:4`、`search.rs:221-224`） | 每次 `next()` 前检查 deadline + `progress_handler` 每 1000 VM 指令检查 | 到期即**请求取消**（软预算 → **首个**到期检查点），已收行保留，`truncated` + `BUDGET_TIME` |
| 长 SQL 取消 | `sqlite3_progress_handler(conn, 1000, cb, ctx)` | 回调返回非 0 → 下一个可中断点产生 `SQLITE_INTERRUPT` | 按 `truncated` + `BUDGET_TIME`，**不**是 DB 错误；阻塞在 VFS 调用期间不生效 |
| 时间兜底 | 软预算 + 1000 ms 时对连接 `sqlite3_interrupt` | 独立线程，仅当 `progress_handler` 未在预期检查点生效 | 同上；**仍不抢占阻塞 VFS 调用**，只保证"请求已发出" |

**粒度与抢占边界（写死）**：`progress_handler` 的 1000 条 VM 指令只决定**检查粒度**，不能换算墙钟时间；一条语句在两次检查之间可以跑任意久，取决于 VFS。`sqlite3_interrupt` 只在**下一个可中断点**生效，**无法抢占阻塞在 VFS 里的调用**（磁盘 I/O 卡住、锁等待、网络盘超时）。因此"软预算 + 1000 ms"不是"调用一定在 1000 ms 内结束"的承诺，而是"最迟在此时发出取消请求"的调度目标。`busy_timeout` 管的是锁等待上限，与读快照持锁时长也是两件事。

**生产契约（只承诺这两句）**：

1. **何时请求取消（`progress` 子序列的首个到期检查点即请求）**：以**单条业务语句**为单位定义检查点序列，每个检查点标 `source ∈ {"progress", "pre_next"}`（`pre_next` = `rows.next()` 之前的一次检查，`progress` = `progress_handler` 的每次 1000 指令回调），两类共用递增 `seq`，但"到期"判定只在 **`progress` 子序列**内取：设该子序列中第一个满足 `elapsed >= deadline` 的元素为 `k`。
   - `k` 之前的每个 `progress` 元素必须返回 `0`（不得提前取消）；
   - `k` **必须**返回非 0（即"首个到期检查点即请求取消"），不得出现"到期后连续多个 `progress` 检查点返回 0、稍后才取消"；
   - 若此刻正阻塞在 VFS 调用中，`k` 顺延到该调用返回后的第一个 `progress` 检查点，仍必须满足"该检查点即返回非 0"。
   - **`pre_next` 到期停止是另一条合法路径**（行间检查命中 `Time`），不算违反本契约；但它**不能**作为"`progress` 首个到期检查点即取消"的证据，A14c-2 遇到它时一律记**夹具未命中**（§8.4），不得记为通过、也不得记为契约违反。
   这一点可由回调的序号/时刻/返回值四元组验证，不需要墙钟上界断言。
2. **何时确认释放**：`end_read_tx` 返回后必须确认 `is_autocommit()==true`；未确认时按 §4.2 的 `tx_not_released` 报告（`detail.reason`、`after_sampling`、P2 码、失败状态），不得当作正常终检；主码按 §5.2 的唯一规则（P1 身份结论优先，否则 `DB_UNAVAILABLE`/`tx_not_released`）。

**检查点记账（验收必须落这四个字段）**：每个检查点记录 `{statement_id, seq, source, elapsed_ms, returned}`，`source ∈ {"progress", "pre_next"}`；"首个到期检查点"= **`source=="progress"` 子序列**中第一个 `elapsed_ms >= deadline` 的元素。断言只引用该元素及其前一个元素（证明前一点为 0、该点为非 0），不引用任何汇总量；若同一 `statement_id` 在它之前出现 `source=="pre_next"` 且预算判定为 `Time`，则说明取消来自行间检查而非 SQL 内部检查点，A14c-2 记为**夹具未命中**并报告，不得当作通过。

**受控夹具中的实测目标（验收用，不是生产契约）**：

- 合成库 + 无阻塞 VFS 的前提下，A14 用最小软预算 4 s，实测"请求取消 → 语句返回 `SQLITE_INTERRUPT`"在**一个检查粒度内**完成；报告实测值（例如 ≤ 5 s），不写成全平台保证。
- A14c-2 必须**分三段**记录同一条业务语句：① `source=="progress"` 子序列中首个 `elapsed_ms >= deadline` 的元素的 `seq`/`returned`（必须非 0）与其前一个 `progress` 元素（必须为 0）；② 该语句随后以 `SQLITE_INTERRUPT` 结束（`budget.pre_next()` 的 `Time` 分支未被走到）；③ `end_read_tx` 后 `is_autocommit==true`。三段分别断言，不得合并成"取消时刻 ≥ deadline"这一条。
- A17 逐次记录持锁时长与 `is_autocommit`，p50/p95 只作**汇总观察**；契约断言是"每次都已释放"+"到期调用的**首个 `progress` 到期检查点**即返回非 0"。**前置条件必须写进夹具**：100 次调用中至少 **20 次**用 A14c-2 的受控长 SQL 夹具（软预算 4 s、行输出极少）以强制进入 `progress` 取消路径；`expiry_observed < 20` 时用例**失败**（不得把全部调用记成 `no_expiry` 后仍然绿）。其余调用允许 `no_expiry`，但必须记 `no_expiry` 而非"通过"。
- 行数 ≤ `rows_cap`；物化字节 ≤ `max_bytes_per_source` + 单行。

> 与 v3 的差别：v3 把"逐次 ≤ 软预算 + 1000 ms"写成生产上界，但该上界无法由 `progress_handler`/`interrupt` 保证（阻塞 VFS 调用不可抢占）。v4 把它降为受控夹具的实测目标，生产契约只保留可验证的"请求时点 + 释放确认"。

- **看门狗线程**：`std::thread::scope` 内起一个线程，持有 `usize` 形式的 `sqlite3*`，用 `Condvar`/`mpsc` 等待；主线程正常结束时先置 `done` 再 join，保证线程绝不会在 `sqlite3_close` 之后触碰连接。FULLMUTEX（§4.1）是前提。
- **`load_messages` 不再整会话物化**：逐行 `next()` → `batch.push` → `budget.account_bytes`；`load_sessions` 也逐行读入 `Vec` 并受 `rows_cap` 约束（会话数通常很小，但规则不例外）。不额外给 sessions 加 `LIMIT`（会静默丢会话），由 `rows_cap`/`progress_handler` 兜底。
- **不做的事**：不改 SQL 语义（不加 `LIMIT` 到 sessions），不为了"读完"突破预算，不在事务里做 `wal_checkpoint`/`VACUUM`/`ANALYZE`。

### 4.4 事务与写者的相互影响

- WAL 读事务不阻塞写者；但长读事务会阻止 checkpoint 回收 WAL，导致 `-wal` 增长。§4.3 的行/字节预算与取消请求时点就是为了把这个增长限定在可验收范围；实际释放由 `is_autocommit` 确认，不用墙钟上界冒充。
- 读事务不会拿写锁；不要在事务里执行会写的语句（`query_only` 兜底）。
- 如果 Hermes 使用 `journal_mode=DELETE`，读事务会拿共享锁；`busy_timeout` 覆盖短暂冲突，长冲突按 `DB_LOCKED` 降级。设计不假设 Hermes 一定是 WAL，但按 WAL 优化。

### 4.5 为什么不用 `immutable=1`

`immutable=1` 会让 SQLite 认为数据库文件不会变化：

- 关闭锁与变更检测：写者可以在读的过程中改页，读到撕裂数据；
- 忽略 `-wal`：已提交但未 checkpoint 的行不可见，可能返回空/旧结果；
- 不做 `HAS_MOVED`/新鲜度检查：载体被替换也发现不了。

这与 D 的目标（一致快照 + 身份校验）直接冲突。**任何代码路径都不得设置 `immutable=1`**；验收里用 grep/单测锁住。

### 4.6 `data_version` 的正确用法（删除 `SQLITE_BUSY_SNAPSHOT` 归因）

- `PRAGMA data_version` 是**辅助信号**：v0 在 `BEGIN` 前、v1 在 `COMMIT` 后，**同一条读连接**两次采样，用于判断"期间是否有他人提交被本连接跨过观察到"。不用于证明快照一致（一致性由 SQLite 的读事务保证）。
- **必须同连接跨提交**：换一条连接、换一个请求，v0/v1 不可比较。后启动的请求没有"提交前"的 v0，只能证明"当前快照是新的"，不能证明"调用期间发生过提交"（§3.3）。
- 事务内两次采样恒等，没有信息量；v1 在事务内采是错的。
- 单独 `data_version` 变化即可上报为提交（`writer_activity.observed:["commit"]`），不要求主库 len/mtime 也变化；纯 checkpoint/辅助文件变化只作观测信号，不判违规（§3.3）。
- `SQLITE_BUSY_SNAPSHOT` 通常来自 **WAL 读事务试图升级为写事务**（我们没有写），不是读快照被破坏；v1 把它当成"快照失稳"并触发重试是错误归因。删除该判据后，`BEGIN DEFERRED` + 只读连接不再需要这条兜底。

---

## 5. 错误优先级：三类信号不互相遮蔽

### 5.1 信号账本

```rust
struct Signal {
    class: SignalClass,   // Structural | CarrierIdentity | Database | RefFreshness | Budget | Index
    code: &'static str,
    message: String,
    detail: Option<Value>,
    target: Option<String>,  // 去重键的一部分：root-relative 路径或 ref/行标识
    blocking: bool,
    suppressed: u32,       // 同类同码被折叠的条数（默认 0）
}
struct SignalSet {
    primary: Option<Signal>,
    secondary: Vec<Signal>,          // 检测顺序保留；去重后保留代表 + suppressed
    ref_freshness: RefFreshness,     // Unknown（默认/未评估）| Ok | Stale
}
```

**合并规则（单调）**：`SignalSet::merge(other)` 取两侧最高优先级作 primary，其余并入 secondary，顺序为"更早检测到的在前"。任何阶段都不清空已有信号。这条规则直接回答"后一次连接读成功不得覆盖前一次的违规"。

**去重规则（可执行）**：去重键 = `(class, code, detail.reason, target)`（`detail.reason` 指 `detail` 对象里的 reason 字符串；无 detail 时用 `None`）。同键只保留**最早检测到**的一条，后续同键 `suppressed += 1`；不同 `reason` 不合并（例如 `carrier_replaced` 与 `carrier_missing` 是两条）。

### 5.2 优先级

| 优先级 | 类别 | 典型 code | 说明 |
|---|---|---|---|
| P0 | 请求/ref 结构 | `REF_SOURCE_MISMATCH`、`REF_ROOT_MISMATCH`、`REF_LOCATOR_MISSING`（locator 形状） | 不碰载体即可判定；最高优先，避免无谓 I/O |
| P1 | 载体解析/身份 | `DB_UNAVAILABLE`（解析失败/访问拒绝/越界）、`SIDE_EFFECT_VIOLATION`（替换/缺失/移动/越界） | 载体不可信时，后续结果都不可信 |
| P2 | 数据库错误 | `DB_LOCKED`、`DB_CORRUPT`、`DB_UNAVAILABLE`（含 `tx_not_released`） | 原样上抛；不得被 P1 改写；释放未确认的主码见同级顺序后的规则 |
| P3 | 内容/ref 新鲜度 | `REF_STALE`、`REF_OUT_OF_RANGE`、`REF_LOCATOR_MISSING`（行已消失）、`REF_READ_FAILED` | 载体可信但 ref 过期/越界 |
| P4 | 预算 | `BUDGET_BYTES`、`BUDGET_TIME`、`BUDGET_ROWS` | 非错误；`truncated`/`partial` |
| P5 | 成功 | — | `ok:true` / `status:ok/empty` |

**同级顺序（写死，保证确定性）**：

- P0：`REF_SOURCE_MISMATCH` > `REF_ROOT_MISMATCH` > `REF_LOCATOR_MISSING`（locator 形状）。
- P1：`outside_root` > `missing` > `replaced` > `access_denied` > `not_found` > `identity_unsupported`/`unverified`。
- P2：`tx_not_released`（`DB_UNAVAILABLE`）> `DB_CORRUPT` > `DB_LOCKED` > 其它 `DB_UNAVAILABLE`（同一优先级内，越具体越优先；**唯一例外是最左项**，见下）。
- P3：`REF_LOCATOR_MISSING`（行已消失）> `REF_OUT_OF_RANGE` > `REF_STALE` > `REF_READ_FAILED`。
- P4：`BUDGET_ROWS` > `BUDGET_BYTES` > `BUDGET_TIME`（同一请求通常只会触发一种；多种同时命中时按此序）。

**释放未确认的唯一主码规则（与 §4.2 同一份规则，不另立一份）**：

1. 该请求若同时存在 **P1** 结论（`replaced`/`missing`/`outside_root`，可由 O1↔O2 或 O3 给出，O3 在释放未确认时**仍然执行**，§4.2）→ 主码 `SIDE_EFFECT_VIOLATION`；依据是 **P1 高于 P2**，与 `tx_not_released`、`DB_LOCKED`、`DB_CORRUPT` 的具体性无关。三者全部进 secondary，不丢。
2. 否则主码固定 `DB_UNAVAILABLE` + `detail.reason="tx_not_released"`；依据是上一条 P2 子序的**最左项**。典型组合「释放未确认 + 已有 `DB_LOCKED`」因此唯一取 `DB_UNAVAILABLE`/`tx_not_released`，`DB_LOCKED` 进 secondary 并保留原始文本。
3. 子序最左项是**显式例外**，理由：释放未确认是合同级失败（观测无法证明自己在锁外结束），不是"某个 SQLite 调用失败得更具体"，因此不允许 `DB_CORRUPT`/`DB_LOCKED` 按"更具体优先"顶掉它。`DB_CORRUPT` 仍如实出现在 secondary 与 `diagnostics[]`。

**判定顺序（写死，避免两处规则分叉）**：先按 P0→P4 取最高优先级类别；再在该类别内用上面的同级顺序。P1 与 P2 之间不因"释放失败"而改序——释放失败只影响 P2 内部选择，以及 §4.2 的 `identity` 不得为 `verified`。

> `REF_LOCATOR_MISSING` 在 P0 只表示 **locator 形状不合法**（`detail.reason="locator_shape"`），在 P3 表示 **行已在快照中消失**（`detail.reason="row_missing"`）；两者用 reason 区分，不是同一个判定。

**为什么 P1 高于 P2**：如果主库在读取期间被替换/删除，`SQLITE_CORRUPT`/`SQLITE_IOERR` 很可能是结果而不是原因；先把"载体不可信"作为主码，才能让自动化知道"不要用这次结果"。**DB 原始错误仍保留在 secondary，绝不因为 P1 胜出而丢弃**（§5.6 保留规则）。

**为什么 P2 高于 P3**：DB 都读不了，`REF_STALE` 无从谈起；若确实同时检测到，仍进 secondary，不丢。

### 5.3 读回的实际执行顺序（真实路径，无 `?` 绕过）

**固定顺序**：

1. **ref 结构校验**（P0）——通用字段 `source_id`/`root_sha256`/`rel_path` 与 locator 存在性；**Hermes 专属 locator 形状校验按 §6.2 只在非 archive-fallback 分支生效**。整个校验必须在任何 strict snapshot 复制之前。
2. **archive-fallback 先行裁决**：若 `reference.locator.archive_fallback.is_some()`，走 `read.rs:333-351` 的通用分支；它在 strict 下返回 `DB_UNAVAILABLE`（`fallback_unsupported_strict_snapshot`），不进入 Hermes D1。**该先行裁决保留**（§6.2）。
3. **strict D1 拒绝**（若 `--strict-snapshot` 且是 Hermes 活库 ref）——`DB_UNAVAILABLE` + `strict_snapshot_unsupported_for_hermes_db`。
4. **解析 + O1 探测**；失败 → P1 信号，跳到第 8 步（**必须仍尝试 O3 重解析**，不能跳到内容校验）。
5. **打开 + O2 采样**；失败 → P2 信号，跳到第 8 步（O3 仍可采）。
6. **事务内取行**（§4.2）→ 把结果记成**查询结局**而非结论：`Row`（投影查询取到目标行）/ `Empty{exists}`（投影查询取空，`exists` 由同事务无投影存在性探测给出）/ `Failed(e)`（prepare/step/commit 出错）/ `Budget(stop)`（行/字节/时间预算）。取空时**同一事务内**按 ref 的 `session_id`/行标识做一次无投影存在性探测 → `end_read_tx`（`COMMIT`，失败再 `ROLLBACK`，仍未释放则记 `tx_not_released` + `after_sampling=in_transaction`）。查询失败或预算截断 → 记录信号，但已取行与已采信号都保留。
7. **释放确认（唯一条件）**：`end_read_tx` 返回后读一次 `is_autocommit()`。为 `true` ⇒ `after_sampling="released"`；为 `false` ⇒ `after_sampling="in_transaction"` + `tx_not_released`（P2 最高子序）。**无论哪种结果都继续第 8 步**；释放未确认不构成跳过 O3 的条件（唯一跳过条件是没有 O1 基线，即 E①）。
8. **连接仍打开但只采样，不裁决**：`data_version(v1)`、aux stat、**O3 重解析探测**（打开失败时只做 O3；释放未确认时照做，但 `identity` 不得为 `verified`）。
9. **内容判定四路（C①–C④，按查询结局选路）→ 身份裁决 → 组合 `SignalSet` → close**，按 P0–P5 选 primary（释放未确认时按 §5.2 的唯一规则），其余进 `diagnostics[]`。

**执行路径与内容判定是两组编号，不得混用**。下表 E①–E④ 描述"走到哪一步失败"；C①–C④ 描述"查询结局决定内容判定"。v3 把内容校验挂在执行路径 E③ 上，与实际"E③ 是投影为空"矛盾；v4 拆开：

**执行路径（E①–E④）**：

| 路径 | 条件 | 允许的结论 | 禁止的结论 |
|---|---|---|---|
| E① 尚未建立 O1 | `resolve_carrier` 失败（not found / access denied / outside root / root unverifiable / 非普通文件） | P1 主码；`identity` 为 `unknown` 或明确的 `outside_root`/`not_found`；**不打开 SQLite**；不做内容判定；**必须**在结束时重探测一次，但只作诊断，**不据此改判身份** | 不得写 `verified`；不得写任何 `REF_*`；不得因"结束时路径恢复"而改判成功 |
| E② 已建立 O1，但 `open_carrier` 失败 | O1 成功，连接失败 | P2 主码 + 仍做 O3；若 O3 与 O1 不同 → P1 `replaced`/`missing` 胜出，P2 保留 secondary；内容判定 = C③（未评估） | 不得跳过 O3；不得用 `?` 直接返回；不得把 DB 错误改写成 `SIDE_EFFECT_VIOLATION` 文本 |
| E③ 查询完整，但投影为空 | 事务成功、投影查询取空；同事务存在性探测给出 `exists` | 进入 **C②**：`exists=false` → `REF_LOCATOR_MISSING`（`row_missing`）；`exists=true` → `REF_LOCATOR_MISSING`（`projection_filtered`）；探测失败/截断 → 降为 C③/C④（未评估） | 不得把"查无目标"写成"未评估"；不得把投影过滤报成 `ok:true`；不得省略存在性探测或用事务外补查 |
| E④ 查询失败或预算截断 | `prepare/step/commit` 返回错误，或 `BudgetStop` | 进入 **C③/C④**：P2（DB）或 P4（预算）；`ref_freshness=未评估`；**不产生任何 `REF_*` 码** | 不得写成"通过"；不得用空行集合推断 ref 过期 |

**内容判定四路（C①–C④，消费者可见结论只由这里产生）**：

| 路 | 查询结局 | 允许的结论 | 禁止的结论 |
|---|---|---|---|
| C① **成功取到目标行** | `Row`（投影查询已返回目标行，且该行在裁决前仍可返回） | 比较 `TextRange` 与 `range_sha256`：相同/覆盖 → ref 新鲜；`range_sha256` 不同 → `REF_STALE`（P3，身份正常时作主码，exit 5）；范围越界 → `REF_OUT_OF_RANGE` | 不得用"投影为空"或"未取到行"推断 stale；不得跳过哈希比较只比长度 |
| C② **查询完整但取空** | `Empty{exists}` | 用同事务存在性探测的结论：`exists=false` → `REF_LOCATOR_MISSING`（`row_missing`）；`exists=true` → `REF_LOCATOR_MISSING`（`projection_filtered`）；探测失败/截断 → **未评估**（并入 C③/C④） | 不得据空结果直接判 stale；不得把探测失败当成"确认缺失" |
| C③ **查询失败** | `Failed(e)` | P2 主码（`DB_LOCKED`/`DB_CORRUPT`/`DB_UNAVAILABLE`）；ref 新鲜度**未评估**；不写任何"fresh/verified"字段 | 不得写 `REF_*`；不得写"通过" |
| C④ **预算截断** | `Budget(stop)` | P4 主码（`BUDGET_ROWS`/`BUDGET_BYTES`/`BUDGET_TIME`）；ref 新鲜度**未评估**；已收行与已采信号保留 | 不得写 `REF_*`；不得把截断当成"行已消失" |

- **只有 C① 进入哈希/范围比较**。C② 只产出 `REF_LOCATOR_MISSING`（不是 stale）；C③/C④ 一律未评估。因此"成功取到行"必须独立成路，不能沿用 v3 "内容校验只在 E③ 发生"的写法。
- **身份裁决最后做**：C① 的 `REF_STALE` 在身份正常时可作主码（exit 5）；身份违规时降为 secondary。这个顺序不能倒。
- **`after_sampling`** 只有 `"released"` 与 `"in_transaction"` 两个值；后者意味着**释放确认失败**，`tx_not_released` 是 P2 最高子序信号，主码按 §5.2 的唯一规则（存在 P1 身份结论 → `SIDE_EFFECT_VIOLATION`；否则 `DB_UNAVAILABLE`/`tx_not_released`，`DB_LOCKED`/`DB_CORRUPT` 降为 secondary），不得悄悄当正常终检（§4.2）。

### 5.4 搜索的落点（primary-only 的 `errors[]`）

- `source_status[].code` = primary；`source_status[].status` 由 primary 决定（`SIDE_EFFECT_VIOLATION` → `error`；`DB_LOCKED` → `degraded`；`DB_CORRUPT`/`DB_UNAVAILABLE` → `unavailable`；`BUDGET_*` → `truncated`）。
- **`errors[]` 每个源最多一条，只放 primary**（保持 `search.rs:793-810` 的"一源一条"形状）。secondary 一律放 `detail.carrier.signals[]`。
  - 理由：`ops.rs:81-84` 的 `isError` 是 `errors.iter().any(is_error_code)`。若把 `REF_STALE` 放进 `errors[]`，一个主码为 `DB_UNAVAILABLE` 的源会突然让 MCP `isError:true`。primary-only 让这条判定保持正确，且**不需要再加 `severity` 字段**（`errors[]` 的键集也不动）。
  - 规则写死并加测试：`primary=DB_UNAVAILABLE` + `secondary=REF_STALE` ⇒ `isError=false`；`primary=REF_STALE` 只可能来自读回，搜索不产生。
- **`errors[]` 与 `pagination.sources_incomplete` 是两个门控**：
  - `errors[]` 由 `status ∈ INCOMPLETE_STATUSES`（`contract.rs:127-134` 六态）决定（`search.rs:798`）；`degraded` 不在其中，所以 Hermes 的 `DB_LOCKED` 不产生 `errors[]`，`isError` 仍为 false。
  - `sources_incomplete` 也由 `INCOMPLETE_STATUSES` 产生（`search.rs:812-816`）；`next_offset` 另由 `all_healthy` 门控（`search.rs:818-823`）。**A7 必须分别断言**：`DB_LOCKED` 时 `errors[]` 为空、`sources_incomplete` 不含该源、`next_offset` 仍按 `all_healthy` 的规则决定。
  - 不得为了"让诊断出现"把 `degraded` 加进 `INCOMPLETE_STATUSES`；那会改变 `errors[]` 与 `sources_incomplete`。`next_offset` **不**由 `INCOMPLETE_STATUSES` 决定：HEAD 的 `all_healthy`（`search.rs:818-826`）独立要求每个源 `exit_status()` ∈ `{ok, empty}`，因此 `DB_LOCKED`/`degraded` 会独立把 `next_offset` 置空，与是否修改 `INCOMPLETE_STATUSES` 无关。
- **`isError` 的实际判定（代码事实，不靠推断）**：搜索与 recent 都是 `errors.iter().any(is_error_code)`（`ops.rs:81-84,129-132`），`IS_ERROR_CODES` 只有 9 个码（`contract.rs:452-462`），**不含任何 `DB_*`、不含 `SIDE_EFFECT_VIOLATION`、不含 `RECORD_SKIPPED`**；读回是 `!response.ok`（`ops.rs:106`）。
- **矩阵的观测面是 MCP 线格式，不是内部结构**：下表的 `isError` 一律指 **`tools/call` 响应里 `result.isError`**（`mcp.rs:350-357` 的 `success_response` 封装后、序列化到 JSON-RPC 的那一层），不是 `ops::execute` 返回的 `Executed::is_error`。原因是 `ops::execute` 的正确性不能代表封装正确：`mcp.rs` 若漏写 `isError` 或写成常量，内部断言仍会通过而消费者看到的是错的。因此 A21 必须**经实际 MCP `tools/call`** 断言，见 §8.3。同理，`errors[]`/`pagination.sources_incomplete` 必须从**同一响应**的 `result.structuredContent`（或与之等价的 `result.content[0].text` 解析结果）读取，而不是从内部 `SearchResponse` 读取。

| 场景 | `result.isError` | `errors[]` | `pagination.sources_incomplete` |
|---|---|---|---|
| 搜索：单源 `DB_LOCKED`（`degraded`） | `false` | 空 | 不含该源 |
| 搜索：身份违规（`error`/`SIDE_EFFECT_VIOLATION`） | `false` | 该源一条 primary | 含该源 |
| 搜索：`DB_CORRUPT` 或 D1 的 `DB_UNAVAILABLE`（`unavailable`） | `false` | 该源一条 primary | 含该源 |
| 搜索：`tx_not_released`（`DB_UNAVAILABLE`/`unavailable`） | `false` | 该源一条 primary | 含该源 |
| 搜索：`truncated`（`BUDGET_*`） | `false` | 该源一条 primary | 含该源 |
| recent：`DB_CORRUPT`（源级 `unavailable`） | `false` | 该源一条 | 不适用（recent 无 `sources_incomplete`） |
| recent：尾部 `RECORD_SKIPPED`（`partial`） | `false` | 该源一条 `RECORD_SKIPPED` | 不适用 |
| 读回：`ok:false`（任何失败码） | `true` | 不适用（读回无 `errors[]`） | 不适用 |

  这张表是"消费者能否只看 `isError` 判断失败"的答案：**搜索与 recent 不能**（`isError` 只覆盖 9 个请求/ref 码），必须同时看 `status`/`code`/退出码；读回可以。**断言口径**：`isError` 必须逐例与上表逐一相等（本表 7 个 `false` + 1 个 `true`，跨例出现不同取值即可排除"写成常量"）；`errors[]`/`sources_incomplete` 必须从同一响应的序列化负载读取，且与 `result.content[0].text` 解析结果一致（排除"structuredContent 有、text 没有"这类漏写）。
- **诊断落点**：`detail.carrier.signals[]`（搜索/健康检查）与 `diagnostics[]`（读回）；`errors[]` 每源最多一条 primary。secondary 不因优先级截断而整体消失（§5.6）。
- **命中清空**：身份阻断时清空该源 `hits`。**这是行为变更**：0.2.4 在违规时保留命中（`status=error` + `results=3` → 退出 10）；D 清空后同一场景无命中 → 退出 4。记录在 §9.1 与 A4/A5。
- `detail.carrier` 形状见 §3.4；`writer_activity`/`aux`/`signals` 都在这个对象里。

### 5.5 fallback 注解不得覆写已选主码

现有分支：`search.rs:1169`（`annotate_index_required`）、`1260-1262`（exact fallback）、`1292-1294`（hybrid fallback）会直接 `outcome.code = Some(INDEX_REQUIRED|INDEX_REASON_STALE)`。本节规则：

1. **只有 `outcome.code.is_none()` 时才允许写主码**；已有主码（含 Hermes 的 `SIDE_EFFECT_VIOLATION`/`DB_*`）时，索引原因一律写入 `detail.exact.reason` / `detail.hybrid.reason` 与 `detail.carrier.signals[]`（`class:"index"`，`blocking:false`）。
2. `status` 只允许在 `ok`/`empty` 上升级为 `degraded`（`fulltext::fallback_status` 已如此，`mod.rs:1309-1317` 保持 `error` 不变），**不允许把 `error`/`unavailable` 降级**。
3. **带主码的扫描保留注解入口**：`scan_source` 之后仍必须调用与本次请求对应的 `annotate_*`（或等价的 `record_fallback_reason`），只写 fallback reason，**不得覆写 `code`/`status`**。不得用"提前 return"跳过注解。
4. **早退不得让自身要求的索引诊断不可达**：如果 `resolution.index_required` 为真、或 exact/hybrid 已选定回退原因，即使载体/DB 主码导致数据被清空，响应仍必须带上 `detail.index_required=true` + reason（或 `detail.exact.reason`/`detail.hybrid.reason`）。顺序是"先记录索引诊断，再按主码裁决输出"，不是"有主码就不记索引"。
5. 新增不变量测试：人为构造 `outcome.code = SIDE_EFFECT_VIOLATION` + `fallback=INDEX_REASON_STALE` + `index_required=true`，断言最终 `code` 仍是 `SIDE_EFFECT_VIOLATION`、`status` 仍是 `error`，且 `detail.exact.reason` 与 `detail.index_required` 都存在。

### 5.6 读回契约（`diagnostics[]`）

```json
{
  "ok": false,
  "code": "SIDE_EFFECT_VIOLATION",
  "segments": [],
  "truncated": false,
  "warnings": [],
  "diagnostics": [
    { "code": "REF_STALE", "message": "message content changed since the ref was issued" },
    { "code": "DB_LOCKED", "message": "hermes db is busy; retry after the writer commits" }
  ],
  "side_effects": [ ... ]
}
```

- `diagnostics[]` 是**新增顶层键**；同时新增顶层 `detail`（只承载 `detail.carrier`）。`READ_RESPONSE_KEYS` 从 9 项变 **11** 项（`diagnostics` + `detail`，`CONTRACT_VERSION` 2→3）。两者空时都**省略**：非 Hermes 或无载体信号的成功读回键集不变；Hermes 读回会新增 `detail`（`diagnostics[]` 仍只在有失败 secondary 时出现）。
- **`detail.carrier`（读回，与搜索同一形状）**：Hermes 读回在**任一次身份采样之后**都输出 `detail.carrier`，包括成功读回（`identity:"verified"` 仅 Windows；Unix 为 `"unknown"` + `carrier_identity_unverified_unix`）、失败（`replaced`/`missing`/`outside_root`）与 `after_sampling`。这是 Unix `unknown` 在**读回**出口的可序列化落点；不得只在 §3.6 写"显式 `unknown`"而没有响应字段。形状与 §3.4 相同（`identity`/`carrier`/`signals[]`/`expected`/`observed`/`writer_activity`/`after_sampling`/`aux`），但读回不需要 `cache`/`health`（缓存命中只发生在搜索）。
- 每条 `{code, message, detail?, suppressed?}`，`code` 用已有码表（不新增码）。**保留规则（写死，替换 v2 的"按优先级截断八条"）**：
  1. 上限 8 条；primary 不进 `diagnostics[]`（它在顶层 `code`）。
  2. **每个实际出现的 secondary 类别至少保留 1 条**（identity / database / ref / budget / index），按 §5.2 的同级顺序取该类第一条。
  3. 剩余槽位按检测顺序填；同键去重时 `suppressed` 累加（§5.1）。
  4. 某类被整体截断时，该类的保留代表仍带 `suppressed = 该类被丢弃条数`；因此 `sum(suppressed) + len(diagnostics)` = secondary 总数。**不允许低优先级的 DB/ref 原因因为 P1 胜出而永久消失**。
  5. 截断本身写日志；响应里用 `suppressed` 计数，不新增 top-level 键。
- `exit_code` = primary 对应值：`REF_*`/`DOMAIN_*` = 5；其余 = 2；成功 = 0。
- **三个独立锁**（A6/A4/A7 分别断言）：单独 `REF_STALE` ⇒ `X=5`；载体身份违规 ⇒ `X=2`；单独 DB 错误 ⇒ `X=2`。三者都不因 `diagnostics[]` 的其它条目改变。
- `ok:false` ⇒ `ops.rs:106` 的 `isError:true`（读回不看码表，天然覆盖所有失败）。
- `segments: []` 仍是失败通用形状；原因由 `code` + `diagnostics[]` 区分。

### 5.7 冻结响应与旧消费者

| 变更 | 位置 | 兼容策略 |
|---|---|---|
| `diagnostics[]`（读回） | `READ_RESPONSE_KEYS` 9→11（`diagnostics` + `detail`） | 空时省略；`CONTRACT_VERSION` 2→3；旧客户端忽略未知键 |
| `detail.carrier`（读回、搜索、健康检查） | 搜索 `DETAIL_KEYS` 14→15（新增 `carrier`）；读回新增顶层 `detail` | 仅 hermes 源出现；`detail` 是开放对象，测试断言的是键集合常量；Unix `unknown` 在各出口都由此承载（§3.6） |
| `errors[]` 形状 | 不变（一源一条 primary） | 旧消费者无需改动 |
| `warnings[]` 码表 | **不变**（`SEARCH_WARNING_CODES` 5、`READ_WARNING_CODES` 1） | 所有新信号都在 `detail.carrier.signals[]` 或 `diagnostics[]`，不触碰 closed set |
| 退出码 | 不变的表（`contract.rs:636-648`、`664-678`） | 只有"清空命中导致 10→4"这一行为变化 |
| `BUDGET_ROWS`（新码） | `ALL_ERROR_CODES` 35→36（`tests/recall_contract.rs:84`）、`status_for_code` 映射 `truncated`、搜索文档码表 | **本期定死新增**（不走 `BUDGET_BYTES` 别名）：只在 `rows_cap` 触发时产生；旧客户端遇到未知码时仍按 `status=truncated` + 退出码 10/4 处理（码只用于诊断） |

`CONTRACT_VERSION` 升到 3 时需同步的硬编码断言：`src/mcp.rs:864`（`assert_eq!(contract_version(), 2)`）、`tests/recall_cli_mcp.rs:174`、`tests/recall_config_v2.rs:450`、`tests/recall_recent.rs:1670,1688`、`tests/recall_session_parts.rs:90`、`tests/recall_contract.rs:129,138`（`DETAIL_KEYS`/`READ_RESPONSE_KEYS` 长度）。`tests/recall_read.rs:488-500` 是**非 Hermes**成功响应的 5 键集，`diagnostics[]`/`detail` 空时省略，**不需要改**；需新增一条 Hermes 成功读回断言：`READ_RESPONSE_KEYS` 11 项且 `detail.carrier.identity` 在 Windows 为 `"verified"`、Unix 为 `"unknown"`。README 的响应示例同步。

**其它 provider 隔离**：`carrier.rs` 只被 Hermes 路径调用；`diagnostics[]` 只在主码来自 Hermes 载体/DB 信号时填充，`detail`（读回）只在 Hermes 路径出现（其它源的 `RecallError` 不产生 secondary，两者恒为空 ⇒ 省略）。A19 锁住 Docs/KB/Device/Codex/ClaudeCode/Dsh/Opencode/Memfiles/HostInstr 的响应键集与状态不变。**例外（显式允许）**：`CONTRACT_VERSION` 2→3 会同时改变所有源的 `contract_version` 字段；A19 允许这一处差异，逐字段锁住其余值（`status`/`code`/`results`/`next_offset`/`detail`/`errors`/`warnings`/`diagnostics` 省略），不把"版本号变了"当成 provider 回归。

### 5.8 遮蔽回归用例（必须写）

1. 正常提交 + ref 不变 → `ok:true`，无 `diagnostics`（Hermes 读回仍有 `detail.carrier`，身份 `verified`/Unix `unknown`）；
2. ref 过期 + 无载体异常 → `REF_STALE`，exit 5，`diagnostics` 省略；`detail.carrier.identity` 正常；
3. 载体替换 + ref 也过期（已取到行）→ primary `SIDE_EFFECT_VIOLATION`，secondary `REF_STALE`，exit 2；
4. 载体替换 + DB 损坏（`NOTADB`）→ primary `SIDE_EFFECT_VIOLATION`，secondary `DB_CORRUPT`，exit 2；
5. DB 锁 + 无载体异常 → `DB_LOCKED`，exit 2，消息是原始 SQLite 文本；
6. 查询失败（DB 损坏）+ 载体替换 → primary `SIDE_EFFECT_VIOLATION`，secondary 含 `DB_CORRUPT` 与原始文本，`segments:[]`；
7. 只在窗口内写日志/心跳 → 无 error，exit 0；
8. 查询失败 + ref 无法评估 → 无 `REF_*` 码，且响应中不存在任何"fresh/verified"字段。

---

## 6. strict_snapshot 交互

### 6.1 原则

- strict snapshot 的目的是"读一个不动的副本"，不是"读不到就退回活库"。
- 对 SQLite，**逐文件复制不构成一致视图**；正确做法是让 SQLite 自己给出页级一致副本（备份 API），或者明确拒绝。
- 任何回退都必须显式标注，且不得宣称一致。

### 6.2 D1（本期）：Hermes 明确不支持 strict snapshot

**两个拒绝点（顺序是契约的一部分）**：

1. **搜索**：`run_source_inner` 内、`effective_mode`（`search.rs:966`）**之前**，与 Memfiles/HostInstr 的 strict 分支同处返回：
   - `detail.reason = "strict_snapshot_unsupported_for_hermes_db"`
   - `detail.strict_snapshot = "unsupported"`
   - `status=unavailable`、`code=DB_UNAVAILABLE`
   - **理由**：`effective_mode` 会调 `fulltext::index_ready` → `open_for_query`，那会打开缓存；exact/hybrid 分支里的 `source_health` 也会打开活库。必须先拒绝，才能保证"不打开任何 Hermes 载体或缓存"。`scan_source` 的 strict 分支（`search.rs:1518`）对 Hermes 变为不可达，只留 `debug_assert!`。
2. **读回**：**先做 ref 结构校验，再拒绝，再 `StrictSnapshot::create`**。当前顺序是反的（`read.rs:439` 先复制，`read_hermes` 里才校验 ref，`read.rs:1522-1555`），必须先抽出 `hermes::validate_read_request(source, &reference)` 并在 `memory_read_with` 里调用，`read_hermes` 内保留同一次调用（幂等，防御性）。**顺序细化**：通用 ref 结构校验（`source_id`/`root_sha256`/locator 存在性）在前；Hermes 专属 locator 形状校验只在**非** `archive_fallback` 分支生效，避免把 archive-fallback ref 提前判成 `REF_LOCATOR_MISSING`。
   - **行为变更**：strict + hermes + 坏 ref，以前报 `DB_UNAVAILABLE`（复制失败）或复制成功后报 ref 错；现在先报 P0 ref 错（exit 5）。A10 锁住。
   - **archive-fallback 先行裁决保留**：`read.rs:333-351` 在通用 ref 结构校验之后、Hermes D1 之前检查 `reference.locator.archive_fallback.is_some()`。该分支对 strict 返回 `DB_UNAVAILABLE`（`fallback_unsupported_strict_snapshot`），不打开活库；它不是 Hermes 活库 ref，D1 不应吞掉它。A10e 另加断言：archive-fallback + strict 仍走该分支，错误文本是 `fallback_unsupported_strict_snapshot`，不是 `strict_snapshot_unsupported_for_hermes_db`。
3. **strict 下的 exact/hybrid 缓存命中被主动取消（兼容性变更，必须记录）**：HEAD 的 strict 搜索在 `effective_mode` 之后仍可能进入 exact/hybrid 并返回缓存命中（`search.rs:968-972` 的 `source_health` 通过后，`1015`/`1050` 的 `Hits` 直接返回）；D1 把拒绝点前移到 `effective_mode` 之前，所以 strict + Hermes 的 **缓存命中不再返回**，统一 `DB_UNAVAILABLE`/`unavailable`。这是有意取消，不是回归；A10b 锁住"无 `detail.exact`/`detail.hybrid` 回退块 + 缓存 mtime 不变"。
4. 不复制、不打开活库、不返回数据。
5. 理由补充：当前 `STRICT_SNAPSHOT_MAX_ENTRIES = 200_000`，Hermes home 约 43 万条目，本来就会失败；与其"失败后可能回退"，不如显式拒绝。

### 6.3 D2（后续可选）：SQLite 备份 API 取得一致视图

如果治理要求 Hermes 支持 strict snapshot：

1. `resolve_carrier` → `open_carrier`（活库）；
2. `BEGIN DEFERRED` 建立读快照；
3. 用 `rusqlite::backup::Backup` 把主库备份到临时文件（备份 API 读的是同一连接/快照，包含 WAL 中已提交的页）；
4. 可选 `PRAGMA quick_check`（成本高，默认跳过）；
5. 关闭源连接，打开备份文件（READ_ONLY）；
6. 后续查询全部走备份；ref/`root_sha256` 仍用配置原文；
7. 备份失败、源库在备份期间身份变化、备份文件超限 → **报错**，不退回活库。

输出：`detail.strict_snapshot = "backup"`、`detail.copy_bytes`、`detail.copy_ms`；`side_effects[]` 只记录 SQLite 辅助文件（如 `-shm`）的 C-level 变化，不记录备份文件（它在临时目录，是派生工件）。

### 6.4 显式回退（仅当政策允许）

如果必须支持"备份失败也读"，只能是：

- `detail.strict_snapshot = "fallback_live"`；
- `detail.carrier.signals[]` 增加 `{class:"identity", code:"STRICT_SNAPSHOT_FALLBACK", blocking:false}`；
- 不得在 `detail` 里声称 `snapshot`/`consistent`；
- 默认关闭；开启需要配置项与验收用例。

**禁止**：`remap_configured(...).unwrap_or_else(|| source.db.clone().unwrap_or_default())` 这种静默回退（`hermes.rs:60-62`）。D 的实现里，`open_carrier` 不接受"映射失败就用活库"的分支。

### 6.5 与搜索/读回/source_health 现有分支的关系

- 搜索：`search.rs:1413-1424` 的非 strict 分支对 Hermes 仍会把 `observe_root=true` 传给 `dispatch`；D 固定 `false`（§7.1）。strict 在 `effective_mode` 之前拒绝（§6.2），因此 **strict + exact/hybrid 的缓存命中被取消**（兼容性变更，A10b）。
- 读回：`read.rs:459-472` 把 Hermes 加入"不开整树窗口"名单；`read.rs:439-454` 的 `StrictSnapshot::create` 对 Hermes 不可达。ref 结构校验前移到复制之前；archive-fallback 分支保留其先行裁决（§6.2）。
- `source_health`：strict 模式下不会走到（已被 D1 拒绝）；非 strict 下用 `resolve_carrier(source, Path::new(&source.root))`，与扫描/读回同一个 `read_root`，并返回带证据的 `CarrierHealth`（§7.2）。

---

## 7. 不再做的、保留的、`index:false` 与共享调用方

### 7.1 整树窗口

| 源类型 | 默认行为 | 说明 |
|---|---|---|
| KB / Device / Docs | 保留整树窗口 | 静态根，现有强不变式与测试（`tests/recall_kb_device.rs:456-505`）不变 |
| Hermes | **默认关闭整树窗口** | 改为载体级观测（§3）；`search_at` 的 `observe_root` 对 Hermes 传 `false`，`read.rs:459-472` 把 Hermes 加入排除名单 |
| Codex / ClaudeCode / Dsh / Memfiles / HostInstr | 维持现有排除 | 活 append 文件/共享配置目录，不整树观测 |

**可选诊断开关**：`sources[].diagnostics.observe_root: bool`（默认 `false`），或 CLI `--observe-root`。开启后：

- 仍对 `source.root` 做前后 stat，产出 C-level `side_effects[]`；
- **不改变错误优先级**：整树 diff 不得盖掉 DB/ref 错误；整树违规与载体违规分开记，primary 仍按 §5.2；实现上整树违规**不进 `violations`**，改为 `detail.carrier.signals[]`（`class:"structural"`, `blocking:true`）以免触发 §3.4 描述的强制改写；
- 文档明确"诊断用途，不是一致性保证"；性能提示（43 万文件 ×2）；
- 只允许显式开启，不允许默认继承。

### 7.2 `index:false`、缓存与观测（修正 v1 表）

v1 的表有两处事实错误，v2/v3 改正：

1. `index:false` 只跳过**刷新**，**已有可读缓存仍可能被查询**：`effective_mode`（`search.rs:1191-1235`）与 `fulltext::index_ready`（`fulltext/mod.rs:1271-1273`）都不看 `source.index`；`tests/recall_hermes.rs:272-331` 已经证明"opt-out 保留缓存"。
2. `source_health` 在成功时返回 `None`（`hermes.rs:138`），且只 `prepare` 两条固定投影（`hermes.rs:129-137`）：它既带不出任何验证证据（没有 detail、没有身份），也证明不了"这份缓存来自当前主库"。

修正后的表：

| 配置/模式 | 读什么 | 载体观测 | 本轮能否阻断"替换前的缓存" |
|---|---|---|---|
| `index:false` + auto，无缓存 | 活 DB（sessions/messages 扫描） | 载体身份 + 事务 + 并发信号 | 是（扫描路径） |
| `index:false` + auto，**有缓存** | FTS/向量缓存（hybrid） | 活库健康检查（`source_health`） | **否**（见下） |
| `index:true` + auto，有缓存 | 缓存（hybrid） | 同上 | **否** |
| `index:false`/`index:true` + exact，有缓存 | 缓存（exact） | 同上 | **否** |
| exact/hybrid 回退到扫描 | 活 DB | 完整载体观测 | 是（扫描路径） |
| 读回 | 活 DB | 完整载体观测 + 事务 | 是 |

**本期选①（写入契约）**：缓存命中的检索只提供**活库健康检查**（打开活库、验 schema、做 O1/O2/O3 身份采样），`detail.carrier.identity` 只描述活库；同时 `detail.carrier.cache = "unverified"`，**明确不承诺**该次命中来自"当前主库"。替换阻断承诺**只适用于实际扫描与读回**。

- **非 strict 的 exact/hybrid 继续返回健康缓存命中**（这是既有能力，D 不取消）：`search.rs:968-972` 的 `source_health` 通过后，`1015`（exact `Hits`）与 `1050`（hybrid `Hits`）两个早退点都必须附**体检证据**：`detail.carrier.identity`（活库 O1/O2/O3 的可用部分）+ `detail.carrier.cache="unverified"` + `detail.carrier.health="ok"`。不得只返回命中而无 evidence。
- **strict 的 exact/hybrid 不返回缓存命中**：D1 在 `effective_mode` 前拒绝（§6.2），这两个 `Hits` 分支在 strict 下不可达。这是对 HEAD 行为的主动取消，列入 §0.4 与 §9.1 的兼容性变更。
- 旧缓存行为：健康检查失败（替换/缺失/损坏/锁定）→ 该源仍按 §3.5 返回失败、不返回缓存命中（保持 `tests/recall_hermes.rs:1110-1138` 语义）；健康检查成功但缓存来自"被替换前的库" → 本轮检测不到，记为接受风险（§9.1）。
- 选②（要求缓存也阻断）需要"可校验的索引来源身份"（索引里存主库 File ID/卷序列 + 构建代）或每次命中前做活库复核并比对时间线；那是独立的索引格式变更，不在本期。

**结论**：`index` 不是观测开关；`index:false` 不等于必须开整树窗口；`index:true` 也不等于"可以不做载体校验"。

### 7.3 共享调用方：`open_db`、索引构建、`memory_recent`

`open_db` 还有一个真实共享调用方；`memory_recent` 不是它的调用方：

| 调用方 | 现状 | 本期决定 |
|---|---|---|
| `fulltext/build.rs:4245-4258` | **直接调用 `open_db(source, &.source.root)`**，共享 loader 与错误映射 | **保留兼容入口**（改名 `open_db_legacy`，行为不变）。索引构建是后台任务、不返回给调用方、不开观测；迁移到 `resolve_carrier` 需要处理"构建期间身份变化"的失败语义，留到 D-6 |
| `recent.rs:2561-2593` | **自己重做 `remap_configured` + `is_file` + `Connection::open_with_flags`**，不调用 `open_db`；只共享 `hermes::db_error_code` | 保留自己的打开路径；**只接收新的错误映射**，不做载体观测 |

**`DB_CORRUPT` 进入 recent 契约：是，且列为契约变更。** 理由：

- recent 只共享 `db_error_code`，不共享打开路径；若为"隔离"而拆一份映射，会让"同一个损坏库在 search 里是 CORRUPT、在 recent 里是 UNAVAILABLE"，比契约变化更难解释；
- 损坏库报 `unavailable` 本身就在 recent 的既有语义内（`Collected::unavailable`），只是 `code` 更精确；
- **契约变更清单（按读取阶段分开，写死）**：

| 阶段 | HEAD 行为 | D 之后 | 输出 / 已有结果 |
|---|---|---|---|
| **初始读取损坏**（`Connection::open` / `load_sessions` 返回 `SQLITE_CORRUPT`/`SQLITE_NOTADB`） | `hermes_db_failure` → `Collected::unavailable`，code 由 `db_error_code` 给出（HEAD 为 `DB_UNAVAILABLE`） | `code=DB_CORRUPT`、`status=unavailable`、reason `db_unavailable`（open）或 `db_query_failed`（sessions），message 保留原始 SQLite 文本 | **整个源不可用**：不返回任何 session，`errors[]` 一条；`isError=false`（§5.4 矩阵） |
| **尾部读取损坏**（逐会话 `load_messages` 返回 `SQLITE_CORRUPT`/`SQLITE_NOTADB`） | `db_error_code != DB_LOCKED` → `unreadable += 1`，追加 `RECORD_SKIPPED` warning，`continue` 下一个会话 | **保持 HEAD 结构，不升级为源失败**：该会话跳过，`unreadable` 计数；结束时 `status=partial`、`code=RECORD_SKIPPED`、message `hermes messages could not be read (unreadable=N)` | **已收集的会话与 tail 全部保留**，继续读取其余会话；`errors[]` 一条 `RECORD_SKIPPED`；`isError=false` |
| **尾部读取被锁**（`load_messages` 返回 `SQLITE_LOCKED`/`BUSY`） | 立即 `hermes_db_failure` 源级失败 | `code=DB_LOCKED`、`status=degraded`；已收集结果**丢弃**（沿用 HEAD 的源级失败语义） | `errors[]` 为空（`degraded` 不在 `INCOMPLETE_STATUSES`）；`isError=false` |

  两种损坏的关键差别：**初始**读不到 session 列表 → 无法继续，整源 `unavailable`；**尾部**只坏某个会话的消息 → 该会话跳过、其它会话继续、`partial`，且**不把已取到的结果丢掉**。recent 只共享错误映射、不改打开路径；不要在尾部把 `DB_CORRUPT` 提升为源失败，否则会把"部分可用"变成"全不可用"。
- 验收必须走**实际 recent 入口**（`memory_recent`，不是构造 `Collected`）：A8c 用初始损坏库断言整源 `DB_CORRUPT`/`unavailable` 且无 sessions；A8d 用"会话表完好、某会话 messages 页损坏"的夹具断言其余会话仍在、`partial`/`RECORD_SKIPPED`、`isError=false`。
- 若治理要求 recent 完全冻结，则拆分映射（`db_error_code_search` / `db_error_code_recent`），列为 §11 待定；默认按"共享映射"实现。

**recent 不做载体观测**：它不开整树窗口、不做身份校验、不返回 `detail.carrier`；本期它**不提供**替换阻断承诺（与 v1 §7.3 一致）。

### 7.4 本期不做

- 不改 `memory_recent` 的打开路径与观测语义（只接收新错误码）；
- 不改索引构建的打开路径；
- 不改 KB/device/docs 的观测语义；
- 不引入持久化观测状态、不改索引格式、不做数据迁移；
- 不新增 `immutable=1` 或 URI 打开方式；
- 不做自动重试。

---

## 8. 验收矩阵（v5 修订）

> 约定：`S` = `memory_search --sources hermes`；`R` = `memory_read`（hermes ref）；`X` = 退出码；"阻断"指调用方不应把结果当作可信数据使用。所有用例使用合成库/副本；真实 Hermes 只读观测，不写入、不 checkpoint、不删除。

### 8.0 测试接缝（先落地，否则 A3/A4/A15c 不可确定性复现）

接缝全部藏在 `#[cfg(feature = "test-hooks")]` 后面，发布构建不存在、也不读环境变量：

| 接缝 | 触发点 | 用途 |
|---|---|---|
| `before_open_hook` | `resolve_carrier` 返回后、`open_carrier` 之前 | 在 O1 与 O2 之间注入改指（A15c：→ 损坏目标 B） |
| `after_snapshot_hook` | `load_sessions` 首次 step 之后 | 证明"读者快照已建立"再放行写者/checkpoint（A2b/A3） |
| `mid_query_hook` | **业务阶段**：`load_sessions` 首次 step 之后、目标 message 行尚未取到；**不要求 O2 已采到**（Unix 没有 O2，必须也能触发） | 同一次真实调用内改指/移除入口（A4/A4b/A5/A9a）；平台有 O2 时顺便记录 `o2` |
| `business_row_capture` | 业务 statement 返回目标行、内容裁决之前 | 记录"由业务语句实际取到、且裁决前确实可返回"的行标识/标记（A4/A4b/A15b）；**替代在钩子里另跑 `SELECT a_marker`** |
| `after_tx_release_hook` | `end_read_tx` 返回、连接尚未 close 时（`observe_after`/O3 之前） | 记录 `is_autocommit`；A2b 在此停循环并做最后一次 checkpoint；A15c 在此把配置入口改指到 C 供 O3 观察；A2/A14 另从另一连接验证 `wal_checkpoint(TRUNCATE)==0`，A17 不逐次 checkpoint；释放未确认时同样触发，此时记录到的 `is_autocommit==false` 就是 A17b 的直接证据 |
| `identity_inject` | 身份查询函数 | 注入 `identity_unsupported`/`ACCESS_DENIED`（A16） |
| `root_probe_inject` | root 最终路径解析 | 注入 `carrier_root_unverifiable`（A16b） |
| `count_seams` | Hermes 活库 `Connection::open`、普通句柄数据库探测、缓存打开、`StrictSnapshot::create` 入口 | 计数/一触即失败，断言"零次调用"（A9b/A9c/A10）；计数器按路径命名（`hermes_sqlite_open`/`db_probe_open`/`cache_open`/`copy`），archive 读取不计入 |
| `progress_cancel_seam` | `progress_handler` 回调 | 强制返回非 0，直接命中取消映射（A14c-1）；**不代替**自然到期用例（A14c-2） |
| `progress_checkpoint_log` | `progress_handler` 每次回调 + 每次 `budget.pre_next()`（只读记录，不改变返回值/判定） | 记录 `{statement_id, seq, source, elapsed_ms, returned}`，`source` 区分 `progress`/`pre_next`；A14c-2/A17 用它定位**同一业务语句的 `progress` 子序列中首个到期检查点**并断言该次 `returned != 0`（§4.3）。发布构建不存在；不得据此改变控制流 |
| `tx_release_fail_seam` | `end_read_tx` 内、`COMMIT` 之前 | 让 ③/④ 无法恢复 autocommit，确定性构造"释放未确认"（A17b）：跳过 `COMMIT`/`ROLLBACK` 使 `is_autocommit()==false` 保持到 close |
| `o3_probe_capture` | O3 探测返回后、身份裁决之前 | 记录 O3 **是否执行**及其采样结果（A17b 断言"释放未确认时 O3 仍执行"、A4/A9a 断言 O3 观测到 B/C） |
| `statement_error_inject` | 按语句名（`sessions`/`messages`）注入指定 `rusqlite::Error` | 在**实际 recent/search 入口**内构造"只有尾部 messages 损坏"的确定性夹具（A8d） |
| `notadb_target` | 受控目标文件内容 | 让真实 SQLite 打开后返回 `SQLITE_NOTADB`（A15c） |

接缝只影响"何时/注入什么"，不改变被测控制流；每个用例结束后必须关闭接缝，避免互相污染（单进程并发跑测试时用 `serial_test` 或独立可执行）。`count_seams` 的断言值是**调用次数**，不是日志文本。

### 8.1 观测范围与身份（R1）

| # | 用例 | 构造 | 期望 | 断言（证据） |
|---|---|---|---|---|
| A1 | 无关日志/心跳变化 | 写线程每 5 ms 追加 `logs/agent.log` 与 `state/gateway.heartbeat`，与 S 并发；记录搜索起止 `t0/t1` | `status=ok`，无 `errors[]`，`X=0`，不阻断 | **屏障**：至少一个日志文件的 mtime ∈ `[t0,t1]`；`side_effects` 不含这两个路径；**Windows**：`detail.carrier.identity="verified"`、`signals` 无 `blocking:true` |
| A1u | Unix 出口的 `unknown` 落点（五出口） | 同一 Unix 合成库，依次跑：①活库搜索（legacy）②有效 ref 读回③健康检查④非 strict exact 缓存命中（先 `index:true` 建缓存，再以 exact 查询）⑤`identity_strict:true` 的搜索与读回 | ①–④`status=ok`/`ok:true`、`X=0`，响应中**实际存在** `detail.carrier.identity="unknown"` 与 `signals[]` 的 `carrier_identity_unverified_unix`；⑤`DB_UNAVAILABLE`/`unavailable`（读回 exit 2、搜索 exit 4），reason 仍为 `carrier_identity_unverified_unix` | 五个出口分别断言字段路径：搜索 `source_status[].detail.carrier`、读回**顶层** `detail.carrier`、健康检查 `detail.carrier`、缓存命中 `detail.carrier`（另含 `cache="unverified"`、`health="ok"`）；全响应断言**不出现** `"verified"`；①–④无 `blocking:true` |
| A4 | 主库被替换（Windows，同一次真实调用） | 两个**独立**合成库：A=`root/payload_a/state.db`、B=`root/payload_b/state.db`，各含唯一标记 `a_marker`/`b_marker`；写连接保持存活、`PRAGMA wal_autocheckpoint=0`，写入后 `-wal` 非零且读快照实际依赖其中的帧；配置 db 全程为 `root/current.db/state.db`（`resolved_db` 保留 junction 组件），`current.db` junction→`payload_a`。`mid_query_hook`（**业务阶段**，不要求 O2）只做 `rmdir current.db` + `mklink /J current.db payload_b`，**不另跑 `SELECT a_marker`**；业务 statement 继续取目标行，由 `business_row_capture` 记录 | S：`SIDE_EFFECT_VIOLATION`、`identity="replaced"`、该源命中=0；R：`ok:false`、`segments:[]`、`X=2`；阻断 | **证据来自业务语句**：`business_row_capture` 必须记录到 `a_marker`（同一次调用、改指后由业务 statements 取到、且在身份裁决之前确实可返回）；随后断言最终响应仍被清空（S 命中 0 / R `segments:[]`），证明"取到了行也不返回不可信载体"；O1=A、O2=A、O3=B；另开只读连接 `payload_a/state.db` 仍读到 `a_marker`（旧规范路径对照）；`-shm` 只作辅助证据，不参与身份判定；`side_effects[].target` 是 root-relative |
| A4b | 主库被替换（Unix 对照，独立目录合成库） | Unix 上两个独立目录各建库：`root/uniq_a/state.db`、`root/uniq_b/state.db`（不同目录，避免共享 journal）；A 先 `wal_checkpoint(TRUNCATE)` 再 `cp`（或 `VACUUM INTO`）到 `root/state.db`，O1 取 A 的 `(st_dev,st_ino)`；`mid_query_hook` 在**业务阶段**（sessions 首次 step 之后、目标 message 行尚未取到；Unix 无 O2，钩子不得要求 O2）执行 `rename(root/state.db → root/state.db.old)` + `rename(root/uniq_b/state.db → root/state.db)`；业务 statement 继续，由 `business_row_capture` 记录 | 同 A4：`replaced`、命中清空、`X=2` | 证据同样来自 `business_row_capture` 取到的 A 标记行（不是钩子里的额外 SELECT）；只由 O1↔O3 判 `replaced`（**不声称 `Bound`/`verified`**）；`count_seams.db_probe_open==0`（未用普通句柄探测）；`-shm` 仅辅助 |
| A5 | 主库被删除 | 同 A4 到 `mid_query_hook`（业务阶段，由 `business_row_capture` 记录 A 行），然后只 `rmdir current.db`（不重建），业务 statement 继续 | `identity="missing"`；S 命中清空 / R 失败 | `expected` 保留 O1 身份；O1=A、O2=A、O3=`Absent`；`observed.state="absent"`；业务语句已取到 A 标记行但输出被清空；B 库保持独立、未被打开 |
| A9a | 配置入口改指（不替换文件） | 同 A4 的 junction 夹具，A/B 都是有效库；`mid_query_hook` 只重指向 `current.db`→`payload_b`，不改任何 `.db` 文件 | `identity="replaced"`（O1=A、O2=A、O3=B） | **证明 O3 从配置入口重走解析**：加对照组"只重查 O1 的旧解析结果 `payload_a/state.db`"，该对照必须判"一致"（漏报）；`after_sampling=="released"` |
| A9b | 最终目标越界 | `root/state.db` 是指向 `outside/payload.db` 的**文件符号链接**；环境不允许创建符号链接时，用"`root/current.db` 目录 junction → `outside/`，配置 db 为 `root/current.db/payload.db`"覆盖，需开发者模式/管理员，否则 skip 并记录 | `DB_UNAVAILABLE` / `carrier_outside_root`，**不打开 SQLite** | `count_seams.hermes_sqlite_open==0`、`cache_open==0`、`copy==0`；`outside/payload.db-shm` 不存在；`detail.reason=carrier_outside_root`；证明探测句柄跟随了最终组件（不是 reparse point 本身） |
| A9c | 辅助文件 reparse（打开前拒绝） | 主库正常；`state.db-wal` 用符号链接指向 root 外文件（`symlink_file`，需开发者模式/管理员）。环境不允许时 skip 并记录，另用"`state.db-wal` 是目录"覆盖非普通文件分支 | 符号链接：`aux_outside_root`，**不打开 SQLite**；目录：`aux_not_a_file`（解析错误，不打开 SQLite） | `count_seams.hermes_sqlite_open==0`/`cache_open==0`/`copy==0`；不跟随链接（`symlink_metadata`）；`detail.carrier.aux[].state="outside_root"`；主库内容不返回 |
| A16 | 身份能力不可用 vs root 边界不可验证 | 三个子用例：①`identity_inject` 注入 `ERROR_NOT_SUPPORTED`（FileIdInfo 不支持）②注入 root 最终路径解析失败（包含关系无法证明）③O2 注入 `identity_unsupported`，同时 `mid_query_hook` 把入口改指到 B | ①`identity="unknown"` + 非阻断，`X=0`；`identity_strict` → `DB_UNAVAILABLE`/`X=4` ②`DB_UNAVAILABLE` + `carrier_root_unverifiable`，`X=4`，`hermes_sqlite_open==0` ③`replaced`（O1=A、O3=B），**不是** `unknown` | ①不得写 `verified`；②与①原因码分开，且不打开 SQLite；③证明 O2 缺失只降低证据强度、不豁免 O1/O3 的异常 |

### 8.2 一致性与并发（R2）

| # | 用例 | 构造 | 期望 | 断言 |
|---|---|---|---|---|
| A2a | **事务期间 checkpoint 尝试**（确定性，SQLite 语义对照） | 所有连接 `PRAGMA wal_autocheckpoint=0`；写连接保持存活，先写入足够帧使 `-wal` 非零且读快照实际依赖这些帧（读者能查到未 checkpoint 的行）；对照连接 `BEGIN; SELECT ...` 持读快照；第三连接 `PRAGMA wal_checkpoint(TRUNCATE)` | checkpoint 返回三列 `(busy=1, log=N, checkpointed=P)` 且 `-wal` 未截断；释放读事务后再 `TRUNCATE` 返回 `(0, log, log)` 且 `-wal` 变为 0 | 记录**三列结果**（P 的实际值，不预设大小关系）与两次 `-wal` 字节；证明"读快照依赖 WAL 帧"这一前提成立；无其它竞争者 |
| A2b | **AM 读取期间 checkpoint 尝试** | 20,000 行夹具（远低于 `rows_cap`，总字节低于默认 `max_bytes`；测试显式设 `max_elapsed_ms_per_source=60000`，避免 `after_snapshot_hook` 阻塞被算成超时）；写连接活、autocheckpoint 关闭、`-wal` 非零且读快照实际依赖其中的帧；`S` 启动后用 `after_snapshot_hook` 确认快照已建立，再由另一线程循环 `wal_checkpoint(TRUNCATE)`；`after_tx_release_hook` 内**先置停循环标志并 join 循环线程**，**同一次调用内**再执行最后一次 `TRUNCATE`，然后才让调用返回 | `S` 结果完整且同一快照；至少一次后台 checkpoint 返回 `busy=1`；事务释放后、读连接关闭前最后一次 `TRUNCATE` 返回 0 | 记录每次三列结果；**最后一次 checkpoint 在释放钩子内、调用返回之前完成**（断言钩子返回时 `is_autocommit==true` 且 `TRUNCATE==0`）；停循环在 checkpoint 之前，避免并发 `TRUNCATE` 互抢；`writer_activity` 与实际提交一致；无 `SIDE_EFFECT_VIOLATION`；`-wal` 在读者结束后可回收 |
| A2c | **旧读者快照** | A2a 的持读连接在 checkpoint 之后继续 `SELECT` | 仍看到 checkpoint 之前的数据（旧快照） | 行数/标记值等于持快照时刻的值；不因 checkpoint 成功而改变 |
| A3 | 并发提交期间搜索 | 写连接保持存活、autocheckpoint 关闭、预置非零且读快照实际依赖的 WAL 帧；写者在**一个事务里**插入 session+message，提交后置屏障标志；①读者用 `after_snapshot_hook` 在**快照建立后**阻塞，写者提交并置标志后才放行；②读者在屏障已置位后启动 | ①看不到该对（session 与 message 都不出现）；②两者都出现 | ①：读者侧屏障 + 写者提交屏障，**`data_version(v0) != data_version(v1)` 断言放在这一次跨越写者提交的请求上**（v1 在 `COMMIT` 之后、同连接采样）；②：只验证新快照看到两行（session 与 message），**不断言 `data_version` 变化**（后启动的请求没有"提交前"的 v0，§3.3/§4.6）；无"有 session 无 message"或反之；**不检查 `commits>0`** |
| A17 | 并发压力 | 100 次 `S`/`R` 与写者、checkpoint 并发；所有连接 `wal_autocheckpoint=0`，先预置非零且读快照实际依赖的 WAL 帧；**其中至少 20 次使用 A14c-2 的受控长 SQL 夹具**（`max_elapsed_ms_per_source=4s`，强制走 `progress` 取消路径），其余用常规 20,000 行夹具；每次调用在 `after_tx_release_hook` 里（连接仍开）只读 `conn.is_autocommit()`；`progress_checkpoint_log` 记录每次调用的检查点四元组；全部调用结束后、无读事务时执行一次 `wal_checkpoint(TRUNCATE)` | 0 次身份误报、0 次撕裂、0 次锁泄漏；`expiry_observed >= 20` | **逐次**记录三项，三者分开断言：①`is_autocommit==true`（释放确认）；②对每个 `expiry_observed` 的调用，以**单条业务语句**为单位，在同一 `statement_id` 的 `source=="progress"` 子序列中取首个 `elapsed_ms >= deadline` 的元素，断言其 `returned != 0`（该次回调即请求取消）且其前一个 `progress` 元素 `returned == 0`；`expiry_observed < 20` ⇒ **用例失败**（不许用 `no_expiry` 把断言稀释到零）；③持锁时长的 p50/p95 只作**汇总观察**，不作为生产上界断言（§4.3）；WAL 可回收性在并发阶段静默后一次性断言 `TRUNCATE==0`（不逐次断言，避免其它并发读者仍持快照导致 `busy=1`） |
| A17b | **释放未确认（从实际调用入口构造，唯一主码）** | 三个子用例，全部走真实 `S`/`R` 入口 + `tx_release_fail_seam`（`end_read_tx` 内不恢复 autocommit）：**b-1** 正常库、无替换、无其它 DB 错误；**b-2** 同一夹具上再叠加已有 `DB_LOCKED`（另一连接持锁使首个业务查询返回 `SQLITE_LOCKED`）；**b-3** 在 b-2 基础上，`after_tx_release_hook` 内把配置入口改指到 B（有效库，标记 `b_marker`），供 O3 观测 | b-1：主码 `DB_UNAVAILABLE` + `detail.reason="tx_not_released"`，`identity="unknown"`，读回 `ok:false`/`X=2`/`segments:[]` 且 `diagnostics[]` **不含**该主信号，搜索 `status=unavailable`/命中清空；b-2：与 b-1 **同一主码**（`DB_UNAVAILABLE` + `detail.reason="tx_not_released"`，读回 `diagnostics[]` 同样**不含**该主信号；`DB_LOCKED` 进 secondary 诊断，不顶掉 `tx_not_released`）；b-3：主码 `SIDE_EFFECT_VIOLATION`（P1 胜出），此时 `tx_not_released` 与 `DB_LOCKED` 一并进 secondary（读回落 `diagnostics[]`） | 逐子例断言：①`after_sampling=="in_transaction"`（读回在顶层 `detail.carrier`，搜索在 `source_status[].detail.carrier`）；②**`tx_not_released` 的落点按 primary/secondary 分开**：b-1/b-2 它是 primary ⇒ 读回在顶层 `code`+`detail.carrier.signals[]`、**`diagnostics[]` 中不含该主信号**，搜索在 `code`+`errors[]` 一条+`signals[]`；b-3 它是 secondary ⇒ 读回在 `diagnostics[]`+`signals[]`、搜索仅在 `signals[]`（`errors[]` 仍是主码 `SIDE_EFFECT_VIOLATION` 那一条）；③最终 `status`/`code`/`X` 与期望列逐字段相等；④**结果清空**：读回 `segments:[]`、搜索该源 `results==0`；⑤**O3 是否执行**：`o3_probe_capture.ran == true`（三个子例都执行），b-3 另断言捕获到 `b_marker` 的身份；⑥b-1/b-2 的 `identity` **不得**为 `"verified"`（§4.2）；⑦b-2 的 `DB_LOCKED`（次级诊断）与 b-3 的 `DB_LOCKED`、`tx_not_released`（均为 secondary）原始文本仍在 `signals[]`/`diagnostics[]`，不因主码不同而丢弃 |

### 8.3 错误优先级与内容校验（R3/R5）

| # | 用例 | 构造 | 期望 | 断言 |
|---|---|---|---|---|
| A6 | `REF_STALE`（哈希分支） | 先写入消息并建真实 ref（`memory_read` 成功，记录 `TextRange` 与 `range_sha256`）；再把 content 替换为**UTF-8 字节长度相同、换行布局相同、末尾换行一致**的新文本，且保持投影资格（`active=1`、`role IN ('user','assistant')`、`content != ''`）；提交 | `REF_STALE`，`X=5`，不返回旧文本 | 新 `TextRange` 与旧 ref **相等**；旧 `range_sha256` 与新内容哈希不同（命中哈希分支，不是长度分支）；`diagnostics` 省略 |
| A7 | DB 被锁（单源 + 健康对照的分页） | 两个源：hermes 用 `journal_mode=DELETE` + 另一连接 `BEGIN EXCLUSIVE` 锁住（WAL 下该构造不必然阻断，只作负例记录）；另一健康源（如 docs）提供 ≥2 条命中，请求 `limit=1,offset=0`。先只查健康源（对照），再加入锁住的 hermes 源 | 对照：`next_offset` 为 `Some`；加入锁源后：hermes `degraded`/`DB_LOCKED`、`next_offset=null`；R `ok:false`/`X=2` | 原始 `database is locked` 文本；`detail.carrier.signals` 含 `DB_LOCKED`；**分开断言**：`errors[]` 为空、`search isError=false`；`sources_incomplete` 不含 hermes；`next_offset` 由 `all_healthy`（`search.rs:818-826`）独立置空，**不是**因为 `degraded` 进了 `INCOMPLETE_STATUSES` |
| A8a | DB 损坏（非 SQLite 内容） | 写入确定字节 `b"not a database"` | `DB_CORRUPT` | 不是 `DB_UNAVAILABLE`、不是违规；`X=4`（无命中） |
| A8b | DB 截断 | 保留头部 512 B 后截断 | `DB_CORRUPT` 或 `DB_UNAVAILABLE`（`SQLITE_NOTADB`/`SQLITE_CORRUPT` 族） | 记录实际 rc；不得映射为 `SIDE_EFFECT_VIOLATION` |
| A8c | recent：初始读取损坏 | 实际 `memory_recent` 入口；`state.db` 内容为 `b"not a database"`（或首条 sessions 查询即返回 `SQLITE_NOTADB`） | 整源不可用：`code=DB_CORRUPT`、`status=unavailable`、无任何 session | `errors[]` 一条 `DB_CORRUPT`；`isError=false`；message 保留原始 SQLite 文本；不返回部分结果（此时也没有可保留的结果） |
| A8d | recent：尾部读取损坏 | 实际 `memory_recent` 入口；会话表完好，`statement_error_inject("messages")` 让某一会话的 `load_messages` 返回 `SQLITE_CORRUPT`（确定性夹具，不破坏 sessions 页） | 该会话跳过，其余会话与 tail 保留；结束时 `status=partial`、`code=RECORD_SKIPPED`、message 含 `unreadable=1` | 其余会话**确实出现在结果里**；`errors[]` 一条 `RECORD_SKIPPED`；`isError=false`；**不是**整源 `DB_CORRUPT`/`unavailable`（与 A8c 对照） |
| A15a | 遮蔽单测（排序/去重） | 直接构造 `SignalSet`（身份+DB+REF+index，含同键重复） | primary 按 §5.2 同级顺序；secondary 去重后保留代表 + `suppressed` | 条数、顺序、`sum(suppressed)+len==总数`；`merge` 不丢信号 |
| A15b | **真实入口组合 1（成功取到 A 库行后仍保留 stale secondary）** | 在 A 上写入内容 v1 并建真实 ref/快照；把 A 上该行改写为**等长**（UTF-8 字节数、换行布局、末尾换行一致）且保持投影资格的 v2，提交（使 ref 过期）；然后启动 `R`（此时快照看到 v2，O1/O2 仍是 A）；`mid_query_hook` 把 `current.db` 改指到 B；同一次 `R` 继续在旧连接/旧快照上读 A 的 v2 行，由 `business_row_capture` 记录 | primary `SIDE_EFFECT_VIOLATION`、`X=2`；`diagnostics` 含 `REF_STALE`；`segments=[]` | **`REF_STALE` 必须由实际读回的 A 库行产生**：`business_row_capture` 记录到 A 的行（标记 `a_marker`、内容 v2），`TextRange` 与 ref 相等而 `range_sha256` 与 ref 记录的 v1 哈希不匹配，且该比较发生在身份裁决之前；旧规范路径仍读到 A；**不断言** `diagnostics[]` 内部的身份/REF 排序（身份主码只在顶层 `code`，`diagnostics[]` 只有 secondary） |
| A15c | **真实入口组合 2（稳定打开路径 + 单次实际打开 NOTADB + 独立 O3 观测 C）** | `resolved_db` 是**稳定打开路径**（保留 junction 组件），初始 `root/current.db` → A（有效库）。`before_open_hook`：把 `current.db` 重指向 B（受控损坏目标，内容 `b"not a database"`），SQLite 按同一 `resolved_db` 打开 B；`after_tx_release_hook`（事务已释放、O3 之前）：把**配置入口**独立改指向 C（另一有效库，标记 `c_marker`）。O3 从配置入口重走解析观测 C | **顶层** `code=SIDE_EFFECT_VIOLATION`（身份 O1=A、O2=B）；`diagnostics` 含 `DB_CORRUPT` + 原始 SQLite 文本；`segments:[]` | 分别断言：①`hermes_sqlite_open==1`——真实 SQLite **实际打开一次**（B），不是回退到 A 的第二次打开；②该次打开的真实 `SQLITE_NOTADB` 原样进入 `diagnostics[].message`（`schema_probe` 或首条查询）；③O3 **实际执行**并从配置入口观测到 C（O3=`c_marker` 的 `(volume_serial,file_id)`，不是 B）；④身份主码 `SIDE_EFFECT_VIOLATION` 在**顶层**，`DB_CORRUPT` 只在 secondary；⑤`cache_open==0`、`copy==0`；⑥空 `segments` |
| A20a | 未评估不写成通过 | 查询失败（如 B 为 NOTADB）+ ref 未校验（行未取到） | 无 `REF_*` 码；响应无 "fresh/verified" 字段 | `diagnostics` 只有 DB/身份类码；`ref_freshness` 不出现 |
| A20b | 成功查无目标 → `REF_LOCATOR_MISSING` | 查询成功、投影为空；同事务无投影存在性探测确认 ref 行不存在（被删除或 session 不含该 message） | `REF_LOCATOR_MISSING`（P3 主码），`X=5`；`detail.reason="row_missing"` | 与 A20a 对照：一个是"没评估"，一个是"评估后确认缺失"；存在性探测必须在 `end_read_tx` 之前完成 |
| A20c | 投影过滤为空仍归 `REF_LOCATOR_MISSING` | 投影查询为空，但同事务无投影存在性探测确认 ref 行存在，只是被 `active=0`/`role`/`content=''` 投影过滤 | `REF_LOCATOR_MISSING`（P3 主码），`X=5`；`detail.reason="projection_filtered"` | 与 A20b 的 `row_missing` 区分 reason、不区分主码；与 HEAD 行为一致（`read.rs:1571-1576` 的 "gone or no longer a projected row"）；证明存在性探测只用于 reason，不改变 `REF_LOCATOR_MISSING` 结论 |
| A21 | **MCP `result.isError` 矩阵（必须经线格式）** | 起真实 **`agent-memory mcp` stdio 服务**（与 `tests/recall_cli_mcp.rs` 的 `McpSession` 同形：`tools/call` + JSON-RPC），逐例发送 `{"name":"memory_search" / "memory_read" / "memory_recent","arguments":{…}}` 并**只对序列化后的响应**断言：①单源 hermes `DB_LOCKED` 搜索；②hermes 身份违规搜索；③hermes `DB_CORRUPT` 搜索；④strict D1 `DB_UNAVAILABLE` 搜索；⑤recent 初始 `DB_CORRUPT`（辅助：⑥recent 尾部 `RECORD_SKIPPED`；⑦读回 `ok:false`） | ①`result.isError=false`、`source_status[].code=DB_LOCKED`/`status=degraded`、`errors[]` 空、`pagination.sources_incomplete` 不含该源；②`false`、`code=SIDE_EFFECT_VIOLATION`/`status=error`、`errors[]` 一条 primary、`sources_incomplete` 含该源；③`false`、`code=DB_CORRUPT`/`status=unavailable`、`errors[]` 一条 primary、`sources_incomplete` 含该源；④`false`、`code=DB_UNAVAILABLE`/`status=unavailable` + `detail.reason="strict_snapshot_unsupported_for_hermes_db"`、`errors[]` 一条 primary、`sources_incomplete` 含该源；⑤`false`、recent `code=DB_CORRUPT`/`status=unavailable`、`errors[]` 一条；⑥`false`、`errors[]` 一条 `RECORD_SKIPPED`；⑦`result.isError=true` + `structuredContent.ok=false` | ①**断言对象是 `result.isError`**（不是 `ops::execute` 的 `Executed::is_error`，也不是 `structuredContent.is_error`）：读 `response["result"]["isError"]`，并断言该键**存在**（漏写即失败）；②逐例取上表值，跨例必须出现 `false`/`false`/`false`/`false`/`false`/`false`/`true` 的**不同取值**（写成常量必失败）；③**同响应内的码与状态必须逐例比对**（防止封装把 `DB_CORRUPT` 写成 `DB_UNAVAILABLE`）：`errors[]`/`pagination.sources_incomplete`/`source_status[].code`/`source_status[].status` 从 `result.structuredContent` 读取，并与 `serde_json::from_str(response["result"]["content"][0]["text"])` 的解析结果逐字段相等；④确认 `IS_ERROR_CODES` 仍为 9 项（不把 `DB_*`/`SIDE_EFFECT_VIOLATION`/`RECORD_SKIPPED` 加进去）；⑤证明搜索/recent 不能只凭 `isError` 判断失败，读回可以 |

### 8.4 strict、索引与预算（R4/R5）

| # | 用例 | 构造 | 期望 | 断言 |
|---|---|---|---|---|
| A10a | strict + legacy | `--strict-snapshot` + `mode=legacy` | `DB_UNAVAILABLE`/`strict_snapshot_unsupported_for_hermes_db`，`X=4` | **D1 在打开之前**：`count_seams.hermes_sqlite_open==0`、`cache_open==0`、`copy==0`；把库 ACL 设成拒绝读取后仍返回 D1 而不是 `carrier_access_denied` |
| A10b | strict + exact/hybrid/auto（同一可读夹具的对照） | **同一可读夹具**：先 `index:true` 建缓存且活库可读。**A10b-1（对照）**：非 strict，exact/hybrid/auto 各跑一次，确认确实命中缓存；**A10b-2**：同一夹具加 `--strict-snapshot`，三种 mode 各跑一次 | A10b-1：返回缓存命中并附 `detail.carrier.cache="unverified"`/`health="ok"`（证明夹具本来会命中）；A10b-2：D1，不进入索引回退，**不返回缓存命中**（HEAD 会返回，D1 主动取消） | A10b-2：`hermes_sqlite_open==0`、`cache_open==0`、`copy==0`；响应无 `detail.exact`/`detail.hybrid` 回退块、无 `results`；缓存文件 mtime 不变；与 A10b-1 同一夹具路径，排除"因为库不可读所以没命中"的干扰 |
| A10c | strict + 读回（坏 ref） | 坏 ref（`rel_path` 不匹配）+ strict | 先 P0 `REF_LOCATOR_MISSING`/`REF_*`（`X=5`），不复制、不打开 | 结构校验在 D1 之前；`hermes_sqlite_open==0`、`cache_open==0`、`copy==0` |
| A10d | strict + 读回（有效 ref） | 有效 Hermes ref + strict | D1 `DB_UNAVAILABLE`/`strict_snapshot_unsupported_for_hermes_db`，`X=2` | `hermes_sqlite_open==0`、`cache_open==0`、`copy==0`；不是 `REF_*` |
| A10e | strict + archive-fallback ref | `locator.archive_fallback.is_some()` + strict | 保留 `read.rs:333-351` 的先行裁决：`DB_UNAVAILABLE`/`fallback_unsupported_strict_snapshot` | 错误文本不是 `strict_snapshot_unsupported_for_hermes_db`；`hermes_sqlite_open==0`、`copy==0` |
| A13a | 无缓存 | `index:false`，auto，无缓存 | `resolved_mode=legacy`；完整载体观测 | **Windows**：`detail.carrier.identity="verified"`；Unix 见 A1u（`unknown` + `carrier_identity_unverified_unix`） |
| A13b | 有缓存 + `index:false` | 先以 `index:true` 建缓存，再改 `index:false`，auto | `resolved_mode=hybrid`（**缓存仍被查询**），体检通过 | `detail.carrier.cache="unverified"`、`health="ok"`；不承诺缓存来源 |
| A13c | 有缓存 + exact，**调用前**已替换活库 | `mode=exact`，缓存可读；替换发生在本次调用开始之前（O1=O2=O3=新文件，体检无法察觉） | 命中来自缓存；**Windows**：`identity="verified"`（描述的是新活库）；Unix：`identity="unknown"` + Unix 信号 | **已知限制**：断言"仍返回旧命中"并把 `detail.carrier.cache="unverified"`；这是 §7.2 选①明确不承诺的部分；Windows 的 `verified` 只描述活库，不描述缓存 |
| A13d | 体检本身失败 | 有缓存 + 活库**损坏/缺失/锁定/越界**（`source_health` 直接返回失败），不涉及"调用前已完成的替换" | 不返回缓存命中，按 §3.5 失败 | 保持 `tests/recall_hermes.rs:1110-1138` 语义；失败原因与体检返回的码一致 |
| A14a | 预算截断（行） | 100 行夹具 + `rows_cap=10`（测试配置） | `truncated` + **部分命中**（同一快照），`X=10`；`status=truncated` | `BUDGET_ROWS`；无身份违规；`after_tx_release_hook` 里 `is_autocommit==true` 且 `checkpoint(TRUNCATE)==0`；持锁时长只记录、不作上界断言 |
| A14b | 预算截断（字节） | 同夹具 + 极小 `max_bytes` | `truncated` + 部分命中；`BUDGET_BYTES` | 同上；`BUDGET_*` 不被身份码覆盖（P4 只在无更高优先信号时作主码） |
| A14c-1 | 预算截断（取消映射，注入） | `progress_cancel_seam` 让 `progress_handler` 立即返回非 0；SQL 仍在执行 | `truncated` + `BUDGET_TIME`；命中取消映射 | `progress_cancel_hits>0`；`SQLITE_INTERRUPT` 不被映射成 DB 错误；**只证明"中断→预算码"的映射，不证明 deadline 真的会触发取消** |
| A14c-2 | 预算截断（**首个到期检查点即取消**，自然到期） | 无注入；用受控长 SQL（递归 CTE/大交叉连接，行输出极少、CPU 时间可控且远大于软预算）+ `max_elapsed_ms_per_source=4s`；VFS 不阻塞；`progress_checkpoint_log` 记录同一条业务语句的 `{seq, source, elapsed_ms, returned}` | `truncated` + `BUDGET_TIME`；**首个到期检查点即请求取消**，语句随后以 `SQLITE_INTERRUPT` 结束；事务已释放 | 分三段断言，**任何一段失败即失败**：①**首个到期检查点**：在同一 `statement_id` 的 `source=="progress"` 子序列中取 `elapsed_ms >= deadline` 的最小项 `k`，断言 `k.returned != 0`，且其前一个 `progress` 项 `returned == 0`（不得"到期后连续多个检查点返回 0、稍后才取消"）；若 `k` 之前出现 `source=="pre_next"` 的 `Time` 判定，本用例记为**夹具未命中**并报告，不得当作通过；②**该语句的结局**：它以 `SQLITE_INTERRUPT` 结束并归 `BUDGET_TIME`（`budget.pre_next()` 的 `Time` 分支未被走到，说明取消来自 SQL 内部检查点）；③**事务释放**：`after_tx_release_hook` 里 `is_autocommit==true` 且 `checkpoint(TRUNCATE)==0`。**禁止**只断言"取消时刻 ≥ deadline"或只断言"最终 truncated" |
| A18 | 只读 WAL 能力 | WAL 夹具；把 `-shm` 设为不可写/删除 | 记录实际结果：成功（只读 WAL 回退）或 `SQLITE_READONLY_CANTINIT` → `DB_UNAVAILABLE` | 若出现 `-shm` 则仅 C-level；不得因此启用 `immutable=1` |

### 8.5 静态源与其它 provider（R5）

| # | 用例 | 构造 | 期望 | 断言 |
|---|---|---|---|---|
| A11a | KB/device 遥测写入 | 现有 `tests/recall_kb_device.rs:456-505` | 仍 `SIDE_EFFECT_VIOLATION` | 测试不改断言 |
| A11b | A/B 路径 `Added`（路径 1） | 窗口内**新建** `.meta/usage-log.jsonl`（`KNOWN_AB_PATHS` 五条之一） | 仍判违规 | `classify_changes` 的 `Added` 分支只在"未知新文件"时放行；已知 A/B 路径必须违规 |
| A11c | A/B 路径 `Added`（路径 2） | 窗口内**新建** `.meta/escalation-stats.jsonl`（五条中的另一条） | 仍判违规 | 与 A11b 分开，证明五条路径都走同一判定，不是只覆盖一条 |
| A12 | KB/device 运行时缓存 | 源根写 `-wal`/`__pycache__` | 仅 C-level `side_effects` | 白名单 `snapshot.rs:121-129` 不变 |
| A19 | 其它 provider 回归 | Docs/KB/Device/Codex/ClaudeCode/Dsh/Opencode/Memfiles/HostInstr 各一条成功+一条失败 | 响应键集、`status`、`code`、`X` 完全不变；`diagnostics` 与 `detail.carrier` 均省略；**唯一允许的差异是 `contract_version` 2→3** | 快照式断言：逐字段比较并允许 `contract_version`；`errors`/`warnings`/`detail`/`results`/`next_offset` 不因版本升级改变；另加 `src/mcp.rs:864` 的 `assert_eq!(contract_version(), 3)`；证明 `carrier.rs` 未被其它源调用 |

**测试纪律**：Rust 用独立 `target` 目录，`cargo test --tests --locked --no-fail-fast`；不并行跑共享同一 Hermes 活库的用例（用合成库/副本）；真实 Hermes 只做只读观测，不写入、不 checkpoint、不删除。Windows 上 A4/A5/A9a 用 **junction 重指向 + `mid_query_hook`** 夹具（§1.6-4 已在本机实测可构造：删 junction 成功、旧句柄仍读旧目标），需在 CI 与本地各跑一次并记录 FS（NTFS/ReFS）；A4b 在 Unix 用独立目录合成库，不做任何普通句柄数据库探测；A9c 的符号链接需要开发者模式，不可用时按表内降级用例执行。所有"零次调用"断言都读 `count_seams` 计数器，不靠日志。

---

## 9. 风险与回滚

### 9.1 风险

| 风险 | 影响 | 缓解 |
|---|---|---|
| 失去 home 级篡改证据 | 非载体文件（日志/配置）被改不再被窗口发现 | 明确威胁模型：D 保护的是"读到的数据来自哪个载体"，不是"home 没被改"；需要时显式开 `diagnostics.observe_root`；OS ACL/审计兜底 |
| 身份校验误报 | SMB/网络盘/虚拟盘 File ID 不稳定，可能误判替换 | `identity: "unknown"` 默认不阻断 + 非阻断信号；`identity_strict` 可选；A16/A17 覆盖 |
| `WIN32_GET_HANDLE`/`FileIdInfo` 不可用 | 少一层证据 | `identity_unsupported` → `unknown`，不阻断、不宣称 verified；Unix 本期无句柄证据，只 O1/O3；两者都不可用则 `unknown` |
| Unix 身份只到 `unknown` | 无法在 Unix 上宣称 `verified` | 范围声明已写明；只承诺 `replaced`/`missing`/`outside_root`；Unix 绑定单列（§11-11）；不阻断实现 |
| `schema_probe` 先触发锁/损坏 | 可能把身份采样推迟或缺失 | 独立记账，不参与身份判定；O2 仍由打开后句柄独立采样，只有 `SQLITE_NOTFOUND` 才 unknown；仍做 O1/O3 |
| strict + exact/hybrid 缓存命中被取消 | 依赖 strict 缓存的调用方会看到 `DB_UNAVAILABLE` | 有意变更（§6.2/§0.4）；A10b 锁住；README 标注兼容性变更 |
| 两次采样之间被恢复 | 替换发生在 open 前并已恢复时检测不到 | §2.9 写清保证边界：只保证"读到的是 O2 这个载体的字节"；不宣称"从未被替换" |
| 配置文件在调用中被改写 | 探测不到 | 配置在请求开始固定；列为残留风险，不声称覆盖 |
| 辅助文件在事务中途被改指 | before/after 采样看不到 | §2.3-5、§2.9-6 明示为检测上限；aux 只作并发信号，不作身份证据 |
| 长读事务撑大 WAL | Hermes 的 `-wal` 增长，磁盘压力 | §4.3 逐行预算 + 取消请求时点 + 释放确认（`is_autocommit`）；A14/A17 逐次断言事务释放，不断言墙钟上界；不主动 checkpoint |
| `sqlite3_interrupt`/`progress_handler` | 线程/句柄生命周期错误会 UB；NOMUTEX 不支持 | 去掉 `NO_MUTEX`、`thread::scope` + `done` 标志、join 后再 close；回调不执行 SQL；A14/A17 压测；实现时独立复查 |
| 契约增量 | `diagnostics[]`、`detail.carrier`、`CONTRACT_VERSION` | 已列同步点（§5.7）；空时省略；`errors[]`/`warnings[]` 形状不动；A19 允许版本字段差异 |
| 搜索 `isError` 语义 | 载体违规在搜索侧仍是 `isError:false` | 文档明确"搜索用 status+exit 阻断"；primary-only 规则防止 secondary 意外翻转 |
| 载体违规时搜索命中清空 | 单源搜索可能 3→0、退出码 **10→4** | 有意的阻断选择（§5.4）；A4/A5 锁住；治理若要求"保留命中但标 error"，改期望并记录 |
| exact/hybrid 缓存来源不可证 | 替换前的缓存仍可能命中 | §7.2 选①：只承诺活库健康检查 + `cache:"unverified"`；非 strict 保留命中并附体检证据；D-7 再议索引来源身份 |
| strict snapshot 备份成本 | 备份大库耗时/占空间 | D1 先拒绝；D2 设字节/时间上限，失败即报错 |
| 读回 `diagnostics[]` 增加体积 | 响应变大 | 只放 code/message/detail/suppressed，≤8 条；按类别保留，空时省略 |

**载体信号 code 的归属（v4 定案）**：`CARRIER_IDENTITY_UNAVAILABLE`、`carrier_identity_unverified_unix`、`carrier_unexplained_change`、`aux_outside_root`、`STRICT_SNAPSHOT_FALLBACK` 等**不进入** `SEARCH_WARNING_CODES`/`READ_WARNING_CODES`（closed set 不动），统一放在 `detail.carrier.signals[]`——搜索/健康检查在 `source_status[].detail.carrier.signals[]`，读回在顶层 `detail.carrier.signals[]`（§5.6）。`diagnostics[]` 只收已有码表的失败 secondary；`suppressed` 是条目内计数，不是新码。

**用测试锁住被削弱的信号**：

1. `A1` 锁住"不再观测整树"的收益，`A4`/`A5`/`A9a` 锁住"载体替换/删除/改指仍然阻断"，`A4b` 锁住 Unix 只降级不冒充。
2. `A11a`/`A11b`/`A11c`/`A12` 锁住 KB/device 强不变式与两条 A/B 路径 `Added`。
3. `A15a`+`A15b`+`A15c` 锁住优先级、去重保留与"真实入口"的组合，防止未来重构重新引入遮蔽；`A20a/b/c` 锁住"未评估 / 确认缺失 / 投影为空"三分。
4. grep/CI 断言：`resolve_carrier`/`open_carrier`/搜索/读回路径**不含** `immutable=1`、不含 `SELECT 1 FROM sessions`、不含 `unwrap_or_else(|| source.db`、不含 `commits` 计数、不含 `HAS_MOVED` 绑定推导、不含 `File::open` 探测 Unix 数据库。（`open_db_legacy` 在本期仍保留旧回退，所以该 grep 的作用域限定为 `carrier.rs` + Hermes 搜索/读回 + `source_health`，并在 D-6 迁移后扩大到全仓。）
5. `A16` 锁住"身份 API 不支持"与"root 边界不可验证"分开，且 O2 缺失不豁免 O1/O3 异常。
6. `A17` 锁住"并发提交不产生身份误报、不产生撕裂、不泄漏锁"，并逐次验证事务释放在连接关闭之前、到期调用的**首个到期检查点即取消**；`A17b` 锁住"释放未确认"的唯一主码（无 P1 时 `DB_UNAVAILABLE`/`tx_not_released`，有 P1 时 `SIDE_EFFECT_VIOLATION`）、`after_sampling`、结果清空与"O3 仍执行"。
7. `A1u` 锁住 Unix 五个出口的 `unknown` 落点（搜索/读回/体检/缓存命中/`identity_strict`），`A1`/`A13a`/`A13c` 的 `verified` 只限 Windows。
8. `A7`+`A21` 锁住消费者可见的 `isError`/`errors[]`/`sources_incomplete`/`next_offset` 四个独立门控；`A21` 必须落在**序列化后的 MCP 响应**上（`result.isError`），不得退回 `ops::execute` 的内部字段；`A8c`/`A8d` 锁住 recent 初始损坏与尾部损坏的分野。
9. `A14c-1`+`A14c-2` 分开锁住"中断→预算码"的映射与"deadline 在**首个**到期检查点即触发取消"；`A2b` 锁住释放钩子内的最后一次 checkpoint，`A3` 锁住 `v0!=v1` 只出现在跨越提交的请求上。
7. `A19` 锁住其它 provider 的响应不变（只允许 `contract_version` 差异），并同步 `src/mcp.rs:864`。
8. 单测 `annotate_*_fallback` 不得覆写非空 `code`；带主码时仍必须记录索引原因（§5.5）。

### 9.2 回滚

- **配置开关**：`sources[].diagnostics.carrier: false`（默认 `true`）→ 回到"整树窗口"路径；保留 `Window` 代码一个发行周期。开关只影响观测策略，不改变事务/错误优先级修复（后者可独立保留）。
- **代码分层**（每层可单独 revert）：
  1. `carrier.rs`（探测、解析、身份、信号）——纯新增；
  2. Hermes 搜索事务 + 信号组合；
  3. 读回事务 + `diagnostics[]` + ref 结构校验上移；
  4. `source_health` + strict 拒绝；
  5. 契约/README/测试。
- **无数据迁移**：不改 `install.json`、不改索引格式、不写 `recall.json`；回滚不需要恢复数据。
- **回滚验收**：重跑 A1/A2a/A6/A7/A11/A12/A13/A19，确认 KB/device 断言不变；确认 `immutable=1` 仍不存在于代码路径；确认 recent 的 `DB_CORRUPT` 期望已同步。
- **回滚点**：每个 PR/提交只做一层；合入前保留上一版二进制与配置，出问题按层回退，不整体回滚到 0.2.4 的整树误报。

---

## 10. 实施拆分（本阶段不执行）

| 步 | 内容 | 产出 | 验收 |
|---|---|---|---|
| D-1 | `carrier.rs`：单文件探测、解析、O1/O2/O3、aux 路径、三态错误、Unix 降级 | 单测：junction/短名/UNC/越界/映射失败/能力不可用；Unix 只路径元数据 | 解析失败不回退活库；同一句柄自比较不得通过；Unix 不输出 `verified` |
| D-2 | Hermes 搜索：事务 + 逐行预算 + `progress_handler` + 载体观测 + 信号组合 | `search_at`/`search_inner` 改造 | A1/A1u–A5、A7、A8a–b、A14a–c(-1/-2)、A17、A17b（搜索侧）、A21（搜索部分） |
| D-3 | 读回：ref 校验上移 + 事务 + 执行路径 E①–E④ 与内容判定 C①–C④ + 优先级 + `diagnostics[]`/`detail.carrier` 保留规则 | `read.rs` 组合逻辑 | A4–A9、A15、A20a–c、A17b（读回侧）、A21（读回部分） |
| D-4 | `source_health` + strict D1（两个拒绝点 + archive-fallback 保留） | 健康检查走同一载体、带证据 | A10a–e、A13 |
| D-5 | 契约与文档：`detail.carrier`（含读回顶层 `detail`）、`diagnostics[]`、`errors[]` primary-only、`CONTRACT_VERSION`=3、README | 同步 `READ_RESPONSE_KEYS`(11)/`DETAIL_KEYS`(15)/硬编码断言（§5.7 列表，含 `src/mcp.rs:864`） | A11、A12、A19、A21（契约部分） |
| D-6 | （后续）`memory_recent` 迁移到 `resolve_carrier`，或拆分错误映射 | 单列任务与验收 | 本期只保证 `DB_CORRUPT` 契约变更（A8c/A8d） |
| D-7 | （后续）缓存来源身份（索引存主库 File ID + 构建代） | 索引格式变更单列 | 支撑 §7.2 选② |
| D-8 | （后续）Unix 身份绑定设计 | 受控 VFS/平台句柄证据单列 | 支撑 §11-11 |

**本阶段只写本文档，不改上述任何代码。**

---

## 11. 开放决策

| # | 问题 | 本期结论 | 仍未定 |
|---|---|---|---|
| 1 | 身份违规用现有码还是新码 | 复用 `SIDE_EFFECT_VIOLATION` + `detail.carrier.signals[]`；不进 `violations` 字段，避免强制改写 | 搜索侧是否也要 `isError:true`（需新码或扩 `IS_ERROR_CODES`，会动 KB/device） |
| 2 | secondary 落点 | 读回 `diagnostics[]`（失败 secondary）+ 顶层 `detail.carrier.signals[]`（身份类非阻断信号）；搜索 `detail.carrier.signals[]`；`errors[]` primary-only | 是否给 `diagnostics[]` 定 closed code 集（本期只用已有码） |
| 3 | strict snapshot | 本期 D1；D2 备份 API 另立 | 是否需要 D2 的时间点 |
| 4 | 身份不可用策略 | 默认 fail-open + 非阻断信号；`identity_strict` 可 fail-closed | 网络盘现场是否需要默认 strict |
| 5 | `busy_timeout` | 1000 ms，上限 5000 ms | 按 Hermes 实测提交时长调整 |
| 6 | 整树诊断开关 | 默认关闭，仅显式开启 | 是否保留到下一个大版本 |
| 7 | 身份异常时搜索是否清空命中 | 清空（不返回未验证载体的数据） | 治理若要求"保留命中但标 error"，需改 A4/A5 期望 |
| 8 | 读回是否显式输出 `ref_freshness:"not_evaluated"` | 不加（避免冻结键集再扩张），只保证不写"通过" | 若自动化需要区分，需新字段并升契约 |
| 9 | recent 的 `DB_CORRUPT` | 进入（共享映射，加断言，列为契约变更） | 若要求 recent 完全冻结，则拆映射 |
| 10 | 预算时间控制 | `progress_handler` 请求取消 + 释放确认；`sqlite3_interrupt` 仅作请求兜底，**不承诺抢占阻塞 VFS** | 受控夹具实测取消时延；生产契约只保留"请求时点 + 释放确认"（§4.3） |
| 11 | Unix 身份 `verified` | **本期不做**，只 `unknown` + `replaced`/`missing`/`outside_root` | 需要受控 VFS/平台句柄证据；单列 D-8 |
| 12 | strict + archive-fallback 的先行裁决 | **保留**（`fallback_unsupported_strict_snapshot`） | 若治理要求 Hermes strict 一律先报 D1，则调整顺序并改 A10e |
| 13 | `diagnostics[]` 上限 | 8 条 + 每类至少 1 条 + `suppressed` 计数 | 若自动化需要完整列表，改为不限条数并升契约 |
| 14 | 读回载体身份的落点 | 新增顶层 `detail`（`READ_RESPONSE_KEYS` 11）承载 `detail.carrier`，Unix `unknown` 在此可见 | 读回 `detail` 是否也扩成完全开放对象（本期只定义 `carrier`） |
| 15 | `isError` 覆盖范围 | 搜索/recent 的 `IS_ERROR_CODES` 仍为 9 项，`DB_*` 不翻转 `isError`；消费者须看 `status`/`code` | 是否把 `DB_CORRUPT`/`SIDE_EFFECT_VIOLATION` 纳入 `isError`（会动其它 provider 与 KB/device 期望） |

---

## 12. 代码定位索引

| 主题 | 位置 |
|---|---|
| 状态码 / `IS_ERROR_CODES` / 退出码 | `agent-memory/src/recall/contract.rs:42,452-462,636-648,664-678` |
| `CONTRACT_VERSION` / 冻结键集 | `contract.rs:10,191-211,316-326`；断言 `tests/recall_contract.rs:129,138`、`src/mcp.rs:864` |
| 关闭的 warning 码表 | `contract.rs:174-184` |
| `INCOMPLETE_STATUSES` / `DEGRADED_STATUSES` | `contract.rs:127-134,137-144`；`errors[]`/`sources_incomplete` 用前者，`next_offset` 另由 `all_healthy` 门控（`search.rs:812-823`） |
| 已知 A/B 路径 / `SideEffect` | `contract.rs:492-523` |
| 白名单 / 分类 / 窗口 | `agent-memory/src/recall/snapshot.rs:85-190` |
| strict snapshot 复制与上限 | `snapshot.rs:193-279` |
| Hermes open / 错误映射 / 搜索 | `agent-memory/src/recall/providers/hermes.rs:56-95,124-185,240-264,345-453` |
| Hermes 读回与 ref 校验 | `agent-memory/src/recall/read.rs:1516-1626` |
| 读回窗口与错误遮蔽 | `read.rs:439-512` |
| 通用 archive-fallback 先行裁决 | `read.rs:333-351` |
| `remap_configured` 回退 | `read.rs:3354-3365` |
| 搜索 dispatch / strict 分支 | `search.rs:1370-1553` |
| `run_source_inner` / `effective_mode` / `source_health` 调用 | `search.rs:886-1095,1191-1235,966-972` |
| exact/hybrid `Hits` 早退（缓存命中） | `search.rs:1015,1050` |
| fallback 注解覆写 `code` | `search.rs:1169,1260-1262,1292-1294`；`fulltext/mod.rs:1309-1317` |
| `index_ready`（不看 `source.index`） | `fulltext/mod.rs:1271-1273` |
| 源状态/有效码强制违规 | `providers/mod.rs:141-166` |
| `errors[]` 构造 | `search.rs:793-810` |
| `isError`（搜索/读回） | `ops.rs:81-84,106` |
| 索引构建打开路径 | `fulltext/build.rs:4245-4258` |
| recent 打开路径 / 错误映射 | `recent.rs:2538-2554,2561-2593` |
| Hermes 测试夹具与现有期望 | `tests/recall_hermes.rs:83-125,1096-1107,1188-1215` |
| KB/device 违规断言 | `tests/recall_kb_device.rs:456-505` |
| 读回精确键集断言 | `tests/recall_read.rs:488-500` |

---

**再次声明**：本阶段未改一行代码；本文中的函数名、字段名、错误码为设计提案，落地时以评审通过的契约为准。v5 只落实复审的三个阻断项（映射见 §0.6）：**首个到期检查点即取消**的独立证据、**释放未确认的唯一主码与 O3 执行条件**、**`result.isError` 必须经 MCP 线格式断言**。本期 **Windows 承诺 `verified`，Unix 明确 `unknown`（不阻断，且在五个出口可见）**；剩余争议见 §11 与交付摘要。
