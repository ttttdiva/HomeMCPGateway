# Lean 4 形式仕様

このディレクトリは重要なロジックを選択的に形式化するための独立した Lake パッケージである。既存アプリの実装・実行依存には影響しない。現在の Smoke は検証基盤の例であり、既存機能を形式検証済みとするものではない。

## 使い方

- 運用手順: [lean-formal-spec Skill](../.agents/skills/lean-formal-spec/SKILL.md)
- 固定版: `lean-toolchain`（Lean 4 v4.36.0）。
- Windows の共用ツールチェーンは `00_Tool_Template/.local/cache/lean-elan` に配置できる。通常の Elan のインストールも利用できる。任意の Elan home を `LOCAL_CHECK_ELAN_HOME` で指定できる。グローバル PATH の変更は不要。
- 未導入の環境では [公式 Elan](https://github.com/leanprover/elan) を明示的にセットアップし、`elan toolchain install leanprover/lean4:v4.36.0` を実行する。通常の検証はインストールを自動で行わない。
- 単独検証: リポジトリルートから `pwsh -NoProfile -File scripts/check-lean.ps1`。
- 標準ローカル検証: `scripts/check.ps1`（既存のオプション・スコープに従う）。クラウドCIは追加しない。
- 実際の仕様は `FormalSpecs/<Domain>.lean` に追加し、必要なら `FormalSpecs.lean` から import する。Lake の glob により配下の全モジュールを検証する。標準ライブラリ以外の依存は初期状態では使用しない。

## 検証の意味

Lean の警告をエラー扱いにし、未完成の証明や自前の公理等をソースガードで拒否する。ガードはコメント・文字列も対象となる保守的な検査であり、悪意ある改変を完全に防ぐセキュリティ境界ではない。仕様変更時は要求の意味、前提と結論、実装への対応をレビューする。Python/TypeScript/Rust等の既存実装の正しさは、対応する実装テストや追加の検証で別途確認する。

## 対応表

実際の形式仕様を追加するときに以下を記録する。

| 要求/仕様文書 | Lean モジュール・定理 | 対応する実装 | 実装側テスト | 前提・未検証範囲 |
|---|---|---|---|---|
| GW-1 一要求を実行し始めた後は、切断・失敗で再送しない | FormalSpecs.Dispatch.atMostOnce / afterDisconnect / bothReachable | apps/server/src/gateway.rs の invoke、worker.rs の serve | fastsh の partial_write_times_out_and_retires_connection、tests/verify_migration.py の切断・冪等照会 | 1 要求の振り分けが対象。外部プロセスやクライアント自身の再試行は対象外 |
| 基盤の動作確認（製品要件ではない） | FormalSpecs.Smoke | なし | なし | サンプルのみ |

## 適用候補

Job の状態遷移、操作の冪等性、プロセス同一性、ツール契約。
