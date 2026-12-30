# 完成审计清单（独立复核）

本清单用于任务完成后的**独立复核**。执行者自检不算验收；必须由新上下文子代理
（或独立模型视角）只读核对，给出 `PASS` / `FAIL` 与可复核证据。

## 复核者约束

- 只读：不修改、不创建、不删除任何文件；不改配置、不安装、不发布。
- 独立：不复用执行者的结论；逐条从当前工作树、git 状态与实际命令输出取证。
- 证据优先：每条结论附文件路径/行号、命令与输出；无法验证的项标 `UNVERIFIED`。
- 发现阻断问题给 `FAIL`；修复由执行者完成，修复后重新派新上下文复核。

## 1. 范围与声明

- [ ] 任务目标、验收标准与执行者声称的完成范围一致，没有缩减或扩大。
- [ ] `git status` 干净；本地提交与远端一致（如已推送）。
- [ ] 提交信息与实际改动对应；没有夹带无关文件、凭据或真实会话正文。

命令：

```powershell
git status --porcelain
git log --oneline -10
git rev-list --left-right --count HEAD...origin/master
```

## 2. 事实与证据

- [ ] 完成报告中的每个数字（归档 N、迁移 M、删除 K、测试数、哈希、版本）可复核。
- [ ] 报告中的路径、链接、文件名真实存在；没有“写了但没做”。
- [ ] 引用的提交、tag、Release、产物哈希与当前仓库/远端一致。
- [ ] 已知限制与 WARN 有解释，没有被静默忽略。

## 3. 机械门禁

- [ ] 执行者声明的测试范围全部通过；抽查至少一个核心门禁。
- [ ] `python scripts/check_all.py --quiet` 退出 0。
- [ ] `python scripts/audit.py check` 退出 0。
- [ ] 治理/防漂移任务：`scripts/check-drift.ps1` 为 `PASS`，或 WARN 均有解释。
- [ ] 文档任务：死链、STRUCTURE 索引、CHANGELOG 覆盖最新版本。

```powershell
python scripts/check_all.py --quiet
python scripts/audit.py check
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check-drift.ps1
```

## 4. 版本与交付

- [ ] 重要发布或研究阶段结束时，按[开发归档与恢复](development-archive.md)从项目入口独立找到对应批次。核对全量摘要、代表性试恢复、失败与缺失材料。两仓记录指向同一批次。若清理，须有权限依据、逐项清单和清理后复验。

- [ ] `Cargo.toml` / `build-manifest.json` / `assets/dist` / 已安装二进制 / 最新 tag
  五处版本与哈希一致（未发布开发态的 tag 落后属可解释 WARN）。
- [ ] `docs/releases/<version>.md` 与 `docs/CHANGELOG.md` 覆盖当前版本。
- [ ] 对外整包（套件 `assets/dist`）与 AM `assets/dist` 同版本、同哈希；不一致有同步计划。

## 5. 仓库卫生

- [ ] 根目录无一次性报告（白名单：README/CHANGELOG/INSTALL/AGENTS，可选 STRUCTURE）。
- [ ] `docs/reports/` 只放历史报告；`docs/plans/active/` 无已完成项。
- [ ] 无跟踪的 `*.exe`/`*.zip`/`*.sqlite`/`*.db`/`*.log`/`*.tmp`，无 >1 MB 文件。
- [ ] `.gitignore` 覆盖构建物、缓存、临时文件与本地协调目录。

## 6. 安全与隐私

- [ ] 改动中没有 token、密码、私钥、连接串、Cookie。
- [ ] 没有新增真实用户绝对路径（提交中用 `<user-home>` 等占位）。
- [ ] 没有把真实会话正文写入文档、报告或索引。
- [ ] 权限边界未被放宽（宿主源只读、恢复只写副本、域/访问检查未被绕过）。

## 7. 判定输出

复核者按以下格式结束：

```text
AUDIT: PASS
或
AUDIT: FAIL

逐项：CLOSED / REJECT / UNVERIFIED + 证据（文件:行、命令输出）
阻断项：<列表与复现步骤>
残余 WARN：<逐条解释是否可接受>
```

`FAIL` 时执行者只修复被指出的问题，不顺手扩大改动；修复后重新派独立复核。

## 8. 与既有清单的关系

- 本清单是**完成门槛**；`docs/governance/DRIFT.md` 是防漂移专项清单，
  `docs/audit-checklist.md` 是文档体系审计清单，三者叠加使用。
- 任何一类清单被更新，独立复核必须按最新版本执行。
