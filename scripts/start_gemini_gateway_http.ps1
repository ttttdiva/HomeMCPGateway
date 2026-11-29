param([int]$Port = 8767, [string]$StateRoot)
$ErrorActionPreference = 'Stop'
$Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
if (-not $StateRoot) { $StateRoot = Join-Path $Root '.local\gemini-mcp' }
if (-not [IO.Path]::IsPathRooted($StateRoot) -or $Port -ne 8767) { throw 'Invalid Gemini MCP state or port.' }
$Python = Join-Path $Root '.venv\Scripts\python.exe'
$Entry = Join-Path $PSScriptRoot 'gateway_gemini_http.py'
foreach ($p in @($Python,$Entry,(Join-Path $StateRoot 'secrets\approval.secret'))) {
    if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw 'Gemini MCP startup prerequisite missing.' }
}
Set-Location -LiteralPath $Root
. (Join-Path $PSScriptRoot 'http_gateway_console.ps1')
Invoke-HomeMcpHttpConsole -Label 'Gemini MCP' -Port $Port -Python $Python -Entry $Entry -ServerArguments @('--state-root',$StateRoot,'--port',"$Port") -Log (Join-Path $StateRoot 'gemini-server.log')
