# Standard local verification entry point (PowerShell 7).
[CmdletBinding()]
param([switch]$Plan, [switch]$Full)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$Python = $env:LOCAL_CHECK_PYTHON
if (!$Python) {
    foreach ($candidate in @('.venv/Scripts/python.exe','venv/Scripts/python.exe','.runtime/venv/Scripts/python.exe')) {
        $path = Join-Path $root $candidate
        if (Test-Path -LiteralPath $path -PathType Leaf) { $Python = $path; break }
    }
}
if (!$Python -and $env:VIRTUAL_ENV) { $Python = Join-Path $env:VIRTUAL_ENV 'Scripts/python.exe' }
if (!$Python) { $Python = 'python' }
$Scratch = Join-Path ([IO.Path]::GetTempPath()) ('local-check-' + [guid]::NewGuid().ToString('N'))

$oldEnv = @{}
foreach ($key in @('TEMP','TMP','TMPDIR','PYTHONDONTWRITEBYTECODE','PATH','COVERAGE_FILE','PYTEST_DEBUG_TEMPROOT')) {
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
        $env:PYTHONDONTWRITEBYTECODE='1'
        $env:COVERAGE_FILE=Join-Path $Scratch '.coverage'
        if ([IO.Path]::IsPathRooted($Python)) {
            if (!(Test-Path -LiteralPath $Python -PathType Leaf)) { throw "Validation Python missing: $Python" }
            $env:PATH="$(Split-Path -Parent $Python);$env:PATH"
        }
    }
Step '.' 'pwsh' @('-NoProfile','-File','scripts/check-lean.ps1')
Step '.' $Python @('-B','scripts/check_windows_null_redirects.py')
Pytest '.' @()
NodeTests 'tests' '*.test.mjs'
    if ($Plan) { Write-Host 'PLAN ONLY (no verification performed).' }
    else { Write-Host 'Local verification commands completed for selected scope. Inspect test skip counts; unexecuted platform/device checks are not certified.' }
} finally {
    foreach ($key in $oldEnv.Keys) { [Environment]::SetEnvironmentVariable($key,$oldEnv[$key],'Process') }
    if (!$Plan -and (Test-Path -LiteralPath $Scratch)) {
        Remove-Item -LiteralPath $Scratch -Recurse -Force

    }
}
