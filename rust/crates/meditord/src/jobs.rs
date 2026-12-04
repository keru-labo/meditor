//! Local media jobs (`run_local_media_job`): transcription, speaker diarization, audio source separation, and proxy generation.

use crate::{
    media::{self, TimeBasis},
    tools::{ToolCallOutput, ToolError, parse_range_us},
};
use anyhow::{Context, Result, bail, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    project::{Caption, ProxyMetadata, SECOND, Track, import_srt},
    proposal::{McpProposalService, RevisionNumber},
    sha256::sha256_file,
    transcription,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

pub(crate) fn handle_run_local_media_job(
    mcp: &mut McpProposalService<'_>,
    args: &Value,
) -> ToolCallOutput {
    if let Some(base_rev) = args.get("base_revision").and_then(Value::as_u64) {
        let current = mcp.current_revision().number;
        if RevisionNumber(base_rev) != current {
            return ToolCallOutput::err_json(
                ToolError::new(
                    "STALE_REFERENCE",
                    "参照した編集版が古いためローカルメディア処理を開始できません。",
                )
                .with_detail("expected_revision", json!(base_rev))
                .with_detail("current_revision", json!(current.0)),
            );
        }
    }

    let Some(job_kind) = args.get("job_kind").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "run_local_media_job には job_kind (transcribe / diarize / generate_proxy / separate_audio) が必須です",
        ));
    };

    match job_kind {
        "transcribe" => run_transcribe_job(mcp, args),
        "diarize" => run_diarize_job(mcp, args),
        "generate_proxy" => run_generate_proxy_job(mcp, args),
        "separate_audio" => run_separate_audio_job(mcp, args),
        other => ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            format!(
                "未対応の job_kind です: {other} (transcribe / diarize / generate_proxy / separate_audio)"
            ),
        )),
    }
}

struct ResolvedAudioTarget {
    req_start: i64,
    req_end: i64,
    src_start: i64,
    src_end: i64,
    source_media_path: PathBuf,
    track_offset_us: i64,
    resolved_track_label: String,
}

fn resolve_audio_target(
    mcp: &McpProposalService<'_>,
    args: &Value,
    missing_media_subject: &str,
) -> std::result::Result<ResolvedAudioTarget, ToolError> {
    let range_opt = parse_range_us(args, "range_us")?;
    let time_basis = match args.get("time_basis").and_then(Value::as_str) {
        None | Some("timeline") => TimeBasis::Timeline,
        Some("source") => TimeBasis::Source,
        Some(other) => {
            return Err(ToolError::new(
                "VALIDATION_FAILED",
                format!("不正な time_basis です: {other}"),
            ));
        }
    };

    let project = mcp.project();
    let duration_us = mcp.duration_us();
    let ([req_start, req_end], [src_start, src_end]) =
        media::resolve_range_us(project, duration_us, time_basis, range_opt)
            .map_err(|err| ToolError::new("OUT_OF_BOUNDS", err.to_string()))?;

    let target_track_id = args.get("target_track_id").and_then(Value::as_str);
    let (source_media_path, track_offset_us, resolved_track_label) = match target_track_id {
        Some(tid) if tid != "video" => {
            let Some(track) = project.audio.iter().find(|t| t.name == tid) else {
                return Err(ToolError::new(
                    "VALIDATION_FAILED",
                    format!("対象の音声トラックが見つかりません: {tid}"),
                ));
            };
            (track.path.clone(), track.offset_us, tid.to_owned())
        }
        Some(_) => (project.video.clone(), 0, "video".to_owned()),
        None => {
            if let Some(first) = project.audio.first() {
                (first.path.clone(), first.offset_us, first.name.clone())
            } else {
                (project.video.clone(), 0, "video".to_owned())
            }
        }
    };

    if !source_media_path.is_file() {
        return Err(ToolError::new(
            "MEDIA_UNAVAILABLE",
            format!(
                "{missing_media_subject}対象の音声ファイルが見つかりません: {}",
                source_media_path.display()
            ),
        ));
    }

    Ok(ResolvedAudioTarget {
        req_start,
        req_end,
        src_start,
        src_end,
        source_media_path,
        track_offset_us,
        resolved_track_label,
    })
}

fn resolve_arg_or_env_path(args: &Value, arg_key: &str, env_key: &str) -> Option<PathBuf> {
    args.get(arg_key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os(env_key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DiarizeClustering {
    Default,
    NumSpeakers(u32),
    Threshold(f64),
}

struct DiarizeParams {
    clustering: DiarizeClustering,
    speaker_names: Vec<String>,
}

fn parse_diarize_params(args: &Value) -> std::result::Result<DiarizeParams, ToolError> {
    let num_speakers = match args.get("num_speakers") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let Some(n) = v.as_i64() else {
                return Err(ToolError::new(
                    "VALIDATION_FAILED",
                    "num_speakers は 1 以上の整数で指定してください",
                ));
            };
            if n < 1 || n > i64::from(u32::MAX) {
                return Err(ToolError::new(
                    "VALIDATION_FAILED",
                    format!("num_speakers は 1 以上で指定してください: {n}"),
                ));
            }
            Some(n as u32)
        }
    };

    let cluster_threshold = match args.get("cluster_threshold") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let Some(t) = v.as_f64().filter(|t| t.is_finite()) else {
                return Err(ToolError::new(
                    "VALIDATION_FAILED",
                    "cluster_threshold は 0.0〜1.0 の数値で指定してください",
                ));
            };
            if !(0.0..=1.0).contains(&t) {
                return Err(ToolError::new(
                    "VALIDATION_FAILED",
                    format!("cluster_threshold は 0.0〜1.0 の範囲で指定してください: {t}"),
                ));
            }
            Some(t)
        }
    };

    let speaker_names = match args.get("speaker_names") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err(ToolError::new(
                        "VALIDATION_FAILED",
                        "speaker_names は文字列配列で指定してください",
                    ));
                };
                names.push(name.to_owned());
            }
            names
        }
        Some(_) => {
            return Err(ToolError::new(
                "VALIDATION_FAILED",
                "speaker_names は文字列配列で指定してください",
            ));
        }
    };

    let clustering = match (num_speakers, cluster_threshold) {
        (Some(n), _) => DiarizeClustering::NumSpeakers(n),
        (None, Some(t)) => DiarizeClustering::Threshold(t),
        (None, None) => DiarizeClustering::Default,
    };

    Ok(DiarizeParams {
        clustering,
        speaker_names,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiarizationSegment {
    speaker_index: usize,
    speaker: String,
    start_us: i64,
    end_us: i64,
}

fn diarization_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d+(?:\.\d+)?)\s+--\s+(\d+(?:\.\d+)?)\s+speaker_(\d+)$")
            .expect("valid diarization line regex")
    })
}

fn parse_diarization_stdout(
    stdout: &str,
    req_start: i64,
    req_end: i64,
    speaker_names: &[String],
) -> Vec<DiarizationSegment> {
    let re = diarization_line_regex();
    let mut segments = Vec::new();
    for line in stdout.lines() {
        let Some(caps) = re.captures(line.trim()) else {
            continue;
        };
        let Ok(start_secs) = caps[1].parse::<f64>() else {
            continue;
        };
        let Ok(end_secs) = caps[2].parse::<f64>() else {
            continue;
        };
        if !start_secs.is_finite() || !end_secs.is_finite() {
            continue;
        }
        let raw_idx = &caps[3];
        let Ok(speaker_index) = raw_idx.parse::<usize>() else {
            continue;
        };
        let raw_start_us = (start_secs * SECOND as f64).round() as i64;
        let raw_end_us = (end_secs * SECOND as f64).round() as i64;
        if raw_start_us >= raw_end_us {
            continue;
        }
        let start_us = raw_start_us.saturating_add(req_start);
        let end_us = raw_end_us.saturating_add(req_start).min(req_end);
        if start_us >= end_us {
            continue;
        }
        let speaker = speaker_names
            .get(speaker_index)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("speaker_{raw_idx}"));
        segments.push(DiarizationSegment {
            speaker_index,
            speaker,
            start_us,
            end_us,
        });
    }
    segments
}

