# agent-memory-common.ps1 — agent-memory 分发物的共享校验函数（由 61 / 62 / 90 与构建脚本点源）
# 单一实现点：分发物清单读取与内容校验、源码树哈希、PE 头部、GUI 依赖扫描、空运行时根检查。
# 只读：本文件不写任何文件，不联网，不读取真实会话目录。
$script:AgentMemoryDistSchema = 'agent-memory/dist-manifest@1'
$script:AgentMemoryTarget = 'x86_64-pc-windows-msvc'
$script:AgentMemoryBinaryName = 'agent-memory.exe'
# 桌面/图形栈 DLL：出现任一即证明二进制链接了 GUI 依赖（P6 要求无 GUI 依赖）
$script:AgentMemoryGuiDlls = @(
    'user32.dll', 'gdi32.dll', 'dwmapi.dll', 'comctl32.dll', 'shell32.dll',
    'ole32.dll', 'oleaut32.dll', 'd3d11.dll', 'dxgi.dll', 'uxtheme.dll'
)
# 动态 CRT：命中即说明目标机需要 VC++ 运行库（静态 CRT 构建不出现这些导入）
$script:AgentMemoryDynamicCrtPattern = '^(vcruntime\d+\.dll|msvcp\d+\.dll|ucrtbase\.dll|concrt\d+\.dll|api-ms-win-crt-.+\.dll)$'

# `%TEMP%` (or any caller-supplied root) can be an 8.3 short path while
# Get-ChildItem returns long paths; a length-based Substring would then cut
# the root in the middle. Resolve once, at the entry of every path helper.
function Resolve-AgentMemoryLongPath {
    param([Parameter(Mandatory)][string]$Path)
    try {
        if (Test-Path -LiteralPath $Path) { return (Get-Item -LiteralPath $Path).FullName }
    } catch {
        # Fall through: GetFullPath still normalises the spelling.
    }
    return [System.IO.Path]::GetFullPath($Path)
}

function Get-AgentMemoryFileSha256 {
    param([Parameter(Mandatory)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "文件缺失：$Path" }
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try { $hash = $sha.ComputeHash($stream) } finally { $sha.Dispose() }
    } finally { $stream.Dispose() }
    return ([System.BitConverter]::ToString($hash) -replace '-', '').ToLowerInvariant()
}

# 构建输入 = 会改变发布二进制的文件（Cargo.toml / 锁文件 / 工具链钉定 / 构建脚本 / src 全部文件）。
# tests 不参与：测试改动不改变二进制，纳入会让分发物与源码无故失配。
function Get-AgentMemorySourceFiles {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    $crateRoot = Resolve-AgentMemoryLongPath -Path (Join-Path $SuiteRoot 'agent-memory')
    $files = [System.Collections.Generic.List[string]]::new()
    foreach ($rel in @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'build/build-release.ps1')) {
        if (-not (Test-Path -LiteralPath (Join-Path $crateRoot $rel) -PathType Leaf)) { throw "构建输入缺失：agent-memory/$rel" }
        $files.Add("agent-memory/$rel")
    }
    $srcRoot = Join-Path $crateRoot 'src'
    if (-not (Test-Path -LiteralPath $srcRoot -PathType Container)) { throw '构建输入缺失：agent-memory/src' }
    foreach ($file in Get-ChildItem -LiteralPath $srcRoot -Recurse -File -Force -ErrorAction Stop) {
        if ($file.Name.StartsWith('.')) { continue }
        $rel = $file.FullName.Substring($crateRoot.Length + 1) -replace '\\', '/'
        $files.Add("agent-memory/$rel")
    }
    return $files.ToArray()
}

# 源码树哈希：按相对路径序（序号排序）取「路径 \0 内容 \0」喂 SHA-256，内容先把 CRLF 归一为 LF。
# 换行归一让同一提交在 autocrlf 检出（CRLF）与 worktree / 其他设备（LF）上得到同一哈希；
# rustc 读源码时同样归一 CRLF，换行差异不改变发布二进制。
# 归一用 ISO-8859-1（码点与字节一一对应）往返，字节级精确，非文本字节原样保留。
function Get-AgentMemorySourceTreeHash {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    $paths = Get-AgentMemorySourceFiles -SuiteRoot $SuiteRoot
    [System.Array]::Sort($paths, [System.StringComparer]::Ordinal)
    $latin1 = [System.Text.Encoding]::GetEncoding(28591)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $buffer = [System.IO.MemoryStream]::new()
        try {
            foreach ($relative in $paths) {
                $full = Join-Path $SuiteRoot ($relative -replace '/', '\')
                $name = [System.Text.Encoding]::UTF8.GetBytes($relative)
                $body = $latin1.GetBytes($latin1.GetString([System.IO.File]::ReadAllBytes($full)).Replace("`r`n", "`n"))
                $buffer.Write($name, 0, $name.Length)
                $buffer.WriteByte(0)
                $buffer.Write($body, 0, $body.Length)
                $buffer.WriteByte(0)
            }
            $hash = $sha.ComputeHash($buffer.ToArray())
        } finally { $buffer.Dispose() }
    } finally { $sha.Dispose() }
    return ([System.BitConverter]::ToString($hash) -replace '-', '').ToLowerInvariant()
}

function Get-AgentMemoryDistDir {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    return (Join-Path $SuiteRoot 'assets\dist\agent-memory')
}

# 语义辅助脚本（配置 embedding 且 backend=python 时使用）：二进制从 exe 目录及其祖先查找
# <ancestor>\scripts\recall_embedding.py（次选 <ancestor>\assets\scripts\），见
# agent-memory\src\recall\semantic\embed.rs resolve_script。安装位置必须命中该查找，
# 否则生产安装下 Archive 语义检索恒为 script_unavailable。
# 单一实现点：来源路径、安装路径、期望哈希都由本文件给出，61 安装与 90 审计共用。
# 来源 = 套件 assets\scripts（与 61/90 本身同属套件脚本，随套件目录分发，不复制进
# assets\dist —— dist 只承载需 Rust 工具链构建的二进制；脚本身份由 Git 与哈希核对保证）。
$script:AgentMemoryHelperScriptName = 'recall_embedding.py'
$script:AgentMemoryHelperScriptRelPath = 'assets\scripts\recall_embedding.py'

function Get-AgentMemoryHelperScriptSourcePath {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    return (Join-Path $SuiteRoot $script:AgentMemoryHelperScriptRelPath)
}

