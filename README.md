# agent-memory（记忆底座）

本机跨宿主的历史记忆与知识库检索底座：Rust 实现，提供 `memory_search` / `memory_read` / `memory_recent` / 开场简报（brief），通过 MCP 暴露给 Claude Code、OpenCode、Codex、DSH、Hermes 等宿主，并把索引与运行时留在本机。

本仓是 agent-memory 的**独立源码仓**。原 `20260703-agent智能体使用套装整理` 套件只保留发布产物（`assets/dist/agent-memory`）与安装/校验脚本；需要源码时按 `git pull` 取回。

## 目录

```
agent-memory/            Rust crate（src、tests、build、docs、Cargo.*）
assets/skills/agent-memory/   随项目分发的 Skill（SKILL.md + references）
assets/scripts/          安装、离线校验、谱系校验与共享函数
assets/dist/agent-memory/     发布产物（agent-memory.exe + build-manifest.json；exe 不入库）
```

布局与套件内的相对路径一致，`build/build-release.ps1` 与 `61/62/63` 脚本无需改动即可在本仓根目录运行。

## 构建与测试

```powershell
cd agent-memory
cargo fmt --check
cargo test --offline --tests        # 79 个集成测试目标，离线可跑
```

工具链钉定在 `agent-memory/rust-toolchain.toml`（1.99.0 / x86_64-pc-windows-msvc），发布构建使用静态 CRT：

```powershell
powershell -ExecutionPolicy Bypass -File agent-memory/build/build-release.ps1
```

产物：`assets/dist/agent-memory/agent-memory.exe` + `build-manifest.json`（含工具链、源码树哈希、二进制 SHA-256、谱系提交）。

## 安装

```powershell
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1 -CheckOnly
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1
```

安装目标：`%USERPROFILE%\.agent-memory\bin\agent-memory.exe`，运行时根 `%USERPROFILE%\.session-evidence`，配置 `%USERPROFILE%\.agent-memory\recall.json`。

在同一份 `recall.json` 中可显式配置 Hermes 等来源，由默认 `agent-memory` MCP 提供访问，无需为单个来源另建 MCP 条目。每个 `sources[]` 条目的 `index` 是可选布尔值，默认 `true`；设为 `false` 时，定时和手动 `index` 均跳过该源的全文及向量缓存更新（报告 `skipped_index_opt_out`）。这个开关不改变 `enabled`、读取权限或只读工具的行为，也不控制独立的 Archive 采集与回放。无可用索引时，查询按既有规则回退或报告覆盖限制。

替换正在被宿主进程占用的二进制时，安装器会拒绝；先保存并退出宿主，不要强杀。

## 与套件、与两个 SKILL 的边界

- **套件**：只消费发布产物。套件内的 `agent-memory/` 是本仓的检出目录（`git pull` 更新），不参与套件自身的提交。
- **init-kb-harness**：产出知识库与 `.meta/summaries/**`；本仓的 grounding 读取其 frontmatter `source`。
- **init-agent-docs**：定义 `AGENTS.md` / `.meta` / `docs/plans` 等结构；本仓把这些作为可索引的文档面。

这些是**数据契约**，不是代码依赖。契约变更（目录、frontmatter、会话来源格式）必须同时更新本仓文档与两个 SKILL，并按契约版本标注。

## 设计状态：Hermes 载体级观测（D 方案）

设计稿：`docs/plans/active/20261202-hermes-carrier-observation.md`（v3）。本期只在 **Windows** 上承诺 `identity:"verified"`；**Unix 明确为 `unknown`**，只保留 O1/O3 能确认的 `replaced`/`missing`/`outside_root`，不阻断实现，Unix 身份绑定另立设计。

### 0.3.0（Stage 3B：`audit-tcf` 只读校验器与 TCF 工作态规范）

