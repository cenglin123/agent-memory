# 变更记录

## 2026-12-08

### agent-memory 0.3.3

#### 主要内容
- **索引期脱敏**：写入 `text` / `tool_input` / `tool_output` / `session_titles.title_text` 等正文与标题通道前，掩码 `sk-`、`ghp_`、`github_pat_`、`AKIA[0-9A-Z]{12,20}`、JWT、PEM/PGP 私钥块；`redact` 默认 `true`，`redact_patterns` 可追加正则。
- **输出脱敏**：索引、`scan_fallback`、`legacy`、独立 archive 扫描与 workbuddy/hermes/dsh 直接扫描的所有 `snippet`/`title` 在返回前按全文敏感区间掩码；窗口与私钥块相交即整段替换；`memory_read` 仍返回源原文。
- **索引身份**：`INDEX_SCHEMA_VERSION=5`，`redact-2` 规则指纹参与索引身份；`redact`/`redact_patterns` 变化触发 `redaction_changed` 整源重建，旧明文索引不可查询。
- **源级 `reason`**：`recall.json` 接受可选 `reason`（≤200，推荐枚举），`index-health` 与 `source_status[]` 带出；未知键仍拒绝。
- **统计**：`index --json` 与 `index-health --json` 输出 `redacted_units` / `redacted_fields`，不打印命中内容。
- **已知限制**：`memory_read` 返回源原文（显式读取）；按密钥原文检索不到（预期）；掩码后相邻普通词仍可检索。
- 详见 `docs/releases/0.3.3.md` 与 `am-release-0.3.3.md`。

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
- **索引迁移**：`INDEX_SCHEMA_VERSION` 升到 4（`session_titles`），升级后首次 `index` 自动整源重建；详见 `docs/releases/0.3.2.md` 与 `am-release-0.3.2.md`。
- **已知限制**：`scan_fallback` 下工具/思考内容与侧表正文可能漏召；大 reasoning 可能影响预算；`legacy` 不检索 reasoning。

### 会话标题参与全文检索

#### 变更内容
- 新增 `session_titles`（FTS5，每会话一行）作为会话标题索引，`units.title` 保留为展示副本；`INDEX_SCHEMA_VERSION` 升到 4，旧索引按既有机制整源重建（`index_schema_changed`），重建前查询报 `INDEX_STALE` 并回落扫描
- 查询拆正文通道（`units` 的三个正文列）与标签通道（`session_titles`），标题命中在分页前按会话取一条代表条目；标签通道没有固定 50 会话上限，按全量合格会话取时间端点，`offset` 可翻过任意页；`newest`/`oldest` 先合并正文与标签再切页
- 标题不放进 `units` 行：FTS5 的 bm25 用整行 token 数做长度归一，标题列会按标题长度稀释正文分值（实测把 `s-main`/`s-worker` 的顺序反转，权重 0 也避免不了），因此同一正文语料、同一命中行下正文评分与改前一致
- 短于 trigram 最小长度的词由窄表 `sessions`（每会话一行，索引写入时维护）回答；Claude Code `ai-title`、WorkBuddy AI 标题、Codex 线程标题等宿主标题成为会话标签。标题记录即使不产生 unit 也会刷新标签；无变化轮次不写索引
- 布局迁移改为单事务 DROP + `migration_state=half_migrated` 标记；v3/half 状态在查询与 `index-health` 中一致报告为需重建，不再出现 `index_meta_missing` 或假健康
- 审计返工 B1–B5 与逐条回归见 `title-search.md` §7；文档见 `docs/recall.md`「Session labels are searchable」
- R5：`auto` 的全局时间排序只受有命中的源影响，健康空源不再把顺序拉回轮询；标题代表条目按 `roles`/`session_kinds` 分页选取，不再有固定 64 行截断
- 长/短词回退在索引缺失/损坏/完好三种状态下都遵守 `since`/`until`、`roles`/`kinds`/`session_kinds`；过滤按源记录元数据核验，合规命中保留、违规排除，仅无法核验时披露 `short_terms_unfiltered`/`long_terms_unfiltered`，`partial`/`truncated` 与 `sources_incomplete` 不被改写
- 扫描元数据与索引投影对齐：V1/legacy 读取真实 `role`（缺失不默认 user），OpenCode 工具通道按 `tool_input`/`tool_output` 分类并区分 `tool_output` 的 tool 角色，V2 `session_part` 工具记录参与回退扫描，title=NULL 顶层会话复用 `interactive` 分类
- 回退扫描维持完整扫描投影（不引入 `fallback_scope="text_only"`）；索引缺失/损坏时可能漏召工具/思考内容、内联正文之外独立序号的侧表 `type='text'` 正文，且可能受大 reasoning 字节影响；已知限制见 `docs/recall.md`「scan_fallback 已知限制」
- 损坏索引可修复：`index` 打开缓存前把非 SQLite 内容移为 `<fts.sqlite>.corrupt-<时间戳>` 后重建；`index-health` 的 `index_unreadable` 给出带 `--config`/`--source`/`--rebuild` 的可执行提示，实跑退出 0 并恢复索引

