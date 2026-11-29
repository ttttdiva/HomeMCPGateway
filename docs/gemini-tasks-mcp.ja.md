# Gemini Tasks — Home MCP Gateway

[共通セットアップと Gemini の登録手順](remote-http-setup.ja.md) を参照してください。

```powershell
.\scripts\setup_remote_http.ps1 -Services gemini
```

Gemini の MCP URL は `.local/gemini-mcp/connection.json` に出力されます。固定公開先を使う場合は `-PublicOrigin https://mcp.example.com` または `-DdnsHost mcp.example.com` を指定します。

カスタムアプリの「その他の設定」からリダイレクト URI をコピーし、次を実行してください。

```powershell
.\.venv\Scripts\python.exe scripts/register_gemini_oauth_client.py --callback "<GeminiのリダイレクトURI>"
```

表示された Client ID を設定し、Client secret は空欄（PKCE）。Google側の同意の後に、Gateway の承認画面で `.local/gemini-mcp/secrets/approval.secret` を入力し、登録を完了します。Task モードでコネクターを選択すれば、従来の Gateway ツールを利用できます。

OAuth はGoogleのscopeとブラウザーのコールバック遷移に対応済みです。接続前の疎通確認は `scripts/probe_remote_http.py --services gemini`。接続後はAI側から実際のツール呼び出しを確認してください。
