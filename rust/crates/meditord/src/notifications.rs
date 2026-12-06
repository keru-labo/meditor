//! Non-blocking notification hub and payload builders for pushing human
//! annotation and rejection requests to subscribed MCP bridge connections.
//!
//! Notifications signal a revision request only; proposal acceptance remains
//! strictly on the human-only `human.accept_proposal` boundary.

use crate::rpc::RpcNotification;
use meditor_core::proposal::{Annotation, AnnotationTarget, DataDisclosurePolicy, Proposal};
use serde_json::{Map, Value, json};
use std::sync::{
    Mutex,
    mpsc::{self, Receiver, SyncSender, TrySendError},
};

pub const SUBSCRIBE_ANNOTATION_REQUESTS_RPC: &str = "agent.subscribe_annotation_requests";
pub const ANNOTATION_REQUEST_NOTIFICATION_METHOD: &str = "notifications/meditor/annotation_request";
pub const EVENT_KIND_ANNOTATION_ADDED: &str = "annotation_added";
pub const EVENT_KIND_PROPOSAL_REJECTED: &str = "proposal_rejected";

const DEFAULT_SUBSCRIBER_QUEUE_CAP: usize = 64;
const MAX_COMMENT_CHARS: usize = 512;
const MAX_SUMMARY_STR_CHARS: usize = 200;
const MAX_CONTEXT_KEYS: usize = 16;
const MAX_CONTEXT_ARRAY_ITEMS: usize = 8;
const MAX_CONTEXT_DEPTH: usize = 2;
const MAX_CONTEXT_BYTES: usize = 2_048;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishStats {
    pub delivered: usize,
    pub dropped_full: usize,
    pub pruned_disconnected: usize,
}

struct SubscriberEntry {
    id: u64,
    sender: SyncSender<String>,
}

struct HubInner {
    next_id: u64,
    closed: bool,
    queue_capacity: usize,
    subscribers: Vec<SubscriberEntry>,
}

/// Fan-out hub for daemon-to-agent push notifications.
pub struct NotificationHub {
    inner: Mutex<HubInner>,
}

impl Default for NotificationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationHub {
    pub fn new() -> Self {
        Self::with_queue_capacity(DEFAULT_SUBSCRIBER_QUEUE_CAP)
    }

    pub fn with_queue_capacity(queue_capacity: usize) -> Self {
        Self {
            inner: Mutex::new(HubInner {
                next_id: 1,
                closed: false,
                queue_capacity: queue_capacity.max(1),
                subscribers: Vec::new(),
            }),
        }
    }

    /// Registers a new push subscriber. Returns `None` if the hub has been closed for shutdown.
    pub fn subscribe(&self) -> Option<(u64, Receiver<String>)> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.closed {
            return None;
        }
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        let (sender, receiver) = mpsc::sync_channel(inner.queue_capacity);
        inner.subscribers.push(SubscriberEntry { id, sender });
        Some((id, receiver))
    }

    pub fn unsubscribe(&self, id: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.subscribers.retain(|entry| entry.id != id);
    }

    /// Closes the hub and drops all subscriber senders so push loops wake up and exit.
    pub fn close_all(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.closed = true;
        inner.subscribers.clear();
    }

    pub fn subscriber_count(&self) -> usize {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.subscribers.len()
    }

    /// Non-blocking broadcast to all active subscribers. Disconnected subscribers are pruned.
    pub fn publish(&self, notification: &RpcNotification) -> PublishStats {
        let Ok(encoded) = serde_json::to_string(notification) else {
            return PublishStats::default();
        };
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stats = PublishStats::default();
        inner
            .subscribers
            .retain(|entry| match entry.sender.try_send(encoded.clone()) {
                Ok(()) => {
                    stats.delivered += 1;
                    true
                }
                Err(TrySendError::Full(_)) => {
                    stats.dropped_full += 1;
                    true
                }
                Err(TrySendError::Disconnected(_)) => {
                    stats.pruned_disconnected += 1;
                    false
                }
            });
        stats
    }
}

pub fn build_annotation_added_notification(
    project_id: &str,
    annotation: &Annotation,
    current_revision: u64,
    policy: DataDisclosurePolicy,
) -> RpcNotification {
    let target_summary = summarize_target(&annotation.target);
    let comment = truncate_text(&annotation.comment, MAX_COMMENT_CHARS);
    let attached_context_summary = summarize_attached_context(&annotation.attached_context, policy);

    RpcNotification::new(
        ANNOTATION_REQUEST_NOTIFICATION_METHOD,
        json!({
            "event_kind": EVENT_KIND_ANNOTATION_ADDED,
            "project_id": project_id,
            "annotation_id": annotation.id.0,
            "target_summary": target_summary,
            "target": annotation.target,
            "comment": comment,
            "attached_context_summary": attached_context_summary,
            "revision": current_revision,
            "requires_human_approval": true,
        }),
    )
}

