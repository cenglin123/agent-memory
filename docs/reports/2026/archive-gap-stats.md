# Archive 缺口统计（方案 D）

- 任务：AM-ARCHIVE-GAP-STATS-20261206
- 统计时间：2026-12-07
- 数据口径：`~/.session-evidence`（archive manifest + objects）、`~/.agent-memory/cache/archive-inventory/sessions`（manifest 派生的会话清单缓存）、`~/.agent-memory/cache/live/<source>/fts.sqlite`（只读 `immutable=1`）
- 约束：全程只读；未改索引、未建库、未写运行时文件；本文件是唯一新增文件

> 结论先行：方案 D（archive fallback，`fallback-1`）**已经在跑**，并已把 124/186 个 archive-only 会话补进 live 索引（9,257 units / 17.76 MB 文本）。剩余 62 个会话中，60 个是只有元数据的空载体（`projected_units=0`），2 个是 OpenCode 未注册会话。没有发现大规模内容缺口。

## 1. 总览（实测）

| provider | manifest 数 | archive 会话 | live 会话（有 unit） | 两边都有 | archive-only | 已注册但 0 unit | 已补录且有 unit | 完全未注册 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| claude | 621 | 92 | 86 | 86 | 6 | 6 | 0 | 0 |
| codex | 922 | 633 | 593 | 593 | 40 | 36 | 4 | 0 |
| dsh | 161 | 151 | 133 | 133 | 18 | 18 | 0 | 0 |
| opencode | 4,050 | 3,460 | 3,342 | 3,338 | 122 | 0 | 120 | 2 |
| **合计** | **5,754** | **4,336** | **4,154** | **4,150** | **186** | **60** | **124** | **2** |

- archive 会话数来自 manifest 派生的 per-carrier `sessions` 清单；OpenCode 以 sqlite `session_v2`/`session` 行为准，`storage` 下的 message/part 载体不新增会话。
- live 会话数按 `units.origin='live'` 去重统计（claude/codex/dsh 的 `sessions` 表为空，不能直接用 `sessions` 表）。
- “已注册但 0 unit”“已补录且有 unit”“完全未注册”均通过 `archive_sessions.projected_units` 与 `units.origin='archive'` 实测，不是推算。

## 2. archive 规模（实测）

| provider | record 引用数 | 唯一 record 数 | 唯一 record 解码大小 | 唯一对象解码大小 |
|---|---:|---:|---:|---:|
| claude | 219,616 | 167,851 | 986.0 MB | 996.3 MB |
| codex | 392,681 | 284,369 | 1,632.2 MB | 2,554.2 MB |
| dsh | 130,453 | 129,566 | 203.1 MB | 205.3 MB |
| opencode | 46,891 | 46,891 | 310.3 MB | 1,297.0 MB |
| **合计** | **789,641** | **628,677** | **3,131.6 MB** | **5,052.8 MB** |

- 磁盘上 archive objects：6,399 个文件，2,786.8 MB（压缩后）；`objects[].bytes` 是解码后大小，因此引用总量大于磁盘占用。
- 同一 capture 多次生成会重复引用 record；唯一 record 按 `sha256` 去重后为 628,677 条、3,131.6 MB。

## 3. 缺口构成（实测）

```
archive-only 186
├─ 已补录且有 unit        124  (opencode 120 + codex 4)   9,257 units / 17.76 MB
├─ 已注册但 projected 0   60  (claude 6 + codex 36 + dsh 18)
└─ 完全未注册              2  (opencode ses_0ccba8*, ses_f26878*)
```

### 3.1 已补录的 124 个（实测）

- OpenCode：120 个会话，8,419 units，16.42 MB 文本；时间全部落在 30–180 天区间。
- Codex：4 个会话，838 units，2.10 MB 文本；时间落在 30–180 天区间。

### 3.2 已注册但 0 unit 的 60 个（实测 + 抽样核实）

| provider | 会话数 | 载体 record 数（总/中位/最大） | 抽样核实 |
|---|---:|---|---|
| claude | 6 | 49 / 9 / 11 | 文件首条记录为 `last-prompt` 或 `mode`，无对话记录 |
| codex | 36 | 101 / 3 / 3 | 每会话 1–3 条记录，均为元数据级；其中 3 个是单条 ~64 KB 记录 |
| dsh | 18 | 125 / 5 / 18 | 目录只有 header/少量事件记录 |

- 这些会话的文件仍存在于 live 源目录，只是 live builder 不会从纯元数据文件产生 unit；D 注册为 `projected_units=0` 是事实而非失败。
- 例外风险：codex 有 3 个单条 64 KB 记录（`01a070ea*`、`01a070f0*`、`01a09f84*`），可能是 compacted/summary 载体；当前 projector 产出 0 unit，建议抽查是否应作为摘要内容补录。

### 3.3 完全未注册的 2 个（实测）

