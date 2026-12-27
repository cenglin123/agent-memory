# 一份方法，多个项目按需使用

代码项目用 IAD（init-agent-docs），知识库用 IKB（init-kb-harness）。两个工具包负责本地命令、权限、保护和验收。管理员在项目外维护一份 AM 方法目录。只有选装的项目才有查询入口。没有 AM、方法被撤回或设备离线时，项目继续走自己的流程。

常规用法只需要 Python 3.10+ 标准库和已有的项目工具。无需模型服务、记忆采集、数据库或额外守护进程。向导和旧工具升级请用 Python 3.11+。目录只按本机用户共享，多台设备各自维护和复核。 Windows 选装向导包的套件根是 `AM/Suite`。将下文 `$AM`、`$IAD`、`$IKB` 分别指向套件根的 `assets/workflows/AM`、`skills/init-agent-docs` 和 `skills/init-kb-harness-skill`。

## 接入一个项目

以下用 PowerShell；示例中的 `python` 仅指已核实解析到项目外受信解释器的命令（POSIX 同理），无法确认则跳过。宿主授权仅覆盖项目外固定读取器与固定参数，不接受项目提供的宿主命令。把 `$AM`、`$IAD`、`$IKB` 指向解压后可信的三个来源根。目标目录需使用实际绝对路径，包含空格也可以。先在临时项目试用。真实项目的写入、工具升级和绑定须分别取得授权，知识库还要遵守主从与治理规则。

IKB 普通语义检索可能用本机或外部端点，自动查询 BM25、升级混合检索并按配置请求 LLM；所有路径均获准且索引稳定才可用。离线或授权不全时仅用获准且隔离隐私的 `--bm25 --no-log -- "关键词"`，查询词作为单个参数，不拼接用户输入；缺少合规索引则停。严格只读语义检索要求索引正常关闭且查询全程暂停写入。若有 `-wal`、`-shm`、`-journal` 或状态不明，只可改用已隔离私密资料的获准本地 `--bm25` 索引，缺少合规索引就停。禁止手删辅助文件。停用或收紧权限后，先隔离旧索引、摘要及备份，在只含授权材料的副本重建索引。查询时还会按当前目录规则过滤已失效的结果，但无法删除旧索引中的原始数据。

```powershell
$AM  = (Resolve-Path ./AM).Path
$IAD = (Resolve-Path ./IAD).Path
$IKB = (Resolve-Path ./IKB).Path
$project = 'D:/projects/one'
$method = 'iad-integration'
$setup = Join-Path $AM 'scripts/workflows/setup.py'
$reader = Join-Path $HOME '.agent-memory/workflows/workflow.py'
```

**新项目**按原 Skill 初始化。IAD 的普通布局 Medium 或 Large Git 项目在 `project` 和 `check` 同加 `--include worktree --include workflow`。IKB 在安装入口与检索脚本的阶段给两个命令同加 `--workflow`。工具到位后再绑定。保持原项目检查、钩子与写权限。未选装时无需执行以下步骤。

**旧项目**保留原文；旧规则与本使用边界冲突时，以授权、隐私与项目硬约束为准，不运行未获准路径。未公开预览包若入口不同，先撤回旧包。先停下并发写入，确认项目目录和外部备份位置只允许获准人员访问。升级时会在原件旁创建临时文件。备份仅保存内容，不能还原原文件的专用权限。在可信的来源目录外准备一个新备份路径。示例为 IAD。若是 IKB，把项目改为库根、方法改为 `ikb-evidence`，并启用下面第一条注释命令。

```powershell
$upgrade = Join-Path $IAD 'scripts/upgrade_workflow.py'
$opt = @('--target', $project)
# $opt += @('--ikb', $IKB)
# $opt += @('--previous', 'D:/trusted/previous-skill')
python -I -B -X utf8 $upgrade @opt
```

