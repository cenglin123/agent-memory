# Plan: System-Wide Stability & 100x+ Performance Optimization (Waves 0–3 + 收口)

- **Status**: `audit_passed`（codex `gpt-6.2-sol` 十轮复审 **PASS**——报告见 [20261210-perf-stability-waves-audit-codex-round10-pass.md](20261210-perf-stability-waves-audit-codex-round10-pass.md)，一至九轮迭代记录见同目录 round2/round3/round4/round6/round7 报告；全部阻断项修复并红绿验证；进入统一收口阶段）

## 审计后的阻断与要求清单（codex `gpt-6.2-sol`，2026-12-10）— 四轮复审 1 项 CLOSED（AVX2 dispatch）、其余 4 项已按四轮要求修复

1. **[x] FIN-F06 一次连接 + 一个读事务**：`index_v1_session_rows` 重写为单 `open_readonly` 连接 + `BEGIN DEFERRED` 快照；session info、roles、parts 全部走同一事务。测试 `a_single_read_transaction_pins_the_v1_mirror_projection`（红→绿）。**二轮复审 CLOSED。**
2. **[x] KB 驱逐的期限检查在驱逐之前**：deadline 前置的 `loop`；冷成功分支注释为真实 lifecycle。**二轮复审 CLOSED。**
3. **[x] 归档扫描预算语义（六轮修正）**：授权后的 chunk 完整产出；预算检查在 phase 3 循环顶部与**chunk 尾各记一次**（四轮发现的 decode-fail `continue` 旁路——最后一个 unit 的对象读取耗光预算并以 `Corrupt` 退出时，chunk 尾记账仍记录 stop）；向量评分前最后一次时钟检查；五个确定性测试：收拢中段过期、授权期间过期（`archive_authorize_gap` hook）、decode 失败（对象篡改，corrupt-only fixture 断言 `DB_CORRUPT` fail-loud + `BUDGET_TIME`）、**decode 失败发生在最后一个 unit**（`archive_decode_gap` hook 在对象读取前烧光预算、corrupt unit 是 units 末尾——chunk 尾记账是唯一能记录 stop 的检查；对象选择用**集合差**（captured identity，非 mtime）；混合结果断言 `corrupt_objects >= 1` + hit 属于 A（snippet 含 "alpha"）——状态优先级故意让混合结果报 `BUDGET_TIME` 而非 `DB_CORRUPT`，corrupt-only fixture 单独钉住 `DB_CORRUPT`；红验证：移除 chunk-tail 记账、或将 corrupt 误分类为 missing，都会失败）。
4. **[x] AVX2 门等同测试（四轮 CLOSED）**：位等同断言、参考 norms 独立重算、近界候选（量化步长内）、one-to-two support 过渡、**backend 记录绑定生产 dispatch**（`DOT_BACKEND_SELECTED` 由 dispatch 分支写入；强制 scalar 时断言失败——红验证）。
5. **[x] 冻结水印形状按 variant 结构定位（四轮修正）**：`strip_watermark_v2_keys` 按顶层 `kind` 在**字段实际位置**剥离——SQLite watermark 的 `db_header`/`shm_header` 是**根级字段**（四轮发现：此前在 stamps 内找，位置错误——根级泄漏被 typed 精确断言抓出）；`files`/`jsonl`/`dsh` 只动 `files` map 内的 stamp 对象；不递归删 map key（碰撞条目存活）；typed 构造 + 精确 JSON 等同 + 结构断言（红→绿）。
6. **[x] `W1-F24` 合成边界（八轮修正）**：`token_may_continue` 四条 grammar 规则（identifier、digit-comma、digit-space-unit、digit-切点-comma）；`next_pos` 的零重叠前进仅在 `!token_may_continue(end)` 时发生；回撤以 `overlap_bytes` 为界、`pos+1` 下界保证前进（**stride floor 移除**）；**分隔符精确放在 lookback 首字节的 fixture**（ASCII 后缀使边界对齐）+ **几何断言用生产取整 helper 从生成的 line 计算 `raw_end`**（`floor_char_boundary_str(line, WINDOW_BYTES)`，断言其恰等于 `WINDOW_BYTES` 且两个分隔符都在 `raw_end - overlap`——UTF-8 rounding 移动实际边界时断言即失败，红验证：**comma case 的 `码` 后缀替换**使边界移到 16_382、首 lookback 字节移到 15_870，几何断言即失败）。stride-floor mutation 的观察证据：**index consumer（`TokenLines::try_build`）的 complete-token 断言直接失败被观察**（fixture 内第一个断言）；**fallback consumer（`fallback_ground_tokens`）使用同一 splitter**，其 advance 逻辑与 index consumer 完全一致，其失败是该共享逻辑的必然后果——fixture 中 fallback 断言排在 index 断言之后，mutation 下 index 断言先 panic，fallback 断言未单独执行，故不声称其被单独观察。八个字节位置 × 两个 consumer × 完整 token/fragment 双侧。
7. **[x] `call_surface` 诊断（三轮 CLOSED）**：Unix `EWOULDBLOCK` 按平台常量（Linux 11 / BSD 35）+ 常量钉扎——macOS 争用正确分类为 `Contended`。
8. **[x] hybrid 性能实测（发布门禁）**：`ORDER BY score` 别名消除 `bm25` 双算（EXPLAIN 断言一次）；实测 40.9 ms < 500 ms 线——达标发布。**二轮复审 CLOSED。**
9. **[x] 文档同步（四轮修正）**：计划/CHANGELOG 收敛 SQLite schema-5 coverage 与 TCF closure 表述；`kb.rs` 四处注释收敛为源码可证行为（grace-period 常量注释、Err(_) 分支、bounded recovery、`Drop`——Unix disarmed 时后代可存活超过 grace 是接受代价）。

