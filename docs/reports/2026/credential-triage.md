# 凭据命中定性（credential-triage）

- 任务：AM-CREDENTIAL-TRIAGE-20261206
- 日期：2026-12-06
- 机器：本机（Windows，PowerShell 5.1）
- 运行时根：`<user-home>\.session-evidence`
- 已安装 CLI：`agent-memory 0.3.0`（`<user-home>\.agent-memory\bin\agent-memory.exe`）
- 性质：**只读**。未删除数据、未改索引、未改配置、未重新索引；仅让 `90-audit` 在 `%TEMP%` 生成并删除了一次规则文件。

## 摘要（6 行）

1. **结论：必须修。** 命中里确有真凭据，且已进入当前启用的 live FTS；不是纯误报。
2. **真凭据数量（按审计规则）：** 31 个唯一值 = 13 个 API key / secret / cookie + 18 个已过期 JWT；占 380 个唯一命中值的 8.2%，按命中次数为 158/1277（12.4%）。
3. **其中当前可能仍可用：** 13 个（DeepSeek ×7、OpenAI ×1、Xiaomi MiMo ×1、OpenCode Go ×1、Alibaba ×1、client-session secret ×1、ifdian cookie ×1；未做联网有效性验证）。
4. **影响面：** 22 个归档对象含真凭据；13/13 个 API/secret 在 live FTS 内容表命中，`memory_search` 可召回；`read`/源 JSONL 可原样导出。归档源本身未启用检索，但同内容位于启用的 claude/codex/dsh 源。
5. **规则外还有：** 同一归档的 `auth.json` dump 另含 7 个规则未覆盖的真凭据（Anthropic OAuth ×2、OpenAI refresh、ZAI、MiniMax、OpenRouter、Moonshot/Kimi），`credentials.yaml` 另含 Qwen；归档内非 JWT 真凭据合计至少 **21 个**。
6. **建议：** 立即轮换/吊销；捕获与索引前按敏感路径 + 凭据模式脱敏（`.credentials.yaml`、`auth.json`、`*.env`、`*.pem`）；放宽审计规则并按“唯一值/来源/字段”报告；`scrub` 只做完整性校验，不能用于脱敏。

---

## 1. 方法与统计口径

### 1.1 执行的命令

```powershell
# 1) 套件审计（PS 5.1）
powershell.exe -NoProfile -ExecutionPolicy Bypass `
  -File C:\Project\agent-suite\assets\scripts\90-audit.ps1 `
  -AgentMemoryOnly -AllowArchivedData

# 2) CLI 对象扫描（与 90 使用同一组规则）
agent-memory audit-scan --root <user-home>\.session-evidence --patterns @rules.json
```

`90-audit` 本机结果为 exit 1，但失败项是「构建谱系」与「OpenCode 插件与套件不一致」，与凭据无关；凭据项本身是 **WARN**。

### 1.2 实现定位：规则、位置、口径

**规则单一来源：** `agent-memory-common.ps1` → `Get-AgentMemoryCredentialRules`。四条规则：

| 规则名 | 匹配模式（正则原文) |
|---|---|
| `assigned-secret` | `(?i)\b(api[_-]?key\|secret\|client[_-]?secret\|password\|passwd\|credential\|access[_-]?token\|refresh[_-]?token\|auth[_-]?token\|private[_-]?key\|session[_-]?key\|bearer)\b["']?\s*[:=]\s*["']?([A-Za-z0-9_\-\.\/\+]{12,})` |
| `known-key-prefix` | `(?:sk-[A-Za-z0-9]{16,}\|ghp_[A-Za-z0-9]{20,}\|github_pat_[A-Za-z0-9_]{20,}\|xox[baprs]-[A-Za-z0-9-]{10,}\|AKIA[0-9A-Z]{16})` |
| `private-key-block` | `-----BEGIN [A-Z ]*PRIVATE KEY-----` |
| `jwt` | `\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}` |

**两个使用点（均在 `90-audit.ps1`）：**

