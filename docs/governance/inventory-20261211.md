# 仓库治理盘点（2026-12-11）

任务：`AM-REPO-GOVERNANCE-20261211`。本清单先于任何移动/删除提交，逐项给出判定与依据。
原则：**保守优先**——能归档的不删除；已发布 tag、Release、`docs/releases/` 与
`docs/plans/completed/` 一律不动；不重写历史。

## 1. 根目录一次性报告 / 草稿

判定依据：是否被代码或文档引用、内容是否已并入 `CHANGELOG`/发布说明/设计文档。
全部动作均为**归档到 `docs/reports/2026/`**，文件名去掉 `am-` 前缀。

| 文件 | 判定 | 依据 / 去向 |
|---|---|---|
| `am-impl-d.md` | 归档 | D 方案实现稿；结论已并入 0.2.5 发布说明与 `docs/recall.md`；无引用。→ `impl-d.md` |
| `am-impl-d-rework.md` | 归档 | D 方案返工记录；历史证据，无引用。→ `impl-d-rework.md` |
| `am-impl-d-rework2.md` | 归档 | 同上。→ `impl-d-rework2.md` |
| `am-impl-d-rework3.md` | 归档 | 同上。→ `impl-d-rework3.md` |
| `am-impl-d-rework4.md` | 归档 | 同上。→ `impl-d-rework4.md` |
| `am-p0-implementation.md` | 归档 | P0 实现稿；已由发布说明与专题文档覆盖。→ `p0-implementation.md` |
| `am-p0-rework1..4.md` | 归档 | P0 返工记录；历史证据，无引用。→ `p0-rework1..4.md` |
| `am-pointer-diag.md` | 归档 | AM-POINTER 诊断（未跟踪草稿）；结论已并入 0.3.3/0.3.4 验证记录。→ `pointer-diag.md` |
| `am-release-0.2.5.md` | 归档 | 单次发布交付记录；正式发布说明在 `docs/releases/0.2.5.md`。→ `release-0.2.5.md` |
| `am-release-0.3.1.md` | 归档 | 同上；`docs/CHANGELOG.md` 有引用，迁移后更新路径。→ `release-0.3.1.md` |
| `am-release-0.3.2.md` | 归档 | 同上。→ `release-0.3.2.md` |
| `am-release-0.3.3.md` | 归档 | 同上。→ `release-0.3.3.md` |
| `am-release-0.3.4.md` | 归档 | 同上；0.3.4 正式说明在 `docs/releases/0.3.4.md`。→ `release-0.3.4.md` |
| `archive-gap-close.md` | 归档 | archive 缺口收尾报告；结论已入 `docs/CHANGELOG.md`。→ 同名 |
| `archive-gap-stats.md` | 归档 | 归档前未跟踪草稿； 上文的统计附件；仅被 `archive-gap-close.md` 引用，同目录归档后链接保持。→ 同名 |
| `call-surface.md` | 归档 | 调用面加固单批审计报告；无引用。→ 同名 |
| `cred-source-reason.md` | 归档 | 归档前未跟踪草稿； 凭据/源 reason 诊断；0.3.3 发布说明已覆盖。→ 同名 |
| `credential-triage.md` | 归档 | 归档前未跟踪草稿； 凭据分诊报告；仅被 `am-release-0.3.1.md` 引用，同目录归档后链接保持。→ 同名 |
| `docs-migration.md` | 归档 | 2026-12-06 文档迁移报告；现行文档为 `docs/migration.md`。→ 同名 |
| `hermes-sideeffect-diag.md` | 归档 | 归档前未跟踪草稿； Hermes side-effect 诊断；被 D 方案计划引用，迁移后更新引用路径。→ 同名 |
| `index-redaction.md` | 归档 | 0.3.3 索引脱敏实现报告；发布说明与 `docs/recall.md` 已覆盖。→ 同名 |
| `source-noise.md` | 归档 | `KB_TIMEOUT`/`BUDGET_BYTES` 实测报告；`docs/CHANGELOG.md` 有引用。→ 同名 |
| `target-release-notes.md` | 归档 | 归档前未跟踪草稿； 0.2.0 发布草稿；正式记录为 GitHub Release 与 `docs/releases/`。→ 同名 |
| `title-search.md` | 归档 | 标题检索实现/审计报告；`docs/CHANGELOG.md` 有引用。→ 同名 |
| `w1-1-index-fastpath-report.md` | 归档 | W1-1 索引 fastpath 报告；被 perf-stability 计划引用，迁移后更新引用。→ 同名 |
| `workbuddy-provider.md` | 归档 | 0.3.1 provider 设计与实测；发布说明、`docs/recall.md` 已覆盖。→ 同名 |
| `workbuddy-rework1..3.md` | 归档 | provider 三轮审计返工记录；`docs/CHANGELOG.md` 有引用。→ 同名 |

**保留（白名单）**：`README.md`、`CHANGELOG.md`、`INSTALL.md`、`AGENTS.md`；根目录只有 `LICENSE`，`NOTICE` 位于 `agent-memory/` 与 `assets/dist/agent-memory/`。

**删除**：本批 0 个。原因：所有报告仍有历史证据价值，且归档成本低；没有一份同时满足
「内容被完全覆盖」且「无任何引用」。

**不移动**：`agent-memory/docs/verification/`（95 个文件，约 1.06 MB，单文件均 <1 MB）。
它是子 crate 的受控历史档案，有 `README.md` 索引，被 crate README/GOVERNANCE 引用；
不属于根目录一次性报告，整体移动会破坏相对链接。