**四轮复审 CLOSED 项**：② AVX2 dispatch observability。**前轮 CLOSED**：① FIN-F06 ② KB 驱逐 ⑦ macOS errno ⑧ hybrid 性能。**一轮即 PASS 的主体**：Batch 1 授权主体、Batch 2 hybrid 排序、Batch 3 append 盲区、`access_gate_*` 诊断键。
- **Owner**: Main Orchestrator（本会话 opencode `ses_da4f65371ffe3X3N4UepwH1Q0r`；改码与定向验证由本会话执行，独立只读复核由新上下文 subagent 承担）
- **Authorization**: User explicitly authorized Waves 0–3, 3 latent semantic bug fixes (`tasks/model.rs:348`, `tasks/sources.rs:54-59`, `learning/qualify.rs:183`), `AGENTS.md` #6 items (SQLite `>=3.53.2` / `INDEX_SCHEMA_VERSION` 5->6, additive indexes, `mimalloc` evaluation), `DRIFT-1/2` reverse-merge, and Tier-2 AVX2 behind `eval-recall` gate; and authorized this session to continue the plan after the Antigravity orchestrator session ended.

## Goals

Maximize stability and performance (100x+ where physically achievable; optimal within Amdahl physical floors elsewhere) across `agent-memory` without breaking frozen contracts (`CONTRACT_VERSION=4`, `KB_CONTRACT_VERSION=1`, Hermes D-scheme `FULLMUTEX`/single `BEGIN DEFERRED`, read-only host sources, restore-to-copy, offline self-containment, static CRT, `/Brepro` dual-build SHA-256).

## File Scope

- `agent-memory/Cargo.toml`, `agent-memory/Cargo.lock`, `agent-memory/build/build-release.ps1`
- `agent-memory/src/**` (recall, fulltext, semantic, providers, port, archive, capture*, replay, session_export, compact, scrub, coverage, report, audit_scan, gate, index_lock, cache_store, mcp, mcp_runtime, parallel, zstd_pool, bin/agent-memory, learning, grounding, tasks, eval_pause)
- `agent-memory/tests/**` (unit/integration tests + `tests/mutations/*.patch` lockstep)
- `assets/skills/agent-memory/**` & `assets/scripts/**` (DRIFT-1/2 reverse-merge from `agent-suite`)
- `docs/storage.md`, `docs/recall.md`, `docs/CURRENT.md`, `docs/CHANGELOG.md`

## Execution Waves

