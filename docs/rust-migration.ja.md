# Rust 版 Gateway の運用

## 起動経路

通常版は Rust 2024 のワークスペースでビルドする。公開契約と引数検証は
[crates/core](../crates/core/src/lib.rs)、I/O とツール実行は
[apps/server](../apps/server/src/main.rs) が担当する。公式 SDK の rmcp が
stdio と Streamable HTTP を処理する。HTTP は Axum と Tokio で動く。
新しい常駐ポートは使わない。

| 利用先 | 実行モード | 接続・認証 |
| --- | --- | --- |
| ChatGPT | stdio | 既存 tunnel-client と監視スクリプト。専用キーは子プロセスの起動前に除外 |
| Claude Duet / Claude Code / claude.ai | http | 127.0.0.1 の 8766。専用秘密パスと Bearer |
| Muse | http | 127.0.0.1 の 8765。秘密パスと Bearer、または従来どおり固定パスと Bearer |
| Gemini | gemini | 127.0.0.1 の 8767。既存の OAuth と SQLite。承認用秘密ファイルは所有者 ACL を確認 |

ローカルの限定プロファイル、Jev 専用サーバー、Muse Workspace は別の入口を維持する。
限定プロファイルを通常版 exe に渡すと起動を拒否する。固定 HTTPS と Quick Tunnel の
選択、タスクとトンネルの再起動監視は既存のスクリプトを使う。

## 実行の分担

- Rust が環境変数、ファイル、検索、ハッシュ、一括読取、コマンド・プロセス、
  Git、fastsh、ADB、HTTP、X、待機、ジョブ照会、監査、計時を処理する。
  JSON Schema の検査は実行前に行う。リクエストの上限は stdio、HTTP ともに
  128 MiB。Base64 を含む場合も転送時の大きさで判定する。
- [専用ワーカー](../home_mcp_gateway/native_worker.py) は必要時に起動する。
  Playwright のセッション、Edge 接続、Cua Driver、WGC、UIA の観測 ID、
  Windows のシステム情報、画像ライブラリ連携、ログ集計を扱う。
  特殊な codec、hashlib 固有方式、別ドライブ移動なども実行前に振り分ける。
  ワーカーは外部の待受や MCP サーバーを起動しない。
- ジョブの起動・停止・追加指示は既存の永続ジョブ管理を再利用する。
  WindowsApps の選択、スケジューラへの登録、Codex の継続セッション、
  冪等性を保持するため、状態を書き込む主体を増やさない。照会は Rust から同じ
  メタデータを読み、プロセス作成時刻を照合する。
- 実行後の失敗や応答断で操作を再送しない。ワーカー消失後の次の要求は新しい
  ワーカーで受け付ける。操作結果が不明な場合は対象を再観測する。
  サーバー再起動時はブラウザーや fastsh のプロセス内セッションを再作成する。
  永続ジョブは同じ job_id で再照会できる。
- 標準の HTTP 監査には登録ツール名、UTC 時刻、結果だけを書く。監査不能時は
  実行前に拒否する。計時ログは文字列の本文を保存しない。旧版で失敗が成功と
  記録された場合も、通常版は isError を参照する。

## ビルドと切替

新規導入は README のセットアップを使う。既存環境では依存を再導入せず、
リポジトリ直下から PowerShell 7 で次を実行する。全体検証には開発用依存、
cargo-deny、Edge、ローカルでの Windows タスク実行権限が必要になる。

~~~powershell
pwsh -NoProfile -File scripts/check.ps1 -Full
.\.venv\Scripts\python.exe -B scripts/native_runtime.py status
.\.venv\Scripts\python.exe -B scripts/native_runtime.py rust
~~~

実行ファイルを SHA-256 別に .runtime/native 配下へ配置し、照合後に active を
アトミックに置き換える。ビルドだけでは稼働中の版は変わらない。インストール前の
環境では、選択ファイルがなければ従来の Python 版を使う。選択ファイルの破損、
ハッシュ不一致、リンク経由の配置は起動を拒否する。設定、秘密ファイル、
トンネル ID、OAuth DB、ジョブのディレクトリは移動・変換しない。

