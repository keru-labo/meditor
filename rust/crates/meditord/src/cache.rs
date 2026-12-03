//! Session runtime caches: revision-keyed caption interval index and `.meditor-session/`
//! measurement cache for audio loudness and waveform analysis (DESIGN.md R2).

use crate::media::{LoudnessMetrics, SilenceSegment, SpeechSegment, TimeBasis, WaveformBin};
use meditor_core::{
    caption_overlay::CaptionIntervalIndex,
    project::{Caption, GraphNodeKind, Project, Track},
    proposal::StateDigest,
    sha256::sha256_prefixed,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

const LOUDNESS_CACHE_VERSION: u32 = 1;
const WAVEFORM_CACHE_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedWaveformAudio {
    pub bin_ms: i64,
    pub bins: Vec<WaveformBin>,
    pub speech_segments: Vec<SpeechSegment>,
    pub silence_segments: Vec<SilenceSegment>,
}

/// Per-daemon-session caches: an in-memory caption interval index keyed by committed
/// `StateDigest`, plus a persistent `.meditor-session/cache/` directory for audio measurements.
pub struct SessionRuntime {
    cache_dir: PathBuf,
    caption_index: Option<(StateDigest, CaptionIntervalIndex)>,
}

impl SessionRuntime {
    pub fn for_project_path(project_path: &Path) -> Self {
        let base_dir = project_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self {
            cache_dir: base_dir.join(".meditor-session").join("cache"),
            caption_index: None,
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn ensure_caption_index(&mut self, digest: &StateDigest, captions: &[Caption]) {
        let needs_rebuild = match &self.caption_index {
            Some((cached_digest, _)) => cached_digest != digest,
            None => true,
        };
        if needs_rebuild {
            self.caption_index = Some((digest.clone(), CaptionIntervalIndex::build(captions)));
        }
    }

    pub fn cached_caption_index(&self, digest: &StateDigest) -> Option<&CaptionIntervalIndex> {
        self.caption_index
            .as_ref()
            .filter(|(cached_digest, _)| cached_digest == digest)
            .map(|(_, index)| index)
    }

    pub fn caption_index_for(
        &mut self,
        digest: &StateDigest,
        captions: &[Caption],
    ) -> &CaptionIntervalIndex {
        self.ensure_caption_index(digest, captions);
        &self
            .caption_index
            .as_ref()
            .expect("caption index initialized")
            .1
    }

    pub fn get_loudness(&self, key: &str) -> Option<LoudnessMetrics> {
        self.read_json(&format!("loudness_{key}.json"))
    }

    pub fn put_loudness(&self, key: &str, metrics: &LoudnessMetrics) {
        self.write_json_atomic(&format!("loudness_{key}.json"), metrics);
    }

    pub fn get_waveform_audio(&self, key: &str) -> Option<CachedWaveformAudio> {
        self.read_json(&format!("waveform_{key}.json"))
    }

    pub fn put_waveform_audio(&self, key: &str, data: &CachedWaveformAudio) {
        self.write_json_atomic(&format!("waveform_{key}.json"), data);
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, filename: &str) -> Option<T> {
        let bytes = fs::read(self.cache_dir.join(filename)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_json_atomic<T: Serialize>(&self, filename: &str, value: &T) {
        let Ok(encoded) = serde_json::to_vec(value) else {
            return;
        };
        if fs::create_dir_all(&self.cache_dir).is_err() {
            return;
        }
        let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&self.cache_dir) else {
            return;
        };
        if tmp.write_all(&encoded).is_err() {
            return;
        }
        let _ = tmp.persist(self.cache_dir.join(filename));
    }
}

#[derive(Serialize)]
struct AudioTrackFingerprint<'a> {
    name: &'a str,
    path: String,
    file_len: u64,
    mtime_ns: u128,
    offset_us: i64,
    gain_bits: u64,
    muted: bool,
}

#[derive(Serialize)]
struct AudioClipFingerprint<'a> {
    id: &'a str,
    track_id: &'a str,
    source_start_us: i64,
    source_end_us: i64,
    timeline_start_us: i64,
    gain_bits: u64,
    fade_in_us: i64,
    fade_out_us: i64,
}

#[derive(Serialize)]
struct VideoClipTimingFingerprint {
    source_start_us: i64,
    source_end_us: i64,
    timeline_start_us: i64,
    speed_bits: u64,
}

#[derive(Serialize)]
struct GraphNodeFingerprint<'a> {
    id: &'a str,
    target_track_id: Option<&'a str>,
    filter: &'a str,
    params: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Serialize)]
struct AudioRenderKey<'a> {
    time_basis: TimeBasis,
    req_range: [i64; 2],
    src_range: [i64; 2],
    duration_us: i64,
    playback_start_us: i64,
    playback_end_us: i64,
    video_audio_fallback: Option<(String, u64, u128)>,
    tracks: Vec<AudioTrackFingerprint<'a>>,
    audio_clips: Vec<AudioClipFingerprint<'a>>,
    video_clips: Vec<VideoClipTimingFingerprint>,
    graph_nodes: Vec<GraphNodeFingerprint<'a>>,
}

fn file_stamp(path: &Path) -> (u64, u128) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    (meta.len(), mtime_ns)
}