### agent-memory 0.3.1

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`，支持 message / reasoning / function_call / function_call_result、worker 会话与 `memory_recent`
- 统一载体受保护 open（symlink/reparse、Windows 句柄路径、Unix dev+ino），回读增加位置/身份/上下文预算加固，旧 ref 超预算返回 `REF_LEGACY_UNBOUNDED`
- IAD 文档体系与凭据/发布分包闸门文档同步更新；详见 `docs/releases/0.3.1.md` 与 `am-release-0.3.1.md`

### 预算截断与 KB 超时语义

#### 变更内容
- `truncated`（`BUDGET_*`、`KB_TIMEOUT`）不再进入 `errors[]`：仍由 `source_status`、`pagination.sources_incomplete` 与退出码 4/10 表达，`isError` 不变；预算截断是覆盖率限制，不是失败。`partial`（如 `CONTENT_UNRESOLVED`）仍保留在 `errors[]`。
- KB 子进程硬超时上限可配：`interpreter.kb.timeout_ms`（默认 18000，范围 1000–120000），仍受 `max_elapsed_ms_per_source - 2000` 约束；超时 `detail.budget` 带 `truncated`、`retryable`、`retry_after_ms`。
- archive 预算截断 `detail.budget` 增加 `truncated`、`scanned_records`、`total_records`；默认 32 MiB 与 20 s 预算不变。
- 实测与取舍记录：`source-noise.md`。

## 2026-12-06

### 初始化文档体系

#### 变更内容
- 按 IAD large+git 拆分 README 到 docs 专题；新增 AGENTS/STRUCTURE/治理/审计/脚本；迁移映射见 docs/migration-map.md

### WorkBuddy 会话源

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`：索引 message / reasoning / function_call / function_call_result，支持 lexical、full-text exact、readback、`memory_recent` 与 worker 会话分类；格式与差异见 `docs/recall.md`，实现与测试矩阵见 `workbuddy-provider.md`
- 审计修复：统一载体校验（symlink/reparse/布局/worker 文件名），ref 增加 `record_offset`/`record_len` 并直接定位，回读校验 session/message 身份并按 `max_bytes` 限制上下文；详见 `workbuddy-rework1.md`
- 第二次审计修复：所有读入口共用受保护 open（Windows 句柄最终路径、Unix fstat dev+ino），上下文回读增加累计扫描预算并只读取目标附近区域；详见 `workbuddy-rework2.md`
- 第三次审计修复：旧格式 ref 的上下文回读同样受累计扫描预算约束，无法在预算内定位返回 `REF_LEGACY_UNBOUNDED`，不退回全文件扫描；详见 `workbuddy-rework3.md`

---