## 2. `docs/plans/active/` 处置

判定依据：计划状态、发布说明与提交历史。

| 计划 | 判定 | 依据 |
|---|---|---|
| `20261202-hermes-carrier-observation.md` | 移 `completed/` | D 方案已在 0.2.5 发布（`carrier.rs`、`identity:verified`）。 |
| `20261203-index-coverage-and-session-export.md` | 移 `completed/` | 索引覆盖、`session export/restore` 已在 0.2.6 发布。 |
| `20261204-editable-working-context-tcf.md` | 移 `completed/` | Stage 3A/3B 已落地：0.3.0 `audit-tcf` + working-context skill。 |
| `20261209-perf-stability-waves.md` | 移 `completed/` | 状态 `audit_passed`，十轮审计 PASS，已在 0.3.4 发布。 |
| `20261209-perf-stability-waves-audit-codex-gpt62sol.md` | 归档报告 | 单次审计意见，不是计划；随 perf-stability 收口归档。 |
| `20261210-perf-stability-waves-audit-codex-round2/3/4/6/7.md` | 归档报告 | 逐轮审计记录；已完成计划的证据，移 `docs/reports/2026/`。 |
| `20261210-perf-stability-waves-audit-codex-round10-pass.md` | 归档报告 | 最终 PASS 报告；移 `docs/reports/2026/`。 |
| `20261210-suite-remediation-acceptance-pass.md` | 归档报告 | 套件侧验收 PASS 记录，不是计划。 |
| `20261210-suite-warn-remediation-audit.md` | 归档报告 | 套件 WARN 整改审计记录。 |
| `20261211-medium7-audit-pass.md` | 归档报告 | MEDIUM 7 第 6 轮 PASS 证据；盲审计划仍 active，链接改到报告新路径。 |
| `20261210-blind-audit-full-system.md` | **保留 active** | 12 项发现中仅 #7 关闭，#1–#6、#8–#12 仍开放。 |

结果：`active/` 只保留 1 个真正未完成的计划；`completed/` 增加 4 个已完成计划；
`archive/` 不新建（历史报告统一放 `docs/reports/2026/`）。

## 3. 大文件与产物

- 跟踪文件 >1 MB：**0 个**（按 `git ls-files` 实测；最大文档约 170 KB）。
- 跟踪的 `.exe/.zip/.sqlite/.db/.log/.tmp`：**0 个**。
- `assets/dist/agent-memory/agent-memory.exe` 是分发物，已被 `.gitignore` 排除；
  `target/`、`__pycache__/`、`.venv/`、`node_modules/`、`*.log` 已忽略。
- 缺口：全局 `*.exe`、`*.zip`、`*.sqlite`、`*.tmp` 未忽略（当前仅
  `assets/dist/agent-memory/*.exe|*.zip`）。阶段 B 补齐；已跟踪文件不受影响。
- `docs/plans/active/20261202-hermes-carrier-observation.md` 等大文档合计 <1 MB，保留。

## 4. 分支、标签与 Release

分支（均已合入 `master`，0 ahead / 0 behind）：
- `feat/device-task-observability`
- `feat/source-index-optout`

处置：删除本地与远端已合并分支（普通删除，不 force、不改写历史）。

标签（13 个）与 GitHub Release：**全部有对应 Release**，无缺发布。

| 标签 | GitHub Release | `docs/releases/` |
|---|---|---|
| `v0.1.0` | 有 | 缺 |
| `v0.1.1` | 有 | 缺 |
| `v0.2.0` | 有 | 缺 |
| `v0.2.1` | 有 | 缺 |
| `v0.2.3` | 有 | 缺 |
| `v0.2.4` | 有 | 缺 |
| `v0.2.5` | 有 | 有 |
| `v0.2.6` | 有 | 有 |
| `v0.3.0` | 有 | 有 |
| `v0.3.1` | 有 | 有 |
| `v0.3.2` | 有 | 有 |
| `v0.3.3` | 有 | 有 |
| `v0.3.4` | 有 | 有 |

处置：不补写 6 份历史发布说明（避免事后编造）；以 GitHub Release 为权威记录，
在 `docs/releases/` 保持现有起点 0.2.5。`v0.2.2` 不存在标签，属历史空缺，不补造。

## 5. 阶段 B 动作汇总

| 类别 | 数量 | 动作 |
|---|---:|---|
| 根目录报告 | 32 | 归档到 `docs/reports/2026/` |
| 计划完成 | 4 | `plans/active/` → `plans/completed/` |
| 计划目录内审计报告 | 10 | 归档到 `docs/reports/2026/` |
| 保留 active 计划 | 1 | 盲审 12 项中 11 项未完成 |
| 删除 | 0 | 保守优先 |
| `.gitignore` 新增 | 4 类 | `*.exe`、`*.zip`、`*.sqlite`、`*.tmp` |
| 已合并分支 | 2 | 删除本地 + 远端 |
| 补写历史 Release 文档 | 0 | 不编造历史 |

## 6. 验收口径

1. 本清单先提交，再执行移动/删除。
2. 每类改动单独提交；不 push force、不改 tag/Release。
3. `scripts/check-drift.ps1` 实跑 PASS 或仅剩可解释 WARN。
4. `cargo test --offline --tests` 与 `python scripts/check_all.py --quiet` 全绿。
5. 清理统计写入 `docs/governance/cleanup-20261211.md`（8 行摘要 + 实测输出）。