- 新增只读子命令 `agent-memory audit-tcf`（`src/grounding/tcf.rs`），不修改既有 grounding / recall（`contract_version = 4`）/ learning（`learning.db`）schema 与契约。
- 面向 `<workspace>/.am-context/<task_id>/main.tcf.md` 与 `actors/<actor_id>.tcf.md` 执行只读机械验真：无跟随父句柄相对打开（Windows `NtCreateFile` + `FILE_OPEN_REPARSE_POINT` / Unix `openat` + `O_NOFOLLOW`）、128 位 Windows `FileIdInfo` / Unix `(dev, ino)` 身份与目录包含校验、`nlink == 1` 与 `.am-context` 自证拒绝；以本地常规文件系统白名单判断文件长度元数据（`st_size`）是否可信（元数据不可信的文件系统仍可在预算内有界实读），单个来源文件最多接受 4 MiB，累计读取上限为 64 MiB，EOF 探测计入累计读取量。
- 采用 UAX #15 线性 NFKC 全串投影与 O(N) 标识符消歧，独立按单条 `file:<rel>[#L<start>[-L<end>]]` 引用核验 6 类机械实体（`Date > Version > NumberWithUnit > Count > Identifier > BareNumber`）；传入 `--learning-root` 时通过自定义只读 SQLite VFS（`tcf_ro_nocreate` 兼顾活 WAL `?readonly_shm=1`、`tcf_ro_locked_immutable` 兼顾大库共享锁一致快照、Unix 非阻塞 FIFO 防护及隔离 CLI 进程初始化钩子）执行单快照 `rejected` 结论精确防复燃校验。
- 新增 15 类离线回归夹具（`tests/audit_tcf.rs`）与 Skill 指南 `assets/skills/agent-memory/references/working-context.md`（含冻结行文法、单协调者串行四步交接协议与三层防污染纪律）。

### 响应契约 v4（OpenCode 索引覆盖、新鲜度与会话导出）

- `contract_version` 由 3 升到 4；旧客户端忽略未知键。
- OpenCode V2 索引纳入 `session_part` 的 `tool`（input/output）与 `reasoning` 通道（`projector-4-opencode-parts`），`doc_keys` 窄表升至 v3 并保留 11 个 part 元数据列；`reasoning` 默认在 `memory_search` 词法/混合通道中隐藏（`detail.exact.reasoning_excluded: true`），仅显式指定 `kinds` 时返回。
- 搜索告警闭集新增 `WARN_INDEX_KIND_STALE`（需源侧探针证实通道缺口）；v2 `recall.json` 新增可选顶层 `freshness` 阈值块。
- 新增只读 `agent-memory index-health`（四态状态机：`old` / `migrated_only` / `rebuild_failed` / `ready`，用于查询、`index-health` 与索引模式 `session export` 门禁，`session restore` 仅在结果中报告 `index_state`）、`<cache_root>/index.lock` 单写者锁，以及流式 `agent-memory session export`（`--include-blobs` 为保留未实现参数，恒返回 `UNSUPPORTED_OPTION` 退出 3）与连接身份绑定的 `session restore`（含 `--repair-parts`，配置源库及其别名恒拒写 `TARGET_IS_CONFIGURED_SOURCE` 退出 5）。

### 响应契约 v3（Hermes 载体级观测）

- `contract_version` 由 2 升到 3；旧客户端忽略未知键。
- `memory_read` 新增：失败 secondary 的 `diagnostics[]`（≤8 条，含 `suppressed` 计数）与顶层 `detail.carrier`（身份、`signals[]`、`writer_activity`、`after_sampling`、`aux`）。两者为空/不适用时省略，非 Hermes 响应的键集不变。
- 搜索/健康检查的载体证据在 `source_status[].detail.carrier`；缓存命中另带 `cache:"unverified"`、`health:"ok"`。
- 新增错误码 `BUDGET_ROWS`（行数预算；`status=truncated`）；`BUDGET_BYTES`/`BUDGET_TIME` 保持不变。
- Unix 的载体身份固定为 `detail.carrier.identity:"unknown"` + `reason:"carrier_identity_unverified_unix"`，不阻断（`identity_strict` 可转 `DB_UNAVAILABLE`）；Unix 永不输出 `verified`。
- 搜索的 `errors[]` 每源只放一条 primary；secondary 只在 `detail.carrier.signals[]`。读回失败时 `ok:false` ⇒ MCP `result.isError:true`；搜索/recent 的 `isError` 仍只覆盖 9 个请求/ref 码，失败判断需同时看 `status`/`code`/退出码。

## 许可

见 `agent-memory/LICENSE` 与 `agent-memory/NOTICE`（上游 cc-switch v4.0.20 session_manager，MIT）。