function Get-AgentMemoryHelperScriptInstallPath {
    param([Parameter(Mandatory)][string]$UserRoot)
    return (Join-Path $UserRoot ('.agent-memory\scripts\' + $script:AgentMemoryHelperScriptName))
}

# 期望哈希 = 套件源文件哈希（唯一事实源）。安装与审计都按它核对已安装副本：
# 脚本缺失、被改、或安装的是别的版本，一律显式失败而不是静默降级。
function Get-AgentMemoryHelperScriptExpectation {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    $sourcePath = Get-AgentMemoryHelperScriptSourcePath -SuiteRoot $SuiteRoot
    if (-not (Test-Path -LiteralPath $sourcePath -PathType Leaf)) {
        throw "语义辅助脚本来源缺失：$sourcePath（套件不完整；同步 assets\scripts 后重试）"
    }
    return [pscustomobject]@{
        Path = $sourcePath
        Sha256 = (Get-AgentMemoryFileSha256 -Path $sourcePath)
    }
}

# 工具链钉定单一来源：agent-memory\rust-toolchain.toml（channel + targets）。
# 构建脚本、安装/审计校验都从这里读，不在脚本里另写版本字面量。
function Get-AgentMemoryPinnedToolchain {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    $path = Join-Path $SuiteRoot 'agent-memory\rust-toolchain.toml'
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "工具链钉定缺失：$path" }
    $text = [System.IO.File]::ReadAllText($path)
    if ($text -notmatch 'channel\s*=\s*"([^"]+)"') { throw "rust-toolchain.toml 缺 channel：$path" }
    $channel = $Matches[1]
    if ($text -notmatch 'targets\s*=\s*\[([^\]]*)\]') { throw "rust-toolchain.toml 缺 targets：$path" }
    $targets = @([regex]::Matches($Matches[1], '"([^"]+)"') | ForEach-Object { $_.Groups[1].Value })
    return [pscustomobject]@{ Path = $path; Channel = $channel; Targets = $targets }
}

# 读取并严格校验 build-manifest.json（字段、钉定 target、哈希形状、谱系自洽）。
# 缺失或形状不合法一律抛错：目标机不得现场构建替代品。
# PS 5.1 与 PS 7 的 ConvertFrom-Json 对 ISO 时间分别给 string / [datetime]，因此 builtAtUtc
# 一律从原始 JSON 文本取值并归一，避免类型差异导致误报（PS 7 下曾把 10/25/2026 18:02:16 判为非法）。
function Read-AgentMemoryDistManifest {
    param([Parameter(Mandatory)][string]$DistDir)
    $path = Join-Path $DistDir 'build-manifest.json'
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "预编译分发物清单缺失：$path。套件不完整：离线安装只消费预编译分发物，不得现场安装 Rust 工具链重建（见 assets\references\agent-memory-archive.md）"
    }
    $raw = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8)
    try {
        $manifest = $raw | ConvertFrom-Json
    } catch {
        throw "预编译分发物清单不是合法 JSON：$path（$($_.Exception.Message)）"
    }
    $names = @($manifest.PSObject.Properties.Name)
    foreach ($required in @('schema', 'component', 'version', 'target', 'profile', 'binary', 'binarySha256', 'binaryBytes', 'peHeader', 'toolchain', 'build', 'source', 'runtime', 'license')) {
        if ($names -notcontains $required) { throw "预编译分发物清单缺字段 $required：$path" }
    }
    if ($manifest.schema -ne $script:AgentMemoryDistSchema) { throw "分发物清单 schema 非预期：$($manifest.schema)" }
    if ($manifest.component -ne 'agent-memory') { throw "分发物清单 component 非预期：$($manifest.component)" }
    if ($manifest.target -ne $script:AgentMemoryTarget) { throw "分发物 target 必须钉定为 $($script:AgentMemoryTarget)，实际 $($manifest.target)" }
    if ($manifest.profile -ne 'release') { throw "分发物必须是 release 构建，实际 profile $($manifest.profile)" }
    if ($manifest.binary -ne $script:AgentMemoryBinaryName) { throw "分发物二进制名非预期：$($manifest.binary)" }
    if ($manifest.peHeader -ne 'MZ') { throw "分发物清单 peHeader 非 MZ：$($manifest.peHeader)" }
    if ("$($manifest.binarySha256)" -notmatch '^[0-9a-f]{64}$') { throw "分发物清单 binarySha256 非法：$($manifest.binarySha256)" }
    # 谱系自洽：commit 指向"确实包含本次构建输入"的提交（可为 HEAD 的祖先，见 Assert-AgentMemoryLineage），
    # 工作区有未提交改动时为 null（baseCommit 记当前 HEAD 作上下文）。
    if ("$($manifest.source.baseCommit)" -notmatch '^[0-9a-f]{40}$') { throw "分发物清单 source.baseCommit 非 40 位 Git commit：$($manifest.source.baseCommit)" }
    $treeDirtyValue = $manifest.source.treeDirty
    if ($treeDirtyValue -isnot [bool]) { throw "分发物清单 source.treeDirty 必须是布尔值：$treeDirtyValue" }
    if ($treeDirtyValue) {
        if ($null -ne $manifest.source.commit) { throw "分发物清单 source.treeDirty=true 时 source.commit 必须为 null（不得指向不含构建输入的提交）" }
    } else {
        if ("$($manifest.source.commit)" -notmatch '^[0-9a-f]{40}$') { throw "分发物清单 source.commit 非 40 位 Git commit：$($manifest.source.commit)" }
    }
    if ("$($manifest.source.treeSha256)" -notmatch '^[0-9a-f]{64}$') { throw "分发物清单 source.treeSha256 非法：$($manifest.source.treeSha256)" }
    if ("$($manifest.toolchain.pinnedChannel)" -notmatch '^\d+\.\d+\.\d+$') { throw "工具链 channel 非法：$($manifest.toolchain.pinnedChannel)" }
    if ("$($manifest.toolchain.rustcVersion)" -notmatch ('^rustc ' + [regex]::Escape("$($manifest.toolchain.pinnedChannel)") + ' \(')) { throw "分发物 rustc 版本与钉定 channel 不符：$($manifest.toolchain.rustcVersion) / $($manifest.toolchain.pinnedChannel)" }
    if (-not $manifest.toolchain.locked) { throw '分发物必须由 --locked 构建（锁文件生效）' }
    if (-not $manifest.toolchain.crtStatic) { throw '分发物必须用静态 CRT 构建（RUSTFLAGS=-C target-feature=+crt-static），否则目标机需要 VC++ 运行库' }
    if ("$($manifest.build.rustflags)" -notmatch 'crt-static') { throw "分发物清单 build.rustflags 未记录 crt-static：$($manifest.build.rustflags)" }
    if ($manifest.build.script -ne 'agent-memory/build/build-release.ps1') { throw "分发物构建脚本记录非预期：$($manifest.build.script)" }
    $builtAtText = "$($manifest.build.builtAtUtc)"
    if ($builtAtText -notmatch '^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$') {
        $rawMatch = [regex]::Match($raw, '"builtAtUtc"\s*:\s*"([^"]+)"')
        if (-not $rawMatch.Success) { throw "分发物构建时间无法取值：$builtAtText" }
        $builtAtText = $rawMatch.Groups[1].Value
    }
    if ($builtAtText -notmatch '^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$') { throw "分发物构建时间格式非预期：$builtAtText" }
    $manifest.build.builtAtUtc = $builtAtText
    if (@($manifest.runtime.guiDependencies).Count -ne 0) { throw "分发物清单声明了 GUI 依赖：$(@($manifest.runtime.guiDependencies) -join ', ')" }
    if ($manifest.runtime.requiresRust -or $manifest.runtime.requiresPython -or $manifest.runtime.requiresNode) { throw '分发物声明了运行时语言依赖；目标机只允许消费预编译二进制' }
    if ("$($manifest.license.notice)" -ne 'NOTICE') { throw "分发物必须随行 cc-switch NOTICE，清单记录 $($manifest.license.notice)" }
    return $manifest
}

