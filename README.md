[日本語](README.md) | [English](README.en.md) | [简体中文](README.zh-CN.md)

# Home MCP Gateway

**クラウドの AI（ChatGPT / Claude Code・claude.ai / Muse / Gemini）から、Windows ワークスペースを MCP ツールとして操作するためのトンネル MCP サーバーです。**（自宅の PC を操作する用途にも使えます）

PC 側では同じ Gateway（93 ツール）を動かし、各 AI サービスにはそれぞれのコネクタ（プラグイン）として登録します。受信ポートを開ける必要はありません。

```text
ChatGPT        ── OpenAI Secure MCP Tunnel ──┐
Claude Code ─┐                               ├─> Home MCP Gateway ─> Windows
claude.ai   ─┴─ HTTPS (Cloudflare Tunnel 等) ─┤   (ファイル / コマンド / ブラウザ /
Muse           ── HTTPS (Cloudflare Tunnel 等) ─┘    デスクトップ / Git / Android ...)
```

> **警告:** Gateway は実行中の Windows ユーザーと同じ権限で、ファイル・プロセス・ネットワーク・デスクトップを**無制限に**操作できます。自分だけが使うプライベートな接続に限定し、URL やトークンは絶対に共有しないでください。

## できること

チャットで頼むだけで、AI が Gateway を動かしている Windows 上で次のような作業をします。

| 分類 | 例 |
| --- | --- |
| ファイル | 読み書き、検索、コピー・移動・削除、ハッシュ |
| コマンド・プロセス | PowerShell / shell / Python の実行、プロセスの起動・監視・終了 |
| 長時間ジョブ | Codex などの CLI エージェントをバックグラウンドで走らせて進捗確認・指示追加 |
| 開発 | Git の状態確認、worktree 作成・差分・後片付け |
| ブラウザ | Playwright 操作、ログイン済み Edge へのアタッチ（[ガイド](docs/browser-edge-attach.ja.md)） |
| デスクトップ | スクリーンショット、画面観測とクリック・入力などの Computer Use（[詳細](docs/computer-use.ja.md)） |
| ネットワーク | HTTP リクエスト、ダウンロード、ポート / HTTP の起動待ち |
| X 投稿 | 認証不要の公開ポスト・長文・記事・スレッド・画像・動画/GIF URL の取得（[詳細](docs/x-post-fetch.ja.md)） |
| Android | ADB 経由のタップ、入力、スクリーンショット、アプリ管理 |

## 共通の準備

Windows と Python 3.10 以上が必要です。

```powershell
git clone https://github.com/ttttdiva/HomeMCPGateway
Set-Location HomeMCPGateway
.\scripts\setup_windows.ps1
```

あとは使いたい AI サービスの分だけ、以下を設定します。どれも常駐タスクとして自動起動します。

## ChatGPT

OpenAI の Secure MCP Tunnel を使います（Developer mode が使えるワークスペースが必要）。

1. [tunnel-client](https://github.com/openai/tunnel-client/releases/latest) の Windows 用**完全版 ZIP** を展開し、リポジトリ内に置くか `.env` の `TUNNEL_CLIENT_PATH` で指定します。
2. [OpenAI の Tunnels 設定](https://platform.openai.com/settings/organization/tunnels)で Tunnel を作り ChatGPT ワークスペースに関連付け、[API keys](https://platform.openai.com/settings/organization/api-keys) で **Tunnels: Read / Use** だけの Restricted key を作ります。
3. `.env` を作成します。

   ```powershell
   Copy-Item .env.example .env   # CONTROL_PLANE_TUNNEL_ID と CONTROL_PLANE_API_KEY を記入
   .\scripts\install_autostart.ps1   # タスク「80_HomeMCPGateway - ChatGPT」を登録・起動
   ```

4. ChatGPT の Developer mode でアプリを作成し、接続方式 **Tunnel**、認証 **No authentication** を選びます。API key は ChatGPT に入力しません。

手動で一度だけ接続するなら `.\scripts\connect_tunnel.ps1`、再起動は `Restart-Gateway.bat` です。

## Gemini / Muse / Claude Code（クラウド）

他のリポジトリは不要です。希望するサービスだけを指定します。

```powershell
.\scripts\setup_remote_http.ps1 -Services gemini,muse,claude
```

既存の DDNS / HTTPS 公開先があれば `-DdnsHost mcp.example.com` または `-PublicOrigin https://mcp.example.com` で指定します。未設定なら cloudflared Quick Tunnel の URL を自動発行します（再起動で変化）。固定ホストの専用 named tunnel も設定できます。認証情報の生成・タスク登録・疎通確認まで共通化しています。

**AI エージェントによる導入は [共通セットアップガイド](docs/remote-http-setup.ja.md) に従ってください。**

Gemini の手動 OAuth クライアント登録は専用スクリプトで行えます。詳細: [Gemini Tasks](docs/gemini-tasks-mcp.ja.md)、[Claude](docs/claude-code-remote-mcp.md)、[Muse](docs/muse-full-gateway.md)。

## 常駐タスク

| タスク名 | 接続先 | ローカル |
| --- | --- | --- |
| `80_HomeMCPGateway - ChatGPT` | ChatGPT | tunnel-client |
| `80_HomeMCPGateway - Claude Code` | Claude Code / claude.ai | `127.0.0.1:8766` |
| `80_HomeMCPGateway - Muse` | Muse | `127.0.0.1:8765` |
| `80_HomeMCPGateway - Gemini` | Gemini Tasks | `127.0.0.1:8767` |

コードや `.env` を変えたら該当タスクを `Stop-ScheduledTask` → `Start-ScheduledTask` で再起動し、AI 側でツール一覧を更新（Refresh）してください。

## AoiTalk 連携（任意）

AoiTalk を使っている場合のみ、専用 MCP（35 ツール）を別の Tunnel で公開できます（`connect_tunnel.ps1 -Target aoitalk`）。汎用 Gateway には含まれません。詳細は [AoiTalk 専用 MCP](docs/aoitalk-plugin.md)。

## その他のドキュメント

- [Codex 起動と WindowsApps の扱い](docs/codex-app-server.md) — Gateway から起動する Codex はフルアクセス・環境変数全継承で動きます
- [長時間ジョブの dispatcher / supervisor](docs/work-dispatcher.md)、[resource queue](docs/resource-queue.md)
- [Muse Workspace MCP](docs/muse-workspace-mcp.md) — 登録した worktree だけを Muse に見せる別サーバー

## トラブルシューティング

- **ツールが表示されない / 古い:** タスクが動いているか確認し、AI 側のコネクタでツール一覧を Refresh します。
- **Museで403が発生:** Gatewayの認証失敗は401です。`403 credential_ambiguity`（Muse側）やCloudflare `Error 1010`（User-Agentなど）を[診断ガイド](docs/muse-connector-setup.ja.md#401--403-の切り分け)で区別し、トークンを再入力する前にレスポンスの返却元を確認してください。
- **ChatGPT で `ready` にならない:** Tunnel ID、Restricted key の権限（Tunnels Read / Use）、Tunnel とワークスペースの関連付けを確認します。
- **秘密情報を貼ってしまった:** 該当のキー / トークンをすぐ再発行し、会話やログから削除してください。

## テスト

```powershell
.\.venv\Scripts\python.exe -m pip install -e ".[dev]"
.\.venv\Scripts\python.exe -m pytest -q
```
