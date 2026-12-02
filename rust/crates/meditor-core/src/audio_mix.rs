//! GUI-independent 48 kHz stereo PCM WAV mixing shared by playback and export.

use crate::project::{ClipRange, SECOND, Track};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{BufReader, Write},
};

pub const RATE: i64 = 48_000;
pub const CHANNELS: usize = 2;
pub const BLOCK: usize = 512;

pub struct Wave {
    reader: hound::WavReader<BufReader<File>>,
    offset: i64,
    gain: f32,
}

impl Wave {
    pub fn open(track: Track) -> Result<Self> {
        let reader = hound::WavReader::open(&track.path)
            .with_context(|| format!("音声を開けません ({})", track.name))?;
        let spec = reader.spec();
        ensure!(
            spec.channels == CHANNELS as u16
                && spec.sample_rate == RATE as u32
                && spec.sample_format == hound::SampleFormat::Int
                && spec.bits_per_sample == 16,
            "ステレオ 48 kHz PCM s16le が必要です ({})",
            track.name
        );
        Ok(Self {
            reader,
            offset: track.offset_us * RATE / SECOND,
            gain: track.gain as f32,
        })
    }

    pub fn mix(&mut self, first: i64, count: usize, output: &mut [f32]) -> Result<()> {
        let source = first - self.offset;
        let begin = source.max(0);
        let end = (source + count as i64).min(i64::from(self.reader.duration()));
        if begin >= end || self.gain == 0.0 {
            return Ok(());
        }
        self.reader.seek(begin as u32)?;
        let skip = (begin - source) as usize * CHANNELS;
        let samples = (end - begin) as usize * CHANNELS;
        for (out, input) in output[skip..skip + samples]
            .iter_mut()
            .zip(self.reader.samples::<i16>())
        {
            *out += f32::from(input?) * self.gain;
        }
        Ok(())
    }
}

pub fn mix_block(waves: &mut [Wave], first: i64, frames: usize) -> Result<[i16; BLOCK * CHANNELS]> {
    let mut mixed = [0.0; BLOCK * CHANNELS];
    for wave in waves {
        wave.mix(first, frames, &mut mixed)?;
    }
    let mut output = [0; BLOCK * CHANNELS];
    for (out, sample) in output.iter_mut().zip(mixed) {
        *out = sample
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
            .round() as i16;
    }
    Ok(output)
}

pub fn first_sample(position_us: i64) -> i64 {
    (position_us * RATE + SECOND - 1) / SECOND
}

pub fn write_export_mix(
    tracks: Vec<Track>,
    range: ClipRange,
    mut output: impl Write,
) -> Result<()> {
    let mut waves = tracks
        .into_iter()
        .map(Wave::open)
        .collect::<Result<Vec<_>>>()?;
    let end = first_sample(range.source_end_us);
    let mut first = first_sample(range.source_start_us);
    let mut bytes = [0; BLOCK * CHANNELS * size_of::<i16>()];
    while first < end {
        let frames = (end - first).min(BLOCK as i64) as usize;
        let mixed = mix_block(&mut waves, first, frames)?;
        let byte_count = frames * CHANNELS * size_of::<i16>();
        for (chunk, sample) in bytes[..byte_count]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(mixed)
        {
            *chunk = sample.to_le_bytes();
        }
        output.write_all(&bytes[..byte_count])?;
        first += frames as i64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_and_speaker_wavs_mix_with_gain_and_offsets() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let tracks = [
            ("game", 100i16, 0, 0.5),
            ("voice-a", 200i16, 21, 0.5),
            ("voice-b", 300i16, -21, 1.0),
        ];
        let mut output = [0.0; 4 * CHANNELS];
        for (name, sample, offset_us, gain) in tracks {
            let path = directory.path().join(format!("{name}.wav"));
            let mut writer = hound::WavWriter::create(&path, spec)?;
            for _ in 0..(3 * CHANNELS) {
                writer.write_sample(sample)?;
            }
            writer.finalize()?;
            Wave::open(Track {
                path,
                name: name.into(),
                offset_us,
                gain,
            })?
            .mix(0, 4, &mut output)?;
        }
        assert_eq!(
            output,
            [350.0, 350.0, 450.0, 450.0, 150.0, 150.0, 100.0, 100.0]
        );
        Ok(())
    }
}