- [x] **Wave 0**: P0 crashes (`mcp.rs`, `tasks/sources.rs`), locks (`learning/store.rs`), 3 authorized semantic bugs, `eval_pause.rs`, `gate.rs` idle wrap, `providers/utils.rs` CJK UTF-8 tail loss, `EXP-01/02` restore-to-copy fail-open & atomic write, `ARC-02/03/04`, `RPL-03`, `CAP-01`, `SQL-04/05`, `ATT-01/02`, `FTS-00` Part 1, `kb.rs` Job Object, `read.rs` O(N^2) UTF-8, `docs.rs` glob/reparse, `snapshot.rs` reparse, 6× `busy_timeout`, `DRIFT-1/2` sync.
- [x] **Wave 1**: Zero-schema Tier-1 optimizations (`IDX-01/04/07`, `SQL-01` with `V-11` `-shm` guard, `CAP-03`, `ARC-01`, `RPL-01/02`, `COV-01`, `RPT-01`, `AUD-01`, `recent.rs`/`dsh.rs` ring buffer, `query.rs`, `providers/archive.rs`, `read.rs`/`port`, `learning`/`grounding`/`tcf`/`tasks` tail-seek).
- [x] **Wave 2**: Cross-module architecture (`V-10` generation-versioned `fts-g<N>.sqlite` + `WAL` + AM-only `mmap` + `McpRuntime` persistent RO pool + resident `VectorCache` + native Rust HTTP embed + `V-4` `ReadDirectoryChangesW` + `V-15` `LockFileEx` + `ask.py` warm worker integration + `opening-hook` stdin support + 8-core parallelism + `BLD-01` `[profile.release]` keeping `panic="unwind"` + `V-17` mutation patches).
- [x] **Wave 3**: `FTS-00` Part 2 (bundled SQLite `>=3.53.2` + `INDEX_SCHEMA_VERSION` 5->6), additive SQLite indexes, `LIBSQLITE3_FLAGS` + `mimalloc` evaluation, Tier-2 AVX2 behind `eval-recall` parity gate, reproducible release binary build.

Waves 0–3 are implemented in the working tree and covered by the mechanical gates; their independent audit closure is tracked in the batches below.

## 收口批次（Codex `gpt-6.2-sol` 最终复审 2026-12-09 17:03 的剩余阻断项）

对当前树重新定性：13 项已闭环（`F12`、`W1-F14`、`W1-F15`、`W1-F25`、`FIN-F01`、`FIN-F04`、`FIN-F05`、`FIN-F10`、`FIN-F12`、`FIN-F15`、`FIN-F17`、`FIN-F20/NEW-01`、`FIN-F09` 除一处边界），4 项半开，3 项仍开。每批需补测试，不只靠现有用例。

- [x] **Batch 1 — `W1-F27`**：读回授权改为**内容校验**。元数据 stamp 挡不住能写 manifest 的攻击者——size / mtime / 创建时间 / NTFS change time / 文件索引都能用 `SetFileInformationByHandle(FileBasicInfo)`（只需 `FILE_WRITE_ATTRIBUTES`）还原，本机探针已实测 ChangeTime 可完整还原。因此 `Archive::object_accessible` / `record_accessible` 在判定前重新读取并 SHA-256 校验**决定本次授权的那几个 manifest**（按该 sha 的引用去重，典型 1 个小文件），不匹配则退回 `manifests_verified_content()` 全量校验重建；`replay` 一次性改用全量校验快照。`manifest_files()` 保持目录枚举取 stamp（零 open），不回退到逐文件开句柄。新增测试：同名、同大小、同 mtime 的原地 manifest 改写翻转 access tag 后，`read_object` 必须拒绝（改前红、改后绿）。
  - **v3（已实现）**：三处仍用 stamp 快照授权字节的路径已改为内容校验——`capture_sqlite.rs` 两个 per-source 站点走 `manifests_verified_content()`；`fulltext/fallback.rs` 的 `EvidenceBatch::read_object` 改走 `archive.reader(domain).read_object`；`recall/providers/archive.rs` 搜索对存活单元的每个去重对象做已校验授权。同批附带项同步完成：`snapshot.rs` 模块文档改写为"授权路径内容校验、残留仅限非授权投影"；`verify_manifest_content` 补 `files.len() == self.files.len()` 自校验；测试补强（改写后断言 stamp 快照仍放行，新增 record 路径红→绿用例）。
  - **v4（已实现，待独立复核）**：批量授权入口 `Archive::authorize_units(&[AccessUnit], domain)`（`AUTHORIZE_BATCH_MAX = 256`，每块**一次列举 + 一次快照 + 决定集并集校验**，失败整块退回 `manifests_verified_content()`；`decide_unit` 对对象与记录双判定）；`recall/providers/archive.rs` 搜索改为两阶段——先按预算/过滤收拢 chunk，再一次 `authorize_units` 门（按对象 memoize），门在首次字节读取前；错误分流：`AccessDenied` → `denied`，`Integrity/Corrupt` → `gate_corrupt`，其它 → `gate_unavailable`（不再把存储故障报成 `DOMAIN_DENIED`）；`EvidenceBatch.archive/manifests` 收窄为 `pub(crate)`。测试 `a_batched_gate_denies_only_the_unit_whose_manifest_was_rewritten`：改写一个 record 标签 + 一个 object 标签（等长、还原 mtime）后批量判定 `[false, false, true]`，并先断言 stamp 快照仍放行（前提钉住）；红→绿已证（跳过校验 → `[true, true, true]` FAILED）。
    - **待办**：独立复核（子代理配额已耗尽，恢复后必须补）；输出新增 `access_gate_corrupt` / `access_gate_unavailable` 两个键是否属于响应面变化需复核确认。
  - **接受为已知残留**：决定集来自缓存索引，因此在"原本不引用该 sha 的 manifest 里原地新增一条引用"这种改写形状下仍会陈旧放行。合法撤销路径是提交新 manifest（改变目录列举，已被现有逻辑捕获），故按威胁模型记录为残留而非硬修；任何完备修法都需要从磁盘重导引用集（即全量重读），代价正是被否决的方案。
