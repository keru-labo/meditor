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
- `run_local_media_job` はローカル PC 内で `transcribe`（`whisper-cli`、編集済み字幕との衝突検出付き）、`diarize`（sherpa-onnx 話者識別 CLI、最新の文字起こし結果へ最大重なりで話者割当）、`separate_audio`（sherpa-onnx spleeter による 2 ステム分離と音声トラック登録）、および `generate_proxy`（素材ハッシュ・パラメータ・PTS 原点記録）を実行する。`separate_audio` はバックエンド未設定時に結果を偽装せず構造化エラー `UNSUPPORTED` を返す。

## Phase 4 旧経路廃止・品質仕上げ

- 旧全部入り Slint エディタ（`meditor-playback`）、Codex App Server 接続、内蔵チャット、および旧 GUI 画面証跡生成経路を廃止し、ワークスペースを `meditor-core`・`meditord`・`meditor-mcp`・`meditor-ui` の 4 クレート構成へ整理した。
- `meditor-ui` プレビューから Slint の独自字幕描画を除去し、プレビュー（JPEG）・知覚（`inspect_video_frame`）・MP4 書き出しの 3 経路すべてを FFmpeg/libass（`caption_script_for_project`）へ統一した。
- 字幕 10,000 件・複数音声トラックの長尺プロジェクトに向けて、ソート済み区間索引（`CaptionIntervalIndex`）と `<project_dir>/.meditor-session/cache/` の計測キャッシュを導入した。
- Windows 向けに D3D11VA デコード（ソフトウェアフォールバック付き）と `meditor-ui` の WASAPI 音声出力（`ui.render_audio_window` 内部 RPC 経由）を `cfg(windows)` で実装した。Linux 検証環境では `x86_64-pc-windows-gnu` のコンパイル・clippy 確認のみ実施しており、Windows 実機での実行動作は未検証である。

## ローカル IPC トランスポート（Unix ドメインソケット / Windows Named Pipe）

- エンドポイント解決の優先順位は Unix と Windows で同一とする。`--socket <path>` 引数、環境変数 `MEDITOR_SOCKET`、既定値（Unix は `$XDG_RUNTIME_DIR/meditor.sock` または一時ディレクトリの `meditor.sock`、Windows は一時ディレクトリの `meditor.sock`）の順でパスを解決する。
- Windows では `meditord::rpc::resolve_pipe_name` が解決済みパス文字列から `\\.\pipe\meditor-<サニタイズ済みファイル語幹>-<SHA-256 先頭 32 桁>` を決定的に導出する。同じ入力パスからは常に同じパイプ名が得られ、異なるパス（大文字小文字のみが異なるパスや長いパスを含む）からは異なるパイプ名が得られ、Windows の 256 文字上限に収まる。
- `meditord`・`meditor-mcp`・`meditor-ui` は `meditord::rpc` の共通 API（単発呼び出し `call_rpc`、および行単位で読み書きできる常駐接続 `RpcStream`）を使用する。`meditor-ui` は `UnixDaemonTransport` と `WindowsDaemonTransport` をプラットフォーム別の `default_daemon_transport` で選択する。
- セキュリティの扱いは次のとおりとする。
  - Unix：ソケットファイルのパーミッションを `0600` に制限し、既存インスタンスが応答する場合は二重起動を拒否する。
  - Windows：全クレートの `#![forbid(unsafe_code)]` を維持しつつ `interprocess` クレートの安全な API を使用する。`PIPE_REJECT_REMOTE_CLIENTS` によりリモート接続を拒否し、`FILE_FLAG_FIRST_PIPE_INSTANCE` により同一パイプ名での二重起動を原子的に拒否する。さらに SDDL `D:P(A;;GA;;;OW)` を `SecurityDescriptor::deserialize` で適用し、保護 DACL 上でオブジェクト所有者（`OWNER RIGHTS` / `S-1-3-4`）のみに `GENERIC_ALL` を許可する。通常の非昇格ユーザーで起動した場合は作成者ユーザー本人の SID のみが所有者となり、他ユーザーのアクセスを拒否する。なお Windows の仕様上、管理者権限へ昇格したプロセスでは既定所有者が `BUILTIN\Administrators` になるため、昇格済み管理者トークン間ではアクセス可能になりうる。
