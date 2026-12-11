# Lean 4 verification gate. PowerShell 7; independent of production services.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$specRoot = Join-Path $root 'specs'
$toolchain = (Get-Content -LiteralPath (Join-Path $specRoot 'lean-toolchain') -Raw).Trim()
if ($toolchain -cnotmatch '^leanprover/lean4:v[0-9]+\.[0-9]+\.[0-9]+$') {
    throw "Expected an exact stable Lean release in specs/lean-toolchain: $toolchain"
}
# Local modules only. Lake globs build all of FormalSpecs, including unimported modules.
$rootModule = Join-Path $specRoot 'FormalSpecs.lean'
if (!(Test-Path -LiteralPath $rootModule -PathType Leaf)) { throw 'Missing FormalSpecs.lean' }
$files = @(Get-ChildItem -LiteralPath $specRoot -File -Filter '*.lean')
$moduleDir = Join-Path $specRoot 'FormalSpecs'
if (Test-Path -LiteralPath $moduleDir -PathType Container) {
    $files += @(Get-ChildItem -LiteralPath $moduleDir -File -Recurse -Filter '*.lean')
}
# Reject files outside the checked namespace instead of silently overlooking them.
$otherDirs = @(Get-ChildItem -LiteralPath $specRoot -Directory -Force | Where-Object { $_.Name -notin @('FormalSpecs','.lake') })
foreach ($dir in $otherDirs) {
    if (Get-ChildItem -LiteralPath $dir.FullName -Recurse -File -Filter '*.lean' | Select-Object -First 1) {
        throw "Lean modules must be in specs/FormalSpecs: $($dir.FullName)"
    }
}
foreach ($file in $files) {
    if ($file.DirectoryName -eq $specRoot -and $file.Name -ne 'FormalSpecs.lean') {
        throw "Lean modules must be in specs/FormalSpecs: $($file.FullName)"
    }
    $source = Get-Content -LiteralPath $file.FullName -Raw
    # Deliberately conservative source guard (also checks comments and strings).
    # The kernel build and strict compiler options are the actual proof check.
    if ($source -cmatch '\b(?:sorry|admit|sorryAx|axiom|unsafe|native_decide|ofReduceBool|implemented_by)\b|set_option\s+(?:warningAsError\s+false|debug\.skipKernelTC\s+true)') {
        throw "Proof bypass marker in $($file.FullName): $($Matches[0])"
    }
}
$oldElanHome = $env:ELAN_HOME
try {
    # Explicit override, ordinary Elan install, then the shared repo-owned cache.
    $elan = $null
    if ($env:LOCAL_CHECK_ELAN_HOME) {
        $env:ELAN_HOME = $env:LOCAL_CHECK_ELAN_HOME
        $elan = Join-Path $env:ELAN_HOME 'bin/elan.exe'
        if (!(Test-Path -LiteralPath $elan -PathType Leaf)) { throw "Elan missing: $elan" }
    } elseif ($env:ELAN_HOME) {
        $elan = Join-Path $env:ELAN_HOME 'bin/elan.exe'
        if (!(Test-Path -LiteralPath $elan -PathType Leaf)) { throw "Elan missing: $elan" }
    } else {
        $cmd = Get-Command elan -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($cmd) { $elan = $cmd.Source }
        elseif (Test-Path -LiteralPath (Join-Path $HOME '.elan/bin/elan.exe') -PathType Leaf) {
            $elan = Join-Path $HOME '.elan/bin/elan.exe'
        } else {
            # Locate the template checkout from a sibling repository or nested worktree.
            $parent = Get-Item -LiteralPath $root
            while ($parent) {
                $candidate = Join-Path $parent.FullName '00_Tool_Template/.local/cache/lean-elan'
                if (Test-Path -LiteralPath (Join-Path $candidate 'bin/elan.exe') -PathType Leaf) {
                    $env:ELAN_HOME = $candidate
                    $elan = Join-Path $candidate 'bin/elan.exe'
                    break
                }
                $parent = $parent.Parent
            }
        }
    }
    if (!$elan) { throw 'Lean Elan is missing. See specs/README.md for explicit setup.' }
    Push-Location -LiteralPath $specRoot
    try {
        # Do not implicitly install dependencies during the normal verification entry point.
        $installed = & $elan toolchain list
        if ($LASTEXITCODE -ne 0) { throw 'Cannot list Lean toolchains' }
        if (!(($installed -join "`n") -cmatch ('(?m)^' + [regex]::Escape($toolchain) + '(?:\s|$)'))) {
            throw "Required Lean toolchain missing: $toolchain. Install it explicitly with elan toolchain install."
        }
        & $elan run $toolchain lean --version
        if ($LASTEXITCODE -ne 0) { throw 'Lean version check failed' }
        & $elan run $toolchain lake build FormalSpecs
        if ($LASTEXITCODE -ne 0) { throw 'Lean formal specification build failed' }
        Write-Host 'Lean formal specification check passed (model only).'
    } finally { Pop-Location }
} finally {
    $env:ELAN_HOME = $oldElanHome
}
