# 索引期脱敏（AM-INDEX-REDACTION-20261208）

## 8 行摘要

1. 凭据在写入索引前被替换为定长掩码；`units` 三通道、`sessions`（含所有标题写入路径）、`session_titles`、`conversation_units.title` 均不含原文。
2. 默认覆盖 `sk-`、`ghp_`、`github_pat_`、`AKIA`、JWT、PEM/PGP 私钥块（含未闭合块）；`redact_patterns` 只能追加，不能关闭默认集合。
3. `recall.json` 新增 `redact`（默认 `true`）与 `redact_patterns`；`redact:false` 是显式风险开关；开关或 patterns 变化触发 `redaction_changed` 整源重建。
4. `doc_digest`、`index_sha256`、`text_sha256` 按掩码文本计算，同一会话重复索引摘要稳定、幂等。
5. `range_sha256` / `row_sha256` 保留按源文本计算的单向哈希，`memory_read` 因此仍返回原文。
6. `index --json`（每源与顶层）和 `index-health --json` 输出 `redacted_units` / `redacted_fields`，不泄露命中内容。
7. `INDEX_SCHEMA_VERSION` 升到 5，旧索引自动重建；脱敏身份进入索引 `meta`，修复 `redact:false→true` 复用旧明文的问题。
8. 新增 11 个集成测试与 14 个单元测试；搜索结果（index / scan_fallback / legacy / provider 直扫）的 snippet/title/related.title 统一掩码，片段窗口按全文敏感区间校验；全量 `cargo test --offline --tests` 通过。

## 设计

索引是源数据的第二份副本，且可被任何能读缓存的人检索；源里粘贴过的密钥因此
不能进入索引。脱敏放在唯一的写入口 `fulltext::build::Writer::insert`：

1. 对 `unit.text` 与 `unit.title` 调用 `Redactor::redact`；
2. 用**掩码后**的副本计算 `doc_digest`、`doc_key` 比较、`index_sha256`、
   `conversation_units.text_sha256`；
3. 掩码后的 `title` 才写 `sessions`，`sync_session_titles` 由 `sessions` 派生，
   因而标题索引天然是掩码后的；
4. 向量缓存从 `conversation_units`（掩码标题）与 `units.text`（掩码正文）构建，
   派生数据同样不含明文。

所有 builder（opencode / jsonl / dsh / hermes / files / docs / memfiles /
host_instr）共享该 Writer，归档回退 `fallback.rs` 也走同一入口。`sessions` 的
**所有**写入路径（`Writer::remember_session_label`、`refresh_sessions`、
`refresh_session_labels`、归档回退 `remember_session_row`）都在写前掩码；标题
比较（`update_session_columns`、`dsh_title_changed`、`refresh_session_labels`）
也在掩码后比较，避免每轮把「原文 ≠ 掩码值」误判为改名而重复重投影。

### 重建身份

`redact` 布尔与 `redact_patterns` 的规范化指纹（含规则版本）写入索引 `meta`，
并纳入 `rebuild_reason`。因此：

- 新 schema（5）的旧索引自动重建；
- `redact:false → true` 或 patterns 变化返回 `reason = redaction_changed`，整源
  重建并清掉此前明文，不会返回 `unchanged`；
- 重建完成前，`open_for_query` / `index_state` / `index-health` 把这种索引判为
  `stale(redaction_changed)`，`memory_search` 不会从旧明文索引作答。

### 为什么 `range_sha256` / `row_sha256` 仍按源文本

`memory_read` 用这两个指纹校验回读的源片段（`read.rs`）。若改为按掩码计算，
回读会与源不匹配，违反「`memory_read` 返回原文」。二者是 SHA-256 单向哈希，
不含可恢复明文，也无法被 `LIKE '%原串%'` 命中，因此保留源侧计算；所有**可逆/可
读**的文本列与文本摘要都按掩码计算。

## 模式与掩码