/// Builds a rejection notification when `human.reject_proposal` carries either a non-empty
/// rejection reason or at least one linked annotation ID. Bare rejections without reason or
/// linked annotations return `None`.
pub fn build_proposal_rejected_notification(
    project_id: &str,
    proposal: &Proposal,
    reason: &str,
    current_revision: u64,
) -> Option<RpcNotification> {
    let trimmed_reason = reason.trim();
    if trimmed_reason.is_empty() && proposal.annotation_ids.is_empty() {
        return None;
    }

    let annotation_ids: Vec<String> = proposal
        .annotation_ids
        .iter()
        .map(|id| id.0.clone())
        .collect();
    let primary_annotation_id = annotation_ids.first().cloned();
    let summary_snippet = truncate_text(&proposal.summary, MAX_SUMMARY_STR_CHARS);
    let target_summary = if summary_snippet.is_empty() {
        format!("proposal:{}", proposal.id.0)
    } else {
        format!("proposal:{}: {summary_snippet}", proposal.id.0)
    };
    let comment = truncate_text(trimmed_reason, MAX_COMMENT_CHARS);
    let attached_context_summary = json!({
        "proposal_id": proposal.id.0,
        "proposal_version": proposal.version,
        "base_revision": proposal.base_revision.0,
        "operation_count": proposal.operations.len(),
        "annotation_ids": annotation_ids,
    });

    Some(RpcNotification::new(
        ANNOTATION_REQUEST_NOTIFICATION_METHOD,
        json!({
            "event_kind": EVENT_KIND_PROPOSAL_REJECTED,
            "project_id": project_id,
            "annotation_id": primary_annotation_id,
            "annotation_ids": annotation_ids,
            "proposal_id": proposal.id.0,
            "target_summary": target_summary,
            "comment": comment,
            "attached_context_summary": attached_context_summary,
            "revision": current_revision,
            "requires_human_approval": true,
        }),
    ))
}

pub fn summarize_target(target: &AnnotationTarget) -> String {
    match target {
        AnnotationTarget::Subtitle { subtitle_id } => format!("subtitle:{subtitle_id}"),
        AnnotationTarget::WaveformSpan {
            track_id,
            start_us,
            end_us,
        } => format!(
            "waveform_span:{track_id} ({:.2}s-{:.2}s)",
            *start_us as f64 / 1_000_000.0,
            *end_us as f64 / 1_000_000.0
        ),
        AnnotationTarget::Clip { clip_id } => format!("clip:{clip_id}"),
        AnnotationTarget::CanvasRect {
            x_ppm,
            y_ppm,
            w_ppm,
            h_ppm,
        } => format!("canvas_rect:({x_ppm},{y_ppm},{w_ppm}x{h_ppm} ppm)"),
    }
}

/// Produces a bounded, raw-media-free summary of `attached_context` respecting the project's
/// [`DataDisclosurePolicy`]. Agents needing full records can pull them via `read_annotations`.
pub fn summarize_attached_context(raw: &Value, policy: DataDisclosurePolicy) -> Value {
    let summarized = sanitize_value(raw, policy, 0);
    if serde_json::to_string(&summarized).is_ok_and(|s| s.len() <= MAX_CONTEXT_BYTES) {
        return summarized;
    }

    let keys: Vec<String> = summarized
        .as_object()
        .map(|obj| obj.keys().take(8).cloned().collect())
        .unwrap_or_default();
    json!({
        "truncated": true,
        "keys": keys,
    })
}

fn sanitize_value(value: &Value, policy: DataDisclosurePolicy, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => {
            if is_raw_media_data_uri(s) {
                Value::String("[omitted media payload]".to_owned())
            } else {
                Value::String(truncate_text(s, MAX_SUMMARY_STR_CHARS))
            }
        }
        Value::Array(items) => {
            if depth >= MAX_CONTEXT_DEPTH {
                return json!({ "item_count": items.len() });
            }
            let kept: Vec<Value> = items
                .iter()
                .take(MAX_CONTEXT_ARRAY_ITEMS)
                .map(|item| sanitize_value(item, policy, depth + 1))
                .collect();
            Value::Array(kept)
        }
        Value::Object(map) => {
            if depth >= MAX_CONTEXT_DEPTH {
                return json!({ "field_count": map.len() });
            }
            let mut out = Map::new();
            for (key, val) in map {
                if out.len() >= MAX_CONTEXT_KEYS {
                    break;
                }
                if is_blocked_key(key, policy) {
                    continue;
                }
                if val.as_str().is_some_and(is_raw_media_data_uri) {
                    continue;
                }
                out.insert(key.clone(), sanitize_value(val, policy, depth + 1));
            }
            Value::Object(out)
        }
    }
}

