//! UI controller coordinating `DaemonClient` RPCs and `UiState` transitions.
//! Kept independent of Slint so workflows can be unit-tested headlessly.

use crate::{
    audio_out::{self, AudioOutput},
    client::{DaemonClient, DaemonTransport, ExportJobDto},
    frame::decode_base64_image,
    model::{
        AttachedContextView, AudioTrackItem, CaptionItem, ClippingSpanItem, ConnectionStatus,
        MIN_WAVEFORM_SELECTION_US, PreviewTarget, ProposalReviewView, RightTab, Selection, UiState,
        WaveformBinItem, assemble_subtitle_context, assemble_waveform_context, clamp_playhead_us,
        compute_caption_text_edit, compute_caption_timing_edit, compute_track_gain_edit,
        format_request_context, format_seconds, normalize_drag_range, step_playhead_us,
    },
};
use anyhow::{Context, Result, bail};
use meditor_core::{SeekMode, proposal::ProposalStatus};

pub const PREVIEW_FRAME_WIDTH: u32 = 640;
/// Longest stretch of audio rendered by the daemon in one request while playing.
const AUDIO_WINDOW_US: i64 = 10_000_000;

pub struct UiController<T: DaemonTransport> {
    client: DaemonClient<T>,
    state: UiState,
    audio: Box<dyn AudioOutput>,
    /// End of the audio window now playing; `None` while audio is stopped.
    audio_window_end_us: Option<i64>,
}

impl<T: DaemonTransport> UiController<T> {
    pub fn new(client: DaemonClient<T>) -> Self {
        Self::with_audio_output(client, audio_out::default_output())
    }

    pub fn with_audio_output(client: DaemonClient<T>, audio: Box<dyn AudioOutput>) -> Self {
        Self {
            client,
            state: UiState::default(),
            audio,
            audio_window_end_us: None,
        }
    }

    pub fn disconnected(client: DaemonClient<T>, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let state = UiState {
            connection: ConnectionStatus::Disconnected(reason.clone()),
            error_message: Some(reason),
            ..Default::default()
        };
        Self {
            client,
            state,
            audio: audio_out::default_output(),
            audio_window_end_us: None,
        }
    }

    pub fn state(&self) -> &UiState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut UiState {
        &mut self.state
    }

    pub fn client(&self) -> &DaemonClient<T> {
        &self.client
    }

    pub fn refresh_all(&mut self) -> Result<()> {
        let project = match self.client.inspect_project_state() {
            Ok(p) => p,
            Err(err) => {
                let msg = format!("{err:#}");
                self.state.connection = ConnectionStatus::Disconnected(msg.clone());
                self.state.error_message = Some(msg);
                return Err(err);
            }
        };

        self.state.connection = ConnectionStatus::Connected;
        self.state.error_message = None;
        self.state.project_id = project.project_id.clone();
        self.state.project_name = if project.video.file.is_empty() {
            project.project_id.clone()
        } else {
            format!("{} ({})", project.project_id, project.video.file)
        };
        self.state.revision = project.revision;
        self.state.state_digest = project.state_digest;
        self.state.timeline_duration_us = project.timeline_duration_us.max(1);
        self.state.fps = project.video.fps;
        self.state.video_width = project.video.width;
        self.state.video_height = project.video.height;
        self.state.captions_use_source_time = project.captions_use_source_time;
        self.state.clip_source_start_us = project.clip.source_start_us;
        self.state.playhead_us =
            clamp_playhead_us(self.state.playhead_us, self.state.timeline_duration_us);
        self.state.tracks = project
            .tracks
            .into_iter()
            .map(AudioTrackItem::from_meta)
            .collect();

        self.refresh_proposals_and_annotations()?;
        self.reload_timeline_window()?;
        self.reload_track_waveforms_and_clipping();
        self.fetch_current_frame()?;
        Ok(())
    }

    pub fn refresh_proposals_and_annotations(&mut self) -> Result<()> {
        let prop_list = self.client.list_proposals(true)?;
        self.state.proposals = prop_list
            .proposals
            .into_iter()
            .map(ProposalReviewView::from_dto)
            .collect();

        if let Some(current_id) = &self.state.selected_proposal_id
            && !self
                .state
                .proposals
                .iter()
                .any(|p| p.proposal_id == *current_id)
        {
            self.state.selected_proposal_id = None;
        }
        if self.state.selected_proposal_id.is_none() {
            self.state.selected_proposal_id = self
                .state
                .proposals
                .iter()
                .find(|p| p.status == ProposalStatus::PendingReview)
                .or_else(|| self.state.proposals.first())
                .map(|p| p.proposal_id.clone());
        }

        if let PreviewTarget::Proposal(active_id) = &self.state.preview_target
            && !self
                .state
                .proposals
                .iter()
                .any(|p| p.proposal_id == *active_id)
        {
            self.state.preview_target = PreviewTarget::Committed;
        }

        let ann_list = self.client.read_annotations(true)?;
        self.state.open_annotations = ann_list.annotations;
        if let Ok(export_list) = self.client.list_export_jobs() {
            self.state.export_jobs = export_list.export_jobs;
        }
        Ok(())
    }

    pub fn refresh_export_jobs(&mut self) -> Result<()> {
        let export_list = self.client.list_export_jobs()?;
        self.state.export_jobs = export_list.export_jobs;
        Ok(())
    }

