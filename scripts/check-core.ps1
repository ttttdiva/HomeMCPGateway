# Standard local verification entry point (PowerShell 7).
[CmdletBinding()]
param([switch]$Plan, [switch]$Full, [string]$Only = '')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$scopes = @('rust','python','node','lean','protocol')
$selected = if ($Only) { $Only.Split(',') } else { $scopes }
foreach ($scope in $selected) {
    if ($scope -notin $scopes) { throw "Unknown scope: $scope" }
}
if ($Only -and 'protocol' -in $selected -and !$Full) { throw 'Protocol comparisons require -Full.' }
$Python = $env:LOCAL_CHECK_PYTHON
if (!$Python) {
    foreach ($candidate in @('.venv/Scripts/python.exe','venv/Scripts/python.exe','.runtime/venv/Scripts/python.exe')) {
        $path = Join-Path $root $candidate
        if (Test-Path -LiteralPath $path -PathType Leaf) { $Python = $path; break }
    }
}
if (!$Python -and $env:VIRTUAL_ENV) { $Python = Join-Path $env:VIRTUAL_ENV 'Scripts/python.exe' }
if (!$Python) { $Python = 'python' }
$Scratch = Join-Path (Join-Path $root '.local/tmp') ('local-check-' + [guid]::NewGuid().ToString('N'))

$oldEnv = @{}
foreach ($key in @('TEMP','TMP','TMPDIR','PYTHONDONTWRITEBYTECODE','PATH','COVERAGE_FILE','PYTEST_DEBUG_TEMPROOT','PYTHONUTF8','HOME_MCP_TOOL_LOG_DIR')) {
    $oldEnv[$key] = [Environment]::GetEnvironmentVariable($key,'Process')
}
function Write-LocalCheckEvent([string]$State,[string]$Directory,[string]$Program,[string[]]$Arguments) {
    if (!$env:LOCAL_CHECK_EVENT_FILE) { return }
    if ($State -eq 'start') {
        [Console]::Out.WriteLine('[LOCAL_CHECK_STEP_START]')
        [Console]::Error.WriteLine('[LOCAL_CHECK_STEP_START]')
    }
    $name=[IO.Path]::GetFileName($Program)
    $argsText=($Arguments | Select-Object -First 7) -join ' '
    if ($Arguments.Count -gt 7) { $argsText+=" ... ($($Arguments.Count) args)" }
    $label="[$Directory] $name $argsText"
    if ($label.Length -gt 250) { $label=$label.Substring(0,247)+'...' }
    $event=@{state=$State;label=$label;utc=[DateTime]::UtcNow.ToString('o')} | ConvertTo-Json -Compress
    [IO.File]::AppendAllText($env:LOCAL_CHECK_EVENT_FILE,$event+[Environment]::NewLine,[Text.UTF8Encoding]::new($false))
}

function Step([string]$Directory, [string]$Program, [string[]]$Arguments) {
    $cwd = Join-Path $root $Directory
    Write-Host "[$Directory] $Program $($Arguments -join ' ')"
    if ($Plan) { return }
    Write-LocalCheckEvent 'start' $Directory $Program $Arguments
    if (!(Test-Path -LiteralPath $cwd -PathType Container)) { throw "Check directory missing: $cwd" }
    Push-Location -LiteralPath $cwd
    try {
        & $Program @Arguments
        if ($LASTEXITCODE -ne 0) { throw "$Program failed (exit $LASTEXITCODE) in $cwd" }
        Write-LocalCheckEvent 'pass' $Directory $Program $Arguments
    } catch {
        Write-LocalCheckEvent 'fail' $Directory $Program $Arguments
        throw
    } finally { Pop-Location }
}
function Npm([string]$Directory,[string[]]$Arguments) { Step $Directory 'npm.cmd' $Arguments }
function Pytest([string]$Directory,[string[]]$Arguments) {
    Step $Directory $Python (@('-B','-m','pytest','-q','-p','no:cacheprovider') + $Arguments)
}
function NodeTests([string]$Directory,[string]$Pattern) {
    $dir = Join-Path $root $Directory
    $paths = @(Get-ChildItem -LiteralPath $dir -File -Filter $Pattern | Sort-Object Name | ForEach-Object { $_.FullName })
    if (!$paths.Count) { throw "No tests match $Directory/$Pattern" }
    Step '.' 'node' (@('--test') + $paths)
}
try {
    if (!$Plan) {
        New-Item -ItemType Directory -Path $Scratch -Force | Out-Null
        $env:TEMP=$Scratch; $env:TMP=$Scratch; $env:TMPDIR=$Scratch
        $env:PYTEST_DEBUG_TEMPROOT=$Scratch
        $env:PYTHONUTF8='1'
        $env:HOME_MCP_TOOL_LOG_DIR=Join-Path $Scratch 'tool-logs'
        $env:PYTHONDONTWRITEBYTECODE='1'
        $env:COVERAGE_FILE=Join-Path $Scratch '.coverage'
        if ([IO.Path]::IsPathRooted($Python)) {
            if (!(Test-Path -LiteralPath $Python -PathType Leaf)) { throw "Validation Python missing: $Python" }
            $env:PATH="$(Split-Path -Parent $Python);$env:PATH"
        }
    }
    if ('lean' -in $selected) { Step '.' 'pwsh' @('-NoProfile','-File','scripts/check-lean.ps1') }
    if ('rust' -in $selected) {
        Step '.' 'cargo' @('fmt','--all','--check')
        Step '.' 'cargo' @('clippy','--workspace','--all-targets','--locked','--','-D','warnings')
        Step '.' 'cargo' @('test','--workspace','--locked')
    }
    if ('python' -in $selected) {
        Step '.' $Python @('-B','scripts/export_contract.py')
        Step '.' $Python @('-B','scripts/check_windows_null_redirects.py')
        Pytest '.' @()
    }
    if ('node' -in $selected) { NodeTests 'tests' '*.test.mjs' }
    if ($Full -and 'rust' -in $selected) {
        Step '.' 'cargo' @('deny','check','advisories','bans','sources')
    }
    if ($Full -and ('rust' -in $selected -or 'protocol' -in $selected)) {
        Step '.' 'cargo' @('build','--workspace','--release','--locked')
    }
    if ($Full -and 'protocol' -in $selected) {
        $exe = Join-Path $root 'target/release/home-mcp-gateway.exe'
        foreach ($verify in @('verify_migration','verify_http_migration','verify_gemini_migration')) {
            Step '.' $Python @('-B',"tests/$verify.py",'--exe',$exe)
        }
    }
    if ($Plan) { Write-Host 'PLAN ONLY (no verification performed).' }
    else { Write-Host 'Local verification commands completed for selected scope. Inspect test skip counts; unexecuted platform/device checks are not certified.' }
} finally {
    foreach ($key in $oldEnv.Keys) { [Environment]::SetEnvironmentVariable($key,$oldEnv[$key],'Process') }
    if (!$Plan -and (Test-Path -LiteralPath $Scratch)) {
        Remove-Item -LiteralPath $Scratch -Recurse -Force

    }
}
