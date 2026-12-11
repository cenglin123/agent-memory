# 防漂移治理（DRIFT）

本文件定义四类漂移、判定命令、失败等级与修复方式。它是约定，不是历史记录；
历史放 `docs/CHANGELOG.md` 与 git log。

## 唯一检查入口

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check-drift.ps1
```

- `FAIL`：真实不一致，退出码 `1`，必须先修。
- `WARN`：已知/可解释的过渡态（如开发中的未发布版本），退出码 `0`，需在提交说明或
  `docs/governance/cleanup-*.md` 里写明原因。
- `PASS`：退出码 `0`。

`scripts/check_all.py` 已接入该脚本；`check_all` 只把 `FAIL` 当失败。

## 1. 版本漂移

五处版本与哈希必须一致：

| 位置 | 读取方式 |
|---|---|
| 源码版本 | `agent-memory/Cargo.toml` 的 `[package] version` |
| 分发清单 | `assets/dist/agent-memory/build-manifest.json` 的 `version` / `binarySha256` / `binaryBytes` |
| 分发二进制 | `assets/dist/agent-memory/agent-memory.exe` 的实际 SHA-256 与字节数 |
| 已安装二进制 | `%USERPROFILE%\.agent-memory\install.json` 的 `version` / `binarySha256`，以及 `bin\agent-memory.exe` 实际哈希 |
| 最新 tag | `git describe --tags --abbrev=0`（去掉 `v`） |

判定：

- 源码 / 清单 / 已安装三者版本不一致 → **FAIL**。
- 清单哈希或字节数与分发 exe 不一致 → **FAIL**。
- 已安装版本等于清单版本但 exe 哈希不同 → **FAIL**。
- 最新 tag 落后于源码版本 → **WARN**（未发布开发态）；发布后仍不一致 → **FAIL**。
- `assets/dist` 或 `install.json` 缺失（fresh clone / 未安装）→ **WARN**，不算漂移。

## 2. 文档漂移

- `docs/` 与根目录 Markdown 的相对链接必须存在：`python scripts/audit.py check`
  的死链检查是权威判定。
- `CHANGELOG` 必须覆盖最新 tag：`docs/releases/<version>.md` 存在，且
  `docs/CHANGELOG.md` 出现该版本号。
- `docs/plans/active/` 不得留下已完成项：状态含 `completed`/`done`/已完成，
  或标题含「完成」即 **FAIL**，应移入 `docs/plans/completed/`。
- 一次性报告不得留在仓库根；新报告放 `docs/reports/<year>/`。
- 当前治理文档不得含控制字符或真实绝对路径（`docs/governance/*`、根白名单与
  `CHANGELOG`）：绝对路径用 `<repo-root>` / `<user-home>` 占位；历史报告按“仅防新增、
  不改写历史”处理。

## 3. 仓库卫生

- 根目录 `*.md` 只允许：`README.md`、`CHANGELOG.md`、`INSTALL.md`、`AGENTS.md`
  （以及可选的 `STRUCTURE.md`）。其余 → **FAIL**，归档到 `docs/reports/<year>/`。
- `git ls-files` 中不得有 >1 MB 文件，也不得有
  `*.exe` / `*.zip` / `*.sqlite` / `*.db` / `*.log` / `*.tmp` / `*.pdb` → **FAIL**。
- `git status` 必须干净；脏工作树 → **WARN**（任务进行中属正常，提交后复跑）。

## 4. 交付物漂移

对外整包（套件 `assets/dist/agent-memory/`）必须与 AM 仓库 `assets/dist` 同版本、
同哈希。可复现核对：

```powershell
# 将 <repo-root> 换成本仓根，<suite-root> 换成套件仓根
$amRoot = '<repo-root>'
$suiteRoot = '<suite-root>'
$am = Get-Content "$amRoot\assets\dist\agent-memory\build-manifest.json" -Raw | ConvertFrom-Json
(Get-FileHash "$amRoot\assets\dist\agent-memory\agent-memory.exe" -Algorithm SHA256).Hash
$suite = Get-Content "$suiteRoot\assets\dist\agent-memory\build-manifest.json" -Raw | ConvertFrom-Json
$suite.version; $suite.binarySha256
```

- 版本或哈希不一致 → **WARN**（检查脚本不跨仓强改）；发布交付前必须人工同步，
  否则按交付事故处理。
- 同步入口：套件仓 `sync-agent-memory.ps1`；不要在 AM 仓直接改套件文件。

## 独立复核（完成门槛）

任何清理、发布、版本变更或漂移修复完成后，必须由**新上下文子代理**按
[COMPLETION-AUDIT.md](COMPLETION-AUDIT.md) 只读核对当前状态并给出 `PASS`/`FAIL` 与证据。
执行者自检、`check-drift` 自身 PASS 都不能替代这一步；`FAIL` 修复后重新派新上下文复核。

## 维护约定

1. 版本 bump、构建、Release、安装、交付后各跑一次 `check-drift.ps1`。
2. 新报告写 `docs/reports/<year>/`，文件名去掉 `am-`/`suite-` 前缀。
3. 计划完成后立即移 `docs/plans/completed/`，不留在 `active/`。
4. `WARN` 必须在当次提交说明或清理报告里解释；连续两版仍 WARN 视为漂移。
5. 不通过删除 tag、重写历史或 force-push 来消除漂移。
