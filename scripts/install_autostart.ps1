param(
    [string]$TaskName
)

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path -LiteralPath (Join-Path $Root '.env'))) { throw 'Configure .env first.' }
if (-not (Test-Path -LiteralPath (Join-Path $Root '.venv\Scripts\python.exe'))) { throw 'Run setup_windows.ps1 first.' }

$User = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$PowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$Launcher = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot 'connect_tunnel.ps1'))
$PowerShell = [IO.Path]::GetFullPath($PowerShell)
if (-not $TaskName) {
    $TaskName = '80_HomeMCPGateway - ChatGPT'
}
$Arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "{0}" -Watch' -f $Launcher
$Cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
$CmdArguments = '/d /s /c ""{0}" {1}"' -f $PowerShell, $Arguments
$Action = New-ScheduledTaskAction -Execute $Cmd -Argument $CmdArguments -WorkingDirectory $Root
$Trigger = New-ScheduledTaskTrigger -AtLogOn -User $User
$Principal = New-ScheduledTaskPrincipal -UserId $User -LogonType Interactive -RunLevel Limited
$Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1)
$Existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($Existing) {
    $SameTarget = $false
    $ExistingActions = @($Existing.Actions)
    if ($ExistingActions.Count -ne 1) { throw 'An existing task with this name does not match this repository and target; it was left untouched.' }
    foreach ($ExistingAction in $ExistingActions) {
        $ExistingArguments = [string]$ExistingAction.Arguments
        $SameRepo = $ExistingArguments.IndexOf($Launcher, [StringComparison]::OrdinalIgnoreCase) -ge 0
        $SameExecutable = $false
        try {
            $ExistingExe = [IO.Path]::GetFullPath([string]$ExistingAction.Execute)
            $SameExecutable = $ExistingExe.Equals($PowerShell, [StringComparison]::OrdinalIgnoreCase)
            $CmdPrefix = '/d /s /c ""' + $PowerShell + '" '
            if ($ExistingExe.Equals($Cmd, [StringComparison]::OrdinalIgnoreCase) -and
                $ExistingArguments.StartsWith($CmdPrefix, [StringComparison]::OrdinalIgnoreCase) -and
                $ExistingArguments.EndsWith('"')) {
                $SameExecutable = $true
                $ExistingArguments = $ExistingArguments.Substring($CmdPrefix.Length, $ExistingArguments.Length - $CmdPrefix.Length - 1)
            }
        } catch { $SameExecutable = $false }
        $SameWorkingDirectory = $false
        try { $SameWorkingDirectory = [IO.Path]::GetFullPath([string]$ExistingAction.WorkingDirectory).Equals($Root, [StringComparison]::OrdinalIgnoreCase) }
        catch { $SameWorkingDirectory = $false }
        # Only accept the canonical home action or its explicit legacy home target.
        $ExpectedPrefix = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "{0}" -Watch' -f $Launcher
        $TargetMatch = $ExistingArguments.Equals($ExpectedPrefix, [StringComparison]::OrdinalIgnoreCase) -or
            $ExistingArguments.Equals(($ExpectedPrefix + ' -Target home-mcp'), [StringComparison]::OrdinalIgnoreCase)
        if ($SameRepo -and $SameExecutable -and $SameWorkingDirectory -and $TargetMatch) { $SameTarget = $true; break }
    }
    if (-not $SameTarget) { throw 'An existing task with this name does not match this repository and target; it was left untouched.' }
    Stop-ScheduledTask -TaskName $TaskName
}
$Description = 'Start Home MCP Gateway at user logon and monitor/reconnect the Secure MCP Tunnel every 30 seconds. Credentials are read from the repository .env.'
Register-ScheduledTask -TaskName $TaskName -Action $Action -Trigger $Trigger -Principal $Principal -Settings $Settings -Description $Description -Force | Out-Null
Start-ScheduledTask -TaskName $TaskName
Get-ScheduledTask -TaskName $TaskName | Select-Object TaskName, State
