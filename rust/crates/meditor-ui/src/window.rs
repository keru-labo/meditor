//! Compiled Slint `CheckWindow` and its controller state/callback bindings.

use crate::{
    client::DaemonTransport,
    controller::UiController,
    frame::DecodedFrame,
    model::{
        AttachedContextView, ConnectionStatus, PreviewTarget, RightTab, Selection, format_seconds,
        format_timecode,
    },
};
use anyhow::Result;
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};
use std::{cell::RefCell, rc::Rc};

#[allow(unsafe_code)]
mod generated {
    slint::include_modules!();
}

pub use generated::*;

fn decoded_frame_to_slint_image(frame: &DecodedFrame) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(frame.width, frame.height);
    buf.make_mut_bytes().copy_from_slice(&frame.rgba);
    Image::from_rgba8(buf)
}

pub fn sync_window<T: DaemonTransport>(ui: &CheckWindow, ctrl: &UiController<T>) {
    let st = ctrl.state();
    ui.set_connected(st.connection == ConnectionStatus::Connected);
    ui.set_project_name(SharedString::from(st.project_name.as_str()));
    ui.set_revision_label(SharedString::from(if st.revision > 0 {
        format!("Rev {}", st.revision)
    } else {
        "Rev -".to_owned()
    }));
    ui.set_pending_proposal_count(st.pending_proposal_count() as i32);
    ui.set_open_annotation_count(st.open_annotation_count() as i32);
    ui.set_error_banner(SharedString::from(
        st.error_message.as_deref().unwrap_or(""),
    ));
    ui.set_status_message(SharedString::from(st.status_message.as_str()));

    if let Some(frame) = &st.current_frame {
        ui.set_preview_frame(decoded_frame_to_slint_image(frame));
    }
    let active_id = st.active_subtitle_ids.first().cloned().unwrap_or_default();
    let active_selected = matches!(
        &st.selection,
        Selection::Subtitle { subtitle_id } if !active_id.is_empty() && *subtitle_id == active_id
    );
    ui.set_active_subtitle_id(SharedString::from(active_id.as_str()));
    ui.set_active_caption_selected(active_selected);
    ui.set_is_playing(st.is_playing);

    let dur = st.timeline_duration_us.max(1) as f32;
    ui.set_playhead_ratio((st.playhead_us as f32 / dur).clamp(0.0, 1.0));
    ui.set_timecode_label(SharedString::from(format!(
        "{} / {}",
        format_timecode(st.playhead_us),
        format_timecode(st.timeline_duration_us)
    )));
    ui.set_has_proposal_to_compare(!st.proposals.is_empty());
    ui.set_showing_proposal(st.preview_target.is_proposal());
    ui.set_compare_label(SharedString::from(match &st.preview_target {
        PreviewTarget::Committed => format!("確定版 (Rev {})", st.revision),
        PreviewTarget::Proposal(id) => format!("提案版 ({id})"),
    }));

    let selected_sub_id = match &st.selection {
        Selection::Subtitle { subtitle_id } => Some(subtitle_id.as_str()),
        _ => None,
    };
    let sub_blocks: Vec<SubtitleBlock> = st
        .captions
        .iter()
        .map(|c| {
            let start_ratio = (c.start_us as f32 / dur).clamp(0.0, 1.0);
            let width_ratio = ((c.end_us - c.start_us).max(1) as f32 / dur).clamp(0.01, 1.0);
            SubtitleBlock {
                id: SharedString::from(c.id.as_str()),
                label: SharedString::from(format!("{}: {}", c.id, c.text)),
                start_ratio,
                width_ratio,
                selected: selected_sub_id == Some(c.id.as_str()),
            }
        })
        .collect();
    ui.set_subtitle_blocks(ModelRc::new(VecModel::from(sub_blocks)));

    let wave_rows: Vec<WaveformTrackRow> = st
        .tracks
        .iter()
        .map(|t| {
            let bin_count = t.bins.len().max(1) as f32;
            let bar_w = 1.0 / bin_count;
            let bars: Vec<WaveformBar> = t
                .bins
                .iter()
                .map(|b| {
                    let x_ratio = (b.offset_us as f32 / dur).clamp(0.0, 1.0);
                    let height_ratio = (((b.peak_dbfs + 60.0) / 60.0) as f32).clamp(0.05, 1.0);
                    WaveformBar {
                        x_ratio,
                        width_ratio: bar_w,
                        height_ratio,
                    }
                })
                .collect();
            let ticks: Vec<ClippingTick> = t
                .clipping_spans
                .iter()
                .map(|c| ClippingTick {
                    x_ratio: (c.start_us as f32 / dur).clamp(0.0, 1.0),
                    width_ratio: ((c.end_us - c.start_us).max(1) as f32 / dur).clamp(0.004, 1.0),
                })
                .collect();
            let (has_sel, sel_start, sel_w) = match &st.selection {
                Selection::WaveformSpan {
                    track_id,
                    start_us,
                    end_us,
                } if *track_id == t.track_id => (
                    true,
                    (*start_us as f32 / dur).clamp(0.0, 1.0),
                    ((*end_us - *start_us).max(1) as f32 / dur).clamp(0.01, 1.0),
                ),
                _ => (false, 0.0, 0.0),
            };
            WaveformTrackRow {
                track_id: SharedString::from(t.track_id.as_str()),
                gain_label: SharedString::from(format!("{:+.1} dB", t.gain_db)),
                bins: ModelRc::new(VecModel::from(bars)),
                clipping_ticks: ModelRc::new(VecModel::from(ticks)),
                has_selection: has_sel,
                selection_start_ratio: sel_start,
                selection_width_ratio: sel_w,
            }
        })
        .collect();
    ui.set_waveform_tracks(ModelRc::new(VecModel::from(wave_rows)));

    ui.set_right_tab(match st.active_right_tab {
        RightTab::Proposals => 0,
        RightTab::Annotations => 1,
    });

    let prop_rows: Vec<ProposalListRow> = st
        .proposals
        .iter()
        .map(|p| ProposalListRow {
            proposal_id: SharedString::from(p.proposal_id.as_str()),
            summary: SharedString::from(p.summary.as_str()),
            badge: SharedString::from(p.overall_badge.as_str()),
            selected: st.selected_proposal_id.as_deref() == Some(p.proposal_id.as_str()),
        })
        .collect();
    ui.set_proposal_rows(ModelRc::new(VecModel::from(prop_rows)));

    if let Some(prop) = st.selected_proposal() {
        ui.set_selected_proposal_id(SharedString::from(prop.proposal_id.as_str()));
        ui.set_selected_proposal_summary(SharedString::from(prop.summary.as_str()));
        ui.set_selected_proposal_badge(SharedString::from(prop.overall_badge.as_str()));
        let note = if !prop.review_note.is_empty() {
            prop.review_note.as_str()
        } else {
            prop.rationale.as_str()
        };
        ui.set_selected_proposal_note(SharedString::from(note));

        let changes: Vec<ProposalChangeRow> = prop
            .changes
            .iter()
            .map(|c| ProposalChangeRow {
                target_label: SharedString::from(c.target_label.as_str()),
                diff_text: SharedString::from(c.diff_text.as_str()),
                timestamp_label: SharedString::from(format_seconds(c.target_timestamp_us)),
                timestamp_us: c.target_timestamp_us.clamp(0, i32::MAX as i64) as i32,
            })
            .collect();
        ui.set_proposal_changes(ModelRc::new(VecModel::from(changes)));

        let evidence: Vec<EvidenceRow> = prop
            .evidence_checks
            .iter()
            .map(|e| {
                let detail = if e.metric_diffs.is_empty() {
                    e.detail.clone()
                } else {
                    format!("{} ({})", e.metric_diffs.join(" / "), e.detail)
                };
                EvidenceRow {
                    kind: SharedString::from(e.kind.as_str()),
                    badge: SharedString::from(e.badge.as_str()),
                    detail: SharedString::from(detail.as_str()),
                }
            })
            .collect();
        ui.set_proposal_evidence(ModelRc::new(VecModel::from(evidence)));
    } else {
        ui.set_selected_proposal_id(SharedString::new());
        ui.set_selected_proposal_summary(SharedString::new());
        ui.set_selected_proposal_badge(SharedString::new());
        ui.set_selected_proposal_note(SharedString::new());
        ui.set_proposal_changes(ModelRc::new(VecModel::from(Vec::new())));
        ui.set_proposal_evidence(ModelRc::new(VecModel::from(Vec::new())));
    }

    ui.set_has_selection(st.annotation_context.is_some());
    let (sel_label, ctx_lines) = match &st.annotation_context {
        Some(ctx @ AttachedContextView::Subtitle(s)) => {
            (format!("字幕 {}", s.subtitle_id), ctx.summary_lines())
        }
        Some(ctx @ AttachedContextView::WaveformSpan(w)) => (
            format!(
                "波形区間 {} ({} - {})",
                w.track_id,
                format_seconds(w.start_us),
                format_seconds(w.end_us)
            ),
            ctx.summary_lines(),
        ),
        None => ("未選択".to_owned(), Vec::new()),
    };
    ui.set_selection_kind_label(SharedString::from(sel_label.as_str()));
    ui.set_attached_context_lines(ModelRc::new(VecModel::from(
        ctx_lines
            .into_iter()
            .map(|s| SharedString::from(s.as_str()))
            .collect::<Vec<_>>(),
    )));
    ui.set_request_context_text(SharedString::from(st.last_request_context_text.as_str()));

    let open_anns: Vec<OpenAnnotationRow> = st
        .open_annotations
        .iter()
        .map(|a| OpenAnnotationRow {
            id: SharedString::from(a.annotation_id.as_str()),
            summary: SharedString::from(a.comment.as_str()),
        })
        .collect();
    ui.set_open_annotations(ModelRc::new(VecModel::from(open_anns)));

    if let Some(cap) = st.selected_caption() {
        ui.set_fine_adjust_mode(1);
        ui.set_fine_adjust_label(SharedString::from(format!("字幕 {}", cap.id)));
        ui.set_fine_subtitle_start_label(SharedString::from(format_seconds(cap.start_us)));
        ui.set_fine_subtitle_end_label(SharedString::from(format_seconds(cap.end_us)));
        ui.set_fine_subtitle_text(SharedString::from(cap.text.as_str()));
    } else if let Some(track) = st.selected_track() {
        ui.set_fine_adjust_mode(2);
        ui.set_fine_adjust_label(SharedString::from(track.track_id.as_str()));
        ui.set_fine_track_gain_label(SharedString::from(format!("{:+.1} dB", track.gain_db)));
    } else {
        ui.set_fine_adjust_mode(0);
    }
}

