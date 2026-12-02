//! Runs the mcp-editing Gherkin feature against `meditor-core` and `meditord`.

use anyhow::{Context, Result, bail, ensure};
use gherkin::{Feature, GherkinEnv, Scenario, Step, StepType};
use meditor_core::{
    export::ffmpeg_on_path,
    history::Edit,
    human_review::{AcceptOutcome, HumanReviewController},
    project::{Caption, ClipRange, Project, SECOND, Track},
    proposal::{
        AnnotationId, AnnotationStatus, AnnotationTarget, DataDisclosurePolicy, EditingSession,
        McpProposalService, ProposalError, ProposalId, ProposalStatus, ProposeEditsRequest,
        RevisionNumber, VerificationCheckResult, VerificationStatus, linear_gain_to_db,
    },
};
use meditord::{LoadedDaemonSession, tools::ToolCallOutput};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::TempDir;

const FEATURE: &str = "docs/features/mcp-editing.feature";
const DURATION: i64 = 60 * SECOND;
const SUBTITLE_ID: &str = "sub_104";

const PLANNED: [(&str, usize); 5] = [
    (
        "プレビューの字幕注釈から発話立ち上がりを計測して修正提案を確定する",
        1,
    ),
    (
        "波形区間選択の注釈から音割れを計測してゲイン調整を検証する",
        1,
    ),
    ("微調整バーで字幕の表示時刻を直接操作して作業履歴に残す", 2),
    (
        "外部エージェントが MCP 経由で実況動画の構成と処理を編集提案する",
        4,
    ),
    (
        "文字起こし・話者識別と音声分離を PC 内で実行し生メディアを外部へ送らない",
        1,
    ),
];

#[test]
fn mcp_bdd() -> Result<()> {
    let source = include_str!("../../docs/features/mcp-editing.feature");
    let feature = Feature::parse(source, GherkinEnv::default()).context(FEATURE)?;
    let placeholder = Regex::new(r"<[^\s<>]+>")?;
    let mut planned = BTreeMap::new();
    let mut executed = 0;
    let mut failures = Vec::new();

    let scenarios = feature
        .scenarios
        .iter()
        .map(|scenario| (scenario, None))
        .chain(feature.rules.iter().flat_map(|rule| {
            rule.scenarios
                .iter()
                .map(move |scenario| (scenario, Some(rule)))
        }));

    for (scenario, rule) in scenarios {
        let mut tags = feature
            .tags
            .iter()
            .chain(&scenario.tags)
            .chain(rule.into_iter().flat_map(|rule| &rule.tags));
        let is_planned = tags.any(|tag| tag == "planned");
        let backgrounds = feature
            .background
            .iter()
            .chain(rule.and_then(|rule| rule.background.as_ref()));
        let steps: Vec<&Step> = backgrounds
            .flat_map(|background| &background.steps)
            .chain(&scenario.steps)
            .collect();

        for case in scenario_cases(scenario).with_context(|| Case::default().label(scenario))? {
            let label = case.label(scenario);
            if is_planned || case.planned {
                *planned.entry(scenario.name.as_str()).or_insert(0) += 1;
                println!("PLANNED {label}");
                continue;
            }

            match run_case(&steps, &case, &placeholder) {
                Ok(()) => println!("PASS {label}"),
                Err(error) => failures.push(format!("{label}: {error:#}")),
            }
            executed += 1;
        }
    }

    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    ensure!(
        planned == BTreeMap::from(PLANNED),
        "unexpected @planned scenarios: {planned:?}"
    );
    ensure!(
        executed == 6,
        "expected 6 executable mcp-editing scenarios, executed {executed}"
    );
    Ok(())
}

#[derive(Default)]
struct Case<'a> {
    example: Option<(usize, usize)>,
    columns: &'a [String],
    values: &'a [String],
    planned: bool,
}

impl Case<'_> {
    fn label(&self, scenario: &Scenario) -> String {
        let mut label = format!("{FEATURE}:{}: {}", scenario.position.line, scenario.name);
        if let Some((line, row)) = self.example {
            label.push_str(&format!(" (Examples at line {line}, row {row})"));
        }
        label
    }
}

