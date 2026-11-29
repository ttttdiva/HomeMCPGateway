# Install only the remote HTTP clients requested by the operator.
# OpenAI Secure MCP Tunnel remains independent.
[CmdletBinding()]
param(
    [ValidateSet('gemini','muse','claude')][string[]]$Services = @('gemini'),
    [string]$PublicOrigin,
    [string]$DdnsHost,
    [string]$TunnelId,
    [string]$TunnelCredentialsFile,
    [switch]$CreateDnsRoute,
    [switch]$PlanOnly,
    [switch]$LocalOnly
)
$ErrorActionPreference = 'Stop'
$Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
Set-Location -LiteralPath $Root
$Services = @($Services | ForEach-Object { $_.ToLowerInvariant() } | Select-Object -Unique)
if ($PublicOrigin -and $DdnsHost) { throw 'Specify PublicOrigin or DdnsHost, not both.' }
if (($TunnelId -and -not $TunnelCredentialsFile) -or ($TunnelCredentialsFile -and -not $TunnelId)) {
    throw 'Named tunnel requires TunnelId and TunnelCredentialsFile.'
}
if ($CreateDnsRoute -and -not $TunnelId) { throw 'CreateDnsRoute requires TunnelId.' }
$Python = Join-Path $Root '.venv\Scripts\python.exe'
if (-not (Test-Path -LiteralPath $Python -PathType Leaf)) {
    if ($PlanOnly) { throw 'Run scripts/setup_windows.ps1 before planning.' }
    & (Join-Path $PSScriptRoot 'setup_windows.ps1')
    if (-not (Test-Path -LiteralPath $Python -PathType Leaf)) { throw 'Python environment setup failed.' }
}
$Config = Join-Path $PSScriptRoot 'remote_http_config.py'
$ConfigArgs = @('--services') + $Services
if ($DdnsHost) {
    if ($DdnsHost -match '^https://') { $PublicOrigin = $DdnsHost } else { $PublicOrigin = "https://$DdnsHost" }
}
if ($PublicOrigin) { $ConfigArgs += @('--public-origin',$PublicOrigin) }
$PlanText = & $Python $Config @ConfigArgs
if ($LASTEXITCODE -ne 0) { throw 'Remote HTTP configuration invalid. If using Quick Tunnel, install cloudflared (winget install --id Cloudflare.cloudflared --exact).' }
$Plan = ($PlanText | Out-String | ConvertFrom-Json)
$Plan | ConvertTo-Json -Depth 6
if ($PlanOnly) { return }
if ($TunnelId -and $Plan.mode -ne 'existing') { throw 'Named tunnel requires a stable public origin.' }
# Save only the chosen setting, preserving all other local .env keys.
if ($PublicOrigin) {
    & $Python -c 'from pathlib import Path; from dotenv import set_key; import sys; set_key(str(Path(sys.argv[1])), sys.argv[2], sys.argv[3], quote_mode="never")' (Join-Path $Root '.env') 'HOME_MCP_PUBLIC_ORIGIN' $Plan.public_origin
    if ($LASTEXITCODE -ne 0) { throw 'Cannot save public origin.' }
    $env:HOME_MCP_PUBLIC_ORIGIN = $Plan.public_origin
}
if ($TunnelId) {
    $Cred = [IO.Path]::GetFullPath($TunnelCredentialsFile)
    $State = Join-Path $Root '.local\remote-http'
    $TunnelConfig = Join-Path $State 'cloudflared-named.json'
    & $Python $Config @ConfigArgs --tunnel-id $TunnelId --credentials-file $Cred --output $TunnelConfig
    if ($LASTEXITCODE -ne 0) { throw 'Cannot generate named tunnel configuration.' }
    $Cloudflared = (& $Python -c 'import sys; sys.path.insert(0,sys.argv[1]); from remote_http_config import cloudflared_executable; print(cloudflared_executable())' $PSScriptRoot | Select-Object -Last 1)
    if ($LASTEXITCODE -ne 0) { throw 'cloudflared is required for a named tunnel.' }
    & $Cloudflared tunnel --config $TunnelConfig ingress validate
    if ($LASTEXITCODE -ne 0) { throw 'Named tunnel ingress validation failed.' }
    if ($CreateDnsRoute) {
        & $Cloudflared tunnel route dns $TunnelId ([uri]$Plan.public_origin).Host
        if ($LASTEXITCODE -ne 0) { throw 'DNS route creation failed; inspect existing DNS record.' }
    }
    $Name = '80_HomeMCPGateway - Remote HTTP Tunnel'
    $Action = New-ScheduledTaskAction -Execute $Cloudflared -Argument ('tunnel --config "{0}" --no-autoupdate run {1}' -f $TunnelConfig,$TunnelId) -WorkingDirectory $Root
    $User = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    $Trigger = New-ScheduledTaskTrigger -AtLogOn -User $User
    $Principal = New-ScheduledTaskPrincipal -UserId $User -LogonType Interactive -RunLevel Limited
    $Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1)
    $Old = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    if ($Old -and (([string]$Old.Actions[0].Arguments).IndexOf($TunnelConfig,[StringComparison]::OrdinalIgnoreCase) -lt 0)) { throw 'Existing task belongs to a different setup.' }
    if ($Old -and $Old.State -eq 'Running') { Stop-ScheduledTask -TaskName $Name }
    Register-ScheduledTask -TaskName $Name -Action $Action -Trigger $Trigger -Principal $Principal -Settings $Settings -Description 'Home MCP Gateway locally managed named Cloudflare tunnel' -Force | Out-Null
    Start-ScheduledTask -TaskName $Name
}
$Installers = @{
    gemini='install_gemini_gateway_http_task.ps1'
    muse='install_muse_gateway_http_task.ps1'
    claude='install_claude_gateway_http_task.ps1'
}
$TaskNames = @{
    gemini='80_HomeMCPGateway - Gemini'
    muse='80_HomeMCPGateway - Muse'
    claude='80_HomeMCPGateway - Claude Code'
}
$StatePaths = @{
    gemini='.local\gemini-mcp'
    muse='.local\muse-grok-native\mcp'
    claude='.local\claude-code-mcp'
}
foreach ($Service in $Services) {
    $Existing = Get-ScheduledTask -TaskName $TaskNames[$Service] -ErrorAction SilentlyContinue
    if ($Existing -and $Existing.State -eq 'Running') {
        Write-Host "$Service is already running; preserving the current process. If the origin changed, restart that service."
    } else {
        & (Join-Path $PSScriptRoot $Installers[$Service])
    }
}
foreach ($Service in $Services) {
    $StatePath = Join-Path $Root $StatePaths[$Service]
    Write-Host "$Service connection info: $(Join-Path $StatePath 'connection.json')"
    if ($Service -eq 'gemini') { Write-Host "Gemini approval key file: $(Join-Path $StatePath 'secrets\approval.secret')" }
    else { Write-Host "Private connector instructions: $(Join-Path $StatePath 'secrets\connector.txt')" }
}
$ProbeArgs = @('--services') + $Services
if ($LocalOnly) { $ProbeArgs += '--local-only' }
& $Python (Join-Path $PSScriptRoot 'probe_remote_http.py') @ProbeArgs
if ($LASTEXITCODE -ne 0) { throw 'Remote endpoint not ready; inspect output and configure HTTPS routing if using an existing origin.' }
Write-Host 'Remote HTTP services ready. Complete the AI-side connector registration.'