fn is_blocked_key(key: &str, policy: DataDisclosurePolicy) -> bool {
    let lower = key.to_ascii_lowercase();
    if [
        "base64",
        "jpeg",
        "jpg",
        "png",
        "pcm",
        "image_data",
        "frame_data",
        "raw_bytes",
        "audio_bytes",
        "media_bytes",
        "waveform_samples",
        "binary",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }

    if !policy.allow_audio_metrics
        && matches!(
            lower.as_str(),
            "integrated_lufs"
                | "true_peak_dbtp"
                | "clipping_spans"
                | "nearest_speech_onset_us"
                | "onset_delta_us"
                | "alignment_note"
        )
    {
        return true;
    }

    if !policy.allow_transcription
        && matches!(
            lower.as_str(),
            "text" | "utterances" | "transcript" | "transcription"
        )
    {
        return true;
    }

    false
}

fn is_raw_media_data_uri(value: &str) -> bool {
    let trimmed = value.trim_start();
    trimmed.starts_with("data:image/")
        || trimmed.starts_with("data:audio/")
        || trimmed.starts_with("data:video/")
        || trimmed.starts_with("data:application/octet-stream")
}

fn truncate_text(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meditor_core::proposal::{
        AnnotationId, AnnotationStatus, ExpectedDigests, ProposalId, ProposalStatus, RevisionNumber,
    };

    #[test]
    fn hub_subscribes_delivers_and_prunes_disconnected_subscribers() {
        let hub = NotificationHub::new();
        assert_eq!(hub.subscriber_count(), 0);

        let (id1, rx1) = hub.subscribe().expect("first subscribe succeeds");
        let (_id2, rx2) = hub.subscribe().expect("second subscribe succeeds");
        assert_eq!(hub.subscriber_count(), 2);

        let notif = RpcNotification::new(
            ANNOTATION_REQUEST_NOTIFICATION_METHOD,
            json!({ "annotation_id": "ann_001" }),
        );
        let stats = hub.publish(&notif);
        assert_eq!(
            stats,
            PublishStats {
                delivered: 2,
                dropped_full: 0,
                pruned_disconnected: 0,
            }
        );

        let msg1: Value = serde_json::from_str(&rx1.try_recv().unwrap()).unwrap();
        let msg2: Value = serde_json::from_str(&rx2.try_recv().unwrap()).unwrap();
        assert_eq!(msg1["jsonrpc"], "2.0");
        assert!(msg1.get("id").is_none(), "notification must omit id");
        assert_eq!(msg1["method"], ANNOTATION_REQUEST_NOTIFICATION_METHOD);
        assert_eq!(msg1["params"]["annotation_id"], "ann_001");
        assert_eq!(msg1, msg2);

        // Drop subscriber 2 without unsubscribing; publish must prune it automatically.
        drop(rx2);
        let notif2 = RpcNotification::new(
            ANNOTATION_REQUEST_NOTIFICATION_METHOD,
            json!({ "annotation_id": "ann_002" }),
        );
        let stats2 = hub.publish(&notif2);
        assert_eq!(
            stats2,
            PublishStats {
                delivered: 1,
                dropped_full: 0,
                pruned_disconnected: 1,
            }
        );
        assert_eq!(hub.subscriber_count(), 1);
        let msg_after: Value = serde_json::from_str(&rx1.try_recv().unwrap()).unwrap();
        assert_eq!(msg_after["params"]["annotation_id"], "ann_002");

        hub.unsubscribe(id1);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn hub_publish_is_non_blocking_when_a_subscriber_queue_is_full() {
        let hub = NotificationHub::with_queue_capacity(1);
        let (_slow_id, slow_rx) = hub.subscribe().unwrap();
        let (_fast_id, fast_rx) = hub.subscribe().unwrap();

        let n1 = RpcNotification::new(ANNOTATION_REQUEST_NOTIFICATION_METHOD, json!({ "seq": 1 }));
        let n2 = RpcNotification::new(ANNOTATION_REQUEST_NOTIFICATION_METHOD, json!({ "seq": 2 }));

        assert_eq!(hub.publish(&n1).delivered, 2);
        // Drain fast subscriber but leave slow subscriber full.
        assert!(fast_rx.try_recv().is_ok());

        let stats = hub.publish(&n2);
        assert_eq!(
            stats,
            PublishStats {
                delivered: 1,
                dropped_full: 1,
                pruned_disconnected: 0,
            }
        );
        let fast_msg: Value = serde_json::from_str(&fast_rx.try_recv().unwrap()).unwrap();
        assert_eq!(fast_msg["params"]["seq"], 2);
        // Slow subscriber still holds seq 1 and was not blocked.
        let slow_msg: Value = serde_json::from_str(&slow_rx.try_recv().unwrap()).unwrap();
        assert_eq!(slow_msg["params"]["seq"], 1);
    }

    #[test]
    fn hub_close_all_wakes_receivers_and_rejects_new_subscribers() {
        let hub = NotificationHub::new();
        let (_id, rx) = hub.subscribe().unwrap();
        assert_eq!(hub.subscriber_count(), 1);

        hub.close_all();
        assert_eq!(hub.subscriber_count(), 0);
        assert!(rx.recv().is_err(), "closed hub must disconnect receivers");
        assert!(
            hub.subscribe().is_none(),
            "closed hub must reject new subscriptions"
        );
    }

    #[test]
    fn annotation_summary_strips_raw_media_and_enforces_disclosure_policy() {
        let annotation = Annotation {
            id: AnnotationId("ann_001".into()),
            base_revision: RevisionNumber(3),
            target: AnnotationTarget::Subtitle {
                subtitle_id: "sub_104".into(),
            },
            comment: "開始が早い".into(),
            attached_context: json!({
                "revision": 3,
                "subtitle_id": "sub_104",
                "text": "テスト字幕",
                "onset_delta_us": -300_000,
                "frame_jpeg_base64": "AAAA_HUGE_BASE64_IMAGE",
                "pcm_s16le_base64": "BBBB_RAW_AUDIO",
                "preview": "data:image/jpeg;base64,/9j/4AAQ",
            }),
            status: AnnotationStatus::Open,
        };

        let notif = build_annotation_added_notification(
            "boss_fight",
            &annotation,
            3,
            DataDisclosurePolicy::default(),
        );
        let params = notif.params.expect("notification params");
        assert_eq!(params["event_kind"], EVENT_KIND_ANNOTATION_ADDED);
        assert_eq!(params["project_id"], "boss_fight");
        assert_eq!(params["annotation_id"], "ann_001");
        assert_eq!(params["target_summary"], "subtitle:sub_104");
        assert_eq!(params["comment"], "開始が早い");
        assert_eq!(params["revision"], 3);
        assert_eq!(params["requires_human_approval"], true);
        let ctx = params["attached_context_summary"].as_object().unwrap();
        assert_eq!(ctx["onset_delta_us"], -300_000);
        assert_eq!(ctx["text"], "テスト字幕");
        assert!(!ctx.contains_key("frame_jpeg_base64"));
        assert!(!ctx.contains_key("pcm_s16le_base64"));
        assert!(!ctx.contains_key("preview"));

        let restricted = DataDisclosurePolicy {
            allow_video_frames: false,
            allow_audio_metrics: false,
            allow_transcription: false,
        };
        let restricted_notif =
            build_annotation_added_notification("boss_fight", &annotation, 3, restricted);
        let restricted_ctx = restricted_notif.params.unwrap()["attached_context_summary"]
            .as_object()
            .unwrap()
            .clone();
        assert!(!restricted_ctx.contains_key("onset_delta_us"));
        assert!(!restricted_ctx.contains_key("text"));
        assert_eq!(restricted_ctx["subtitle_id"], "sub_104");
    }

    #[test]
    fn proposal_rejected_notification_fires_only_with_reason_or_annotations() {
        let mut proposal = Proposal {
            id: ProposalId("prop_001".into()),
            version: 1,
            base_revision: RevisionNumber(2),
            expected_digests: ExpectedDigests::default(),
            summary: "字幕開始を補正".into(),
            rationale: "立ち上がり合わせ".into(),
            annotation_ids: Vec::new(),
            operations: Vec::new(),
            status: ProposalStatus::Rejected,
            evidence: None,
            review_note: None,
            focus_timestamps_us: Vec::new(),
            reject_reason: Some(String::new()),
            committed_revision: None,
            rollback_of: None,
        };

        assert!(build_proposal_rejected_notification("proj", &proposal, "   ", 2).is_none());

        let with_reason =
            build_proposal_rejected_notification("proj", &proposal, "もう少し後ろへ", 2)
                .expect("rejection with reason must emit notification");
        let params = with_reason.params.unwrap();
        assert_eq!(params["event_kind"], EVENT_KIND_PROPOSAL_REJECTED);
        assert_eq!(params["proposal_id"], "prop_001");
        assert!(params["annotation_id"].is_null());
        assert_eq!(params["comment"], "もう少し後ろへ");
        assert_eq!(params["revision"], 2);
        assert_eq!(params["requires_human_approval"], true);

        proposal.annotation_ids.push(AnnotationId("ann_007".into()));
        let with_ann = build_proposal_rejected_notification("proj", &proposal, "", 2)
            .expect("rejection with linked annotation must emit notification");
        let ann_params = with_ann.params.unwrap();
        assert_eq!(ann_params["annotation_id"], "ann_007");
        assert_eq!(ann_params["annotation_ids"], json!(["ann_007"]));
    }
}