# 内容校验：清单 ↔ 分发物 exe ↔ 随行许可文件 + 二进制导入表（无 GUI / 无动态 CRT）。
# 任一不符即抛错（反向用例：篡改分发物必报）。
function Assert-AgentMemoryDistIntact {
    param(
        [Parameter(Mandatory)][string]$SuiteRoot,
        [string]$DistDir
    )
    if (-not $DistDir) { $DistDir = Get-AgentMemoryDistDir -SuiteRoot $SuiteRoot }
    $manifest = Read-AgentMemoryDistManifest -DistDir $DistDir
    $exe = Join-Path $DistDir $manifest.binary
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw "预编译二进制缺失：$exe。离线安装必须显式失败而不是现场构建（见 assets\references\agent-memory-archive.md）"
    }
    $actual = Get-AgentMemoryFileSha256 -Path $exe
    if ($actual -ne $manifest.binarySha256) {
        throw "分发物被篡改或清单过期：$exe 实际 SHA256 $actual，清单记录 $($manifest.binarySha256)"
    }
    $size = (Get-Item -LiteralPath $exe).Length
    if ($size -ne [int64]$manifest.binaryBytes) { throw "分发物大小与清单不符：实际 $size 字节，清单 $($manifest.binaryBytes)" }
    if ($manifest.peHeader -ne 'MZ') { throw "分发物不是 PE 可执行文件（文件头非 MZ）：$exe" }
    $hardened = Assert-AgentMemoryBinaryHardened -Path $exe
    foreach ($name in @($manifest.license.notice, $manifest.license.license)) {
        $distCopy = Join-Path $DistDir $name
        $sourceCopy = Join-Path $SuiteRoot "agent-memory\$name"
        if (-not (Test-Path -LiteralPath $distCopy -PathType Leaf)) { throw "分发物缺随行许可文件：$distCopy" }
        if (-not (Test-Path -LiteralPath $sourceCopy -PathType Leaf)) { throw "许可来源缺失：$sourceCopy" }
        if ((Get-AgentMemoryFileSha256 -Path $distCopy) -ne (Get-AgentMemoryFileSha256 -Path $sourceCopy)) {
            throw "分发物随行许可文件与 agent-memory\$name 不一致（来源声明必须随二进制保留）"
        }
    }
    return [pscustomobject]@{ Manifest = $manifest; ExePath = $exe; Sha256 = $actual; Imports = $hardened.Imports }
}

# PE 导入表解析（读 IMAGE_IMPORT_DESCRIPTOR 的 DLL 名），取代按字节 ASCII 猜测：
# 只有真正链接的 DLL 才算依赖，文档/字符串常量里的同名文本不会误报。
# 只按需读取 PE 头部区块与导入表窗口（几 KB 的 seek+read），不再 ReadAllBytes 把
# 整个分发物 exe（约 18 MB）读进内存。
function Get-AgentMemoryPeMetadata {
    param([Parameter(Mandatory)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "文件缺失：$Path" }
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $fileLength = $stream.Length
        if ($fileLength -lt 0x40) { throw "不是 PE 文件（文件头非 MZ）：$Path" }
        $readChunk = {
            param([int]$Offset, [int]$Length)
            if ($Offset -lt 0 -or ($Offset + $Length) -gt $fileLength) { throw ("PE 偏移越界：0x{0:X}（{1}）" -f $Offset, $Path) }
            [void]$stream.Seek($Offset, [System.IO.SeekOrigin]::Begin)
            $buffer = New-Object byte[] $Length
            $filled = 0
            while ($filled -lt $Length) {
                $read = $stream.Read($buffer, $filled, $Length - $filled)
                if ($read -le 0) { throw ("PE 读取中断：0x{0:X}（{1}）" -f $Offset, $Path) }
                $filled += $read
            }
            return $buffer
        }
        $u16 = { param([byte[]]$bytes, [int]$offset) [System.BitConverter]::ToUInt16($bytes, $offset) }
        $u32 = { param([byte[]]$bytes, [int]$offset) [System.BitConverter]::ToUInt32($bytes, $offset) }
        $asciiIn = {
            param([byte[]]$bytes, [int]$offset)
            $end = $offset
            while ($end -lt $bytes.Length -and $bytes[$end] -ne 0) { $end++ }
            [System.Text.Encoding]::ASCII.GetString($bytes, $offset, $end - $offset)
        }
        $probe = & $readChunk 0 0x40
        if ($probe[0] -ne 0x4D -or $probe[1] -ne 0x5A) { throw "不是 PE 文件（文件头非 MZ）：$Path" }
        $peOffset = [int](& $u32 $probe 0x3C)
        if ($peOffset -le 0 -or $peOffset + 24 -ge $fileLength) { throw "PE 头偏移非法：$peOffset" }
        # 头部区块：DOS 头 + PE 签名 + COFF + 可选头 + 节表，一次读入（典型 < 2 KB）
        $headSize = $peOffset + 4 + 20 + 240 + (40 * 96)
        if ($headSize -gt $fileLength) { $headSize = [int]$fileLength }
        $head = & $readChunk 0 $headSize
        if ((& $asciiIn $head $peOffset) -ne 'PE') { throw "PE 签名缺失：$Path" }
        $coff = $peOffset + 4
        $machine = & $u16 $head $coff
        $sectionCount = [int](& $u16 $head ($coff + 2))
        $optionalSize = [int](& $u16 $head ($coff + 16))
        $optional = $coff + 20
        if (($optional + $optionalSize + 40 * $sectionCount) -gt $head.Length) { throw ("PE 头部区块越界（节表异常）：$Path") }
        $magic = & $u16 $head $optional
        if ($magic -eq 0x20B) { $dataDirectory = $optional + 112 }
        elseif ($magic -eq 0x10B) { $dataDirectory = $optional + 96 }
        else { throw ("未知可选头 Magic 0x{0:X4}：$Path" -f $magic) }
        $subsystem = & $u16 $head ($optional + 68)
        $importRva = [int](& $u32 $head ($dataDirectory + 8))
        $sections = @()
        $sectionStart = $optional + $optionalSize
        for ($i = 0; $i -lt $sectionCount; $i++) {
            $base = $sectionStart + 40 * $i
            $virtualSize = [int](& $u32 $head ($base + 8))
            $virtualAddress = [int](& $u32 $head ($base + 12))
            $rawSize = [int](& $u32 $head ($base + 16))
            $rawPointer = [int](& $u32 $head ($base + 20))
            $sections += [pscustomobject]@{
                VirtualAddress = $virtualAddress
                Span = [Math]::Max($virtualSize, $rawSize)
                RawPointer = $rawPointer
            }
        }
        $rvaToOffset = {
            param([int]$rva)
            foreach ($section in $sections) {
                if ($rva -ge $section.VirtualAddress -and $rva -lt ($section.VirtualAddress + $section.Span)) {
                    return $rva - $section.VirtualAddress + $section.RawPointer
                }
            }
            return -1
        }
        $imports = @()
        if ($importRva -ne 0) {
            $cursor = & $rvaToOffset $importRva
            if ($cursor -lt 0) { throw ("导入表 RVA 无对应节：0x{0:X}（{1}）" -f $importRva, $Path) }
            # 描述符逐条（20 B）读，DLL 名按名 RVA 读一段短窗口；异常节表最多扫 4096 条。
            for ($descriptor = 0; $descriptor -lt 4096; $descriptor++) {
                if ($cursor + 20 -gt $fileLength) { break }
                $entry = & $readChunk $cursor 20
                $originalThunk = & $u32 $entry 0
                $nameRva = [int](& $u32 $entry 12)
                $firstThunk = & $u32 $entry 16
                if ($originalThunk -eq 0 -and $nameRva -eq 0 -and $firstThunk -eq 0) { break }
                if ($nameRva -eq 0) { break }
                $nameOffset = & $rvaToOffset $nameRva
                if ($nameOffset -lt 0) { throw ("导入 DLL 名 RVA 无对应节：0x{0:X}（{1}）" -f $nameRva, $Path) }
                $nameWindow = & $readChunk $nameOffset 256
                $imports += (& $asciiIn $nameWindow 0)
                $cursor += 20
            }
        }
        if ($imports.Count -eq 0) { throw "未解析到任何导入 DLL（PE 结构异常或解析失败）：$Path" }
        return [pscustomobject]@{
            Path = $Path
            Machine = $machine
            Magic = $magic
            Subsystem = $subsystem
            ImportRva = $importRva
            Imports = @($imports | Sort-Object -Unique)
        }
    } finally {
        $stream.Dispose()
    }
}