    pub fn approve_export_job(
        &mut self,
        export_job_id: &str,
        output_path: Option<&str>,
    ) -> Result<ExportJobDto> {
        let job = self.client.approve_export(export_job_id, output_path)?;
        let _ = self.refresh_export_jobs();
        self.state.status_message = format!(
            "書き出しジョブ {} を承認しました ({:?})",
            job.export_job_id, job.status
        );
        Ok(job)
    }

    pub fn reject_export_job(&mut self, export_job_id: &str, reason: &str) -> Result<ExportJobDto> {
        let job = self.client.reject_export(export_job_id, reason)?;
        let _ = self.refresh_export_jobs();
        self.state.status_message = format!("書き出しジョブ {} を却下しました", job.export_job_id);
        Ok(job)
    }

    pub fn reload_timeline_window(&mut self) -> Result<()> {
        let target = self.state.preview_target.as_target_spec();
        let range = [0, self.state.timeline_duration_us.max(1)];
        let window = self.client.read_timeline_window(&target, range)?;
        self.state.captions = window
            .subtitles
            .into_iter()
            .enumerate()
            .map(|(i, dto)| CaptionItem::from_dto(i, dto))
            .collect();
        self.state.refresh_active_captions();
        Ok(())
    }

    fn reload_track_waveforms_and_clipping(&mut self) {
        let target = self.state.preview_target.as_target_spec();
        let range = [0, self.state.timeline_duration_us.max(1)];
        let track_ids: Vec<String> = self
            .state
            .tracks
            .iter()
            .map(|t| t.track_id.clone())
            .collect();

        for track in &mut self.state.tracks {
            if let Ok(wave) =
                self.client
                    .analyze_waveform_and_speech(&target, &track.track_id, range, &[])
            {
                track.bins = wave.bins.into_iter().map(WaveformBinItem::from).collect();
            }
        }

        if !track_ids.is_empty()
            && let Ok(loud) = self
                .client
                .measure_audio_loudness(&target, &track_ids, range)
        {
            for track in &mut self.state.tracks {
                if let Some(metrics) = loud.measurements.get(&track.track_id) {
                    track.clipping_spans = metrics
                        .clipping_spans
                        .iter()
                        .cloned()
                        .map(ClippingSpanItem::from)
                        .collect();
                }
            }
        }
    }

    pub fn fetch_current_frame(&mut self) -> Result<()> {
        let target = self.state.preview_target.as_target_spec();
        let req = self.state.seek_controller.request(
            self.state.playhead_us.max(0) as u64,
            SeekMode::Settle {
                resume_playback: self.state.is_playing,
            },
        );
        let fetched = self.client.inspect_video_frame(
            &target,
            self.state.playhead_us,
            PREVIEW_FRAME_WIDTH,
        )?;
        let decoded = decode_base64_image(&fetched.image_base64)?;
        if self.state.seek_controller.accept_frame(req) {
            self.state.current_frame = Some(decoded);
        }
        self.state.refresh_active_captions();
        if self.state.active_caption_text.is_empty()
            && let Some(first_frame) = fetched.meta.frames.first()
            && !first_frame.active_subtitles.is_empty()
        {
            self.state.active_subtitle_ids = first_frame
                .active_subtitles
                .iter()
                .map(|s| s.id.clone())
                .collect();
            self.state.active_caption_text = first_frame
                .active_subtitles
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
        }
        Ok(())
    }

    pub fn seek_to(&mut self, timestamp_us: i64) -> Result<()> {
        self.show_frame_at(timestamp_us)?;
        if self.state.is_playing {
            self.start_audio();
        }
        Ok(())
    }

    fn show_frame_at(&mut self, timestamp_us: i64) -> Result<()> {
        self.state.playhead_us = clamp_playhead_us(timestamp_us, self.state.timeline_duration_us);
        self.state.refresh_active_captions();
        self.fetch_current_frame()
    }

    /// Plays the window starting at the playhead. A render or device failure leaves the preview
    /// running silently and is reported through `error_message`.
    fn start_audio(&mut self) {
        let start_us = self.state.playhead_us;
        let end_us = (start_us + AUDIO_WINDOW_US).min(self.state.timeline_duration_us);
        self.audio.stop();
        self.audio_window_end_us = None;
        if end_us <= start_us {
            return;
        }
        match self
            .client
            .render_audio_window(start_us, end_us)
            .and_then(|chunk| self.audio.play(chunk))
        {
            Ok(()) => self.audio_window_end_us = Some(end_us),
            Err(err) => self.state.error_message = Some(format!("音声を再生できません: {err:#}")),
        }
    }

    fn stop_audio(&mut self) {
        self.audio.stop();
        self.audio_window_end_us = None;
    }

    pub fn step_frame(&mut self, delta_frames: i64) -> Result<()> {
        self.state.is_playing = false;
        self.stop_audio();
        let next = step_playhead_us(
            self.state.playhead_us,
            delta_frames,
            self.state.fps,
            self.state.timeline_duration_us,
        );
        self.seek_to(next)
    }

    pub fn toggle_playback(&mut self) {
        if self.state.connection != ConnectionStatus::Connected {
            return;
        }
        if !self.state.is_playing && self.state.playhead_us >= self.state.timeline_duration_us {
            self.state.playhead_us = 0;
        }
        self.state.is_playing = !self.state.is_playing;
        if self.state.is_playing {
            self.start_audio();
        } else {
            self.stop_audio();
        }
    }