- 検証根拠：パイプ名導出の決定性・相異性・長さ上限は `meditord::rpc` の単体テストで検証し、Windows 上での実 `meditord` / `meditor-mcp` 間の Named Pipe 通信（直接 `daemon.ping`、常駐接続、二重起動拒否、`tools/list`、`inspect_project_state`）および ACL 適用は GitHub Actions（`native.yml` の Windows レーン）で `windows_named_pipe.rs` を実行して検証する。

## 注釈から外部エージェントへの通知（MCP Notification）

チェック用 UI からの注釈登録や提案却下を外部 AI エージェントへ自動配信するため、MCP Notification プッシュ経路を提供する（DESIGN 未決事項 U2 の案 A 採用）。

- **通知メソッド名**：`notifications/meditor/annotation_request`（JSON-RPC 2.0 の `id` なし通知）。`meditor-mcp` は `initialize` 応答の `capabilities.experimental.meditor.annotationRequestNotification` に本メソッド名を広告する。
- **購読プロトコルと再接続**：`meditor-mcp` は MCP の `initialize` 完了後にバックグラウンド購読スレッドを起動し、`meditord::rpc::RpcStream` で `meditord` へ常駐接続して内部 RPC `agent.subscribe_annotation_requests` を発行する。`meditord` は応答を返した直後にその接続をプッシュ専用へ移行する。購読完了前（`initialize` 前）には通知を送らない。`meditor-mcp` の stdout 書き込みはメインループと共通のロックで直列化する。購読接続が切断された場合、ブリッジ本体は落とさず指数バックオフ（100ms 開始・上限 5s）で再接続し、失敗理由を stderr へ記録する。
- **発火点**：
  - `human.add_annotation` 成功時（必須、`event_kind: "annotation_added"`）。
  - `human.reject_proposal` 成功時のうち、却下理由（`reason` の空白除去後）または提案に紐づく注釈（`annotation_ids`）のいずれかが空でない場合（`event_kind: "proposal_rejected"`）。理由も紐づく注釈も空の単純却下では発火しない。
- **ペイロード（`params`）**：生メディア（Base64 画像・PCM・データ URI 等）や過大な値は要約・除去し、データ開示ポリシー（`allow_audio_metrics` / `allow_transcription`）で不許可の項目も除外する。配信は非ブロッキング（有界チャネル上の `try_send`）とし、切断済み購読者は自動掃除する。

| フィールド | 必須 / 条件 | 内容 |
| --- | --- | --- |
| `event_kind` | 必須 | `"annotation_added"` または `"proposal_rejected"` |
| `project_id` | 必須 | 対象プロジェクトの識別子 |
| `annotation_id` | 必須（`proposal_rejected` で紐づく注釈が無い場合は `null`） | 注釈 ID（却下時は先頭の紐づけ注釈 ID） |
| `annotation_ids` | `proposal_rejected` 時 | 却下された提案に紐づく注釈 ID 一覧 |
| `proposal_id` | `proposal_rejected` 時 | 却下された提案 ID |
| `target_summary` | 必須 | 対象の短い要約（例：`subtitle:sub_104`、`waveform_span:track_voice_a (1.20s-3.50s)`、`proposal:prop_001: ...`） |
| `target` | `annotation_added` 時 | 構造化ターゲット（`AnnotationTarget`） |
| `comment` | 必須 | 人間の修正依頼コメントまたは却下理由（最大 512 文字で省略） |
| `attached_context_summary` | 必須 | 添付コンテキストまたは提案メタデータの軽量要約（生メディア除去・上限 2,048 バイト） |
| `revision` | 必須 | 発火時点の確定済み編集版番号 |
| `requires_human_approval` | 必須 | 常に `true`（承認は UI からのみである旨の明示） |

- **意味論と承認境界**：**通知は「修正依頼の通知」であって提案の承認（Accept）ではない**。承認は引き続きチェック用 UI の `human.accept_proposal` からのみ実行でき、MCP 公開ツール（`EXPOSED_TOOLS`）は 17 件のまま増やさない。
- **フォールバック**：MCP Notification に対応しない外部クライアントや再接続中の欠落に備え、既存の `read_annotations` ツールによるプル取得と、チェック用 UI の「依頼コンテキストコピー」（案 B）をそのまま存続させる。

## ローカルメディアバックエンドのセットアップ（話者識別・音声分離）

`diarize` と `separate_audio` は sherpa-onnx v2.0.3 のオフライン CLI をローカル PC 内で起動する。

### 1. エンジン本体の取得と配置