1. **交付物文本扫描（FAIL）**：`Get-AgentMemoryCredentialHits` 对每个文件逐行匹配；每行命中第一条规则后 `break`，Detail 只给 `path:line [rule]`，返回 `hits` 数组。覆盖 152 个交付文件 + `install.json` + `config.local.json`。
2. **运行时对象扫描（WARN）**：调用 `agent-memory audit-scan`，把同一组规则（JSON）传给 Rust；`src/audit_scan.rs` 对每个对象解码后流式匹配（64 KiB chunk + 64 KiB carry），**每个对象每条规则最多计一次**，只返回计数，不返回任何内容。

**因此：**

- `hitsByRule` 是**对象数**（同一对象同一规则只算 1），不是匹配次数；`60/176/8/4` 加起来是 248 个“对象×规则”对。
- `filesWithHits=221` 是“至少命中一条规则的对象数”，不是文件数（对象可能是 sqlite chunk / 整文件 / 压缩 JSONL）。
- 真实出现次数 1,277、唯一值 380 需要独立逐次扫描才能得到；`audit-scan` 本身给不出这两个数。

### 1.3 三种计数不是一回事

| 口径 | 本机值 | 含义 |
|---|---:|---|
| `objects` | 6,395 | 归档对象总数（1,188 明文 + 5,207 `.zst`） |
| `filesWithHits` | 221 | 至少命中一条规则的**对象数** |
| `hitsByRule` | 248 | （对象 × 规则）对：60 + 176 + 8 + 4；**同一对象每规则只计一次** |
| 实际匹配次数 | 1,277 | 逐次 `finditer` 计数（679 + 451 + 76 + 71） |
| 唯一凭据值 | 380 | 按值 SHA-256 去重（规则内 382，2 个值跨两条规则命中） |

部署侧两轮 `5176/412/35` 与 `5177/405/10`、原审计 `242/3065` **无法在本机复现**，因为分母不同（对象 / 对象×规则 / 匹配次数 / 唯一值 / 人工确认值），且不同时间的归档对象数不同。建议后续固定输出上表五个字段，不再用单个数字代表“命中”。

本机 `audit-scan` 与独立逐次扫描完全对齐：`filesWithHits=221`，对象级 `60/176/8/4`，说明统计口径一致，差异只在“是否按出现次数/唯一值展开”。

就“真凭据”而言，本机结果与部署侧 `35 / 10` 是同一量级：按规则唯一值计 31（含 18 个过期 JWT），只算非 JWT 且含规则外发现则至少 21；差异主要来自是否把过期 token、规则外 `auth.json` / `credentials.yaml` 计入。部署侧的 `5176/5177` 若为匹配次数，则本机是 1,277（对象更少或过滤更严），不能直接比较。

---

## 2. 按规则的分类统计

| 规则 | 命中次数 | 唯一值 | 命中对象 | 真凭据（次数 / 唯一值） | 形似误报（次数 / 唯一值） | 无法判定 |
|---|---:|---:|---:|---:|---:|---:|
| `assigned-secret` | 679 | 81 | 60 | 19 / 4 | 650 / 76 | 10 / 1 |
| `known-key-prefix` | 451 | 281 | 176 | 79 / 11 | 372 / 270 | 0 |
| `jwt` | 76 | 19 | 8 | 60 / 18（均已过期） | 16 / 1 | 0 |
| `private-key-block` | 71 | 1 | 4 | 0 | 71 / 1 | 0 |
| **合计** | **1,277** | **380** | **221** | **158 / 31** | **1,109 / 348** | **10 / 1** |

> 说明：`真凭据` 中的 18 个 JWT 全部已过期（最早 2024-11，最晚 2026-10-20），仍属于“真实签发的 token 被写进会话”，但不是当前可直接使用的凭据。当前可能仍可用的是 13 个非 JWT 值。

### 2.1 误报构成（为什么 87% 是噪声）