fn assign_speakers_by_max_overlap(
    utterances: &[Caption],
    segments: &[DiarizationSegment],
) -> Vec<Caption> {
    utterances
        .iter()
        .map(|utt| {
            let mut overlaps: BTreeMap<usize, (i64, &str)> = BTreeMap::new();
            for seg in segments {
                let overlap = utt.end_us.min(seg.end_us) - utt.start_us.max(seg.start_us);
                if overlap > 0 {
                    let entry = overlaps
                        .entry(seg.speaker_index)
                        .or_insert((0, seg.speaker.as_str()));
                    entry.0 = entry.0.saturating_add(overlap);
                }
            }
            let mut best: Option<(i64, &str)> = None;
            for (total_overlap, speaker) in overlaps.values().copied() {
                if best.is_none_or(|(best_overlap, _)| total_overlap > best_overlap) {
                    best = Some((total_overlap, speaker));
                }
            }
            let mut updated = utt.clone();
            if let Some((_, speaker)) = best {
                updated.speaker = speaker.to_owned();
            }
            updated
        })
        .collect()
}

#[cfg(not(windows))]
fn configure_sherpa_library_path(cmd: &mut Command, engine: &Path) {
    let abs_engine = std::path::absolute(engine).unwrap_or_else(|_| engine.to_path_buf());
    let Some(lib_dir) = abs_engine
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("lib"))
        .filter(|p| p.is_dir())
    else {
        return;
    };
    let mut paths = vec![lib_dir];
    if let Some(existing) = env::var_os("LD_LIBRARY_PATH") {
        paths.extend(env::split_paths(&existing));
    }
    if let Ok(joined) = env::join_paths(paths) {
        cmd.env("LD_LIBRARY_PATH", joined);
    }
}

#[cfg(windows)]
fn configure_sherpa_library_path(_cmd: &mut Command, _engine: &Path) {}

fn prefixed_path_arg(prefix: &str, path: &Path) -> OsString {
    let mut arg = OsString::from(prefix);
    arg.push(path);
    arg
}

fn new_sherpa_command(engine: &Path) -> Command {
    let mut cmd = Command::new(engine);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    configure_sherpa_library_path(&mut cmd, engine);
    cmd
}

fn run_diarize_cli(
    engine: &Path,
    segmentation_model: &Path,
    embedding_model: &Path,
    clustering: DiarizeClustering,
    slice_wav: &Path,
) -> Result<String> {
    let mut cmd = new_sherpa_command(engine);
    cmd.arg(prefixed_path_arg(
        "--segmentation.pyannote-model=",
        segmentation_model,
    ))
    .arg(prefixed_path_arg("--embedding.model=", embedding_model));

    match clustering {
        DiarizeClustering::NumSpeakers(n) => {
            cmd.arg(format!("--clustering.num-clusters={n}"));
        }
        DiarizeClustering::Threshold(t) => {
            cmd.arg(format!("--clustering.cluster-threshold={t}"));
        }
        DiarizeClustering::Default => {}
    }

    let output = cmd
        .arg(slice_wav)
        .stdin(Stdio::null())
        .output()
        .context("話者識別エンジンを起動できません")?;
    if !output.status.success() {
        bail!(
            "話者識別エンジンの実行に失敗しました ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_separate_cli(
    engine: &Path,
    vocals_model: &Path,
    accompaniment_model: &Path,
    input_wav: &Path,
    output_vocals_wav: &Path,
    output_accompaniment_wav: &Path,
) -> Result<()> {
    let mut cmd = new_sherpa_command(engine);
    let output = cmd
        .arg(prefixed_path_arg("--spleeter-vocals=", vocals_model))
        .arg(prefixed_path_arg(
            "--spleeter-accompaniment=",
            accompaniment_model,
        ))
        .arg(prefixed_path_arg("--input-wav=", input_wav))
        .arg(prefixed_path_arg("--output-vocals-wav=", output_vocals_wav))
        .arg(prefixed_path_arg(
            "--output-accompaniment-wav=",
            output_accompaniment_wav,
        ))
        .stdin(Stdio::null())
        .output()
        .context("音声分離エンジンを起動できません")?;
    if !output.status.success() {
        bail!(
            "音声分離エンジンの実行に失敗しました ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    ensure!(
        output_vocals_wav.is_file() && output_accompaniment_wav.is_file(),
        "音声分離エンジンが出力 WAV ファイルを生成しませんでした"
    );
    Ok(())
}

fn move_file_into_place(src: &Path, dst: &Path) -> Result<()> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("出力先フォルダーを作成できません: {}", parent.display()))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("配置用一時ファイルを作成できません: {}", parent.display()))?;
    let mut reader = fs::File::open(src)
        .with_context(|| format!("分離済みファイルを開けません: {}", src.display()))?;
    io::copy(&mut reader, staged.as_file_mut()).with_context(|| {
        format!(
            "分離済みファイルを配置先へ書き込めません: {}",
            dst.display()
        )
    })?;
    staged
        .persist(dst)
        .map_err(|err| err.error)
        .with_context(|| format!("分離済みファイルを確定できません: {}", dst.display()))?;
    let _ = fs::remove_file(src);
    Ok(())
}