# 二进制硬化检查：无桌面 GUI 栈、无动态 CRT（否则目标机需要 VC++ 运行库）。
function Assert-AgentMemoryBinaryHardened {
    param([Parameter(Mandatory)][string]$Path)
    $metadata = Get-AgentMemoryPeMetadata -Path $Path
    $gui = @($metadata.Imports | Where-Object { $script:AgentMemoryGuiDlls -contains $_.ToLowerInvariant() })
    if ($gui.Count -gt 0) { throw "二进制链接了 GUI 依赖：$($gui -join ', ')（P6 要求无 GUI 依赖）" }
    $dynamicCrt = @($metadata.Imports | Where-Object { $_.ToLowerInvariant() -match $script:AgentMemoryDynamicCrtPattern })
    if ($dynamicCrt.Count -gt 0) {
        throw "二进制链接了动态 CRT：$($dynamicCrt -join ', ')。必须用 RUSTFLAGS=-C target-feature=+crt-static 重建（否则目标机需 VC++ 运行库）"
    }
    return [pscustomobject]@{ Imports = $metadata.Imports; GuiHits = $gui; DynamicCrtHits = $dynamicCrt; Metadata = $metadata }
}

function Get-AgentMemoryGuiDependencyHits {
    param([Parameter(Mandatory)][string]$Path)
    return @((Get-AgentMemoryPeMetadata -Path $Path).Imports | Where-Object { $script:AgentMemoryGuiDlls -contains $_.ToLowerInvariant() })
}

# 仓库副本内的谱系现状：HEAD + 构建输入的未提交改动数。非 git 副本返回 Available=$false（目标机多为整目录拷贝）。
function Get-AgentMemoryBuildScopes {
    # 与 Get-AgentMemorySourceFiles 的构建输入范围一致（目录形式给 git pathspec 用）
    return @(
        'agent-memory/Cargo.toml', 'agent-memory/Cargo.lock', 'agent-memory/rust-toolchain.toml',
        'agent-memory/build', 'agent-memory/src'
    )
}

function Get-AgentMemoryGitLineage {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    if (-not (Test-Path -LiteralPath (Join-Path $SuiteRoot '.git'))) { return [pscustomobject]@{ Available = $false } }
    $head = (& cmd /c "git -C `"$SuiteRoot`" rev-parse HEAD 2>&1" | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $head -notmatch '^[0-9a-f]{40}$') { return [pscustomobject]@{ Available = $false } }
    $scopeArgs = ((Get-AgentMemoryBuildScopes) | ForEach-Object { '"' + $_ + '"' }) -join ' '
    $lines = @((& cmd /c "git -C `"$SuiteRoot`" status --porcelain -- $scopeArgs 2>&1") | Where-Object { $_ -and $_.Trim() })
    return [pscustomobject]@{ Available = $true; Head = $head; DirtyCount = $lines.Count; DirtyLines = $lines }
}

# 提交是否存在且是 HEAD 的祖先：'ancestor' | 'not-ancestor' | 'missing'。
# 判据不用"commit == HEAD"：写入清单的提交必须再提交一次，HEAD 必然变化，字符串相等对已提交清单不可满足。
function Get-AgentMemoryLineageMode {
    # source-tracked: the suite repo itself tracks agent-memory/Cargo.toml, so
    # the manifest commit can be verified in this repository.
    # source-untracked: a local source tree exists, but the suite repo has no AM
    # history for it (typical source-only checkout plus a local build tree).
    # source-free: no agent-memory/Cargo.toml at all (bootstrap/runtime tree).
    param([Parameter(Mandatory)][string]$SuiteRoot)
    if (-not (Test-Path -LiteralPath (Join-Path $SuiteRoot 'agent-memory\Cargo.toml') -PathType Leaf)) {
        return 'source-free'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $SuiteRoot '.git'))) {
        return 'source-untracked'
    }
    & cmd /c "git -C `"$SuiteRoot`" ls-files --error-unmatch `"agent-memory/Cargo.toml`" 2>&1" | Out-Null
    if ($LASTEXITCODE -eq 0) { return 'source-tracked' }
    return 'source-untracked'
}

function Test-AgentMemoryCommitAncestry {
    param(
        [Parameter(Mandatory)][string]$SuiteRoot,
        [Parameter(Mandatory)][string]$Commit,
        [Parameter(Mandatory)][string]$Head
    )
    & cmd /c "git -C `"$SuiteRoot`" cat-file -e `"$Commit^{commit}`" 2>&1" | Out-Null
    if ($LASTEXITCODE -ne 0) { return 'missing' }
    & cmd /c "git -C `"$SuiteRoot`" merge-base --is-ancestor `"$Commit`" `"$Head`" 2>&1" | Out-Null
    if ($LASTEXITCODE -eq 0) { return 'ancestor' }
    return 'not-ancestor'
}

# 该提交的构建输入内容是否与当前工作区逐字节一致（内容判据，不是字符串判据）。
function Test-AgentMemoryCommitContainsInputs {
    param(
        [Parameter(Mandatory)][string]$SuiteRoot,
        [Parameter(Mandatory)][string]$Commit
    )
    $scopeArgs = ((Get-AgentMemoryBuildScopes) | ForEach-Object { '"' + $_ + '"' }) -join ' '
    & cmd /c "git -C `"$SuiteRoot`" diff --quiet `"$Commit`" -- $scopeArgs 2>&1" | Out-Null
    return ($LASTEXITCODE -eq 0)
}

# 谱系语义校验（90 与 build -Verify 共用同一实现）：
# - treeDirty=true：工作区必须确有构建输入改动（否则清单声称 dirty 而实际干净 → 过期）；
# - treeDirty=false：工作区不得有构建输入改动；commit 必须存在、是 HEAD 祖先，且其构建输入内容与工作区一致。
# 返回供输出的说明字符串；不满足即抛错。非 git 副本跳过（并明确说明）。
function Assert-AgentMemoryLineage {
    param(
        [Parameter(Mandatory)]$Manifest,
        [Parameter(Mandatory)][string]$SuiteRoot
    )
    $lineage = Get-AgentMemoryGitLineage -SuiteRoot $SuiteRoot
    if (-not $lineage.Available) { return '非 git 副本（整目录拷贝），跳过 commit 祖先核对' }
    $expectDirty = [bool]$Manifest.source.treeDirty
    $actualDirty = ($lineage.DirtyCount -gt 0)
    if ($expectDirty) {
        if (-not $actualDirty) {
            throw "清单谱系过期：清单 treeDirty=true 但工作区构建输入无改动（HEAD $($lineage.Head.Substring(0, 12))…）。运行 build-release.ps1 -RefreshLineage"
        }
        return "commit null（$($Manifest.source.treeDirtyFiles) 处构建输入未提交，base $($Manifest.source.baseCommit.Substring(0, 12))…）"
    }
    if ($actualDirty) {
        throw "清单 treeDirty=false 但工作区有 $($lineage.DirtyCount) 处构建输入改动；要么提交并用 -RefreshLineage 记录，要么重建分发物"
    }
    $ancestry = Test-AgentMemoryCommitAncestry -SuiteRoot $SuiteRoot -Commit $Manifest.source.commit -Head $lineage.Head
    if ($ancestry -eq 'missing') {
        throw "清单 source.commit $($Manifest.source.commit) 在仓库中不存在；运行 build-release.ps1 -RefreshLineage 重新记录"
    }
    if ($ancestry -eq 'not-ancestor') {
        throw "清单 source.commit $($Manifest.source.commit) 不是 HEAD $($lineage.Head) 的祖先（历史被改写或清单来自其他分支）"
    }
    if (-not (Test-AgentMemoryCommitContainsInputs -SuiteRoot $SuiteRoot -Commit $Manifest.source.commit)) {
        throw "清单 source.commit $($Manifest.source.commit.Substring(0, 12))… 的构建输入与当前工作区不一致（改了源码没重发分发物）"
    }
    $relation = if ($Manifest.source.commit -eq $lineage.Head) { 'HEAD' } else { 'HEAD 祖先' }
    return "commit $($Manifest.source.commit.Substring(0, 12))…（$relation）"
}

