# MCP による知覚・編集提案・注釈・確認

任意の外部 AI エージェント（Claude Code、Codex、Muse などの MCP クライアント）が MCP 経由で編集コアを操作し、制作者はチェック用 UI でプレビュー確認、注釈、承認、および最小限の微調整を行う。特定ベンダーの内蔵チャットやログイン管理は meditor 側に持たない。 [ユビキタス言語](../ubiquitous-language.md)

## 知覚・操作・確認の 3 群と段階適用

MCP ツールは知覚、操作、確認の 3 群に分ける。AI エージェントは生の動画・音声ファイルを直接受け取らず、低解像度フレーム画像、LUFS・トゥルーピーク、波形包絡、発話立ち上がり、現在設定値といった観測値を知覚ツールから取得する。

編集操作は確定済みの編集版を即時上書きせず、編集提案としてステージングする。エージェントは確認ツールで提案版を再計測し、変更前後の差分と合否をまとめた確認証跡を添えてチェック用 UI へ提出する。確定済みの編集版への昇格（承認・Accept）はチェック用 UI の人間用経路からのみ実行でき、MCP ツールには公開しない。

| 新語 | 役割 |
| --- | --- |
| 編集提案 | 複数の編集操作を原子的にまとめた未確定の変更束。承認で新しい編集版と作業履歴へ昇格し、却下で破棄される。 |
| 参照状態トークン | 参照した編集版番号と対象要素のダイジェスト。提案作成時と承認時の鮮度確認に使う。 |
| 観測値 | 知覚ツールが返す計測値・代表フレーム・現在設定値のスナップショット。 |
| 注釈 | チェック用 UI で字幕や波形区間などを選択して登録する修正依頼。現在設定値と観測値を自動で添付する。 |
| 確認証跡 | 編集提案に対する再計測結果（変更前後の差分・目標条件の合否・確認すべき注目時刻）の束。 |

## チェック用 UI・注釈・微調整

- 制作者はプレビュー上の字幕クリックや波形帯の区間ドラッグで対象を選び、現在設定値と観測値を添付した注釈を登録できる。
- 提案レビューでは、確認証跡と変更前後のプレビューを比較し、承認（Accept）、却下（Reject）、または注釈を付けて再依頼を選べる。
- 字幕の ±0.05 秒／±0.10 秒シフトやトラックゲインの ±0.5 dB 調整などの微調整は、チェック用 UI の微調整バーから直接操作できる。微調整も編集提案の承認と同じ編集操作パイプラインで検証し、作業履歴へ記録する。 [作業履歴](edit-history.md)

## 整合性・鮮度競合・データ境界

- 1 つの編集提案に含まれる複数の編集操作は、すべてがドメイン規則を満たした場合のみ成立する。1 つでも不正なら `VALIDATION_FAILED` を返し、現在の編集版を保持する。
- 提案の前提になった編集版や対象要素が先に変更されていた場合、上書きせず `STALE_REFERENCE` で差し戻す。
- プロジェクト単位のデータ開示ポリシーで未許可のデータ種別（映像フレーム画像など）が要求された場合、MCP 層は `POLICY_DENIED` で遮断する。自動文字起こし、話者識別、音声分離、FFmpeg による処理と書き出しはローカル PC 内で実行し、生メディアを外部へ送信しない。 [動画の書き出し](video-export.md) · [MCP 編集のシナリオ](mcp-editing.feature)

## Phase 1 MVP の構成と計測仕様

- `meditord` は `--project <path.json>`（または環境変数 `MEDITOR_PROJECT`）で v1/v2 プロジェクトを開き、ファイル名語幹から `project_id` を導出する。単一の `EditingSession` をローカル専用 Unix ドメインソケット（既定 `$XDG_RUNTIME_DIR/meditor.sock`、`--socket` / `MEDITOR_SOCKET` で上書き可能、パーミッション `0600`）で公開する。`meditor-mcp` は stdio JSON-RPC 2.0（MCP `2025-03-26`）を受け取り、未起動の `meditord` があればヘッドレスで自動起動して中継する。
- `measure_audio_loudness` と `verify_proposal` の `loudness_target` は、FFmpeg の `volume` / `amix` フィルタで確定版または提案版の音声を浮動小数点で実レンダリングする。その結果に対し `loudnorm`（`print_format=json`、ITU-R BS.1770-4 / EBU R128 準拠）と `ebur128` で Integrated LUFS、True Peak、LRA、サンプルピーク、クリッピング区間を算出する。
- `analyze_waveform_and_speech` は FFmpeg で `s16le` 16 kHz モノラル PCM へデコードし、最大 200 ビンの波形包絡、無音区間、発話立ち上がり、字幕開始ズレ（`onset_delta_us`）を算出する。`inspect_video_frame` と `compare_proposal_frames` は FFmpeg（字幕焼き込みは書き出しと同じ ASS 生成経路）で既定 640 幅 JPEG、コンタクトシート、または Before-After 並置画像を生成して MCP `image` ブロックで返す。

## Phase 3 ドメイン完全拡張（v3 JSON・17 ツール）

- プロジェクト形式を version 3 へ拡張し、複数クリップ・複数トラック・映像キャンバス・処理グラフ（FFmpeg ノードと接続）・継承解決付き字幕スタイル（プロジェクト既定→話者別→字幕個別）を扱う。既存の v1/v2 プロジェクトは読込時に v3 モデルへ自動マイグレーションし、保存時は原子的置換で v3 を書き出す。
- MCP 公開ツール（`EXPOSED_TOOLS`）は DESIGN §2 の全 17 件（Phase 1 の 14 件に加え `propose_rollback`、`run_local_media_job`、`request_export`）とする。提案承認（`accept`）および書き出し承認（`human.approve_export`）は引き続きチェック用 UI 専用の人間境界に限定し、MCP には公開しない。
- `run_local_media_job` はローカル PC 内で `transcribe`（編集済み字幕との衝突検出付き）および `generate_proxy`（素材ハッシュ・パラメータ・PTS 原点記録）を実行する。音声分離（`separate_audio`）はローカル分離バックエンドが未実装のため、結果を偽装せず構造化エラー `UNSUPPORTED` を返す。

## Phase 4 旧経路廃止・品質仕上げ

- 旧全部入り Slint エディタ（`meditor-playback`）、Codex App Server 接続、内蔵チャット、および旧 GUI 画面証跡生成経路を廃止し、ワークスペースを `meditor-core`・`meditord`・`meditor-mcp`・`meditor-ui` の 4 クレート構成へ整理した。
- `meditor-ui` プレビューから Slint の独自字幕描画を除去し、プレビュー（JPEG）・知覚（`inspect_video_frame`）・MP4 書き出しの 3 経路すべてを FFmpeg/libass（`caption_script_for_project`）へ統一した。
- 字幕 10,000 件・複数音声トラックの長尺プロジェクトに向けて、ソート済み区間索引（`CaptionIntervalIndex`）と `<project_dir>/.meditor-session/cache/` の計測キャッシュを導入した。
- Windows 向けに D3D11VA デコード（ソフトウェアフォールバック付き）と `meditor-ui` の WASAPI 音声出力（`ui.render_audio_window` 内部 RPC 経由）を `cfg(windows)` で実装した。Linux 検証環境では `x86_64-pc-windows-gnu` のコンパイル・clippy 確認のみ実施しており、Windows 実機での実行動作は未検証である。