fn run_separate_audio_job(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let engine_path =
        resolve_arg_or_env_path(args, "separation_engine_path", "MEDITOR_SEPARATION_CLI");
    let vocals_model_path =
        resolve_arg_or_env_path(args, "vocals_model_path", "MEDITOR_SEPARATION_VOCALS_MODEL");
    let accompaniment_model_path = resolve_arg_or_env_path(
        args,
        "accompaniment_model_path",
        "MEDITOR_SEPARATION_ACCOMPANIMENT_MODEL",
    );

    let (Some(engine), Some(vocals_model), Some(accompaniment_model)) =
        (engine_path, vocals_model_path, accompaniment_model_path)
    else {
        return ToolCallOutput::err_json(
            ToolError::new(
                "UNSUPPORTED",
                "音声分離 (separate_audio) のローカルバックエンドが未設定のため実行できません。sherpa-onnx-offline-source-separation と spleeter モデル (separation_engine_path/vocals_model_path/accompaniment_model_path または MEDITOR_SEPARATION_CLI/MEDITOR_SEPARATION_VOCALS_MODEL/MEDITOR_SEPARATION_ACCOMPANIMENT_MODEL) を設定してください。",
            )
            .with_detail("job_kind", json!("separate_audio"))
            .with_detail("status", json!("unsupported")),
        );
    };

    for (label, path) in [
        ("音声分離エンジン", &engine),
        ("ボーカル分離モデル", &vocals_model),
        ("伴奏分離モデル", &accompaniment_model),
    ] {
        if !path.is_file() {
            return ToolCallOutput::err_json(
                ToolError::new(
                    "MEDIA_UNAVAILABLE",
                    format!("{label}が見つかりません: {}", path.display()),
                )
                .with_detail("job_kind", json!("separate_audio")),
            );
        }
    }

    let requested_output_dir = match args.get("output_dir") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(PathBuf::from(s)),
        Some(_) => {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                "output_dir は空でないパス文字列で指定してください",
            ));
        }
    };

    let target = match resolve_audio_target(mcp, args, "音声分離") {
        Ok(t) => t,
        Err(err) => return ToolCallOutput::err_json(err),
    };

    let workdir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new(
                "MEDIA_UNAVAILABLE",
                format!("音声分離用一時フォルダーを作成できません: {err}"),
            ));
        }
    };
    let slice_wav = workdir.path().join("slice_44k_stereo.wav");
    let tmp_vocals_wav = workdir.path().join("vocals.wav");
    let tmp_accompaniment_wav = workdir.path().join("accompaniment.wav");

    if let Err(err) = extract_stereo_44k_slice(
        &target.source_media_path,
        (target.src_start - target.track_offset_us).max(0),
        (target.src_end - target.src_start).max(1),
        &slice_wav,
    ) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    if let Err(err) = run_separate_cli(
        &engine,
        &vocals_model,
        &accompaniment_model,
        &slice_wav,
        &tmp_vocals_wav,
        &tmp_accompaniment_wav,
    ) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let dest_dir = requested_output_dir.unwrap_or_else(|| {
        target
            .source_media_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    });
    let source_stem = target
        .source_media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("audio");
    let vocals_dest = dest_dir.join(format!("{source_stem}.vocals.wav"));
    let accompaniment_dest = dest_dir.join(format!("{source_stem}.accompaniment.wav"));

    if let Err(err) = move_file_into_place(&tmp_vocals_wav, &vocals_dest)
        .and_then(|()| move_file_into_place(&tmp_accompaniment_wav, &accompaniment_dest))
    {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let vocals_track_name = format!("{}_vocals", target.resolved_track_label);
    let accompaniment_track_name = format!("{}_accompaniment", target.resolved_track_label);
    mcp.record_separated_tracks(vec![
        Track {
            path: vocals_dest.clone(),
            name: vocals_track_name.clone(),
            offset_us: target.req_start,
            gain: 1.0,
        },
        Track {
            path: accompaniment_dest.clone(),
            name: accompaniment_track_name.clone(),
            offset_us: target.req_start,
            gain: 1.0,
        },
    ]);

    let job_id = mcp.allocate_job_id();
    ToolCallOutput::ok_json(json!({
        "job_id": job_id,
        "job_kind": "separate_audio",
        "host": "local-pc",
        "status": "succeeded",
        "range_us": [target.req_start, target.req_end],
        "target_track_id": target.resolved_track_label,
        "stems": [
            {
                "kind": "vocals",
                "path": vocals_dest.display().to_string(),
                "track_name": vocals_track_name,
            },
            {
                "kind": "accompaniment",
                "path": accompaniment_dest.display().to_string(),
                "track_name": accompaniment_track_name,
            },
        ],
    }))
}

fn run_diarize_job(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let params = match parse_diarize_params(args) {
        Ok(p) => p,
        Err(err) => return ToolCallOutput::err_json(err),
    };

    let target = match resolve_audio_target(mcp, args, "話者識別") {
        Ok(t) => t,
        Err(err) => return ToolCallOutput::err_json(err),
    };

    let engine_path = resolve_arg_or_env_path(args, "diarize_engine_path", "MEDITOR_DIARIZE_CLI");
    let seg_model_path = resolve_arg_or_env_path(
        args,
        "segmentation_model_path",
        "MEDITOR_DIARIZE_SEGMENTATION_MODEL",
    );
    let emb_model_path = resolve_arg_or_env_path(
        args,
        "embedding_model_path",
        "MEDITOR_DIARIZE_EMBEDDING_MODEL",
    );

    let (Some(engine), Some(seg_model), Some(emb_model)) =
        (engine_path, seg_model_path, emb_model_path)
    else {
        return ToolCallOutput::err_json(
            ToolError::new(
                "MEDIA_UNAVAILABLE",
                "ローカル話者識別には sherpa-onnx-offline-speaker-diarization とモデルファイル (diarize_engine_path/segmentation_model_path/embedding_model_path または MEDITOR_DIARIZE_CLI/MEDITOR_DIARIZE_SEGMENTATION_MODEL/MEDITOR_DIARIZE_EMBEDDING_MODEL) が必要です。",
            )
            .with_detail("job_kind", json!("diarize")),
        );
    };

    for (label, path) in [
        ("話者識別エンジン", &engine),
        ("セグメンテーションモデル", &seg_model),
        ("話者埋め込みモデル", &emb_model),
    ] {
        if !path.is_file() {
            return ToolCallOutput::err_json(
                ToolError::new(
                    "MEDIA_UNAVAILABLE",
                    format!("{label}が見つかりません: {}", path.display()),
                )
                .with_detail("job_kind", json!("diarize")),
            );
        }
    }

    let Some(base_utterances) = mcp
        .latest_local_transcription()
        .filter(|utterances| !utterances.is_empty())
        .map(<[Caption]>::to_vec)
    else {
        return ToolCallOutput::err_json(
            ToolError::new(
                "VALIDATION_FAILED",
                "話者識別の前提となるローカル文字起こし結果がありません。先に job_kind: \"transcribe\" を実行してください。",
            )
            .with_detail("job_kind", json!("diarize")),
        );
    };

    let workdir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new(
                "MEDIA_UNAVAILABLE",
                format!("話者識別用一時フォルダーを作成できません: {err}"),
            ));
        }
    };
    let slice_wav = workdir.path().join("slice_16k.wav");

    if let Err(err) = extract_mono_16k_slice(
        &target.source_media_path,
        (target.src_start - target.track_offset_us).max(0),
        (target.src_end - target.src_start).max(1),
        &slice_wav,
    ) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let stdout = match run_diarize_cli(
        &engine,
        &seg_model,
        &emb_model,
        params.clustering,
        &slice_wav,
    ) {
        Ok(out) => out,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
        }
    };

    let segments = parse_diarization_stdout(
        &stdout,
        target.req_start,
        target.req_end,
        &params.speaker_names,
    );
    let speaker_count = segments
        .iter()
        .map(|seg| seg.speaker_index)
        .collect::<BTreeSet<_>>()
        .len();
    let assigned_utterances = assign_speakers_by_max_overlap(&base_utterances, &segments);

    let diarized_segments_json: Vec<Value> = segments
        .iter()
        .map(|seg| {
            json!({
                "speaker": seg.speaker,
                "start_us": seg.start_us,
                "end_us": seg.end_us,
            })
        })
        .collect();

    let job_id = mcp.allocate_job_id();
    let result_id = format!("diarized_{job_id}");
    mcp.record_local_transcription(result_id.clone(), assigned_utterances.clone());

    ToolCallOutput::ok_json(json!({
        "job_id": job_id,
        "job_kind": "diarize",
        "host": "local-pc",
        "status": "succeeded",
        "target_track_id": target.resolved_track_label,
        "range_us": [target.req_start, target.req_end],
        "generated_result_id": result_id,
        "speaker_count": speaker_count,
        "diarized_segments": diarized_segments_json,
        "generated_utterances": assigned_utterances,
    }))
}