# P6 交付物（入库/入分发物）固定清单：凭据扫描的覆盖范围，存在即扫。
# 完整套件含 agent-memory README 时，P6 报告必须全部存在；精简验收沙箱不复制这些文档。
function Get-AgentMemoryLineageAudit {
    # Returns Level=SKIP|PASS|FAIL without throwing, so 90 can report SKIP for
    # source-free or source-untracked trees while a real source checkout still
    # fails closed on a missing/manipulated manifest commit.
    param(
        [Parameter(Mandatory)]$Manifest,
        [Parameter(Mandatory)][string]$SuiteRoot,
        [string]$SourceRepository = 'cenglin123/agent-memory'
    )
    $mode = Get-AgentMemoryLineageMode -SuiteRoot $SuiteRoot
    $commit = [string]$Manifest.source.commit
    $binary = [string]$Manifest.binarySha256
    if ($mode -ne 'source-tracked') {
        $reason = if ($mode -eq 'source-free') {
            'source-free bootstrap'
        } else {
            'AM source tree present locally but not tracked in this repository'
        }
        return [pscustomobject]@{
            Level = 'SKIP'
            Detail = "$reason；来源仓 $SourceRepository；提交 $commit；二进制 SHA256 $binary；仅对分发物/安装哈希做校验"
        }
    }
    try {
        $pinned = Get-AgentMemoryPinnedToolchain -SuiteRoot $SuiteRoot
        if ($Manifest.toolchain.pinnedChannel -ne $pinned.Channel) {
            throw "分发物工具链 $($Manifest.toolchain.pinnedChannel) 与 rust-toolchain.toml 钉定 $($pinned.Channel) 不一致"
        }
        if ($pinned.Targets -notcontains $Manifest.target) {
            throw "rust-toolchain.toml 未钉定分发物 target $($Manifest.target)"
        }
        $tree = Get-AgentMemorySourceTreeHash -SuiteRoot $SuiteRoot
        if ($tree -ne $Manifest.source.treeSha256) {
            throw "构建输入已变化：当前树 $($tree.Substring(0, 12))…，分发物记录 $($Manifest.source.treeSha256.Substring(0, 12))…；在维护机按 conventions 快照重建清单重发分发物"
        }
        $lineageText = Assert-AgentMemoryLineage -Manifest $Manifest -SuiteRoot $SuiteRoot
        return [pscustomobject]@{
            Level = 'PASS'
            Detail = "$lineageText；树 $($tree.Substring(0, 12))…；$($Manifest.toolchain.rustcVersion)；crt-static"
        }
    } catch {
        return [pscustomobject]@{ Level = 'FAIL'; Detail = $_.Exception.Message }
    }
}

function Get-AgentMemoryTrackedDeliverables {
    param([Parameter(Mandatory)][string]$SuiteRoot)
    $paths = @(
        'assets\scripts\00-precheck.ps1',
        'assets\scripts\61-install-agent-memory.ps1',
        'assets\scripts\62-verify-agent-memory-offline.ps1',
        'assets\scripts\63-verify-agent-memory-lineage.ps1',
        'assets\scripts\90-audit.ps1',
        'assets\scripts\agent-memory-common.ps1',
        'assets\dist\agent-memory\build-manifest.json',
        'assets\dist\agent-memory\NOTICE',
        'assets\dist\agent-memory\LICENSE',
        'assets\references\agent-memory-archive.md',
        'assets\references\conventions.md',
        'agent-memory\Cargo.toml',
        'agent-memory\Cargo.lock',
        'agent-memory\rust-toolchain.toml',
        'agent-memory\NOTICE',
        'agent-memory\LICENSE',
        'agent-memory\README.md',
        'agent-memory\build\build-release.ps1',
        'agent-memory\docs\verification\P6-ARCHIVE-COMPLETED.md',
        'agent-memory\docs\verification\P6-FIX-COMPLETED.md',
        'agent-memory\docs\verification\P6-LINEAGE-FIXED.md',
        'agent-memory\tests\p6_cli_surface.rs',
        'README.md',
        'INSTALL.md',
        'AGENTS.md',
        'CHANGELOG.md',
        'CURRENT.md'
    )
    if (Test-Path -LiteralPath (Join-Path $SuiteRoot 'agent-memory\README.md') -PathType Leaf) {
        foreach ($relative in $paths | Where-Object { $_ -like 'agent-memory\docs\verification\P6-*.md' }) {
            if (-not (Test-Path -LiteralPath (Join-Path $SuiteRoot $relative) -PathType Leaf)) {
                throw "完整套件缺少 P6 验收文档：$relative"
            }
        }
    }
    $result = @()
    foreach ($relative in $paths) {
        $full = Join-Path $SuiteRoot $relative
        if (Test-Path -LiteralPath $full -PathType Leaf) { $result += $full }
    }
    $srcRoot = Join-Path $SuiteRoot 'agent-memory\src'
    if (Test-Path -LiteralPath $srcRoot -PathType Container) {
        $result += @(Get-ChildItem -LiteralPath $srcRoot -Recurse -File -Force -ErrorAction Stop | ForEach-Object { $_.FullName })
    }
    return $result
}

# 凭据模式规则（单一来源）：90 的交付物文本扫描（Get-AgentMemoryCredentialHits）与运行时根
# 对象扫描（agent-memory audit-scan）共用同一组规则。只匹配"字段名 + 赋值形态"和已知密钥前缀，
# 文档里出现的裸词（如 "credential"、"token"）不算命中。
function Get-AgentMemoryCredentialRules {
    return @(
        @{ Name = 'assigned-secret'; Pattern = '(?i)\b(api[_-]?key|secret|client[_-]?secret|password|passwd|credential|access[_-]?token|refresh[_-]?token|auth[_-]?token|private[_-]?key|session[_-]?key|bearer)\b["'']?\s*[:=]\s*["'']?([A-Za-z0-9_\-\.\/\+]{12,})' },
        @{ Name = 'known-key-prefix'; Pattern = '(?:sk-[A-Za-z0-9]{16,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16})' },
        @{ Name = 'private-key-block'; Pattern = '-----BEGIN [A-Z ]*PRIVATE KEY-----' },
        @{ Name = 'jwt'; Pattern = '\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}' }
    )
}

