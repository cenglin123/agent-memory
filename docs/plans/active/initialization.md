---
status: in_progress
size: large
repository_mode: git
---

# 初始化：agent-memory 文档体系（IAD）

## 状态与授权

- 任务：AM-DOCS-IAD-20261206；profile = large + git。
- 范围：仅文档与脚本；不改 Rust 源码逻辑，不升版本、不发布、不装机。
- 来源：仓库根 `README.md`、`agent-memory/README.md`（5,677 行，迁移前）、`docs/`、`agent-memory/docs/`、根 `AGENTS`（不存在，本次新建）、脚本与构建配置。
- 版本：Git HEAD `781173a`（0.3.0 发布记录）；工作树有未跟踪文件，迁移只基于已提交源码与工作树文档。

## 调查结论

- 现有 instruction：根 `README.md`（84 行）、`agent-memory/README.md`（5,677 行）、`agent-memory/docs/GOVERNANCE.md` 与 `verification/`；无根 `AGENTS.md`/`CLAUDE.md`/`.cursorrules`。
- 硬约束：显式源根、源库只读、ref 读回、恢复只写副本、凭据不入交付物、不升版本不发布。
- 构建事实：`agent-memory/Cargo.toml`、`rust-toolchain.toml`、`build/build-release.ps1`、`cargo test/clippy`。
- 迁移去向：见 `docs/migration-map.md` 与 `docs/STRUCTURE.md`。
- 未核项：真实 live 索引回补是否已执行（代码/报告边界，不在文档任务内）；Windows 以外的宿主接线未实测。

## 产物

- 根 `AGENTS.md`、根 `README.md`、`agent-memory/README.md`（≤250 行）。
- `docs/`：CURRENT、CHANGELOG、STRUCTURE、overview、deployment、governance、audit-checklist、migration-map、专题章节、releases、plans、problems/bugfix。
- `scripts/`：changelog、audit、check_all、maintain。
- `.agents/memory/MEMORY.md`、`user/role.md`。


## 生成基线（可实际取回正文）

来源：`<user-home>/.config/opencode/skills/init-agent-docs/assets/`（IAD 技能安装副本，非本仓）。SHA-256 为迁移时读取的模板/脚本原文；语义填写后的文档在对应交付位置。

| 组件 | 位置（相对 IAD `assets/`） | SHA-256 |
|---|---|---|
| AGENTS 模板 | `templates/zh/AGENTS.md.tpl` | `71858354BC5D25168086B6896DCD377C2AEA4B476897F649162A28417EEFD04F` |
| README 模板 | `templates/zh/README.md.tpl` | `CD6958465F534C5D501AEB0185D4AB8A1D6A75375A95B6F05ED89859246FE8B5` |
| CURRENT 模板 | `templates/zh/CURRENT.md.tpl` | `E191AB125257B27E76DFF81D43052EB28D63A634DD0E7F6F2DC002CD874AD966` |
| STRUCTURE 模板 | `templates/zh/STRUCTURE.md.tpl` | `EC8690E393F27E65330864BE9A969E7EFADB91BA0E8D998C6D23E77E61A7B1EF` |
| 审计清单模板 | `templates/zh/audit-checklist.md.tpl` | `4ECFDB7DA65E8F758A2FF633FC5902BC6FE7E6B64E6EBC6AE0648811D7B4EEA9` |
| MEMORY 模板 | `templates/zh/MEMORY.md.tpl` | `42ECE1ACEFA971DCFB004F6282ADCA2F6CAC4252FF1EE14670D009EBD01595E1` |
| user/role 模板 | `templates/zh/user-role.md.tpl` | `9472FA73C21F5C2ABE53D1445D8C33964210A978627BE5EA6A4733A2360DEB27` |
| changelog 维护器 | `scripts/changelog.py` | `5A9281EF80FD396F420C067416483F57C903C9231032C1E97EB3B5477D1CBFB0` |
| audit 维护器 | `scripts/audit.py` | `F7F60BB46AC7C5CB84133E38E1A2C138C00F9472199AB85ECF020A8BD21D1AEF` |
| check_all 维护器 | `scripts/check_all.py` | `6A9B253C441A5517406845061515647AB5B51AD8D07D226063C0914D48203A55` |
| maintain 维护器 | `scripts/maintain.py` | `D12BD1AEFDF71C5DB2B79E16574C37097C2A4408EA4618930EB62F77EAAB6824` |


### 填写后交付快照

以下为本次实际交付文件（工作树）的 SHA-256；固定内容可从本仓当前提交 `git show <commit>:<path>` 取回。

| 交付文件 | SHA-256 |
|---|---|
| `AGENTS.md` | `F25AF9B22B16A1C9A1320C7B642FAD2B332D8904E991EE6D300B0F0BE5336013` |
| `README.md` | `870816A4FE5C4F665335F8F2C78F7AD9DC44323C809AD930434700B3566BB52B` |
| `agent-memory/README.md` | `8B4805D76AC75C9049E01E987A9C1653C576B75E3985A9F22556283BB66E792B` |
| `docs/CURRENT.md` | `2BBB8F06EB90997533923FDB5D4B1585FBB368526631D1B6B661FA48C43BCBDD` |
| `docs/STRUCTURE.md` | `A3A86561C5A2B9111B916788F6FC4A31E162C95869DC751A6029F8AA9892EC0A` |
| `docs/overview.md` | `03EF3FE727D270A040E506732DFA8BCDBD6BEFEF4BE857148318FACEBBB2E084` |
| `docs/governance.md` | `0502D13F51CAE91366F3CCBF970AFE3824322039E3FED46540054FC8B8F864EB` |
| `docs/audit-checklist.md` | `FF379E6FB847A25B85E98B9C501763D3172D0A72324EDAD20D88049CB2CAA88C` |
| `docs/migration.md` | `1AC2E223EADA77B1233860E0B490D84B707264075E9ACE24502F3CC35E5F6F01` |

源提交：`781173a`（0.3.0 发布记录）；迁移时工作树含未提交文档，源码未变。

## 验收

- `python scripts/check_all.py --quiet`、`python scripts/audit.py check`、`python scripts/maintain.py --check`。
- README/AGENTS 行数；死链；独立入口构建/运行；独立 reviewer 复核内容丢失/链接/命令。
- 通过后迁移本文件到 `docs/plans/completed/initialization.md`，status: done。

## 未决

- `agent-memory/docs/GOVERNANCE.md` 与根 `docs/governance.md` 的职责：保留 crate 内技术治理原文，新根合同只做项目级指针，避免复制。