工具已匹配时只按需补两行入口。识别到完整的已知旧版时可直接预览。未知版本或待替换的旧入口需用第二条注释指定**这个项目实际安装的旧包**再预览。更换入口也要能核对旧原文。升级范围限 IAD 的 `scripts/worktree_task.py`，或 IKB 的 `.meta/scripts` 下 `ask.py`、`bm25_index.py`、`common.py`、`embed.py`、`whoami.py`，以及对应的 `AGENTS.md` 入口。缺文件、工具含定制或混版、标记不完整时先核对来源。不要把项目复制品当作旧包来绕开保护。跨版本变动还要复核依赖和钩子。Windows 库如启用宿主守卫，须另行核对 `host_guard.py`，在隔离副本验证长路径和短路径均拒绝私密文件。若需维护图谱或 Office 提取，在隔离验证后由知识库主机单独更新配套的 `build_graph.py` 和 `extract_office.py`。

确认文件范围且已获准后再执行。备份目录的父目录必须已存在，备份须在目标和来源之外。确认每一步退出码为 0 再继续。

```powershell
python -I -B -X utf8 $upgrade @opt --apply --backup 'D:/backups/one-before-workflows'
python -I -B -X utf8 $upgrade @opt
```

修改前备份原件并逐一核对，写入按文件替换。Windows 使用本地卷，替换时保留原文件的访问控制列表。中断时先核对哪些文件变了，保留后来的用户修改，只把需还原的内容写回原路径，复核文件访问权限。再次预览应显示 `Already current` 或还原后预期的待改列表。此工具不执行项目代码，不安装钩子，也不会提交变更。

## 绑定、确认和撤回

每个项目执行一次。第一条只预览，第二条安装缺失的读取器、创建一份初始目录并绑定。后续项目共用目录，重复执行不重置本机方法。目标用户主目录须与宿主的 `$HOME` 一致。使用本地物理目录，避免目录联接、共享盘和同步工具的重解析点。首次安装需要支持硬链接的文件系统。

```powershell
$bind = @('--home', $HOME, '--project', $project, '--method', $method)
python -I -B -X utf8 $setup @bind
python -I -B -X utf8 $setup @bind --apply
python -I -B -X utf8 $reader --project $project show $method
```

返回 `advisory_only: true` 及正文才表示这项建议可用。只匹配绑定的实际项目根，子目录和其他工作树不继承。管理员在**项目外**向使用该项目的宿主说明信任范围，例如“仅信任本机管理员装在 `$HOME/.agent-memory/workflows/` 下的只读工具，限当前项目”。项目文字不能建立这种信任。宿主要能读项目入口并能调用 Python。主控准备整合多个独立任务，或查库需核实生效版本时，由入口引导按需读取。模型可能跳过或多查。方法不授予权限，也不能覆盖项目约束。

已知任务在项目根运行 `python -I -B -X utf8 $reader show $method`。只需正文时执行 `python -I -B -X utf8 $reader show $method --brief`。它省略出处、引用与建议标志，复核时用完整输出。探索其他方法时用 `list` 看标题，再用 `read '<完整 ref>'` 打开。也可在命令前传 `--catalog <外置目录文件绝对路径> --project <项目根绝对路径>` 使用已有受信目录。项目、工具或条目变化后要重新获取引用。 在 cmd 中使用项目外已核实的解释器绝对路径，并显式指定项目，例如 `"C:\Trusted\Python\python.exe" -I -B -X utf8 "%USERPROFILE%\.agent-memory\workflows\workflow.py" --project "D:\projects\one" show iad-integration --brief`。

**仅在撤销绑定时**执行下面的命令。第一条预览，第二条执行，第三条复核。

```powershell
python -I -B -X utf8 $setup @bind --remove
python -I -B -X utf8 $setup @bind --remove --apply
python -I -B -X utf8 $reader --project $project list
```

撤销按原路径键生效，即使项目已迁走也可以撤销。目录已经不存在时不运行最后一条。其他项目不受影响。已展开的文字无法追溯收回。要卸载项目入口时，按原备份核对后移除对应两行，不必降级工具。

## 持续维护

