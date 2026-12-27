# installed by herdr
# managed by herdr; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# HERDR_INTEGRATION_ID=codebuddy
# HERDR_INTEGRATION_VERSION=1

param([string]$Action = "")

$ErrorActionPreference = "Stop"

try {
    if ($Action -ne "session") { exit 0 }
    if ($env:HERDR_ENV -ne "1") { exit 0 }
    if ([string]::IsNullOrWhiteSpace($env:HERDR_PANE_ID)) { exit 0 }
    if ([string]::IsNullOrWhiteSpace($env:HERDR_SOCKET_PATH)) { exit 0 }

    # Read hook input as raw bytes so UTF-8 payloads decode correctly even when
    # the console input code page is not UTF-8 (for example CP949 on Korean
    # Windows).
    $stdinReader = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8)
    $inputText = $stdinReader.ReadToEnd()
    # Reject arrays before ConvertFrom-Json can unwrap a single element.
    if (-not $inputText.TrimStart().StartsWith('{')) { exit 0 }
    $payload = $inputText | ConvertFrom-Json -ErrorAction Stop

    # Only top-level SessionStart hooks report identity. Subagent hooks carry
    # an agent_id and must not replace the pane's session.
    $hookEvent = $payload.hook_event_name
    if ($hookEvent -isnot [string] -or $hookEvent -cne "SessionStart") { exit 0 }
    $agentId = $payload.agent_id
    if ($null -ne $agentId -and ($agentId -isnot [string] -or $agentId -ne "")) { exit 0 }

    # Only the session identity is reported. Nothing else from the payload is
    # read, and a malformed id never reaches Herdr.
    $sessionId = $payload.session_id
    if ($sessionId -isnot [string]) { exit 0 }
    if ($sessionId -cnotmatch '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}\z') { exit 0 }

    $seq = [DateTime]::UtcNow.Ticks
    $herdr = if ([string]::IsNullOrWhiteSpace($env:HERDR_BIN_PATH)) { "herdr" } else { $env:HERDR_BIN_PATH }
    $commandArgs = @(
        "pane", "report-agent-session", $env:HERDR_PANE_ID,
        "--source", "herdr:codebuddy", "--agent", "codebuddy",
        "--agent-session-id", $sessionId,
        "--seq", [string]$seq
    )
    if ($payload.source -is [string] -and $payload.source -cin @("startup", "resume", "clear")) {
        $commandArgs += @("--session-start-source", [string]$payload.source)
    }
    & $herdr @commandArgs 2>$null | Out-Null
} catch {
}
exit 0