# 凭据模式扫描：返回命中项（路径/行号/模式名，不复制密钥原文）。
function Get-AgentMemoryCredentialScanTargets {
    param(
        [Parameter(Mandatory)][string]$SuiteRoot,
        [Parameter(Mandatory)][string]$UserRoot,
        [switch]$ScanSource
    )
    $targets = New-Object System.Collections.Generic.List[string]
    $binaryExt = @('.exe', '.dll', '.sys', '.so', '.dylib', '.pyc', '.pyd', '.zip', '.7z', '.gz', '.zst', '.whl',
                   '.png', '.jpg', '.jpeg', '.gif', '.ico', '.pdf', '.woff', '.woff2', '.ttf', '.otf',
                   '.mp3', '.mp4', '.wav', '.sqlite', '.db', '.pak', '.bin', '.onnx', '.safetensors')
    $addTree = {
        param([string]$Rel)
        $dir = Join-Path $SuiteRoot $Rel
        if (-not (Test-Path -LiteralPath $dir -PathType Container)) { return }
        foreach ($file in @(Get-ChildItem -LiteralPath $dir -Recurse -File -Force -ErrorAction SilentlyContinue)) {
            if ($binaryExt -contains $file.Extension.ToLowerInvariant()) { continue }
            $targets.Add($file.FullName)
        }
    }
    foreach ($rel in @('assets/dist', 'assets/templates', 'assets/prompts/blocks', 'assets/skills')) {
        & $addTree $rel
    }
    $releaseRoot = Join-Path $SuiteRoot 'release'
    if (Test-Path -LiteralPath $releaseRoot -PathType Container) {
        foreach ($file in @(Get-ChildItem -LiteralPath $releaseRoot -Recurse -File -Filter 'manifest.json' -Force -ErrorAction SilentlyContinue)) {
            $targets.Add($file.FullName)
        }
    }
    foreach ($rel in @('.agent-memory/install.json', '.agent-memory/recall.json', '.session-evidence/state/config.local.json')) {
        $path = Join-Path $UserRoot $rel
        if (Test-Path -LiteralPath $path -PathType Leaf) { $targets.Add($path) }
    }
    if ($ScanSource) {
        foreach ($rel in @('agent-memory/src', 'agent-memory/tests')) {
            $dir = Join-Path $SuiteRoot $rel
            if (-not (Test-Path -LiteralPath $dir -PathType Container)) { continue }
            foreach ($file in @(Get-ChildItem -LiteralPath $dir -Recurse -File -Filter '*.rs' -Force -ErrorAction SilentlyContinue)) {
                $targets.Add($file.FullName)
            }
        }
    }
    return @($targets | Sort-Object -Unique)
}

function Test-AgentMemoryCredentialSyntheticSourceHit {
    param([Parameter(Mandatory)]$Hit, [Parameter(Mandatory)][string]$SuiteRoot)
    $rel = ([string]$Hit.Path -replace '/', '\')
    if ($rel -match '^agent-memory\\tests\\') { return $true }
    if ($rel -match '^agent-memory\\src\\.*\.rs$') {
        $full = Join-Path $SuiteRoot $rel
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) { return $false }
        $lines = @(Get-Content -LiteralPath $full -Encoding UTF8)
        $cfgLine = 0
        $limit = [Math]::Min([int]$Hit.Line - 1, $lines.Count)
        for ($i = 0; $i -lt $limit; $i++) {
            if ($lines[$i] -match '#\[cfg\(test\)\]') { $cfgLine = $i + 1 }
        }
        return ($cfgLine -gt 0 -and [int]$Hit.Line -gt $cfgLine)
    }
    return $false
}

function Get-AgentMemoryCredentialScopeAudit {
    param(
        [Parameter(Mandatory)][string]$SuiteRoot,
        [Parameter(Mandatory)][string]$UserRoot,
        [switch]$ScanSource
    )
    $targets = @(Get-AgentMemoryCredentialScanTargets -SuiteRoot $SuiteRoot -UserRoot $UserRoot -ScanSource:$ScanSource)
    $hits = @(Get-AgentMemoryCredentialHits -Path $targets -SuiteRoot $SuiteRoot)
    $failHits = New-Object System.Collections.Generic.List[object]
    $infoHits = New-Object System.Collections.Generic.List[object]
    foreach ($hit in $hits) {
        if ($ScanSource -and (Test-AgentMemoryCredentialSyntheticSourceHit -Hit $hit -SuiteRoot $SuiteRoot)) {
            $infoHits.Add($hit)
        } else {
            $failHits.Add($hit)
        }
    }
    $hitText = {
        param($items)
        return (@($items | ForEach-Object { "$($_.Path):$($_.Line) [$($_.Rule)]" }) -join '；')
    }
    if ($failHits.Count -gt 0) {
        return [pscustomobject]@{
            Level = 'FAIL'
            Targets = $targets
            FailHits = $failHits.ToArray()
            InfoHits = $infoHits.ToArray()
            Detail = "凭据模式命中 $($failHits.Count) 处：$(& $hitText $failHits)（移除明文凭据；运行时不存凭据）"
        }
    }
    if ($infoHits.Count -gt 0) {
        return [pscustomobject]@{
            Level = 'INFO'
            Targets = $targets
            FailHits = @()
            InfoHits = $infoHits.ToArray()
            Detail = "源码/测试合成夹具命中 $($infoHits.Count) 处（INFO，不 FAIL）：$(& $hitText $infoHits)"
        }
    }
    return [pscustomobject]@{
        Level = 'PASS'
        Targets = $targets
        FailHits = @()
        InfoHits = @()
        Detail = "$($targets.Count) 个交付/配置/清单文件无凭据模式"
    }
}

# 凭据模式扫描：只报路径/行号/模式，不打印匹配到的值或片段。
function Get-AgentMemoryCredentialHits {
    param(
        [Parameter(Mandatory)][string[]]$Path,
        [string]$SuiteRoot
    )
    $rules = Get-AgentMemoryCredentialRules
    if ($SuiteRoot) { $SuiteRoot = Resolve-AgentMemoryLongPath -Path $SuiteRoot }
    $hits = @()
    foreach ($file in $Path) {
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { continue }
        $display = $file
        if ($SuiteRoot -and $file.StartsWith($SuiteRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
            $display = $file.Substring($SuiteRoot.Length).TrimStart('\')
        }
        $lineNumber = 0
        foreach ($line in [System.IO.File]::ReadLines($file, [System.Text.Encoding]::UTF8)) {
            $lineNumber++
            foreach ($rule in $rules) {
                if ([regex]::IsMatch($line, $rule.Pattern)) {
                    $hits += [pscustomobject]@{
                        Path = $display
                        Line = $lineNumber
                        Rule = $rule.Name
                        Excerpt = ($line.Trim() -replace '(?i)([:=]\s*["'']?)[A-Za-z0-9_\-\.\/\+]{12,}', '$1<redacted>')
                    }
                    break
                }
            }
        }
    }
    return $hits
}

# 参数拼接：PS 5.1 的 Start-Process -ArgumentList 数组按空格拼接、不加引号；
# 含空格的路径（用户目录常见）必须自行加引号。构建/安装/审计共用同一实现。
function Format-AgentMemoryArgumentLine {
    param([string[]]$Arguments)
    if (-not $Arguments) { return '' }
    return (($Arguments | ForEach-Object { if ($_ -match '[\s"]') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ } }) -join ' ')
}

# 运行进程并返回 { ExitCode; Stdout; Stderr }；不依赖 PATH（只认显式路径）。
function Invoke-AgentMemoryProcess {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [string[]]$Arguments
    )
    $argLine = Format-AgentMemoryArgumentLine -Arguments $Arguments
    # .NET Process instead of Start-Process -Wait -PassThru: on Windows PowerShell
    # 5.1 the latter throws "Process has exited, so the requested information is
    # not available" while reading ExitCode when a short-lived child exits fast,
    # which surfaced as spurious install/audit failures.
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = $argLine
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($psi)
    try {
        # Read raw bytes: the CLI writes UTF-8, while a redirected PowerShell
        # child (build/audit scripts) writes the OEM code page. Decoding is
        # decided per stream below instead of forcing one encoding on both.
        $outBuffer = New-Object System.IO.MemoryStream
        $errBuffer = New-Object System.IO.MemoryStream
        $outTask = $process.StandardOutput.BaseStream.CopyToAsync($outBuffer)
        $errTask = $process.StandardError.BaseStream.CopyToAsync($errBuffer)
        $process.WaitForExit()
        $exitCode = $process.ExitCode
        $outTask.GetAwaiter().GetResult() | Out-Null
        $errTask.GetAwaiter().GetResult() | Out-Null
        $stdoutText = Convert-AgentMemoryChildOutput -Bytes $outBuffer.ToArray()
        $stderrText = Convert-AgentMemoryChildOutput -Bytes $errBuffer.ToArray()
        return [pscustomobject]@{
            ExitCode = $exitCode
            Stdout = $stdoutText
            Stderr = $stderrText
        }
    } finally {
        $process.Dispose()
    }
}