[sherpa-onnx v2.0.3 リリース](https://github.com/k2-fsa/sherpa-onnx/releases/tag/v2.0.3)から OS に対応するアーカイブを取得して展開する。

- Linux では `sherpa-onnx-v2.0.3-linux-x64-shared-no-tts`（`sherpa-onnx-v2.0.3-linux-x64-shared-no-tts.tar.bz2`）を展開し、`bin/sherpa-onnx-offline-speaker-diarization` と `bin/sherpa-onnx-offline-source-separation` を使う。`lib/` は展開時の構成のまま `bin/` と同じ親ディレクトリ配下に残す（`meditord` は起動時に `../lib` を `LD_LIBRARY_PATH` の先頭へ追加する）。
- Windows では `sherpa-onnx-v2.0.3-win-x64-shared-MD-Release`（`sherpa-onnx-v2.0.3-win-x64-shared-MD-Release.tar.bz2`）を展開し、`bin/sherpa-onnx-offline-speaker-diarization.exe` と `bin/sherpa-onnx-offline-source-separation.exe` を使う。同居する DLL は同じ `bin/` に残す。

### 2. モデルの取得

モデルは sherpa-onnx の各リリースタグから取得する。

- セグメンテーション（話者識別）には [speaker-segmentation-models タグ](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-segmentation-models)から `sherpa-onnx-pyannote-segmentation-3-0` を取得して展開し、`model.onnx` を指定する。
- 話者埋め込み（話者識別）には [speaker-recongition-models タグ](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-recongition-models)（配布元タグの綴りに準拠）から 3D-Speaker ERes2Net の `3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx` を取得する。
- 音声分離には [source-separation-models タグ](https://github.com/k2-fsa/sherpa-onnx/releases/tag/source-separation-models)から `sherpa-onnx-spleeter-2stems-fp16` を取得して展開し、`vocals.fp16.onnx` と `accompaniment.fp16.onnx` を指定する。

### 3. 引数と環境変数の一覧

`run_local_media_job` は呼び出し引数を優先し、未指定の項目を対応する環境変数から解決する。

| ジョブ種別 | 引数名 | 環境変数 | 指定するファイル |
| --- | --- | --- | --- |
| `diarize` | `diarize_engine_path` | `MEDITOR_DIARIZE_CLI` | `sherpa-onnx-offline-speaker-diarization`（Windows は `.exe`） |
| `diarize` | `segmentation_model_path` | `MEDITOR_DIARIZE_SEGMENTATION_MODEL` | `sherpa-onnx-pyannote-segmentation-3-0/model.onnx` |
| `diarize` | `embedding_model_path` | `MEDITOR_DIARIZE_EMBEDDING_MODEL` | `3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx` |
| `separate_audio` | `separation_engine_path` | `MEDITOR_SEPARATION_CLI` | `sherpa-onnx-offline-source-separation`（Windows は `.exe`） |
| `separate_audio` | `vocals_model_path` | `MEDITOR_SEPARATION_VOCALS_MODEL` | `sherpa-onnx-spleeter-2stems-fp16/vocals.fp16.onnx` |
| `separate_audio` | `accompaniment_model_path` | `MEDITOR_SEPARATION_ACCOMPANIMENT_MODEL` | `sherpa-onnx-spleeter-2stems-fp16/accompaniment.fp16.onnx` |

- `diarize` は任意で `num_speakers`、`cluster_threshold`（`num_speakers` 未指定時のみ有効）、`speaker_names` を受け取り、直前の `transcribe` 結果の発話へ最大重なりで話者を割り当てる。エンジンまたはモデルが未設定または不在の場合は `MEDIA_UNAVAILABLE`、文字起こし結果が無い場合は `VALIDATION_FAILED` を返す。
- `separate_audio` は任意で `output_dir`（既定は素材メディアの親ディレクトリ）を受け取り、`<素材名>.vocals.wav` と `<素材名>.accompaniment.wav` を生成して `<対象トラック名>_vocals` と `<対象トラック名>_accompaniment` トラックを冪等に登録する。未設定時は `UNSUPPORTED`、設定済みでファイルが不在の場合は `MEDIA_UNAVAILABLE` を返す。

### 4. ライセンス

| コンポーネント | ライセンス |
| --- | --- |
| sherpa-onnx 本体（v2.0.3） | Apache-2.0 |
| セグメンテーションモデル（`sherpa-onnx-pyannote-segmentation-3-0`） | MIT |
| 話者埋め込みモデル（3D-Speaker ERes2Net） | Apache-2.0 |
| 音声分離モデル（`sherpa-onnx-spleeter-2stems-fp16`） | MIT |
