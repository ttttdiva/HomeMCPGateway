# Remote HTTP MCP setup (Gemini / Muse / Claude)

This repository is sufficient. No other Gateway repository is required. ChatGPT uses its separate OpenAI Secure MCP Tunnel as before.

## エージェント向けのセットアップ

Windows 上のセットアップを任されたエージェントは、希望するサービスだけを選び、既存の接続を壊さずに次の順序で作業してください。

1. README 記載の Rust・Windows ビルド環境と Python 3.10+ を用意し、リポジトリで `scripts/setup_windows.ps1` を実行する。
2. 利用者が既存の DDNS / HTTPS 公開先を持っていれば、そのホストを使う。指定がなければ cloudflared を用意し、Quick Tunnel を使う。
3. `scripts/setup_remote_http.ps1` を実行して、必要な認証情報の生成、常駐タスク登録、疎通確認を行う。
4. Gemini 等の連携画面で、生成された接続先を登録する。本人のログイン・認可が必要なら、その画面を開いて操作を依頼する。
5. AI 側から実際に MCP ツールを呼び出し、Gateway の監査ログと照合する。未認証の HTTP 401 は正常な到達確認だが、接続完了とは区別する。

秘密情報を会話やコミットに含めない。[Rust 版](rust-migration.ja.md) でも既存のツール契約と権限を維持する。新しいツール制限や操作承認機構はない。

## 1. 公開経路の選択

設定の優先順位は、セットアップの明示引数 → プロセス環境変数 → リポジトリ直下の `.env`。
`HOME_MCP_PUBLIC_ORIGIN` があれば優先し、なければ `HOME_MCP_DDNS_HOST` を使う。どちらも未設定なら Quick Tunnel を使う。

### A. 固定の HTTPS / DDNS がある

```powershell
.\scripts\setup_remote_http.ps1 -Services gemini,muse,claude -DdnsHost mcp.example.com
# または -PublicOrigin https://mcp.example.com
```

指定した HTTPS origin は `.env` に保存される。既存の公開経路では以下の path を該当する loopback ポートへ転送する。パスは書き換えない。

| サービス | 公開パス | ローカル |
| --- | --- | --- |
| Muse | /muse-bearer/mcp と従来の /muse-mcp/<path-secret>/mcp | 127.0.0.1:8765 |
| Claude | /claude-mcp/<path-secret>/mcp | 127.0.0.1:8766 |
| Gemini | /gemini-mcp/ 以下の MCP・OAuth および対応する /.well-known/ discovery | 127.0.0.1:8767 |

正確な ingress の path 正規表現は `-PlanOnly` の出力に含まれる。DDNS は名前解決の設定なので、それだけで HTTPS 転送や証明書が作られるわけではない。既存の HTTPS reverse proxy / tunnel がない場合は、次の named tunnel または Quick Tunnel を利用する。

### B. 固定ホストで、このリポジトリだけの Cloudflare named tunnel を使う

cloudflared がインストール済みで、Cloudflare アカウントの管理対象ドメインを持つ場合：

```powershell
cloudflared tunnel login
cloudflared tunnel create home-mcp-gateway
# create の出力にある UUID と credentials JSON のパスを指定する
.\scripts\setup_remote_http.ps1 -Services gemini,muse,claude `
    -PublicOrigin https://mcp.example.com `
    -TunnelId <tunnel-uuid> -TunnelCredentialsFile <absolute-json-path> -CreateDnsRoute