fn run_transcribe_job(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let overlap_policy = args
        .get("overlap_policy")
        .and_then(Value::as_str)
        .unwrap_or("ask");
    if !matches!(
        overlap_policy,
        "ask" | "keep_edited_subtitles" | "replace_all"
    ) {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            format!(
                "不正な overlap_policy です: {overlap_policy} (ask / keep_edited_subtitles / replace_all)"
            ),
        ));
    }

    let target = match resolve_audio_target(mcp, args, "文字起こし") {
        Ok(t) => t,
        Err(err) => return ToolCallOutput::err_json(err),
    };
    let project = mcp.project().clone();
    let duration_us = mcp.duration_us();
    let ResolvedAudioTarget {
        req_start,
        req_end,
        src_start,
        src_end,
        source_media_path,
        track_offset_us,
        resolved_track_label,
    } = target;

    let engine_path = resolve_arg_or_env_path(args, "engine_path", "MEDITOR_WHISPER_CLI");
    let model_path = resolve_arg_or_env_path(args, "model_path", "MEDITOR_WHISPER_MODEL");

    let (Some(engine), Some(model)) = (engine_path, model_path) else {
        return ToolCallOutput::err_json(
            ToolError::new(
                "MEDIA_UNAVAILABLE",
                "ローカル文字起こしには whisper-cli とモデルファイル (engine_path/model_path または MEDITOR_WHISPER_CLI/MEDITOR_WHISPER_MODEL) が必要です。",
            )
            .with_detail("job_kind", json!("transcribe")),
        );
    };

    let workdir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new(
                "MEDIA_UNAVAILABLE",
                format!("文字起こし用一時フォルダーを作成できません: {err}"),
            ));
        }
    };
    let slice_wav = workdir.path().join("slice_16k.wav");
    let srt_out = workdir.path().join("result.srt");

    if let Err(err) = extract_mono_16k_slice(
        &source_media_path,
        (src_start - track_offset_us).max(0),
        (src_end - src_start).max(1),
        &slice_wav,
    ) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    if let Err(err) = transcription::transcribe(&engine, &model, &slice_wav, &srt_out) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let raw_captions = match import_srt(&srt_out) {
        Ok(c) => c,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
        }
    };

    let job_id = mcp.allocate_job_id();
    let shifted_utterances: Vec<Caption> = raw_captions
        .into_iter()
        .enumerate()
        .map(|(i, mut cap)| {
            cap.id = format!("{job_id}_u{:03}", i + 1);
            cap.start_us = cap.start_us.saturating_add(req_start);
            cap.end_us = cap.end_us.saturating_add(req_start).min(req_end);
            cap.speaker = resolved_track_label.clone();
            cap
        })
        .filter(|cap| cap.start_us < cap.end_us)
        .collect();

    // Detect conflicts against edited subtitles overlapping the transcribed range.
    let clip = project.playback_range(duration_us);
    let conflicting: Vec<&Caption> = project
        .captions
        .iter()
        .filter(|cap| {
            let (tl_s, tl_e, _, _) = media::caption_times(&project, clip, cap);
            let overlaps = tl_s < req_end && tl_e > req_start;
            overlaps && project.edited_caption_ids.contains(&cap.id)
        })
        .collect();

    let conflicting_json: Vec<Value> = conflicting
        .iter()
        .map(|cap| {
            json!({
                "subtitle_id": cap.id,
                "speaker": cap.speaker,
                "start_us": cap.start_us,
                "end_us": cap.end_us,
                "text": cap.text,
            })
        })
        .collect();

    if !conflicting.is_empty() && overlap_policy == "ask" {
        return ToolCallOutput::ok_json(json!({
            "job_id": job_id,
            "job_kind": "transcribe",
            "host": "local-pc",
            "status": "needs_conflict_resolution",
            "overlap_policy": overlap_policy,
            "target_track_id": resolved_track_label,
            "range_us": [req_start, req_end],
            "conflicting_subtitles": conflicting_json,
            "generated_utterance_count": shifted_utterances.len(),
            "generated_utterances": shifted_utterances,
        }));
    }

    let final_utterances: Vec<Caption> =
        if overlap_policy == "keep_edited_subtitles" && !conflicting.is_empty() {
            shifted_utterances
                .into_iter()
                .filter(|utt| {
                    !conflicting.iter().any(|ed| {
                        let (tl_s, tl_e, _, _) = media::caption_times(&project, clip, ed);
                        utt.start_us < tl_e && utt.end_us > tl_s
                    })
                })
                .collect()
        } else {
            shifted_utterances
        };

    let result_id = format!("transcript_{job_id}");
    mcp.record_local_transcription(result_id.clone(), final_utterances.clone());

    ToolCallOutput::ok_json(json!({
        "job_id": job_id,
        "job_kind": "transcribe",
        "host": "local-pc",
        "status": "succeeded",
        "overlap_policy": overlap_policy,
        "target_track_id": resolved_track_label,
        "range_us": [req_start, req_end],
        "generated_result_id": result_id,
        "conflicting_subtitles": conflicting_json,
        "kept_edited_subtitles": if overlap_policy == "keep_edited_subtitles" { conflicting_json } else { Vec::new() },
        "generated_utterances": final_utterances,
    }))
}

fn run_generate_proxy_job(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let project = mcp.project().clone();
    if !project.video.is_file() {
        return ToolCallOutput::err_json(ToolError::new(
            "MEDIA_UNAVAILABLE",
            format!("元動画が見つかりません: {}", project.video.display()),
        ));
    }
    let width = args
        .get("width")
        .and_then(Value::as_u64)
        .map_or(640, |w| w.clamp(160, 1920) as u32);
    let crf = args
        .get("crf")
        .and_then(Value::as_u64)
        .map_or(28, |c| c.clamp(14, 40) as u8);

    let output_path = if let Some(raw) = args.get("output_path").and_then(Value::as_str) {
        PathBuf::from(raw)
    } else {
        let stem = project
            .video
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let parent = project.video.parent().unwrap_or_else(|| Path::new("."));
        parent.join(format!("{stem}.proxy.mp4"))
    };

    let source_sha256 = match sha256_file(&project.video) {
        Ok(h) => h,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new(
                "MEDIA_UNAVAILABLE",
                format!("元動画のハッシュ計算に失敗しました: {err}"),
            ));
        }
    };
    let pts_origin_us = probe_pts_origin_us(&project.video).unwrap_or(0);

    if let Err(err) = generate_proxy_mp4(&project.video, &output_path, width, crf) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let proxy_info = match media::probe_video_info(&output_path) {
        Ok(info) => info,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
        }
    };

    let metadata = ProxyMetadata {
        source_sha256,
        width: proxy_info.width,
        height: proxy_info.height,
        codec: "libx264".to_owned(),
        crf,
        pts_origin_us,
    };
    let job_id = mcp.allocate_job_id();
    mcp.record_proxy(output_path.clone(), metadata.clone());

    ToolCallOutput::ok_json(json!({
        "job_id": job_id,
        "job_kind": "generate_proxy",
        "host": "local-pc",
        "status": "succeeded",
        "proxy_path": output_path.display().to_string(),
        "proxy_metadata": metadata,
    }))
}