- [x] **Batch 2 — `W1-F4`**：`recall/fulltext/hybrid.rs` 的 `lexical_branch` 窗口 `ORDER BY` 改为全序源派生排序（`bm25(units) ASC, ts DESC, session_id ASC, rel_path ASC, locator ASC, kind ASC`），fuse 的 `rowid` 兜底换成 `query.rs` 新增的 `pub(crate) source_tie_cmp`（窗口内排序与 fuse 共用同一比较器）。新增测试 `the_lexical_window_selects_the_same_rows_after_an_append_and_a_rebuild`：260 条等 bm25 单元、append 与 rebuild 的 rowid 顺序确实不同，断言页成员与页序一致（改前红、改后绿）。不得改 `HYBRID_CHANNEL_*` 等 `recall/contract.rs` 常量。
  - 已知权衡：确定性窗口放弃了 FTS5 的 `ORDER BY rank` 快路径，改为对全部命中行排序（与精确通道 `Order::Relevance` 同代价，但 hybrid 每次词法查询都要付）。需要一次实测确认延迟预算；如超标，可改为"rank 快路径 + 边界等分组确定性展开"的折中方案。
- [x] **Batch 3 — `W1-F2` 残留（按"维持盲区、写清楚"收口）**：审计原文针对的 `CompleteTail` 分支已修（提交前缀摘要闸门）。`decide_jsonl` / `decide_dsh` 的 `Append` 分支按决定保留为**声明盲区**：两处已加注释，说明"探测窗口只覆盖头部与已提交偏移处的窗口、看不到已提交中段，因此等长原地改写中段后追加字节会被当作 append，恢复手段是 `agent-memory index --rebuild`"，与 `stamp` 模块文档既有声明一致。完备修法需要每次增长轮次对已提交前缀整段流式 SHA-256（打在增量快路径上），经决定不做。
- [x] **Batch 4 — `FIN-F08` + `FIN-F09` 残留（已实现，2026-12-10 三轮审计复核）**：`mcp_runtime.rs::spawn_worker` 的驱逐循环现在**每次驱逐前查 deadline**（一次进行中的驱逐最多付一个 `PROCESS_REAP_GRACE_MS` 宽限）；`kb.rs` 等待循环的 `Err(_) => break` 路径无条件 `disarm_reaped_unix_pgid()`（等待失败时杀错复用组比泄漏一个后代更糟；Windows 的 job close 仍终止进程树，Unix 的 disarmed job 不发信号——后代持管道可存活超过 grace，是接受的代价）。`recall_kb_device` 33 passed；`codes::KB_TIMEOUT` 未动。
  - 审计后修正：deadline 检查移到驱逐调用之前；冷成功分支注释改为真实 lifecycle（reap 后 PGID 可能复用，disarm 最先；残留后代由 bounded recovery 排水，Unix 后代可能存活到管道关闭）。
- [x] **Batch 5 — `FIN-F03` + `FIN-F06` 残留（已实现，2026-12-10 二轮审计待复核）**：
  - `cache_store.rs` 的祖先遍历**已实现**：`verify_components_are_real_dirs` 与 `verify_contained_dir` 入口处对 `cache_root` 调用 `index_lock::verify_no_link_components`（已改 `pub(crate)`），别名祖先拒绝映射为 `UnsafeComponent(alias)` / `OwnershipViolation("cache_root_alias_refused")`。验证：fmt 0、`recall_fulltext` 36 passed、lib 594 passed。
  - `recall/fulltext/fallback.rs`：`index_v1_session_rows` 已重写为**一次连接 + 一个 `BEGIN DEFERRED` 读事务**——session info、message roles、part rows 走同一快照，世代钉扎被单事务机制取代（`FIN-F06` 二轮整改）。测试 `a_single_read_transaction_pins_the_v1_mirror_projection`（受控替换下投影钉在起始代际，红→绿已证）。