- `ses_0ccba8*`、`ses_f26878*`：各 54 条 record、9,639 字节；在 archive 清单中，但不在 live 的 `units`，也不在 `archive_sessions`。
- 时间不可算（OpenCode sqlite 载体只提供快照 mtime，不是会话时间）。
- 这两个是唯一“D 没碰到”的会话，属于真实残留缺口，但体量很小。

## 4. 时间分布（archive-only 186，实测）

| 区间 | 会话数 | 占比 |
|---|---:|---:|
| 近 30 天 | 6 | 3.2% |
| 30–180 天 | 173 | 93.0% |
| 更早（>180 天） | 5 | 2.7% |
| 不可算 | 2 | 1.1% |

- claude：2 / 4 / 0；codex：1 / 34 / 5；dsh：3 / 15 / 0；opencode：0 / 120 / 0（另 2 个不可算）。
- 缺口主要集中在 30–180 天，符合“旧会话退出 live 源、但仍在 archive”的预期。

## 5. 补录规模估算（实测 + 推算）

### 5.1 现有索引比例（实测）

| provider | units/会话 | kB/unit（文本） | 索引磁盘/unit（含 FTS5） |
|---|---:|---:|---:|
| claude | 720.0 | 1.0 | 25.7 KB |
| codex | 182.2 | 2.0 | 16.9 KB |
| dsh | 155.9 | 1.3 | 9.8 KB |
| opencode | 123.4 | 1.5 | 12.4 KB |

### 5.2 补录 186 个 archive-only 的区间（推算）

- 低值（只算已实测有内容的 124 个）：**9,257 units / 17.8 MB 文本**。
- 高值（再按“units/record”比例估算 62 个残留的上限）：
  - claude 49 record × 3.03 ≈ 148 units
  - codex 101 × 0.45 ≈ 46 units
  - dsh 125 × 0.16 ≈ 20 units
  - opencode 2 会话 × 108 record × 2.28 ≈ 246 units
  - 合计上限 ≈ 460 units
- 因此全量补录区间：**9,257–9,717 units，17.8–19.3 MB 文本**。
- 索引体积：按 10–25 KB/unit，约 **95–240 MB**；按 opencode/codex 的 12–17 KB/unit，约 **110–165 MB**。假设：FTS5 结构与现有索引相同，不计 `vectors.bin`（当前 opencode 仅 18 MB）。
- 若只补剩余未覆盖的 62 个：**0–460 units，0–11 MB 索引**（低值 0 是因为 60 个实测已判定为元数据空载体）。

## 6. 重复风险（实测）

- archive 与 live 都有的会话：**4,150 / 4,336 = 95.71%**。
- archive-only：186 / 4,336 = **4.29%**。
- 含义：若把 archive 全量并入索引而不做差集，会有 4,150 个会话重复；D 的 `wanted = archived − live` 把实际投影压到 186 个（4.3%），去重压力主要在“判断哪些会话仍在 live”，而不是“删除重复 unit”。
- 现有 `archive_sessions` 已登记 184 个 archive-only 会话（其中 124 个有 unit）；重复运行按 `carrier_fingerprint` 与 `projected_units` 判定，幂等。真正的抖动风险是 live 会话被删除/恢复时在 live 与 archive 之间来回迁移。

## 7. 权限/domain 过滤影响（实测 + 不可算部分）

- manifest 中对象 access 标签：6,622 条全部为 `default`；record access 标签：789,641 条全部为 `default`。
- 因此按 domain 过滤的**可计算部分剔除 0 条**。
- 更细的 per-record 权限无法从 manifest 计算（清单只记录 `default` 一个域），需要抽样原文才能判断；本报告记为“不可算，需抽样”。
- 60 个元数据空载体无论权限如何都产出 0 unit，不影响上述结论。

## 8. 三条结论与建议

1. **D 已生效，缺口基本闭合**：`fallback-1` 已补录 124 个 archive-only 会话（9,257 units / 17.76 MB），占 archive-only 的 66.7%；剩余 62 个中 60 个是元数据空载体（不是投影失败），2 个未注册。没有“大量旧会话搜不到”的证据。
2. **若从零启用 D，规模可控**：全量补录约 9.3k–9.7k units、95–240 MB 索引；但 archive 与 live 重叠 95.7%，必须保留 `archived − live` 差集，否则会重复投影 4,150 个会话。
3. **只值得跟进两个小点**：OpenCode 的 `ses_0ccba8*` / `ses_f26878*` 未注册（约 108 条 record），以及 3 个 codex 单条 64 KB 载体是否为可索引摘要；其余 60 个可判定为无对话内容，无需补录。domain 过滤在元数据层无剔除，不构成阻塞。

## 9. 复现口径

- manifest：`~/.session-evidence/archive/manifests/*.json`（5,754 个）
- 会话清单缓存：`~/.agent-memory/cache/archive-inventory/sessions/*.json`（4,761 个 carrier 条目）
- live 索引：`~/.agent-memory/cache/live/{opencode,claude_code,codex,dsh}/fts.sqlite`，以 `mode=ro&immutable=1` 打开
- archive 对象磁盘占用：`~/.session-evidence/archive/objects/**`（6,399 个文件）