    pub fn tick_playback(&mut self) -> Result<bool> {
        let ticked = self.advance_playback();
        if ticked.is_err() {
            self.stop_audio();
        }
        ticked
    }

    fn advance_playback(&mut self) -> Result<bool> {
        if !self.state.is_playing {
            return Ok(false);
        }
        let next = step_playhead_us(
            self.state.playhead_us,
            1,
            self.state.fps,
            self.state.timeline_duration_us,
        );
        if next <= self.state.playhead_us || next >= self.state.timeline_duration_us {
            self.state.playhead_us = self.state.timeline_duration_us;
            self.state.is_playing = false;
            self.stop_audio();
            self.fetch_current_frame()?;
            return Ok(true);
        }
        self.show_frame_at(next)?;
        if self.audio_window_end_us.is_some_and(|end| next >= end) {
            self.start_audio();
        }
        Ok(true)
    }

    pub fn toggle_compare_proposal(&mut self) -> Result<()> {
        match &self.state.preview_target {
            PreviewTarget::Committed => {
                let proposal_id = self
                    .state
                    .selected_proposal_id
                    .clone()
                    .or_else(|| self.state.proposals.first().map(|p| p.proposal_id.clone()))
                    .context("比較できる保留中の編集提案がありません")?;
                self.state.preview_target = PreviewTarget::Proposal(proposal_id);
            }
            PreviewTarget::Proposal(_) => {
                self.state.preview_target = PreviewTarget::Committed;
            }
        }
        self.reload_timeline_window()?;
        self.fetch_current_frame()?;
        Ok(())
    }

    pub fn select_subtitle(&mut self, subtitle_id: &str) -> Result<()> {
        let caption = self
            .state
            .captions
            .iter()
            .find(|c| c.id == subtitle_id)
            .cloned()
            .with_context(|| format!("字幕が見つかりません: {subtitle_id}"))?;

        self.state.selection = Selection::Subtitle {
            subtitle_id: subtitle_id.to_owned(),
        };

        let track_id = self
            .state
            .tracks
            .first()
            .map(|t| t.track_id.as_str())
            .unwrap_or("mix");
        let pad_us = 1_000_000;
        let start = caption.start_us.saturating_sub(pad_us).max(0);
        let end = caption
            .end_us
            .saturating_add(pad_us)
            .min(self.state.timeline_duration_us.max(caption.end_us));
        let target = self.state.preview_target.as_target_spec();
        let compare_ids = vec![subtitle_id.to_owned()];

        let (nearest_onset, onset_delta, note) = match self.client.analyze_waveform_and_speech(
            &target,
            track_id,
            [start, end.max(start + 1)],
            &compare_ids,
        ) {
            Ok(analysis) => {
                if let Some(align) = analysis
                    .subtitle_alignment
                    .into_iter()
                    .find(|a| a.subtitle_id == subtitle_id)
                {
                    (
                        align.nearest_speech_onset_us,
                        align.onset_delta_us,
                        Some(align.note),
                    )
                } else {
                    (None, None, None)
                }
            }
            Err(_) => (None, None, None),
        };

        let ctx = AttachedContextView::Subtitle(assemble_subtitle_context(
            self.state.revision,
            &caption,
            nearest_onset,
            onset_delta,
            note,
        ));
        self.state.last_request_context_text =
            format_request_context(None, &self.state.annotation_comment, &ctx);
        self.state.annotation_context = Some(ctx);
        self.state.status_message = format!("字幕 {} を選択しました", caption.id);
        Ok(())
    }

    pub fn select_waveform_span(
        &mut self,
        track_id: &str,
        anchor_us: i64,
        end_us: i64,
    ) -> Result<()> {
        let track = self
            .state
            .tracks
            .iter()
            .find(|t| t.track_id == track_id)
            .cloned()
            .with_context(|| format!("音声トラックが見つかりません: {track_id}"))?;

        let range = normalize_drag_range(
            anchor_us,
            end_us,
            self.state.timeline_duration_us,
            MIN_WAVEFORM_SELECTION_US,
        );
        self.state.selection = Selection::WaveformSpan {
            track_id: track_id.to_owned(),
            start_us: range[0],
            end_us: range[1],
        };

        let target = self.state.preview_target.as_target_spec();
        let scope = vec![track_id.to_owned()];
        let loudness = self.client.measure_audio_loudness(&target, &scope, range)?;
        let metrics = loudness
            .measurements
            .get(track_id)
            .with_context(|| format!("トラック {track_id} のラウドネス計測結果がありません"))?;

        let ctx = AttachedContextView::WaveformSpan(assemble_waveform_context(
            self.state.revision,
            &track,
            range,
            metrics,
        ));
        self.state.last_request_context_text =
            format_request_context(None, &self.state.annotation_comment, &ctx);
        self.state.annotation_context = Some(ctx);
        self.state.status_message = format!(
            "波形区間 {} ({} - {}) を選択しました",
            track_id,
            format_seconds(range[0]),
            format_seconds(range[1])
        );
        Ok(())
    }

