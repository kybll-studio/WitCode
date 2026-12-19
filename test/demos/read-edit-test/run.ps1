# P7 真实仓库 read-edit-test demo（Windows PowerShell 版）。
#
# 在临时 git 仓库中复制 sample/，完成：
#   读 → 第一次编辑 → 运行 check.ps1 失败 → 修复 → 运行 check.ps1 通过。
# 不联网、不编译、不依赖当前工作目录；临时仓库位于 tmp/p7/demo/。
$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot = (Resolve-Path (Join-Path $ScriptDir "../../..")).Path
$BaseDir = Join-Path $RepoRoot "tmp/p7/demo"
New-Item -ItemType Directory -Path $BaseDir -Force | Out-Null
$WorkDir = Join-Path $BaseDir ("run-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $WorkDir | Out-Null

function Write-Step {
    param([Parameter(Mandatory = $true)][string]$Message)
    Write-Host "[demo] $Message"
}

function Invoke-Git {
    param([Parameter(Mandatory = $true)][string[]]$Arguments)
    & git -C $WorkDir @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "git $($Arguments -join ' ') failed with exit code $LASTEXITCODE"
    }
}

function Replace-LineOnce {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Old,
        [Parameter(Mandatory = $true)][string]$New
    )

    $lines = [System.IO.File]::ReadAllLines($Path)
    $matches = @($lines | Where-Object { $_ -ceq $Old })
    if ($matches.Count -ne 1) {
        throw "expected exactly one line '$Old' in $Path, found $($matches.Count)"
    }
    for ($i = 0; $i -lt $lines.Length; $i++) {
        if ($lines[$i] -ceq $Old) {
            $lines[$i] = $New
        }
    }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, (($lines -join "`n") + "`n"), $utf8)
}

function Invoke-DemoCheck {
    param([Parameter(Mandatory = $true)][ValidateSet("fail", "pass")][string]$Expected)

    $checkScript = Join-Path $WorkDir "check.ps1"
    $output = & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $checkScript 2>&1
    $status = $LASTEXITCODE
    $output | ForEach-Object { Write-Host $_ }
    if ($Expected -eq "fail" -and $status -eq 0) {
        throw "expected check to fail, but it passed"
    }
    if ($Expected -eq "pass" -and $status -ne 0) {
        throw "expected check to pass, but it failed ($status)"
    }
}

$keepWorkspace = $env:P7_DEMO_KEEP -eq "1"
try {
    Copy-Item -Path (Join-Path $ScriptDir "sample/*") -Destination $WorkDir -Recurse -Force

    Invoke-Git -Arguments @("init", "-q")
    Invoke-Git -Arguments @("config", "user.email", "p7-demo@example.invalid")
    Invoke-Git -Arguments @("config", "user.name", "P7 Demo")
    Invoke-Git -Arguments @("add", ".")
    Invoke-Git -Arguments @("commit", "-q", "-m", "demo: initial draft")

    Write-Step "read greeting.txt"
    $lines = Get-Content -LiteralPath (Join-Path $WorkDir "greeting.txt")
    if (-not ($lines -contains "Hello from the WitCode P7 demo.")) { throw "read: missing greeting line" }
    if (-not ($lines -contains "Status: draft")) { throw "read: expected Status: draft" }
    if (-not ($lines -contains "Owner: unassigned")) { throw "read: expected Owner: unassigned" }

    Write-Step "edit #1: mark owner, leave status wrong"
    Replace-LineOnce -Path (Join-Path $WorkDir "greeting.txt") -Old "Owner: unassigned" -New "Owner: p7-demo"
    Replace-LineOnce -Path (Join-Path $WorkDir "greeting.txt") -Old "Status: draft" -New "Status: done"

    Write-Step "check after edit #1 (expected failure)"
    Invoke-DemoCheck -Expected "fail"

    Write-Step "read back and fix status"
    $lines = Get-Content -LiteralPath (Join-Path $WorkDir "greeting.txt")
    if (-not ($lines -contains "Status: done")) { throw "read back: expected Status: done" }
    Replace-LineOnce -Path (Join-Path $WorkDir "greeting.txt") -Old "Status: done" -New "Status: ready"

    Write-Step "check after fix (expected pass)"
    Invoke-DemoCheck -Expected "pass"

    $changed = @(& git -C $WorkDir diff --name-only)
    if ($changed.Count -ne 1 -or $changed[0] -ne "greeting.txt") {
        throw "expected only greeting.txt to change, got: $($changed -join ', ')"
    }

    Write-Step "final diff"
    & git -C $WorkDir --no-pager diff -- greeting.txt

    Write-Host "read-edit-test demo PASSED"
}
finally {
    if ($keepWorkspace) {
        Write-Host "[demo] kept workspace: $WorkDir"
    }
    else {
        Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
