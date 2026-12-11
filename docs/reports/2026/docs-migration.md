# 文档迁移报告（AM-DOCS-IAD-20261206）

## Profile 与范围

- profile：**large + git**；目标根 `C:/Project/agent-memory`。
- 范围：文档与脚本；不改 Rust 源码逻辑，不升版本、不发布、不装机。
- 源：`agent-memory/README.md`（迁移前 5,677 行 / 364,655 B）；根 `README.md`（84 行）；crate `docs/GOVERNANCE.md`、`docs/verification/`。
- 迁移映射：逐章节起止行见 [migration-map.md](../../migration-map.md)。

## 行数前后

| 文件 | 迁移前 | 迁移后 |
|---|---:|---:|
| `agent-memory/README.md` | 5,677 | 61 |
| 根 `README.md` | 84 | 76 |
| `AGENTS.md` | 不存在 | 85 |
| `docs/*` 专题 | — | 见下 |

专题行数（不含迁移导航）：

| 文件 | 行数 |
|---|---:|
| `docs/overview.md` | 50+ |
| `docs/capture.md` | 868 |
| `docs/recall.md` | 1,770 |
| `docs/learning.md` | 1,080 |
| `docs/grounding.md` | 343 |
| `docs/transports.md` | 671 |
| `docs/governance-impl.md` | 49 |
| `docs/cli.md` | 189 |
| `docs/storage.md` | 537 |
| `docs/releases/0.3.0.md` | 45 |
| `docs/releases/0.2.6.md` | 39 |
| `docs/releases/0.2.5.md` | 36 |

原 5,677 行按章节完整分配，无删除；仅新增外层标题/导航，并修正两处相对链接（`docs/verification/`、`docs/GOVERNANCE.md`）到本仓实际路径。

## 检查

- `python scripts/check_all.py --quiet`：PASS（0）。
- `python scripts/audit.py check`：PASS（0）。
- `python scripts/maintain.py --check`：PASS；`--memory-index` 已刷新。
- README/AGENTS 行数：76 / 61 / 85（均 ≤250）。
- 死链：现有 Markdown 本地链接均可解析（`check_all` 死链项通过）。
- 独立入口：`cargo test --offline --tests` 在 `agent-memory/` 退出 0；`cargo run --offline -- --version` 在 `agent-memory/` 输出 `agent-memory 0.3.0`，退出 0。

## 独立复查

首轮 `gpt-6.2-sol` 复核：**FAIL**；内容未丢失、链接可解析，但指出 6 项入口/证据问题（采集授权、跨仓数据契约、快速开始目录与安装顺序、套件命令边界、发布谱系条件、IAD 验收证据）。已按条修复：AGENTS 采集授权；governance 恢复跨仓契约；README/deployment 明确工作目录与“构建→安装→CheckOnly”；62/63 标注完整套件根；谱系改为祖先关系；补初始化基线表与 CHANGELOG 操作入口。

第二轮复核：**PASS**（`check_all`/`audit`/`maintain --check` 均 0；快照哈希可从交付提交 `7d8660c` 取回）。本轮未运行构建或安装。

## 交付版本

`7d8660c`（docs: migrate README into IAD documentation system）。初始化档案已归档到 [plans/completed/initialization.md](../../plans/completed/initialization.md)。

## 未做项

- 不运行 62/63/64/90 套件命令（依赖完整套件根）。
- 不做发布、装机、运行时替换。
- Windows 以外宿主未实测。


## 独立复查最终结论

`gpt-6.2-sol` 最终复核：**PASS**。通过 `git show 7d8660c:<path>` 取回 8 个交付文件重算 SHA-256，均与初始化档案一致；README/AGENTS 行数与报告一致。未运行构建或写盘。