fn extract_wav_slice(
    input_path: &Path,
    start_us: i64,
    duration_us: i64,
    output_wav: &Path,
    channels: &str,
    sample_rate: &str,
    purpose: &str,
) -> Result<()> {
    let output = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args([
            "-ss",
            &media::seconds_str(start_us),
            "-t",
            &media::seconds_str(duration_us),
            "-i",
        ])
        .arg(input_path)
        .args([
            "-vn",
            "-ac",
            channels,
            "-ar",
            sample_rate,
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
        ])
        .arg(output_wav)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("{purpose}抽出に失敗しました"))?;
    if !output.status.success() {
        bail!(
            "{purpose}の変換に失敗しました: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn extract_mono_16k_slice(
    input_path: &Path,
    start_us: i64,
    duration_us: i64,
    output_wav: &Path,
) -> Result<()> {
    extract_wav_slice(
        input_path,
        start_us,
        duration_us,
        output_wav,
        "1",
        "16000",
        "文字起こし用 16 kHz WAV",
    )
}

fn extract_stereo_44k_slice(
    input_path: &Path,
    start_us: i64,
    duration_us: i64,
    output_wav: &Path,
) -> Result<()> {
    extract_wav_slice(
        input_path,
        start_us,
        duration_us,
        output_wav,
        "2",
        "44100",
        "音声分離用 44.1 kHz ステレオ WAV",
    )
}

fn generate_proxy_mp4(source: &Path, destination: &Path, width: u32, crf: u8) -> Result<()> {
    let even_w = (width / 2).max(80) * 2;
    let output = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(source)
        .args([
            "-vf",
            &format!("scale={even_w}:-2"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            &crf.to_string(),
            "-g",
            "15",
            "-pix_fmt",
            "yuv420p",
            "-an",
            "-movflags",
            "+faststart",
        ])
        .arg(destination)
        .stdin(Stdio::null())
        .output()
        .context("プロキシ動画の生成に失敗しました")?;
    if !output.status.success() {
        bail!(
            "プロキシ動画の生成に失敗しました: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    ensure!(destination.is_file(), "プロキシ動画が出力されませんでした");
    Ok(())
}

fn probe_pts_origin_us(video_path: &Path) -> Result<i64> {
    let output = Command::new(media::ffprobe_on_path()?)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=start_time",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(video_path)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Ok(0);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let secs = text.trim().parse::<f64>().unwrap_or(0.0);
    Ok((secs * SECOND as f64).round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meditor_core::{
        project::{Project, Track},
        proposal::EditingSession,
    };

    fn compile_simple_mock_whisper(dir: &Path) -> Result<PathBuf> {
        let bin = dir.join(format!("mock_whisper{}", env::consts::EXE_SUFFIX));
        let src = dir.join("mock_whisper.rs");
        fs::write(
            &src,
            r#"
use std::fs;
fn main() {
    fs::write(
        "transcript.srt",
        "1\n00:00:00,200 --> 00:00:00,900\nボス戦開始！\n\n",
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
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(bin)
    }

    fn make_media_fixture(dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let video = dir.join("src.mp4");
        let st = Command::new(ffmpeg_on_path()?)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=3:size=640x360:rate=30",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video)
            .stdin(Stdio::null())
            .status()?;
        ensure!(st.success(), "failed to build fixture mp4");

        let wav = dir.join("voice.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec)?;
        for i in 0..(3 * 48_000) {
            let t = i as f64 / 48_000.0;
            let s = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0) as i16;
            writer.write_sample(s)?;
            writer.write_sample(s)?;
        }
        writer.finalize()?;
        Ok((video, wav))
    }

    #[test]
    fn transcribe_detects_edited_subtitle_conflicts_proxy_records_metadata_and_separate_audio_is_unsupported()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (video, wav) = make_media_fixture(dir.path())?;
        let engine = compile_simple_mock_whisper(dir.path())?;
        let model = dir.path().join("model.bin");
        fs::write(&model, b"mock")?;

        let mut project = Project::new(
            video.clone(),
            vec![Track {
                path: wav,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        project.captions.push(Caption {
            id: "sub_edited".into(),
            start_us: 1_100_000,
            end_us: 2_000_000,
            speaker: "voice".into(),
            text: "人手で直した字幕".into(),
        });
        project.edited_caption_ids.insert("sub_edited".into());

        let mut session = EditingSession::new(project, 3 * SECOND);
        let mut mcp = McpProposalService::new(&mut session);

        // 1. separate_audio returns honest structured UNSUPPORTED error
        let sep = handle_run_local_media_job(&mut mcp, &json!({ "job_kind": "separate_audio" }));
        assert!(sep.is_error);
        let sep_json: Value = serde_json::from_str(sep.content[0]["text"].as_str().unwrap())?;
        assert_eq!(sep_json["error"]["code"], "UNSUPPORTED");
        assert_eq!(sep_json["error"]["status"], "unsupported");

        // 2. transcribe with overlap_policy="ask" surfaces needs_conflict_resolution
        let ask = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "transcribe",
                "target_track_id": "voice",
                "range_us": [1_000_000, 2_500_000],
                "overlap_policy": "ask",
                "engine_path": engine.to_str().unwrap(),
                "model_path": model.to_str().unwrap()
            }),
        );
        assert!(!ask.is_error);
        let ask_json: Value = serde_json::from_str(ask.content[0]["text"].as_str().unwrap())?;
        assert_eq!(ask_json["status"], "needs_conflict_resolution");
        assert_eq!(
            ask_json["conflicting_subtitles"][0]["subtitle_id"],
            "sub_edited"
        );
        // Generated utterance shifted by range_us[0] = 1_000_000 -> start 1_200_000
        assert_eq!(ask_json["generated_utterances"][0]["start_us"], 1_200_000);

        // 3. transcribe with replace_all succeeds and caches result
        let rep = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "transcribe",
                "target_track_id": "voice",
                "range_us": [1_000_000, 2_500_000],
                "overlap_policy": "replace_all",
                "engine_path": engine.to_str().unwrap(),
                "model_path": model.to_str().unwrap()
            }),
        );
        assert!(!rep.is_error);
        let rep_json: Value = serde_json::from_str(rep.content[0]["text"].as_str().unwrap())?;
        assert_eq!(rep_json["status"], "succeeded");
        assert!(rep_json["generated_result_id"].as_str().is_some());
        assert_eq!(
            mcp.latest_local_transcription().unwrap()[0].text,
            "ボス戦開始！"
        );

        // 4. generate_proxy creates proxy MP4 and records source hash, params, and PTS origin
        let proxy_out = dir.path().join("custom_proxy.mp4");
        let proxy = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "generate_proxy",
                "width": 320,
                "crf": 28,
                "output_path": proxy_out.to_str().unwrap()
            }),
        );
        assert!(!proxy.is_error);
        let proxy_json: Value = serde_json::from_str(proxy.content[0]["text"].as_str().unwrap())?;
        assert_eq!(proxy_json["status"], "succeeded");
        assert!(proxy_out.is_file());
        let meta = mcp.project().proxy_metadata.as_ref().unwrap();
        assert_eq!(meta.source_sha256, sha256_file(&video)?);
        assert_eq!(meta.width, 320);
        assert_eq!(meta.codec, "libx264");
        assert_eq!(meta.crf, 28);
        Ok(())
    }

    fn compile_multi_utterance_mock_whisper(dir: &Path) -> Result<PathBuf> {
        let bin = dir.join(format!("mock_whisper_multi{}", env::consts::EXE_SUFFIX));
        let src = dir.join("mock_whisper_multi.rs");
        fs::write(
            &src,
            r#"
use std::fs;
fn main() {
    fs::write(
        "transcript.srt",
        concat!(
            "1\n00:00:00,150 --> 00:00:00,750\n最初のセリフ\n\n",
            "2\n00:00:00,700 --> 00:00:01,850\n二人目のセリフ\n\n",
            "3\n00:00:02,000 --> 00:00:02,400\n重なりなしのセリフ\n\n",
        ),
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
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(bin)
    }

    fn compile_mock_diarizer(bin_dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(bin_dir)?;
        let bin = bin_dir.join(format!("mock_diarize{}", env::consts::EXE_SUFFIX));
        let src = bin_dir.join("mock_diarize.rs");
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
    let has_clusters = args.iter().any(|a| a.starts_with("--clustering.num-clusters="));
    let has_threshold = args.iter().any(|a| a.starts_with("--clustering.cluster-threshold="));
    if has_clusters && has_threshold {
        eprintln!("both num-clusters and cluster-threshold were passed: {args:?}");
        std::process::exit(3);
    }
    let wav = args.last().expect("wav positional arg");
    if !Path::new(wav).is_file() {
        eprintln!("wav missing: {wav}");
        std::process::exit(4);
    }
    let exe = env::current_exe().unwrap();
    #[cfg(not(windows))]
    {
        if let Some(lib_dir) = exe
            .parent()
            .and_then(Path::parent)
            .map(|r| r.join("lib"))
            .filter(|p| p.is_dir())
        {
            let ld = env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
            let first = env::split_paths(&ld).next();
            if first.as_deref() != Some(lib_dir.as_path()) {
                eprintln!(
                    "expected LD_LIBRARY_PATH to start with {}, got {:?}",
                    lib_dir.display(),
                    ld
                );
                std::process::exit(5);
            }
        }
    }
    let _ = std::fs::write(exe.with_extension("last_args"), args.join("\n"));
    eprintln!("Progress: 50%");
    println!("OfflineSpeakerDiarizationConfig(segmentation=..., clustering=...)");
    println!("Started");
    println!("progress noise line without timestamp");
    println!("0.100 -- 0.800 speaker_00");
    println!("1.100 -- 1.900 speaker_01");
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
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(bin)
    }

    #[test]
    fn diarize_assigns_speakers_by_max_overlap_maps_speaker_names_and_updates_latest_transcription()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (video, wav) = make_media_fixture(dir.path())?;
        let whisper_engine = compile_multi_utterance_mock_whisper(dir.path())?;
        let whisper_model = dir.path().join("whisper.bin");
        fs::write(&whisper_model, b"mock")?;

        let sherpa_root = dir.path().join("sherpa");
        let sherpa_bin = sherpa_root.join("bin");
        let sherpa_lib = sherpa_root.join("lib");
        fs::create_dir_all(&sherpa_lib)?;
        let diarize_engine = compile_mock_diarizer(&sherpa_bin)?;
        let seg_model = dir.path().join("segmentation.onnx");
        let emb_model = dir.path().join("embedding.onnx");
        fs::write(&seg_model, b"mock-seg")?;
        fs::write(&emb_model, b"mock-emb")?;

        let project = Project::new(
            video,
            vec![Track {
                path: wav,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        let mut session = EditingSession::new(project, 3 * SECOND);
        let mut mcp = McpProposalService::new(&mut session);

        // Seed latest local transcription via transcribe over [500_000, 3_000_000]
        let tr = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "transcribe",
                "target_track_id": "voice",
                "range_us": [500_000, 3_000_000],
                "overlap_policy": "replace_all",
                "engine_path": whisper_engine.to_str().unwrap(),
                "model_path": whisper_model.to_str().unwrap()
            }),
        );
        assert!(!tr.is_error);

        // 1. Run diarize with num_speakers and speaker_names
        let diarize_named = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "diarize",
                "target_track_id": "voice",
                "range_us": [500_000, 3_000_000],
                "diarize_engine_path": diarize_engine.to_str().unwrap(),
                "segmentation_model_path": seg_model.to_str().unwrap(),
                "embedding_model_path": emb_model.to_str().unwrap(),
                "num_speakers": 2,
                "cluster_threshold": 0.6,
                "speaker_names": ["司会", "ゲスト"]
            }),
        );
        assert!(
            !diarize_named.is_error,
            "diarize failed: {}",
            diarize_named.content[0]["text"]
        );
        let named_json: Value =
            serde_json::from_str(diarize_named.content[0]["text"].as_str().unwrap())?;
        assert_eq!(named_json["job_kind"], "diarize");
        assert_eq!(named_json["host"], "local-pc");
        assert_eq!(named_json["status"], "succeeded");
        assert_eq!(named_json["speaker_count"], 2);
        let result_id = named_json["generated_result_id"].as_str().unwrap();
        assert!(result_id.starts_with("diarized_"), "got {result_id}");

        let segments = named_json["diarized_segments"].as_array().unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0]["speaker"], "司会");
        assert_eq!(segments[0]["start_us"], 600_000);
        assert_eq!(segments[0]["end_us"], 1_300_000);
        assert_eq!(segments[1]["speaker"], "ゲスト");
        assert_eq!(segments[1]["start_us"], 1_600_000);
        assert_eq!(segments[1]["end_us"], 2_400_000);

        let utterances = named_json["generated_utterances"].as_array().unwrap();
        assert_eq!(utterances.len(), 3);
        assert_eq!(utterances[0]["speaker"], "司会");
        assert_eq!(utterances[1]["speaker"], "ゲスト");
        assert_eq!(utterances[2]["speaker"], "voice");

        // Latest local transcription must now reflect the diarized speakers
        let latest = mcp.latest_local_transcription().unwrap();
        assert_eq!(latest.len(), 3);
        assert_eq!(latest[0].speaker, "司会");
        assert_eq!(latest[1].speaker, "ゲスト");
        assert_eq!(latest[2].speaker, "voice");

        let cli_args_1 = fs::read_to_string(diarize_engine.with_extension("last_args"))?;
        assert!(
            cli_args_1
                .lines()
                .any(|l| l == "--clustering.num-clusters=2"),
            "args: {cli_args_1}"
        );
        assert!(
            !cli_args_1
                .lines()
                .any(|l| l.starts_with("--clustering.cluster-threshold=")),
            "args: {cli_args_1}"
        );

        // 2. Run diarize with cluster_threshold (no num_speakers) and partial speaker_names
        let diarize_thresh = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "diarize",
                "target_track_id": "voice",
                "range_us": [500_000, 3_000_000],
                "diarize_engine_path": diarize_engine.to_str().unwrap(),
                "segmentation_model_path": seg_model.to_str().unwrap(),
                "embedding_model_path": emb_model.to_str().unwrap(),
                "cluster_threshold": 0.5,
                "speaker_names": ["司会"]
            }),
        );
        assert!(
            !diarize_thresh.is_error,
            "diarize with threshold failed: {}",
            diarize_thresh.content[0]["text"]
        );
        let thresh_json: Value =
            serde_json::from_str(diarize_thresh.content[0]["text"].as_str().unwrap())?;
        assert_eq!(thresh_json["generated_utterances"][0]["speaker"], "司会");
        assert_eq!(
            thresh_json["generated_utterances"][1]["speaker"],
            "speaker_01"
        );
        assert_eq!(thresh_json["generated_utterances"][2]["speaker"], "voice");

        let cli_args_2 = fs::read_to_string(diarize_engine.with_extension("last_args"))?;
        assert!(
            cli_args_2
                .lines()
                .any(|l| l == "--clustering.cluster-threshold=0.5"),
            "args: {cli_args_2}"
        );
        assert!(
            !cli_args_2
                .lines()
                .any(|l| l.starts_with("--clustering.num-clusters=")),
            "args: {cli_args_2}"
        );

        Ok(())
    }

    #[test]
    fn diarize_returns_structured_errors_for_missing_config_missing_files_no_transcription_and_invalid_args()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (video, wav) = make_media_fixture(dir.path())?;
        let diarize_engine = compile_mock_diarizer(dir.path())?;
        let seg_model = dir.path().join("segmentation.onnx");
        let emb_model = dir.path().join("embedding.onnx");
        fs::write(&seg_model, b"mock-seg")?;
        fs::write(&emb_model, b"mock-emb")?;

        let project = Project::new(
            video,
            vec![Track {
                path: wav,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        let mut session = EditingSession::new(project, 3 * SECOND);
        let mut mcp = McpProposalService::new(&mut session);

        let err_code = |out: ToolCallOutput| -> String {
            assert!(
                out.is_error,
                "expected error, got: {}",
                out.content[0]["text"]
            );
            let val: Value =
                serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
            val["error"]["code"].as_str().unwrap().to_owned()
        };

        // 1. Unconfigured engine/models -> MEDIA_UNAVAILABLE
        assert_eq!(
            err_code(handle_run_local_media_job(
                &mut mcp,
                &json!({ "job_kind": "diarize" })
            )),
            "MEDIA_UNAVAILABLE"
        );

        // 2. Configured paths that do not exist -> MEDIA_UNAVAILABLE
        let missing = dir.path().join("does_not_exist");
        assert_eq!(
            err_code(handle_run_local_media_job(
                &mut mcp,
                &json!({
                    "job_kind": "diarize",
                    "diarize_engine_path": missing.to_str().unwrap(),
                    "segmentation_model_path": seg_model.to_str().unwrap(),
                    "embedding_model_path": emb_model.to_str().unwrap()
                })
            )),
            "MEDIA_UNAVAILABLE"
        );
        assert_eq!(
            err_code(handle_run_local_media_job(
                &mut mcp,
                &json!({
                    "job_kind": "diarize",
                    "diarize_engine_path": diarize_engine.to_str().unwrap(),
                    "segmentation_model_path": missing.to_str().unwrap(),
                    "embedding_model_path": emb_model.to_str().unwrap()
                })
            )),
            "MEDIA_UNAVAILABLE"
        );
        assert_eq!(
            err_code(handle_run_local_media_job(
                &mut mcp,
                &json!({
                    "job_kind": "diarize",
                    "diarize_engine_path": diarize_engine.to_str().unwrap(),
                    "segmentation_model_path": seg_model.to_str().unwrap(),
                    "embedding_model_path": missing.to_str().unwrap()
                })
            )),
            "MEDIA_UNAVAILABLE"
        );

        // 3. Valid engine/models but no prior local transcription -> VALIDATION_FAILED
        assert_eq!(
            err_code(handle_run_local_media_job(
                &mut mcp,
                &json!({
                    "job_kind": "diarize",
                    "diarize_engine_path": diarize_engine.to_str().unwrap(),
                    "segmentation_model_path": seg_model.to_str().unwrap(),
                    "embedding_model_path": emb_model.to_str().unwrap()
                })
            )),
            "VALIDATION_FAILED"
        );

        // 4. Invalid num_speakers / cluster_threshold / speaker_names -> VALIDATION_FAILED
        for bad_args in [
            json!({ "job_kind": "diarize", "num_speakers": 0 }),
            json!({ "job_kind": "diarize", "num_speakers": -2 }),
            json!({ "job_kind": "diarize", "num_speakers": 1.5 }),
            json!({ "job_kind": "diarize", "num_speakers": "2" }),
            json!({ "job_kind": "diarize", "cluster_threshold": -0.1 }),
            json!({ "job_kind": "diarize", "cluster_threshold": 1.1 }),
            json!({ "job_kind": "diarize", "cluster_threshold": "0.5" }),
            json!({ "job_kind": "diarize", "speaker_names": "Alice" }),
            json!({ "job_kind": "diarize", "speaker_names": ["Alice", 42] }),
        ] {
            assert_eq!(
                err_code(handle_run_local_media_job(&mut mcp, &bad_args)),
                "VALIDATION_FAILED",
                "args: {bad_args}"
            );
        }

        Ok(())
    }

    fn compile_mock_separator(bin_dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(bin_dir)?;
        let bin = bin_dir.join(format!("mock_separate{}", env::consts::EXE_SUFFIX));
        let src = bin_dir.join("mock_separate.rs");
        fs::write(
            &src,
            r#"
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::Path,
};

fn read_wav_fmt(path: &Path) -> Result<(u16, u32), String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read input wav: {e}"))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("input wav is not RIFF/WAVE".into());
    }
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if id == b"fmt " && pos + 8 <= bytes.len() {
            let channels = u16::from_le_bytes(bytes[pos + 2..pos + 4].try_into().unwrap());
            let sample_rate = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
            return Ok((channels, sample_rate));
        }
        pos = pos.saturating_add(size + (size % 2));
    }
    Err("fmt chunk missing in input wav".into())
}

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
        eprintln!("model path missing");
        std::process::exit(3);
    }
    match read_wav_fmt(Path::new(&input_wav)) {
        Ok((2, 44_100)) => {}
        Ok((ch, sr)) => {
            eprintln!("expected 44100 Hz stereo wav, got {sr} Hz {ch} ch");
            std::process::exit(4);
        }
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(4);
        }
    }

    let exe = env::current_exe().unwrap();
    #[cfg(not(windows))]
    {
        if let Some(lib_dir) = exe
            .parent()
            .and_then(Path::parent)
            .map(|r| r.join("lib"))
            .filter(|p| p.is_dir())
        {
            let ld = env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
            let first = env::split_paths(&ld).next();
            if first.as_deref() != Some(lib_dir.as_path()) {
                eprintln!(
                    "expected LD_LIBRARY_PATH to start with {}, got {:?}",
                    lib_dir.display(),
                    ld
                );
                std::process::exit(5);
            }
        }
    }

    let _ = fs::write(exe.with_extension("last_args"), args.join("\n"));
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
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(bin)
    }

    #[test]
    fn separate_audio_generates_stems_registers_tracks_and_replaces_idempotently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (video, wav) = make_media_fixture(dir.path())?;

        let sherpa_root = dir.path().join("sherpa");
        let sherpa_bin = sherpa_root.join("bin");
        let sherpa_lib = sherpa_root.join("lib");
        fs::create_dir_all(&sherpa_lib)?;
        let sep_engine = compile_mock_separator(&sherpa_bin)?;
        let vocals_model = dir.path().join("vocals.onnx");
        let accomp_model = dir.path().join("accompaniment.onnx");
        fs::write(&vocals_model, b"mock-vocals")?;
        fs::write(&accomp_model, b"mock-accomp")?;

        let project = Project::new(
            video,
            vec![Track {
                path: wav,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        let mut session = EditingSession::new(project, 3 * SECOND);
        let mut mcp = McpProposalService::new(&mut session);

        // 1. Separate with explicit output_dir and timeline range_us
        let custom_out_dir = dir.path().join("stems_out");
        let sep = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "separate_audio",
                "target_track_id": "voice",
                "range_us": [500_000, 2_500_000],
                "separation_engine_path": sep_engine.to_str().unwrap(),
                "vocals_model_path": vocals_model.to_str().unwrap(),
                "accompaniment_model_path": accomp_model.to_str().unwrap(),
                "output_dir": custom_out_dir.to_str().unwrap()
            }),
        );
        assert!(
            !sep.is_error,
            "separate_audio failed: {}",
            sep.content[0]["text"]
        );
        let sep_json: Value = serde_json::from_str(sep.content[0]["text"].as_str().unwrap())?;
        assert!(sep_json["job_id"].as_str().is_some());
        assert_eq!(sep_json["job_kind"], "separate_audio");
        assert_eq!(sep_json["host"], "local-pc");
        assert_eq!(sep_json["status"], "succeeded");
        assert_eq!(sep_json["target_track_id"], "voice");
        assert_eq!(sep_json["range_us"], json!([500_000, 2_500_000]));

        let expected_vocals = custom_out_dir.join("voice.vocals.wav");
        let expected_accomp = custom_out_dir.join("voice.accompaniment.wav");
        let stems = sep_json["stems"].as_array().unwrap();
        assert_eq!(stems.len(), 2);
        assert_eq!(stems[0]["kind"], "vocals");
        assert_eq!(stems[0]["path"], expected_vocals.display().to_string());
        assert_eq!(stems[0]["track_name"], "voice_vocals");
        assert_eq!(stems[1]["kind"], "accompaniment");
        assert_eq!(stems[1]["path"], expected_accomp.display().to_string());
        assert_eq!(stems[1]["track_name"], "voice_accompaniment");

        // Verify both stem files exist and are valid 44.1 kHz stereo WAVs readable by hound
        for stem_path in [&expected_vocals, &expected_accomp] {
            let mut reader = hound::WavReader::open(stem_path)?;
            let spec = reader.spec();
            assert_eq!(spec.channels, 2);
            assert_eq!(spec.sample_rate, 44_100);
            assert_eq!(spec.bits_per_sample, 16);
            assert!(reader.samples::<i16>().count() > 0);
        }

        // Verify spleeter CLI flags were passed and output went to a temp directory before move
        let cli_args = fs::read_to_string(sep_engine.with_extension("last_args"))?;
        let arg_lines: Vec<&str> = cli_args.lines().collect();
        assert!(
            arg_lines.contains(&format!("--spleeter-vocals={}", vocals_model.display()).as_str()),
            "args: {cli_args}"
        );
        assert!(
            arg_lines
                .contains(&format!("--spleeter-accompaniment={}", accomp_model.display()).as_str()),
            "args: {cli_args}"
        );
        let out_vocals_arg = arg_lines
            .iter()
            .find_map(|l| l.strip_prefix("--output-vocals-wav="))
            .expect("--output-vocals-wav= flag");
        let out_accomp_arg = arg_lines
            .iter()
            .find_map(|l| l.strip_prefix("--output-accompaniment-wav="))
            .expect("--output-accompaniment-wav= flag");
        assert_ne!(Path::new(out_vocals_arg), expected_vocals.as_path());
        assert_ne!(Path::new(out_accomp_arg), expected_accomp.as_path());

        // Verify 2 tracks registered on the project with expected names, offset_us, and gain
        assert_eq!(mcp.project().audio.len(), 3);
        let vocals_track = mcp
            .project()
            .audio
            .iter()
            .find(|t| t.name == "voice_vocals")
            .expect("voice_vocals track");
        assert_eq!(vocals_track.path, expected_vocals);
        assert_eq!(vocals_track.offset_us, 500_000);
        assert_eq!(vocals_track.gain, 1.0);
        let accomp_track = mcp
            .project()
            .audio
            .iter()
            .find(|t| t.name == "voice_accompaniment")
            .expect("voice_accompaniment track");
        assert_eq!(accomp_track.path, expected_accomp);
        assert_eq!(accomp_track.offset_us, 500_000);
        assert_eq!(accomp_track.gain, 1.0);
        assert_eq!(
            mcp.current_revision().state_digest,
            meditor_core::proposal::compute_state_digest(mcp.project())
        );

        // 2. Re-run without output_dir (default = source media parent) and a new range_us -> idempotent replacement
        let rerun = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "separate_audio",
                "target_track_id": "voice",
                "range_us": [1_000_000, 2_500_000],
                "separation_engine_path": sep_engine.to_str().unwrap(),
                "vocals_model_path": vocals_model.to_str().unwrap(),
                "accompaniment_model_path": accomp_model.to_str().unwrap()
            }),
        );
        assert!(
            !rerun.is_error,
            "separate_audio rerun failed: {}",
            rerun.content[0]["text"]
        );
        let default_vocals = dir.path().join("voice.vocals.wav");
        let default_accomp = dir.path().join("voice.accompaniment.wav");
        assert!(default_vocals.is_file());
        assert!(default_accomp.is_file());
        assert_eq!(mcp.project().audio.len(), 3);
        let vocals_track_2 = mcp
            .project()
            .audio
            .iter()
            .find(|t| t.name == "voice_vocals")
            .expect("voice_vocals track replaced");
        assert_eq!(vocals_track_2.path, default_vocals);
        assert_eq!(vocals_track_2.offset_us, 1_000_000);
        let accomp_track_2 = mcp
            .project()
            .audio
            .iter()
            .find(|t| t.name == "voice_accompaniment")
            .expect("voice_accompaniment track replaced");
        assert_eq!(accomp_track_2.path, default_accomp);
        assert_eq!(accomp_track_2.offset_us, 1_000_000);

        Ok(())
    }

    #[test]
    fn separate_audio_returns_structured_errors_for_unconfigured_and_missing_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (video, wav) = make_media_fixture(dir.path())?;
        let sep_engine = compile_mock_separator(dir.path())?;
        let vocals_model = dir.path().join("vocals.onnx");
        let accomp_model = dir.path().join("accompaniment.onnx");
        fs::write(&vocals_model, b"mock-vocals")?;
        fs::write(&accomp_model, b"mock-accomp")?;

        let project = Project::new(
            video,
            vec![Track {
                path: wav,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        let mut session = EditingSession::new(project, 3 * SECOND);
        let mut mcp = McpProposalService::new(&mut session);

        let parse_err = |out: ToolCallOutput| -> Value {
            assert!(
                out.is_error,
                "expected error, got: {}",
                out.content[0]["text"]
            );
            serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Unconfigured -> UNSUPPORTED with configuration guidance
        let unconf = parse_err(handle_run_local_media_job(
            &mut mcp,
            &json!({ "job_kind": "separate_audio" }),
        ));
        assert_eq!(unconf["error"]["code"], "UNSUPPORTED");
        assert_eq!(unconf["error"]["status"], "unsupported");
        let msg = unconf["error"]["message"].as_str().unwrap();
        assert!(msg.contains("separation_engine_path"), "message: {msg}");
        assert!(msg.contains("MEDITOR_SEPARATION_CLI"), "message: {msg}");

        let partial = parse_err(handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "separate_audio",
                "separation_engine_path": sep_engine.to_str().unwrap()
            }),
        ));
        assert_eq!(partial["error"]["code"], "UNSUPPORTED");

        // 2. Configured paths that do not exist -> MEDIA_UNAVAILABLE
        let missing = dir.path().join("does_not_exist");
        for args in [
            json!({
                "job_kind": "separate_audio",
                "separation_engine_path": missing.to_str().unwrap(),
                "vocals_model_path": vocals_model.to_str().unwrap(),
                "accompaniment_model_path": accomp_model.to_str().unwrap()
            }),
            json!({
                "job_kind": "separate_audio",
                "separation_engine_path": sep_engine.to_str().unwrap(),
                "vocals_model_path": missing.to_str().unwrap(),
                "accompaniment_model_path": accomp_model.to_str().unwrap()
            }),
            json!({
                "job_kind": "separate_audio",
                "separation_engine_path": sep_engine.to_str().unwrap(),
                "vocals_model_path": vocals_model.to_str().unwrap(),
                "accompaniment_model_path": missing.to_str().unwrap()
            }),
        ] {
            let err = parse_err(handle_run_local_media_job(&mut mcp, &args));
            assert_eq!(err["error"]["code"], "MEDIA_UNAVAILABLE", "args: {args}");
        }

        // 3. Invalid output_dir -> VALIDATION_FAILED
        for bad_output_dir in [json!(""), json!(123)] {
            let err = parse_err(handle_run_local_media_job(
                &mut mcp,
                &json!({
                    "job_kind": "separate_audio",
                    "separation_engine_path": sep_engine.to_str().unwrap(),
                    "vocals_model_path": vocals_model.to_str().unwrap(),
                    "accompaniment_model_path": accomp_model.to_str().unwrap(),
                    "output_dir": bad_output_dir
                }),
            ));
            assert_eq!(
                err["error"]["code"], "VALIDATION_FAILED",
                "output_dir: {bad_output_dir}"
            );
        }

        Ok(())
    }
}
