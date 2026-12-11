# DIAG-HERMES-SIDEEFFECT-20261202 — hermes 源 `SIDE_EFFECT_VIOLATION` 只读排查

- 结论：**这是"整树观测策略与活源类型不匹配"造成的可复现误报，并伴随错误遮蔽路径（读回最严重）**。hermes 是活着的网关 home（日志/heartbeat/cron/cache 秒级在写），而 legacy 扫描把整个 home 当"只读静态根"做前后 stat 快照；窗口内任何**不在白名单的已存在文件**的 size/mtime 变化，或五个已知 A/B 遥测路径的任何变化（含新增），都会被判成 `violation`。
- 证据边界：本文能证明的是**观测范围过宽、判定规则对活源不成立、失败路径会遮蔽其它错误**；本文**不能**证明"没有数据损坏"、不能证明"所有被记录的路径都是 Hermes 写的"、也不能把某一次批次的失败率当成长期发生率。详见 §7。
- 影响面不对称：`memory_search` 仍能召回（错误只是状态标记 + 非零退出码），但 `memory_read` 会**整次失败**（`segments: []`），且读回路径先判窗口、后看底层结果，可能把 `REF_STALE` 或 DB 错误一并遮掉。
- 修复方向：独立评议否掉了"取消整树窗口"（C），推荐 **D：载体级观测（carrier observation）**——观测范围收敛到被读的 SQLite 数据库及其 `-wal/-shm/-journal`，用显式只读事务取得一致快照，并给三类信号（并发提交 / 载体身份异常 / DB 错误）分别定义判据、错误码与优先级。设计稿见 `docs/plans/completed/20261202-hermes-carrier-observation.md`。
- 全程只读：未改 `recall.json`、未改源码、未运行 `index`、未重启宿主。落盘的只有本报告与 `%TEMP%\opencode\` 下的复现输出。

---

## 1. 代码路径：`SIDE_EFFECT_VIOLATION` 与 C-level 白名单

### 1.1 状态码与白名单的定义位置

| 内容 | 文件:行 |
|---|---|
| 状态码常量 `SIDE_EFFECT_VIOLATION` | `agent-memory/src/recall/contract.rs:42` |
| C-level 等级常量 | `agent-memory/src/recall/contract.rs:487-490` |
| **已知 A/B 遥测路径（强制违规名单）** | `agent-memory/src/recall/contract.rs:492-499` |
| `SideEffect` 结构（`level/kind/target/note`） | `agent-memory/src/recall/contract.rs:501-523` |
| **C-level 运行时工件白名单（只决定"是否放行"）** | `agent-memory/src/recall/snapshot.rs:121-129` |
| 变更分类与违规判定 | `agent-memory/src/recall/snapshot.rs:143-166` |
| 快照采集（只 stat，不读内容） | `agent-memory/src/recall/snapshot.rs:39-43`、`85-119` |
| 观测窗口 open/close | `agent-memory/src/recall/snapshot.rs:174-190` |
| hermes 搜索侧开窗并升级为 error | `agent-memory/src/recall/providers/hermes.rs:345-376` |
| 读回侧开窗并升级为 error | `agent-memory/src/recall/read.rs:459-511` |
| `source_status`/`errors` 的映射（退出状态与有效码） | `agent-memory/src/recall/providers/mod.rs:141-166` |

`contract.rs:492-499`：

```rust
/// Known telemetry paths whose change is a contract violation (§2.3).
pub const KNOWN_AB_PATHS: [&str; 5] = [
    ".meta/usage-log.jsonl",
    ".meta/co-retrieval.log.jsonl",
    ".meta/co-retrieval.log.lock",
    ".meta/co-retrieval.log.meta.json",
    ".meta/escalation-stats.jsonl",
];
```

`snapshot.rs:121-129` —— 只放行 SQLite 附属文件和 Python 字节码：

```rust
/// Runtime artifacts that are allowed C-level window changes.
pub fn is_runtime_artifact(rel_path: &str) -> bool {
    let lowered = rel_path.to_ascii_lowercase();
    if lowered.ends_with("-wal") || lowered.ends_with("-shm") || lowered.ends_with("-journal") {
        return true;
    }
    lowered.split('/').any(|segment| segment == "__pycache__")
        || lowered.ends_with(".pyc")
}
```

`snapshot.rs:143-166` —— 判定规则。**关键次序**：先判运行时工件，再判五个已知 A/B 路径，最后才按 `ChangeKind` 分类。因此：

- 五个 `KNOWN_AB_PATHS` 是**强制违规名单**：只要出现变化，包括 `Added`，即违规；
- 其它路径的 `Added` 只记录、不判违规；
- 其它路径的 `Modified` / `Removed` 判违规；
- 所有变化（包括被白名单放行的 `-wal/-shm`、包括违规项）都会先被塞进 `side_effects[]`。

```rust
pub fn classify_changes(changes: &[Change]) -> (Vec<SideEffect>, Vec<String>) {
    for change in changes {
        side_effects.push(SideEffect::window_change(change.rel_path.clone())); // 全部记 side_effects
        if is_runtime_artifact(&change.rel_path) { continue; }                 // 放行，但仍已记录
        if is_known_ab_path(&change.rel_path) { violations.push(...); continue; } // Added 也违规
        match change.kind {
            ChangeKind::Added => {}                                            // 未知新增：不判违规
            ChangeKind::Modified | ChangeKind::Removed => { violations.push(...); }
        }
    }
}
```

`SideEffect::window_change` 固定写 `level: "C"`、`kind: "runtime_artifact"`、`note: "window_only"`（`contract.rs:514-523`），**序列化结果不携带 `Added/Modified/Removed`**。因此从返回体只能看到"窗口内这些路径变了"，不能反推哪一条触发了违规，也不能反推是谁写的。

### 1.2 观测的是哪个 root

- **非 strict 搜索：root = `source.root`**，即 `<user-home>/AppData/Local/hermes`（不是 `state.db`，是整个 Hermes home，递归）。`search.rs:1413-1424` 非 strict 路径下 `dispatch(..., Path::new(&source.root), true, ...)`，`observe_root=true`；`hermes.rs:355-359` `Window::open(read_root)`；`hermes.rs:365-374` 关窗后有任何 violation 就把 status 改成 `ERROR`、消息写成固定串 `observed root changed outside the C-level runtime artifacts`。
- **strict 搜索：`search.rs:1518-1552` 先把整棵 `source.root` 逐文件复制到临时目录，再 `dispatch(..., snapshot.path(), false, ...)`**；此时 `observe_root=false`，读的是副本，原树不开窗。
- 读回侧：`read.rs:459-472`，排除名单只有 Codex / ClaudeCode / Dsh / Memfiles / HostInstr，**Hermes 不在其中**，所以 `memory_read` 也会对 `source.root` 开窗；只有 strict snapshot 生效时（`snapshot.is_some()`）才不开窗。
- 搜索侧另有一个只读健康检查：`search.rs:968-971` 在 Hermes 的 exact/hybrid 模式下调用 `hermes::source_health(source, Path::new(&source.root))`。**它固定检查活库**，即使本次请求启用了 strict snapshot，也不会跟随副本。

### 1.3 用什么方式观测（快照哈希？mtime？inode？）

`snapshot.rs:1-5` 与 `85-119`：**只 stat，不读内容**，键是 `相对路径 → (len, mtime_nanos)`。无 inode、无内容哈希、无 USN/句柄。

```rust
//! Only `stat`-level data is collected (`path + size + mtime`), never content.
//! A diff proves "something changed in this window"; it never claims who wrote it.
...
entries.insert(rel, (metadata.len(), mtime));   // mtime = duration_since(UNIX_EPOCH).as_nanos()
```

（旁边容易误读的 `root_sha256` 是 **root 路径字符串**的 SHA-256，不是内容哈希：`hash.rs:55-57` `sha256_hex(normalize_root(raw_root).as_bytes())`。）

因此判定链是：`Window::open` 采一次全树 stat → 扫描 → `Window::close` 再采一次 → `diff` → 已存在文件的 `len` 或 `mtime` 变了 = `Modified` = violation（五个 A/B 路径除外，它们连 `Added` 也算）。

两个不会触发违规的例外，读结果时不要误判：

- 前快照里是**零字节**的条目，后来有内容，按 `Added` 处理（`snapshot.rs:53-65`），不判违规；
- 前快照里是零字节、后来消失的条目，直接跳过（`snapshot.rs:70-73`），不判 `Removed`。

### 1.4 strict snapshot 的两个事实

1. **它是逐文件拷贝，不是 SQLite 一致快照**：`snapshot.rs:203-279` 的 `StrictSnapshot::create` 递归 `fs::copy`，跳过 symlink，条目上限 `STRICT_SNAPSHOT_MAX_ENTRIES = 200_000`（`snapshot.rs:16`）、字节上限 512 MiB。主库、`-wal`、`-shm` 分别复制，没有原子性；可能得到"旧主库 + 新 WAL"或"WAL 缺一段"的组合。本机 Hermes home 约 43 万条目，**已经超过 200k 上限**，按当前实现会直接失败。
2. **Hermes 库路径重映射失败会回退开活库**：`read.rs:3354-3365` 的 `remap_configured` 在 strict 副本根下映射不出 `db` 时返回 `None`；`providers/hermes.rs:60-62` 随后 `unwrap_or_else(|| source.db.clone().unwrap_or_default())`，于是**副本读不到就打开配置里的活库**。这条路径既不报错，也不会在返回体里标注"本次读的是活库"，因此**不能宣称 strict snapshot 下读到的是同一份一致数据**。

---

## 2. 本机复现

### 2.1 采集方式

- 二进制：`%USERPROFILE%\.agent-memory\bin\agent-memory.exe`（0.2.4，`install.json` sha256 `67993995…ba1f`）。
- 请求：`memory_search --request @am-req-hermes.json`，`{"query":"hermes gateway","sources":["hermes"],"limit":3}`。
- 交叉验证：PowerShell 循环 8 次 + Python `subprocess` 循环 10 次（原始 UTF-8，避免控制台转码）；`memory_read` 同法 6 + 10 次；全源 3 次；`memory_recent` 3 次。
- 每次记录 `source_status` / `errors` / `side_effects` / 退出码。

### 2.2 结果统计（同一请求，连续执行）

> **测量口径**：下表是**同一个活源、同一台机器、同一小段时间内**的重复测量，用来证明"误报可复现"，**不是**长期发生率。Hermes 的写入频率随 cron/网关活动变化，安静期可以连续通过。

| 批次 | 次数 | `status=error` | 说明 |
|---|---|---|---|
| search（PS 循环） | 8 | 3（run 2/5/6） | 见 §2.3 |
| search（Python 干净管道） | 10 | 3（run 03/05/07） | 见 §2.3 |
| **search 合计（同批短时测量）** | **18** | **6** | 全部 `resolved_mode=legacy`；不表述为长期发生率 |
| read（PS 循环） | 6 | 2（read 05/06，网关/cron 活跃期） | 失败时 `segments: []` |
| read（Python 干净管道，稍后安静期） | 10 | 0 | 见"条件性" |
| **read 合计（同批短时测量）** | **16** | **2** | 与 search 不是同一时间窗，不能合并成统一比率 |
| recent（窗口无关） | 3 | 0 | 9–16 ms |
| 全源 search | 3 | 1（hermes） | 其它源全部 ok |

### 2.3 复现原文（失败样本）

失败样本 A —— 仅一个 cache 文件就足以判违规（`clean-05.json`，逐字）：

```json
{
  "source_status": [
    { "source_id": "hermes", "status": "error", "code": "SIDE_EFFECT_VIOLATION",
      "detail": { "sessions": 2109, "messages": 751, "resolved_mode": "legacy" } }
  ],
  "errors": [
    { "code": "SIDE_EFFECT_VIOLATION",
      "message": "observed root changed outside the C-level runtime artifacts",
      "source_id": "hermes" }
  ],
  "side_effects": [
    { "level": "C", "kind": "runtime_artifact",
      "target": "cache/terminal/hermes-snap-f43d0168c63a.sh", "note": "window_only" }
  ]
}
```

对样本 A 可下的结论：`side_effects[]` 只有这一条，且该路径不在运行时工件白名单、也不在五个 A/B 强制路径中；既然本次判了违规，这条变化必为 `Modified` 或 `Removed`（`Added` 不判违规）。同一次调用 `results=3`，即召回不受影响；CLI 退出码 `10`。

失败样本 B —— 与用户报告形状一致的 7 条 side_effects（`am-hermes-runs/run-06.json`）：

```json
"side_effects": [
  { "level": "C", "kind": "runtime_artifact", "target": ".mcp-discovery.lock", "note": "window_only" },
  { "level": "C", "kind": "runtime_artifact", "target": "am-handoff-watch/readonly-seen.json", "note": "window_only" },
  { "level": "C", "kind": "runtime_artifact", "target": "auth.lock", "note": "window_only" },
  { "level": "C", "kind": "runtime_artifact", "target": "cron/jobs.json", "note": "window_only" },
  { "level": "C", "kind": "runtime_artifact", "target": "cron/output/4c69ae1a6dd4/monitor_last_output.txt", "note": "window_only" },
  { "level": "C", "kind": "runtime_artifact", "target": "kanban/boards/am-pilot/kanban.db-shm", "note": "window_only" },
  { "level": "C", "kind": "runtime_artifact", "target": "kanban/boards/am-pilot/kanban.db-wal", "note": "window_only" }
]
```

对样本 B 能下的结论只有两条：

1. 这 7 条都落在 C-level 记录里，其中两条 `-shm`/`-wal` 会被白名单放行；
2. 本次确实判了违规，所以 7 条中**至少一条**属于违规类（`Modified`/`Removed`，或命中五个 A/B 强制路径，后者的 `Added` 也算）。

**不能**从这份输出定位是哪几条，也不能说是"其余五条全部违规"：白名单放行的条目同样会出现在 `side_effects[]` 里，而且序列化结果没有记录 `ChangeKind`。

失败样本 C —— `memory_read` 整次失败（`am-hermes-reads/read-05.json`，逐字）：

```json
{
  "ok": false,
  "code": "SIDE_EFFECT_VIOLATION",
  "segments": [],
  "truncated": false,
  "warnings": [],
  "side_effects": [
    { "level": "C", "kind": "runtime_artifact", "target": "gateway_state.json", "note": "window_only" },
    { "level": "C", "kind": "runtime_artifact", "target": "kanban/boards/am-pilot/kanban.db-shm", "note": "window_only" }
  ]
}
```

另一次（read-06）：`cron/.tick.lock`、`cron/jobs.json`、`cron/ticker_heartbeat`、`cron/ticker_last_success`、`state/dashboard_clients.heartbeat` → 失败。

`segments: []` 是**所有** `ReadResponse::failure` 的通用形状（`read.rs:196-209`），不特指违规，也不代表 DB 里没有内容。

### 2.4 窗口内出现过的条目

| 条目 | 性质 | 白名单内？ |
|---|---|---|
| `state.db-wal`、`kanban.db-shm`、`kanban/boards/am-pilot/kanban.db-{shm,wal}` | SQLite WAL/SHM | ✅ 是（后缀规则） |
| `state/gateway.heartbeat` | 网关心跳，实测 40 s 窗口内写 1 次 | ❌ 否 |
| `state/dashboard_clients.heartbeat` | 面板客户端心跳 | ❌ 否 |
| `logs/agent.log`（4.4 MB，采样时 19:38:44 仍在追加）、`logs/errors.log`、`logs/gateway.log` | 网关/agent 日志 | ❌ 否 |
| `gateway_state.json`、`channel_directory.json`、`processes.json`、`spawn-ledger.json` | 网关状态快照 | ❌ 否 |
| `cron/jobs.json`、`cron/.tick.lock`、`cron/ticker_heartbeat`、`cron/ticker_last_success`、`cron/output/<job>/monitor_last_output.txt` | cron ticker（秒级） | ❌ 否 |
| `cache/terminal/hermes-snap-*.sh`、`auth.lock`、`.mcp-discovery.lock` | 运行时临时/锁文件 | ❌ 否 |
| `am-handoff-watch/readonly-seen.json` | Hermes 侧 watch 状态 | ❌ 否 |

**能证明的**：这些路径位于 Hermes 的运行时目录，且在本机是小步高频变化；AM 侧打开 DB 的代码是只读旗标（`hermes.rs:56-74`）：

```rust
Connection::open_with_flags(
    &path,
    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
)
```

**不能证明的**：`diff` 只说明窗口内变了，**不提供写入者归因**；因此不能写"全部由 Hermes 写入"，也不能写"没有一条是 AM 写的"。能说的只是"没有找到 AM 写入 home 的代码路径；AM 对 DB 使用只读打开"。

### 2.5 观测成本：成功路径两次全树遍历，DB 错误路径只采前快照

- `memory_search`（hermes）实测 **3.28–3.40 s**；`memory_read` **2.97–3.24 s**；同样数据的 `memory_recent` 只要 **9–16 ms**。
- 原因：**成功路径**上窗口前后各遍历一次整棵 home。实测该 home 有 **约 43.4 万个文件**（`scandir` 计数 433,673；另一种遍历口径 433,120，差异来自目录链接处理），单趟 ~1.45 s → 前后两趟 ~2.9 s，几乎等于整个调用耗时。
- **例外**：搜索侧底层 DB 查询一旦返回 `Err`，`hermes.rs:361-364` 直接 `return map_db_error(...)`，不会走到 `window.close()`；这一次调用**只采集了前快照**，没有第二次 stat、也没有本次的 `side_effects`/`violations`。读回侧则不同：`read.rs:488-511` 无条件先 `window.close()`，再决定返回什么，所以读回在 DB 错误时仍会做第二次遍历。
- 即：观测把**成功**窗口拉长了约一个数量级，因此更容易撞上 Hermes 的写入；这是自增强的误报结构，但不等于"每次调用固定两次遍历"。

---

## 3. 根因判定

### 3.1 为什么是 `legacy` 而不是 `hybrid`

链路（全部可验证）：

1. `sources[].index: false`（配置见 §6）→ `fulltext/build.rs:228-230` 直接跳过：
   ```rust
   if !source.index {
       return BuildReport::skipped(source, "skipped_index_opt_out", "index_false");
   }
   ```
   `config.rs:98-99` 明确：`index` 只决定"`index` 能否刷新该源缓存。Reads are independent."
2. 因此 `%USERPROFILE%\.agent-memory\cache\live\` 下只有 `claude_code / codex / device / dsh / host_mem / opencode`，**没有 `hermes`**（已核）。
3. `fulltext/mod.rs:1271-1273` `index_ready()` 为 false → `search.rs:1202-1207` 不适用（hermes 是 `is_indexable()` 的，`config.rs:74-87`）→ 走 `search.rs:1222-1227`：
   ```rust
   Resolution { mode: if ready { SearchMode::Hybrid } else { SearchMode::Legacy }, ... }
   ```
4. `search.rs:1118-1125` 把结果写进 `detail.resolved_mode = "legacy"`。
5. legacy 扫描 → `search.rs:1413-1424` `observe_root=true` → `hermes.rs:355-359` 开窗 → 整树 stat。

所以 `index: false` **确实**是 legacy 的起因，但机制是"没有可读索引 → auto 退回扫描"；`index:false` 不是让 hermes "变成 legacy 源"，而是让它的索引永远不会被建出来。**开不开观测窗口，是载体与并发语义的问题，不是 `index` 的问题**（见设计稿 §7.2）。

### 3.2 这条告警是"必然"还是"条件"？

**开窗在 legacy 扫描下是必然，判违规是条件；两次 stat 也不是无条件**：

- 必然：每一次 hermes 的 legacy `memory_search` 和 `memory_read` 都会开窗、都会对整棵 43 万文件 home 做 stat。
- 条件：只有 diff 里出现 **已存在** 文件的 `Modified`/`Removed`、或五个 A/B 强制路径的任何变化（含 `Added`）、且不在白名单（`-wal/-shm/-journal/__pycache__/*.pyc`）时才 error。**未知路径的 `Added` 不判违规**。
- 次数：成功路径两次 stat；搜索侧 DB 错误路径只做前一次就提前返回（§2.5）。
- 触发取决于窗口长短与源活跃度：网关/cron 活跃期在**同一小段测量**里出现 6/18；安静期同一请求可连续 10 次全过。这两个数字都是同一活源的短时重复测量，不能外推为长期发生率。

### 3.3 正常 / 需要处理

**判定：配置意义上的"正常误报"，但属于需要处理的缺陷**（本报告不下"数据损坏/未损坏"的结论）。

依据：

1. 违规判定对 **静态源根**（KB vault、device notes）是合理的强不变式；对 **活着的程序 home** 不成立——`snapshot.rs:3-5` 自己写明"diff 只能证明窗口内变了，永远不能声称是谁写的"，而 `classify_changes` 却把"已存在文件变了"直接升级为违约，等于给一个无法归因的观测加上了归因结论。
2. 同一份代码已经承认这个边界：`read.rs:459-468` 的排除名单（Codex/ClaudeCode/Dsh/Memfiles/HostInstr）附带注释"Codex rollouts, Claude Code transcripts and DSH session logs are live append files: an observed-root diff would report the agent's own writes as a contract violation"；`search.rs:1426-1429` 对 Codex home 也写明"also holds `auth.json`, logs and a live append tree"。**Hermes 是同类（SQLite + 日志 + 心跳的活 home），却被漏掉了。**
3. 测试侧对 hermes 无覆盖：`tests/recall_hermes.rs` 没有任何 `side_effect`/`violation` 用例。违规分类在 `tests/recall_read.rs:701-745`（已知 A/B 的 `Modified` → violation，未知 `Added` → 不违规；紧随其后的 `747+` 是窗口真实变化测试），读回失败在 `tests/recall_read.rs:852-900`（遇已知 A/B 变化时 `code == SIDE_EFFECT_VIOLATION`），KB/device 的违规断言在 `tests/recall_kb_device.rs:456-505`。说明 hermes 的开窗行为是顺带继承来的，不是设计决定；D 改造读回路径时必须把这些既有断言纳入回归。
4. 读回路径还有独立的错误遮蔽问题：`read.rs:488-511` 在检查 `outcome` 之前先返回违规码。即使底层是 `REF_STALE`、`DB_LOCKED` 或 `DB_CORRUPT`，最终也只会看到 `SIDE_EFFECT_VIOLATION`。

---

## 4. 影响面

| 问题 | 结论 | 证据 |
|---|---|---|
| 影响其它源召回？ | **不影响**。源间独立，各自一个 `SourceOutcome`；hermes 报错时 kb/opencode/codex/claude_code/dsh 仍 `ok` 且有命中 | 全源 run1：`hermes error`，`kb ok`/`opencode ok`/…，`results` 里是 kb、opencode 的命中 |
| 影响 `memory_recent`？ | **不影响**（recent 不开窗） | `sources=["hermes"]` → `ok`，`sessions=3`，9–16 ms；响应里**没有 `side_effects` 字段**（recent 的键集不含它） |
| 影响 `memory_read`？ | **会影响，且是硬失败** | read 05/06：`ok:false`、`code:SIDE_EFFECT_VIOLATION`、`segments:[]`；安静期 10/10 成功 |
| 让 hermes 不可检索？ | **不会**（搜索仍出结果），但状态与退出码会污染自动化 | 6 次失败的搜索全部 `results=3`；失败那次 `exit=10`、`pagination.sources_incomplete=["hermes"]` |
| 搜索的 MCP `isError`？ | **不会**因 `SIDE_EFFECT_VIOLATION` 置 `isError` | `IS_ERROR_CODES`（`contract.rs:452-465`）不含它 |
| 读回的 MCP `isError`？ | **会**置 `true` | `ops.rs:96-108`：读回 `is_error = !response.ok`；违规时 `ok:false` |
| 退出码 | 搜索：有结果 + 任一 `DEGRADED_STATUSES` 源（`unavailable/unsupported/error/partial/truncated/degraded`）= `10`；无结果 + 任一此类源 = `4`；无结果且全部 `unconfigured` = `3`；否则 `0`。读回：`SIDE_EFFECT_VIOLATION`/DB 错误 = `2`，`REF_*`/`DOMAIN_*` = `5` | `contract.rs:636-679`、`ops.rs:63-116` |
| 额外代价 | 成功路径每次多 ~2.9 s（整树 stat ×2）；搜索侧 DB 错误路径只多 ~1.45 s（×1）；读回错误路径仍是 ×2 | §2.5 |

限定 `sources=["hermes"]` 的检索原文（**ok 时**，`hermes-search-1.json` 摘要）：

```json
"source_status": [
  { "source_id": "hermes", "status": "ok",
    "detail": { "sessions": 2108, "messages": 750, "resolved_mode": "legacy" } }
],
"results": [ /* 3 hits: hermes-sqlite-v1, state.db, locator.message_id 3792 / 3791 / 15647 */ ],
"side_effects": [
  { "level": "C", "kind": "runtime_artifact",
    "target": "kanban/boards/am-pilot/kanban.db-shm", "note": "window_only" }
]
```

**error 时同一请求**（`clean-03.json` 摘要）：

```json
"source_status": [ { "source_id": "hermes", "status": "error", "code": "SIDE_EFFECT_VIOLATION",
  "detail": { "sessions": 2109, "messages": 751, "resolved_mode": "legacy" } } ],
