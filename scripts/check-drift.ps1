param(
    [string]$RepoRoot,
    [switch]$Quiet
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

if (-not $RepoRoot) {
    $scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
    $RepoRoot = (Resolve-Path (Join-Path $scriptDir '..')).Path
}
Set-Location -LiteralPath $RepoRoot

$results = New-Object System.Collections.ArrayList
function Add-Result {
    param([string]$Level, [string]$Area, [string]$Message, [string]$Fix)
    [void]$results.Add([pscustomobject]@{ Level = $Level; Area = $Area; Message = $Message; Fix = $Fix })
}

function Get-Sha256Hex {
    param([string]$Path)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $stream = [System.IO.File]::OpenRead($Path)
        try {
            $hash = $sha.ComputeHash($stream)
        } finally {
            $stream.Dispose()
        }
    } finally {
        $sha.Dispose()
    }
    return ([System.BitConverter]::ToString($hash) -replace '-', '').ToLower()
}

function Invoke-Git {
    param([string[]]$GitArgs)
    & git -C $RepoRoot @GitArgs 2>$null
}

# ---------- 1. version drift ----------
$cargoVersion = $null
$cargoPath = Join-Path $RepoRoot 'agent-memory\Cargo.toml'
if (Test-Path -LiteralPath $cargoPath) {
    foreach ($line in Get-Content -LiteralPath $cargoPath -Encoding UTF8) {
        if ($line -match '^\s*version\s*=\s*"([^"]+)"') {
            $cargoVersion = $Matches[1]
            break
        }
    }
} else {
    Add-Result 'FAIL' 'version' 'missing agent-memory/Cargo.toml' 'restore the crate manifest'
}

$manifestPath = Join-Path $RepoRoot 'assets\dist\agent-memory\build-manifest.json'
$distExe = Join-Path $RepoRoot 'assets\dist\agent-memory\agent-memory.exe'
$manifest = $null
if (Test-Path -LiteralPath $manifestPath) {
    try {
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
    } catch {
        Add-Result 'FAIL' 'version' "cannot parse build-manifest.json: $($_.Exception.Message)" 'rebuild with build-release.ps1'
    }
} else {
    Add-Result 'WARN' 'version' 'assets/dist manifest missing (fresh clone?)' 'run build-release.ps1 before release'
}

if ($null -ne $manifest) {
    if ($cargoVersion -and $manifest.version -and ($cargoVersion -ne $manifest.version)) {
        Add-Result 'FAIL' 'version' "Cargo.toml=$cargoVersion but build-manifest=$($manifest.version)" 'rebuild after the version bump'
    }
    if (Test-Path -LiteralPath $distExe) {
        $distHash = Get-Sha256Hex -Path $distExe
        $distBytes = (Get-Item -LiteralPath $distExe).Length
        if ($manifest.binarySha256 -and ($distHash -ne $manifest.binarySha256)) {
            Add-Result 'FAIL' 'version' "dist exe hash $distHash != manifest $($manifest.binarySha256)" 'rebuild; do not hand-edit the manifest'
        }
        if ($manifest.binaryBytes -and ([int64]$manifest.binaryBytes -ne [int64]$distBytes)) {
            Add-Result 'FAIL' 'version' "dist exe bytes $distBytes != manifest $($manifest.binaryBytes)" 'rebuild; do not hand-edit the manifest'
        }
    } else {
        Add-Result 'WARN' 'version' 'assets/dist exe missing (exe is intentionally not tracked)' 'rebuild or copy the release asset'
    }
}

$installPath = Join-Path $env:USERPROFILE '.agent-memory\install.json'
$installedExe = Join-Path $env:USERPROFILE '.agent-memory\bin\agent-memory.exe'
if (Test-Path -LiteralPath $installPath) {
    try {
        $install = Get-Content -LiteralPath $installPath -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($manifest -and $install.version -and ($install.version -ne $manifest.version)) {
            Add-Result 'FAIL' 'version' "installed=$($install.version) but build-manifest=$($manifest.version)" 'install the built distribution'
        }
        if (Test-Path -LiteralPath $installedExe) {
            $installedHash = Get-Sha256Hex -Path $installedExe
            if ($install.binarySha256 -and ($installedHash -ne $install.binarySha256)) {
                Add-Result 'FAIL' 'version' "installed exe hash $installedHash != install.json $($install.binarySha256)" 'reinstall or repair install.json'
            }
            if ($manifest -and $manifest.binarySha256 -and ($installedHash -ne $manifest.binarySha256)) {
                Add-Result 'FAIL' 'version' "installed exe hash $installedHash != dist manifest $($manifest.binarySha256)" 'install the current distribution'
            }
        }
    } catch {
        Add-Result 'FAIL' 'version' "cannot parse install.json: $($_.Exception.Message)" 'refresh install metadata with 61 -RefreshMetadata'
    }
} else {
    Add-Result 'WARN' 'version' 'install.json missing on this machine' 'install the distribution or ignore on build-only hosts'
}