- `assigned-secret` 650 次误报：408 次是函数调用（`credential = parse_basic_credentials(...)`）、209 次是属性/成员引用（`privateKey: this.privateKey`）、13 次是占位/测试串（`GEMINI_API_KEY`、`SENTINEL_CREDENTIAL-2`、`replace-me-with-a-secret`）、其余为 PowerShell/JS 标识符。
- `known-key-prefix` 372 次误报：287 次在 Codex `encrypted_content` 的 base64url 随机串里偶合 `sk-`；70 次在未逐记录映射的压缩 JSONL 随机块；4 次在图片 base64；6 次是测试向量；2 次是英文单词 `task-level` 中的 `sk-level` 片段；其余 3 次为随机文本/哈希片段。
- `jwt` 16 次误报：同一个测试 JWT（`eyJhbG…_123-x`）被 16 条规则/记录重复命中。
- `private-key-block` 71 次全部是 JS 模板字符串：`key.pem = \`-----BEGIN PRIVATE KEY-----\n${...("base64")}...\``，没有真实 PEM 正文。

### 2.2 规则内脱敏样例（每组 2–3 条）

| 规则 | 判定 | 脱敏样例 | 上下文 |
|---|---|---|---|
| `assigned-secret` | 真凭据 | `api_key: sk-254***807948` | Claude 用户消息中粘贴的 provider 配置 |
| `assigned-secret` | 真凭据 | `secret: wVLxwd***C-6BE4` | dsh 工具读取 `.dsh/.credentials.yaml` 的 client-session secret |
| `assigned-secret` | 误报 | `privateKey: forge.***romPem` | JS/PKI 库代码 |
| `known-key-prefix` | 真凭据 | `DEEPSEEK_API_KEY=sk-59e***40875a` | Codex 会话中的环境变量 dump |
| `known-key-prefix` | 真凭据 | `OPENCODE_GO_API_KEY: sk-w35***MFFc3C` | dsh 读取 `.credentials.yaml` |
| `known-key-prefix` | 误报 | `sk-4DQ***XeMq0r` | Codex `encrypted_content` 随机 base64url |
| `jwt` | 真凭据（已过期） | `eyJhbG***CUBpKI` | rag-knowledge-base 管理端 `localStorage` token |
| `jwt` | 真凭据（已过期） | `eyJhbG***3bQRl4` | Codex 会话中的 OpenAI OAuth access token |
| `jwt` | 误报 | `eyJhbG***_123-x` | 代码中的测试 JWT |
| `private-key-block` | 误报 | `-----B***Y-----` | JS 模板字符串生成 PEM |

以上掩码均为“前 6 字符 + `***` + 后 6 字符”；短于 14 字符的值只保留前 2/后 2。未输出完整值。

---

## 3. 真凭据清单（脱敏）

### 3.1 非 JWT：13 个唯一值 / 98 次规则命中

| # | 掩码 | 类型 | 次数 | 主要来源（归档字段） |
|---:|---|---|---:|---|
| 1 | `sk-bc1***b7b612` | DeepSeek API key | 16 | codex `response_item.payload.content[0].text`（用户消息） |
| 2 | `sk-d8e***cbc30d` | DeepSeek API key | 16（known 13 + assigned 3） | codex `payload.output` / trial 脚本 |
| 3 | `sk-254***807948` | DeepSeek API key | 20（known 12 + assigned 8） | claude `message.content[0].content`（粘贴的 provider 配置） |
| 4 | `sk-w35***MFFc3C` | OpenCode Go key | 12 | dsh 工具结果（`.dsh/.credentials.yaml`） |
| 5 | `sk-59e***40875a` | DeepSeek API key | 8 | codex `payload.output`（env dump） |
| 6 | `sk-83d***c99c59` | DeepSeek API key | 8 | dsh 工具结果（`.dsh/.credentials.yaml`） |
| 7 | `sk-e1f***4398b5` | DeepSeek key（经 `ANTHROPIC_AUTH_TOKEN`） | 4 | codex `payload.output` |
| 8 | `sk-Dao***PpGjCK` | OpenAI API key（51 字符） | 2 | codex `payload.output[1].text` |
| 9 | `sk-cr2***mz2ib0` | Xiaomi MiMo key（51 字符） | 2 | claude 用户消息（`MISC_LLM_API_KEY`） |
| 10 | `sk-a13***fd00f6` | DeepSeek API key | 1 | codex 工具输出（`auth.json` dump） |
| 11 | `sk-729***be6d06` | Alibaba key | 1 | codex 工具输出（`auth.json` dump） |
| 12 | `wVLxwd***C-6BE4` | client-session secret（43 字符） | 6 | dsh 工具结果（`.dsh/.credentials.yaml` 的 `records.*.payload.secret`） |
| 13 | `7bdcf6***222457` | ifdian.net `auth_token` cookie（47 字符） | 2 | codex `payload.output[1].text`（PowerShell 下载脚本） |

