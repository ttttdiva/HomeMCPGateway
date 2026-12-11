---
name: lean-formal-spec
description: Use Lean 4 to formalize and verify complex business rules, state transitions, invariants, data integrity, and algorithm contracts. Use selectively for consequential logic, not ordinary UI or simple CRUD.
---

# Lean 4 形式仕様策定

目的は要求の曖昧さ・矛盾を早期に発見し、重要な不変条件を Lean のカーネルで検証すること。既存言語や実装、テストを Lean に置き換えるものではない。

## 適用判断

- 状態遷移、並行処理の抽象モデル、整合性、原本保全、重複防止、再試行、アルゴリズムの契約など、誤りの影響が大きいロジックを優先する。
- UI/文言、単純 CRUD、外部 API の薄いラッパーなどには原則不要。すべての変更に新規証明を要求しない。
- 既存の要求、設計文書、テスト、実装を読み、現行動作と要求を区別する。勝手に制約を追加せず、未決定の事項は明示する。

## 手順

1. 対象の要求 ID、対象実装、前提、状態・入力・出力、失敗時の扱いを記録する。自然言語仕様は人間向けに維持する。
2. `specs/FormalSpecs/` に小さな Lean モジュールを追加する。状態は inductive/structure、遷移・判定は純粋関数または関係、保証は theorem とする。外部 I/O は明示した抽象モデルとし、実環境を証明したと主張しない。
3. 正常系、境界、禁止遷移、到達可能性、反例、前提が空集合になっていないかを検討する。安全性と進行性を区別し、証明対象を必要以上に強くしない。
4. `pwsh -NoProfile -File scripts/check-lean.ps1` を実行する。証明できなければ要求・モデル・証明のどこが問題かを調査する。
5. 実装側の単体・プロパティ・状態遷移テストを追加/更新し、要求 ID と Lean の定理名、対応実装とテストを `specs/README.md` または領域別仕様に紐付ける。別言語実装への対応は数学的証明とは別の検証である。
6. 既存のローカル検証と対象差分のレビューを実施し、証明結果・実装整合テスト・未検証の前提を区別して報告する。

## 完了基準

- `sorry` / `admit` / 自前の `axiom` / `native_decide` / `unsafe` による証明の迂回、証明警告の無効化を採用成果物に残さない。
- 定理を通すために、要求・前提・判定・結論を無断で弱めたり、定理を削除したりしない。定理が実装とは無関係な自明命題になっていないか確認する。
- 証明と対応テストを別々に実行する。Lean の導入やサンプルの成功だけで既存実装が正しいとは報告しない。
- `lean-toolchain` は安定版を固定する。外部ライブラリは必要性を確認して固定版を追加し、依存なしで済む場合は標準ライブラリで構成する。
- クラウド CI・本番起動への依存追加・全体の強制的な形式化は行わない。既存のローカル検証標準に従う。

公式資料: https://lean-lang.org/doc/reference/latest/ / https://lean-lang.org/theorem_proving_in_lean4/