# Strict UTF-8 first (the CLI and the suite's own scripts set UTF-8 output);
# fall back to the OEM code page for a redirected child that did not.
function Convert-AgentMemoryChildOutput {
    param([byte[]]$Bytes)
    if ($null -eq $Bytes -or $Bytes.Length -eq 0) { return '' }
    try {
        $strict = New-Object System.Text.UTF8Encoding($false, $true)
        $text = $strict.GetString($Bytes)
        # Raw-byte decoding does not strip a BOM the way StreamReader does.
        if ($text.Length -gt 0 -and $text[0] -eq [char]0xFEFF) { return $text.Substring(1) }
        return $text
    } catch {
        # A redirected PowerShell child writes the OEM code page, not the ANSI
        # one; both are tried because the two differ on non-CJK systems.
        try {
            $oem = [System.Globalization.CultureInfo]::CurrentCulture.TextInfo.OEMCodePage
            return [System.Text.Encoding]::GetEncoding($oem).GetString($Bytes)
        } catch {
            try {
                return [System.Text.Encoding]::GetEncoding(0).GetString($Bytes)
            } catch {
                return [System.Text.Encoding]::Default.GetString($Bytes)
            }
        }
    }
}

function Invoke-AgentMemoryCli {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [Parameter(Mandatory)][string[]]$Arguments
    )
    return Invoke-AgentMemoryProcess -ExePath $ExePath -Arguments $Arguments
}