> 有效性未联网验证；只按格式、上下文和来源判定。第 2 条出现在 `$trialSecretPath` 试用脚本中，可能是临时密钥，但值本身是真实格式，仍按真凭据计。

### 3.2 JWT：18 个唯一值 / 60 次命中（全部已过期）

| 类别 | 唯一值 | 次数 | 过期时间范围 | 备注 |
|---|---:|---:|---|---|
| 本地 rag-knowledge-base 管理端 token（HS256，`sub=admin`） | 9 | 44 | 2026-10 前 | 测试/本地系统，含 `role/tv/user_id` claims |
| GitHub `private-user-images` / `release-assets` 签名 URL | 7 | 14 | 2024-11 至 2026-09 | 临时签名，已过期 |
| 知乎 `zd_token` | 1 | 1 | 2026-10-20 | 已过期 |
| OpenAI OAuth access token（RS256，1895 字符） | 1 | 1 | 2026-03-16 | 含 `accountId`、`scp`；已过期 |

### 3.3 无法判定：1 个唯一值 / 10 次

- `X-Amz-Credential=66040c***59349a`：AWS 预签名 URL 中的 access key id（32 字符），配套签名在 URL 内；URL 有效期 24h，已于 2026-08-03 过期。它本身不是 secret，但完整 URL 是临时凭据，单独归类为“无法判定/已过期临时凭据”。

---

## 4. 规则外发现：审计规则明显低估

在同一个归档里，有两处“凭据文件 dump”被工具读取并原样写入会话：

### 4.1 `auth.json`（Codex/OpenCode 风格，11 个 provider）

同一记录含 10 个唯一凭据值：

| provider / 字段 | 类型 | 是否被规则命中 |
|---|---|---|
| `deepseek.key` | `sk-` key（35） | ✅（第 3.1 节 #10） |
| `alibaba-cn.key` | `sk-` key（35） | ✅（#11） |
| `openai.access` | JWT（1895） | ✅（JWT 类别） |
| `zai-coding-plan.key` / `zai.key`（同值） | `id.secret`（49） | ❌ 规则未覆盖 |
| `anthropic.refresh` | `sk-ant-ort01-…`（108） | ❌ 规则未覆盖（`sk-ant-` 后过早遇到 `-`） |
| `anthropic.access` | `sk-ant-oat01-…`（108） | ❌ 规则未覆盖 |
| `openai.refresh` | `rt_…`（90） | ❌ 规则未覆盖 |
| `openrouter.key` | `sk-or-v1-…`（73） | ❌ 规则未覆盖 |
| `minimax-cn.key` / `minimax-cn-coding-plan.key`（同值） | `sk-` key（125） | ❌ 规则未覆盖 |
| `moonshotai-cn.key` / `kimi-for-coding.key`（同值） | `sk-` key（72） | ❌ 规则未覆盖 |

### 4.2 `.dsh/.credentials.yaml`

`refs` 中 5 个 key，另有 1 个 client-session secret：

