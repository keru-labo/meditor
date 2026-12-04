use crate::{
    history::EditHistory,
    subtitle_style::{
        ResolvedSubtitleStyle, SubtitleStyle, SubtitleStylePatch, resolve_subtitle_style,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub const PROJECT_VERSION: u32 = 3;
pub const DEFAULT_VIDEO_TRACK_ID: &str = "video_main";
pub const SECOND: i64 = 1_000_000;
pub const MAX_DURATION: i64 = 24 * 60 * 60 * SECOND;
const MAX_CAPTIONS: usize = 1_000_000;
const MAX_VIDEO_TRACKS: usize = 16;
const MAX_VIDEO_CLIPS: usize = 10_000;
const MAX_AUDIO_CLIPS: usize = 10_000;
const MAX_GRAPH_NODES: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Caption {
    pub id: String,
    pub start_us: i64,
    pub end_us: i64,
    pub speaker: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub path: PathBuf,
    pub name: String,
    #[serde(default)]
    pub offset_us: i64,
    #[serde(default = "unity_gain")]
    pub gain: f64,
}

fn unity_gain() -> f64 {
    1.0
}

fn half_f64() -> f64 {
    0.5
}

fn default_video_track_id() -> String {
    DEFAULT_VIDEO_TRACK_ID.to_owned()
}

fn default_out_port() -> String {
    "out".to_owned()
}

fn default_in_port() -> String {
    "in".to_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipRange {
    pub source_start_us: i64,
    pub source_end_us: i64,
}

impl ClipRange {
    pub fn valid_for(self, duration: i64) -> bool {
        matches!(self.source_start_us, 0..=MAX_DURATION)
            && self.source_start_us < self.source_end_us
            && self.source_end_us <= duration.min(MAX_DURATION)
    }

    pub fn duration(self) -> i64 {
        self.source_end_us - self.source_start_us
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTrack {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub layer: i32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub muted: bool,
}

impl VideoTrack {
    pub fn default_main() -> Self {
        Self {
            id: DEFAULT_VIDEO_TRACK_ID.to_owned(),
            name: "メイン映像".to_owned(),
            layer: 0,
            muted: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipTransform {
    #[serde(default)]
    pub position_x: f64,
    #[serde(default)]
    pub position_y: f64,
    #[serde(default = "unity_gain")]
    pub scale: f64,
    #[serde(default)]
    pub crop_x: f64,
    #[serde(default)]
    pub crop_y: f64,
    #[serde(default = "unity_gain")]
    pub crop_w: f64,
    #[serde(default = "unity_gain")]
    pub crop_h: f64,
}

impl Default for ClipTransform {
    fn default() -> Self {
        Self {
            position_x: 0.0,
            position_y: 0.0,
            scale: 1.0,
            crop_x: 0.0,
            crop_y: 0.0,
            crop_w: 1.0,
            crop_h: 1.0,
        }
    }
}

impl ClipTransform {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.position_x.is_finite()
                && self.position_y.is_finite()
                && self.scale.is_finite()
                && self.crop_x.is_finite()
                && self.crop_y.is_finite()
                && self.crop_w.is_finite()
                && self.crop_h.is_finite(),
            "クリップ変形パラメータは有限数で指定してください"
        );
        ensure!(
            (0.05..=10.0).contains(&self.scale),
            "クリップ拡大率は 0.05〜10.0 の範囲で指定してください"
        );
        ensure!(
            (0.0..=1.0).contains(&self.crop_x)
                && (0.0..=1.0).contains(&self.crop_y)
                && self.crop_w > 0.0
                && self.crop_h > 0.0
                && self.crop_x + self.crop_w <= 1.0 + 1e-6
                && self.crop_y + self.crop_h <= 1.0 + 1e-6,
            "クリップのクロップ領域が 0.0〜1.0 の範囲外です"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoClip {
    pub id: String,
    #[serde(default = "default_video_track_id")]
    pub track_id: String,
    /// Empty path means the project's primary `video` file.
    #[serde(default, skip_serializing_if = "is_empty_path")]
    pub source: PathBuf,
    pub source_start_us: i64,
    pub source_end_us: i64,
    pub timeline_start_us: i64,
    #[serde(default = "unity_gain")]
    pub speed: f64,
    #[serde(default, skip_serializing_if = "ClipTransform::is_default")]
    pub transform: ClipTransform,
}

impl VideoClip {
    pub fn source_duration_us(&self) -> i64 {
        self.source_end_us - self.source_start_us
    }

    pub fn timeline_duration_us(&self) -> i64 {
        let src = self.source_duration_us();
        if (self.speed - 1.0).abs() < 1e-9 {
            src
        } else {
            ((src as f64) / self.speed).round().max(1.0) as i64
        }
    }

    pub fn timeline_end_us(&self) -> i64 {
        self.timeline_start_us
            .saturating_add(self.timeline_duration_us())
    }

    /// DESIGN.md §0.2 conversion: `timeline_us = (source_us - source_start_us) / speed + timeline_start_us`.
    pub fn source_to_timeline_us(&self, source_us: i64) -> Option<i64> {
        if source_us < self.source_start_us || source_us > self.source_end_us {
            return None;
        }
        let offset = source_us - self.source_start_us;
        let scaled = if (self.speed - 1.0).abs() < 1e-9 {
            offset
        } else {
            ((offset as f64) / self.speed).round() as i64
        };
        Some(self.timeline_start_us + scaled)
    }

    /// Inverse conversion from timeline time `[timeline_start_us, timeline_end_us]` to source time.
    pub fn timeline_to_source_us(&self, timeline_us: i64) -> Option<i64> {
        let end = self.timeline_end_us();
        if timeline_us < self.timeline_start_us || timeline_us > end {
            return None;
        }
        let offset = timeline_us - self.timeline_start_us;
        let source_offset = if (self.speed - 1.0).abs() < 1e-9 {
            offset
        } else {
            ((offset as f64) * self.speed).round() as i64
        };
        Some((self.source_start_us + source_offset).clamp(self.source_start_us, self.source_end_us))
    }

    pub fn validate(&self, source_duration_limit: i64) -> Result<()> {
        ensure!(!self.id.is_empty(), "クリップ ID が空です");
        ensure!(!self.track_id.is_empty(), "クリップのトラック ID が空です");
        ensure!(
            self.source_start_us >= 0
                && self.source_start_us < self.source_end_us
                && self.source_end_us <= source_duration_limit.min(MAX_DURATION),
            "クリップ {} の素材区間 [{}, {}) が無効です",
            self.id,
            self.source_start_us,
            self.source_end_us
        );
        ensure!(
            self.speed.is_finite() && (0.25..=4.0).contains(&self.speed),
            "クリップ {} の再生速度は 0.25〜4.0 の範囲で指定してください",
            self.id
        );
        ensure!(
            self.timeline_start_us >= 0 && self.timeline_end_us() <= MAX_DURATION,
            "クリップ {} のタイムライン配置時刻が無効です",
            self.id
        );
        self.transform.validate()?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioClip {
    pub id: String,
    pub track_id: String,
    pub source_start_us: i64,
    pub source_end_us: i64,
    pub timeline_start_us: i64,
    #[serde(default = "unity_gain")]
    pub gain: f64,
    #[serde(default)]
    pub fade_in_us: i64,
    #[serde(default)]
    pub fade_out_us: i64,
}

impl AudioClip {
    pub fn duration_us(&self) -> i64 {
        self.source_end_us - self.source_start_us
    }

    pub fn timeline_end_us(&self) -> i64 {
        self.timeline_start_us.saturating_add(self.duration_us())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(!self.id.is_empty(), "音声クリップ ID が空です");
        ensure!(
            !self.track_id.is_empty(),
            "音声クリップの track_id が空です"
        );
        ensure!(
            self.source_start_us >= 0
                && self.source_start_us < self.source_end_us
                && self.source_end_us <= MAX_DURATION,
            "音声クリップ {} の素材区間が無効です",
            self.id
        );
        ensure!(
            self.timeline_start_us >= 0 && self.timeline_end_us() <= MAX_DURATION,
            "音声クリップ {} のタイムライン配置時刻が無効です",
            self.id
        );
        ensure!(
            self.gain.is_finite() && (0.0..=4.0).contains(&self.gain),
            "音声クリップ {} のゲインは 0.0〜4.0 の範囲で指定してください",
            self.id
        );
        let dur = self.duration_us();
        ensure!(
            self.fade_in_us >= 0
                && self.fade_out_us >= 0
                && self.fade_in_us.saturating_add(self.fade_out_us) <= dur,
            "音声クリップ {} のフェード長がクリップ長を超えています",
            self.id
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanvasAspect {
    #[default]
    #[serde(rename = "source")]
    Source,
    #[serde(rename = "16:9")]
    Landscape16x9,
    #[serde(rename = "9:16")]
    Portrait9x16,
}

impl CanvasAspect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Landscape16x9 => "16:9",
            Self::Portrait9x16 => "9:16",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "source" => Ok(Self::Source),
            "16:9" | "landscape" => Ok(Self::Landscape16x9),
            "9:16" | "portrait" => Ok(Self::Portrait9x16),
            other => bail!("未対応の縦横比です: {other} (source / 16:9 / 9:16 のみ対応)"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasFitMode {
    #[default]
    Contain,
    Cover,
}

impl CanvasFitMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "contain" => Ok(Self::Contain),
            "cover" => Ok(Self::Cover),
            other => bail!("未対応の fit_mode です: {other} (contain / cover のみ対応)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoCanvas {
    #[serde(default)]
    pub aspect_ratio: CanvasAspect,
    #[serde(default)]
    pub fit_mode: CanvasFitMode,
    /// Horizontal crop anchor in `0.0..=1.0` (`0.5` = centered).
    #[serde(default = "half_f64")]
    pub crop_x: f64,
    /// Vertical crop anchor in `0.0..=1.0` (`0.5` = centered).
    #[serde(default = "half_f64")]
    pub crop_y: f64,
    #[serde(default)]
    pub background_color: [u8; 3],
}

impl Default for VideoCanvas {
    fn default() -> Self {
        Self {
            aspect_ratio: CanvasAspect::Source,
            fit_mode: CanvasFitMode::Contain,
            crop_x: 0.5,
            crop_y: 0.5,
            background_color: [0, 0, 0],
        }
    }
}

impl VideoCanvas {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.crop_x.is_finite()
                && self.crop_y.is_finite()
                && (0.0..=1.0).contains(&self.crop_x)
                && (0.0..=1.0).contains(&self.crop_y),
            "キャンバスの切り抜き位置 (crop_x, crop_y) は 0.0〜1.0 の範囲で指定してください"
        );
        Ok(())
    }

    pub fn output_dimensions(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        match self.aspect_ratio {
            CanvasAspect::Source => (src_w, src_h),
            CanvasAspect::Landscape16x9 => (1280, 720),
            CanvasAspect::Portrait9x16 => (720, 1280),
        }
    }

    pub fn video_filter(&self) -> String {
        let (width, height) = match self.aspect_ratio {
            CanvasAspect::Source => return "pad=ceil(iw/2)*2:ceil(ih/2)*2".to_owned(),
            CanvasAspect::Landscape16x9 => (1280, 720),
            CanvasAspect::Portrait9x16 => (720, 1280),
        };
        let [r, g, b] = self.background_color;
        let bg = format!("0x{r:02X}{g:02X}{b:02X}");
        match self.fit_mode {
            CanvasFitMode::Contain => format!(
                "scale=w='max(2,trunc(min({width},{height}*dar)/2)*2)':\
                 h='max(2,trunc(min({height},{width}/dar)/2)*2)',\
                 setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color={bg}"
            ),
            CanvasFitMode::Cover => format!(
                "scale=w='max(2,trunc(max({width},{height}*dar)/2)*2)':\
                 h='max(2,trunc(max({height},{width}/dar)/2)*2)',\
                 setsar=1,crop={width}:{height}:'(iw-{width})*{:.4}':'(ih-{height})*{:.4}'",
                self.crop_x, self.crop_y
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphNodeKind {
    Audio,
    Video,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: String,
    pub kind: GraphNodeKind,
    pub filter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_track_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Value>,
}

const KNOWN_AUDIO_FILTERS: &[&str] = &[
    "alimiter",
    "acompressor",
    "volume",
    "highpass",
    "lowpass",
    "equalizer",
    "afftdn",
    "agate",
    "dynaudnorm",
    "loudnorm",
    "afade",
    "anull",
];

const KNOWN_VIDEO_FILTERS: &[&str] = &[
    "eq", "scale", "crop", "pad", "boxblur", "gblur", "unsharp", "hue", "fade", "hflip", "vflip",
    "null",
];

pub fn infer_filter_kind(filter: &str) -> Option<GraphNodeKind> {
    if KNOWN_AUDIO_FILTERS.contains(&filter) {
        Some(GraphNodeKind::Audio)
    } else if KNOWN_VIDEO_FILTERS.contains(&filter) {
        Some(GraphNodeKind::Video)
    } else {
        None
    }
}

impl GraphNode {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.id.is_empty(), "処理グラフのノード ID が空です");
        ensure!(
            !self.filter.is_empty()
                && self
                    .filter
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
            "処理グラフのフィルター名が無効です: {}",
            self.filter
        );
        let expected_kind = infer_filter_kind(&self.filter).with_context(|| {
            format!(
                "未対応または利用できない FFmpeg フィルターです: {}",
                self.filter
            )
        })?;
        ensure!(
            expected_kind == self.kind,
            "ノード {} の種別 ({:?}) とフィルター {} ({:?}) が一致しません",
            self.id,
            self.kind,
            self.filter,
            expected_kind
        );
        for (key, value) in &self.params {
            ensure!(
                !key.is_empty()
                    && key
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
                "ノード {} のパラメータ名が無効です: {key}",
                self.id
            );
            match value {
                Value::Bool(_) => {}
                Value::Number(num) => {
                    ensure!(
                        num.as_f64().is_some_and(f64::is_finite),
                        "ノード {} のパラメータ {key} は有限数である必要があります",
                        self.id
                    );
                }
                Value::String(s) => {
                    ensure!(
                        !s.chars().any(|ch| ch.is_control()
                            || matches!(ch, ';' | ',' | '[' | ']' | '\'' | '"')),
                        "ノード {} のパラメータ {key} に使用できない文字が含まれています",
                        self.id
                    );
                }
                _ => bail!(
                    "ノード {} のパラメータ {key} は数値・真偽値・文字列のいずれかで指定してください",
                    self.id
                ),
            }
        }
        Ok(())
    }

    /// Renders this node into a safe FFmpeg filter expression (e.g. `alimiter=attack=5:level=0:limit=0.891251:release=50`).
    pub fn to_ffmpeg_filter(&self) -> Result<String> {
        self.validate()?;
        if self.params.is_empty() {
            return Ok(self.filter.clone());
        }
        let mut pairs = Vec::with_capacity(self.params.len());
        for (key, value) in &self.params {
            let formatted = match value {
                Value::Bool(b) => {
                    if *b {
                        "1".to_owned()
                    } else {
                        "0".to_owned()
                    }
                }
                Value::Number(n) => {
                    let f = n.as_f64().unwrap_or(0.0);
                    // DESIGN.md §2.2 expresses alimiter `limit` in dB (e.g. -1.0 dBTP),
                    // whereas FFmpeg `alimiter` expects a linear ceiling in [0.0625, 1.0].
                    if self.filter == "alimiter" && key == "limit" && f <= 0.0 {
                        let linear = 10_f64.powf(f / 20.0).clamp(0.0625, 1.0);
                        format!("{linear:.6}")
                    } else if f.fract() == 0.0 && f.abs() < 1e12 {
                        format!("{}", f as i64)
                    } else {
                        format!("{f:.6}")
                    }
                }
                Value::String(s) => s.clone(),
                _ => unreachable!("validated above"),
            };
            pairs.push(format!("{key}={formatted}"));
        }
        Ok(format!("{}={}", self.filter, pairs.join(":")))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphConnection {
    pub from_node_id: String,
    #[serde(default = "default_out_port")]
    pub from_port: String,
    pub to_node_id: String,
    #[serde(default = "default_in_port")]
    pub to_port: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessingGraph {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<GraphNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<GraphConnection>,
}

impl ProcessingGraph {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.connections.is_empty()
    }

    pub fn validate(&self, audio_tracks: &[Track], video_tracks: &[VideoTrack]) -> Result<()> {
        ensure!(
            self.nodes.len() <= MAX_GRAPH_NODES,
            "処理グラフのノード数が上限 ({MAX_GRAPH_NODES}) を超えました"
        );
        let mut node_kinds = HashMap::with_capacity(self.nodes.len());
        for node in &self.nodes {
            node.validate()?;
            ensure!(
                node_kinds.insert(node.id.as_str(), node.kind).is_none(),
                "処理グラフのノード ID が重複しています: {}",
                node.id
            );
            if let Some(track_id) = &node.target_track_id
                && track_id != "mix"
            {
                match node.kind {
                    GraphNodeKind::Audio => {
                        ensure!(
                            audio_tracks.iter().any(|t| t.name == *track_id),
                            "ノード {} の対象音声トラックが見つかりません: {track_id}",
                            node.id
                        );
                    }
                    GraphNodeKind::Video => {
                        ensure!(
                            video_tracks.iter().any(|t| t.id == *track_id),
                            "ノード {} の対象映像トラックが見つかりません: {track_id}",
                            node.id
                        );
                    }
                }
            }
        }

        let mut indegree: HashMap<&str, usize> =
            node_kinds.keys().map(|&id| (id, 0usize)).collect();
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for conn in &self.connections {
            ensure!(
                conn.from_node_id != conn.to_node_id,
                "ノード {} を自身へ接続できません",
                conn.from_node_id
            );
            let from_kind = *node_kinds
                .get(conn.from_node_id.as_str())
                .with_context(|| format!("接続元ノードが見つかりません: {}", conn.from_node_id))?;
            let to_kind = *node_kinds
                .get(conn.to_node_id.as_str())
                .with_context(|| format!("接続先ノードが見つかりません: {}", conn.to_node_id))?;
            ensure!(
                from_kind == to_kind,
                "種類の異なる端子は接続できません: {} ({:?}) -> {} ({:?})",
                conn.from_node_id,
                from_kind,
                conn.to_node_id,
                to_kind
            );
            adj.entry(conn.from_node_id.as_str())
                .or_default()
                .push(conn.to_node_id.as_str());
            *indegree.get_mut(conn.to_node_id.as_str()).unwrap() += 1;
        }

        let mut queue: VecDeque<&str> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut visited = 0usize;
        while let Some(node) = queue.pop_front() {
            visited += 1;
            if let Some(nexts) = adj.get(node) {
                for &next in nexts {
                    let deg = indegree.get_mut(next).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(next);
                    }
                }
            }
        }
        ensure!(
            visited == self.nodes.len(),
            "処理グラフに循環接続が含まれています"
        );
        Ok(())
    }

    /// Returns nodes of the given `kind` matching `target_track_id` in topological order.
    pub fn ordered_nodes_for(&self, kind: GraphNodeKind, target: Option<&str>) -> Vec<&GraphNode> {
        let matching: Vec<&GraphNode> = self
            .nodes
            .iter()
            .filter(|n| n.kind == kind && n.target_track_id.as_deref() == target)
            .collect();
        let ids: HashSet<&str> = matching.iter().map(|n| n.id.as_str()).collect();
        let mut indegree: HashMap<&str, usize> =
            matching.iter().map(|n| (n.id.as_str(), 0)).collect();
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for conn in &self.connections {
            if ids.contains(conn.from_node_id.as_str()) && ids.contains(conn.to_node_id.as_str()) {
                adj.entry(conn.from_node_id.as_str())
                    .or_default()
                    .push(conn.to_node_id.as_str());
                *indegree.get_mut(conn.to_node_id.as_str()).unwrap() += 1;
            }
        }
        let by_id: HashMap<&str, &GraphNode> =
            matching.iter().map(|n| (n.id.as_str(), *n)).collect();
        let mut queue: VecDeque<&str> = matching
            .iter()
            .filter_map(|n| (indegree[n.id.as_str()] == 0).then_some(n.id.as_str()))
            .collect();
        let mut out = Vec::with_capacity(matching.len());
        while let Some(id) = queue.pop_front() {
            if let Some(&node) = by_id.get(id) {
                out.push(node);
            }
            if let Some(nexts) = adj.get(id) {
                for &next in nexts {
                    let deg = indegree.get_mut(next).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(next);
                    }
                }
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyMetadata {
    pub source_sha256: String,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub crf: u8,
    pub pts_origin_us: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    version: u32,
    pub video: PathBuf,
    #[serde(default)]
    pub proxy: PathBuf,
    pub audio: Vec<Track>,
    pub captions: Vec<Caption>,
    #[serde(default, skip_serializing_if = "SubtitleStyle::is_default")]
    pub subtitle_style: SubtitleStyle,
    #[serde(default, skip_serializing_if = "is_false")]
    pub captions_use_source_time: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<ClipRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edit_history: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video_tracks: Vec<VideoTrack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video_clips: Vec<VideoClip>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_clips: Vec<AudioClip>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub muted_audio_tracks: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "VideoCanvas::is_default")]
    pub canvas: VideoCanvas,
    #[serde(default, skip_serializing_if = "ProcessingGraph::is_empty")]
    pub processing_graph: ProcessingGraph,
    #[serde(default, skip_serializing_if = "SubtitleStylePatch::is_empty")]
    pub project_subtitle_style_patch: SubtitleStylePatch,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub speaker_subtitle_styles: BTreeMap<String, SubtitleStylePatch>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subtitle_style_overrides: BTreeMap<String, SubtitleStylePatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_metadata: Option<ProxyMetadata>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub edited_caption_ids: BTreeSet<String>,
}

impl Project {
    pub fn new(video: PathBuf, audio: Vec<Track>) -> Result<Self> {
        let project = Self {
            version: PROJECT_VERSION,
            video,
            proxy: PathBuf::new(),
            audio,
            captions: Vec::new(),
            subtitle_style: SubtitleStyle::default(),
            captions_use_source_time: false,
            clip: None,
            edit_history: None,
            video_tracks: vec![VideoTrack::default_main()],
            video_clips: Vec::new(),
            audio_clips: Vec::new(),
            muted_audio_tracks: BTreeSet::new(),
            canvas: VideoCanvas::default(),
            processing_graph: ProcessingGraph::default(),
            project_subtitle_style_patch: SubtitleStylePatch::default(),
            speaker_subtitle_styles: BTreeMap::new(),
            subtitle_style_overrides: BTreeMap::new(),
            proxy_metadata: None,
            edited_caption_ids: BTreeSet::new(),
        };
        project.validate()?;
        Ok(project)
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn load(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let directory = path
            .parent()
            .context("プロジェクトのフォルダーがありません")?;
        let mut project: Self = serde_json::from_reader(File::open(&path)?)
            .context("プロジェクト JSON を読み込めません")?;
        project.migrate_to_v3()?;
        project.validate()?;
        for media in project.media_paths_mut() {
            if !media.as_os_str().is_empty() {
                *media = directory.join(&*media);
            }
        }
        project.captions.sort_by_key(|caption| caption.start_us);
        Ok(project)
    }

    fn migrate_to_v3(&mut self) -> Result<()> {
        match (self.version, self.clip) {
            (1, None) => {
                if self.video_tracks.is_empty() {
                    self.video_tracks.push(VideoTrack::default_main());
                }
                self.version = PROJECT_VERSION;
            }
            (2, Some(range)) => {
                ensure!(range.valid_for(MAX_DURATION), "素材区間が無効です");
                if self.video_tracks.is_empty() {
                    self.video_tracks.push(VideoTrack::default_main());
                }
                if self.video_clips.is_empty() {
                    self.video_clips.push(VideoClip {
                        id: "clip_01".to_owned(),
                        track_id: self.video_tracks[0].id.clone(),
                        source: PathBuf::new(),
                        source_start_us: range.source_start_us,
                        source_end_us: range.source_end_us,
                        timeline_start_us: 0,
                        speed: 1.0,
                        transform: ClipTransform::default(),
                    });
                }
                self.version = PROJECT_VERSION;
            }
            (PROJECT_VERSION, _) => {
                if self.video_tracks.is_empty() {
                    self.video_tracks.push(VideoTrack::default_main());
                }
                if let Some(range) = self.clip {
                    ensure!(range.valid_for(MAX_DURATION), "素材区間が無効です");
                }
            }
            _ => bail!("未対応のプロジェクト形式です"),
        }
        Ok(())
    }

    pub fn save(&mut self, path: &Path) -> Result<()> {
        self.version = PROJECT_VERSION;
        if self.video_tracks.is_empty() {
            self.video_tracks.push(VideoTrack::default_main());
        }
        self.validate()?;
        let path = std::path::absolute(path)?;
        let directory = path
            .parent()
            .context("プロジェクトのフォルダーがありません")?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        let media_paths = self
            .media_paths_mut()
            .map(|media| {
                if media.is_absolute() {
                    let relative = pathdiff::diff_paths(&*media, directory);
                    if let Some(relative) = relative {
                        return Some(std::mem::replace(media, relative));
                    }
                }
                None
            })
            .collect::<Vec<_>>();
        let result = serde_json::to_writer_pretty(&mut staged, self);
        for (media, original) in self.media_paths_mut().zip(media_paths) {
            if let Some(original) = original {
                *media = original;
            }
        }
        result?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged.persist(&path)?;
        Ok(())
    }

    pub fn set_clip(&mut self, range: ClipRange, duration: i64) -> Result<()> {
        self.set_clip_override(Some(range), duration)
    }

    pub fn take_edit_history(&mut self, duration: i64) -> Result<EditHistory> {
        match self.edit_history.take() {
            Some(archive) => EditHistory::restore(&archive, self, duration),
            None => Ok(EditHistory::default()),
        }
    }

    pub fn save_with_history(&mut self, path: &Path, history: &EditHistory) -> Result<()> {
        let archive = history.archive()?;
        let previous = std::mem::replace(&mut self.edit_history, archive);
        let result = self.save(path);
        self.edit_history = previous;
        result
    }

    pub(crate) fn set_clip_override(
        &mut self,
        range: Option<ClipRange>,
        duration: i64,
    ) -> Result<()> {
        ensure!(
            range.is_none_or(|range| range.valid_for(duration)),
            "素材内の有効な開始・終了時刻を入力してください"
        );
        self.clip = range;
        if self.video_tracks.is_empty() {
            self.video_tracks.push(VideoTrack::default_main());
        }
        match range {
            Some(r) => {
                self.video_clips = vec![VideoClip {
                    id: "clip_01".to_owned(),
                    track_id: self.video_tracks[0].id.clone(),
                    source: PathBuf::new(),
                    source_start_us: r.source_start_us,
                    source_end_us: r.source_end_us,
                    timeline_start_us: 0,
                    speed: 1.0,
                    transform: ClipTransform::default(),
                }];
            }
            None => {
                self.video_clips.clear();
            }
        }
        self.version = PROJECT_VERSION;
        Ok(())
    }

    pub fn playback_range(&self, duration: i64) -> ClipRange {
        if let Some(range) = self.clip {
            return range;
        }
        if self.video_clips.len() == 1 {
            let clip = &self.video_clips[0];
            return ClipRange {
                source_start_us: clip.source_start_us,
                source_end_us: clip.source_end_us,
            };
        }
        ClipRange {
            source_start_us: 0,
            source_end_us: duration,
        }
    }

    /// Returns the active video clips sorted by timeline start, synthesizing an implicit
    /// full-range clip when no explicit v3 `video_clips` are present.
    pub fn effective_video_clips(&self, duration_us: i64) -> Vec<VideoClip> {
        if !self.video_clips.is_empty() {
            let mut clips = self.video_clips.clone();
            clips.sort_by_key(|c| (c.timeline_start_us, c.id.clone()));
            return clips;
        }
        let range = self.playback_range(duration_us);
        let track_id = self
            .video_tracks
            .first()
            .map(|t| t.id.clone())
            .unwrap_or_else(default_video_track_id);
        vec![VideoClip {
            id: "clip_01".to_owned(),
            track_id,
            source: PathBuf::new(),
            source_start_us: range.source_start_us,
            source_end_us: range.source_end_us,
            timeline_start_us: 0,
            speed: 1.0,
            transform: ClipTransform::default(),
        }]
    }

    pub fn timeline_duration_us(&self, duration_us: i64) -> i64 {
        if self.video_clips.is_empty() {
            return self.playback_range(duration_us).duration();
        }
        self.video_clips
            .iter()
            .map(VideoClip::timeline_end_us)
            .max()
            .unwrap_or(0)
            .max(1)
    }

    /// Maps a timeline timestamp to `(clip_id, source_path, source_us)` across v3 clips.
    pub fn resolve_timeline_point(
        &self,
        duration_us: i64,
        timeline_us: i64,
    ) -> Option<(String, PathBuf, i64)> {
        let clips = self.effective_video_clips(duration_us);
        for clip in &clips {
            if timeline_us >= clip.timeline_start_us && timeline_us < clip.timeline_end_us() {
                let source_us = clip.timeline_to_source_us(timeline_us)?;
                let path = if clip.source.as_os_str().is_empty() {
                    self.video.clone()
                } else {
                    clip.source.clone()
                };
                return Some((clip.id.clone(), path, source_us));
            }
        }
        None
    }

    pub fn is_audio_track_muted(&self, track_name: &str) -> bool {
        self.muted_audio_tracks.contains(track_name)
    }

    pub fn resolve_caption_style(&self, caption: &Caption) -> ResolvedSubtitleStyle {
        resolve_subtitle_style(
            &self.subtitle_style,
            &self.project_subtitle_style_patch,
            &self.speaker_subtitle_styles,
            &self.subtitle_style_overrides,
            &caption.speaker,
            &caption.id,
        )
    }

    /// Add this offset to a playhead position to look up a stored caption.
    /// Subtract it from a stored caption time to place the caption on the timeline.
    pub fn caption_time_offset(&self, range: ClipRange) -> i64 {
        if self.captions_use_source_time {
            range.source_start_us
        } else {
            0
        }
    }

    fn media_paths_mut(&mut self) -> impl Iterator<Item = &mut PathBuf> {
        [&mut self.video, &mut self.proxy]
            .into_iter()
            .chain(self.audio.iter_mut().map(|track| &mut track.path))
            .chain(self.video_clips.iter_mut().map(|clip| &mut clip.source))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(!self.video.as_os_str().is_empty(), "元動画が必要です");
        self.subtitle_style.validate()?;
        self.project_subtitle_style_patch.validate()?;
        for (speaker, patch) in &self.speaker_subtitle_styles {
            ensure!(!speaker.is_empty(), "話者別スタイルの話者名が空です");
            patch.validate()?;
        }
        for (subtitle_id, patch) in &self.subtitle_style_overrides {
            ensure!(!subtitle_id.is_empty(), "個別スタイルの字幕 ID が空です");
            patch.validate()?;
        }
        self.canvas.validate()?;

        match (self.version, self.clip) {
            (1, None) => {}
            (2, Some(range)) => ensure!(range.valid_for(MAX_DURATION), "素材区間が無効です"),
            (PROJECT_VERSION, range) => {
                if let Some(range) = range {
                    ensure!(range.valid_for(MAX_DURATION), "素材区間が無効です");
                }
            }
            _ => bail!("未対応のプロジェクト形式です"),
        }

        ensure!(
            self.video_tracks.len() <= MAX_VIDEO_TRACKS,
            "映像トラック数が上限を超えました"
        );
        let mut video_track_ids = HashSet::with_capacity(self.video_tracks.len());
        for vt in &self.video_tracks {
            ensure!(
                !vt.id.is_empty() && video_track_ids.insert(vt.id.as_str()),
                "映像トラック ID が無効または重複しています"
            );
        }

        ensure!(
            self.video_clips.len() <= MAX_VIDEO_CLIPS,
            "映像クリップ件数が上限を超えました"
        );
        let mut video_clip_ids = HashSet::with_capacity(self.video_clips.len());
        for clip in &self.video_clips {
            clip.validate(MAX_DURATION)?;
            ensure!(
                video_clip_ids.insert(clip.id.as_str()),
                "映像クリップ ID が重複しています: {}",
                clip.id
            );
            if !self.video_tracks.is_empty() {
                ensure!(
                    video_track_ids.contains(clip.track_id.as_str()),
                    "映像クリップ {} の参照先トラックが見つかりません: {}",
                    clip.id,
                    clip.track_id
                );
            }
        }

        ensure!(self.audio.len() <= 32, "音声は32トラックまでです");
        let mut audio_track_names = HashSet::with_capacity(self.audio.len());
        for track in &self.audio {
            ensure!(
                !track.path.as_os_str().is_empty()
                    && (-MAX_DURATION..=MAX_DURATION).contains(&track.offset_us)
                    && track.gain.is_finite()
                    && (0.0..=4.0).contains(&track.gain),
                "無効な音声トラックです"
            );
            audio_track_names.insert(track.name.as_str());
        }

        ensure!(
            self.audio_clips.len() <= MAX_AUDIO_CLIPS,
            "音声クリップ件数が上限を超えました"
        );
        let mut audio_clip_ids = HashSet::with_capacity(self.audio_clips.len());
        for clip in &self.audio_clips {
            clip.validate()?;
            ensure!(
                audio_clip_ids.insert(clip.id.as_str()),
                "音声クリップ ID が重複しています: {}",
                clip.id
            );
            ensure!(
                audio_track_names.contains(clip.track_id.as_str()),
                "音声クリップ {} の参照先トラックが見つかりません: {}",
                clip.id,
                clip.track_id
            );
        }

        self.processing_graph
            .validate(&self.audio, &self.video_tracks)?;

        ensure!(
            self.captions.len() <= MAX_CAPTIONS,
            "字幕件数が上限を超えました"
        );
        let mut ids = HashSet::with_capacity(self.captions.len());
        for caption in &self.captions {
            ensure!(
                caption.start_us >= 0
                    && caption.start_us < caption.end_us
                    && caption.end_us <= MAX_DURATION
                    && !caption.id.is_empty()
                    && ids.insert(&caption.id),
                "字幕の時刻または ID が無効です"
            );
        }
        Ok(())
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_empty_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

pub fn import_srt(path: &Path) -> Result<Vec<Caption>> {
    let input = fs::read_to_string(path)?;
    let mut lines = input.trim_start_matches('\u{feff}').lines().peekable();
    static INTERVAL: OnceLock<regex::Regex> = OnceLock::new();
    let interval = INTERVAL.get_or_init(|| {
        let time = r"([0-9]{2}):([0-5][0-9]):([0-5][0-9]),([0-9]{3})";
        regex::Regex::new(&format!(r"^{time}[ \t]+-->[ \t]+{time}(?:[ \t].*)?$")).unwrap()
    });
    let mut captions = Vec::new();
    while let Some(number) = lines.next() {
        if number.is_empty() {
            continue;
        }
        ensure!(
            number.bytes().all(|c| c.is_ascii_digit()),
            "SRT の字幕番号が無効です"
        );
        let time = lines
            .next()
            .and_then(|line| interval.captures(line))
            .context("SRT の字幕時刻が無効です")?;
        let micros = |index: usize| {
            let part = |n: usize| time[n].parse::<i64>().unwrap();
            (part(index) * 3600 + part(index + 1) * 60 + part(index + 2)) * SECOND
                + part(index + 3) * 1000
        };
        let (start_us, end_us) = (micros(1), micros(5));
        ensure!(
            start_us < end_us && end_us <= MAX_DURATION,
            "SRT の字幕区間が無効です"
        );
        ensure!(captions.len() < MAX_CAPTIONS, "字幕件数が上限を超えました");
        let mut text = String::new();
        while let Some(line) = lines.next_if(|line| !line.is_empty()) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(line);
        }
        captions.push(Caption {
            id: (captions.len() + 1).to_string(),
            start_us,
            end_us,
            speaker: String::new(),
            text,
        });
    }
    captions.sort_by_key(|caption| caption.start_us);
    Ok(captions)
}

pub fn parse_seconds(input: &str) -> Option<i64> {
    let input = input.trim();
    let (whole, fraction) = match input.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (input, ""),
    };
    if whole.is_empty()
        || !whole.bytes().all(|c| c.is_ascii_digit())
        || fraction.len() > 6
        || !fraction.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.parse::<i64>().ok()?.checked_mul(SECOND)?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i64>().ok()? * 10_i64.pow(6 - fraction.len() as u32)
    };
    whole
        .checked_add(fraction)
        .filter(|value| *value <= MAX_DURATION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle_style::SubtitleBackground;
    use serde_json::json;

    #[test]
    fn v1_and_v2_json_auto_migrate_to_v3_and_save_as_v3() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let v1_path = dir.path().join("v1.json");
        fs::write(
            &v1_path,
            r#"{"version":1,"video":"raw.mp4","audio":[{"path":"voice.wav","name":"voice","offset_us":1000,"gain":0.8}],"captions":[{"id":"1","start_us":0,"end_us":1000000,"speaker":"話者A","text":"hello"}]}"#,
        )?;
        let mut p1 = Project::load(&v1_path)?;
        assert_eq!(p1.version(), 3);
        assert_eq!(p1.video_tracks.len(), 1);
        assert_eq!(p1.video_tracks[0].id, DEFAULT_VIDEO_TRACK_ID);
        assert!(p1.video_clips.is_empty());
        p1.save(&v1_path)?;
        let saved1: Value = serde_json::from_slice(&fs::read(&v1_path)?)?;
        assert_eq!(saved1["version"], 3);

        let v2_path = dir.path().join("v2.json");
        fs::write(
            &v2_path,
            r#"{"version":2,"video":"raw.mp4","audio":[],"captions":[],"clip":{"source_start_us":2000000,"source_end_us":5000000}}"#,
        )?;
        let mut p2 = Project::load(&v2_path)?;
        assert_eq!(p2.version(), 3);
        assert_eq!(p2.video_clips.len(), 1);
        assert_eq!(p2.video_clips[0].source_start_us, 2_000_000);
        assert_eq!(p2.video_clips[0].source_end_us, 5_000_000);
        assert_eq!(p2.video_clips[0].timeline_start_us, 0);
        assert_eq!(p2.video_clips[0].timeline_end_us(), 3_000_000);
        p2.save(&v2_path)?;
        let saved2: Value = serde_json::from_slice(&fs::read(&v2_path)?)?;
        assert_eq!(saved2["version"], 3);
        Ok(())
    }

    #[test]
    fn v3_full_model_roundtrips_with_relative_paths_and_scoped_styles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("v3.json");
        let mut project = Project::new(
            dir.path().join("main.mp4"),
            vec![Track {
                path: dir.path().join("voice.wav"),
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        project.video_tracks.push(VideoTrack {
            id: "video_pip".into(),
            name: "小窓映像".into(),
            layer: 1,
            muted: false,
        });
        project.video_clips.push(VideoClip {
            id: "clip_a".into(),
            track_id: DEFAULT_VIDEO_TRACK_ID.into(),
            source: dir.path().join("extra.mp4"),
            source_start_us: 1_000_000,
            source_end_us: 3_000_000,
            timeline_start_us: 0,
            speed: 1.0,
            transform: ClipTransform::default(),
        });
        project.audio_clips.push(AudioClip {
            id: "aclip_a".into(),
            track_id: "voice".into(),
            source_start_us: 0,
            source_end_us: 2_000_000,
            timeline_start_us: 0,
            gain: 0.9,
            fade_in_us: 100_000,
            fade_out_us: 100_000,
        });
        project.canvas = VideoCanvas {
            aspect_ratio: CanvasAspect::Portrait9x16,
            fit_mode: CanvasFitMode::Cover,
            crop_x: 0.4,
            crop_y: 0.5,
            background_color: [12, 24, 36],
        };
        project.processing_graph.nodes.push(GraphNode {
            id: "node_lim".into(),
            kind: GraphNodeKind::Audio,
            filter: "alimiter".into(),
            target_track_id: Some("voice".into()),
            params: BTreeMap::from([
                ("limit".into(), json!(-1.0)),
                ("attack".into(), json!(5.0)),
                ("release".into(), json!(50.0)),
                ("level".into(), json!(false)),
            ]),
        });
        project.speaker_subtitle_styles.insert(
            "話者A".into(),
            SubtitleStylePatch {
                text_color: Some([255, 255, 0]),
                background: Some(SubtitleBackground {
                    color: [0, 0, 0],
                    alpha: 180,
                }),
                ..Default::default()
            },
        );
        project.captions.push(Caption {
            id: "sub_1".into(),
            start_us: 0,
            end_us: 1_000_000,
            speaker: "話者A".into(),
            text: "テスト".into(),
        });

        project.save(&path)?;
        let raw: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(raw["version"], 3);
        assert_eq!(raw["video_clips"][0]["source"], "extra.mp4");

        let loaded = Project::load(&path)?;
        assert_eq!(loaded.video_tracks.len(), 2);
        assert_eq!(loaded.video_clips[0].source, dir.path().join("extra.mp4"));
        assert_eq!(loaded.canvas.aspect_ratio, CanvasAspect::Portrait9x16);
        assert_eq!(loaded.processing_graph.nodes.len(), 1);
        let style = loaded.resolve_caption_style(&loaded.captions[0]);
        assert_eq!(style.text_color, [255, 255, 0]);
        assert_eq!(style.background.unwrap().alpha, 180);
        let expr = loaded.processing_graph.nodes[0].to_ffmpeg_filter()?;
        assert!(expr.starts_with("alimiter="));
        assert!(expr.contains("limit=0.891251"));
        assert!(expr.contains("level=0"));
        Ok(())
    }

    #[test]
    fn processing_graph_rejects_mismatched_port_types_and_cycles() -> Result<()> {
        let audio_tracks = vec![Track {
            path: "v.wav".into(),
            name: "voice".into(),
            offset_us: 0,
            gain: 1.0,
        }];
        let video_tracks = vec![VideoTrack::default_main()];

        let mismatched = ProcessingGraph {
            nodes: vec![
                GraphNode {
                    id: "a1".into(),
                    kind: GraphNodeKind::Audio,
                    filter: "alimiter".into(),
                    target_track_id: Some("voice".into()),
                    params: BTreeMap::new(),
                },
                GraphNode {
                    id: "v1".into(),
                    kind: GraphNodeKind::Video,
                    filter: "eq".into(),
                    target_track_id: Some(DEFAULT_VIDEO_TRACK_ID.into()),
                    params: BTreeMap::new(),
                },
            ],
            connections: vec![GraphConnection {
                from_node_id: "a1".into(),
                from_port: "out".into(),
                to_node_id: "v1".into(),
                to_port: "in".into(),
            }],
        };
        assert!(mismatched.validate(&audio_tracks, &video_tracks).is_err());

        let cyclic = ProcessingGraph {
            nodes: vec![
                GraphNode {
                    id: "a1".into(),
                    kind: GraphNodeKind::Audio,
                    filter: "highpass".into(),
                    target_track_id: Some("voice".into()),
                    params: BTreeMap::new(),
                },
                GraphNode {
                    id: "a2".into(),
                    kind: GraphNodeKind::Audio,
                    filter: "alimiter".into(),
                    target_track_id: Some("voice".into()),
                    params: BTreeMap::new(),
                },
            ],
            connections: vec![
                GraphConnection {
                    from_node_id: "a1".into(),
                    from_port: "out".into(),
                    to_node_id: "a2".into(),
                    to_port: "in".into(),
                },
                GraphConnection {
                    from_node_id: "a2".into(),
                    from_port: "out".into(),
                    to_node_id: "a1".into(),
                    to_port: "in".into(),
                },
            ],
        };
        assert!(cyclic.validate(&audio_tracks, &video_tracks).is_err());
        Ok(())
    }
}
