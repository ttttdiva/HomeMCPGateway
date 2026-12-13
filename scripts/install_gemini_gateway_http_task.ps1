$ErrorActionPreference = 'Stop'
$Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
if (-not (Test-Path -LiteralPath (Join-Path $Root '.git') -PathType Container)) { throw 'Install from primary checkout.' }
$TaskName = '80_HomeMCPGateway - Gemini'
$Python = Join-Path $Root '.venv\Scripts\python.exe'
$Entry = Join-Path $PSScriptRoot 'gateway_gemini_http.py'
$Launcher = Join-Path $PSScriptRoot 'start_gemini_gateway_http.ps1'
$StateRoot = Join-Path $Root '.local\gemini-mcp'
$User = [Security.Principal.WindowsIdentity]::GetCurrent().Name
. (Join-Path $PSScriptRoot 'native_listener.ps1')
$Existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($Existing -and (@($Existing.Actions).Count -ne 1 -or ([string]$Existing.Actions[0].Arguments).IndexOf($Launcher,[StringComparison]::OrdinalIgnoreCase) -lt 0)) {
    throw 'Unexpected task owner.'
}
if (Get-NetTCPConnection -State Listen -LocalPort 8767 -ErrorAction SilentlyContinue) {
    if ($Existing -and $Existing.State -eq 'Running') { Write-Output 'Gemini already running; no restart performed.'; return }
    throw 'Port 8767 already in use.'
}
& $Python (Join-Path $PSScriptRoot 'init_gemini_mcp_secrets.py') --state-root $StateRoot
if ($LASTEXITCODE -ne 0) { throw 'Gemini credentials initialization failed.' }
$PowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$Cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
$ArgsLine = '/d /s /c ""{0}" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "{1}" -StateRoot "{2}""' -f $PowerShell,$Launcher,$StateRoot
$Action = New-ScheduledTaskAction -Execute $Cmd -Argument $ArgsLine -WorkingDirectory $Root
$Trigger = New-ScheduledTaskTrigger -AtLogOn -User $User
$Principal = New-ScheduledTaskPrincipal -UserId $User -LogonType Interactive -RunLevel Limited
$Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName $TaskName -Action $Action -Trigger $Trigger -Principal $Principal -Settings $Settings -Description 'Gemini OAuth MCP endpoint; existing full Home MCP Gateway tools.' -Force | Out-Null
Start-ScheduledTask -TaskName $TaskName
for ($i=0;$i -lt 240;$i++) {
    $listener = Get-NetTCPConnection -State Listen -LocalAddress '127.0.0.1' -LocalPort 8767 -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($listener) {
        $proc = Get-CimInstance Win32_Process -Filter "ProcessId = $($listener.OwningProcess)"
        if ($proc.CommandLine -notlike "*$Entry*" -and !(Test-NativeGatewayListener $proc $Root gemini 8767)) { throw 'Unexpected Gemini listener.' }
        Get-ScheduledTask -TaskName $TaskName | Select-Object TaskName,State
        return
    }
    Start-Sleep -Milliseconds 500
}
throw 'Gemini MCP did not start; inspect gemini-server logs.'