稼働中のサービスだけを一つずつ再起動する。ChatGPT は scripts/restart_tunnel.ps1、
HTTP は README 記載の対象タスクの停止・開始を使う。既存タスクがないサービスは
新規登録しない。Quick Tunnel では再起動で URL が変わるため利用者と調整する。
固定 HTTPS での確認例を示す。

~~~powershell
.\.venv\Scripts\python.exe -B scripts/probe_gateway_runtime.py muse --https
.\.venv\Scripts\python.exe -B scripts/probe_gateway_runtime.py claude --https
~~~

上の確認は設定済み origin と connection.json が一致する場合だけ認証付きで
外部経路に接続する。401、初期化、一覧、読取、稼働 PID を照合する。
ChatGPT は監視スナップショットの更新時刻と ready を確認し、実コネクターから
tool_log_info を呼んで PID を確認する。Gemini は有効な承認済みクライアントで
疎通を確認する。開発用の検証には一時 DB と一時資格情報を使う。

## 切戻し

~~~powershell
.\.venv\Scripts\python.exe -B scripts/native_runtime.py python
~~~

対象サービスだけを同じ手順で再起動し、実際の疎通を確認する。復帰は rust を指定し、
同じ順序で行う。旧版は切戻し、SDK の入出力比較、Python の既存インポート互換に
使用する。通常のサーバー処理で旧版に MCP リクエストを転送する経路はない。

## 検証の再現

- scripts/export_contract.py は比較用サーバーから初期化とツール一覧を取得する。
  --write は意図的な契約変更をレビューするときだけ使う。
- tests/verify_migration.py は新旧の全定義、並行処理、キャンセル、画像、実行中の
  ジョブを維持した双方向の切替、ワーカー再起動、大きな要求と計時を検査する。
- tests/verify_http_migration.py は Windows の実 ACL、分割受信、3 経路での
  3 つのプロトコル版、SDK の実接続、監査失敗時の実行阻止を検査する。
- tests/verify_gemini_migration.py は旧版から新版および逆方向の OAuth 同意中、
  認可コード、発行済み資格情報、失効、並行呼び出しを検査する。

各 verify スクリプトは --exe target/release/home-mcp-gateway.exe を受け付ける。
測定値はマシン負荷に依存する。RSS は子プロセスを合計し、共有ページを重複計上する。
一時資格情報での検査と各サービスの実ユーザー画面での受入は区別する。

## Windows 移行時の比較

同一 PC で、旧 Python 版と Rust の release ビルドを順に別プロセスで起動した。
初期化はプロセス生成から応答までを測った。短いファイルの読み取りとハッシュは
VERSION に対する 25 回の中央値。ほかのローカル検証と並行した測定であり、
利用環境での所要時間を保証する値ではない。

| 測定 | Python | Rust |
| --- | ---: | ---: |
| 初期化 | 2,097.65 ms | 72.86 ms |
| 一覧取得直後の RSS 合計 | 88.03 MiB | 21.80 MiB |
| read_text | 1.734 ms | 0.852 ms |
| hash_file | 3.561 ms | 1.203 ms |
| ブラウザー・画面観測等の操作後の RSS 合計 | 141.62 MiB | 154.17 MiB |

初回起動の負担は軽くなった一方、専用ワーカーを使用した後は 12.55 MiB 増えた。
ブラウザーセッションや観測 ID を維持するため、ワーカーは明示的な終了まで残る。
全 96 件は初期化応答と一覧の順序、スキーマ、説明、注釈まで比較した。
実行比較は 49 種で、実行中のジョブを引き継いだ新旧双方向の接続を含む。
旧版で発行した OAuth 資格情報の継承と失効は一時 DB で確認した。

個別検証には scripts/check.ps1 の -Only rust,python,node,lean が使える。
-Only protocol -Full で実行ファイルのビルドと通信比較のみを実行できる。