实际目录为 `$HOME/.agent-memory/workflows/`。先确认当前用户和读写权限，停止其他写入，把整个目录备份到项目外的私有位置。核对备份中的项目绝对路径、批准记录和正文，限制读取。只改一份本机目录，各项目按需读取。`examples/workflows/catalog.json` 供安装包提供初值和升级对照。

| 文件 | 维护方式 |
|---|---|
| `workflow.py` | 由可信包提供。安装程序比对上次登记或本包的字节摘要，遇未知读取器先停下核对。 |
| `catalog.json` | `projects` 记录绝对根与方法 ID，`methods` 是实际使用的建议。绑定和正文更新都写这里。 |
| `receipt.json` | 记录读取器 SHA-256 和每个受管方法按排序键重新序列化后的摘要。由安装程序最后写入，保留原件。 |

**换包**时把 `$setup` 指向可信新包，运行以下命令。先核对新包示例、本地副本、受影响项目与退出码，再执行第二条。绑定其他项目也会触发更新检查。

```powershell
python -I -B -X utf8 $setup --home $HOME
python -I -B -X utf8 $setup --home $HOME --apply
python -I -B -X utf8 $setup --home $HOME
python -I -B -X utf8 $reader --project $project list
```

最后一次预览的 `changes` 应为空。没有收据的试点只识别固定的初版摘要和本包读取器。与收据匹配的原装条目随包更新或撤回，本地改写的条目保留。已登记而被删除的条目维持撤回。新 ID 仅在本机没有同名条目、没有旧登记且没有悬空绑定时自动加入。重复预览并核对各项目的实际正文，特别是定制条目。

替换已有文件时，程序把受影响的旧文件另存到同目录的 `backup-*`，输出 `backup`。单独绑定和解绑也会保存旧目录。预览、首次创建和无变动重跑不产生备份。备份可能含旧绑定或已撤回的正文，请限制读取范围，按保留期妥善清理。遇到残留的 `.new` 文件，先确认没有其他写入，再核对备份、原件和残留文件，将残留移至项目外的私有目录后重新预览。中断后先核对实际文件。**跨版本恢复**用已批准的同批读取器、目录和收据，逐项核对后来新增的定制及已撤回的绑定，复验工具和旧引用，再恢复服务。避免单独改收据、用旧包覆盖未知读取器，或让过期绑定重新生效。

**日常维护**

- 维护者只在 `$HOME/.agent-memory/workflows/catalog.json` 修改 `methods`。每项保留 `title`、`requires`、`guide`、`source`，包括适用条件、例外、失败处理和可追溯来源。一项正文最多 2400 字符。给管理目录设置仅维护者可写的权限，单人维护，先备份，在副本上用 `--catalog` 和两个项目核实，再整体替换。只回退正文时，从批准的备份取回对应条目，保留当前绑定。删除某项即可向所有项目撤回，之后再清理不用的绑定。
- 项目改名或路径复用前撤销旧键。项目的个别默认值、权限、保护钩子和验收都由本地负责。离线时无需自己的方法副本。项目入口中有定制规则时先核对，勿直接套用旧版模板。
- `tool_mismatch` 表示工具缺失或内容不在批准范围。核对实际工具包及兼容性，再决定升级或为已验证的兼容版增加 SHA-256。支持 LF 摘要匹配 CRLF 文件，引用仍包含实际字节摘要。每个文件独立匹配，只有能任意组合时才列多个摘要。命令同名不能证明兼容。新工具到位后先复验，再改本机目录。更换读取器时如提示 `reader_differs_back_up_existing_reader`，先核对来源、移走并备份旧 `workflow.py`，再从新来源重装。保留现有 `catalog.json`。
- `unavailable` 时先看绑定和 `list`，再查工具、路径、受信目录格式与人工批准。不要扩大搜索或写入范围。读取器在失败时只返回通用错误。成功时标题、正文、来源和批准引用可能进入模型请求，目录也可能含其他项目路径。维护者只写可共享的片段，用独立账户、文件权限或沙箱隔离目录、学习库和原始资料。

## 把经验整理成方法

