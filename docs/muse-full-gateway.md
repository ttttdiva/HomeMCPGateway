# Muse — Home MCP Gateway

```powershell
.\scripts\setup_remote_http.ps1 -Services muse
```

[共通のリモートHTTPセットアップ](remote-http-setup.ja.md) は既存 HTTPS / DDNS、専用 named tunnel、Quick Tunnel に対応します。別リポジトリは不要です。

Muse は `127.0.0.1:8765` の Streamable HTTP MCP を利用し、共通 Gateway のツールをすべて公開します。初回セットアップ時に `.local/muse-grok-native/mcp/secrets/` に `path.secret` と `token.secret` が生成され、`connector.txt` に登録情報が書かれます。

新規接続には `/muse-bearer/mcp` と Bearer token のみを利用してください。Muse の Credential proxy が秘密パスとの二重資格情報を拒否することがあるためです。従来の `/muse-mcp/<path-secret>/mcp` も維持しています。接続手順・403の切り分けは [Museコネクター設定](muse-connector-setup.ja.md) を参照してください。

```powershell
.\.venv\Scripts\python.exe scripts/probe_remote_http.py --services muse
Get-ScheduledTask -TaskName '80_HomeMCPGateway - Muse'
```

固定公開先を使う場合は再起動後も URL を維持します。Quick Tunnel の URL は再起動時に変化するので、コネクターを再登録してください。監査ログは `.local/muse-grok-native/mcp/muse-full-gateway-audit.jsonl` です。