- [x] **`W1-F24` 残留（2026-12-10 实施）**：`grounding/tcf.rs` 的 `extract_tcf_spans_bounded` 接收 `WindowEdges`（合成切点两侧均为 token 字符）；触边界候选在 overlap resolution **之前**剔除；`for_each_bounded_tcf_window` 的 oversized-line 流式路径计算 flags。测试 `a_token_cut_by_a_synthetic_window_edge_is_refused_not_fabricated` 红→绿已证。
- [x] 文档收口：`docs/CHANGELOG.md` 的 AVX2 条目已改为指向生产门等同性测试（`production_acceptance_gates_classify_identically_under_both_scoring_paths`）；`docs/CURRENT.md` 负责人指向本会话；本计划勾选状态与审计清单同步完成（2026-12-10）。

## 非代码收口

- [ ] 分发物重建：`archive/mod.rs`、`learning/qualify.rs`、`mcp.rs`、`tasks/model.rs` 在 2026-12-09 19:48–20:11 之后被修改，晚于 17:28 的发布构建；重建后 `build-manifest.json` 的 `treeSha256` 才会与源码一致。
- [ ] 接线标记与技能副本：OpenCode / WorkBuddy / Hermes 三处部署副本已是最新但接线标记仍记录旧哈希（Hermes 标记的 `source` 仍指向 OneDrive 交付路径）；`agent-memory` 技能在 `~/.cc-switch`、`~/.claude`、`~/.config/opencode` 三处副本落后于套件源。直接重跑 64 会因"目标与标记不符"拒绝覆盖，需走采纳当前部署 / 刷新标记的路径。
- [ ] 本机安装与升级：新构建尚未安装（已安装仍是 0.3.3 发布版二进制）；活索引仍是单 `fts.sqlite`（schema 5），`fts-g<N>.sqlite` + `current.json` 与 schema 6 未在本机演练；实机基准未跑。需用户授权后执行。
- [ ] 审计补齐：Wave 2 专项只读审计未落地（worker exit=1、产物缺失），Wave 3 无专项审计；上述批次完成后需一轮新的独立只读复审。
- [x] **hybrid 词法窗口排序的延迟实测（发布门禁，2026-12-10 完成）**：Batch 2 为保证确定性放弃了 FTS5 的 `ORDER BY rank` 快路径。测量结果：`ORDER BY score` 别名消除 `bm25` 双算（EXPLAIN 断言窗口计划 `bm25` 求值一次，`tests/recall_hybrid.rs::the_lexical_window_plan_evaluates_bm25_once`）；2 000 命中候选 × 8 KiB `tool_output` 载荷、200 窗口行实测 **40.9 ms**（dev profile），通过线 500 ms（`the_lexical_window_sort_stays_within_the_release_budget`）——达标发布，两阶段边界方案无需落地。
- [ ] 变异补丁锁步：`tests/mutations/*.patch` 必须全部 `git apply --check` 通过；改动 `archive/mod.rs` 等被补丁引用的文件后，需按当前文件重生成对应 hunk 的行号与上下文（变异本身保持逐字节不变）。
- [ ] 文档：`docs/CHANGELOG.md` 补齐并纠正 `FIN-F19` 表述；`docs/CURRENT.md` 负责人会话指向本会话；根目录游离 `.md`（含落错位置的 `w1-1-index-fastpath-report.md`）归位；`init-kb-harness/tests/test_ask_worker.py` 纳入版本控制。
- [ ] 提交与推送：需用户确认后执行。

## Acceptance Criteria

1. `cargo fmt --check`, `cargo test --offline --tests`, `cargo test --no-fail-fast --features test-hooks`, `cargo clippy --all-targets` all exit 0.
2. `agent-memory/tests/mutations/*.patch` all pass `git apply --check`, and `index-digest` 0-diff parity is demonstrated for Tier-1 waves (record the evidence; the plan's earlier `mutation-check.ps1` reference does not exist in this repository).
3. `build-release.ps1` passes dual-build SHA-256 reproducibility, static CRT, and zero GUI DLL hardening.
4. `python scripts/check_all.py --quiet` and `python scripts/audit.py check` exit 0.
5. Independent read-only audit returns `PASS` for every wave with zero unresolved blocking issues.
