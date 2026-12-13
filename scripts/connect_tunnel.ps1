param(
    # Existing home scheduled tasks may still pass this legacy selector.
    [ValidateSet('home-mcp')]
    [string]$Target = 'home-mcp',
    [string]$McpEntry,
    [string]$PythonPath,
    [string]$RuntimeRoot,
    [string]$ProfileDir,
    [string]$DisplayName = 'ChatGPT MCP',
    [string]$TunnelId,
    [string]$Alias,
    [string]$RuntimeKeyEnv,
    [string]$EnvFile = (Join-Path (Split-Path -Parent $PSScriptRoot) ".env"),
    [switch]$Watch
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Python = if ($PythonPath) { $PythonPath } else { Join-Path $Root '.venv\Scripts\python.exe' }
$SavedEnvironment = @{}

# A local storage error must never be treated as a tunnel failure.
function Write-SupervisorRecord {
    param([string]$Path, [string]$Value, [switch]$Append)
    $TempPath = $null
    try {
        $Encoding = [Text.UTF8Encoding]::new($false)
        if (-not $Append) {
            $TempPath = Join-Path ([IO.Path]::GetDirectoryName($Path)) ('.supervisor-status.' + $PID + '.' + [Guid]::NewGuid().ToString('N') + '.tmp')
        }
        for ($Attempt = 0; $Attempt -lt 5; $Attempt++) {
            try {
                [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($Path)) | Out-Null
                if ($Append) {
                    [IO.File]::AppendAllText($Path, $Value + [Environment]::NewLine, $Encoding)
                } else {
                    [IO.File]::WriteAllText($TempPath, $Value, $Encoding)
                    if ([IO.File]::Exists($Path)) {
                        [IO.File]::Replace($TempPath, $Path, [NullString]::Value)
                    } else {
                        [IO.File]::Move($TempPath, $Path)
                    }
                }
                return $true
            } catch {
                if ($Attempt -lt 4 -and $_.Exception.GetBaseException() -is [IO.IOException]) {
                    Start-Sleep -Milliseconds (100 * ($Attempt + 1))
                    continue
                }
                return $false
            }
        }
        return $false
    } catch {
        return $false
    } finally {
        if ($TempPath) {
            try { [IO.File]::Delete($TempPath) } catch {
                Write-Warning 'Could not remove temporary supervisor status file.' -WarningAction Continue
            }
        }
    }
}

function Write-SupervisorNote {
    param([string]$Message)
    $Note = '{0} {1}' -f [DateTimeOffset]::Now.ToString('o'), $Message
    if (-not (Write-SupervisorRecord -Path $SupervisorLogPath -Value $Note -Append)) {
        Write-Warning 'Could not write supervisor.log; monitoring continues.' -WarningAction Continue
    }
}

# The runtime alias and status/log directory are both single-writer resources.
# A Global mutex also covers manual launches outside the scheduled task/session.
function New-SupervisorMutex {
    param([string]$Identity)
    $Hasher = [Security.Cryptography.SHA256]::Create()
    try {
        $Hash = [BitConverter]::ToString($Hasher.ComputeHash([Text.Encoding]::UTF8.GetBytes($Identity.ToUpperInvariant()))).Replace('-', '')
    } finally { $Hasher.Dispose() }
    return [Threading.Mutex]::new($false, ('Global\HomeMCPGateway.Supervisor.' + $Hash))
}

try { $Host.UI.RawUI.WindowTitle = "80_HomeMCPGateway - $DisplayName (Secure Tunnel)" } catch {}
Write-Host ("[{0}] [{1}] Starting Secure MCP Tunnel monitor (watch={2})" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $DisplayName, [bool]$Watch)

try {
    # Literal KEY=VALUE only: never execute or interpolate credential file contents.
    if (Test-Path -LiteralPath $EnvFile) {
        $LineNumber = 0
        foreach ($Line in [System.IO.File]::ReadAllLines($EnvFile)) {
            $LineNumber++
            $Entry = $Line.Trim()
            if (-not $Entry -or $Entry.StartsWith('#')) { continue }
            if ($Entry -notmatch '^([A-Za-z_][A-Za-z0-9_]*)=(.*)$') {
                throw "Invalid .env assignment at line $LineNumber."
            }
            $Name = $Matches[1]
            $Value = $Matches[2].Trim()
            if ($Value.Length -ge 2 -and (($Value.StartsWith('"') -and $Value.EndsWith('"')) -or ($Value.StartsWith("'") -and $Value.EndsWith("'")))) {
                $Value = $Value.Substring(1, $Value.Length - 2)
            }
            if (-not $SavedEnvironment.ContainsKey($Name)) {
                $SavedEnvironment[$Name] = [Environment]::GetEnvironmentVariable($Name, 'Process')
            }
            [Environment]::SetEnvironmentVariable($Name, $Value, 'Process')
        }
    }
    if (-not $TunnelId) { $TunnelId = $env:CONTROL_PLANE_TUNNEL_ID }
    if (-not $Alias) { $Alias = $env:TUNNEL_ALIAS }
    if (-not $Alias) { $Alias = 'home-mcp' }
    if (-not $RuntimeKeyEnv) { $RuntimeKeyEnv = 'CONTROL_PLANE_API_KEY' }
    if (-not $McpEntry) { $McpEntry = Join-Path $PSScriptRoot 'gateway_stdio.py' }
    if (-not $RuntimeRoot) { $RuntimeRoot = Join-Path $Root '.runtime' }
    if (-not $ProfileDir) { $ProfileDir = Join-Path $Root '.runtime\profiles' }
    if (-not $TunnelId -or $TunnelId -eq 'tunnel_replace_me') {
        throw 'Set CONTROL_PLANE_TUNNEL_ID in .env or supply TunnelId.'
    }
    if (-not (Test-Path -LiteralPath $McpEntry -PathType Leaf)) { throw 'MCP entry does not exist.' }
    $RuntimeKey = [Environment]::GetEnvironmentVariable($RuntimeKeyEnv, 'Process')
    if (-not $RuntimeKey -or $RuntimeKey -eq 'replace_me') { throw "Set $RuntimeKeyEnv in .env." }
    if (-not (Test-Path -LiteralPath $Python)) { throw "Run scripts\setup_windows.ps1 first." }

    $TunnelClient = $env:TUNNEL_CLIENT_PATH
    if (-not $TunnelClient) {
        $Bundled = @(Get-ChildItem -Path (Join-Path $Root 'tunnel-client-*\tunnel-client.exe') -File | Sort-Object LastWriteTime -Descending)
        if ($Bundled.Count -gt 0) { $TunnelClient = $Bundled[0].FullName }
        else {
            $Command = Get-Command tunnel-client -ErrorAction SilentlyContinue
            if ($Command) { $TunnelClient = $Command.Source }
        }
    }
    if (-not $TunnelClient -or -not (Test-Path -LiteralPath $TunnelClient)) {
        throw "Extract the tunnel-client Windows release into this repository or set TUNNEL_CLIENT_PATH in .env."
    }

    # tunnel-client parses this command with shell quoting; forward slashes avoid
    # Windows backslashes being consumed as escape characters.
    $McpCommand = '"' + $Python.Replace('\', '/') + '" "' + $McpEntry.Replace('\', '/') + '"'
    if ($McpEntry -eq (Join-Path $PSScriptRoot 'gateway_stdio.py') -and -not $env:HOME_MCP_PROFILE) {
        $Engine = & $Python -B (Join-Path $PSScriptRoot 'native_runtime.py') status
        if ($LASTEXITCODE -ne 0 -or !$Engine) { throw 'Gateway runtime selection failed.' }
        if ($Engine -ne 'python') {
            $McpCommand = '"' + $Engine.Replace('\','/') + '" stdio'
        }
    }
    $RuntimeRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RuntimeRoot)
    $SupervisorStatusPath = Join-Path $RuntimeRoot 'supervisor-status.json'
    $SupervisorLogPath = Join-Path $RuntimeRoot 'supervisor.log'
    $Mutexes = @()
    $OwnedMutexes = @()
    try {
        $UserSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        foreach ($Identity in @("alias:$UserSid/$Alias", ('directory:' + $RuntimeRoot.TrimEnd('\', '/')))) {
            $Mutex = New-SupervisorMutex -Identity $Identity
            $Mutexes += $Mutex
            try { $Acquired = $Mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $Acquired = $true }
            if (-not $Acquired) {
                if (-not $Watch) { throw 'A monitor already owns this tunnel or runtime directory; inspect its status instead.' }
                Write-Host "[$DisplayName] Supervisor already running; duplicate launch skipped."
                return
            }
            $OwnedMutexes += $Mutex
        }
        Push-Location $Root
        try {
            $Failures = 0
            $NeedsConnect = $true
            do {
                $ReconnectImmediately = $false
                $Stage = 'connect'
                try {
                    if ($NeedsConnect) {
                        & $TunnelClient runtimes connect --alias $Alias --tunnel-id $TunnelId --profile $Alias --profile-dir $ProfileDir --runtime-api-key ("env:" + $RuntimeKeyEnv) --mcp-command $McpCommand
                        if ($LASTEXITCODE -ne 0) { throw "Tunnel connection failed (exit $LASTEXITCODE)." }
                        $NeedsConnect = $false
                    }
                    $Stage = 'status'
                    $StatusJson = & $TunnelClient runtimes status $Alias --json
                    if ($LASTEXITCODE -ne 0) { throw "Tunnel status failed (exit $LASTEXITCODE)." }
                    $Status = ($StatusJson | Out-String | ConvertFrom-Json)
                    if ($null -eq $Status -or $Status.process_running -isnot [bool] -or $Status.healthy -isnot [bool] -or $Status.ready -isnot [bool]) {
                        throw 'Tunnel status did not include valid health flags.'
                    }
                    $StateLabel = if ($Status.process_running -and $Status.healthy -and $Status.ready) { 'READY' } else { 'WAITING' }
                    Write-Host ("[{0}] [{1}] {2} alias={3} running={4} healthy={5} ready={6}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $DisplayName, $StateLabel, $Alias, $Status.process_running, $Status.healthy, $Status.ready)
                    if ($Status.ui_url -and $Status.ready) {
                        Write-Host ("[{0}] [{1}] Local status UI: {2}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $DisplayName, $Status.ui_url)
                    }
                    $Snapshot = [ordered]@{
                        checked_at = [DateTimeOffset]::Now.ToString('o')
                        supervisor_pid = $PID
                        alias = $Alias
                        process_running = $Status.process_running
                        healthy = $Status.healthy
                        ready = $Status.ready
                        runtime_pid = $Status.process.pid
                        ui_url = $Status.ui_url
                    }
                    if (-not (Write-SupervisorRecord -Path $SupervisorStatusPath -Value ($Snapshot | ConvertTo-Json))) {
                        Write-Warning 'Could not update supervisor-status.json; tunnel health is unaffected.' -WarningAction Continue
                        Write-SupervisorNote 'Local status file write failed; tunnel supervision continues.'
                    }
                    if ($Status.process_running -and $Status.healthy -and $Status.ready) {
                        $Failures = 0
                    } elseif (-not $Watch) {
                        throw "Tunnel is not ready. Inspect tunnel-client runtimes status $Alias and its local log."
                    } else {
                        $Failures++
                        # Restart dead processes immediately; allow transient health failures.
                        if (-not $Status.process_running -or $Failures -ge 3) {
                            $Stage = 'stop'
                            & $TunnelClient runtimes stop $Alias
                            if ($LASTEXITCODE -ne 0) { throw "Could not stop the unhealthy runtime." }
                            $NeedsConnect = $true
                            $Failures = 0
                            $ReconnectImmediately = $true
                        }
                    }
                } catch {
                    if (-not $Watch) { throw }
                    # Do not write native output, credentials, or exception bodies to the watchdog log.
                    Write-SupervisorNote ("Tunnel {0} failed; retrying in 30 seconds." -f $Stage)
                    Write-Warning ("[{0}] [{1}] Tunnel {2} failed; retrying in 30 seconds. See supervisor.log." -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $DisplayName, $Stage) -WarningAction Continue
                    $NeedsConnect = $true
                }
                if ($Watch -and -not $ReconnectImmediately) { Start-Sleep -Seconds 30 }
            } while ($Watch)
        } finally { Pop-Location }
    } finally {
        foreach ($Mutex in $OwnedMutexes) { $Mutex.ReleaseMutex() }
        foreach ($Mutex in $Mutexes) { $Mutex.Dispose() }
    }

} finally {
    foreach ($Name in $SavedEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($Name, $SavedEnvironment[$Name], 'Process')
    }
}
