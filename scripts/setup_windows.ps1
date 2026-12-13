[CmdletBinding()]
param([switch]$RunTests)
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)
$Python = Join-Path (Get-Location) ".venv\Scripts\python.exe"
if (-not (Test-Path -LiteralPath $Python -PathType Leaf)) {
    if (Get-Command py -ErrorAction SilentlyContinue) {
        & py -3 -m venv .venv
    } elseif (Get-Command python -ErrorAction SilentlyContinue) {
        & python -m venv .venv
    } else {
        throw "Python 3.10+ was not found. Install Python and run this script again."
    }
    if ($LASTEXITCODE -ne 0) { throw "Virtual environment creation failed." }
}
& $Python -m pip install --upgrade pip
if ($LASTEXITCODE -ne 0) { throw "pip upgrade failed." }
$Package = '.'
if ($RunTests) { $Package = '.[dev]' }
& $Python -m pip install -e $Package
if ($LASTEXITCODE -ne 0) { throw "Dependency installation failed." }
& $Python -c "import mcp, uvicorn, httpx, dotenv; from home_mcp_gateway.server import mcp as gateway; print('Gateway dependencies and tool registry: OK')"
if ($LASTEXITCODE -ne 0) { throw "Gateway import check failed." }
& cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw "Rust release build failed." }
if ($RunTests) {
    & $Python -m pytest -q --basetemp .local/tmp/setup-windows-pytest
    if ($LASTEXITCODE -ne 0) { throw "Gateway tests failed (exit $LASTEXITCODE)." }
}
& $Python -B scripts/native_runtime.py rust
if ($LASTEXITCODE -ne 0) { throw "Rust runtime activation failed." }
Write-Host ""
Write-Host "Setup complete."
Write-Host "MCP command: `"$Python`" `"$PSScriptRoot\gateway_stdio.py`""
