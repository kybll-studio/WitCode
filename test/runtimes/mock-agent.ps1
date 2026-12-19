param(
    [Alias("Resume")]
    [string]$ResumeRef = "",
    [string]$SessionRef = ""
)

# Deterministic mock agent used by P16 PTY tests and manual acceptance.
# It never calls Claude Code, Codex or any network/LLM API. It only emulates the
# line protocol the runtime host needs:
#   [state] working  -> on start
#   [echo] <text>    -> for every stdin line
#   [state] blocked  -> after the first stdin line
#   [state] idle     -> shortly after the blocked transition (and on EOF)
#   [resume] ...     -> when started with --resume <ref>
# Resume refs starting with "invalid" or "forged" are reported as unavailable.

$ErrorActionPreference = "Stop"

if (-not $SessionRef) {
    $SessionRef = if ($env:WITCODE_MOCK_SESSION_REF) { $env:WITCODE_MOCK_SESSION_REF } else { "mock-session-0001" }
}

$out = [Console]::Out

function Write-Line {
    param([string]$Text)
    $out.WriteLine($Text)
    $out.Flush()
}

if ($ResumeRef) {
    $normalized = $ResumeRef.Trim()
    if ($normalized -match '^(?i)(invalid|forged)') {
        Write-Line "[resume] unavailable session_ref=$normalized"
    } else {
        $SessionRef = $normalized
        Write-Line "[resume] session_ref=$normalized"
    }
}

Write-Line "[runtime] mock-agent session_ref=$SessionRef"
Write-Line "[state] working"

$sawInput = $false
$sawBlocked = $false

while ($null -ne ($line = [Console]::In.ReadLine())) {
    Write-Line "[echo] $line"
    if (-not $sawInput) {
        $sawInput = $true
        Write-Line "[state] blocked"
        $sawBlocked = $true
        Start-Sleep -Milliseconds 350
        Write-Line "[state] idle"
        $sawBlocked = $false
    }
    if ($line -match '^(?i)(exit|quit)$') {
        break
    }
}

if ($sawBlocked) {
    Write-Line "[state] idle"
}
Write-Line "[exit] mock-agent"
