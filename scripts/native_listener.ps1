# 正規配布ディレクトリ内かつ内容ハッシュの一致するプロセスだけを自分の待受と認める。
function Test-NativeGatewayListener($Process, [string]$Root, [string]$Mode, [int]$Port) {
    if (!$Process -or $Process.Name -ne 'home-mcp-gateway.exe' -or !$Process.ExecutablePath) { return $false }
    $binary = [string]$Process.ExecutablePath
    $directory = Split-Path -Parent $binary
    $hash = Split-Path -Leaf $directory
    if ((Split-Path -Parent $directory) -ne (Join-Path $Root '.runtime\native') -or $hash -notmatch '^[0-9a-f]{64}$') { return $false }
    if ($Process.CommandLine -notmatch ('\s' + $Mode + '\s') -or
        $Process.CommandLine -notmatch ('\s--port\s+' + $Port + '(?:\s|$)')) { return $false }
    return (Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash -eq $hash
}