```

このセットアップが ingress を生成・検証し、専用の named tunnel タスクを登録する。既に DNS ルートが存在する場合は `-CreateDnsRoute` を省く。既存の共有トンネルの設定を上書きする用途ではない。named tunnel にサービスを追加するときは維持したいサービスをすべて `-Services` に指定する。

### C. DDNS / 独自ドメインがない（Quick Tunnel）

```powershell
# cloudflared が未導入の場合のみ
winget install --id Cloudflare.cloudflared --exact
# 新しいシェルで実行。PATH にない場合は HOME_MCP_CLOUDFLARED_PATH を設定。
.\scripts\setup_remote_http.ps1 -Services gemini,muse,claude
```

`.env` の固定公開先が未設定なら、選択されたサービスごとに cloudflared が起動し、URL が発行される。Gemini の OAuth metadata / issuer / resource も、その URL から構築する。URL は各サービスの `connection.json` に出力される。

Quick Tunnel のホスト名は再起動で変化する。その場合は AI 側で新しい URL を登録し直す。安定した長期運用には A または B を推奨する。Quick Tunnel は SSE 非対応だが Gateway の HTTP アダプターは JSON 応答を使用する。

## 2. コネクター登録

| サービス | 接続情報 |
| --- | --- |
| Gemini | `.local/gemini-mcp/connection.json` の url |
| Muse | `.local/muse-grok-native/mcp/secrets/connector.txt`（Bearer-only） |
| Claude | `.local/claude-code-mcp/secrets/connector.txt`（従来の private path + Bearer） |

Gemini は `https://gemini.google.com/customize/connectors` を開き、カスタム接続に MCP URL を入力する。「その他の設定」のリダイレクト URI をコピーする。実機で成功した手動クライアント方式を使用できる。

```powershell
.\.venv\Scripts\python.exe scripts/register_gemini_oauth_client.py --callback "<Geminiの画面からコピーしたURI>"
```

出力の Client ID を同じ画面に設定し、Client secret は空欄のまま（public client + PKCE）。同じ callback の再登録は同じ ID を返す。DCR にも対応する。

Google 側で同意した後、Gateway の承認画面に `.local/gemini-mcp/secrets/approval.secret` の値を本人が入力する。アプリ名を保存し、Task モードで `@Home MCP Gateway` を指定して疎通確認する。セッション期限切れの場合は新しい認証フローを開始する。

Muse は生成された Bearer-only URL とトークンをカスタムコネクターに設定する。Claude は従来方式で設定する。Claude Duet でも同じカスタムコネクターを選択して直接 Gateway のツールを利用できる。別のアプリケーションやリポジトリは不要。各サービスの UI にある操作確認はサービス自身の仕様に従う。

## 3. 状態確認・再起動

```powershell
.\.venv\Scripts\python.exe scripts/probe_remote_http.py --services gemini muse claude
Get-ScheduledTask -TaskName '80_HomeMCPGateway*'
# 固定 origin を変更した場合は該当タスクを再起動して再接続
```

`-PlanOnly` は現在の経路と必要なルーティングの表示だけを行う。`-LocalOnly` は外部 HTTPS の確認を省略する。起動済みタスクはセットアップ時に再起動しないため、公開先を変更した場合は該当タスクを明示的に再起動する。

## English quick start

Run `scripts/setup_remote_http.ps1 -Services gemini,muse,claude` after Python setup. With no public origin configured, install cloudflared to obtain Quick Tunnel URLs automatically. For a persistent HTTPS origin use `-PublicOrigin https://mcp.example.com` or `-DdnsHost mcp.example.com` and provide the ingress routes listed by `-PlanOnly`. For a dedicated locally managed named tunnel, supply `-TunnelId`, `-TunnelCredentialsFile`, and optionally `-CreateDnsRoute` after provisioning it with cloudflared. No separate infrastructure repository is needed. See the commands and connection-file locations above. For Gemini, copy the actual redirect URI from its connector dialog and use the manual-client helper; keep the client-secret field empty, complete owner approval, and save the connector. Quick Tunnel URLs rotate on restart; use a stable HTTPS origin for persistent account linking.

References:
- https://developers.cloudflare.com/tunnel/get-started/quick-tunnels/
- https://developers.cloudflare.com/tunnel/features/locally-managed-tunnels/configuration-file/
- https://developers.google.com/connected-apps/mcp/oauth
