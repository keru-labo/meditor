# meditor

meditor は、任意の外部 AI エージェントが MCP（Model Context Protocol）経由で知覚・編集提案・再計測を行い、制作者が薄いチェック用 UI でプレビュー確認・注釈・承認・最小限の微調整を行う動画編集システムです。

## 構成（4 クレート）

- `rust/crates/meditor-core`: GUI 非依存の編集ドメインコア（v3 プロジェクトモデル、可逆な作業履歴、編集提案と参照鮮度検証、字幕スタイル、ローカル文字起こし、FFmpeg/libass 書き出し）
- `rust/crates/meditord`: プロジェクトの単一真実源（SSOT）デーモン（17 種の MCP ツール実装、FFmpeg 知覚・計測、`.meditor-session/` キャッシュ、人間専用 `human.*` RPC）
- `rust/crates/meditor-mcp`: 外部 AI エージェント向け stdio MCP ブリッジ（承認操作は非公開）
- `rust/crates/meditor-ui`: 確認・注釈・承認・微調整に特化した薄い Slint UI

旧全部入り Slint エディタ（`meditor-playback`）、Codex App Server 固定接続、内蔵チャットは Phase 4 で廃止しました。 [現状と不足機能](docs/editor-capability-gap.md) · [MCP 編集仕様](docs/features/mcp-editing.md)

## ビルド

### Windows

Rust 1.100.0 の MSVC ツールチェーンと、PATH 上に配置した FFmpeg CLI（`ffmpeg.exe` / `ffprobe.exe`、`libx264`・AAC・`libass` 有効）を用意します。

```powershell
$env:PATH = "C:\SDK\ffmpeg-9.1-full_build-shared\bin;$env:PATH"
cargo build --manifest-path rust/Cargo.toml --locked --release
```

### Linux での開発時の検証

Debian 13 系では `build-essential pkg-config libfontconfig-dev ffmpeg fonts-noto-cjk` を導入します。仮想画面での起動確認には `xvfb xauth libxkbcommon-x11-0` を使います。

```sh
cargo test --manifest-path rust/Cargo.toml --locked --release
cargo run --manifest-path rust/Cargo.toml --locked --release -p meditor-mcp -- --project path/to/project.json
cargo run --manifest-path rust/Cargo.toml --locked --release -p meditor-ui -- --project path/to/project.json
```

## 素材を開く

1. 元動画、ゲーム音と話者ごとのステレオ 48 kHz PCM s16le WAV、字幕を含むプロジェクト JSON（UTF-8、v1/v2 は読込時に v3 へ自動マイグレーション）を用意します。
2. `meditord`（または自動起動する `meditor-mcp` / `meditor-ui`）に `--project <path.json>` を渡して開きます。
3. 音声オフセット・ゲイン・クリップ・字幕・キャンバス・処理グラフは MCP 経由の編集提案（`propose_edits` → `verify_proposal` → `submit_proposal_for_review`）と `meditor-ui` の確認・承認・微調整バーで編集します。

## 検証

`rust` ディレクトリで受入テスト・BDD・統合テスト・ミューテーションテストを実行できます。行カバレッジの集計範囲、CI の結果、ローカルでの再現手順は [Rust の行カバレッジ](docs/coverage.md) を参照してください。

```sh
cargo test --manifest-path rust/Cargo.toml --locked --release
cargo mutants --manifest-path rust/Cargo.toml --output rust/target --file rust/crates/meditor-core/src/lib.rs --file rust/crates/meditor-core/src/project.rs -- --locked
```

仕様や適用条件を変更するときは、BDD と合わせて Quint のモデルを更新・検査します。 [Quint の実行手順](verification/quint/README.md)

[製品要件](docs/requirements.md) · [編集用語](docs/ubiquitous-language.md) · [初回リリースの機能定義と BDD](docs/features/README.md) · [現行の設計](docs/design.md) · [編集ドメイン](docs/design/editing-domain.md) · [画面と操作](docs/design/editor-screens.md) · [文書の検査](docs/documentation-checks.md) · [受入条件](docs/acceptance.md) · [性能計測](docs/performance.md)