# 运行时根只允许 init 建立的空骨架；出现会话数据、配置或未知条目即视为越界（P6 数据边界）。
function Test-AgentMemoryRuntimeRootEmpty {
    param([Parameter(Mandatory)][string]$RuntimeRoot)
    $problems = [System.Collections.Generic.List[string]]::new()
    $allowedDirs = @('archive', 'derived', 'locks', 'logs', 'state')
    $allowedFiles = @('state\schema.json', 'state\device_id')
    if (-not (Test-Path -LiteralPath $RuntimeRoot -PathType Container)) {
        $problems.Add("运行时根不存在：$RuntimeRoot")
        return [pscustomobject]@{ Ok = $false; Problems = $problems.ToArray(); Records = 0 }
    }
    foreach ($entry in Get-ChildItem -LiteralPath $RuntimeRoot -Force -ErrorAction Stop) {
        if ($entry.PSIsContainer -and $allowedDirs -contains $entry.Name) { continue }
        if (-not $entry.PSIsContainer -and $allowedFiles -contains $entry.Name) { continue }
        $problems.Add("运行时根出现未知条目：$($entry.Name)")
    }
    $records = 0
    $recordsPath = Join-Path $RuntimeRoot 'state\records.json'
    if (Test-Path -LiteralPath $recordsPath -PathType Leaf) {
        try {
            $parsed = [System.IO.File]::ReadAllText($recordsPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
            $records = @($parsed.records.PSObject.Properties).Count
        } catch { $problems.Add('state\records.json 无法解析') }
    }
    $sourcesPath = Join-Path $RuntimeRoot 'state\sources.json'
    if (Test-Path -LiteralPath $sourcesPath -PathType Leaf) {
        try {
            $parsed = [System.IO.File]::ReadAllText($sourcesPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
            $sourceCount = @($parsed.sources.PSObject.Properties).Count
            if ($sourceCount -gt 0) { $problems.Add("state\sources.json 已登记 $sourceCount 个数据源；P6 不得自动采集") }
        } catch { $problems.Add('state\sources.json 无法解析') }
    }
    if (Test-Path -LiteralPath (Join-Path $RuntimeRoot 'config.local.json') -PathType Leaf) {
        $problems.Add('运行时根存在 config.local.json（安装期不得自动生成本机数据源配置）')
    }
    # 内容探测只回答「有没有」，不需要精确计数：枚举器命中第一个文件即停，
    # 不再对 6000+ 文件的 .session-evidence 树做两遍全量递归遍历。
    foreach ($dir in @('archive\objects', 'archive\manifests')) {
        $path = Join-Path $RuntimeRoot $dir
        if (Test-Path -LiteralPath $path -PathType Container) {
            $hasFile = $false
            try {
                $enumerator = [System.IO.Directory]::EnumerateFiles($path, '*', [System.IO.SearchOption]::AllDirectories).GetEnumerator()
                if ($enumerator.MoveNext()) { $hasFile = $true }
            } catch [System.IO.DirectoryNotFoundException] {
            } catch {
                $hasFile = (@(Get-ChildItem -LiteralPath $path -Recurse -File -Force -ErrorAction SilentlyContinue | Select-Object -First 1)).Count -gt 0
            }
            if ($hasFile) { $problems.Add("$dir 下存在已归档文件") }
        }
    }
    $hasJsonl = $false
    try {
        $enumerator = [System.IO.Directory]::EnumerateFiles($RuntimeRoot, '*.jsonl', [System.IO.SearchOption]::AllDirectories).GetEnumerator()
        if ($enumerator.MoveNext()) { $hasJsonl = $true }
    } catch [System.IO.DirectoryNotFoundException] {
    } catch {
        $hasJsonl = (@(Get-ChildItem -LiteralPath $RuntimeRoot -Recurse -File -Force -Filter '*.jsonl' -ErrorAction SilentlyContinue | Select-Object -First 1)).Count -gt 0
    }
    if ($hasJsonl) { $problems.Add('运行时根下出现 JSONL 会话文件') }
    return [pscustomobject]@{
        Ok = ($problems.Count -eq 0)
        Problems = $problems.ToArray()
        Records = $records
    }
}

function Get-AgentMemoryRuntimeRootPolicy {
    # P6 only applies to the empty skeleton delivered by bootstrap. A live
    # runtime root may legitimately carry registered sources/records; that is
    # not a bootstrap defect and must not fail routine audits.
    param($Emptiness, [bool]$BootstrapScenario)
    if ($BootstrapScenario) {
        if (-not $Emptiness.Ok) {
            return [pscustomobject]@{
                Level = 'FAIL'
                Detail = 'bootstrap 空骨架预置数据：' + ($Emptiness.Problems -join '；')
            }
        }
        return [pscustomobject]@{ Level = 'PASS'; Detail = 'bootstrap 空骨架（0 预置源/记录）' }
    }
    if (-not $Emptiness.Ok) {
        return [pscustomobject]@{
            Level = 'SKIP'
            Detail = '常规运行根已投入运行（' + ($Emptiness.Problems -join '；') + '）；P6 空骨架检查仅对 bootstrap 生效'
        }
    }
    return [pscustomobject]@{ Level = 'PASS'; Detail = '常规运行根当前为空骨架' }
}

# Running agent-memory processes started before the installed binary was last
# replaced. Windows keeps the old image mapped for a process that was running
# when the file was renamed and replaced, so such a process (typically an MCP
# server a host started at launch) keeps executing the old build until its host
# restarts. -Processes injects fixtures for tests; by default the live process
# table is read (read-only).
function Get-AgentMemoryStaleProcesses {
    param(
        [Parameter(Mandatory = $true)][string]$ExePath,
        [object[]]$Processes,
        # Every process running this path, regardless of start time (used when a
        # replacement failed and the old file is still in place).
        [switch]$AnyStartTime
    )
    if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) { return @() }
    $item = Get-Item -LiteralPath $ExePath
    $installedAt = $item.LastWriteTime
    if ($item.CreationTime -gt $installedAt) { $installedAt = $item.CreationTime }
    $target = [System.IO.Path]::GetFullPath($ExePath)
    if ($null -eq $Processes) {
        # 只拉 agent-memory.exe 自己的行，再按需查它们的父进程：
        # 无过滤的 Win32_Process 全表查询会拖上整个系统进程表（300+ 对象，0.3–1.2 s）。
        $all = @(Get-CimInstance Win32_Process -Filter "Name = 'agent-memory.exe'" -ErrorAction SilentlyContinue)
        if ($all.Count -eq 0) { return @() }
        $parentIds = @($all | ForEach-Object { [int]$_.ParentProcessId } | Sort-Object -Unique)
        $byId = @{}
        if ($parentIds.Count -gt 0) {
            $parentFilter = ($parentIds | ForEach-Object { "ProcessId = $_" }) -join ' OR '
            foreach ($parent in @(Get-CimInstance Win32_Process -Filter $parentFilter -ErrorAction SilentlyContinue)) {
                $byId[[int]$parent.ProcessId] = $parent
            }
        }
        $Processes = @($all | ForEach-Object {
            $parent = $byId[[int]$_.ParentProcessId]
            [pscustomobject]@{
                ProcessId      = [int]$_.ProcessId
                ExecutablePath = $_.ExecutablePath
                StartTime      = $_.CreationDate
                CommandLine    = $_.CommandLine
                ParentName     = if ($parent) { $parent.Name } else { '' }
            }
        })
    }
    $stale = @()
    foreach ($p in $Processes) {
        if (-not $p.ExecutablePath -or -not $p.StartTime) { continue }
        $path = [System.IO.Path]::GetFullPath([string]$p.ExecutablePath)
        if (-not [string]::Equals($path, $target, [System.StringComparison]::OrdinalIgnoreCase)) { continue }
        if ($AnyStartTime -or [datetime]$p.StartTime -lt $installedAt) { $stale += $p }
    }
    return $stale
}

function Get-AgentMemoryPointerVerdict {
    param(
        [int64]$WarmupMs,
        [int64]$PointerMs,
        [bool]$PrewarmFailed = $false,
        [bool]$IndexBuilding = $false
    )
    $timing = "warmup_ms=$WarmupMs; pointer_ms=$PointerMs"
    if ($PrewarmFailed) { $timing += '; prewarm_failed' }
    if ($IndexBuilding) {
        return [pscustomobject]@{
            Level = 'SKIP'
            Detail = "index_building：检测到索引重建；等待索引完成后重跑 90；$timing"
        }
    }
    if ($PointerMs -gt 60000) {
        return [pscustomobject]@{ Level = 'FAIL'; Detail = "pointer_ms=$PointerMs > 60000；$timing" }
    }
    if ($PointerMs -gt 5000) {
        return [pscustomobject]@{ Level = 'WARN'; Detail = "pointer_ms=$PointerMs > 5000（慢盘/争用可接受）；$timing" }
    }
    return [pscustomobject]@{ Level = 'PASS'; Detail = $timing }
}

function Test-AgentMemoryIndexBuilding {
    param([Parameter(Mandatory)][string]$UserRoot)
    $program = Join-Path $UserRoot '.agent-memory'
    $config = Join-Path $program 'recall.json'
    $cacheRoot = Join-Path $program 'cache'
    if (Test-Path -LiteralPath $config -PathType Leaf) {
        try {
            $recall = [System.IO.File]::ReadAllText($config, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
            if ($recall.cache_root) { $cacheRoot = [string]$recall.cache_root }
        } catch { }
    }
    if (Test-Path -LiteralPath $cacheRoot -PathType Container) {
        # 只回答「重建是否在跑」：枚举器命中第一个锁文件即停，不做全树遍历。
        foreach ($pattern in @('index.lock', '*.building.*')) {
            $hit = $false
            try {
                $enumerator = [System.IO.Directory]::EnumerateFiles($cacheRoot, $pattern, [System.IO.SearchOption]::AllDirectories).GetEnumerator()
                if ($enumerator.MoveNext()) { $hit = $true }
            } catch [System.IO.DirectoryNotFoundException] {
            } catch {
                $hit = (@(Get-ChildItem -LiteralPath $cacheRoot -Recurse -File -Force -Filter $pattern -ErrorAction SilentlyContinue | Select-Object -First 1)).Count -gt 0
            }
            if ($hit) { return $true }
        }
    }
    # 不再调用 `index-health` 匹配 "building":true：freshness.rs 从不输出该字段，
    # 这条子进程探针只会白跑一次全量 SQLite 新鲜度查询（每次 90 白付 0.5–5 s）。
    return $false
}

function Invoke-AgentMemoryPointerProbe {
    param(
        [Parameter(Mandatory)][string]$Exe,
        [Parameter(Mandatory)][string]$Arguments,
        [int]$TimeoutMs = 60000
    )
    if ($TimeoutMs -le 0) { throw 'TimeoutMs must be positive' }
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $Exe
    $info.Arguments = $Arguments
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    # CLI 输出一律 UTF-8：不显式设置时 .NET 按 OEM 代码页解码，中文标题/摘要在
    # CP936 Windows 上会先乱码再进 JSON 解析。
    $info.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $info.StandardErrorEncoding = [System.Text.Encoding]::UTF8
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    $process = [System.Diagnostics.Process]::Start($info)
    # Drain the pipes while the process runs: a large JSON response would
    # otherwise fill the pipe and block the child until after WaitForExit.
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $timedOut = -not $process.WaitForExit($TimeoutMs)
    $elapsed = $watch.ElapsedMilliseconds
    if ($timedOut) {
        try { $process.Kill() } catch { }
    }
    $stdout = $stdoutTask.Result
    $stderr = $stderrTask.Result
    $exit = if ($timedOut) { $null } else { $process.ExitCode }
    $process.Dispose()
    return [pscustomobject]@{
        TimedOut = $timedOut
        ElapsedMs = [int64]$elapsed
        TimeoutMs = [int]$TimeoutMs
        ExitCode = $exit
        Stdout = $stdout
        Stderr = $stderr
    }
}
