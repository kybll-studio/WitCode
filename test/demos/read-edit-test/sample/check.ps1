# 样例项目自检（PowerShell 版）：只读取同目录 greeting.txt，不联网、不编译。
$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$file = Join-Path $root "greeting.txt"

function Fail {
    param([Parameter(Mandatory = $true)][string]$Message)
    Write-Host "check failed: $Message"
    exit 1
}

if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
    Fail "missing greeting.txt"
}

$lines = Get-Content -LiteralPath $file
if (-not ($lines -contains "Hello from the WitCode P7 demo.")) { Fail "greeting line changed" }
if (-not ($lines -contains "Status: ready")) { Fail "Status is not ready" }
if (-not ($lines -contains "Owner: p7-demo")) { Fail "Owner is not p7-demo" }

Write-Host "check passed"