$tagVersion = $null
$tag = (Invoke-Git @('describe', '--tags', '--abbrev=0')) | Select-Object -First 1
if ($tag) {
    $tagVersion = $tag.TrimStart('v')
} else {
    Add-Result 'WARN' 'version' 'no git tag found' 'tag a release after publishing'
}
if ($cargoVersion -and $tagVersion -and ($cargoVersion -ne $tagVersion)) {
    Add-Result 'WARN' 'version' "Cargo.toml=$cargoVersion but latest tag=$tagVersion" 'expected during unreleased development; tag after release'
}

# ---------- 2. document drift ----------
$versionForDocs = $null
if ($manifest -and $manifest.version) { $versionForDocs = $manifest.version } elseif ($cargoVersion) { $versionForDocs = $cargoVersion }
if ($versionForDocs) {
    $releaseDoc = Join-Path $RepoRoot ("docs\releases\$versionForDocs.md")
    if (-not (Test-Path -LiteralPath $releaseDoc)) {
        Add-Result 'FAIL' 'docs' "missing docs/releases/$versionForDocs.md" 'add the release note for the current version'
    }
    $changelogPath = Join-Path $RepoRoot 'docs\CHANGELOG.md'
    if (Test-Path -LiteralPath $changelogPath) {
        $changelog = Get-Content -LiteralPath $changelogPath -Raw -Encoding UTF8
        if ($changelog -notmatch [regex]::Escape($versionForDocs)) {
            Add-Result 'FAIL' 'docs' "docs/CHANGELOG.md does not mention $versionForDocs" 'add the release entry'
        }
    } else {
        Add-Result 'FAIL' 'docs' 'docs/CHANGELOG.md missing' 'restore the changelog'
    }
}

$auditPy = Join-Path $RepoRoot 'scripts\audit.py'
if (Test-Path -LiteralPath $auditPy) {
    $auditOut = & python -X utf8 $auditPy check 2>&1
    $dead = @($auditOut | Where-Object { $_ -match '\[DEAD' })
    if ($dead.Count -gt 0) {
        Add-Result 'FAIL' 'docs' ("dead links: " + (($dead | Select-Object -First 3) -join ' | ')) 'fix or move the referenced files'
    }
} else {
    Add-Result 'WARN' 'docs' 'scripts/audit.py missing; dead-link check skipped' 'restore the audit script'
}

# Control characters and real absolute paths in current governance docs.
$docScan = @()
$docsDir = Join-Path $RepoRoot 'docs'
if (Test-Path -LiteralPath $docsDir) {
    $docScan += Get-ChildItem -LiteralPath $docsDir -Recurse -File -Filter '*.md'
}
foreach ($n in @('AGENTS.md', 'README.md', 'INSTALL.md', 'CHANGELOG.md')) {
    $p = Join-Path $RepoRoot $n
    if (Test-Path -LiteralPath $p) { $docScan += Get-Item -LiteralPath $p }
}
foreach ($file in $docScan) {
    $bytes = [System.IO.File]::ReadAllBytes($file.FullName)
    $bad = $false
    foreach ($b in $bytes) {
        if (($b -lt 9) -or ($b -eq 11) -or ($b -eq 12) -or ($b -gt 13 -and $b -lt 32)) { $bad = $true; break }
    }
    if ($bad) {
        $rel = $file.FullName.Substring($RepoRoot.Length + 1)
        Add-Result 'FAIL' 'docs' "control character in $rel" 'remove the control byte'
    }
}

$privacyFiles = @()
$govDir = Join-Path $RepoRoot 'docs\governance'
if (Test-Path -LiteralPath $govDir) {
    $privacyFiles += Get-ChildItem -LiteralPath $govDir -File -Filter '*.md'
}
foreach ($n in @('AGENTS.md', 'README.md', 'INSTALL.md', 'CHANGELOG.md')) {
    $p = Join-Path $RepoRoot $n
    if (Test-Path -LiteralPath $p) { $privacyFiles += Get-Item -LiteralPath $p }
}
foreach ($file in $privacyFiles) {
    $text = Get-Content -LiteralPath $file.FullName -Raw -Encoding UTF8
    if ($text -match '(?<![A-Za-z])[A-Za-z]:[\\/]') {
        $rel = $file.FullName.Substring($RepoRoot.Length + 1)
        Add-Result 'FAIL' 'docs' "absolute path in $rel" 'use <repo-root>/<user-home> placeholders'
    }
}