fn build_audio_render_key<'a>(
    project: &'a Project,
    duration_us: i64,
    selected: Option<&[&'a Track]>,
    time_basis: TimeBasis,
    req_range: [i64; 2],
    src_range: [i64; 2],
) -> AudioRenderKey<'a> {
    let playback = project.playback_range(duration_us);
    let (video_audio_fallback, selected_slice): (Option<(String, u64, u128)>, &[&'a Track]) =
        match selected {
            Some(tracks) => (None, tracks),
            None => {
                let (len, mtime_ns) = file_stamp(&project.video);
                (
                    Some((project.video.to_string_lossy().into_owned(), len, mtime_ns)),
                    &[],
                )
            }
        };
    let tracks = selected_slice
        .iter()
        .map(|track| {
            let (file_len, mtime_ns) = file_stamp(&track.path);
            AudioTrackFingerprint {
                name: &track.name,
                path: track.path.to_string_lossy().into_owned(),
                file_len,
                mtime_ns,
                offset_us: track.offset_us,
                gain_bits: track.gain.to_bits(),
                muted: project.is_audio_track_muted(&track.name),
            }
        })
        .collect();
    let audio_clips = project
        .audio_clips
        .iter()
        .filter(|clip| selected_slice.iter().any(|t| t.name == clip.track_id))
        .map(|clip| AudioClipFingerprint {
            id: &clip.id,
            track_id: &clip.track_id,
            source_start_us: clip.source_start_us,
            source_end_us: clip.source_end_us,
            timeline_start_us: clip.timeline_start_us,
            gain_bits: clip.gain.to_bits(),
            fade_in_us: clip.fade_in_us,
            fade_out_us: clip.fade_out_us,
        })
        .collect();
    let video_clips = project
        .effective_video_clips(duration_us)
        .into_iter()
        .map(|clip| VideoClipTimingFingerprint {
            source_start_us: clip.source_start_us,
            source_end_us: clip.source_end_us,
            timeline_start_us: clip.timeline_start_us,
            speed_bits: clip.speed.to_bits(),
        })
        .collect();
    let mut graph_nodes = Vec::new();
    for track in selected_slice {
        for node in project
            .processing_graph
            .ordered_nodes_for(GraphNodeKind::Audio, Some(&track.name))
        {
            graph_nodes.push(GraphNodeFingerprint {
                id: &node.id,
                target_track_id: node.target_track_id.as_deref(),
                filter: &node.filter,
                params: &node.params,
            });
        }
    }
    for scope in [Some("mix"), None] {
        for node in project
            .processing_graph
            .ordered_nodes_for(GraphNodeKind::Audio, scope)
        {
            graph_nodes.push(GraphNodeFingerprint {
                id: &node.id,
                target_track_id: node.target_track_id.as_deref(),
                filter: &node.filter,
                params: &node.params,
            });
        }
    }
    AudioRenderKey {
        time_basis,
        req_range,
        src_range,
        duration_us,
        playback_start_us: playback.source_start_us,
        playback_end_us: playback.source_end_us,
        video_audio_fallback,
        tracks,
        audio_clips,
        video_clips,
        graph_nodes,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn loudness_cache_key(
    project: &Project,
    duration_us: i64,
    selected: Option<&[&Track]>,
    time_basis: TimeBasis,
    req_range: [i64; 2],
    src_range: [i64; 2],
    include_short_term_series: bool,
    series_step_ms: i64,
    clipping_threshold_dbtp: f64,
) -> String {
    #[derive(Serialize)]
    struct Key<'a> {
        version: u32,
        audio: AudioRenderKey<'a>,
        include_short_term_series: bool,
        series_step_ms: i64,
        clipping_threshold_bits: u64,
    }
    let key = Key {
        version: LOUDNESS_CACHE_VERSION,
        audio: build_audio_render_key(
            project,
            duration_us,
            selected,
            time_basis,
            req_range,
            src_range,
        ),
        include_short_term_series,
        series_step_ms,
        clipping_threshold_bits: clipping_threshold_dbtp.to_bits(),
    };
    let encoded = serde_json::to_vec(&key).expect("loudness cache key serializes");
    sha256_prefixed(&encoded)
        .strip_prefix("sha256:")
        .unwrap_or_default()
        .to_owned()
}

#[allow(clippy::too_many_arguments)]
pub fn waveform_cache_key(
    project: &Project,
    duration_us: i64,
    selected: Option<&[&Track]>,
    time_basis: TimeBasis,
    req_range: [i64; 2],
    src_range: [i64; 2],
    requested_bin_ms: i64,
    silence_threshold_dbfs: f64,
    min_silence_ms: i64,
) -> String {
    #[derive(Serialize)]
    struct Key<'a> {
        version: u32,
        audio: AudioRenderKey<'a>,
        requested_bin_ms: i64,
        silence_threshold_bits: u64,
        min_silence_ms: i64,
    }
    let key = Key {
        version: WAVEFORM_CACHE_VERSION,
        audio: build_audio_render_key(
            project,
            duration_us,
            selected,
            time_basis,
            req_range,
            src_range,
        ),
        requested_bin_ms,
        silence_threshold_bits: silence_threshold_dbfs.to_bits(),
        min_silence_ms,
    };
    let encoded = serde_json::to_vec(&key).expect("waveform cache key serializes");
    sha256_prefixed(&encoded)
        .strip_prefix("sha256:")
        .unwrap_or_default()
        .to_owned()
}
