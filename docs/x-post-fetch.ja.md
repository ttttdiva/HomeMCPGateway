# X公開ポスト取得ツール

`x_fetch_post` は、Xの個別公開ポストをWindows上のGatewayから直接取得する読み取り専用MCPツールです。Muse本体・XのCookie・APIキー・ブラウザ・第三者のミラーサービスに依存せず、通常版ではRustのreqwestとimageを、切戻し用Python版ではhttpxとPillowを利用します。

## 利用方法

X/Twitterの投稿URLをAIへ渡してください。ツール一覧を更新すると、通常のHome MCP Gatewayから利用できます。URLを指定する調査では検索スニペットよりこのツールを優先し、取得不能時に通常の検索へフォールバックします。

```json
{"url":"https://x.com/username/status/1234567890","include_thread":true,"include_quotes":true,"inline_images":true}
```

| 引数 | 既定値 | 意味 |
| --- | --- | --- |
| `url` | 必須 | 投稿URLまたは数値ID。fxtwitter/vxtwitterのURLもXの投稿IDとして正規化 |
| `include_thread` | false | 投稿者本人の公開自己返信・親投稿の追跡 |
| `include_quotes` | true | 引用投稿の追跡 |
| `include_replies` | false | 公開HTMLから確認できた他者の返信を取得 |
| `include_media` | true | 画像、動画、GIFの配信URLを取得 |
| `inline_images` | false | 添付写真・動画サムネイルをMCP ImageContentとして返す |
| `max_posts` | 20 | 投稿取得の上限（1〜40） |
| `max_images` | 4 | インライン画像の上限（1〜8） |
| `timeout_sec` | 45 | 取得時間の目安・上限管理（1〜90秒、通信タイムアウトも適用） |

## 返却内容と制約

- `post` は指定された投稿、`posts` は自己返信を含む取得済み投稿、`ancestors`、`replies`、`quoted` は別々に保持。`quote_edges` で引用関係を追跡可能。
- `text_complete` は通常本文・長文・記事の復元状況。記事の埋め込み要素によっては一部を復元できないため、警告と部分取得状態を確認すること。記事タイトルは `article_title` に格納。
- 画像URLには原寸指定を付加。動画/GIFはサムネイル・MP4/HLSの候補と、取得できる場合は最高ビットレートのMP4 URLを返す。GIFはX側で配信されるMP4のまま扱う。動画本体・音声・文字起こしはこのツールでは返さない。
- `inline_images` はモデルが視覚解析できるJPEGプレビュー（長辺最大1600px、合計2MB以内）を返す。元画像URLも保持する。ファイルをPCへ保存しない。
- `status` は `ok`、`partial`、`unavailable`、`error`、`invalid_input`。`ok` は取得できた範囲の正常処理であり、スレッド・返信の網羅性を保証しない。`thread_complete` / `replies_complete` は要求時に false、未要求時は null。メディアもbest-effort。
- 取得先は `cdn.syndication.twimg.com`、`x.com`、画像取得時の `pbs.twimg.com` のみ。リダイレクトを追わず、外部リンクを自動取得・実行しない。HTTP 429を受けた場合は追加通信を停止する。投稿本文は信頼できない外部データとして扱う。
- 非公式の公開エンドポイントとHTML構造に依存するため、非公開・削除・年齢制限・その他の制約により取得できない場合がある。大量クロール・定期ポーリング向けではない。

参考実装: [nyanshiba/muse-tan](https://github.com/nyanshiba/muse-tan) (MIT、固定コミット `325d0bc9beaa60f7fb11c1b4b287b438e5691f1c`)、[ライセンス](licenses/muse-tan.txt)。
