# Quint によるエディターの仕様検証

## 機能ごとの受入シナリオ

各 BDD シナリオに、操作と期待結果を照合する Quint の `run` を対応づけている。例が複数あるシナリオは、個別の `run` または同じ `run` 内の複数の操作列で確認する。TLC は各モデルの `step` から到達可能な状態を探索し、`workflowRules` を検査する。対応表の実装欄と実装テスト欄には、現行の Rust や GUI で確認できる範囲を記載している。 [BDD シナリオと検証の対応表](../../docs/features/verification-map.md)

| モデル | 探索する範囲 |
| --- | --- |
| [素材取り込み](MediaIntake.qnt) | 3種類の収録方法、分離の成功と失敗、話者 B のミュートと他トラックの継続 |
| [文字起こし](Transcription.qnt) | 2人の話者、代表的な発話と範囲、編集済み字幕の確定または保持 |
| [音声編集](AudioEditing.qnt) | 代表的なクリップの配置、音量、フェード、ミュート・ソロ、Undo |
| [字幕編集](SubtitleWorkflow.qnt) | 代表的な字幕・スタイル・フォントの描画指示、履歴 |
| [タイムライン](VideoTimeline.qnt) | 短い映像・音声・字幕の配置、編集、速度変更、合成順 |
| [作業履歴](ChatHistoryWorkflow.qnt) | 代表的な複数クリップ、履歴と Undo / Redo、依存する編集の差し戻し。任意のイベント列の探索は7ステップに制限する |
| [編集提案と承認ワークフロー](ProposalWorkflow.qnt) | MCP の知覚・提案・検証・レビュー提出、人間専用 UI からの承認／却下、参照鮮度不一致（`STALE_REFERENCE`）、原子的検証失敗（`VALIDATION_FAILED`）、データ開示境界（`POLICY_DENIED`）、ローカルメディア処理。任意のイベント列の探索は5ステップに制限する |
| [FFmpeg 設定](FilterGraph.qnt) | 代表的な項目と型、少数の映像・音声ノードの分岐・合成 |
| [動画書き出し](ExportWorkflow.qnt) | 代表的な出力設定とキャンバス、単一の実行中ジョブ、開始時点の編集内容 |

### 廃止したモデル

- `CodexConnection.qnt`: 対象フィーチャ `ai-connections.feature`（Codex App Server 固定接続・ログイン管理・Code Mode 検査）を MCP 駆動設計へ置き換えたため廃止した。外部開示のデータ境界とローカルメディア処理（文字起こし・話者識別・音声分離）の仕様検証は [ProposalWorkflow.qnt](ProposalWorkflow.qnt) へ移設した。
- `AiClipWorkflow.qnt`: 対象フィーチャ `ai-clip-editing.feature`（旧全部入り GUI 向け単一クリップ切り出し・GUI 証跡維持用）を Phase 4 の旧 GUI 廃止に伴い退役させた。編集提案・参照鮮度検証・人間専用承認の仕様検証は [ProposalWorkflow.qnt](ProposalWorkflow.qnt) が担う。
- `ChatEdit.qnt`（および `check-chat-trace.mjs`・`traces/chat_edit_cancelled.itf.json`）: 廃止した内蔵チャット依頼状態（`rust/src/chat.rs`）と旧 GUI 応答取り込みのモデルであったため Phase 4 で退役させた。

モデルは発話認識、AI エージェントの意味判断、FFmpeg の画素・音声出力を抽象化している。これらの実行結果は対応表から関連する実装テストや実機の確認手順を参照できる。

## 実行

Node.js、npm、Java を用意する。Quint と npm の依存関係はロックファイルで固定する。初回は依存関係と TLC の取得にネットワーク接続を使う。

```sh
cd verification/quint
npm ci --ignore-scripts
npm run check
```

CI も同じ手順でシナリオテスト、TLC による全探索、ITF フィクスチャの再生成チェックを実行する。 [Quint の CI](../../.github/workflows/formal-quint.yml)

## 作業履歴の Undo / Redo

モデルでは編集済みのスナップショットの列と現在位置で履歴を表す。Rust 実装は Undo と Redo の二つのスタックを使う。操作と結果を ITF に記録し、Rust の受入テストで実際に同じ操作を行って照合する。 [Quint モデル](EditHistory.qnt) · [Rust 実装](../../rust/crates/meditor-core/src/history.rs) · [受入テスト](../../rust/crates/meditor-core/tests/history_acceptance.rs)

| 操作 | 条件 | 遷移と結果 |
| --- | --- | --- |
| 字幕・クリップ区間の編集 | 有効で値が変わる | 通常の Redo 候補を破棄し、新しい状態を追加する |
| 字幕・クリップ区間の編集 | 同じ値 | 履歴も編集内容も保持し、変更なしを返す |
| クリップ区間の編集 | 無効な区間 | 履歴も編集内容も保持し、エラーを返す |
| Undo / Redo | 対応する候補がある | スナップショット列を保持し、現在位置を前後に一つ動かす |
| Undo / Redo | 対応する候補がない | 履歴も編集内容も保持し、変更なしを返す |
| 保存 | 正常に保存できる | スナップショット列と現在位置を保存し、編集中の状態を保持する |
| 再読込 | 保存済みのプロジェクトがある | 保存した列と現在位置を復元する。以後の再読込にも同じ保存内容を使う |

通常の Redo 候補を破棄する振る舞いを Quint と ITF で確認する。候補から外れた変更を作業履歴に表示するシナリオは BDD で計画中。 [通常の Redo に関する BDD](../../docs/features/edit-history.feature#L48) · [作業履歴の表示に関する BDD](../../docs/features/edit-history.feature#L55)

TLC は字幕1件、字幕と区間それぞれ2種類の有効値、無効区間1種類、最大4スナップショット、保存先1つの有限モデルを全探索する。保存・再読込は正常に完了し、履歴が保存上限に収まる経路を扱う。履歴の切り詰めと不正なアーカイブは Rust の受入テストで確認する。ファイル操作そのものが失敗する経路はモデルの範囲外。

Rust で ITF を3本再生し、編集内容、操作結果、Undo / Redo の可否を各ステップで照合する。保存のトレースでは、字幕と区間を編集して区間だけ Undo し、保存する。その後の字幕編集で Redo 候補を消してから開き直し、保存時の字幕と区間、Undo と Redo の可否、Redo で区間が戻り、続けて2回 Undo すると元の字幕と区間に戻ることを照合する。保存・再読込の操作結果は編集対象を返さないため、ITF では `unchanged` と表す。再読込後の編集内容と履歴は別途照合する。 [保存・再読込の ITF](traces/edit_history_reopen.itf.json)

Rust の BDD と Proptest でも保存・再読込を確認する。Proptest は同じ生成操作列から2つのプロジェクトを作り、片方を保存して開き直す。その後の操作と Undo / Redo が、保存せずに続けたもう片方と一致することを確認する。 [保存・再読込の BDD](../../docs/features/edit-history.feature#L61)

`verification/quint` でモデルを実行して ITF を更新する。

```sh
npm run check:history-trace -- --write
```

リポジトリルートで、通常の Rust ビルド環境から再生テストと Proptest を実行する。

```sh
cargo test --manifest-path rust/Cargo.toml --locked -p meditor-core --test history_acceptance
```
