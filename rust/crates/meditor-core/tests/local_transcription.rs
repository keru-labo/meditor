use anyhow::{Result, ensure};
use meditor_core::{
    project::import_srt,
    transcription::{TranscriptionCancellation, transcribe, transcribe_with_cancellation},
};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn write_wave(audio: &Path, sample_rate: u32) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wave = hound::WavWriter::create(audio, spec)?;
    for _ in 0..2 * sample_rate {
        wave.write_sample(0_i16)?;
    }
    wave.finalize()?;
    Ok(())
}

fn compile_mock_whisper(root: &Path) -> Result<PathBuf> {
    let engine = root.join(format!("mock whisper{}", env::consts::EXE_SUFFIX));
    let source = root.join("whisper_fixture.rs");
    fs::write(&source, include_str!("fixtures/mock_whisper.rs"))?;
    let compile = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition", "2024"])
        .arg(source)
        .arg("-o")
        .arg(&engine)
        .output()?;
    ensure!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    Ok(engine)
}

#[test]
fn local_srt_roundtrip_and_failures() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let engine = compile_mock_whisper(root)?;
    let audio = root.join("voice sample.wav");
    write_wave(&audio, 16_000)?;
    let original_audio = fs::read(&audio)?;
    let run = |model: &str, output: &str| {
        let model = root.join(model);
        fs::write(&model, b"mock model")?;
        Ok::<_, anyhow::Error>(transcribe(&engine, &model, &audio, &root.join(output)))
    };

    run("multilingual model.bin", "字幕.srt")??;
    let result = root.join("字幕.srt");
    let exported = fs::read(&result)?;
    let captions = import_srt(&result)?;
    assert_eq!(captions.len(), 1);
    assert_eq!(captions[0].text, "こんにちは。");
    assert_eq!(
        (captions[0].start_us, captions[0].end_us),
        (150_000, 1_100_000)
    );
    assert_eq!(fs::read(&audio)?, original_audio);

    let existing = run("engine failure.bin", "字幕.srt")?.unwrap_err();
    assert!(existing.to_string().contains("既に存在"), "{existing:#}");
    assert_eq!(fs::read(&result)?, exported);

    for (model, error) in [
        ("engine failure.bin", "文字起こしに失敗"),
        ("invalid output.bin", "SRT を読み込めません"),
        ("no speech.bin", "発話が見つかりません"),
        ("no output.bin", "SRT を生成しません"),
    ] {
        let err = run(model, "failed.srt")?.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains(error), "{model}: {message}");
        assert!(!root.join("failed.srt").exists(), "{model}");
    }

    let race = run("output race.bin", "race.srt")?.unwrap_err();
    let race_msg = format!("{race:#}");
    assert!(race_msg.contains("SRT を確定できません"), "{race_msg}");
    assert_eq!(fs::read(root.join("race.srt"))?, b"another writer");

    write_wave(&audio, 48_000)?;
    let unsupported = run("engine failure.bin", "wrong-rate.srt")?.unwrap_err();
    let unsupported_msg = format!("{unsupported:#}");
    assert!(
        unsupported_msg.contains("モノラル 16 kHz"),
        "{unsupported_msg}"
    );
    assert!(!root.join("wrong-rate.srt").exists());
    Ok(())
}

#[test]
fn cancelling_whisper_discards_staged_output() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let engine = compile_mock_whisper(root)?;
    let audio = root.join("voice sample.wav");
    write_wave(&audio, 16_000)?;
    let model = root.join("blocking engine.bin");
    fs::write(&model, b"mock model")?;
    let output = root.join("cancelled.srt");
    let started = root.join("whisper-started");
    let cancellation = TranscriptionCancellation::default();
    let worker_cancellation = cancellation.clone();
    let worker_output = output.clone();
    let (finished, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        let result = transcribe_with_cancellation(
            &engine,
            &model,
            &audio,
            &worker_output,
            &worker_cancellation,
        );
        let _ = finished.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.is_file() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let cancelled = cancellation.cancel();
    let result = result.recv_timeout(Duration::from_secs(5))?;
    worker.join().expect("transcription worker panicked");
    assert!(started.is_file(), "whisper fixture did not start");
    assert!(cancelled);
    assert!(result.unwrap_err().to_string().contains("中止"));
    assert!(!output.exists());
    assert!(fs::read_dir(root)?.all(|entry| !entry.unwrap().path().is_dir()));
    Ok(())
}