pub fn bind_callbacks<T: DaemonTransport + 'static>(
    ui: &CheckWindow,
    ctrl: &Rc<RefCell<UiController<T>>>,
) {
    let attach = |res: Result<()>, c: &mut UiController<T>| {
        if let Err(err) = res {
            c.state_mut().error_message = Some(format!("{err:#}"));
        } else {
            c.state_mut().error_message = None;
        }
    };

    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_refresh_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.refresh_all();
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_toggle_playback(move || {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.toggle_playback();
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_seek_ratio(move |ratio| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let dur = c.state().timeline_duration_us.max(1);
                let ts = ((ratio.clamp(0.0, 1.0) as f64) * (dur as f64)).round() as i64;
                let res = c.seek_to(ts);
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_step_frame(move |delta| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.step_frame(delta as i64);
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_toggle_compare(move || {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.toggle_compare_proposal();
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_select_subtitle(move |sub_id| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.state_mut().active_right_tab = RightTab::Annotations;
                let res = c.select_subtitle(sub_id.as_str());
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_select_waveform_range(move |track_id, start_ratio, end_ratio| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let dur = c.state().timeline_duration_us.max(1) as f64;
                let a = (start_ratio.clamp(0.0, 1.0) as f64 * dur).round() as i64;
                let b = (end_ratio.clamp(0.0, 1.0) as f64 * dur).round() as i64;
                c.state_mut().active_right_tab = RightTab::Annotations;
                let res = c.select_waveform_span(track_id.as_str(), a, b);
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_select_proposal(move |proposal_id| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                c.select_proposal(proposal_id.as_str());
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_jump_to_timestamp_us(move |ts| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.jump_to_change(ts as i64);
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_accept_proposal(move || {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.accept_selected_proposal().map(|_| ());
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_reject_proposal(move |refocus| {
            if let Some(ui) = weak.upgrade() {
                let reason = ui.get_reject_reason().to_string();
                let mut c = ctrl.borrow_mut();
                let res = c.reject_selected_proposal(&reason, refocus);
                attach(res, &mut c);
                if c.state().error_message.is_none() {
                    ui.set_reject_reason(SharedString::new());
                }
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_submit_annotation(move || {
            if let Some(ui) = weak.upgrade() {
                let comment = ui.get_annotation_comment().to_string();
                let mut c = ctrl.borrow_mut();
                let res = c.submit_annotation(&comment).map(|_| ());
                attach(res, &mut c);
                if c.state().error_message.is_none() {
                    ui.set_annotation_comment(SharedString::new());
                }
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_copy_request_context(move || {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.prepare_request_context_copy().map(|_| ());
                attach(res, &mut c);
                c.state_mut().status_message =
                    "依頼コンテキストを更新しました（下のテキスト欄からコピーできます）".to_owned();
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_nudge_subtitle_start(move |delta_us| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.nudge_selected_caption(delta_us as i64, 0).map(|_| ());
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_nudge_subtitle_end(move |delta_us| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.nudge_selected_caption(0, delta_us as i64).map(|_| ());
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_apply_subtitle_text(move || {
            if let Some(ui) = weak.upgrade() {
                let text = ui.get_fine_subtitle_text().to_string();
                let mut c = ctrl.borrow_mut();
                let res = c.update_selected_caption_text(&text).map(|_| ());
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(ctrl);
        ui.on_nudge_track_gain(move |delta_db| {
            if let Some(ui) = weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                let res = c.nudge_selected_track_gain(delta_db as f64).map(|_| ());
                attach(res, &mut c);
                sync_window(&ui, &c);
            }
        });
    }
}
