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
        ExportJobId, ExportJobStatus, McpProposalService, ProposalError, ProposalId,
        ProposalStatus, ProposeEditsRequest, RevisionNumber, VerificationCheckResult,
        VerificationStatus, linear_gain_to_db,
    },
};
use meditord::{LoadedDaemonSession, tools::ToolCallOutput};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::TempDir;

const FEATURE: &str = "docs/features/mcp-editing.feature";
const DURATION: i64 = 60 * SECOND;
const SUBTITLE_ID: &str = "sub_104";

const PLANNED: [(&str, usize); 4] = [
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
];

#[test]
fn mcp_bdd() -> Result<()> {
    let source = include_str!("../../../../docs/features/mcp-editing.feature");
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
        executed == 12,
        "expected 12 executable mcp-editing scenarios, executed {executed}"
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

fn compile_bdd_mock_whisper(dir: &Path) -> Result<PathBuf> {
    let bin = dir.join(format!("bdd_mock_whisper{}", env::consts::EXE_SUFFIX));
    let src = dir.join("bdd_mock_whisper.rs");
    fs::write(
        &src,
        r#"
use std::fs;
fn main() {
    fs::write(
        "transcript.srt",
        "1\n00:00:00,200 --> 00:00:00,900\n自動文字起こし字幕\n\n2\n00:00:01,500 --> 00:00:02,400\n後半の自動文字起こし\n\n",
    ).unwrap();
}
"#,
    )?;
    let out = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition", "2024"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()?;
    ensure!(
        out.status.success(),
        "failed to compile mock whisper: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(bin)
}

fn compile_bdd_mock_diarizer(dir: &Path) -> Result<PathBuf> {
    let bin = dir.join(format!("bdd_mock_diarize{}", env::consts::EXE_SUFFIX));
    let src = dir.join("bdd_mock_diarize.rs");
    fs::write(
        &src,
        r#"
use std::{env, path::Path};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let has_seg = args.iter().any(|a| a.starts_with("--segmentation.pyannote-model="));
    let has_emb = args.iter().any(|a| a.starts_with("--embedding.model="));
    if !has_seg || !has_emb {
        eprintln!("missing required model flags: {args:?}");
        std::process::exit(2);
    }
    let wav = args.last().expect("wav positional arg");
    if !Path::new(wav).is_file() {
        eprintln!("wav missing: {wav}");
        std::process::exit(3);
    }
    println!("OfflineSpeakerDiarizationConfig(segmentation=..., clustering=...)");
    println!("Started");
    println!("0.100 -- 1.000 speaker_00");
    println!("1.400 -- 2.500 speaker_01");
}
"#,
    )?;
    let out = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition", "2024"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()?;
    ensure!(
        out.status.success(),
        "failed to compile mock diarizer: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(bin)
}

fn compile_bdd_mock_separator(dir: &Path) -> Result<PathBuf> {
    let bin = dir.join(format!("bdd_mock_separate{}", env::consts::EXE_SUFFIX));
    let src = dir.join("bdd_mock_separate.rs");
    fs::write(
        &src,
        r#"
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::Path,
};

fn write_stereo_44k_sine_wav(path: &Path, freq_hz: f64) {
    let channels: u16 = 2;
    let sample_rate: u32 = 44_100;
    let bits_per_sample: u16 = 16;
    let num_frames: u32 = 11_025;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_size = num_frames * u32::from(block_align);
    let riff_size = 36 + data_size;

    let mut file = File::create(path).expect("create stem wav");
    file.write_all(b"RIFF").unwrap();
    file.write_all(&riff_size.to_le_bytes()).unwrap();
    file.write_all(b"WAVE").unwrap();
    file.write_all(b"fmt ").unwrap();
    file.write_all(&16u32.to_le_bytes()).unwrap();
    file.write_all(&1u16.to_le_bytes()).unwrap();
    file.write_all(&channels.to_le_bytes()).unwrap();
    file.write_all(&sample_rate.to_le_bytes()).unwrap();
    file.write_all(&byte_rate.to_le_bytes()).unwrap();
    file.write_all(&block_align.to_le_bytes()).unwrap();
    file.write_all(&bits_per_sample.to_le_bytes()).unwrap();
    file.write_all(b"data").unwrap();
    file.write_all(&data_size.to_le_bytes()).unwrap();

    for i in 0..num_frames {
        let t = f64::from(i) / f64::from(sample_rate);
        let sample = ((2.0 * std::f64::consts::PI * freq_hz * t).sin() * 10_000.0) as i16;
        let bytes = sample.to_le_bytes();
        file.write_all(&bytes).unwrap();
        file.write_all(&bytes).unwrap();
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let find_flag = |prefix: &str| -> Option<String> {
        args.iter()
            .find_map(|a| a.strip_prefix(prefix).map(str::to_owned))
    };
    let Some(vocals_model) = find_flag("--spleeter-vocals=") else {
        eprintln!("missing --spleeter-vocals=: {args:?}");
        std::process::exit(2);
    };
    let Some(accomp_model) = find_flag("--spleeter-accompaniment=") else {
        eprintln!("missing --spleeter-accompaniment=: {args:?}");
        std::process::exit(2);
    };
    let Some(input_wav) = find_flag("--input-wav=") else {
        eprintln!("missing --input-wav=: {args:?}");
        std::process::exit(2);
    };
    let Some(out_vocals) = find_flag("--output-vocals-wav=") else {
        eprintln!("missing --output-vocals-wav=: {args:?}");
        std::process::exit(2);
    };
    let Some(out_accomp) = find_flag("--output-accompaniment-wav=") else {
        eprintln!("missing --output-accompaniment-wav=: {args:?}");
        std::process::exit(2);
    };
    if !Path::new(&vocals_model).is_file() || !Path::new(&accomp_model).is_file() {
        eprintln!("separation model missing");
        std::process::exit(3);
    }
    let bytes = fs::read(&input_wav).expect("read input wav");
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        eprintln!("input wav is not RIFF/WAVE");
        std::process::exit(4);
    }
    write_stereo_44k_sine_wav(Path::new(&out_vocals), 440.0);
    write_stereo_44k_sine_wav(Path::new(&out_accomp), 880.0);
}
"#,
    )?;
    let out = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition", "2024"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()?;
    ensure!(
        out.status.success(),
        "failed to compile mock separator: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(bin)
}

struct LocalMediaMockEnv {
    whisper_bin: PathBuf,
    whisper_model: PathBuf,
    diarize_bin: PathBuf,
    seg_model: PathBuf,
    emb_model: PathBuf,
    separate_bin: PathBuf,
    vocals_model: PathBuf,
    accomp_model: PathBuf,
}

struct LocalMediaJobRuns {
    transcribe: (ToolCallOutput, Value),
    diarize: (ToolCallOutput, Value),
    separate: (ToolCallOutput, Value),
}

fn assert_no_external_urls_or_destinations(value: &Value, label: &str) -> Result<()> {
    const EXTERNAL_SCHEMES: [&str; 8] = [
        "http://", "https://", "ws://", "wss://", "ftp://", "s3://", "gs://", "data:",
    ];
    const DESTINATION_KEYS: [&str; 5] = [
        "upload_url",
        "remote_url",
        "endpoint",
        "destination_url",
        "external_url",
    ];
    match value {
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            for scheme in EXTERNAL_SCHEMES {
                ensure!(
                    !lower.contains(scheme),
                    "{label} unexpectedly contained external URL scheme {scheme}: {s}"
                );
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_external_urls_or_destinations(item, label)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let lower_key = k.to_ascii_lowercase();
                ensure!(
                    !DESTINATION_KEYS.contains(&lower_key.as_str()),
                    "{label} unexpectedly contained destination field {k}"
                );
                assert_no_external_urls_or_destinations(v, label)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

fn create_media_daemon_session_with(
    with_two_tracks: bool,
    with_clip: bool,
    policy: DataDisclosurePolicy,
    customize: impl FnOnce(&mut Project),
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
    customize(&mut project);
    let project_path = dir.path().join("bdd_project.json");
    project.save(&project_path)?;
    let daemon = LoadedDaemonSession::open(&project_path, Some("bdd_proj".into()), policy)?;
    Ok((dir, daemon))
}

fn create_media_daemon_session(
    with_two_tracks: bool,
    with_clip: bool,
    policy: DataDisclosurePolicy,
) -> Result<(TempDir, LoadedDaemonSession)> {
    create_media_daemon_session_with(with_two_tracks, with_clip, policy, |_| {})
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
    let mut v1_path: Option<PathBuf> = None;
    let mut v2_path: Option<PathBuf> = None;
    let mut loaded_v1: Option<Project> = None;
    let mut loaded_v2: Option<Project> = None;
    let mut rollback_entry_add_id: Option<String> = None;
    let mut rollback_entry_trim_id: Option<String> = None;
    let mut last_rollback_json: Option<Value> = None;
    let mut mock_whisper_bin: Option<PathBuf> = None;
    let mut mock_whisper_model: Option<PathBuf> = None;
    let mut local_media_env: Option<LocalMediaMockEnv> = None;
    let mut local_media_runs: Option<LocalMediaJobRuns> = None;
    let mut last_transcribe_json: Option<Value> = None;
    let mut last_separate_out: Option<ToolCallOutput> = None;
    let mut export_mp4_path: Option<PathBuf> = None;
    let mut export_job_id: Option<String> = None;
    let mut finished_export_status: Option<ExportJobStatus> = None;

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
                    tools.len() == 17,
                    "expected 17 DESIGN §2 MCP tools, got {}: {tools:?}",
                    tools.len()
                );
                ensure!(
                    tools.contains(&"propose_edits")
                        && tools.contains(&"submit_proposal_for_review")
                        && tools.contains(&"propose_rollback")
                        && tools.contains(&"run_local_media_job")
                        && tools.contains(&"request_export"),
                    "MCP tool list must expose proposal staging, review submission, and Phase 3 Act tools"
                );
                ensure!(
                    !tools
                        .iter()
                        .any(|tool| tool.contains("accept") || tool.contains("approve")),
                    "MCP tool list must never expose accept/approve: {tools:?}"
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
            "プロジェクト形式 v1 と v2 で保存された既存プロジェクトファイルがある" =>
            {
                let dir = tempfile::tempdir()?;
                let p1 = dir.path().join("legacy_v1.json");
                let p2 = dir.path().join("legacy_v2.json");
                fs::write(
                    &p1,
                    serde_json::to_string_pretty(&json!({
                        "version": 1,
                        "video": "recording.mp4",
                        "audio": [
                            { "path": "voice.wav", "name": "話者A", "offset_us": 100_000, "gain": 0.8 }
                        ],
                        "captions": [
                            { "id": "sub_1", "start_us": 1_200_000, "end_us": 2_400_000, "speaker": "話者A", "text": "v1 字幕" }
                        ]
                    }))?,
                )?;
                fs::write(
                    &p2,
                    serde_json::to_string_pretty(&json!({
                        "version": 2,
                        "video": "recording.mp4",
                        "audio": [
                            { "path": "game.wav", "name": "ゲーム音", "offset_us": 0, "gain": 0.5 },
                            { "path": "voice.wav", "name": "話者A", "offset_us": 50_000, "gain": 1.0 }
                        ],
                        "clip": { "source_start_us": 2_000_000, "source_end_us": 7_000_000 },
                        "captions": [
                            { "id": "sub_2", "start_us": 2_500_000, "end_us": 3_800_000, "speaker": "話者A", "text": "v2 字幕" }
                        ]
                    }))?,
                )?;
                v1_path = Some(p1);
                v2_path = Some(p2);
                _temp_dir = Some(dir);
            }
            "コアが両方のプロジェクトを読み込んで v3 形式で保存し直す" => {
                let p1 = v1_path.as_ref().context("v1 path missing")?;
                let p2 = v2_path.as_ref().context("v2 path missing")?;
                let mut proj1 = Project::load(p1)?;
                let mut proj2 = Project::load(p2)?;
                proj1.save(p1)?;
                proj2.save(p2)?;
                loaded_v1 = Some(Project::load(p1)?);
                loaded_v2 = Some(Project::load(p2)?);
            }
            "既存のクリップ区間・字幕・音声トラック設定が欠落なく v3 モデルへ移行される" =>
            {
                let proj1 = loaded_v1.as_ref().context("loaded v1 missing")?;
                let proj2 = loaded_v2.as_ref().context("loaded v2 missing")?;
                ensure!(
                    proj1.clip.is_none(),
                    "v1 uncut project should remain uncut during migration"
                );
                ensure!(
                    proj1.video_tracks.len() == 1,
                    "v1 migration must populate default main video track"
                );
                ensure!(
                    proj1.captions.len() == 1 && proj1.captions[0].text == "v1 字幕",
                    "v1 captions lost during migration"
                );
                ensure!(
                    proj1.audio.len() == 1 && proj1.audio[0].offset_us == 100_000,
                    "v1 audio track lost during migration"
                );
                ensure!(
                    proj2.clip
                        == Some(ClipRange {
                            source_start_us: 2_000_000,
                            source_end_us: 7_000_000,
                        }),
                    "v2 clip range lost during migration"
                );
                ensure!(
                    proj2.captions.len() == 1 && proj2.captions[0].text == "v2 字幕",
                    "v2 captions lost during migration"
                );
                ensure!(
                    proj2.audio.len() == 2 && proj2.audio[1].name == "話者A",
                    "v2 audio tracks lost during migration"
                );
            }
            "保存後のファイルは形式バージョン 3 になり、元の v1・v2 互換テストの前提を壊さない" =>
            {
                let p1 = v1_path.as_ref().context("v1 path missing")?;
                let p2 = v2_path.as_ref().context("v2 path missing")?;
                let j1: Value = serde_json::from_slice(&fs::read(p1)?)?;
                let j2: Value = serde_json::from_slice(&fs::read(p2)?)?;
                ensure!(j1["version"] == 3, "v1 migrated save must be version 3");
                ensure!(j2["version"] == 3, "v2 migrated save must be version 3");
                ensure!(
                    j1["audio"][0]["path"] == "voice.wav" && j2["audio"][1]["path"] == "voice.wav",
                    "relative media paths must remain preserved after v3 save"
                );
            }
            "複数の見どころクリップと間の無音クリップおよび後続字幕を持つ v3 プロジェクトがある" =>
            {
                let (dir, d) = create_media_daemon_session_with(
                    false,
                    false,
                    DataDisclosurePolicy::default(),
                    |project| {
                        project.captions.push(Caption {
                            id: "sub_after_silence".into(),
                            start_us: 2_800_000,
                            end_us: 3_600_000,
                            speaker: "話者A".into(),
                            text: "無音後の見どころ".into(),
                        });
                    },
                )?;
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "外部 AI エージェントが無音クリップをリップル削除する編集提案を作成し、検証後に人間用承認経路で承認する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let digest = d.session.revision().state_digest.0.clone();
                let prop_out = d.handle_mcp_tool_call(
                    "propose_edits",
                    &json!({
                        "base_revision": 1,
                        "expected_digests": { "timeline": digest },
                        "summary": "複数クリップ構成＋無音リップル削除",
                        "operations": [
                            { "op": "clip.add", "clip_id": "clip_h1", "source_start_us": 0, "source_end_us": SECOND, "timeline_start_us": 0 },
                            { "op": "clip.add", "clip_id": "clip_silence", "source_start_us": SECOND, "source_end_us": 2_500_000, "timeline_start_us": SECOND },
                            { "op": "clip.add", "clip_id": "clip_h2", "source_start_us": 2_500_000, "source_end_us": 4 * SECOND, "timeline_start_us": 2_500_000 },
                            { "op": "clip.delete", "clip_id": "clip_silence", "ripple": true }
                        ]
                    }),
                );
                ensure!(
                    !prop_out.is_error,
                    "propose_edits failed: {:?}",
                    prop_out.content
                );
                let prop = parse_tool_json(&prop_out)?;
                let pid = ProposalId(prop["proposal_id"].as_str().unwrap().to_owned());

                let ver_out = d.handle_mcp_tool_call(
                    "verify_proposal",
                    &json!({
                        "proposal_id": pid.0,
                        "checks": [
                            { "kind": "subtitle_overlap_and_layout" },
                            { "kind": "ffmpeg_graph_dryrun", "range_us": [0, 2_500_000] }
                        ]
                    }),
                );
                ensure!(
                    !ver_out.is_error,
                    "verify_proposal failed: {:?}",
                    ver_out.content
                );
                let verified = parse_tool_json(&ver_out)?;
                ensure!(
                    verified["overall_status"] == "pass",
                    "expected PASS, got {verified}"
                );
                let ev_id = verified["evidence_id"].as_str().unwrap().to_owned();

                let sub_out = d.handle_mcp_tool_call(
                    "submit_proposal_for_review",
                    &json!({ "proposal_id": pid.0, "evidence_id": ev_id, "review_note": "リップル削除確認" }),
                );
                ensure!(!sub_out.is_error, "submit failed: {:?}", sub_out.content);
                accept_outcome =
                    Some(HumanReviewController::new(&mut d.session).accept_proposal(&pid)?);
                proposal_id = Some(pid);
            }
            "無音クリップが取り除かれ、後続のクリップと字幕のタイムライン時刻が削除長だけ前詰めされる" =>
            {
                let d = daemon.as_ref().context("daemon not initialized")?;
                let clips = &d.session.project().video_clips;
                ensure!(
                    clips.len() == 2,
                    "expected 2 clips after ripple delete, got {}",
                    clips.len()
                );
                ensure!(
                    clips[0].id == "clip_h1" && clips[1].id == "clip_h2",
                    "unexpected remaining clip ids: {:?}",
                    clips.iter().map(|c| &c.id).collect::<Vec<_>>()
                );
                ensure!(
                    clips[1].timeline_start_us == SECOND,
                    "clip_h2 should shift from 2.5s to 1.0s, got {}",
                    clips[1].timeline_start_us
                );
                let sub = d
                    .session
                    .project()
                    .captions
                    .iter()
                    .find(|c| c.id == "sub_after_silence")
                    .context("sub_after_silence missing")?;
                ensure!(
                    sub.start_us == 1_300_000 && sub.end_us == 2_100_000,
                    "subtitle should shift by -1.5s to [1.3s, 2.1s), got [{}, {})",
                    sub.start_us,
                    sub.end_us
                );
            }
            "変更後の編集版は新しいリビジョンとして確定し、作業履歴に記録される" =>
            {
                let d = daemon.as_ref().context("daemon not initialized")?;
                let outcome = accept_outcome.as_ref().context("accept outcome missing")?;
                ensure!(
                    outcome.committed_revision.number == RevisionNumber(2)
                        && d.session.revision().number == RevisionNumber(2),
                    "expected committed revision 2"
                );
                ensure!(
                    d.session.history().can_undo(),
                    "accepted ripple edit must be recorded in EditHistory"
                );
            }
            "確定済みの履歴にクリップ追加と独立した字幕変更およびクリップに依存する後続変更がある" =>
            {
                let (dir, mut d) = create_media_daemon_session_with(
                    false,
                    false,
                    DataDisclosurePolicy::default(),
                    |project| {
                        project.captions.push(Caption {
                            id: SUBTITLE_ID.into(),
                            start_us: 2_500_000,
                            end_us: 3_500_000,
                            speaker: "話者A".into(),
                            text: "初期字幕".into(),
                        });
                    },
                )?;

                let commit_ops = |d: &mut LoadedDaemonSession,
                                  summary: &str,
                                  ops: Value|
                 -> Result<String> {
                    let rev = d.session.revision().number.0;
                    let digest = d.session.revision().state_digest.0.clone();
                    let p = parse_tool_json(&d.handle_mcp_tool_call(
                        "propose_edits",
                        &json!({
                            "base_revision": rev,
                            "expected_digests": { "timeline": digest },
                            "summary": summary,
                            "operations": ops
                        }),
                    ))?;
                    let pid = ProposalId(p["proposal_id"].as_str().unwrap().to_owned());
                    let v = parse_tool_json(&d.handle_mcp_tool_call(
                        "verify_proposal",
                        &json!({ "proposal_id": pid.0, "checks": [{ "kind": "subtitle_overlap_and_layout" }] }),
                    ))?;
                    let ev = v["evidence_id"].as_str().unwrap().to_owned();
                    let s = d.handle_mcp_tool_call(
                        "submit_proposal_for_review",
                        &json!({ "proposal_id": pid.0, "evidence_id": ev, "review_note": summary }),
                    );
                    ensure!(!s.is_error, "submit failed: {:?}", s.content);
                    let _ = HumanReviewController::new(&mut d.session).accept_proposal(&pid)?;
                    Ok(d.session
                        .history()
                        .entries()
                        .last()
                        .context("history entry missing")?
                        .id
                        .clone())
                };

                let entry_add = commit_ops(
                    &mut d,
                    "クリップ clip_a を追加",
                    json!([{ "op": "clip.add", "clip_id": "clip_a", "source_start_us": 0, "source_end_us": 2 * SECOND, "timeline_start_us": 0 }]),
                )?;
                let entry_trim = commit_ops(
                    &mut d,
                    "クリップ clip_a を短縮",
                    json!([{ "op": "clip.trim", "clip_id": "clip_a", "source_start_us": 0, "source_end_us": 1_500_000 }]),
                )?;
                let _entry_sub = commit_ops(
                    &mut d,
                    "独立した字幕修正",
                    json!([{ "op": "subtitle.update", "subtitle_id": SUBTITLE_ID, "text": "独立して保持される字幕" }]),
                )?;

                rollback_entry_add_id = Some(entry_add);
                rollback_entry_trim_id = Some(entry_trim);
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "外部 AI エージェントが依存関係のある変更を cascade_with_confirmation で差し戻し照会する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let target_id = rollback_entry_add_id
                    .as_ref()
                    .context("rollback target missing")?;
                let rev = d.session.revision().number.0;
                let out = d.handle_mcp_tool_call(
                    "propose_rollback",
                    &json!({
                        "base_revision": rev,
                        "target_history_entry_id": target_id,
                        "dependency_policy": "cascade_with_confirmation"
                    }),
                );
                ensure!(!out.is_error, "propose_rollback failed: {:?}", out.content);
                last_rollback_json = Some(parse_tool_json(&out)?);
            }
            "影響を受ける後続変更の一覧と明示確認が必要な旨が返される" =>
            {
                let rb = last_rollback_json
                    .as_ref()
                    .context("rollback response missing")?;
                let trim_id = rollback_entry_trim_id
                    .as_ref()
                    .context("trim entry id missing")?;
                ensure!(
                    rb["requires_explicit_confirmation"] == true,
                    "expected requires_explicit_confirmation=true, got {rb}"
                );
                let descendants = rb["impacted_descendants"]
                    .as_array()
                    .context("impacted_descendants missing")?;
                ensure!(
                    descendants
                        .iter()
                        .any(|d| d["history_entry_id"] == trim_id.as_str()),
                    "expected impacted_descendants to include {trim_id}, got {rb}"
                );
            }
            "外部 AI エージェントが独立した変更のみ後続にある変更を preserve_independent で差し戻し提案し、検証後に人間用承認経路で承認する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let trim_id = rollback_entry_trim_id
                    .as_ref()
                    .context("trim entry id missing")?;
                let rev = d.session.revision().number.0;
                let out = d.handle_mcp_tool_call(
                    "propose_rollback",
                    &json!({
                        "base_revision": rev,
                        "target_history_entry_id": trim_id,
                        "dependency_policy": "preserve_independent"
                    }),
                );
                ensure!(
                    !out.is_error,
                    "preserve_independent rollback failed: {:?}",
                    out.content
                );
                let rb = parse_tool_json(&out)?;
                let pid = ProposalId(
                    rb["proposal_id"]
                        .as_str()
                        .context("rollback proposal_id missing")?
                        .to_owned(),
                );
                let ver = parse_tool_json(&d.handle_mcp_tool_call(
                    "verify_proposal",
                    &json!({ "proposal_id": pid.0, "checks": [{ "kind": "subtitle_overlap_and_layout" }] }),
                ))?;
                ensure!(
                    ver["overall_status"] == "pass",
                    "rollback verify failed: {ver}"
                );
                let ev = ver["evidence_id"].as_str().unwrap().to_owned();
                let sub = d.handle_mcp_tool_call(
                    "submit_proposal_for_review",
                    &json!({ "proposal_id": pid.0, "evidence_id": ev, "review_note": "選択的差し戻し" }),
                );
                ensure!(!sub.is_error, "rollback submit failed: {:?}", sub.content);
                accept_outcome =
                    Some(HumanReviewController::new(&mut d.session).accept_proposal(&pid)?);
            }
            "対象変更だけが打ち消され、独立した後続変更は保持されたまま元の変更 ID に紐づく新しい履歴として記録される" =>
            {
                let d = daemon.as_ref().context("daemon not initialized")?;
                let trim_id = rollback_entry_trim_id
                    .as_ref()
                    .context("trim entry id missing")?;
                let clip_a = d
                    .session
                    .project()
                    .video_clips
                    .iter()
                    .find(|c| c.id == "clip_a")
                    .context("clip_a missing")?;
                ensure!(
                    clip_a.source_end_us == 2 * SECOND,
                    "clip_a trim should be rolled back to 2.0s, got {}",
                    clip_a.source_end_us
                );
                let cap = d
                    .session
                    .project()
                    .captions
                    .iter()
                    .find(|c| c.id == SUBTITLE_ID)
                    .context("independent subtitle missing")?;
                ensure!(
                    cap.text == "独立して保持される字幕",
                    "independent subtitle edit must be preserved, got {}",
                    cap.text
                );
                let latest = d
                    .session
                    .history()
                    .entries()
                    .last()
                    .context("latest history entry missing")?;
                ensure!(
                    latest.rollback_of.as_deref() == Some(trim_id.as_str()),
                    "rollback history entry must link rollback_of={trim_id}, got {:?}",
                    latest.rollback_of
                );
            }
            "実況動画と混合音声があるプロジェクトがある" => {
                let (dir, d) =
                    create_media_daemon_session(false, false, DataDisclosurePolicy::default())?;
                let whisper_bin = compile_bdd_mock_whisper(dir.path())?;
                let whisper_model = dir.path().join("mock_whisper.bin");
                fs::write(&whisper_model, b"mock-whisper-model")?;
                let diarize_bin = compile_bdd_mock_diarizer(dir.path())?;
                let seg_model = dir.path().join("mock_seg.onnx");
                let emb_model = dir.path().join("mock_emb.onnx");
                fs::write(&seg_model, b"mock-seg-model")?;
                fs::write(&emb_model, b"mock-emb-model")?;
                let separate_bin = compile_bdd_mock_separator(dir.path())?;
                let vocals_model = dir.path().join("mock_vocals.onnx");
                let accomp_model = dir.path().join("mock_accomp.onnx");
                fs::write(&vocals_model, b"mock-vocals-model")?;
                fs::write(&accomp_model, b"mock-accomp-model")?;
                local_media_env = Some(LocalMediaMockEnv {
                    whisper_bin,
                    whisper_model,
                    diarize_bin,
                    seg_model,
                    emb_model,
                    separate_bin,
                    vocals_model,
                    accomp_model,
                });
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "ローカルメディア処理として自動文字起こし、話者識別、音声分離を実行する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let env_paths = local_media_env
                    .as_ref()
                    .context("local media mock environment missing")?;
                let tr_out = d.handle_mcp_tool_call(
                    "run_local_media_job",
                    &json!({
                        "base_revision": 1,
                        "job_kind": "transcribe",
                        "target_track_id": "track_voice_a",
                        "range_us": [0, 3 * SECOND],
                        "overlap_policy": "ask",
                        "engine_path": env_paths.whisper_bin.to_str().unwrap(),
                        "model_path": env_paths.whisper_model.to_str().unwrap()
                    }),
                );
                ensure!(!tr_out.is_error, "transcribe failed: {:?}", tr_out.content);
                let tr_json = parse_tool_json(&tr_out)?;

                let diarize_out = d.handle_mcp_tool_call(
                    "run_local_media_job",
                    &json!({
                        "base_revision": 1,
                        "job_kind": "diarize",
                        "target_track_id": "track_voice_a",
                        "range_us": [0, 3 * SECOND],
                        "num_speakers": 2,
                        "diarize_engine_path": env_paths.diarize_bin.to_str().unwrap(),
                        "segmentation_model_path": env_paths.seg_model.to_str().unwrap(),
                        "embedding_model_path": env_paths.emb_model.to_str().unwrap()
                    }),
                );
                ensure!(
                    !diarize_out.is_error,
                    "diarize failed: {:?}",
                    diarize_out.content
                );
                let diarize_json = parse_tool_json(&diarize_out)?;

                let sep_out = d.handle_mcp_tool_call(
                    "run_local_media_job",
                    &json!({
                        "base_revision": 1,
                        "job_kind": "separate_audio",
                        "target_track_id": "track_voice_a",
                        "range_us": [0, 3 * SECOND],
                        "separation_engine_path": env_paths.separate_bin.to_str().unwrap(),
                        "vocals_model_path": env_paths.vocals_model.to_str().unwrap(),
                        "accompaniment_model_path": env_paths.accomp_model.to_str().unwrap()
                    }),
                );
                ensure!(
                    !sep_out.is_error,
                    "separate_audio failed: {:?}",
                    sep_out.content
                );
                let sep_json = parse_tool_json(&sep_out)?;

                local_media_runs = Some(LocalMediaJobRuns {
                    transcribe: (tr_out, tr_json),
                    diarize: (diarize_out, diarize_json),
                    separate: (sep_out, sep_json),
                });
            }
            "それらの処理はローカル PC 内で実行される" => {
                let runs = local_media_runs
                    .as_ref()
                    .context("local media job outputs missing")?;
                let d = daemon.as_ref().context("daemon not initialized")?;

                for (expected_kind, (_, payload)) in [
                    ("transcribe", &runs.transcribe),
                    ("diarize", &runs.diarize),
                    ("separate_audio", &runs.separate),
                ] {
                    ensure!(
                        payload["job_kind"] == expected_kind,
                        "expected job_kind {expected_kind}, got {payload}"
                    );
                    ensure!(
                        payload["host"] == "local-pc",
                        "expected host local-pc for {expected_kind}, got {payload}"
                    );
                    ensure!(
                        payload["status"] == "succeeded",
                        "expected status succeeded for {expected_kind}, got {payload}"
                    );
                }

                let tr_utterances = runs.transcribe.1["generated_utterances"]
                    .as_array()
                    .context("transcribe generated_utterances missing")?;
                ensure!(
                    tr_utterances.len() == 2,
                    "expected 2 transcribed utterances, got {}",
                    tr_utterances.len()
                );

                ensure!(
                    runs.diarize.1["speaker_count"] == 2,
                    "expected 2 speakers from diarize, got {}",
                    runs.diarize.1
                );
                let diarized_utts = runs.diarize.1["generated_utterances"]
                    .as_array()
                    .context("diarize generated_utterances missing")?;
                ensure!(
                    diarized_utts.len() == 2
                        && diarized_utts[0]["speaker"] == "speaker_00"
                        && diarized_utts[1]["speaker"] == "speaker_01",
                    "expected 2 distinct speakers assigned to utterances, got {diarized_utts:?}"
                );

                let stems = runs.separate.1["stems"]
                    .as_array()
                    .context("separate_audio stems missing")?;
                ensure!(
                    stems.len() == 2,
                    "expected 2 separated stems, got {}",
                    stems.len()
                );
                for stem in stems {
                    let path = stem["path"].as_str().context("stem path missing")?;
                    ensure!(
                        Path::new(path).is_file(),
                        "separated stem file missing: {path}"
                    );
                }
                let track_names: Vec<&str> = d
                    .session
                    .project()
                    .audio
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect();
                ensure!(
                    track_names.contains(&"track_voice_a_vocals")
                        && track_names.contains(&"track_voice_a_accompaniment"),
                    "separated stem tracks not registered: {track_names:?}"
                );
            }
            "生の映像ファイルや音声ファイルは外部 AI エージェントへ送信されない" =>
            {
                let runs = local_media_runs
                    .as_ref()
                    .context("local media job outputs missing")?;
                let root = _temp_dir.as_ref().context("temp dir missing")?.path();

                for (label, (out, payload)) in [
                    ("transcribe", &runs.transcribe),
                    ("diarize", &runs.diarize),
                    ("separate_audio", &runs.separate),
                ] {
                    ensure!(
                        out.content.iter().all(|block| block["type"] == "text"),
                        "{label} output must contain only text metadata blocks, got {:?}",
                        out.content
                    );
                    assert_no_external_urls_or_destinations(payload, label)?;
                }

                let stems = runs.separate.1["stems"]
                    .as_array()
                    .context("separate_audio stems missing")?;
                for stem in stems {
                    let path_str = stem["path"].as_str().context("stem path missing")?;
                    let path = Path::new(path_str);
                    ensure!(
                        path.is_absolute() && path.starts_with(root) && path.is_file(),
                        "stem path must be a local file inside the workspace temp dir, got {path_str}"
                    );
                }
            }
            "話者音声トラックと人手で編集済みの字幕があるプロジェクトがある" =>
            {
                let (dir, d) = create_media_daemon_session_with(
                    false,
                    false,
                    DataDisclosurePolicy::default(),
                    |project| {
                        project.captions.push(Caption {
                            id: "sub_human_edited".into(),
                            start_us: 100_000,
                            end_us: 1_000_000,
                            speaker: "track_voice_a".into(),
                            text: "人手で編集済みの字幕".into(),
                        });
                        project.edited_caption_ids.insert("sub_human_edited".into());
                    },
                )?;
                let engine = compile_bdd_mock_whisper(dir.path())?;
                let model = dir.path().join("mock_model.bin");
                fs::write(&model, b"mock-whisper-model")?;
                mock_whisper_bin = Some(engine);
                mock_whisper_model = Some(model);
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "外部 AI エージェントが overlap_policy を ask にしてローカル文字起こしジョブを実行する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let engine = mock_whisper_bin.as_ref().context("mock whisper missing")?;
                let model = mock_whisper_model.as_ref().context("mock model missing")?;
                let out = d.handle_mcp_tool_call(
                    "run_local_media_job",
                    &json!({
                        "base_revision": 1,
                        "job_kind": "transcribe",
                        "target_track_id": "track_voice_a",
                        "range_us": [0, 3 * SECOND],
                        "overlap_policy": "ask",
                        "engine_path": engine.to_str().unwrap(),
                        "model_path": model.to_str().unwrap()
                    }),
                );
                ensure!(!out.is_error, "transcribe ask failed: {:?}", out.content);
                last_transcribe_json = Some(parse_tool_json(&out)?);
            }
            "編集済み字幕を上書きせず needs_conflict_resolution と衝突字幕一覧が返される" =>
            {
                let res = last_transcribe_json
                    .as_ref()
                    .context("transcribe ask response missing")?;
                ensure!(
                    res["status"] == "needs_conflict_resolution",
                    "expected needs_conflict_resolution, got {res}"
                );
                ensure!(
                    res["host"] == "local-pc",
                    "expected local-pc host, got {res}"
                );
                let conflicts = res["conflicting_subtitles"]
                    .as_array()
                    .context("conflicting_subtitles missing")?;
                ensure!(
                    conflicts
                        .iter()
                        .any(|c| c["subtitle_id"] == "sub_human_edited"),
                    "expected sub_human_edited in conflicts, got {res}"
                );
            }
            "外部 AI エージェントが overlap_policy を keep_edited_subtitles にして再実行し、音声分離ジョブも呼び出す" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let engine = mock_whisper_bin.as_ref().context("mock whisper missing")?;
                let model = mock_whisper_model.as_ref().context("mock model missing")?;
                let out = d.handle_mcp_tool_call(
                    "run_local_media_job",
                    &json!({
                        "base_revision": 1,
                        "job_kind": "transcribe",
                        "target_track_id": "track_voice_a",
                        "range_us": [0, 3 * SECOND],
                        "overlap_policy": "keep_edited_subtitles",
                        "engine_path": engine.to_str().unwrap(),
                        "model_path": model.to_str().unwrap()
                    }),
                );
                ensure!(!out.is_error, "transcribe keep failed: {:?}", out.content);
                last_transcribe_json = Some(parse_tool_json(&out)?);
                last_separate_out = Some(d.handle_mcp_tool_call(
                    "run_local_media_job",
                    &json!({ "base_revision": 1, "job_kind": "separate_audio" }),
                ));
            }
            "ローカル PC 内で文字起こし結果が生成されて編集済み字幕は保持され、音声分離は UNSUPPORTED の構造化エラーで拒否される" =>
            {
                let res = last_transcribe_json
                    .as_ref()
                    .context("transcribe keep response missing")?;
                ensure!(
                    res["status"] == "succeeded",
                    "expected succeeded, got {res}"
                );
                ensure!(
                    res["host"] == "local-pc",
                    "expected local-pc host, got {res}"
                );
                let utts = res["generated_utterances"]
                    .as_array()
                    .context("generated_utterances missing")?;
                ensure!(
                    utts.len() == 1 && utts[0]["text"] == "後半の自動文字起こし",
                    "overlapping utterance should be filtered while keeping non-overlapping utterance, got {utts:?}"
                );
                let d = daemon.as_ref().context("daemon not initialized")?;
                ensure!(
                    d.session.project().captions[0].text == "人手で編集済みの字幕",
                    "edited subtitle must remain intact"
                );
                let sep = last_separate_out
                    .as_ref()
                    .context("separate_audio output missing")?;
                ensure!(sep.is_error, "separate_audio must fail with UNSUPPORTED");
                let sep_json = parse_tool_json(sep)?;
                ensure!(
                    sep_json["error"]["code"] == "UNSUPPORTED",
                    "expected UNSUPPORTED code for separate_audio, got {sep_json}"
                );
            }
            "確定済みの編集版 1 と未確定の編集提案があるプロジェクトがある" =>
            {
                let (dir, mut d) = create_media_daemon_session_with(
                    false,
                    false,
                    DataDisclosurePolicy::default(),
                    |project| {
                        project.captions.push(Caption {
                            id: "sub_exp".into(),
                            start_us: 200_000,
                            end_us: 1_500_000,
                            speaker: "話者A".into(),
                            text: "書き出し字幕".into(),
                        });
                    },
                )?;
                let digest = d.session.revision().state_digest.0.clone();
                let prop_out = d.handle_mcp_tool_call(
                    "propose_edits",
                    &json!({
                        "base_revision": 1,
                        "expected_digests": { "timeline": digest },
                        "summary": "未確定の字幕変更",
                        "operations": [
                            { "op": "subtitle.update", "subtitle_id": "sub_exp", "text": "未確定テキスト" }
                        ]
                    }),
                );
                ensure!(
                    !prop_out.is_error,
                    "propose_edits failed: {:?}",
                    prop_out.content
                );
                let prop = parse_tool_json(&prop_out)?;
                proposal_id = Some(ProposalId(prop["proposal_id"].as_str().unwrap().to_owned()));
                export_mp4_path = Some(dir.path().join("bdd_export.mp4"));
                _temp_dir = Some(dir);
                daemon = Some(d);
            }
            "外部 AI エージェントが未確定の編集提案を対象に書き出しを依頼する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let pid = proposal_id.as_ref().context("proposal_id missing")?;
                let out_path = export_mp4_path.as_ref().context("export path missing")?;
                last_tool_output = Some(d.handle_mcp_tool_call(
                    "request_export",
                    &json!({
                        "target": { "kind": "proposal", "proposal_id": pid.0 },
                        "committed_revision": 1,
                        "output_path": out_path.to_str().unwrap()
                    }),
                ));
            }
            "確定済み編集版のみ許可される旨の検証エラーで拒否される" => {
                let out = last_tool_output
                    .as_ref()
                    .context("request_export proposal output missing")?;
                ensure!(out.is_error, "request_export on proposal must be rejected");
                let err_json = parse_tool_json(out)?;
                ensure!(
                    err_json["error"]["code"] == "VALIDATION_FAILED",
                    "expected VALIDATION_FAILED, got {err_json}"
                );
            }
            "外部 AI エージェントが確定済みの編集版 1 を confirm_before_export で書き出し依頼する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let out_path = export_mp4_path.as_ref().context("export path missing")?;
                let out = d.handle_mcp_tool_call(
                    "request_export",
                    &json!({
                        "committed_revision": 1,
                        "output_path": out_path.to_str().unwrap(),
                        "preset": "standard",
                        "aspect_ratio": "16:9",
                        "burn_subtitles": true,
                        "approval_mode": "confirm_before_export"
                    }),
                );
                ensure!(
                    !out.is_error,
                    "request_export committed failed: {:?}",
                    out.content
                );
                last_tool_output = Some(out);
            }
            "書き出しジョブは pending_user_approval で待機し、承認前は MP4 ファイルが生成されない" =>
            {
                let out = last_tool_output
                    .as_ref()
                    .context("request_export output missing")?;
                let req = parse_tool_json(out)?;
                ensure!(
                    req["status"] == "pending_user_approval",
                    "expected pending_user_approval, got {req}"
                );
                ensure!(req["locked_revision"] == 1, "expected locked_revision=1");
                let out_path = export_mp4_path.as_ref().context("export path missing")?;
                ensure!(
                    !out_path.exists(),
                    "MP4 must not exist before human approval"
                );
                export_job_id = Some(
                    req["export_job_id"]
                        .as_str()
                        .context("export_job_id missing")?
                        .to_owned(),
                );
            }
            "制作者が人間用承認経路からその書き出しジョブを承認して実行する" =>
            {
                let d = daemon.as_mut().context("daemon not initialized")?;
                let job_id = export_job_id.as_ref().context("export_job_id missing")?;
                let mut human = HumanReviewController::new(&mut d.session);
                let finished = human.approve_export_job(&ExportJobId(job_id.clone()), None)?;
                finished_export_status = Some(finished.status);
            }
            "確定済みの編集版 1 に固定された字幕焼き込み MP4 が生成され、ジョブが succeeded になる" =>
            {
                ensure!(
                    finished_export_status == Some(ExportJobStatus::Succeeded),
                    "expected Succeeded export status, got {:?}",
                    finished_export_status
                );
                let out_path = export_mp4_path.as_ref().context("export path missing")?;
                ensure!(out_path.is_file(), "exported MP4 file missing");
                let probed = meditord::media::probe_video_info(out_path)?;
                ensure!(
                    probed.width > 0 && probed.height > 0 && probed.duration_us > 0,
                    "invalid exported MP4: {probed:?}"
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