| 字段 | 是否被规则命中 |
|---|---|
| `DEEPSEEK_API_KEY`（35） | ✅（#6） |
| `ZAI_CODING_CN_API_KEY`（49） | ❌（与 4.1 的 zai 同值） |
| `QWEN_TOKEN_PLAN_CN_API_KEY`（115） | ❌（`sk-sp-…` 含点，`sk-[A-Za-z0-9]{16,}` 不匹配） |
| `MINIMAX_CN_API_KEY`（125） | ❌（与 4.1 的 minimax 同值） |
| `XIAOMI_API_KEY`（51） | ❌（只存在于当前 live 文件；归档副本是更早版本，未含此行） |
| `records.*.payload.secret` | ✅（#12） |

**结论：** 归档内至少还有 8 个非 JWT 真凭据未被规则命中（auth.json 的 7 个 + credentials.yaml 的 Qwen 1 个）；加上规则命中的 13 个，归档内非 JWT 真凭据至少 **21 个**。若算上只存在于当前 live 文件的 Xiaomi key，则为 22 个。

规则漏报的三个根因：
1. `\b` 前置边界导致 `DEEPSEEK_API_KEY`、`ZAI_CODING_CN_API_KEY`、`QWEN_TOKEN_PLAN_CN_API_KEY` 这类“前缀 + API_KEY”名称不匹配；
2. `sk-[A-Za-z0-9]{16,}` 不允许点/连字符，`sk-ant-…`、`sk-or-…`、`sk-sp-…`、`sk-c…`（较早出现点/连字符）都被截断；
3. 没有 `rt_…`、`sk-ant-ort01-…`、`sk-ant-oat01-…` 等 OAuth refresh/access 模式。

---

## 5. 影响面：能不能被 `memory_search` 或导出带出

### 5.1 归档对象

- 含真凭据（含 JWT）的归档对象：**22 个**（非 JWT 16 个 + JWT 7 个，有重叠）。
- 对象既有明文，也有 `.zst`；解码后为原始会话 JSONL 或 sqlite 行，凭据是明文。

### 5.2 `memory_search`

`agent-memory` 的 live FTS 位于 `<user-home>\.agent-memory\cache\live\<source>\fts.sqlite`。

- 13 个规则命中的非 JWT 真凭据，**13/13** 在其对应 live FTS 的 `units_content`（`c0/c1/c2`）中 `LIKE` 命中。
- 对其中一个 DeepSeek key 做 FTS5 `MATCH`（前 12 字符、后 12 字符）均返回 3 行，证明不是“只在原始文件里”，而是**已进入可检索的 FTS 索引**。
- 4.1 的 7 个漏报值、4.2 的 Qwen，也分别在 codex/dsh FTS 中命中。
- `recall.json` 中 `archive` 源 `enabled=false`，所以 `memory_search` **不会直接检索归档根**；但同一段文本位于启用的 `claude_code` / `codex` / `dsh` / `opencode` 源中，这些源已建索引。因此“归档”不是额外的一层隔离，只是同一内容的第二份副本。

### 5.3 会话导出 / 读取

- `agent-memory read --root <runtime-root> --sha256 <record>`（或按 record ref）会原样输出记录正文；凭据所在记录没有脱敏层。
- 源 JSONL（Claude/Codex/dsh）和 OpenCode `storage/message|part/*.json` 本身也是明文，直接读取即可获得。
- 归档的 `audit-scan` 只输出计数，不输出值；但它不阻止 `read`/导出。

---

## 6. 判定：必须修 / 可接受

### 必须修

1. **13 个非 JWT 真凭据是真实格式，且全部可被 `memory_search` 召回。** 其中 3 个来自 `.dsh/.credentials.yaml` 的完整 dump（DeepSeek、OpenCode Go、client-session secret），1 个是 ifdian 登录 cookie；这不是“示例值”。
2. **`auth.json` dump 含 Anthropic OAuth refresh/access、OpenAI refresh、OpenRouter、ZAI、MiniMax、Moonshot/Kimi 等长期凭据**，当前规则漏报，但同样在 FTS 中可召回。
3. **归档没有脱敏层。** 一旦归档对象或 live 源被读取/导出，凭据就是明文；`scrub` 只校验 SHA-256 完整性，不做脱敏。
4. 审计当前对该项只给 **WARN**，且只报对象/规则计数；在 87% 噪声下，真实凭据很容易被忽略。