$activeDir = Join-Path $RepoRoot 'docs\plans\active'
if (Test-Path -LiteralPath $activeDir) {
    foreach ($file in Get-ChildItem -LiteralPath $activeDir -File -Filter '*.md') {
        $text = Get-Content -LiteralPath $file.FullName -Raw -Encoding UTF8
        $looksDone = $false
        if ($text -match '(?im)^\s*(?:[-*]\s*)?(?:status|状态)\s*[:：]\s*[^\r\n]*(completed|done|已完成|完成)') { $looksDone = $true }
        if ($text -match '(?m)^#\s*[^\r\n]*(已完成|完成|completed)') { $looksDone = $true }
        if ($looksDone) {
            Add-Result 'FAIL' 'docs' "active plan looks completed: $($file.Name)" 'move it to docs/plans/completed/'
        }
    }
} else {
    Add-Result 'FAIL' 'docs' 'docs/plans/active missing' 'restore the plans directory'
}

# ---------- 3. repository hygiene ----------
$whitelist = @('README.md', 'CHANGELOG.md', 'INSTALL.md', 'AGENTS.md', 'STRUCTURE.md')
foreach ($file in Get-ChildItem -LiteralPath $RepoRoot -File -Filter '*.md') {
    if ($whitelist -notcontains $file.Name) {
        Add-Result 'FAIL' 'hygiene' "one-off report in repo root: $($file.Name)" 'move it to docs/reports/<year>/'
    }
}

$tracked = Invoke-Git @('ls-files')
$artifactPattern = '\.(exe|zip|sqlite|db|log|tmp|pdb)$'
foreach ($rel in $tracked) {
    if (-not $rel) { continue }
    if ($rel -match $artifactPattern) {
        Add-Result 'FAIL' 'hygiene' "tracked artifact: $rel" 'remove it and add an ignore rule'
    }
    $full = Join-Path $RepoRoot ($rel -replace '/', '\')
    if (Test-Path -LiteralPath $full) {
        $len = (Get-Item -LiteralPath $full).Length
        if ($len -gt 1048576) {
            Add-Result 'FAIL' 'hygiene' ("tracked file >1 MB: {0} ({1} bytes)" -f $rel, $len) 'move it to ignored storage or split it'
        }
    }
}

$dirty = @(Invoke-Git @('status', '--porcelain'))
if ($dirty.Count -gt 0) {
    Add-Result 'WARN' 'hygiene' ("git status is dirty ({0} entries)" -f $dirty.Count) 'commit or stash before a release; rerun after'
}

# ---------- 4. delivery drift ----------
$suiteDist = Join-Path (Split-Path -Parent $RepoRoot) 'agent-suite\assets\dist\agent-memory'
if (Test-Path -LiteralPath (Join-Path $suiteDist 'build-manifest.json')) {
    try {
        $suiteManifest = Get-Content -LiteralPath (Join-Path $suiteDist 'build-manifest.json') -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($manifest) {
            if ($suiteManifest.version -ne $manifest.version) {
                Add-Result 'WARN' 'delivery' "suite dist=$($suiteManifest.version) but AM dist=$($manifest.version)" 'run the suite sync-agent-memory.ps1 before packaging'
            } elseif ($suiteManifest.binarySha256 -ne $manifest.binarySha256) {
                Add-Result 'WARN' 'delivery' 'suite dist hash differs from AM dist' 'resync the suite distribution'
            }
        }
    } catch {
        Add-Result 'WARN' 'delivery' "cannot parse suite manifest: $($_.Exception.Message)" 'check the suite distribution'
    }
} else {
    Add-Result 'WARN' 'delivery' 'suite dist not found; delivery comparison skipped' 'ignore on machines without the suite repo'
}

# ---------- report ----------
$areas = @('version', 'docs', 'hygiene', 'delivery')
foreach ($area in $areas) {
    $areaIssues = @($results | Where-Object { $_.Area -eq $area })
    if ($areaIssues.Count -eq 0) {
        Add-Result 'PASS' $area 'ok' ''
    }
}
$fails = @($results | Where-Object { $_.Level -eq 'FAIL' })
$warns = @($results | Where-Object { $_.Level -eq 'WARN' })
foreach ($r in $results) {
    if ($Quiet -and $r.Level -eq 'PASS') { continue }
    Write-Host ("[{0}] {1}: {2}" -f $r.Level, $r.Area, $r.Message)
    if ($r.Fix -and $r.Level -ne 'PASS') {
        Write-Host ("    fix: {0}" -f $r.Fix)
    }
}
Write-Host ("DRIFT SUMMARY: PASS={0} WARN={1} FAIL={2}" -f (($results.Count - $fails.Count - $warns.Count), $warns.Count, $fails.Count))
if ($fails.Count -gt 0) { exit 1 }
exit 0