    pub fn submit_annotation(&mut self, comment: &str) -> Result<String> {
        let trimmed = comment.trim();
        if trimmed.is_empty() {
            bail!("注釈コメントを入力してください");
        }
        let ctx = self
            .state
            .annotation_context
            .clone()
            .context("注釈を付ける対象（字幕または波形区間）を選択してください")?;

        let created = self
            .client
            .add_annotation(&ctx.target(), trimmed, ctx.to_json())?;
        self.state.last_request_context_text =
            format_request_context(Some(&created.annotation_id), trimmed, &ctx);
        self.state.annotation_comment.clear();
        self.refresh_proposals_and_annotations()?;
        self.state.status_message = format!("注釈 {} を登録しました", created.annotation_id);
        Ok(created.annotation_id)
    }

    pub fn prepare_request_context_copy(&mut self) -> Result<String> {
        if !self.state.last_request_context_text.is_empty() {
            return Ok(self.state.last_request_context_text.clone());
        }
        let ctx = self
            .state
            .annotation_context
            .as_ref()
            .context("コピーする選択コンテキストがありません")?;
        let text = format_request_context(None, &self.state.annotation_comment, ctx);
        self.state.last_request_context_text = text.clone();
        Ok(text)
    }

    pub fn select_proposal(&mut self, proposal_id: &str) {
        if self
            .state
            .proposals
            .iter()
            .any(|p| p.proposal_id == proposal_id)
        {
            self.state.selected_proposal_id = Some(proposal_id.to_owned());
        }
    }

    pub fn jump_to_change(&mut self, timestamp_us: i64) -> Result<()> {
        self.state.is_playing = false;
        self.stop_audio();
        self.seek_to(timestamp_us)
    }

    pub fn accept_selected_proposal(&mut self) -> Result<u64> {
        let proposal_id = self
            .state
            .selected_proposal_id
            .clone()
            .context("承認する編集提案が選択されていません")?;
        match self.client.accept_proposal(&proposal_id) {
            Ok(outcome) => {
                self.state.preview_target = PreviewTarget::Committed;
                self.refresh_all()?;
                self.state.status_message = format!(
                    "提案 {} を承認しました (Rev {})",
                    outcome.proposal_id, outcome.committed_revision
                );
                Ok(outcome.committed_revision)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.state.error_message = Some(msg);
                let _ = self.refresh_proposals_and_annotations();
                Err(err)
            }
        }
    }

    pub fn reject_selected_proposal(
        &mut self,
        reason: &str,
        refocus_annotation: bool,
    ) -> Result<()> {
        let proposal_id = self
            .state
            .selected_proposal_id
            .clone()
            .context("却下する編集提案が選択されていません")?;
        let effective_reason = if reason.trim().is_empty() {
            if refocus_annotation {
                "注釈を付けて再依頼"
            } else {
                "差し戻し"
            }
        } else {
            reason.trim()
        };
        let rejected = self
            .client
            .reject_proposal(&proposal_id, effective_reason)?;
        self.state.preview_target = PreviewTarget::Committed;
        self.state.reject_reason.clear();
        self.refresh_all()?;
        if refocus_annotation {
            self.state.active_right_tab = RightTab::Annotations;
            self.state.status_message = format!(
                "提案 {} を却下しました。対象を選択して注釈を追加してください",
                rejected.proposal_id
            );
        } else {
            self.state.status_message = format!("提案 {} を却下しました", rejected.proposal_id);
        }
        Ok(())
    }

    pub fn nudge_selected_caption(
        &mut self,
        start_delta_us: i64,
        end_delta_us: i64,
    ) -> Result<u64> {
        let caption = self
            .state
            .selected_caption()
            .cloned()
            .context("微調整する字幕が選択されていません")?;
        let max_duration = if self.state.captions_use_source_time {
            self.state
                .clip_source_start_us
                .saturating_add(self.state.timeline_duration_us)
                .max(caption.source_end_us)
        } else {
            self.state.timeline_duration_us.max(caption.end_us)
        };
        let edit = compute_caption_timing_edit(
            &caption,
            self.state.captions_use_source_time,
            start_delta_us,
            end_delta_us,
            max_duration,
        )?;
        let resp = self.client.apply_direct_edit(&edit)?;
        self.state.preview_target = PreviewTarget::Committed;
        self.refresh_all()?;
        let _ = self.select_subtitle(&caption.id);
        let rev = resp.revision.unwrap_or(self.state.revision);
        self.state.status_message =
            format!("字幕 {} の時刻を微調整しました (Rev {rev})", caption.id);
        Ok(rev)
    }

    pub fn update_selected_caption_text(&mut self, new_text: &str) -> Result<u64> {
        let caption = self
            .state
            .selected_caption()
            .cloned()
            .context("本文を修正する字幕が選択されていません")?;
        let edit = compute_caption_text_edit(&caption, new_text)?;
        let resp = self.client.apply_direct_edit(&edit)?;
        self.state.preview_target = PreviewTarget::Committed;
        self.refresh_all()?;
        let _ = self.select_subtitle(&caption.id);
        let rev = resp.revision.unwrap_or(self.state.revision);
        self.state.status_message = format!("字幕 {} の本文を更新しました (Rev {rev})", caption.id);
        Ok(rev)
    }

