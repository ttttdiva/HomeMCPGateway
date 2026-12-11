[CmdletBinding(SupportsShouldProcess=$true)]
param(
    [string]$BackupDirectory = (Join-Path $env:LOCALAPPDATA ('ConsoleStartupMigration\' + (Get-Date -Format 'yyyyMMdd-HHmmss'))),
    [switch]$SkipDefaultConsole
)
$ErrorActionPreference = 'Stop'
# Only owned, interactive tasks. Hidden supervisors and third-party tasks are excluded.
$targets = [ordered]@{
    '32_VideoCrawler' = '32_VideoCrawler\scripts\update_and_restart_hf_space.bat'
    '48_EventMonitor' = '48_EventMonitor\run.bat'
    '58_BackupOrchestrator - All Backup' = '58_BackupOrchestrator\run.bat'
    '80_HomeMCPGateway - ChatGPT' = '80_HomeMCPGateway\scripts\connect_tunnel.ps1'
    '80_HomeMCPGateway - Muse' = '80_HomeMCPGateway\scripts\start_muse_gateway_http.ps1'
    '80_HomeMCPGateway - Claude Code' = '80_HomeMCPGateway\scripts\start_claude_gateway_http.ps1'
}
$cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
$registry = 'HKCU:\Console\%%Startup'
$legacy = '{B23D10C0-E52E-411E-9D5B-C09FDF709C7D}'
function Get-TaskInvariant([string]$xml) {
    $doc = [xml]$xml
    return @($doc.Task.Principals.OuterXml, $doc.Task.Triggers.OuterXml, $doc.Task.Settings.OuterXml) -join [Environment]::NewLine
}
$plan = foreach ($name in $targets.Keys) {
    $task = Get-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue
    if (-not $task) { Write-Warning "Task not present: $name"; continue }
    $actions = @($task.Actions)
    if ($actions.Count -ne 1 -or $actions[0].CimClass.CimClassName -ne 'MSFT_TaskExecAction') { throw "Unexpected actions: $name" }
    $action = $actions[0]
    $exe = ([string]$action.Execute).Trim('"')
    $arguments = [string]$action.Arguments
    if (($exe + ' ' + $arguments).IndexOf($targets[$name], [StringComparison]::OrdinalIgnoreCase) -lt 0) { throw "Unexpected launcher: $name" }
    if ([IO.Path]::GetFileName($exe) -ieq 'cmd.exe') {
        if ($arguments -notmatch '^/d /s /c ') { throw "Unexpected cmd wrapper: $name" }
        Write-Host "Already normalized: $name"; continue
    }
    if ([IO.Path]::GetFileName($exe) -notmatch '^(python|powershell)\.exe$' -and [IO.Path]::GetExtension($exe) -ine '.bat') { throw "Unexpected executable: $name" }
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Missing executable: $name" }
    # /s strips the outer quotes; keep the executable and its original arguments intact.
    $wrapped = '/d /s /c ""' + $exe + '"' + $(if ($arguments) { ' ' + $arguments }) + '"'
    [pscustomobject]@{ Name=$name; Before=(Export-ScheduledTask -TaskName $name -TaskPath '\'); WasDisabled=($task.State -eq 'Disabled'); Arguments=$wrapped; Directory=[string]$action.WorkingDirectory }
}
if ($PSCmdlet.ShouldProcess($BackupDirectory, 'Save task XML and console registry settings')) {
    New-Item -ItemType Directory -Path $BackupDirectory -Force | Out-Null
    foreach ($entry in $plan) {
        [IO.File]::WriteAllText((Join-Path $BackupDirectory ($entry.Name + '.xml')), $entry.Before, [Text.Encoding]::Unicode)
    }
    $old = Get-ItemProperty -LiteralPath $registry -ErrorAction SilentlyContinue
    [pscustomobject]@{DelegationConsole=$old.DelegationConsole; DelegationTerminal=$old.DelegationTerminal} |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $BackupDirectory 'console-settings.json') -Encoding UTF8
}
$failures = @()
foreach ($entry in $plan) {
    if (-not $PSCmdlet.ShouldProcess($entry.Name, 'Update only task action (do not restart)')) { continue }
    $params = @{ Execute=$cmd; Argument=$entry.Arguments }
    if ($entry.Directory) { $params.WorkingDirectory = $entry.Directory }
    $action = New-ScheduledTaskAction @params
    try {
        Set-ScheduledTask -TaskName $entry.Name -TaskPath '\' -Action $action | Out-Null
    } catch {
        $failures += $entry.Name
        Write-Warning ("Could not update {0}: {1}" -f $entry.Name, $_.Exception.Message)
        continue
    }
    $updated = Get-ScheduledTask -TaskName $entry.Name -TaskPath '\'
    $xml = Export-ScheduledTask -TaskName $entry.Name -TaskPath '\'
    if ((Get-TaskInvariant $xml) -cne (Get-TaskInvariant $entry.Before) -or
        [bool]($updated.State -eq 'Disabled') -ne $entry.WasDisabled -or
        $updated.Actions[0].Execute -ine $cmd -or $updated.Actions[0].Arguments -cne $entry.Arguments -or
        [string]$updated.Actions[0].WorkingDirectory -cne $entry.Directory) {
        throw "Task invariants or new action differ: $($entry.Name); backup: $BackupDirectory"
    }
    Write-Host "Updated: $($entry.Name)"
}
if (-not $SkipDefaultConsole -and $PSCmdlet.ShouldProcess($registry, 'Select Windows Console Host')) {
    if (-not (Test-Path -LiteralPath $registry)) { New-Item -Path $registry -Force | Out-Null }
    foreach ($key in @('DelegationConsole','DelegationTerminal')) {
        New-ItemProperty -LiteralPath $registry -Name $key -Value $legacy -PropertyType String -Force | Out-Null
        if ((Get-ItemProperty -LiteralPath $registry).$key -ne $legacy) { throw "Console host setting failed: $key" }
    }
}
Write-Host "Backup: $BackupDirectory. Existing processes were not stopped; changes apply to new launches."

if ($failures.Count) { throw ("Tasks requiring permission or retry: " + ($failures -join ", ")) }