"errors": [ { "code": "SIDE_EFFECT_VIOLATION",
  "message": "observed root changed outside the C-level runtime artifacts", "source_id": "hermes" } ],
"side_effects": [ "kanban.db-shm", "kanban/boards/am-pilot/kanban.db-shm", "state/gateway.heartbeat" ],
"results": 3
```

→ 同一请求、同一秒级数据，两次调用一次 `ok` 一次 `error`，命中数一致。这是"状态标记抖动"，不是"检索不可用"（`memory_read` 除外）。注意 `side_effects[]` 里出现的条目既可能被白名单放行，也可能是违规项，单看这一层无法区分。

顺带记录一个**本次范围外**的现象：全源请求里 `opencode_instr` 稳定返回 `unavailable / KEY_MISSING`（`host_instr configuration: configuration key instructions is missing`），与 hermes 无关，另行处理。

---

## 5. 修复方向：独立评议后的取舍

### A) 扩展 C-level 白名单（不采纳）

要放行的（按实测命中）：`logs/`、`state/`、`cron/`、`cache/`、`am-handoff-watch/` 等前缀，`*.lock` 后缀，以及一批具名 JSON。

问题：

1. `is_runtime_artifact(rel_path)`（`snapshot.rs:122`）**没有 source 上下文**；要按源放宽就得改签名/调用方（`classify_changes` 同时服务 KB、device、docs、opencode），否则 KB/device 的强不变式被一起削弱。
2. 白名单从"2 类后缀 + 1 目录"膨胀成"Hermes 整个 home 的目录清单"，Hermes 一升级/换版本就回归。
3. 把整个 `logs/`、`state/`、`cron/` 判为"预期变化"，等于宣称这些目录里的任何写入都不可疑；这比"观测不到"更弱。

### B) 把告警降级为 warning（不采纳）

做法：`classify_changes` 不再把 `Modified/Removed` 直接升级；或把 `providers/mod.rs:152-166` 的 `violations → ERROR` 限定在 A/B 已知路径。

问题：`SIDE_EFFECT_VIOLATION` 的语义从"已存在载体被改"缩成"已知遥测路径被改"，会**削弱所有源**的只读保证；需要同步 README、`tests/recall_kb_device.rs:456-505` 等断言。长期看，这条不变式会被钝化成永远不触发的装饰。

### C) 取消整树窗口（独立评议否决）

C1（像 Codex/ClaudeCode/Dsh 一样排除 hermes）和 C2（收窄到 `state.db`）都能消掉误报，但评议指出：

- C1 把"活 home"与"活 DB 载体"混为一谈；Hermes 的核心风险不是日志追加，而是**读到的 DB 可能在读取期间被替换或删除**。整树窗口虽然误报，但它至少覆盖了载体；直接取消会把载体保护一起丢掉。
- C2 只缩小范围，没有回答三个更关键的问题：**观测路径与 `open_db` 路径是否同一**、**多条查询是否同一快照**、**违规/DB 错误/`REF_STALE` 是否互相遮蔽**。

### D) 载体级观测（推荐）

D 不取消观测，而是把观测对象从"整棵 home"换成"真正被打开的 SQLite 载体"，并把并发语义写进判据：

1. **载体解析统一**：观测根与 `open_db` 用同一函数解析，保证"观测的路径 = 实际打开的路径"；strict snapshot 下映射失败必须报错，不得回退活库。
2. **三类信号分开**：
   - 合法并发提交（WAL 增长、checkpoint、`-wal`/`-shm` 出现或消失）→ 只记录 C-level，不阻断；
   - 载体身份异常（主库被替换/删除，依据文件身份或 `SQLITE_FCNTL_HAS_MOVED`，不是 len/mtime）→ 阻断性 `SIDE_EFFECT_VIOLATION`；
   - 读取期间的 DB 错误（`SQLITE_BUSY`/`SQLITE_CORRUPT` 等）→ 按原码上抛，不吞、不改写成违规。
3. **一致性**：sessions 与逐会话 messages 放进同一个显式只读事务；不使用 `immutable=1`。
4. **错误优先级**：`REF_*`、DB 错误、载体违规三类信号各自保留，主码按固定优先级选，其余进诊断/次要错误列表，不再互相遮蔽。
5. **strict snapshot 诚实化**：要么用 SQLite 备份 API 取得一致副本，要么明确拒绝；不允许"复制失败就开活库还宣称一致"。

详细设计、错误码/退出码映射、验收矩阵与回滚见 `docs/plans/completed/20261202-hermes-carrier-observation.md`。

---

## 6. 附：hermes 源配置原文与 `index:false` 的关系

`%USERPROFILE%\.agent-memory\recall.json` 中该项（路径以 `<user-home>` 代，其余逐字）：

```json
{
  "source_id": "hermes",
  "kind": "hermes",
  "root": "<user-home>/AppData/Local/hermes",
  "enabled": true,
  "db": "<user-home>/AppData/Local/hermes/state.db",
  "index": false
}
```

关系（完整链路见 §3.1）：

- `index: false` **不等于** "legacy 模式"，也**不影响读取能力**：`config.rs:98-99` 只约束索引刷新。
- 但它使 `agent-memory index` 对 hermes 直接 `skipped_index_opt_out`（`build.rs:228-230`），`cache_root/live/hermes/fts.sqlite` 从未生成。
- `auto` 模式在"索引不可读"时退回扫描（`search.rs:1222-1227`），于是每次 hermes 检索都报 `resolved_mode = "legacy"`，每次都开整树观测窗口。
- 想让 hermes 走 hybrid，需要 `index: true` 且实际执行一次 `agent-memory index --source hermes`；这也会绕开本告警（索引路径不开观测窗口），但属于**用建索引换掉观测**，不是本任务建议的修法——它把问题从"误报"变成"索引与约 181 MB `state.db` 的维护成本"（独立复核时只读计数：`messages` 15,749 行，其中 `active = 1` 5,668 行；以实际库为准）。
- 反过来说，**是否开观测窗口不应由 `index` 决定**：legacy 扫描读的是活 DB，hybrid 读的是派生缓存；两者都需要（不同程度的）载体校验。这一点在设计稿 §7.2 写死。

---

## 7. 证据边界（本报告不声称的事项）

1. **不做写入者归因**：`diff` 只含路径、大小、mtime，不含进程/句柄信息；`side_effects[]` 也不含 `ChangeKind`。因此不能写"全部由 Hermes 写入"或"AM 没有写"。
2. **不做完整性判断**：本报告没有跑 `PRAGMA integrity_check`，也没有比对内容哈希；不能写"没有数据损坏"或"数据完好"。能说的是"DB 以只读方式打开，读取路径没有写语句"。
3. **不把短时批次当长期率**：6/18 与 2/16 是同一活源、短时间、不同批次的重复测量，只证明"可复现"，不证明"33% 的长期失败率"。
4. **不反推具体违规条目**：`side_effects[]` 同时包含白名单项和违规项，序列化又不带变更类型；样本 B 只能说到"7 条中至少一条违规"。
5. **不把 `segments: []` 当内容结论**：它是 `ReadResponse::failure` 的通用形状，可能由违规、DB 错误、`REF_*` 任意一种导致；当前实现还会让违规码遮蔽后两者。
6. **测量环境有限**：所有耗时与文件数来自本机、单次采样；Hermes 活跃度、磁盘缓存、Windows 文件系统状态都会影响数值。

---

## 附录 A：本次只读操作清单

- 读取：源码、`recall.json`、`install.json`、Hermes home 的文件清单与 mtime、`cache/live/` 目录列举。
- 执行：`memory_search` / `memory_read` / `memory_recent`（只读请求）、`Get-Item`/`Get-ChildItem`、Python 的 `os.scandir` 统计与耗时测量、`agent-memory.exe` 自带命令（未运行 `index`）。
- 未做：修改 `recall.json`、改源码、重装/重启宿主、运行索引、写任何 AM 缓存或 Hermes 目录。

## 附录 B：证据文件位置（本机临时目录）

`<user-home>\AppData\Local\Temp\opencode\`
- `am-hermes-clean/clean-01..10.json`（搜索，逐字原文）
- `am-hermes-clean/read-clean-01..10.json`（读回）
- `am-hermes-runs/run-01..08.json`（含 7 条 side_effects 的 run-06）
- `am-hermes-reads/read-01..06.json`（含两次 `ok:false`）
- `am-hermes-1..n`、`am-all-1..3.json`（全源对照）
- `am-hermes-count2.py`、`am-snapshot-cost.py`（43 万文件与单趟 stat 耗时测量）
