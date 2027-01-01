# 部署与宿主接入

> 本文列出源码检查、构建、安装和宿主接线步骤。自动验证以[持续集成](../.github/workflows/ci.yml)为准。

Windows x64 [0.3.10 构建和校验值](releases/0.3.10.md)对应[公开发行页](https://github.com/cenglin123/agent-memory/releases/tag/v0.3.10)。使用套件的设备请完整解压配套安装包，打开安装向导，核对升级操作并确认。需要保留原接入范围时，无需勾选重新配置历史回忆。

## 在使用 OpenCode 时升级

0.3.10 的向导可在源应用运行期间升级。先保留原安装包、配置和可用的程序恢复点。
旧布局或无法证明兼容的索引需要重新建立。在本机临时目录和索引盘留出空间。
首次构建期间可能同时存在两份源库大小的临时读视图、新旧索引和读写日志。
源库持续写入时，第一次完整快照可以先发布，后台再核对较新的截点。
确认后台接手后即可关窗。使用原来的定时更新即可继续同步。未启用定时更新的账户可在进度页重试。

- 如果旧版没有足够的范围信息，切换前只能在当前获准的内容中限量查找。覆盖不完整时，搜索可能暂时找不到较早的记录。有原引用可先回读。需要确认不存在时，请等更新完成再查。
- 看到「已发布」和「待同步」时，先查一条已授权的旧记录并按引用核对。新索引只覆盖切换所用的截点。持续写入时，即使在迁移初期已提交的记录也可能还在追平。此时查询返回 `empty` 只说明本次查询的范围内未命中。请核对更新状态和 `detail.coverage` 中的 `indexed_at`、`stale_since` 及各类型的 `state`，需要最新状态时请等下轮更新后再查。
- 轮查未完成时，最近新增和较旧的改写可能在不同轮次可查。命中和旧引用仍须通过当前授权和源端内容检查。可用 `detail.opencode.window_rounds` 查看轮查周期。这个值是刷新的轮数。定时计划停用、设备休眠、来源不可用或数据分布改变都会影响实际用时。
- 健康探测超时表示覆盖尚未查清。对使用默认探测时间的 OpenCode，配套向导会在后台做一次同范围复核。不改变已设置的探测上限。检查更新进度和最近成功时间。只有确认来源损坏、迁移中断或空间不足时，才按对应提示处理，不要删除源库的 WAL 或索引目录。
- 0.3.9 的可信恢复点可通过向导回退。0.3.5 的原包与备份请单独保留，即使有备份且能看到回退按钮，核验版本时也会拒绝自动退回 0.3.5。退回程序不撤销用户此后收窄的授权。

## 升级和恢复

适用于同一用户的 Windows x64 设备。从可信渠道核对安装包摘要。程序包不包含会话原文、凭据或用户配置。请保留可用旧包和独立历史备份。

1. 将安装包全部解压到本机新目录。用原账户打开向导，核对版本、剩余空间、来源与操作。已有配置只升级程序即可，不必重新授权，也无需关闭在用会话。若提示文件占用，请等写入完成后重试。
2. 确认后台已接手后即可关窗。下次打开向导，从右上角查看记忆进度。程序更新、各来源词法可查、语义覆盖与最近一次定时刷新分别确认。用已有授权的记录查一次原文，再核对引用和拒绝样例。现有助手可在空闲时重开加载新程序。
3. 遇磁盘不足、同步未完成或向量服务离线，恢复相应条件后选择“重试历史更新”。让程序核验并续用断点。保留已收窄的权限。来源出现缺口时按来源查看详情，原始记录损坏须先从可信来源核对。切勿通过删除缓存、增加采集范围或恢复旧授权来消除警告。
4. 需要退回旧程序时先暂停后台更新，确认暂停后点“回退程序”，核对恢复点。若权限、文件或索引状态不符合安全回退条件，保持当前版本并按提示复验或同版修复。恢复点只管程序和配套文件。历史、项目定制、原有刷新计划与当前授权另行保留。再次升级仍走完整向导。

**升级后查询。** 原有会话可以继续使用已加载的程序。新开的会话使用新程序。发现旧结果少了几条，请先核对当前配置的来源、目录与授权。Codex 只读取配置选定的记录目录，旧版索引中的条目不能证明今天仍有权限。不要为找回已排除的条目擅自扩大目录范围。

知识库默认查询适合找主题或标题。`exact` 要求返回片段同时包含全部词。可用正文中的短语检验精确检索。只在标题出现的词可能导致候选被过滤。看到 `not_indexed` 时先看实际后端和范围，这个标记说明走知识库自己的读取器。遇到 `partial`、超时或向量降级，请看该来源的覆盖说明，再按提示恢复同步、空间或本地服务。

## 0.3.7 至 0.3.8 的维护顺序

1. 记录当前程序、清单、刷新任务选项和安装包摘要。等写入任务结束，在不活动时备份完整的
   `<user-home>/.agent-memory`、外置证据根、配置指定的缓存、宿主定制及项目绑定。数据库与辅助日志一起保存。
   原件和备份仅供获准账户使用。不要把用户目录、配置或索引附在问题报告上。
2. 核对发行渠道的程序和清单摘要。套件用户另核对安装包的 SHA-256。完整解压到新目录，
   只选择核心升级，按需要独立更新插件、技能和已有刷新脚本。保持原有的历史与项目授权。
   遇到占用请等任务自然结束。重开已使用过 AM 的助手，确保旧 MCP 进程不再持有旧配置。
3. 按[归档与选源说明](recall.md)更新获准的索引。
   用已知的非敏感样本分别检查查询、原文回读和不应命中的反例。检查刷新日志中最近一次真实成功的时间。
4. 中断时先保留现场和备份，用同包重装并检查。学习库不完整或仅剩日志时，先在副本上做恢复核查。
   需要回退时停用刷新，使用留存的完整旧版包、旧版清单和已验证的配置。按旧版安装说明显式允许降级。
   不跨授权变更恢复旧索引或旧授权。遇到撤权只在隔离目录验证旧版本，继续使用包含修复的版本。
   旧版兼容性不能抵消本版修复的读取风险。

## Windows 接收端隔离验收

在 AM 仓库根目录使用可信的套件源码和待验包。以下命令将套件的 AM 安装脚本、辅助脚本、许可文件与指定分发物暂存到临时目录。测试使用两个带中文和空格的临时用户目录、显式测试配置和合成设备笔记。

```powershell
python -B scripts/verify_device_delivery.py --suite ../agent-suite --dist "<candidate-dist>" --previous "<previous-dist>"
```

两个分发目录各自包含二进制、构建清单、NOTICE 和 LICENSE。省略 `--previous` 只验新装。指定旧包时，测试还会在临时副本中显式允许同版本替换与回滚，检查旧索引警告、陈旧引用拒读及重建后的原文回读。两端分别用 CLI 与 MCP 核对标题、原始字节与异地引用拒读。此测试只覆盖 AM 组件和指定安装器，不证明宿主已接线、生产升级策略已放行或两台物理设备间完成同步。

## 本机运行时

| 对象 | 位置 |
|---|---|
| 二进制 | `%USERPROFILE%\.agent-memory\bin\agent-memory.exe` |
| 运行时根 | `%USERPROFILE%\.session-evidence`（archive/state/logs/locks） |
| 配置 | `%USERPROFILE%\.agent-memory\recall.json` |
| 文档/学习库 | `%USERPROFILE%\.agent-memory\learning\learning.db` |

安装脚本（仓库根；顺序：准备分发物 → 安装 → 安装后校验）：

```powershell
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1
powershell -ExecutionPolicy Bypass -File assets/scripts/61-install-agent-memory.ps1 -CheckOnly
```

`-CheckOnly` 检查已安装文件与运行时根；空安装根返回 1 属预期。安装脚本拒绝覆盖运行中的同名二进制；需要替换时先停止相关进程。`62`/`63` 虽在本仓，但依赖完整套件的 `90-audit.ps1` 等文件，只在**完整套件根**运行，不在单组件根运行。

## 源码检查

在仓库根运行文档与变更检查。Rust 工具链固定在 `agent-memory/rust-toolchain.toml`。本地已缓存依赖时可离线重现[持续集成](../.github/workflows/ci.yml)。

```powershell
python -B scripts/check_all.py --quiet
python -B scripts/audit.py check
python -B scripts/changelog.py titles --limit 5
python -B -m unittest discover -s scripts -p "test_*.py"
Set-Location agent-memory
cargo fmt --check
cargo test --locked --offline --tests --no-fail-fast
cargo test --locked --offline --no-fail-fast --features test-hooks
cargo clippy --locked --offline --all-targets
```

`scripts/check_additions.py` 检查已跟踪改动与暂存区的新增行。新文件暂存后再查。CI 以对应的提交差异为准。检查器只能发现已知格式的个人路径与凭据，仍需审阅差异。技能示例测试会在合成会话中实际执行命令，检查来源、会话、回读与工具契约。

## 发布构建

每个 Windows 分发版本唯一对应一份 AM 构建。若源码树、编译参数、工具链或程序字节有变化，先递增 `agent-memory/Cargo.toml` 的包版本并同步 `Cargo.lock`，提交构建输入后再打包。仅在同一构建复验或原样分发时复用版本，禁止用同版本替换选项发布不同程序。套件单独更新且 AM 构建不变时保留 AM 版本。

```powershell
Push-Location agent-memory
try {
    powershell -NoProfile -ExecutionPolicy Bypass -File build/build-release.ps1
    if ($LASTEXITCODE) { throw "构建或复验失败" }
} finally {
    Pop-Location
}
```

若先编译后提交，提交后用同一脚本加 `-RefreshLineage`，仅在源码树与二进制摘要均匹配时刷新提交记录。交付前核对清单版本与程序自报版本、`source.treeDirty=false`、可复现构建结果及 AM 仓库的提交谱系。向套件同步同批清单和程序，若套件本地存在 AM 源码副本，也要同步构建输入。套件的 `82-package-suite.ps1` 会核对程序摘要和可用的源码树，未跟踪 AM 源码时跳过提交祖先检查。

产物：`assets/dist/agent-memory/agent-memory.exe` + `build-manifest.json`（记录源码提交、哈希与构建参数）。谱系校验要求构建输入一致且 `source.commit` 是当前 HEAD 的祖先（允许发布记录提交在构建提交之后）；发布说明放 `docs/releases/`。

## 宿主接线

> 以下插件/脚本属于**完整套件**或宿主自身配置；本单组件仓只提供 AM 二进制与 MCP。

- **Claude Code** 在 `UserPromptSubmit` 由 `claude_submit.py` 处理套件历史简报。
- **OpenCode**：插件 `assets/opencode/plugins/agent-memory-brief/`；MCP 配置在宿主侧，AM 只读。
- **Codex** 在 `UserPromptSubmit` 调用 `recall_brief_hook.py`，信任选择保存在宿主配置中。
- **DSH**：首 prompt 插件 `assets/dsh/plugins/agent-memory-brief/`。
- **WorkBuddy / Hermes**：各自 brief hook/plugin；见 `docs/transports.md`。
- **MCP** 用 `agent-memory mcp --config <recall.json>` 启动。查询不改宿主原件。设备记录回读可在本地追加复用计数。用 `agent-memory surface --json` 按工具读取参数定义、调用方式和示例。

## 多源配置

同一份 `recall.json` 可显式加入 OpenCode、Codex、Claude Code、DSH、Hermes 等源。`sources[].index` 默认 true；设为 false 时定时/手动 `index` 跳过该源的全文与向量缓存（`skipped_index_opt_out`），不改变读取权限、`memory_recent` 与 `memory_read`。

## 发布边界

重要版本完成正式收件核验后，按[开发归档与恢复](governance/development-archive.md)归档。把构建输入、实际发布提交、回下载摘要及上一版回退依据关联到同一批次。与套件核对收件记录，在发布说明中注明批次和未验项。

文档迁移、源码通过测试、发布构建、装机与部署是四个独立状态；本仓文档任务只验证前两者，不自动发布或替换运行时。
