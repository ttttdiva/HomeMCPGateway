[日本語](README.md) | [English](README.en.md) | [简体中文](README.zh-CN.md)

# Home MCP Gateway

**クラウドの AI（ChatGPT / Claude Duet・Claude Code・claude.ai / Muse / Gemini）から、Windows ワークスペースを MCP ツールとして操作するためのトンネル MCP サーバーです。**（自宅の PC を操作する用途にも使えます）

PC 側では同じ Gateway（96 ツール）を動かし、各 AI サービスにはそれぞれのコネクタ（プラグイン）として登録します。受信ポートを開ける必要はありません。

```text
ChatGPT        ── OpenAI Secure MCP Tunnel ──┐
Claude Duet ─┐
Claude Code ─┤                               ├─> Home MCP Gateway ─> Windows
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

通常運用は Rust（rmcp・Axum・Tokio）です。[移行手順と切戻し](docs/rust-migration.ja.md) を参照してください。Windows、rustup（Rust 1.100.1）、MSVC ビルドツール、CMake、PowerShell 7、Python 3.10 以上が必要です。Python はブラウザー・画面操作・永続ジョブ等の専用ワーカーに使用します。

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

## Gemini / Muse / Claude Duet / Claude Code（クラウド）

Claude Duet では Claude のカスタムコネクターを登録して直接 Gateway を呼び出せます。AoiTalk などの別アプリケーションは不要です。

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
| `80_HomeMCPGateway - Claude Code` | Claude Duet / Claude Code / claude.ai | `127.0.0.1:8766` |
| `80_HomeMCPGateway - Muse` | Muse | `127.0.0.1:8765` |
| `80_HomeMCPGateway - Gemini` | Gemini Tasks | `127.0.0.1:8767` |

コードや `.env` を変えたら該当タスクを `Stop-ScheduledTask` → `Start-ScheduledTask` で再起動し、AI 側でツール一覧を更新（Refresh）してください。

## その他のドキュメント

- [Codex 起動と WindowsApps の扱い](docs/codex-app-server.md) — Gateway から起動する Codex はフルアクセス・環境変数全継承で動きます
- [Muse Workspace MCP](docs/muse-workspace-mcp.md) — 登録した worktree だけを Muse に見せる別サーバー

## トラブルシューティング

- **ツールが表示されない / 古い:** タスクが動いているか確認し、AI 側のコネクタでツール一覧を Refresh します。
- **Museで403が発生:** Gatewayの認証失敗は401です。`403 credential_ambiguity`（Muse側）やCloudflare `Error 1010`（User-Agentなど）を[診断ガイド](docs/muse-connector-setup.ja.md#401--403-の切り分け)で区別し、トークンを再入力する前にレスポンスの返却元を確認してください。
- **ChatGPT で `ready` にならない:** Tunnel ID、Restricted key の権限（Tunnels Read / Use）、Tunnel とワークスペースの関連付けを確認します。
- **秘密情報を貼ってしまった:** 該当のキー / トークンをすぐ再発行し、会話やログから削除してください。

## 長時間ジョブの再照会と停止

- 接続が切れた後は、同じ `job_id` で `job_status`、`job_wait`、`job_tail` を呼び出せます。`job_wait` が `timed_out: true` を返したら、同じ ID で再度待機できます。`exited` の終了コードは `exit_code` で確認できます。`lost` で終了コードを回収できなかった場合は `null` です。
- 通常のコマンドジョブは、ワーカーが起動前の確認で停止要求を取得すると `stopped` になり、`pid` と `exit_code` は `null` のままです。起動後に停止を要求すると、ワーカーは実際の終了コードを保存します。停止処理で検出した子孫の終了が確認できるまで `stopping` を返し、`stop_result.remaining_pids` に未確認の PID を表示します。`job_stop` を再度呼ぶと、作成時刻を照合できるプロセスの停止を再試行できます。
- `job_tail` の `max_bytes` は標準出力・標準エラーそれぞれの上限です。`0` で読み取り開始時点の全体を取得します。
- 通常のコマンドジョブでは、同じ冪等キーと同じ内容で `job_start` を繰り返すと、起動時の WindowsApps ポリシー検査に先立って既存の予約を照会します。Codex app-server の `job_start` は、予約の照会時にも app-server の有効化と既存の実行ファイルが必要です。予約済みの `job_id` が分かる場合は `job_status` で照会できます。

## テスト

```powershell
.\.venv\Scripts\python.exe -m pip install -e ".[dev]"
pwsh -NoProfile -File scripts/check.ps1 -Full
```

## fastsh 統合（Windows 高速コマンド実行）

`fastsh.exe` がインストールされている場合、Home MCP Gateway は常駐 `fastsh mcp` プロセスを内部で保持し、以下のツールを提供します。

- `fastsh_run`: 50以上の Rust 製内蔵コマンド（`rg`, `fd`, `awk`, `jq`, `sed`, `diff`, `outline`, `slice`, `fetch` 等）・64MB RAM キャッシュ・150ms 孤立パイプ自動クローズ付きで単一コマンドを実行
- `fastsh_run_batch`: 独立コマンドの並列実行および `id`/`after` による DAG 依存実行（既定 8,800B 出力予算・`smart_digest`・`%TEMP%` スピル対応）
- `fastsh_session`: 長時間実行プロセスや REPL セッションの `start`/`read`/`write`/`kill` 管理（`wait_for` 正規表現 / `port:<N>` 待機対応）

独立した呼び出しとセッションの待機は、同じ常駐プロセス内で並行処理されます。応答を受け取れなかった操作は、送信先で完了している可能性があるため自動で再実行しません。プロセスが異常終了した場合は次の呼び出しで起動し、失われたセッションは必要に応じて作り直してください。

`search_text` は構造化出力を得るため既存の ripgrep を使用し、`run_command` と `run_powershell` はそれぞれのシェルで動きます。fastsh の組み込み検索、集計、並列バッチを使う場合は上記のツールを選択してください。

通常版の `git_status` は Tokio で複数の Git 照会を並行実行します。

環境変数:
- `HOME_MCP_FASTSH_ENABLED`（既定: `1`、`0` で無効化）
- `HOME_MCP_FASTSH_PATH`（任意: `fastsh.exe` の明示パス。未指定時は `PATH` または `%LOCALAPPDATA%\fastsh\fastsh.exe` を自動検出）