fn scenario_cases(scenario: &Scenario) -> Result<Vec<Case<'_>>> {
    if scenario.examples.is_empty() {
        return Ok(vec![Case::default()]);
    }

    let mut cases = Vec::new();
    for examples in &scenario.examples {
        let rows = &examples
            .table
            .as_ref()
            .context("Examples has no table")?
            .rows;
        let Some((columns, values)) = rows.split_first() else {
            bail!("Examples has no header");
        };
        ensure!(!values.is_empty(), "Examples has no rows");
        for (index, values) in values.iter().enumerate() {
            cases.push(Case {
                example: Some((examples.position.line, index + 1)),
                columns,
                values,
                planned: examples.tags.iter().any(|tag| tag == "planned"),
            });
        }
    }
    Ok(cases)
}

fn sample_session(caption_text: &str) -> Result<EditingSession> {
    let mut project = Project::new("recording.mp4".into(), Vec::new())?;
    project.captions.push(Caption {
        id: SUBTITLE_ID.into(),
        start_us: 12_500_000,
        end_us: 14_000_000,
        speaker: "話者A".into(),
        text: caption_text.into(),
    });
    Ok(EditingSession::new(project, DURATION))
}

fn create_media_daemon_session(
    with_two_tracks: bool,
    with_clip: bool,
    policy: DataDisclosurePolicy,
) -> Result<(TempDir, LoadedDaemonSession)> {
    let dir = tempfile::tempdir()?;
    let video_path = dir.path().join("bdd_video.mp4");
    let status = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=4:size=320x180:rate=30",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&video_path)
        .stdin(Stdio::null())
        .status()?;
    ensure!(status.success(), "failed to synthesize BDD test video");

    let write_tone = |path: &Path, freq: f64, amplitude: f64| -> Result<()> {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec)?;
        for frame in 0..(4 * 48_000) {
            let t = frame as f64 / 48_000.0;
            let sample = ((2.0 * std::f64::consts::PI * freq * t).sin() * amplitude)
                .clamp(-32_767.0, 32_767.0)
                .round() as i16;
            writer.write_sample(sample)?;
            writer.write_sample(sample)?;
        }
        writer.finalize()?;
        Ok(())
    };

    let voice_path = dir.path().join("voice.wav");
    write_tone(&voice_path, 440.0, 20_000.0)?;
    let mut tracks = vec![Track {
        path: voice_path,
        name: "track_voice_a".into(),
        offset_us: 0,
        gain: 1.0,
    }];
    if with_two_tracks {
        let game_path = dir.path().join("game.wav");
        write_tone(&game_path, 220.0, 12_000.0)?;
        tracks.push(Track {
            path: game_path,
            name: "track_game".into(),
            offset_us: 0,
            gain: 1.0,
        });
    }

    let mut project = Project::new(video_path, tracks)?;
    if with_clip {
        project.set_clip(
            ClipRange {
                source_start_us: 0,
                source_end_us: 4 * SECOND,
            },
            4 * SECOND,
        )?;
    }
    let project_path = dir.path().join("bdd_project.json");
    project.save(&project_path)?;
    let daemon = LoadedDaemonSession::open(&project_path, Some("bdd_proj".into()), policy)?;
    Ok((dir, daemon))
}

fn parse_tool_json(output: &ToolCallOutput) -> Result<Value> {
    let text = output
        .content
        .iter()
        .rev()
        .find(|block| block["type"] == "text")
        .and_then(|block| block["text"].as_str())
        .context("tool output missing text block")?;
    Ok(serde_json::from_str(text)?)
}

fn stage_verified_caption_proposal(
    session: &mut EditingSession,
    new_text: &str,
) -> Result<ProposalId> {
    let mut mcp = McpProposalService::new(session);
    let base_revision = mcp.current_revision().number;
    let expected_digests = mcp.expected_digests_for(&[SUBTITLE_ID], &[]);
    let proposal_id = mcp
        .propose_edits(ProposeEditsRequest {
            base_revision,
            expected_digests,
            summary: format!("字幕を「{new_text}」へ更新"),
            rationale: "BDD シナリオ検証用の編集提案".into(),
            annotation_ids: Vec::new(),
            operations: vec![Edit::Caption {
                row: 0,
                id: SUBTITLE_ID.into(),
                speaker: "話者A".into(),
                text: new_text.into(),
            }],
        })?
        .id
        .clone();
    let evidence_id = mcp
        .record_verification(
            &proposal_id,
            VerificationStatus::Pass,
            vec![VerificationCheckResult {
                kind: "subtitle_check".into(),
                status: VerificationStatus::Pass,
                detail: "verified".into(),
                metrics: BTreeMap::new(),
            }],
            vec![12_500_000],
        )?
        .id
        .clone();
    let submitted = mcp.submit_proposal_for_review(
        &proposal_id,
        &evidence_id,
        "プレビューでご確認ください",
        vec![12_500_000],
    )?;
    ensure!(
        submitted.status == ProposalStatus::PendingReview,
        "proposal must be pending_review after submission"
    );
    Ok(proposal_id)
}

