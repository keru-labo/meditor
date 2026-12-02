//! GUI-independent editing core: project model, reversible history, seek state,
//! subtitle styling, caption overlay, PCM mixing, local transcription, and export.

#![forbid(unsafe_code)]

pub mod audio_mix;
pub mod caption_overlay;
pub mod export;
pub mod history;
pub mod human_review;
pub mod project;
pub mod proposal;
mod sha256;
pub mod subtitle_style;
pub mod transcription;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekMode {
    Scrub { proxy_available: bool },
    Settle { resume_playback: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoSource {
    Original,
    Proxy,
}

/// A decoder returns this request along with its frame on the controller thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekRequest {
    serial: u64,
    position_us: u64,
    mode: SeekMode,
}

impl SeekRequest {
    pub fn position_us(self) -> u64 {
        self.position_us
    }

    pub fn source(self) -> VideoSource {
        match self.mode {
            SeekMode::Scrub {
                proxy_available: true,
            } => VideoSource::Proxy,
            _ => VideoSource::Original,
        }
    }

    pub fn resumes_playback(self) -> bool {
        matches!(
            self.mode,
            SeekMode::Settle {
                resume_playback: true,
            }
        )
    }
}

/// Keep one instance for the lifetime of an editor session.
/// Invalidate pending work when stopping or switching media.
#[derive(Debug, Default)]
pub struct SeekController {
    serial: u64,
    pending: Option<SeekRequest>,
}

impl SeekController {
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Registers the latest intent before dispatching it to the decoder.
    pub fn request(&mut self, position_us: u64, mode: SeekMode) -> SeekRequest {
        self.serial = self.serial.checked_add(1).expect("seek serial exhausted");
        let request = SeekRequest {
            serial: self.serial,
            position_us,
            mode,
        };
        self.pending = Some(request);
        request
    }

    pub fn invalidate(&mut self) {
        self.pending = None;
    }

    /// Call immediately before presenting a decoded frame. A frame with an
    /// obsolete request or a duplicate completion must not be presented.
    pub fn accept_frame(&mut self, request: SeekRequest) -> bool {
        if self.pending != Some(request) {
            return false;
        }
        self.pending = None;
        true
    }
}