组合成一个正则，常见路径只做一次 `is_match`；无命中时零分配。

| 模式 | 掩码 |
|---|---|
| `-----BEGIN … PRIVATE KEY …-----.*?-----END … PRIVATE KEY …-----`（跨行） | `private-key-****` |
| 未闭合的 `-----BEGIN … PRIVATE KEY …-----`（掩到正文末尾） | `private-key-****` |
| `eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}` | `jwt-****` |
| `sk-[A-Za-z0-9_-]{16,}`（须为 token 起点） | `sk-****` |
| `ghp_[A-Za-z0-9]{20,}` | `ghp_****` |
| `github_pat_[A-Za-z0-9_]{20,}` | `github_pat-****` |
| `AKIA[0-9A-Z]{12,20}` | `AKIA****` |
| `redact_patterns[]`（调用方正则） | `redacted-****` |

掩码是定长常量，保证同一输入重复构建产生相同字节与摘要。JWT 与私钥块先于
`sk-` 匹配，避免短 token 把整块切碎；`sk-` 要求前面不是标识符字符，
`disk-image-with-a-long-name` 不会被误伤。私钥块同时覆盖 PGP
`… PRIVATE KEY BLOCK-----` 与未闭合的 `BEGIN`。

### 掩码样例（假 key）

| 输入 | 索引内 |
|---|---|
| `token sk-abcdefghijklmnopqrstuvwx tail` | `token sk-**** tail` |
| `ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345` | `ghp_****` |
| `github_pat_11ABCDEFG0123456789_abcdefghijklmnop` | `github_pat-****` |
| `AKIAIOSFODNN7EXAMPLE` | `AKIA****` |
| `eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk` | `jwt-****` |
| `-----BEGIN RSA PRIVATE KEY-----\nMIIE…\n-----END RSA PRIVATE KEY-----` | `private-key-****` |

短前缀（`sk-short`、`AKIA123`）不匹配，避免误伤正常文本。

## 配置

```json
{
  "redact": true,
  "redact_patterns": ["INTERNAL-[0-9]{4}"]
}
```

- `redact` 缺省 `true`；显式 `false` 才关闭，文档已标注风险。
- `redact_patterns` 为追加正则；空串 → `empty_value`；无效正则 →
  `invalid_pattern`；可匹配空串 → `empty_match_pattern`（防止掩掉整段正文）。

## 统计

- `redacted_units`：索引中至少一个字段被掩码的 unit 数。
- `redacted_fields`：索引中被掩码的字段值个数（正文/标题各计一次）。
- 每行在 `doc_keys.redacted_fields` 记录 0/1/2，构建收尾时对该窄表求和，因此
  删除行会自动扣减，增量构建也不会把计数冲成 0（不会重扫 FTS5 正文）。
- 位置：`index --json` 的每个 `sources[]` 与顶层聚合；`index-health --json` 顶层；
  同时持久化在 `meta.redacted_units` / `meta.redacted_fields`。
- 计数基于 unit：仅标题、无可投影消息的会话标题虽被掩码，但不计入这两个数。
- 命中内容从不打印。

## 测试矩阵（可证伪）

文件：`agent-memory/tests/recall_redaction.rs`（合成 OpenCode 会话，含标题、
user 正文、tool input、tool output、reasoning、私钥块）。

