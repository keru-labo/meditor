//! Audio output for UI playback.
//!
//! Windows plays through WASAPI (shared mode, via `cpal`). Every other platform keeps the
//! existing behavior, which is silent preview, through [`NullAudioOutput`].

use anyhow::Result;

/// Interleaved signed 16-bit PCM rendered by the daemon for one playback window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcmChunk {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

pub trait AudioOutput {
    /// Replaces whatever is playing with `chunk` and starts playing it from its first sample.
    fn play(&mut self, chunk: PcmChunk) -> Result<()>;
    fn stop(&mut self);
}

/// The non-Windows fallback: accepts audio and plays nothing.
pub struct NullAudioOutput;

impl AudioOutput for NullAudioOutput {
    fn play(&mut self, _chunk: PcmChunk) -> Result<()> {
        Ok(())
    }

    fn stop(&mut self) {}
}

pub fn default_output() -> Box<dyn AudioOutput> {
    #[cfg(windows)]
    {
        Box::new(wasapi::WasapiOutput::default())
    }
    #[cfg(not(windows))]
    {
        Box::new(NullAudioOutput)
    }
}

#[cfg(windows)]
mod wasapi {
    use super::{AudioOutput, PcmChunk};
    use anyhow::{Context, Result, anyhow};
    use cpal::{
        Stream,
        traits::{DeviceTrait, HostTrait, StreamTrait},
    };
    use std::sync::{Arc, Mutex};

    struct Playback {
        samples: Vec<f32>,
        cursor: usize,
    }

    /// WASAPI shared-mode output. `cpal` selects its WASAPI host on Windows; the stream asks for
    /// the chunk's own rate and channel count and lets the shared-mode engine convert.
    #[derive(Default)]
    pub struct WasapiOutput {
        stream: Option<Stream>,
    }

    impl AudioOutput for WasapiOutput {
        fn play(&mut self, chunk: PcmChunk) -> Result<()> {
            self.stop();
            let device = cpal::default_host()
                .default_output_device()
                .ok_or_else(|| anyhow!("WASAPI の既定の出力デバイスが見つかりません"))?;
            let config = cpal::StreamConfig {
                channels: chunk.channels,
                sample_rate: chunk.sample_rate,
                buffer_size: cpal::BufferSize::Default,
            };
            let playback = Arc::new(Mutex::new(Playback {
                samples: chunk
                    .samples
                    .iter()
                    .map(|sample| f32::from(*sample) / 32_768.0)
                    .collect(),
                cursor: 0,
            }));
            let feed = Arc::clone(&playback);
            let stream = device
                .build_output_stream(
                    config,
                    move |out: &mut [f32], _| {
                        let mut playback = feed.lock().expect("playback buffer lock");
                        let available = playback.samples.len() - playback.cursor;
                        let n = out.len().min(available);
                        out[..n].copy_from_slice(
                            &playback.samples[playback.cursor..playback.cursor + n],
                        );
                        out[n..].fill(0.0);
                        playback.cursor += n;
                    },
                    |err| eprintln!("WASAPI 出力エラー: {err}"),
                    None,
                )
                .context("WASAPI 出力ストリームを作成できません")?;
            stream.play().context("WASAPI 出力を開始できません")?;
            self.stream = Some(stream);
            Ok(())
        }

        fn stop(&mut self) {
            self.stream = None;
        }
    }
}