### 可接受（不需要按凭据处理）

- `private-key-block` 71 条全部是 JS 模板字符串，没有真实 PEM 正文。
- `known-key-prefix` 的 287 条 `encrypted_content` 与 70 条未映射随机块是 base64url 偶合；`sk-abc…stuvwx`、`task-level`、图片 base64 中的 `AKIA…` 也是误报。
- 18 个 JWT 全部已过期；它们证明“token 曾进入会话”，但当前不可直接用。仍建议在轮换时一并视为已泄露。
- 套件自身的 **152 个交付文件**无凭据模式（`90-audit` 的「凭据不入交付物与运行时配置」= PASS）；问题在运行时数据，不在仓库交付物。

---

## 7. 最小修法（按优先级）

1. **立即轮换/吊销暴露的凭据**（不改代码即可做）：
   - DeepSeek、OpenAI、Xiaomi MiMo、OpenCode Go、Alibaba、ZAI、Qwen、MiniMax、Moonshot/Kimi、OpenRouter；
   - Anthropic OAuth refresh/access、OpenAI OAuth refresh；
   - ifdian `auth_token` cookie、`.dsh/.credentials.yaml` 的 client-session secret。
   轮换后同步更新 `.dsh/.credentials.yaml`；旧值即使留在归档里也不再可用。
2. **捕获侧脱敏（防新增，最小工程改动）：**
   - 对敏感路径直接跳过或整段替换：`.credentials.yaml`、`auth.json`、`*.env`、`*.pem`、`*.key`、`credentials.*`；
   - 对工具输出/文件读取结果按现有 `Get-AgentMemoryCredentialRules` 做值替换（保留 key 名与 hash，值替换为 `[REDACTED:<rule>]`）。
3. **索引侧脱敏（降低既有数据的召回面）：**
   - 在写入 `units` / `conversation_units` / 向量之前，对命中值做同样的替换；
   - 对受影响的 claude/codex/dsh/opencode 源重建索引。这样 `memory_search` 不再召回明文，但归档历史仍在。
4. **审计侧修正（让漏报可见）：**
   - 规则放宽：允许前缀（`[A-Z0-9_]*API[_-]?KEY`）、允许 `sk-[A-Za-z0-9._-]{16,}`、增加 `rt_…`、`sk-ant-ort01-…`、`sk-ant-oat01-…`；
   - 输出 `objects / ruleObjectHits / occurrences / uniqueSecrets / realSecrets` 五个字段；
   - 真凭据命中由 WARN 改为 FAIL（或单独出 `credential-report`），并给出 source/table/field（脱敏）。
5. **归档清理（可选，轮换后做）：**
   - 只删除/重写明确含真凭据的 22 个对象，保留 manifest 与 CHANGELOG；不要用 `scrub` 代替脱敏（它只校验完整性）。
   - 不建议直接改历史 JSONL；优先轮换，其次在归档层做可审计的 redaction 记录。

---

## 8. 复现与限制

- 复现：先跑第 1.1 节两条命令；再用独立脚本对 `archive/objects` 做 zstd 解码、按同一规则 `finditer`，并用 `state/records.json` 的 `(object, offset, len)` 映射回 record / manifest / source。
- 限制：
  - 未联网验证任何凭据的有效性；“真凭据”指格式、上下文、来源均指向真实值。
  - 未做全量“凭据发现”；只对审计规则命中 + 两处明显凭据文件 dump 做了展开。因此 21 个是下界，不是上限。
  - 掩码只保留前后各 6 字符（短值更少），报告与命令输出均未写出完整值。