    pub fn nudge_selected_track_gain(&mut self, delta_db: f64) -> Result<u64> {
        let (track, span) = match &self.state.selection {
            Selection::WaveformSpan {
                track_id,
                start_us,
                end_us,
            } => (
                self.state
                    .tracks
                    .iter()
                    .find(|t| t.track_id == *track_id)
                    .cloned()
                    .context("微調整する音声トラックが見つかりません")?,
                [*start_us, *end_us],
            ),
            _ => bail!("微調整する音声トラックを選択してください"),
        };
        let edit = compute_track_gain_edit(&track, delta_db)?;
        let resp = self.client.apply_direct_edit(&edit)?;
        self.state.preview_target = PreviewTarget::Committed;
        self.refresh_all()?;
        let _ = self.select_waveform_span(&track.track_id, span[0], span[1]);
        let rev = resp.revision.unwrap_or(self.state.revision);
        self.state.status_message = format!(
            "音声トラック {} のゲインを調整しました (Rev {rev})",
            track.track_id
        );
        Ok(rev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
    use image::{ImageFormat, Rgb, RgbImage};
    use meditord::rpc::RpcResponse;
    use serde_json::{Value, json};
    use std::{cell::RefCell, io::Cursor};

    fn tiny_jpeg_b64(color: [u8; 3]) -> String {
        let mut img = RgbImage::new(8, 8);
        for pixel in img.pixels_mut() {
            *pixel = Rgb(color);
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        BASE64_STANDARD.encode(&buf)
    }

    struct FakeDaemonState {
        revision: u64,
        caption_start_us: i64,
        caption_end_us: i64,
        caption_text: String,
        track_gain_db: f64,
        proposal_status: String,
        annotations: Vec<Value>,
        last_frame_target: Option<String>,
        fail_ping: bool,
    }

    impl Default for FakeDaemonState {
        fn default() -> Self {
            Self {
                revision: 1,
                caption_start_us: 1_200_000,
                caption_end_us: 3_000_000,
                caption_text: "ここ絶対避けられないやつだ！".into(),
                track_gain_db: 0.0,
                proposal_status: "pending_review".into(),
                annotations: Vec::new(),
                last_frame_target: None,
                fail_ping: false,
            }
        }
    }

    struct FakeTransport {
        state: RefCell<FakeDaemonState>,
    }

    impl FakeTransport {
        fn new(state: FakeDaemonState) -> Self {
            Self {
                state: RefCell::new(state),
            }
        }
    }

    impl DaemonTransport for FakeTransport {
        fn call(&self, method: &str, params: Value) -> Result<RpcResponse> {
            let mut st = self.state.borrow_mut();
            if st.fail_ping {
                anyhow::bail!("daemon unreachable");
            }
            match method {
                "mcp.tools.call" => {
                    let name = params["name"].as_str().unwrap();
                    let args = &params["arguments"];
                    match name {
                        "inspect_project_state" => {
                            let body = json!({
                                "project_id": "boss_fight",
                                "revision": st.revision,
                                "state_digest": format!("sha256:rev{}", st.revision),
                                "source_duration_us": 4_000_000,
                                "timeline_duration_us": 4_000_000,
                                "video": { "file": "boss.mp4", "width": 640, "height": 360, "fps": 30.0, "duration_us": 4_000_000 },
                                "clip": { "clip_id": "clip_01", "source_start_us": 0, "source_end_us": 4_000_000, "timeline_start_us": 0, "timeline_end_us": 4_000_000 },
                                "tracks": [{
                                    "track_id": "track_voice_a",
                                    "index": 0,
                                    "file": "voice.wav",
                                    "offset_us": 0,
                                    "gain": 10_f64.powf(st.track_gain_db / 20.0),
                                    "gain_db": st.track_gain_db
                                }],
                                "subtitle_count": 1,
                                "captions_use_source_time": false,
                                "pending_proposals": []
                            });
                            Ok(RpcResponse::ok(
                                json!(1),
                                json!({ "isError": false, "content": [{ "type": "text", "text": body.to_string() }] }),
                            ))
                        }
                        "read_timeline_window" => {
                            let is_prop = args["target"]["kind"] == "proposal";
                            let start = if is_prop {
                                1_500_000
                            } else {
                                st.caption_start_us
                            };
                            let text = if is_prop {
                                "提案後の字幕"
                            } else {
                                &st.caption_text
                            };
                            let body = json!({
                                "revision": st.revision,
                                "subtitles": [{
                                    "row": 0,
                                    "id": "sub_104",
                                    "speaker": "話者A",
                                    "text": text,
                                    "start_us": start,
                                    "end_us": st.caption_end_us,
                                    "source_start_us": start,
                                    "source_end_us": st.caption_end_us,
                                    "style": { "font_size": 36 }
                                }],
                                "next_cursor": null
                            });
                            Ok(RpcResponse::ok(
                                json!(1),
                                json!({ "isError": false, "content": [{ "type": "text", "text": body.to_string() }] }),
                            ))
                        }
                        "inspect_video_frame" => {
                            let kind = args["target"]["kind"].as_str().unwrap_or("committed");
                            st.last_frame_target = Some(kind.to_owned());
                            let color = if kind == "proposal" {
                                [20, 180, 90]
                            } else {
                                [40, 80, 200]
                            };
                            let ts = args["timestamps_us"][0].as_i64().unwrap_or(0);
                            let meta = json!({
                                "revision": st.revision,
                                "frames": [{
                                    "requested_us": ts,
                                    "actual_pts_us": ts,
                                    "active_subtitles": []
                                }]
                            });
                            Ok(RpcResponse::ok(
                                json!(1),
                                json!({
                                    "isError": false,
                                    "content": [
                                        { "type": "image", "mimeType": "image/jpeg", "data": tiny_jpeg_b64(color) },
                                        { "type": "text", "text": meta.to_string() }
                                    ]
                                }),
                            ))
                        }
                        "analyze_waveform_and_speech" => {
                            let body = json!({
                                "revision": st.revision,
                                "track_id": "track_voice_a",
                                "range_us": [0, 4_000_000],
                                "bin_ms": 50,
                                "bins": [
                                    { "offset_us": 0, "rms_dbfs": -60.0, "peak_dbfs": -55.0 },
                                    { "offset_us": 1_500_000, "rms_dbfs": -12.0, "peak_dbfs": -0.5 }
                                ],
                                "subtitle_alignment": [{
                                    "subtitle_id": "sub_104",
                                    "subtitle_start_us": st.caption_start_us,
                                    "subtitle_end_us": st.caption_end_us,
                                    "nearest_speech_onset_us": 1_500_000,
                                    "nearest_speech_end_us": 3_000_000,
                                    "onset_delta_us": st.caption_start_us - 1_500_000,
                                    "offset_delta_us": 0,
                                    "note": "字幕開始が早い"
                                }]
                            });
                            Ok(RpcResponse::ok(
                                json!(1),
                                json!({ "isError": false, "content": [{ "type": "text", "text": body.to_string() }] }),
                            ))
                        }
                        "measure_audio_loudness" => {
                            let body = json!({
                                "revision": st.revision,
                                "range_us": [1_500_000, 3_000_000],
                                "measurements": {
                                    "track_voice_a": {
                                        "integrated_lufs": -12.1,
                                        "true_peak_dbtp": 0.6,
                                        "sample_peak_dbfs": 0.0,
                                        "noise_floor_dbfs": -60.0,
                                        "clipping_spans": [{ "start_us": 2_000_000, "end_us": 2_400_000, "max_dbtp": 0.6 }]
                                    }
                                }
                            });
                            Ok(RpcResponse::ok(
                                json!(1),
                                json!({ "isError": false, "content": [{ "type": "text", "text": body.to_string() }] }),
                            ))
                        }
                        "read_annotations" => {
                            let body = json!({
                                "revision": st.revision,
                                "annotations": st.annotations
                            });
                            Ok(RpcResponse::ok(
                                json!(1),
                                json!({ "isError": false, "content": [{ "type": "text", "text": body.to_string() }] }),
                            ))
                        }
                        other => anyhow::bail!("unexpected tool: {other}"),
                    }
                }
                "human.list_proposals" => {
                    let proposals = if st.proposal_status == "pending_review" {
                        vec![json!({
                            "proposal_id": "prop_001",
                            "proposal_version": 1,
                            "status": "pending_review",
                            "base_revision": 1,
                            "summary": "字幕開始補正と音量低減",
                            "rationale": "発話立ち上がり合わせ",
                            "review_note": "1.50s 付近を確認してください",
                            "focus_timestamps_us": [1_500_000],
                            "annotation_ids": [],
                            "changes": [{
                                "operation_index": 0,
                                "kind": "caption_timing",
                                "target_label": "字幕 sub_104",
                                "target_timestamp_us": 1_500_000,
                                "before": "1.20s - 3.00s",
                                "after": "1.50s - 3.00s"
                            }],
                            "evidence": {
                                "evidence_id": "ev_001",
                                "overall_status": "pass",
                                "review_hotspots_us": [1_500_000],
                                "results": [{
                                    "kind": "speech_onset_alignment",
                                    "status": "pass",
                                    "detail": "ok",
                                    "metrics": {
                                        "before_sub_104_onset_delta_ms": -300.0,
                                        "after_sub_104_onset_delta_ms": 0.0
                                    }
                                }]
                            }
                        })]
                    } else {
                        Vec::new()
                    };
                    Ok(RpcResponse::ok(
                        json!(1),
                        json!({
                            "revision": st.revision,
                            "open_annotation_count": st.annotations.len(),
                            "proposals": proposals
                        }),
                    ))
                }
                "human.add_annotation" => {
                    let id = format!("ann_{:03}", st.annotations.len() + 1);
                    let rev = st.revision;
                    let entry = json!({
                        "annotation_id": id,
                        "base_revision": rev,
                        "status": "open",
                        "target_ref": params["target"],
                        "comment": params["comment"],
                        "attached_context": params["attached_context"],
                    });
                    st.annotations.push(entry);
                    Ok(RpcResponse::ok(
                        json!(1),
                        json!({
                            "annotation_id": id,
                            "base_revision": rev,
                            "status": "open"
                        }),
                    ))
                }
                "human.accept_proposal" => {
                    st.revision += 1;
                    st.proposal_status = "accepted".into();
                    st.caption_start_us = 1_500_000;
                    Ok(RpcResponse::ok(
                        json!(1),
                        json!({
                            "proposal_id": params["proposal_id"],
                            "committed_revision": st.revision,
                            "state_digest": format!("sha256:rev{}", st.revision),
                            "resolved_annotations": []
                        }),
                    ))
                }
                "human.reject_proposal" => {
                    st.proposal_status = "rejected".into();
                    Ok(RpcResponse::ok(
                        json!(1),
                        json!({
                            "proposal_id": params["proposal_id"],
                            "status": "rejected"
                        }),
                    ))
                }
                "human.apply_direct_edit" => {
                    let edit: meditor_core::history::Edit =
                        serde_json::from_value(params["edit"].clone())?;
                    match edit {
                        meditor_core::history::Edit::CaptionTiming {
                            start_us, end_us, ..
                        } => {
                            st.caption_start_us = start_us;
                            st.caption_end_us = end_us;
                        }
                        meditor_core::history::Edit::Caption { text, .. } => {
                            st.caption_text = text;
                        }
                        meditor_core::history::Edit::AudioTrackGain { gain, .. } => {
                            st.track_gain_db = meditor_core::proposal::linear_gain_to_db(gain);
                        }
                        _ => {}
                    }
                    st.revision += 1;
                    Ok(RpcResponse::ok(
                        json!(1),
                        json!({
                            "changed": true,
                            "revision": st.revision,
                            "state_digest": format!("sha256:rev{}", st.revision),
                            "actor": "human"
                        }),
                    ))
                }
                "human.list_export_jobs" => Ok(RpcResponse::ok(
                    json!(1),
                    json!({ "revision": st.revision, "export_jobs": [] }),
                )),
                "ui.render_audio_window" => {
                    let start = params["start_us"].as_i64().unwrap();
                    let end = params["end_us"].as_i64().unwrap();
                    let frames = ((end - start) * 48_000 / 1_000_000) as usize;
                    let pcm: Vec<u8> = (0..frames * 2)
                        .flat_map(|_| 1_000_i16.to_le_bytes())
                        .collect();
                    Ok(RpcResponse::ok(
                        json!(1),
                        json!({
                            "start_us": start,
                            "end_us": end,
                            "sample_rate": 48_000,
                            "channels": 2,
                            "pcm_s16le_base64": BASE64_STANDARD.encode(pcm),
                        }),
                    ))
                }
                other => anyhow::bail!("unexpected rpc: {other}"),
            }
        }
    }

    #[derive(Default)]
    struct AudioLog {
        played: Vec<(usize, u32, u16)>,
        stops: usize,
    }

    struct RecordingAudio(std::rc::Rc<RefCell<AudioLog>>);

    impl AudioOutput for RecordingAudio {
        fn play(&mut self, chunk: crate::audio_out::PcmChunk) -> Result<()> {
            self.0.borrow_mut().played.push((
                chunk.samples.len(),
                chunk.sample_rate,
                chunk.channels,
            ));
            Ok(())
        }

        fn stop(&mut self) {
            self.0.borrow_mut().stops += 1;
        }
    }

    #[test]
    fn playback_starts_audio_at_the_playhead_and_stops_it_on_pause_and_step() {
        let log = std::rc::Rc::new(RefCell::new(AudioLog::default()));
        let transport = FakeTransport::new(FakeDaemonState::default());
        let mut ctrl = UiController::with_audio_output(
            DaemonClient::new(transport),
            Box::new(RecordingAudio(log.clone())),
        );
        ctrl.refresh_all().unwrap();
        ctrl.seek_to(1_000_000).unwrap();
        assert!(
            log.borrow().played.is_empty(),
            "seeking while paused is silent"
        );

        ctrl.toggle_playback();
        // 3 s remain on the 4 s timeline: 3 s of 48 kHz stereo.
        assert_eq!(log.borrow().played, vec![(3 * 48_000 * 2, 48_000, 2)]);

        ctrl.seek_to(2_000_000).unwrap();
        assert_eq!(
            log.borrow().played.len(),
            2,
            "a seek while playing restarts audio"
        );
        assert_eq!(log.borrow().played[1].0, 2 * 48_000 * 2);

        let stops = log.borrow().stops;
        ctrl.toggle_playback();
        assert!(!ctrl.state().is_playing);
        assert_eq!(log.borrow().stops, stops + 1);

        ctrl.toggle_playback();
        ctrl.step_frame(1).unwrap();
        assert!(!ctrl.state().is_playing);
        assert_eq!(log.borrow().played.len(), 3);
        assert_eq!(log.borrow().stops, stops + 3);
    }

    struct BrokenAudio;

    impl AudioOutput for BrokenAudio {
        fn play(&mut self, _chunk: crate::audio_out::PcmChunk) -> Result<()> {
            bail!("no output device")
        }

        fn stop(&mut self) {}
    }

    #[test]
    fn audio_device_failure_keeps_the_preview_playing_and_reports_the_error() {
        let transport = FakeTransport::new(FakeDaemonState::default());
        let mut ctrl =
            UiController::with_audio_output(DaemonClient::new(transport), Box::new(BrokenAudio));
        ctrl.refresh_all().unwrap();
        ctrl.toggle_playback();
        assert!(ctrl.state().is_playing);
        let message = ctrl.state().error_message.as_deref().unwrap();
        assert!(message.contains("no output device"), "{message}");
    }

    #[test]
    fn disconnected_daemon_sets_clean_error_state() {
        let transport = FakeTransport::new(FakeDaemonState {
            fail_ping: true,
            ..Default::default()
        });
        let mut ctrl = UiController::new(DaemonClient::new(transport));
        assert!(ctrl.refresh_all().is_err());
        assert!(matches!(
            ctrl.state().connection,
            ConnectionStatus::Disconnected(_)
        ));
        assert!(ctrl.state().error_message.is_some());
    }

    #[test]
    fn preview_playback_stepping_and_committed_vs_proposal_compare_toggle() {
        let transport = FakeTransport::new(FakeDaemonState::default());
        let mut ctrl = UiController::new(DaemonClient::new(transport));
        ctrl.refresh_all().unwrap();

        assert_eq!(ctrl.state().revision, 1);
        assert_eq!(ctrl.state().pending_proposal_count(), 1);
        assert!(ctrl.state().current_frame.is_some());

        ctrl.seek_to(1_600_000).unwrap();
        assert_eq!(ctrl.state().playhead_us, 1_600_000);
        assert_eq!(
            ctrl.state().active_caption_text,
            "ここ絶対避けられないやつだ！"
        );

        ctrl.step_frame(1).unwrap();
        assert_eq!(ctrl.state().playhead_us, 1_633_333);
        ctrl.step_frame(-1).unwrap();
        assert_eq!(ctrl.state().playhead_us, 1_600_000);

        ctrl.toggle_compare_proposal().unwrap();
        assert_eq!(
            ctrl.state().preview_target,
            PreviewTarget::Proposal("prop_001".into())
        );
        assert_eq!(ctrl.state().playhead_us, 1_600_000);
        assert_eq!(ctrl.state().active_caption_text, "提案後の字幕");

        ctrl.toggle_playback();
        assert!(ctrl.state().is_playing);
        assert!(ctrl.tick_playback().unwrap());
        assert_eq!(ctrl.state().playhead_us, 1_633_333);
    }

    #[test]
    fn selection_assembles_auto_context_and_submits_annotations_with_copy_text() {
        let transport = FakeTransport::new(FakeDaemonState::default());
        let mut ctrl = UiController::new(DaemonClient::new(transport));
        ctrl.refresh_all().unwrap();

        ctrl.select_subtitle("sub_104").unwrap();
        match ctrl.state().annotation_context.as_ref().unwrap() {
            AttachedContextView::Subtitle(sub) => {
                assert_eq!(sub.subtitle_id, "sub_104");
                assert_eq!(sub.onset_delta_us, Some(-300_000));
            }
            other => panic!("expected subtitle context, got {other:?}"),
        }
        let ann_id = ctrl.submit_annotation("開始が早い").unwrap();
        assert_eq!(ann_id, "ann_001");
        assert_eq!(ctrl.state().open_annotation_count(), 1);
        assert!(ctrl.state().last_request_context_text.contains("ann_001"));
        assert!(ctrl.state().last_request_context_text.contains("-300ms"));

        ctrl.select_waveform_span("track_voice_a", 1_500_000, 3_000_000)
            .unwrap();
        match ctrl.state().annotation_context.as_ref().unwrap() {
            AttachedContextView::WaveformSpan(wave) => {
                assert_eq!(wave.track_id, "track_voice_a");
                assert_eq!(wave.integrated_lufs, -12.1);
                assert_eq!(wave.true_peak_dbtp, 0.6);
                assert_eq!(wave.clipping_spans.len(), 1);
            }
            other => panic!("expected waveform context, got {other:?}"),
        }
        let ann_id2 = ctrl.submit_annotation("声が割れている").unwrap();
        assert_eq!(ann_id2, "ann_002");
        assert_eq!(ctrl.state().open_annotation_count(), 2);
    }

    #[test]
    fn proposal_review_accept_and_reject_with_reannotate_and_fine_adjust_edits() {
        let transport = FakeTransport::new(FakeDaemonState::default());
        let mut ctrl = UiController::new(DaemonClient::new(transport));
        ctrl.refresh_all().unwrap();

        ctrl.jump_to_change(1_500_000).unwrap();
        assert_eq!(ctrl.state().playhead_us, 1_500_000);

        ctrl.reject_selected_proposal("もう少し遅らせて", true)
            .unwrap();
        assert_eq!(ctrl.state().active_right_tab, RightTab::Annotations);
        assert_eq!(ctrl.state().pending_proposal_count(), 0);

        ctrl.select_subtitle("sub_104").unwrap();
        let rev = ctrl.nudge_selected_caption(100_000, 0).unwrap();
        assert_eq!(rev, 2);
        assert_eq!(ctrl.state().captions[0].start_us, 1_300_000);

        let rev2 = ctrl.update_selected_caption_text("修正済み字幕").unwrap();
        assert_eq!(rev2, 3);
        assert_eq!(ctrl.state().captions[0].text, "修正済み字幕");

        ctrl.select_waveform_span("track_voice_a", 1_500_000, 2_500_000)
            .unwrap();
        let rev3 = ctrl.nudge_selected_track_gain(-0.5).unwrap();
        assert_eq!(rev3, 4);
        assert!((ctrl.state().tracks[0].gain_db - (-0.5)).abs() < 0.05);
    }

    #[test]
    fn accept_proposal_advances_committed_revision_and_resets_preview_target() {
        let transport = FakeTransport::new(FakeDaemonState::default());
        let mut ctrl = UiController::new(DaemonClient::new(transport));
        ctrl.refresh_all().unwrap();

        ctrl.toggle_compare_proposal().unwrap();
        assert!(ctrl.state().preview_target.is_proposal());

        let committed_rev = ctrl.accept_selected_proposal().unwrap();
        assert_eq!(committed_rev, 2);
        assert_eq!(ctrl.state().revision, 2);
        assert_eq!(ctrl.state().preview_target, PreviewTarget::Committed);
        assert_eq!(ctrl.state().captions[0].start_us, 1_500_000);
    }
}
