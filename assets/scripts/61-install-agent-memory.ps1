# 61-install-agent-memory.ps1 — 离线安装 agent-memory CLI（只消费预编译分发物）
# 安装：<user-home>/.agent-memory/bin/agent-memory.exe
#       <user-home>/.agent-memory/scripts/recall_embedding.py（语义辅助脚本，二进制从祖先目录查找）
#       + install.json（程序目录；记录二进制与辅助脚本哈希）
# 初始化：<user-home>/.session-evidence/（仅目录骨架与初始 state，不含任何会话数据）
# 改名法安装/替换：先备份当前 exe，再用 rename 把新 exe 放到目标名；不要强杀正在运行的进程。
# 改名后必须运行 -RefreshMetadata（或按 61 -CheckOnly 的 CommandArgs 提示）刷新 install.json；
# 否则 90 的“已安装且与分发物一致”会因版本/哈希元数据旧而 FAIL。
# 边界：不现场构建（不依赖 Rust/Python/Node）、不自动采集、不绑定知识库、不写入 PATH、不触碰既有运行时数据。
# 出错排查：assets\references\agent-memory-archive.md
param(
    [string]$UserRoot = $env:USERPROFILE,
    [string]$SuiteRoot,
    [switch]$CheckOnly,
    [switch]$Uninstall,
    [switch]$AllowDowngrade,
    [switch]$RefreshMetadata
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

if (-not $SuiteRoot) { $SuiteRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path }
if (-not (Test-Path -LiteralPath (Join-Path $SuiteRoot 'INSTALL.md') -PathType Leaf)) {
    Write-Error "不是套件根目录：$SuiteRoot（未找到 INSTALL.md）"
    exit 1
}
if (-not [System.IO.Path]::IsPathRooted($UserRoot)) {
    Write-Error "UserRoot 必须是绝对路径：$UserRoot"
    exit 1
}
. (Join-Path $SuiteRoot 'assets\scripts\agent-memory-common.ps1')

# 版本比较：只接受 a.b.c 数字形态；返回 -1/0/1，不可解析返回 $null（按身份未知处理）
function Compare-AgentMemoryVersion {
    param([string]$Installed, [string]$Dist)
    if ("$Installed" -notmatch '^\d+\.\d+\.\d+$' -or "$Dist" -notmatch '^\d+\.\d+\.\d+$') { return $null }
    $a = @("$Installed" -split '\.' | ForEach-Object { [int]$_ })
    $b = @("$Dist" -split '\.' | ForEach-Object { [int]$_ })
    for ($i = 0; $i -lt 3; $i++) {
        if ($a[$i] -lt $b[$i]) { return -1 }
        if ($a[$i] -gt $b[$i]) { return 1 }
    }
    return 0
}

$distDir = Get-AgentMemoryDistDir -SuiteRoot $SuiteRoot
$programDir = Join-Path $UserRoot '.agent-memory'
$binDir = Join-Path $programDir 'bin'
$installedExe = Join-Path $binDir 'agent-memory.exe'
$backupDir = Join-Path $programDir 'backup'
$helperDir = Join-Path $programDir 'scripts'
$installedHelper = Get-AgentMemoryHelperScriptInstallPath -UserRoot $UserRoot
$installRecord = Join-Path $programDir 'install.json'
$oldExeBackup = $null
# 两阶段暂存提交的暂存文件路径：自检失败时一律清除，绝不留下
# 「旧 exe + 旧 install.json + 新 manifest」不同代残留。
$script:StagedManifest = $null
$script:StagedRecord = $null

function Clear-AgentMemoryStagedMetadata {
    foreach ($staged in @($script:StagedManifest, $script:StagedRecord)) {
        if ($staged -and (Test-Path -LiteralPath $staged -PathType Leaf)) {
            Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
        }
    }
    $script:StagedManifest = $null
    $script:StagedRecord = $null
}

function Restore-AgentMemoryOldExe {
    param([string]$Backup, [string]$ExpectedHash)
    if (-not $Backup -or -not (Test-Path -LiteralPath $Backup -PathType Leaf)) { return }
    Copy-Item -LiteralPath $Backup -Destination $installedExe -Force
    $restoredHash = Get-AgentMemoryFileSha256 -Path $installedExe
    if ($restoredHash -ne $ExpectedHash) {
        throw "回滚后哈希不符：$restoredHash != $ExpectedHash（备份 $Backup）"
    }
    Write-Host "自检失败，已还原旧二进制：$installedExe（SHA256 $restoredHash）"
}
$runtimeRoot = Join-Path $UserRoot '.session-evidence'
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

# --- 0. 卸载边界：只移除程序目录，运行时根一律保留 ---
if ($Uninstall) {
    if (Test-Path -LiteralPath $programDir -PathType Container) {
        Remove-Item -LiteralPath $programDir -Recurse -Force
        Write-Host "已移除程序目录：$programDir"
    } else {
        Write-Host "程序目录不存在，无需卸载：$programDir"
    }
    if (Test-Path -LiteralPath $runtimeRoot -PathType Container) {
        Write-Host "运行时根保留：$runtimeRoot（卸载不删除任何已归档证据）"
    } else {
        Write-Host "运行时根不存在：$runtimeRoot（未创建，符合卸载预期）"
    }
    exit 0
}

# --- 1. 分发物内容校验：清单 + 二进制 + 随行许可 + 无 GUI 依赖（缺失/篡改一律显式失败） ---
try {
    $dist = Assert-AgentMemoryDistIntact -SuiteRoot $SuiteRoot -DistDir $distDir
} catch {
    Write-Error "预编译分发物不可用，离线安装终止：$($_.Exception.Message)"
    exit 1
}
$manifest = $dist.Manifest
$manifestSha256 = Get-AgentMemoryFileSha256 -Path (Join-Path $distDir 'build-manifest.json')
$persistedManifest = Join-Path $programDir 'build-manifest.json'
Write-Host "分发物：agent-memory $($manifest.version) / $($manifest.target) / SHA256 $($dist.Sha256)"

# --- 1b. 改名法安装后的元数据刷新（不重装、不复制 exe）---
if ($RefreshMetadata) {
    if ($CheckOnly -or $Uninstall) {
        Write-Error '-RefreshMetadata 不能与 -CheckOnly / -Uninstall 同用。'
        exit 1
    }
    if (-not (Test-Path -LiteralPath $installedExe -PathType Leaf)) {
        Write-Error "未安装二进制：$installedExe（先运行 61 install）"
        exit 1
    }
    $installedHash = Get-AgentMemoryFileSha256 -Path $installedExe
    if ($installedHash -ne $manifest.binarySha256) {
        Write-Error "已安装 exe 与分发物哈希不一致：$installedHash / $($manifest.binarySha256)；先完成替换再刷新元数据。"
        exit 1
    }
    if (-not (Test-Path -LiteralPath $installRecord -PathType Leaf)) {
        Write-Error "缺安装元数据：$installRecord（先运行 61 install）"
        exit 1
    }
    try {
        $record = [System.IO.File]::ReadAllText($installRecord, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
    } catch {
        Write-Error "install.json 无法解析：$($_.Exception.Message)"
        exit 1
    }
    $backupRecord = $installRecord + '.bak-' + (Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssZ')
    Copy-Item -LiteralPath $installRecord -Destination $backupRecord -Force
    foreach ($item in @(
        @{ Name = 'version'; Value = $manifest.version },
        @{ Name = 'binarySha256'; Value = $manifest.binarySha256 },
        @{ Name = 'manifestSha256'; Value = $manifestSha256 },
        @{ Name = 'binaryBytes'; Value = $manifest.binaryBytes },
        @{ Name = 'target'; Value = $manifest.target },
        @{ Name = 'builtAtUtc'; Value = $manifest.build.builtAtUtc },
        @{ Name = 'manifestPath'; Value = 'build-manifest.json' },
        @{ Name = 'source'; Value = 'assets/dist/agent-memory/build-manifest.json' }
    )) {
        $record | Add-Member -NotePropertyName $item.Name -NotePropertyValue $item.Value -Force
    }
    $recordText = (($record | ConvertTo-Json -Depth 4) -replace "`r?`n", "`r`n")
    # 持久化清单必须与 install.json 同批刷新：manifestSha256 已指向分发物清单，
    # 旧持久化文件不复製会让 90 的「清单与 install.json 记录相符」继续 FAIL。
    # 两份元数据先各自暂存并校验，再按 install.json → 持久化清单的顺序一致提交；
    # 持久化清单提交失败时回滚 install.json，避免两份元数据落到不同代。
    $persistedOk = $false
    if (Test-Path -LiteralPath $persistedManifest -PathType Leaf) {
        $persistedOk = ((Get-AgentMemoryFileSha256 -Path $persistedManifest) -eq $manifestSha256)
    }
    $stagedRecord = $installRecord + '.new-' + [guid]::NewGuid().ToString('N')
    $stagedManifest = $null
    try {
        [System.IO.File]::WriteAllText($stagedRecord, $recordText + "`r`n", (New-Object System.Text.UTF8Encoding($false)))
        # 暂存内容必须可解析：半截写入的 install.json 不能进入提交阶段。
        $null = [System.IO.File]::ReadAllText($stagedRecord, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
        if (-not $persistedOk) {
            $stagedManifest = $persistedManifest + '.new-' + [guid]::NewGuid().ToString('N')
            Copy-Item -LiteralPath (Join-Path $distDir 'build-manifest.json') -Destination $stagedManifest -Force
            if ((Get-AgentMemoryFileSha256 -Path $stagedManifest) -ne $manifestSha256) { throw '暂存清单哈希与分发物不一致' }
        }
        Move-Item -LiteralPath $stagedRecord -Destination $installRecord -Force
        try {
            if ($stagedManifest) {
                Move-Item -LiteralPath $stagedManifest -Destination $persistedManifest -Force
                Write-Host "已持久化分发物清单：$persistedManifest（SHA256 $manifestSha256）"
            } else {
                Write-Host "分发物清单已持久化且哈希一致，跳过"
            }
        } catch {
            Copy-Item -LiteralPath $backupRecord -Destination $installRecord -Force
            throw
        }
    } finally {
        if (Test-Path -LiteralPath $stagedRecord) { Remove-Item -LiteralPath $stagedRecord -Force -ErrorAction SilentlyContinue }
        if ($stagedManifest -and (Test-Path -LiteralPath $stagedManifest)) { Remove-Item -LiteralPath $stagedManifest -Force -ErrorAction SilentlyContinue }
    }
    Write-Host "已刷新 install.json：version=$($record.version) binarySha256=$($record.binarySha256) manifestSha256=$($record.manifestSha256)"
    Write-Host "旧元数据备份：$backupRecord"
    exit 0
}



function Get-AgentMemoryManifestDifference {
    param($Left, $Right, [string]$Prefix = '')
    $paths = @()
    if ($null -eq $Left -and $null -eq $Right) { return @() }
    $leftObject = ($Left -is [System.Management.Automation.PSCustomObject])
    $rightObject = ($Right -is [System.Management.Automation.PSCustomObject])
    if ($leftObject -or $rightObject) {
        $names = @()
        if ($leftObject) { $names += $Left.PSObject.Properties.Name }
        if ($rightObject) { $names += $Right.PSObject.Properties.Name }
        foreach ($name in (@($names | Sort-Object -Unique))) {
            $leftValue = $null
            $rightValue = $null
            if ($leftObject -and $Left.PSObject.Properties[$name]) { $leftValue = $Left.PSObject.Properties[$name].Value }
            if ($rightObject -and $Right.PSObject.Properties[$name]) { $rightValue = $Right.PSObject.Properties[$name].Value }
            $paths += Get-AgentMemoryManifestDifference -Left $leftValue -Right $rightValue -Prefix ($Prefix + $name + '.')
        }
        return $paths
    }
    $leftJson = if ($null -eq $Left) { '<null>' } else { $Left | ConvertTo-Json -Compress -Depth 12 }
    $rightJson = if ($null -eq $Right) { '<null>' } else { $Right | ConvertTo-Json -Compress -Depth 12 }
    if ($leftJson -ne $rightJson) { return @($Prefix.TrimEnd('.')) }
    return @()
}

if ($CheckOnly) {
    $checks = @()
    $checks += [pscustomobject]@{ Check = '预编译分发物完整'; Ok = $true; Detail = $dist.Sha256 }
    $installedOk = Test-Path -LiteralPath $installedExe -PathType Leaf
    $installedHash = if ($installedOk) { Get-AgentMemoryFileSha256 -Path $installedExe } else { '' }
    $checks += [pscustomobject]@{ Check = '已安装二进制'; Ok = ($installedOk -and $installedHash -eq $manifest.binarySha256); Detail = "$installedHash（分发物 $($manifest.binarySha256)）" }
    $helperOk = Test-Path -LiteralPath $installedHelper -PathType Leaf
    $helperHash = if ($helperOk) { Get-AgentMemoryFileSha256 -Path $installedHelper } else { '' }
    $helperExpected = ''
    $helperDetail = ''
    try {
        $helperExpectation = Get-AgentMemoryHelperScriptExpectation -SuiteRoot $SuiteRoot
        $helperExpected = $helperExpectation.Sha256
        $helperDetail = "$helperHash（期望 $helperExpected）"
    } catch {
        $helperDetail = $_.Exception.Message
    }
    $checks += [pscustomobject]@{ Check = '语义辅助脚本'; Ok = ($helperOk -and $helperExpected -and $helperHash -eq $helperExpected); Detail = $helperDetail }
    $runtimeOk = Test-Path -LiteralPath (Join-Path $runtimeRoot 'state\schema.json') -PathType Leaf
    $checks += [pscustomobject]@{ Check = '运行时根已初始化'; Ok = $runtimeOk; Detail = $runtimeRoot }
    $persistedHash = if (Test-Path -LiteralPath $persistedManifest -PathType Leaf) { Get-AgentMemoryFileSha256 -Path $persistedManifest } else { '' }
    # The persisted manifest may be reformatted (for example CRLF vs LF) without
    # changing the installed binary. Compare the fields that must agree, and only
    # report formatting/non-key differences as a hint.
    $persistedObject = $null
    if (Test-Path -LiteralPath $persistedManifest -PathType Leaf) {
        try { $persistedObject = [System.IO.File]::ReadAllText($persistedManifest, [System.Text.Encoding]::UTF8) | ConvertFrom-Json } catch { $persistedObject = $null }
    }
    $keyFields = @('component', 'version', 'binarySha256', 'binaryBytes', 'target')
    $keyDiffs = @()
    $otherDiffs = @()
    if ($null -ne $persistedObject) {
        foreach ($field in $keyFields) {
            if ("$($persistedObject.$field)" -ne "$($manifest.$field)") { $keyDiffs += $field }
        }
        $allDiffs = @(Get-AgentMemoryManifestDifference -Left $persistedObject -Right $manifest)
        $otherDiffs = @($allDiffs | Where-Object { $keyFields -notcontains ($_ -split '\.')[0] })
    }
    if (-not (Test-Path -LiteralPath $persistedManifest -PathType Leaf)) {
        $persistedOk = $false
        $persistedDetail = "未持久化清单：$persistedManifest"
    } elseif ($null -eq $persistedObject) {
        $persistedOk = $false
        $persistedDetail = "清单无法解析：$persistedManifest"
    } elseif ($keyDiffs.Count -gt 0) {
        $persistedOk = $false
        $persistedDetail = "关键字段不一致：$($keyDiffs -join ', ')；已装 SHA256 $persistedHash，分发物 $manifestSha256"
    } elseif ($otherDiffs.Count -gt 0) {
        $persistedOk = $true
        $persistedDetail = "关键字段一致；存在非关键差异（仅提示）：$($otherDiffs -join ', ')；已装 SHA256 $persistedHash，分发物 $manifestSha256"
    } elseif ($persistedHash -ne $manifestSha256) {
        $persistedOk = $true
        $persistedDetail = "关键字段一致；仅有文件字节/换行差异（非关键）；已装 SHA256 $persistedHash，分发物 $manifestSha256"
    } else {
        $persistedOk = $true
        $persistedDetail = "与已装清单一致（逐字节相同）：$persistedManifest"
    }
    $checks += [pscustomobject]@{ Check = '分发物清单已持久化'; Ok = $persistedOk; Detail = $persistedDetail }
    $recordPath = Join-Path $programDir 'install.json'
    $refreshCommand = 'powershell -NoProfile -ExecutionPolicy Bypass -File "' + (Join-Path $PSScriptRoot '61-install-agent-memory.ps1') + '" -SuiteRoot "' + $SuiteRoot + '" -UserRoot "' + $UserRoot + '" -RefreshMetadata'
    $refreshArgs = @('-SuiteRoot', $SuiteRoot, '-UserRoot', $UserRoot, '-RefreshMetadata')
    $metadataOk = $false
    $metadataDetail = ''
    if (-not (Test-Path -LiteralPath $recordPath -PathType Leaf)) {
        $metadataDetail = "缺安装元数据：$recordPath；先运行 61 install"
    } else {
        try {
            $recordObject = [System.IO.File]::ReadAllText($recordPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
            $versionOk = ("$($recordObject.version)" -eq "$($manifest.version)")
            $binaryOk = ("$($recordObject.binarySha256)".ToLowerInvariant() -eq "$installedHash".ToLowerInvariant())
            $manifestOk = ("$($recordObject.manifestSha256)".ToLowerInvariant() -eq "$manifestSha256".ToLowerInvariant())
            $metadataOk = ($versionOk -and $binaryOk -and $manifestOk)
            if ($metadataOk) {
                $metadataDetail = "version/binarySha256/manifestSha256 与分发物一致"
            } else {
                $metadataDetail = "install.json 元数据旧：version $($recordObject.version) / $($manifest.version)；binarySha256 $($recordObject.binarySha256) / $installedHash；manifestSha256 $($recordObject.manifestSha256) / $manifestSha256；修复：$refreshCommand"
            }
        } catch {
            $metadataDetail = "install.json 无法解析：$($_.Exception.Message)；修复：$refreshCommand"
        }
    }
    $checks += [pscustomobject]@{ Check = '安装元数据'; Ok = $metadataOk; Detail = $metadataDetail; CommandArgs = $refreshArgs; Command = $refreshCommand }
    $secretGate = Join-Path $PSScriptRoot 'test-suite-secrets.ps1'
    $secretOk = $false
    $secretDetail = '缺少 assets\scripts\test-suite-secrets.ps1'
    if (Test-Path -LiteralPath $secretGate -PathType Leaf) {
        $secretOut = (& $secretGate -SuiteRoot $SuiteRoot 2>&1 | Out-String).Trim()
        $secretOk = ($LASTEXITCODE -eq 0)
        if ($secretOk) {
            $secretDetail = '0 命中'
        } else {
            $secretLines = @($secretOut -split '\r?\n' | Where-Object { $_ -match '^(FAIL|ERROR)' } | Select-Object -First 3)
            if ($secretLines.Count -eq 0) { $secretLines = @($secretOut -split '\r?\n' | Select-Object -First 3) }
            $secretDetail = ($secretLines -join '; ')
        }
    }
    $checks += [pscustomobject]@{ Check = '分发包无凭据'; Ok = $secretOk; Detail = $secretDetail }
    $checks | ConvertTo-Json -Depth 4 | Write-Host
    if (@($checks | Where-Object { -not $_.Ok }).Count -gt 0) { exit 1 }
    exit 0
}

# --- 2. 安装程序（幂等：哈希一致即跳过；运行时根不参与本步骤） ---
New-Item -ItemType Directory -Path $binDir -Force | Out-Null
$needsCopy = $true
if (Test-Path -LiteralPath $installedExe -PathType Leaf) {
    $installedHash = Get-AgentMemoryFileSha256 -Path $installedExe
    if ($installedHash -eq $manifest.binarySha256) {
        $needsCopy = $false
        Write-Host "已安装同哈希二进制，跳过复制"
    } else {
        # 已装构建身份：只采信「能证明自己描述盘上 exe」的记录，全部 fail-closed。
        # 持久化清单原件：binarySha256 必须等于盘上哈希；install.json 存在时，清单
        # 文件哈希还必须等于记录的 manifestSha256（防「旧清单 + 新 exe」冒充升级）。
        # 清单不可信时回退 install.json：record.binarySha256 必须等于盘上哈希。
        $oldRecord = $null
        if (Test-Path -LiteralPath $installRecord -PathType Leaf) {
            try {
                $oldRecord = [System.IO.File]::ReadAllText($installRecord, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
            } catch { $oldRecord = $null }
        }
        $oldVersion = $null; $oldBuiltAt = $null; $identitySource = 'unknown'
        if (Test-Path -LiteralPath $persistedManifest -PathType Leaf) {
            try {
                $oldManifest = [System.IO.File]::ReadAllText($persistedManifest, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
                $describesExe = ("$($oldManifest.binarySha256)" -eq $installedHash)
                if ($describesExe -and $oldRecord) {
                    $describesExe = ((Get-AgentMemoryFileSha256 -Path $persistedManifest) -eq "$($oldRecord.manifestSha256)")
                }
                if ($describesExe) {
                    $oldVersion = "$($oldManifest.version)"; $oldBuiltAt = "$($oldManifest.build.builtAtUtc)"; $identitySource = '持久化清单'
                }
            } catch { }
        }
        if (-not $oldVersion -and $oldRecord -and ("$($oldRecord.binarySha256)" -eq $installedHash)) {
            try {
                $oldVersion = "$($oldRecord.version)"
                $oldBuiltAt = "$($oldRecord.builtAtUtc)"
                $identitySource = '安装记录'
            } catch { $oldVersion = $null }
        }
        $identity = ("已装: 版本 {0} / SHA256 {1} / 构建 {2}（身份来源 {3}）；分发物: 版本 {4} / SHA256 {5} / 构建 {6}" -f `
            $(if ($oldVersion) { $oldVersion } else { 'unknown' }), $installedHash, $(if ($oldBuiltAt) { $oldBuiltAt } else { 'unknown' }), $identitySource, `
            $manifest.version, $manifest.binarySha256, $manifest.build.builtAtUtc)
        $cmp = Compare-AgentMemoryVersion -Installed $oldVersion -Dist $manifest.version
        $reason = $null
        if (-not $oldVersion) { $reason = '已装哈希与所有可用记录不符（身份未知）' }
        elseif ($null -eq $cmp) { $reason = '已装构建版本不可比较（身份未知）' }
        elseif ($cmp -gt 0) { $reason = '分发物版本低于已装（降级）' }
        elseif ($cmp -eq 0) { $reason = '同版本异哈希（构建身份不明，可能为已知旧构建）' }
        if ($reason -and -not $AllowDowngrade) {
            Write-Error "拒绝覆盖已安装二进制：$reason。$identity。确需覆盖请显式加 -AllowDowngrade 重跑"
            exit 1
        }
        if ($reason) { Write-Host "-AllowDowngrade 显式覆盖：$reason。$identity" }
        else { Write-Host "版本升级：$identity" }
    }
}
if ($needsCopy) {
    # 替换前保留旧 exe：时间戳 + 旧构建哈希。自检失败时据此还原。
    if (Test-Path -LiteralPath $installedExe -PathType Leaf) {
        $oldExeHash = Get-AgentMemoryFileSha256 -Path $installedExe
        $oldLabel = if ($oldVersion -match '^\d+\.\d+\.\d+$') { $oldVersion } else { 'unknown' }
        New-Item -ItemType Directory -Path $backupDir -Force | Out-Null
        $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
        $backupName = 'agent-memory-' + $oldLabel + '-' + $oldExeHash.Substring(0, 8) + '-' + $stamp + '.exe'
        $backupPath = Join-Path $backupDir $backupName
        if (Test-Path -LiteralPath $backupPath) {
            $backupPath = Join-Path $backupDir ('agent-memory-' + $oldLabel + '-' + $oldExeHash.Substring(0, 8) + '-' + $stamp + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8) + '.exe')
        }
        Copy-Item -LiteralPath $installedExe -Destination $backupPath -Force
        if ((Get-AgentMemoryFileSha256 -Path $backupPath) -ne $oldExeHash) {
            throw "旧二进制备份哈希不符：$backupPath"
        }
        $oldExeBackup = $backupPath
        Write-Host "已备份旧二进制：$backupPath（SHA256 $oldExeHash）"
    }
    $staged = Join-Path $binDir ("agent-memory.exe.new-" + [guid]::NewGuid().ToString('N'))
    try {
        Copy-Item -LiteralPath $dist.ExePath -Destination $staged -Force
        if ((Get-AgentMemoryFileSha256 -Path $staged) -ne $manifest.binarySha256) { throw '暂存副本哈希与分发物不一致' }
        try {
            Move-Item -LiteralPath $staged -Destination $installedExe -Force
        } catch {
            # The file on disk is still the old build here, so list every process running it.
            $holders = @(Get-AgentMemoryStaleProcesses -ExePath $installedExe -AnyStartTime | ForEach-Object { if ($_.ParentName) { $_.ParentName } else { 'unknown' } }) | Sort-Object -Unique
            $holderText = if ($holders.Count -gt 0) { "（占用的宿主：$($holders -join ', ')）" } else { '' }
            throw "无法替换已安装二进制（可能仍在运行）$holderText：$($_.Exception.Message)。退出这些宿主或结束 agent-memory 进程后重跑"
        }
    } finally {
        if (Test-Path -LiteralPath $staged) { Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue }
    }
    Write-Host "已安装：$installedExe"
}

# 2.7–4 共处同一个异常安全边界：Process.Start 抛出（损坏/不可启动的二进制、
# 被 AV 拦截、缺 DLL）等任何终止性异常都必须先清除暂存元数据并还原旧 exe，
# 绝不停在「新 exe + 半份元数据」的混杂代。显式 exit 1 分支不经过 catch，
# 各自已完成同样的清理。
try {

# --- 2.7 持久化分发物清单原件（逐字节复制，不重写 JSON）；与 install.json 一样
# ---     先暂存，自检通过后在 4b 两阶段提交，自检失败只恢复旧 exe、不留不同代残留 ---
$persistedOk = $false
if (Test-Path -LiteralPath $persistedManifest -PathType Leaf) {
    $persistedOk = ((Get-AgentMemoryFileSha256 -Path $persistedManifest) -eq $manifestSha256)
}
if (-not $persistedOk) {
    $script:StagedManifest = Join-Path $programDir ('build-manifest.json.staging-' + [guid]::NewGuid().ToString('N'))
    Copy-Item -LiteralPath (Join-Path $distDir 'build-manifest.json') -Destination $script:StagedManifest -Force
    if ((Get-AgentMemoryFileSha256 -Path $script:StagedManifest) -ne $manifestSha256) {
        Clear-AgentMemoryStagedMetadata
        Write-Error '暂存清单哈希与分发物不一致'
        exit 1
    }
    Write-Host "分发物清单已暂存，待自检通过后提交：$script:StagedManifest"
} else {
    Write-Host "分发物清单已持久化且哈希一致，跳过"
}

# --- 2.5 语义辅助脚本（配置 embedding 且 backend=python 时由二进制从 exe 祖先目录查找） ---
# 目标位置 <user-home>/.agent-memory/scripts/recall_embedding.py 命中 resolve_script 的首选候选；
# 缺它则 Archive 语义检索恒为 script_unavailable（词面检索照常）。幂等：同哈希即跳过。
$helperExpectation = Get-AgentMemoryHelperScriptExpectation -SuiteRoot $SuiteRoot
New-Item -ItemType Directory -Path $helperDir -Force | Out-Null
$helperNeedsCopy = $true
if (Test-Path -LiteralPath $installedHelper -PathType Leaf) {
    if ((Get-AgentMemoryFileSha256 -Path $installedHelper) -eq $helperExpectation.Sha256) {
        $helperNeedsCopy = $false
        Write-Host "已安装同哈希语义辅助脚本，跳过复制"
    }
}
if ($helperNeedsCopy) {
    $stagedHelper = Join-Path $helperDir ($script:AgentMemoryHelperScriptName + ".new-" + [guid]::NewGuid().ToString('N'))
    try {
        Copy-Item -LiteralPath $helperExpectation.Path -Destination $stagedHelper -Force
        if ((Get-AgentMemoryFileSha256 -Path $stagedHelper) -ne $helperExpectation.Sha256) { throw '暂存副本哈希与套件源不一致' }
        Move-Item -LiteralPath $stagedHelper -Destination $installedHelper -Force
    } finally {
        if (Test-Path -LiteralPath $stagedHelper) { Remove-Item -LiteralPath $stagedHelper -Force -ErrorAction SilentlyContinue }
    }
    Write-Host "已安装语义辅助脚本：$installedHelper（SHA256 $($helperExpectation.Sha256.Substring(0, 12))…）"
}

# --- 3. 自检：安装位置上的二进制可运行，版本与清单一致 ---
if ($env:AGENT_MEMORY_TEST_THROW_PROBE -eq '1') {
    # 测试钩子：模拟 Process.Start/探针直接抛出终止性异常（损坏或被拦截的二进制），
    # 验证外层异常边界仍清除暂存元数据并还原旧 exe。
    throw '测试注入：自检探针抛出异常'
}
$versionProbe = Invoke-AgentMemoryCli -ExePath $installedExe -Arguments @('--version')
if ($versionProbe.ExitCode -ne 0) {
    Clear-AgentMemoryStagedMetadata
    Restore-AgentMemoryOldExe -Backup $oldExeBackup -ExpectedHash $oldExeHash
    Write-Error "安装后 --version 失败：$($versionProbe.Stderr)"
    exit 1
}
$installedVersion = $versionProbe.Stdout.Trim()
if ($installedVersion -ne "agent-memory $($manifest.version)") {
    Clear-AgentMemoryStagedMetadata
    Restore-AgentMemoryOldExe -Backup $oldExeBackup -ExpectedHash $oldExeHash
    Write-Error "安装后版本与清单不符：$installedVersion / 清单 $($manifest.version)"
    exit 1
}
$helpProbe = Invoke-AgentMemoryCli -ExePath $installedExe -Arguments @('--help')
if ($helpProbe.ExitCode -ne 0 -or $helpProbe.Stdout -notmatch 'agent-memory <init') {
    Clear-AgentMemoryStagedMetadata
    Restore-AgentMemoryOldExe -Backup $oldExeBackup -ExpectedHash $oldExeHash
    Write-Error "安装后 --help 失败：$($helpProbe.Stderr)"
    exit 1
}
if ($env:AGENT_MEMORY_TEST_FAIL_SELF_CHECK -eq '1') {
    Clear-AgentMemoryStagedMetadata
    Restore-AgentMemoryOldExe -Backup $oldExeBackup -ExpectedHash $oldExeHash
    Write-Error '测试注入：安装后自检失败（仅测试环境变量）'
    exit 1
}
Write-Host "自检通过：$installedVersion（--help 可用）"

# --- 4. 安装元数据（仅程序目录；内容未变则保持原文件，保证重复安装幂等；
# ---     先暂存，4b 与清单一起两阶段提交） ---
$record = [ordered]@{
    component = 'agent-memory'
    version = $manifest.version
    binarySha256 = $manifest.binarySha256
    manifestSha256 = $manifestSha256
    manifestPath = 'build-manifest.json'
    builtAtUtc = $manifest.build.builtAtUtc
    helperScript = [ordered]@{
        path = '<user-home>/.agent-memory/scripts/recall_embedding.py'
        sha256 = $helperExpectation.Sha256
        source = 'assets/scripts/recall_embedding.py'
    }
    source = 'assets/dist/agent-memory/build-manifest.json'
    target = $manifest.target
    runtimeRoot = '<user-home>/.session-evidence'
    requiresRust = $false
    requiresPython = $false
    requiresNode = $false
}
$recordText = (($record | ConvertTo-Json -Depth 4) -replace "`r?`n", "`r`n")
$recordUnchanged = $false
if (Test-Path -LiteralPath $installRecord -PathType Leaf) {
    try {
        $existing = [System.IO.File]::ReadAllText($installRecord, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
        $recordUnchanged = ($existing.version -eq $record.version -and
            $existing.binarySha256 -eq $record.binarySha256 -and
            $existing.manifestSha256 -eq $record.manifestSha256 -and
            $existing.builtAtUtc -eq $record.builtAtUtc -and
            $existing.helperScript.sha256 -eq $record.helperScript.sha256)
    } catch { $recordUnchanged = $false }
}
if ($recordUnchanged) {
    Write-Host "安装元数据无需更新：$installRecord"
} else {
    $script:StagedRecord = Join-Path $programDir ('install.json.staging-' + [guid]::NewGuid().ToString('N'))
    [System.IO.File]::WriteAllText($script:StagedRecord, $recordText + "`r`n", $utf8NoBom)
    # 暂存内容必须可解析：半截写入的 install.json 不能进入提交阶段。
    $null = [System.IO.File]::ReadAllText($script:StagedRecord, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
}

} catch {
    Clear-AgentMemoryStagedMetadata
    Restore-AgentMemoryOldExe -Backup $oldExeBackup -ExpectedHash $oldExeHash
    throw
}

# --- 4b. 两阶段提交：自检已通过，此处才落地持久化清单与安装元数据（同目录
# ---     原子改名，清单在前，元数据紧随；任一步失败均恢复原清单与旧 exe，
# ---     清理暂存文件，绝不留「新 exe + 旧清单/旧记录」的混杂代） ---
$manifestExistedBefore = Test-Path -LiteralPath $persistedManifest -PathType Leaf
$prevManifestBackup = $null
$manifestPublished = $false
$manifestRestoreFailed = $false
try {
    if ($manifestExistedBefore) {
        $prevManifestBackup = Join-Path $programDir ('build-manifest.json.prev-' + [guid]::NewGuid().ToString('N'))
        Copy-Item -LiteralPath $persistedManifest -Destination $prevManifestBackup -Force
    }
    if ($script:StagedManifest) {
        Move-Item -LiteralPath $script:StagedManifest -Destination $persistedManifest -Force
        $script:StagedManifest = $null
        $manifestPublished = $true
        Write-Host "已持久化分发物清单：$persistedManifest（SHA256 $manifestSha256）"
    }
    if ($env:AGENT_MEMORY_TEST_FAIL_RECORD_COMMIT -eq '1') {
        throw '测试注入：install.json 提交失败'
    }
    if ($script:StagedRecord) {
        Move-Item -LiteralPath $script:StagedRecord -Destination $installRecord -Force
        $script:StagedRecord = $null
        Write-Host "安装元数据已写入：$installRecord"
    }
} catch {
    $commitErr = $_
    if ($manifestPublished) {
        try {
            if ($manifestExistedBefore -and $prevManifestBackup -and (Test-Path -LiteralPath $prevManifestBackup -PathType Leaf)) {
                Move-Item -LiteralPath $prevManifestBackup -Destination $persistedManifest -Force
            } else {
                Remove-Item -LiteralPath $persistedManifest -Force -ErrorAction Stop
            }
        } catch {
            $manifestRestoreFailed = $true
            Write-Warning "回滚清单失败（已保留备份 $prevManifestBackup）：$($_.Exception.Message)"
        }
    }
    try {
        Clear-AgentMemoryStagedMetadata
    } catch {
        Write-Warning "清理暂存元数据失败：$($_.Exception.Message)"
    }
    try {
        Restore-AgentMemoryOldExe -Backup $oldExeBackup -ExpectedHash $oldExeHash
    } catch {
        Write-Warning "回滚旧可执行文件失败（已保留备份 $oldExeBackup）：$($_.Exception.Message)"
    }
    throw $commitErr
} finally {
    if (-not $manifestRestoreFailed -and $prevManifestBackup -and (Test-Path -LiteralPath $prevManifestBackup -PathType Leaf)) {
        Remove-Item -LiteralPath $prevManifestBackup -Force -ErrorAction SilentlyContinue
    }
}

# --- 5. 空运行时根（仅目录骨架 + 初始 state；既有根原样复用，不清空、不采集） ---
$runtimeExisted = Test-Path -LiteralPath $runtimeRoot -PathType Container
$initProbe = Invoke-AgentMemoryCli -ExePath $installedExe -Arguments @('init', '--root', $runtimeRoot)
if ($initProbe.ExitCode -ne 0) {
    Write-Error "运行时根初始化失败：$($initProbe.Stderr)"
    exit 1
}
$initReport = $initProbe.Stdout | ConvertFrom-Json
if ($initReport.ok -ne $true) {
    Write-Error "运行时根初始化未返回 ok:true：$($initProbe.Stdout)"
    exit 1
}
$emptiness = Test-AgentMemoryRuntimeRootEmpty -RuntimeRoot $runtimeRoot
if ($runtimeExisted) {
    Write-Host "运行时根已存在，原样复用：$runtimeRoot（设备 $($initReport.deviceId)，已归档记录 $($emptiness.Records) 条）"
} else {
    Write-Host "运行时根已创建：$runtimeRoot（设备 $($initReport.deviceId)，空骨架）"
}

# --- 5.5 学习底座（幂等：已有 learning.db 则跳过；无则创建 schema v3 空库） ---
$learningRoot = Join-Path $UserRoot '.agent-memory\learning'
if (Test-Path -LiteralPath (Join-Path $learningRoot 'learning.db') -PathType Leaf) {
    Write-Host "学习底座已存在，跳过初始化：$learningRoot"
} else {
    $learnProbe = Invoke-AgentMemoryCli -ExePath $installedExe -Arguments @('learning', 'init', '--root', $learningRoot)
    if ($learnProbe.ExitCode -ne 0) {
        Write-Error "学习底座初始化失败：$($learnProbe.Stderr)"
        exit 1
    }
    Write-Host "学习底座已创建：$learningRoot（候选审稿管道就绪；非长期记忆）"
}

# --- 6. 边界声明（安装期不做的事） ---
Write-Host "未执行：知识库绑定、会话采集、config.local.json 生成、PATH 修改。真实采集须另行授权，见 assets\references\agent-memory-archive.md"
Write-Host "CLI 入口：$installedExe"
Write-Host "===== agent-memory $($manifest.version) 安装完成 ====="
exit 0