fn run_case(steps: &[&Step], case: &Case<'_>, placeholder: &Regex) -> Result<()> {
    ensure!(
        steps.iter().any(|step| step.ty == StepType::Then),
        "scenario has no expected outcome"
    );

    let mut session: Option<EditingSession> = None;
    let mut _temp_dir: Option<TempDir> = None;
    let mut daemon: Option<LoadedDaemonSession> = None;
    let mut proposal_id: Option<ProposalId> = None;
    let mut evidence_id: Option<String> = None;
    let mut last_error: Option<ProposalError> = None;
    let mut last_tool_output: Option<ToolCallOutput> = None;
    let mut last_verify_json: Option<Value> = None;
    let mut accept_outcome: Option<AcceptOutcome> = None;
    let mut mcp_tools: Option<&'static [&'static str]> = None;
    let mut last_annotation_id: Option<AnnotationId> = None;
    let mut target_lufs: f64 = -14.0;
    let mut max_true_peak_dbtp: f64 = -1.0;

    for step in steps {
        ensure!(
            step.table.is_none() && step.docstring.is_none(),
            "step arguments have no runner support at line {}",
            step.position.line
        );
        let text = placeholder.replace_all(&step.value, |captures: &regex::Captures<'_>| {
            let parameter = &captures[0];
            case.columns
                .iter()
                .zip(case.values)
                .find(|(column, _)| column.as_str() == &parameter[1..parameter.len() - 1])
                .map_or_else(|| parameter.to_owned(), |(_, value)| value.clone())
        });
        ensure!(
            !placeholder.is_match(&text),
            "unresolved Examples placeholder: {text}"
        );

        match text.as_ref() {
            "ゲーム音と話者音声を含むプロジェクトがあり、ミックス全体の統合ラウドネスが目標の -14 LUFS から外れている" =>
            {
                let (dir, d) =
                    create_media_daemon_session(true, false, DataDisclosurePolicy::default())?;
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "制作者が外部 AI エージェントへ目標 -14 LUFS・トゥルーピーク上限 -1.0 dBTP への音量ノーマライズを依頼する" =>
            {
                target_lufs = -14.0;
                max_true_peak_dbtp = -1.0;
            }
            "外部 AI エージェントが知覚ツールで対象区間の LUFS とトゥルーピークを計測し、ゲイン調整の編集提案を作成する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let state =
                    parse_tool_json(&d.handle_mcp_tool_call("inspect_project_state", &json!({})))?;
                let digest = state["state_digest"].as_str().unwrap().to_owned();
                let loud = parse_tool_json(&d.handle_mcp_tool_call(
                    "measure_audio_loudness",
                    &json!({
                        "target": { "kind": "committed" },
                        "time_basis": "timeline",
                        "range_us": [0, 4 * SECOND],
                        "scope": "mix"
                    }),
                ))?;
                let current_lufs = loud["measurements"]["mix"]["integrated_lufs"]
                    .as_f64()
                    .context("missing integrated_lufs")?;
                ensure!(
                    (current_lufs - target_lufs).abs() > 1.5,
                    "initial mix must start off target -14 LUFS, got {current_lufs}"
                );
                let delta_db = target_lufs - current_lufs;
                let voice_db = linear_gain_to_db(d.session.project().audio[0].gain) + delta_db;
                let game_db = linear_gain_to_db(d.session.project().audio[1].gain) + delta_db;
                let out = d.handle_mcp_tool_call(
                    "propose_edits",
                    &json!({
                        "base_revision": 1,
                        "expected_digests": { "timeline": digest },
                        "summary": "目標 -14 LUFS へ音量ノーマライズ",
                        "rationale": format!("現行 {current_lufs:.2} LUFS から {delta_db:.2} dB 調整"),
                        "operations": [
                            { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": voice_db },
                            { "op": "audio.set_track_gain", "track_id": "track_game", "gain_db": game_db }
                        ]
                    }),
                );
                ensure!(!out.is_error, "propose_edits failed: {:?}", out.content);
                let prop = parse_tool_json(&out)?;
                proposal_id = Some(ProposalId(prop["proposal_id"].as_str().unwrap().to_owned()));
            }
            "外部 AI エージェントが確認ツールで提案版を再計測する" => {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let pid = proposal_id.as_ref().context("proposal not created")?;
                let out = d.handle_mcp_tool_call(
                    "verify_proposal",
                    &json!({
                        "proposal_id": pid.0,
                        "checks": [
                            {
                                "kind": "loudness_target",
                                "range_us": [0, 4 * SECOND],
                                "scope": "mix",
                                "target_integrated_lufs": target_lufs,
                                "tolerance_lu": 1.5,
                                "max_true_peak_dbtp": max_true_peak_dbtp
                            }
                        ]
                    }),
                );
                ensure!(!out.is_error, "verify_proposal failed: {:?}", out.content);
                let verified = parse_tool_json(&out)?;
                evidence_id = verified["evidence_id"].as_str().map(ToOwned::to_owned);
                last_verify_json = Some(verified);
            }
            "再計測後の統合ラウドネスが目標 -14 LUFS の許容範囲内に収まり、トゥルーピークが -1.0 dBTP 以下である確認証跡が得られる" =>
            {
                let verified = last_verify_json.as_ref().context("verify result missing")?;
                ensure!(
                    verified["overall_status"] == "pass",
                    "expected PASS verification evidence, got {verified}"
                );
                let after = &verified["results"][0]["after"];
                let after_lufs = after["integrated_lufs"].as_f64().unwrap();
                let after_tp = after["true_peak_dbtp"].as_f64().unwrap();
                ensure!(
                    (after_lufs - target_lufs).abs() <= 1.5,
                    "after integrated_lufs {after_lufs} outside -14 +/- 1.5 LU"
                );
                ensure!(
                    after_tp <= max_true_peak_dbtp,
                    "after true_peak_dbtp {after_tp} exceeded -1.0 dBTP"
                );
            }
            "確認証跡付きの編集提案がチェック用 UI のレビュー待ちへ提出される" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let pid = proposal_id.as_ref().context("proposal not created")?;
                let ev = evidence_id.as_ref().context("evidence_id missing")?;
                let submitted = d.handle_mcp_tool_call(
                    "submit_proposal_for_review",
                    &json!({
                        "proposal_id": pid.0,
                        "evidence_id": ev,
                        "review_note": "目標 -14 LUFS へノーマライズ済み"
                    }),
                );
                ensure!(
                    !submitted.is_error,
                    "submit failed: {:?}",
                    submitted.content
                );
                let status = parse_tool_json(
                    &d.handle_mcp_tool_call("get_review_status", &json!({ "proposal_id": pid.0 })),
                )?;
                ensure!(
                    status["status"] == "pending_review",
                    "expected pending_review, got {status}"
                );
            }
            "確定済みの編集版にクリップと話者音声トラックがある" => {
                let (dir, d) =
                    create_media_daemon_session(false, true, DataDisclosurePolicy::default())?;
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "外部 AI エージェントが有効なカット操作と範囲外の無効な音量設定をひとつの編集提案として送信する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let digest = d.session.revision().state_digest.0.clone();
                let out = d.handle_mcp_tool_call(
                    "propose_edits",
                    &json!({
                        "base_revision": 1,
                        "expected_digests": { "timeline": digest },
                        "summary": "有効カット＋範囲外ゲイン",
                        "operations": [
                            { "op": "clip.set_range", "source_start_us": SECOND, "source_end_us": 3 * SECOND },
                            { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": 99.0 }
                        ]
                    }),
                );
                last_tool_output = Some(out);
            }
            "検証失敗として VALIDATION_FAILED と失敗した操作の理由が返される" =>
            {
                let out = last_tool_output.as_ref().context("expected tool output")?;
                ensure!(out.is_error, "expected VALIDATION_FAILED error output");
                let err_json = parse_tool_json(out)?;
                ensure!(
                    err_json["error"]["code"] == "VALIDATION_FAILED",
                    "expected VALIDATION_FAILED, got {err_json}"
                );
                ensure!(
                    err_json["error"]["operation_index"] == 1,
                    "expected operation_index 1, got {err_json}"
                );
                ensure!(
                    !err_json["error"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .is_empty(),
                    "error message must describe failure reason"
                );
            }
            "カットも音量も変更されず、確定済みの編集版が保持される" => {
                let d = daemon.as_ref().context("daemon not initialized")?;
                ensure!(
                    d.session.revision().number == RevisionNumber(1),
                    "revision must stay 1"
                );
                ensure!(
                    d.session.project().clip
                        == Some(ClipRange {
                            source_start_us: 0,
                            source_end_us: 4 * SECOND
                        }),
                    "clip range must stay unchanged"
                );
                ensure!(
                    (d.session.project().audio[0].gain - 1.0).abs() < 1e-9,
                    "track gain must stay 1.0"
                );
                ensure!(
                    d.session.proposals().is_empty(),
                    "no partial proposal may be staged"
                );
            }
            "プロジェクトのデータ開示ポリシーで映像フレーム画像の外部開示が許可されていない" =>
            {
                let policy = DataDisclosurePolicy {
                    allow_video_frames: false,
                    ..DataDisclosurePolicy::default()
                };
                let (dir, d) = create_media_daemon_session(false, false, policy)?;
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "外部 AI エージェントが知覚ツールで映像フレームの取得を呼び出す" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let out = d.handle_mcp_tool_call(
                    "inspect_video_frame",
                    &json!({ "timestamps_us": [SECOND] }),
                );
                last_tool_output = Some(out);
            }
            "MCP 層が POLICY_DENIED で呼び出しを遮断する" => {
                let out = last_tool_output.as_ref().context("expected tool output")?;
                ensure!(out.is_error, "expected POLICY_DENIED error output");
                let err_json = parse_tool_json(out)?;
                ensure!(
                    err_json["error"]["code"] == "POLICY_DENIED",
                    "expected POLICY_DENIED, got {err_json}"
                );
            }
            "映像フレーム画像は返却されず、プロジェクトの編集版も変わらない" =>
            {
                let out = last_tool_output.as_ref().context("expected tool output")?;
                ensure!(
                    !out.content.iter().any(|block| block["type"] == "image"),
                    "POLICY_DENIED must not return any image block"
                );
                let d = daemon.as_ref().context("daemon not initialized")?;
                ensure!(
                    d.session.revision().number == RevisionNumber(1),
                    "revision must remain 1"
                );
            }
            "編集版 1 に字幕「ボス戦」があるプロジェクトがある" => {
                let s = sample_session("ボス戦")?;
                ensure!(
                    s.revision().number == RevisionNumber(1),
                    "initial revision must be 1"
                );
                session = Some(s);
            }
            "外部 AI エージェントが編集版 1 の参照状態トークンで字幕を「ボス戦開始」に変える編集提案を作成している" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                proposal_id = Some(stage_verified_caption_proposal(s, "ボス戦開始")?);
            }
            "制作者が同じ字幕を「ボス戦・前半」へ直接修正して編集版 2 を確定する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let applied = HumanReviewController::new(s).apply_direct_edit(Edit::Caption {
                    row: 0,
                    id: SUBTITLE_ID.into(),
                    speaker: "話者A".into(),
                    text: "ボス戦・前半".into(),
                })?;
                let (revision, _) = applied.context("direct edit produced no change")?;
                ensure!(
                    revision.number == RevisionNumber(2),
                    "direct edit must advance to revision 2"
                );
            }
            "編集版 1 を前提とした編集提案を承認しようとする" => {
                let s = session.as_mut().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                match HumanReviewController::new(s).accept_proposal(id) {
                    Ok(outcome) => accept_outcome = Some(outcome),
                    Err(error) => last_error = Some(error),
                }
            }
            "参照鮮度の不一致として STALE_REFERENCE が返される" => {
                let error = last_error
                    .as_ref()
                    .context("expected STALE_REFERENCE error")?;
                ensure!(
                    error.code() == "STALE_REFERENCE",
                    "expected STALE_REFERENCE, got {error}"
                );
                ensure!(
                    matches!(
                        error,
                        ProposalError::StaleReference {
                            expected_revision: RevisionNumber(1),
                            current_revision: RevisionNumber(2),
                            ..
                        }
                    ),
                    "unexpected STALE_REFERENCE payload: {error:?}"
                );
            }
            "編集版 2 の字幕「ボス戦・前半」は上書きされず保持される" => {
                let s = session.as_ref().context("session not initialized")?;
                ensure!(
                    s.revision().number == RevisionNumber(2),
                    "revision 2 must remain active"
                );
                ensure!(
                    s.project().captions[0].text == "ボス戦・前半",
                    "revision 2 caption text was overwritten"
                );
            }
            "検証済みで確認待ち状態にある編集提案がある" => {
                let mut s = sample_session("ボス戦")?;
                proposal_id = Some(stage_verified_caption_proposal(&mut s, "ボス戦開始")?);
                session = Some(s);
            }
            "MCP 層に公開されているツール一覧を確認する" => {
                mcp_tools = Some(McpProposalService::exposed_tools());
            }
            "編集提案を確定済み編集版へ昇格させる承認操作は MCP ツールに含まれない" =>
            {
                let tools = mcp_tools.context("MCP tools were not inspected")?;
                ensure!(!tools.is_empty(), "MCP tool list must not be empty");
                ensure!(
                    tools.contains(&"propose_edits")
                        && tools.contains(&"submit_proposal_for_review"),
                    "MCP tool list must expose proposal staging and review submission"
                );
                ensure!(
                    !tools.iter().any(|tool| tool.contains("accept")),
                    "MCP tool list must never expose accept: {tools:?}"
                );
            }
            "制作者がチェック用 UI の人間用承認経路からその編集提案を承認する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                accept_outcome = Some(HumanReviewController::new(s).accept_proposal(id)?);
            }
            "編集提案が新しい編集版として確定し、作業履歴に記録される" =>
            {
                let s = session.as_ref().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                let outcome = accept_outcome.as_ref().context("accept outcome missing")?;
                ensure!(
                    outcome.committed_revision.number == RevisionNumber(2),
                    "accepted proposal must create revision 2"
                );
                ensure!(
                    s.proposal(id).map(|proposal| proposal.status)
                        == Some(ProposalStatus::Accepted),
                    "proposal status must be accepted"
                );
                ensure!(
                    s.history().can_undo(),
                    "accepted proposal must be recorded in EditHistory"
                );
                ensure!(
                    s.project().captions[0].text == "ボス戦開始",
                    "accepted edit was not applied to project"
                );
            }
            "編集版 1 に対する確認待ちの編集提案がある" => {
                let mut s = sample_session("ボス戦")?;
                proposal_id = Some(stage_verified_caption_proposal(&mut s, "ボス戦開始")?);
                session = Some(s);
            }
            "制作者がその編集提案を「開始がまだ少し早い」という理由で却下する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                HumanReviewController::new(s).reject_proposal(id, "開始がまだ少し早い")?;
            }
            "編集提案の状態が却下済みになり、確定済みの編集版 1 は変更されない" =>
            {
                let s = session.as_ref().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                let proposal = s.proposal(id).context("proposal missing")?;
                ensure!(
                    proposal.status == ProposalStatus::Rejected
                        && proposal.reject_reason.as_deref() == Some("開始がまだ少し早い"),
                    "proposal must be rejected with the human reason"
                );
                ensure!(
                    s.revision().number == RevisionNumber(1)
                        && s.project().captions[0].text == "ボス戦"
                        && !s.history().can_undo(),
                    "rejecting a proposal must not modify revision 1"
                );
            }
            "制作者が同じ字幕を対象に「さらに 0.1 秒遅らせてほしい」と注釈を登録する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let annotation_id = HumanReviewController::new(s)
                    .add_annotation(
                        AnnotationTarget::Subtitle {
                            subtitle_id: SUBTITLE_ID.into(),
                        },
                        "さらに 0.1 秒遅らせてほしい",
                        json!({
                            "subtitle_id": SUBTITLE_ID,
                            "text": "ボス戦",
                            "start_us": 12_500_000,
                        }),
                    )
                    .id
                    .clone();
                last_annotation_id = Some(annotation_id);
            }
            "新しい注釈が未解決状態で登録され、依頼内容と対象情報を取得できる" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let expected_id = last_annotation_id
                    .as_ref()
                    .context("annotation was not created")?;
                let mcp = McpProposalService::new(s);
                let open = mcp.read_annotations(true);
                let annotation = open
                    .iter()
                    .find(|item| item.id == *expected_id)
                    .context("new annotation not visible in open annotations")?;
                ensure!(
                    annotation.status == AnnotationStatus::Open,
                    "annotation must be open"
                );
                ensure!(
                    annotation.comment == "さらに 0.1 秒遅らせてほしい",
                    "annotation comment mismatch"
                );
                ensure!(
                    annotation.target
                        == AnnotationTarget::Subtitle {
                            subtitle_id: SUBTITLE_ID.into()
                        },
                    "annotation target mismatch"
                );
            }
            _ => bail!(
                "undefined Gherkin step at line {}: {text}",
                step.position.line
            ),
        }
    }

    Ok(())
}