| 断言 | 方法 |
|---|---|
| 索引 0 明文 | 遍历 `sqlite_master` 全部表（含 FTS5 shadow 表）与全部列，`instr(CAST(col AS TEXT), 原串) > 0` 必须 0 命中，覆盖 6 类样本 |
| 标题路径 0 明文 | fixture 含一个「标题有密钥、零消息」的会话；`sessions` / `session_titles` / shadow 表均 0 命中，按密钥检索 0 结果 |
| 掩码确实写入 | 索引内可搜到 `sk-****`、`private-key-****` |
| 不误伤相邻词 | `needlealpha` / `needleadjacent` / `needleout` / `needlekey` 各命中 1 条 |
| `memory_read` 返回原文 | 用命中 ref 回读，segment 文本含原始 `sk-` 串 |
| 重复索引幂等 | 第二次 `index` 状态 `unchanged`，`source_digest` 前后相等 |
| `redact:false` 对照 | 配置关闭后索引内能搜到原串，证明上述断言不是恒真 |
| 搜索输出 0 明文 | `exact` / `auto` / `legacy` / 索引 stale 后的 `scan_fallback` 均断言返回 JSON 中 0 明文；`legacy` 与独立 `archive` 词法扫描各用「私钥块 + 前后 200 字符」的 fixture，窗口落在块前/块中/块尾/块后四种位置，片段均 0 明文 |
| 窗口不泄漏私钥正文 | `text.rs` 单元测试覆盖 sk/ghp/JWT 的窗口前、中、尾、后四种位置；私钥块 `BEGIN` 在窗口外时整段片段替换为 `private-key-****` |
| 开关回切触发重建 | `redact:false` 建索引 → 改 `true` 再 `index`：`rebuilt`、`reason=redaction_changed`、索引与检索结果不再含原串 |
| 计数正确 | 构建报告与 `index-health --json` 的 `redacted_units/fields` 一致 |
| 自定义模式与校验 | 合法模式被接受；坏正则/空串/空匹配被拒绝 |

另有 `redact.rs` 单元测试：6 类默认模式逐一掩码、AKIA 12/14/16/20 四种长度与单独前缀不误伤、相邻词保留、无命中借用原文、多命中计数、关闭态、短前缀不误伤、`disk-…` 不被误伤、PGP 与未闭合私钥块、自定义模式不重新引入默认密钥、空匹配模式拒绝。

## 性能影响

- 每个字段一次组合正则扫描：`replace_all` 无命中时返回借用，不再先 `is_match`
  再替换，干净文本零分配、单次扫描。
- 组合正则首字符是可枚举字面量（`-`、`e`、`s`、`g`、`A`），Rust `regex`
  的前缀/多字面量预过滤会在绝大多数“无命中”块上直接跳过。
- `Writer::insert` 用 `doc_digest_with(text,title)` 直接对掩码值求摘要，不再克隆
  整个 `Unit`；只有真正命中的字段才产生新字符串。
- 估计对 40 万 unit 的全量重建增加 **约 0.3–1.5 秒**（约 400 MB 文本，单次匹配
  0.2–1 GB/s 量级），相对 FTS5 trigram 建表（通常数十秒到分钟级）可忽略。
- 增量构建只处理变化的 unit；标题比较已按掩码值进行，不会因为“标题含密钥”
  每轮误判为改名而重复重投影。
- 未做 40 万 unit 实测（本机测试集为合成小样本）；发布前可在部署侧用
  `index --rebuild` 前后 `duration_ms` 对比校正该估计。

## 变更面

- `agent-memory/src/recall/fulltext/redact.rs`（新增）
- `agent-memory/src/recall/fulltext/build.rs`（Writer 掩码、所有 sessions 写入掩码、脱敏身份、计数、meta）
- `agent-memory/src/recall/fulltext/fallback.rs`（归档会话标题掩码）
- `agent-memory/src/recall/fulltext/mod.rs`（模块、meta 字段、doc_keys 计数列、schema 5）
- `agent-memory/src/recall/fulltext/freshness.rs`（health 计数）
- `agent-memory/src/recall/config.rs`（`redact` / `redact_patterns`）
- `agent-memory/src/bin/agent-memory.rs`（`index --json` 聚合计数）
- `agent-memory/tests/recall_redaction.rs`（新增测试）、`tests/recall_title.rs`（schema 版本改用常量）
- `docs/recall.md`、`docs/CHANGELOG.md`

未升版本、未发布、未装机；未改部署侧配置。