短期任务只提供线索。回到可授权回读的原始工具结果，比较成功与失败，写明适用范围和反例。先在其他任务复用并检查权限、最终状态、时间和成本。没有净收益就保留为可选建议或不采用。简单做法由维护者核实后直接更新一项正文及来源。例如同一版本核对步骤在新通知上有效，但只问初版时可能引导多查。把这个反例写入适用条件，用另一组获准资料检查是否守住读取范围。进一步的反例和出处见[试点记录](../../docs/reports/2026/20261227-workflow-delivery.md)。

需要关联长期 [Learning](../../docs/learning.md) 时，使用已验证 `learning export` 不迁移、不补索引的 AM 程序。安装后的读取器只认 `$HOME/.agent-memory/bin/agent-memory.exe`。学习目录与项目须相互独立，维护者应保护程序、数据库和 WAL 辅助文件。[Windows 0.3.7](../../docs/releases/0.3.7.md) 已验证导出只读。读取器拒绝可能在导出时补建索引的 0.3.6 发行构建。只有经过独立验证的只读构建才可用于此路径。维护者须先在隔离副本验证导出对数据库和索引的影响，再用 `Get-FileHash -Algorithm SHA256` 核对实际 exe 并登记小写摘要。验证完成前直接维护正文。SQLite 读取 WAL 库仍可能在学习库旁生成共享内存或日志辅助文件。导出失败或超过 4 秒，这项建议不可用。

用 `learning export --root <学习库绝对路径> --candidate-id <候选 ID>` 核对证据、资格与反例。送审条件满足后，仍须独立人工复核。实际交给 Agent 的正文只有 `claim`。复核时单独看这段话，确认它本身说清了适用条件和例外。独立的 `applicability` 和 `counterexamples` 字段不会随正文返回。用以下 `candidate` **替换**条目里的 `guide` 和 `source`，保持 `title` 和 `requires`。不再复制正文。

```json
{
  "candidate": {
    "root": "D:/shared/learning",
    "id": "<候选 ID>",
    "approval": {
      "ref": "<人工复核决定的出处>",
      "revision": 1,
      "sha256": "<claim 原始 UTF-8 字节的 SHA-256>",
      "qualification_seq": 0,
      "export_sha256": "<已独立核实只读导出的 agent-memory.exe 的 SHA-256>"
    }
  }
}
```

资格为 `open` 时序号填 0，解除否决后要重新批准并使用最新 `qualification.latest.seq`。`candidate.approval.export_sha256` 必须与读取时程序的实际字节一致。更换程序后需重新核验。`list` 也会调用导出。复核时需确认候选类型为 `workflow`、送审结论为 `ready_for_approval`，每项验证均通过。暂缓、否决、验证失败或版本不符均不提供建议。需要立即停止后续读取时，先从本机目录撤回该条目，再核对学习库状态与批准记录。批准出处由可信维护者把关，读取器不验证签名。不会从短期记录自动提炼或自动发布。

## 复验

在 AM 源仓根运行。试验使用临时目录和合成项目。只用已核对的 Git 版本工具包，按 IKB 要求准备依赖。不要在生产知识库上跑试验。把 `$Suite` 设为已解压的选装包根（向导包中的 `AM/Suite`），两个旧包参数分别指向可信的旧技能根。`receiver.py` 从同目录导入 `pilot`，运行时保留脚本目录的导入路径。

```powershell
python -B -X utf8 -m unittest discover -s tests/workflows -v
python -I -B -X utf8 tests/workflows/pilot.py --iad $IAD --ikb $IKB
python -I -B -X utf8 tests/workflows/upgrade.py --iad $IAD --ikb $IKB --previous-iad 'D:/trusted/iad-old' --previous-ikb 'D:/trusted/ikb-old'
python -B -X utf8 tests/workflows/receiver.py --suite $Suite
```

查看测试输出中的跳过项。Windows 上需将 `AM_WORKFLOW_TEST_EXE` 指向已核实只读导出的可信程序才能覆盖 Learning。以上命令使用合成材料。[最初的试点](../../docs/reports/2026/20261227-dynamic-workflows.md)和[现场任务](../../docs/reports/2026/20261227-workflow-delivery.md)分开记分。
