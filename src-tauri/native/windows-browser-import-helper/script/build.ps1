$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (-not (Test-Path $csc)) { throw "csc.exe not found: $csc" }
$out = Join-Path $root 'dist'
New-Item -ItemType Directory -Force -Path $out | Out-Null
$exe = Join-Path $out 'witcode-browser-import-helper.exe'
$manifest = Join-Path $root 'app.manifest'
$program = Join-Path $root 'Program.cs'
$assemblyInfo = Join-Path $root 'AssemblyInfo.cs'
$framework = Split-Path -Parent $csc
$numerics = Join-Path $framework 'System.Numerics.dll'
& $csc /nologo /target:exe /platform:x64 /optimize+ /warn:4 "/win32manifest:$manifest" "/out:$exe" "/r:$numerics" $program $assemblyInfo
if ($LASTEXITCODE -ne 0) { throw "csc exited with $LASTEXITCODE" }
Write-Host "built $exe"
