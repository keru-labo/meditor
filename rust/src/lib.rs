//! Playback shell library re-exporting GUI-independent core modules alongside legacy AI selection.

#![forbid(unsafe_code)]

pub mod ai;

pub use meditor_core::{
    SeekController, SeekMode, SeekRequest, VideoSource, audio_mix, caption_overlay, export,
    history, human_review, project, proposal, subtitle_style, transcription,
};
