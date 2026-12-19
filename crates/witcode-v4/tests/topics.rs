//! Topic publishers: conversation snapshot/delta framing, seq/logEpoch resume windows,
//! delivery-profile filtering, overflow recovery, resync/rollback, plus the independent
//! sessions-index and workspace-config watermarks.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::constants::{DeliveryProfileName, StreamablePath};
use witcode_v4::delta::{apply_conversation_deltas, ConversationDelta};
use witcode_v4::projection::SessionEvent;
use witcode_v4::rows::{ConversationRow, ToolCallStatus};
use witcode_v4::sessions_index::{
    SessionSummaryDeriveExtra, SessionsIndexDelta, SessionsIndexSnapshot,
};
use witcode_v4::snapshot::{
    create_initial_conversation_snapshot, ConversationSnapshot, TitleSource,
};
use witcode_v4::topic::{
    ConversationPublisherOptions, ConversationResyncRequest, ConversationSubscribeParams,
    ConversationTopicPublisher, IndexResyncRequest, SessionsIndexPublisher,
    WorkspaceConfigPublisher,
};
use witcode_v4::transport::{
    ConversationFramePayload, ConversationTopicFrame, SessionsIndexFramePayload, SubscribeBase,
    SubscribeMode, WorkspaceConfigFramePayload,
};
use witcode_v4::wire::TopicFrameDeliveryKind;
use witcode_v4::workspace_config::{
    WorkspaceConfigCurrentValue, WorkspaceConfigOption, WorkspaceConfigOptionType,
    WorkspaceConfigState, WorkspaceSlashCommand,
};

fn event(seq: i64, event_type: &str, payload: Value) -> SessionEvent {
    SessionEvent::new(
        format!("evt-{seq}"),
        "session-1",
        None,
        event_type,
        1_000 + seq,
        seq,
        payload,
    )
}

fn turn_started() -> Value {
    json!({
        "input": "Hello",
        "turnNumber": 1,
        "inputSource": "real_user",
        "clientId": "client-1",
        "sourceCommandId": "cmd-1",
        "mode": "build",
        "planEnabled": false
    })
}

fn subscribe_initial(
    publisher: &mut ConversationTopicPublisher,
    connection_id: &str,
    profile: DeliveryProfileName,
) -> (String, ConversationTopicFrame) {
    let result = publisher
        .subscribe_reserved(ConversationSubscribeParams::new(connection_id).with_profile(profile));
    assert_eq!(result.ack.mode, SubscribeMode::Snapshot);
    let reservation = result.reservation.expect("initial snapshot reservation");
    assert_eq!(reservation.delivery_kind, TopicFrameDeliveryKind::Initial);
    assert_eq!(reservation.frame.from_seq, 0);
    assert!(publisher.commit_reservation(&reservation));
    (
        reservation.subscription_id.clone(),
        reservation.frame.clone(),
    )
}

fn conversation_snapshot_from_frame(frame: &ConversationTopicFrame) -> ConversationSnapshot {
    match &frame.payload {
        ConversationFramePayload::Snapshot { snapshot } => snapshot.clone(),
        ConversationFramePayload::Deltas { .. } => panic!("expected snapshot frame"),
    }
}

fn frame_deltas(frame: &ConversationTopicFrame) -> Vec<ConversationDelta> {
    match &frame.payload {
        ConversationFramePayload::Deltas { deltas } => deltas.clone(),
        ConversationFramePayload::Snapshot { .. } => panic!("expected deltas frame"),
    }
}

fn apply_delivery(snapshot: &mut ConversationSnapshot, frame: &ConversationTopicFrame) {
    match &frame.payload {
        ConversationFramePayload::Snapshot { snapshot: next } => {
            *snapshot = next.clone();
        }
        ConversationFramePayload::Deltas { deltas } => {
            let current = std::mem::replace(
                snapshot,
                create_initial_conversation_snapshot("placeholder", "placeholder"),
            );
            *snapshot = apply_conversation_deltas(current, deltas);
            snapshot.seq = frame.to_seq;
        }
    }
}

fn assistant_text(snapshot: &ConversationSnapshot) -> Option<String> {
    snapshot.rows.window.iter().find_map(|row| match row {
        ConversationRow::AssistantText(row) => Some(row.text.clone()),
        _ => None,
    })
}

fn tool_row(snapshot: &ConversationSnapshot) -> Option<&witcode_v4::rows::ToolCallRow> {
    snapshot.rows.window.iter().find_map(|row| match row {
        ConversationRow::ToolCall(row) => Some(row),
        _ => None,
    })
}

#[test]
fn conversation_initial_snapshot_and_incremental_deltas() {
    let mut publisher = ConversationTopicPublisher::new(
        "session-1",
        "g1-session-1",
        ConversationPublisherOptions::default(),
    );
    let (sid, initial) =
        subscribe_initial(&mut publisher, "conn-1", DeliveryProfileName::Continuous);
    assert_eq!(initial.topic, "conversation/session-1");
    assert_eq!(initial.subscription_id, sid);
    assert_eq!(initial.to_seq, 0);
    let ConversationFramePayload::Snapshot {
        snapshot: initial_snapshot,
    } = &initial.payload
    else {
        panic!("initial frame must be snapshot");
    };
    assert_eq!(initial_snapshot.protocol_version, 1);
    assert_eq!(initial_snapshot.session_id, "session-1");
    assert_eq!(initial_snapshot.log_epoch, "g1-session-1");
    initial.validate().unwrap();
    // Re-committing the same reservation is idempotent.
    let replay = publisher
        .subscribe_reserved(
            ConversationSubscribeParams::new("conn-x")
                .with_profile(DeliveryProfileName::Continuous),
        )
        .reservation
        .unwrap();
    assert!(publisher.commit_reservation(&replay));
    assert!(publisher.commit_reservation(&replay));
    publisher.unsubscribe(&replay.subscription_id, Some("conn-x"));

    assert_eq!(publisher.subscription_sent_seq(&sid), Some(0));
    assert!(publisher.subscription_profile(&sid) == Some(DeliveryProfileName::Continuous));

    publisher.ingest(&event(1, "turn_started", turn_started()));
    publisher.ingest(&event(
        2,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "a-1" }),
    ));
    publisher.ingest(&event(
        3,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "Hel" }),
    ));
    publisher.ingest(&event(
        4,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "lo" }),
    ));
    publisher.ingest(&event(5, "model_streaming", json!({ "kind": "text_end" })));

    let frame = publisher.flush(&sid).expect("deltas frame");
    assert_eq!(frame.from_seq, 0);
    assert_eq!(frame.to_seq, 5);
    frame.validate().unwrap();
    let deltas = frame_deltas(&frame);
    assert!(!deltas.is_empty());
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended {
            row: ConversationRow::TurnHeader(_)
        }
    )));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(5));
    assert!(publisher.flush(&sid).is_none());
    assert_eq!(publisher.subscription_buffer_len(&sid), Some(0));

    // Client snapshot + deltas matches the publisher projection (rows, content, revision).
    let mut client = initial_snapshot.clone();
    apply_delivery(&mut client, &frame);
    assert_eq!(assistant_text(&client).as_deref(), Some("Hello"));
    assert_eq!(
        client.rows.window.len(),
        publisher.get_snapshot().rows.window.len()
    );
    assert_eq!(client.revision, publisher.get_snapshot().revision);
    assert!(client.validate().is_ok());
    assert_eq!(client.seq, 5);
}

#[test]
fn conversation_resume_window_epoch_floor_and_current_seq() {
    let options = ConversationPublisherOptions {
        retention: 2,
        ..ConversationPublisherOptions::default()
    };
    let mut publisher = ConversationTopicPublisher::new("session-1", "g1", options);
    publisher.ingest(&event(
        1,
        "session_title_updated",
        json!({ "title": "A", "source": "generated" }),
    ));
    publisher.ingest(&event(
        2,
        "session_title_updated",
        json!({ "title": "B", "source": "generated" }),
    ));
    publisher.ingest(&event(
        3,
        "session_title_updated",
        json!({ "title": "C", "source": "generated" }),
    ));
    publisher.ingest(&event(
        4,
        "session_title_updated",
        json!({ "title": "D", "source": "generated" }),
    ));
    assert_eq!(publisher.current_seq(), 4);
    // Retention 2 evicted seq1 and seq2; floor is 2.
    assert_eq!(publisher.floor_seq(), 2);

    // Resume from within the retained window replays only entries with seq > base.seq.
    let resume = publisher.subscribe_reserved(
        ConversationSubscribeParams::new("conn-resume")
            .with_profile(DeliveryProfileName::Replayable)
            .with_base(Some(SubscribeBase {
                log_epoch: "g1".into(),
                seq: 2,
            })),
    );
    assert_eq!(resume.ack.mode, SubscribeMode::Resume);
    assert_eq!(resume.ack.log_epoch, "g1");
    let reservation = resume.reservation.expect("replay reservation");
    assert_eq!(reservation.delivery_kind, TopicFrameDeliveryKind::Initial);
    assert_eq!(reservation.frame.topic, "conversation/session-1");
    assert_eq!(reservation.frame.from_seq, 2);
    assert_eq!(reservation.frame.to_seq, 4);
    let deltas = frame_deltas(&reservation.frame);
    assert!(!deltas.is_empty());
    assert!(publisher.commit_reservation(&reservation));
    assert_eq!(
        publisher.subscription_sent_seq(&reservation.subscription_id),
        Some(4)
    );
    publisher.unsubscribe(&reservation.subscription_id, None);

    // Base at current seq resumes with no frame.
    let at_current = publisher.subscribe_reserved(
        ConversationSubscribeParams::new("conn-current").with_base(Some(SubscribeBase {
            log_epoch: "g1".into(),
            seq: 4,
        })),
    );
    assert_eq!(at_current.ack.mode, SubscribeMode::Resume);
    assert!(at_current.reservation.is_none());

    // Below the retention floor falls back to a snapshot.
    let too_old = publisher.subscribe_reserved(
        ConversationSubscribeParams::new("conn-old").with_base(Some(SubscribeBase {
            log_epoch: "g1".into(),
            seq: 1,
        })),
    );
    assert_eq!(too_old.ack.mode, SubscribeMode::Snapshot);
    let old_res = too_old.reservation.unwrap();
    assert!(matches!(
        old_res.frame.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
    assert_eq!(old_res.frame.to_seq, 4);

    // Wrong epoch or ahead seq also produce snapshots.
    for base in [
        SubscribeBase {
            log_epoch: "g0".into(),
            seq: 3,
        },
        SubscribeBase {
            log_epoch: "g1".into(),
            seq: 5,
        },
    ] {
        let result = publisher
            .subscribe_reserved(ConversationSubscribeParams::new("conn-bad").with_base(Some(base)));
        assert_eq!(result.ack.mode, SubscribeMode::Snapshot);
        assert!(matches!(
            result.reservation.unwrap().frame.payload,
            ConversationFramePayload::Snapshot { .. }
        ));
    }
}

#[test]
fn delivery_profiles_filter_stream_paths_but_cover_the_same_seq_interval() {
    let mut publisher = ConversationTopicPublisher::new(
        "session-1",
        "g1-session-1",
        ConversationPublisherOptions::default(),
    );
    let (sid_continuous, initial_continuous) =
        subscribe_initial(&mut publisher, "desktop", DeliveryProfileName::Continuous);
    let (sid_replayable, initial_replayable) =
        subscribe_initial(&mut publisher, "web", DeliveryProfileName::Replayable);
    assert_ne!(sid_continuous, sid_replayable);

    publisher.ingest(&event(1, "turn_started", turn_started()));
    publisher.ingest(&event(
        2,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "a-1" }),
    ));
    publisher.ingest(&event(
        3,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "Hel" }),
    ));
    publisher.ingest(&event(
        4,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "lo" }),
    ));

    // Flush while streaming, before the final row upsert swallows the row.delta.
    let first_cont = publisher.flush(&sid_continuous).unwrap();
    let first_rep = publisher.flush(&sid_replayable).unwrap();
    assert_eq!(first_cont.from_seq, 0);
    assert_eq!(first_cont.to_seq, 4);
    assert_eq!(first_rep.from_seq, 0);
    assert_eq!(first_rep.to_seq, 4);
    for frame in [&first_cont, &first_rep] {
        let deltas = frame_deltas(frame);
        assert!(deltas.iter().any(|delta| matches!(
            delta,
            ConversationDelta::RowDelta {
                path: StreamablePath::Text,
                ..
            }
        )));
    }

    publisher.ingest(&event(5, "model_streaming", json!({ "kind": "text_end" })));
    publisher.ingest(&event(6, "model_streaming", json!({
        "kind": "tool_input_start", "toolCallId": "tool-1", "toolName": "Bash", "assistantMessageId": "a-1"
    })));
    publisher.ingest(&event(
        7,
        "model_streaming",
        json!({
            "kind": "tool_input_delta", "toolCallId": "tool-1", "delta": "{\"cmd\":"
        }),
    ));
    publisher.ingest(&event(
        8,
        "model_streaming",
        json!({
            "kind": "tool_input_delta", "toolCallId": "tool-1", "delta": "\"ls\"}"
        }),
    ));

    let cont_tool = publisher.flush(&sid_continuous).unwrap();
    let rep_tool = publisher.flush(&sid_replayable).unwrap();
    assert_eq!(cont_tool.from_seq, 4);
    assert_eq!(cont_tool.to_seq, 8);
    assert_eq!(rep_tool.from_seq, 4);
    assert_eq!(rep_tool.to_seq, 8);
    let cont_tool_deltas = frame_deltas(&cont_tool);
    let rep_tool_deltas = frame_deltas(&rep_tool);
    assert!(
        cont_tool_deltas.iter().any(|delta| matches!(
            delta,
            ConversationDelta::RowDelta {
                path: StreamablePath::InputText,
                ..
            }
        )),
        "continuous profile must receive inputText deltas"
    );
    assert!(
        !rep_tool_deltas.iter().any(|delta| matches!(
            delta,
            ConversationDelta::RowDelta {
                path: StreamablePath::InputText,
                ..
            }
        )),
        "replayable profile must not receive inputText deltas"
    );
    assert!(rep_tool_deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended {
            row: ConversationRow::ToolCall(_)
        }
    )));

    publisher.ingest(&event(
        9,
        "model_streaming",
        json!({ "kind": "tool_input_end", "toolCallId": "tool-1" }),
    ));
    publisher.ingest(&event(10, "model_streaming", json!({
        "kind": "tool_call", "toolCallId": "tool-1", "toolName": "Bash", "input": { "cmd": "ls" }
    })));

    let cont_final = publisher.flush(&sid_continuous).unwrap();
    let rep_final = publisher.flush(&sid_replayable).unwrap();
    assert_eq!(cont_final.from_seq, 8);
    assert_eq!(cont_final.to_seq, 10);
    assert_eq!(rep_final.from_seq, 8);
    assert_eq!(rep_final.to_seq, 10);

    // Both profiles converge on the same terminal snapshot.
    let mut client_cont = conversation_snapshot_from_frame(&initial_continuous);
    for frame in [&first_cont, &cont_tool, &cont_final] {
        frame.validate().unwrap();
        apply_delivery(&mut client_cont, frame);
    }
    let mut client_rep = conversation_snapshot_from_frame(&initial_replayable);
    for frame in [&first_rep, &rep_tool, &rep_final] {
        frame.validate().unwrap();
        apply_delivery(&mut client_rep, frame);
    }
    let server = publisher.get_snapshot().clone();
    assert_eq!(assistant_text(&client_cont).as_deref(), Some("Hello"));
    assert_eq!(assistant_text(&client_rep).as_deref(), Some("Hello"));
    for client in [&client_cont, &client_rep] {
        let row = tool_row(client).expect("tool row");
        assert_eq!(row.status, ToolCallStatus::InputStreaming);
        assert_eq!(row.input, Some(json!({ "cmd": "ls" })));
        assert_eq!(row.input_text, "{\"cmd\":\"ls\"}");
        assert_eq!(client.rows.window.len(), server.rows.window.len());
        assert_eq!(client.rows.window, server.rows.window);
        assert_eq!(client.revision, server.revision);
    }
    assert_eq!(client_cont.rows.window, client_rep.rows.window);
}

#[test]
fn subscriber_buffer_overflow_recovers_via_online_snapshot_and_keeps_resyncing() {
    let options = ConversationPublisherOptions {
        subscriber_buffer_max_ops: 1,
        ..ConversationPublisherOptions::default()
    };
    let mut publisher = ConversationTopicPublisher::new("session-1", "g1", options);
    let (sid, _) = subscribe_initial(&mut publisher, "conn-1", DeliveryProfileName::Continuous);

    // turn_started emits multiple distinct deltas (> 1 op limit) -> overflow.
    publisher.ingest(&event(1, "turn_started", turn_started()));
    assert_eq!(publisher.subscription_resync_required(&sid), Some(true));
    assert_eq!(publisher.subscription_buffer_len(&sid), Some(0));

    // Reserve the recovery snapshot but keep it in flight while a new event arrives.
    let recovery = publisher.reserve_flush(&sid).expect("overflow flush");
    assert_eq!(recovery.delivery_kind, TopicFrameDeliveryKind::Online);
    assert_eq!(recovery.frame.from_seq, 0);
    assert_eq!(recovery.frame.to_seq, 1);
    assert!(matches!(
        recovery.frame.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
    recovery.frame.validate().unwrap();

    publisher.ingest(&event(
        2,
        "session_title_updated",
        json!({ "title": "After", "source": "generated" }),
    ));
    assert!(publisher.commit_reservation(&recovery));
    // Changes arrived while the recovery snapshot was in flight: resync again.
    assert_eq!(publisher.subscription_resync_required(&sid), Some(true));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(1));

    let second = publisher.reserve_flush(&sid).expect("second recovery");
    assert_eq!(second.delivery_kind, TopicFrameDeliveryKind::Online);
    assert_eq!(second.frame.to_seq, 2);
    assert!(matches!(
        &second.frame.payload,
        ConversationFramePayload::Snapshot { snapshot } if snapshot.meta.title == "After"
    ));
    assert!(publisher.commit_reservation(&second));
    assert_eq!(publisher.subscription_resync_required(&sid), Some(false));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(2));
    assert!(publisher.flush(&sid).is_none());

    // `resync(subscriptionId)` performs a forced snapshot recovery.
    let forced = publisher.resync(&sid).expect("forced snapshot");
    assert!(matches!(
        forced.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
    assert_eq!(forced.from_seq, 0);
    assert_eq!(forced.to_seq, 2);
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(2));
}

#[test]
fn resync_reserved_emits_recovery_frames_for_resume_snapshot_and_empty_deltas() {
    let mut publisher =
        ConversationTopicPublisher::new("session-1", "g1", ConversationPublisherOptions::default());
    let (sid, _) = subscribe_initial(&mut publisher, "conn-1", DeliveryProfileName::Continuous);
    for (seq, title) in [(1, "A"), (2, "B"), (3, "C")] {
        publisher.ingest(&event(
            seq,
            "session_title_updated",
            json!({ "title": title, "source": "generated" }),
        ));
    }
    let flushed = publisher.flush(&sid).unwrap();
    assert_eq!(flushed.to_seq, 3);

    // Resume from base seq 1: replay deltas for seq 2..3 with deliveryKind recovery.
    let resumed = publisher
        .resync_reserved(
            &sid,
            ConversationResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "g1".into(),
                    seq: 1,
                }),
                force_snapshot: false,
            },
        )
        .expect("resync result");
    assert_eq!(resumed.ack.mode, SubscribeMode::Resume);
    let reservation = resumed.reservation.expect("recovery reservation");
    assert_eq!(reservation.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert_eq!(reservation.frame.from_seq, 1);
    assert_eq!(reservation.frame.to_seq, 3);
    assert!(!frame_deltas(&reservation.frame).is_empty());
    assert!(publisher.commit_reservation(&reservation));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(3));

    // Base at current seq still returns an (empty) recovery deltas frame.
    let empty = publisher
        .resync_reserved(
            &sid,
            ConversationResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "g1".into(),
                    seq: 3,
                }),
                force_snapshot: false,
            },
        )
        .unwrap();
    assert_eq!(empty.ack.mode, SubscribeMode::Resume);
    let empty_res = empty.reservation.unwrap();
    assert_eq!(empty_res.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert_eq!(empty_res.frame.from_seq, 3);
    assert_eq!(empty_res.frame.to_seq, 3);
    assert!(frame_deltas(&empty_res.frame).is_empty());
    assert!(publisher.commit_reservation(&empty_res));

    // forceSnapshot ignores a matching base.
    let forced = publisher
        .resync_reserved(
            &sid,
            ConversationResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "g1".into(),
                    seq: 3,
                }),
                force_snapshot: true,
            },
        )
        .unwrap();
    assert_eq!(forced.ack.mode, SubscribeMode::Snapshot);
    let forced_res = forced.reservation.unwrap();
    assert_eq!(forced_res.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert!(matches!(
        forced_res.frame.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
    assert!(publisher.commit_reservation(&forced_res));

    // Wrong epoch also forces a snapshot.
    let wrong_epoch = publisher
        .resync_reserved(
            &sid,
            ConversationResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "g0".into(),
                    seq: 2,
                }),
                force_snapshot: false,
            },
        )
        .unwrap();
    assert_eq!(wrong_epoch.ack.mode, SubscribeMode::Snapshot);
    assert!(matches!(
        wrong_epoch.reservation.unwrap().frame.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
}

#[test]
fn rollback_resync_restores_previous_watermark_and_merges_recovery_deltas() {
    let mut publisher =
        ConversationTopicPublisher::new("session-1", "g1", ConversationPublisherOptions::default());
    let (sid, _) = subscribe_initial(&mut publisher, "conn-1", DeliveryProfileName::Continuous);
    publisher.ingest(&event(
        1,
        "session_title_updated",
        json!({ "title": "A", "source": "generated" }),
    ));
    assert_eq!(publisher.flush(&sid).unwrap().to_seq, 1);
    publisher.ingest(&event(
        2,
        "session_title_updated",
        json!({ "title": "B", "source": "generated" }),
    ));
    assert_eq!(publisher.subscription_buffer_len(&sid), Some(1));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(1));

    let resync = publisher
        .resync_reserved(
            &sid,
            ConversationResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "g1".into(),
                    seq: 0,
                }),
                force_snapshot: false,
            },
        )
        .unwrap();
    let reservation = resync.reservation.unwrap();
    assert_eq!(reservation.frame.to_seq, 2);
    assert_eq!(publisher.subscription_buffer_len(&sid), Some(0));

    // Recovery frame is in flight; a new delta arrives during recovery.
    publisher.ingest(&event(
        3,
        "session_title_updated",
        json!({ "title": "C", "source": "generated" }),
    ));
    assert_eq!(publisher.subscription_buffer_len(&sid), Some(1));

    assert!(!publisher.rollback_resync(&sid, "not-the-frame"));
    assert!(publisher.rollback_resync(&sid, &reservation.logical_frame_id));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(1));
    // Buffer merges the pre-resync delta (seq2) with the recovery-period delta (seq3).
    let merged = publisher.flush(&sid).expect("merged delta frame");
    assert_eq!(merged.from_seq, 1);
    assert_eq!(merged.to_seq, 3);
    assert!(!frame_deltas(&merged).is_empty());
    assert_eq!(publisher.get_snapshot().meta.title, "C");

    // Snapshot-style resync rollback also restores sent seq and buffered deltas.
    publisher.ingest(&event(
        4,
        "session_title_updated",
        json!({ "title": "D", "source": "generated" }),
    ));
    let snapshot_resync = publisher
        .resync_reserved(
            &sid,
            ConversationResyncRequest {
                base: None,
                force_snapshot: true,
            },
        )
        .unwrap();
    let snapshot_res = snapshot_resync.reservation.unwrap();
    assert!(matches!(
        snapshot_res.frame.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
    assert!(publisher.rollback_resync(&sid, &snapshot_res.logical_frame_id));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(3));
    let after = publisher.flush(&sid).expect("restored pending delta");
    assert_eq!(after.from_seq, 3);
    assert_eq!(after.to_seq, 4);
}

#[test]
fn replacing_a_connection_subscription_can_roll_back_before_commit() {
    let mut publisher =
        ConversationTopicPublisher::new("session-1", "g1", ConversationPublisherOptions::default());
    let (sid1, _) = subscribe_initial(&mut publisher, "conn-1", DeliveryProfileName::Continuous);
    publisher.ingest(&event(
        1,
        "session_title_updated",
        json!({ "title": "A", "source": "generated" }),
    ));
    assert_eq!(publisher.flush(&sid1).unwrap().to_seq, 1);
    assert_eq!(
        publisher.connection_id_for_subscription(&sid1),
        Some("conn-1")
    );

    let replacement = publisher.subscribe_reserved(
        ConversationSubscribeParams::new("conn-1").with_profile(DeliveryProfileName::Replayable),
    );
    assert_eq!(replacement.ack.mode, SubscribeMode::Snapshot);
    let sid2 = replacement.ack.subscription_id.clone();
    assert_ne!(sid1, sid2);
    assert!(publisher.has_subscription(&sid2, Some("conn-1")));
    assert!(!publisher.has_subscription(&sid1, None));
    assert_eq!(
        publisher.connection_id_for_subscription(&sid2),
        Some("conn-1")
    );

    // Roll back the uncommitted replacement: the previous subscription is restored.
    assert!(publisher.rollback_subscription(&sid2));
    assert!(!publisher.has_subscription(&sid2, None));
    assert!(publisher.has_subscription(&sid1, Some("conn-1")));
    assert_eq!(
        publisher.connection_id_for_subscription(&sid1),
        Some("conn-1")
    );
    assert_eq!(publisher.subscription_sent_seq(&sid1), Some(1));
    // The restored subscription is still live: new events buffer and flush for it.
    publisher.ingest(&event(
        2,
        "session_title_updated",
        json!({ "title": "B", "source": "generated" }),
    ));
    let frame = publisher.flush(&sid1).unwrap();
    assert_eq!(frame.from_seq, 1);
    assert_eq!(frame.to_seq, 2);

    // Once the replacement commits, rollback is no longer allowed.
    let committed = publisher.subscribe_reserved(
        ConversationSubscribeParams::new("conn-1").with_profile(DeliveryProfileName::Continuous),
    );
    let sid3 = committed.ack.subscription_id.clone();
    let reservation = committed.reservation.unwrap();
    assert!(publisher.commit_reservation(&reservation));
    assert!(!publisher.rollback_subscription(&sid3));
    assert!(publisher.has_subscription(&sid3, Some("conn-1")));
}

// ── sessions-index ──

fn index_extra(created_at: i64, last_activity_at: i64) -> SessionSummaryDeriveExtra {
    SessionSummaryDeriveExtra {
        workspace_id: "workspace-1".to_string(),
        created_at,
        last_activity_at,
        last_outcome: None,
        parent_session_id: None,
    }
}

fn titled_snapshot(session_id: &str, title: &str) -> ConversationSnapshot {
    let mut snapshot =
        create_initial_conversation_snapshot(session_id, &format!("g1-{session_id}"));
    snapshot.meta.title = title.to_string();
    snapshot.meta.title_source = TitleSource::Generated;
    snapshot.seq = 1;
    snapshot
}

fn index_frame_snapshot(
    frame: &witcode_v4::transport::SessionsIndexTopicFrame,
) -> SessionsIndexSnapshot {
    match &frame.payload {
        SessionsIndexFramePayload::Snapshot { snapshot } => snapshot.clone(),
        SessionsIndexFramePayload::Deltas { .. } => panic!("expected snapshot frame"),
    }
}

fn index_frame_deltas(
    frame: &witcode_v4::transport::SessionsIndexTopicFrame,
) -> Vec<SessionsIndexDelta> {
    match &frame.payload {
        SessionsIndexFramePayload::Deltas { deltas } => deltas.clone(),
        SessionsIndexFramePayload::Snapshot { .. } => panic!("expected deltas frame"),
    }
}

#[test]
fn sessions_index_snapshot_deltas_and_independent_watermarks() {
    let mut index = SessionsIndexPublisher::new("workspace-1", "epoch-index", None);
    assert_eq!(index.seq(), 0);
    let first = index.subscribe_reserved("conn-1", None);
    assert_eq!(first.ack.mode, SubscribeMode::Snapshot);
    let sid = first.ack.subscription_id.clone();
    let reservation = first.reservation.expect("initial index snapshot");
    assert_eq!(reservation.delivery_kind, TopicFrameDeliveryKind::Initial);
    assert_eq!(reservation.frame.topic, "sessions-index/workspace-1");
    let snapshot = index_frame_snapshot(&reservation.frame);
    assert_eq!(snapshot.protocol_version, 1);
    assert_eq!(snapshot.workspace_id, "workspace-1");
    assert_eq!(snapshot.log_epoch, "epoch-index");
    assert!(snapshot.sessions.is_empty());
    assert!(index.commit_reservation(&reservation));
    assert_eq!(index.subscription_sent_seq(&sid), Some(0));
    assert_eq!(index.connection_id_for_subscription(&sid), Some("conn-1"));

    let alpha = titled_snapshot("session-a", "Alpha");
    assert!(index.ingest_conversation(&alpha, &index_extra(100, 200)));
    assert_eq!(index.seq(), 1);
    // Identical summary yields no delta and does not advance seq.
    assert!(!index.ingest_conversation(&alpha, &index_extra(100, 200)));
    assert_eq!(index.seq(), 1);

    let frame = index.flush(&sid).expect("index delta frame");
    assert_eq!(frame.from_seq, 0);
    assert_eq!(frame.to_seq, 1);
    frame.validate().unwrap();
    let deltas = index_frame_deltas(&frame);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        SessionsIndexDelta::SessionUpserted { session } => {
            assert_eq!(session.session_id, "session-a");
            assert_eq!(session.title, "Alpha");
            assert_eq!(session.last_activity_at, 200);
        }
        other => panic!("unexpected delta {other:?}"),
    }
    assert_eq!(index.subscription_sent_seq(&sid), Some(1));
    assert!(index.flush(&sid).is_none());

    // Title update advances the index watermark independently.
    let beta = titled_snapshot("session-a", "Beta");
    assert!(index.ingest_conversation(&beta, &index_extra(100, 300)));
    let frame = index.flush(&sid).unwrap();
    assert_eq!(frame.from_seq, 1);
    assert_eq!(frame.to_seq, 2);
    match &index_frame_deltas(&frame)[0] {
        SessionsIndexDelta::SessionUpserted { session } => assert_eq!(session.title, "Beta"),
        other => panic!("unexpected delta {other:?}"),
    }

    // Removal and seed helpers.
    assert!(index.remove_session("session-a"));
    assert_eq!(index.seq(), 3);
    let removed = index.flush(&sid).unwrap();
    assert!(matches!(
        index_frame_deltas(&removed)[0],
        SessionsIndexDelta::SessionRemoved { ref session_id } if session_id == "session-a"
    ));
    assert!(!index.remove_session("session-a"));
    assert!(!index.merge_missing_stored_summaries(&[]));
    let mut seed = titled_snapshot("session-seed", "Seed");
    seed.meta.title_source = TitleSource::Default;
    assert!(index.merge_missing_stored_summaries(&[
        witcode_v4::sessions_index::derive_session_summary(&seed, &index_extra(50, 60),)
    ]));
    assert_eq!(index.seq(), 4);
    // Already-present summaries are not re-inserted.
    assert!(!index.merge_missing_stored_summaries(&[
        witcode_v4::sessions_index::derive_session_summary(&seed, &index_extra(50, 60),)
    ]));
}

#[test]
fn sessions_index_resumes_within_log_and_falls_back_to_snapshot_beyond_gap() {
    let mut index = SessionsIndexPublisher::new("workspace-1", "epoch-index", None);
    let first = index.subscribe("conn-1", None);
    let sid = first.ack.subscription_id.clone();
    assert!(index.subscription_sent_seq(&sid) == Some(0));
    // `subscribe` auto-commits; sent_seq advanced to current seq (0).

    // Generate 513 changes so the 512-entry delta log has a gap from seq 0.
    let mut snapshot = titled_snapshot("session-a", "T0");
    for i in 1..=513 {
        snapshot.meta.title = format!("T{i}");
        let changed = index.ingest_conversation(&snapshot, &index_extra(100, 200 + i));
        assert!(changed, "change {i} must register");
    }
    assert_eq!(index.seq(), 513);

    // Gap from sent=0: flush returns an online snapshot frame.
    let gap_frame = index.flush(&sid).expect("gap flush");
    assert_eq!(gap_frame.from_seq, 0);
    assert_eq!(gap_frame.to_seq, 513);
    let gap_snapshot = index_frame_snapshot(&gap_frame);
    assert_eq!(gap_snapshot.sessions[0].title, "T513");
    assert_eq!(index.subscription_sent_seq(&sid), Some(513));
    assert!(index.flush(&sid).is_none());

    // Resume from seq 512 (inside the log window): deltas frame 512..513.
    let resume = index.subscribe_reserved(
        "conn-2",
        Some(SubscribeBase {
            log_epoch: "epoch-index".into(),
            seq: 512,
        }),
    );
    assert_eq!(resume.ack.mode, SubscribeMode::Resume);
    let reservation = resume.reservation.expect("resume deltas");
    assert_eq!(reservation.frame.from_seq, 512);
    assert_eq!(reservation.frame.to_seq, 513);
    assert!(matches!(
        reservation.frame.payload,
        SessionsIndexFramePayload::Deltas { .. }
    ));
    assert!(index.commit_reservation(&reservation));

    // Resume at current seq: no reservation.
    let at_current = index.subscribe_reserved(
        "conn-3",
        Some(SubscribeBase {
            log_epoch: "epoch-index".into(),
            seq: 513,
        }),
    );
    assert_eq!(at_current.ack.mode, SubscribeMode::Resume);
    assert!(at_current.reservation.is_none());

    // Base below the log window (seq 0) falls back to snapshot.
    let stale_base = index.subscribe_reserved(
        "conn-4",
        Some(SubscribeBase {
            log_epoch: "epoch-index".into(),
            seq: 0,
        }),
    );
    assert_eq!(stale_base.ack.mode, SubscribeMode::Snapshot);
    assert!(matches!(
        stale_base.reservation.unwrap().frame.payload,
        SessionsIndexFramePayload::Snapshot { .. }
    ));

    // Wrong epoch falls back to snapshot too.
    let wrong_epoch = index.subscribe_reserved(
        "conn-5",
        Some(SubscribeBase {
            log_epoch: "other".into(),
            seq: 513,
        }),
    );
    assert_eq!(wrong_epoch.ack.mode, SubscribeMode::Snapshot);

    // resync_reserved: current base -> empty recovery deltas; forceSnapshot -> snapshot.
    let empty = index
        .resync_reserved(
            &sid,
            IndexResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "epoch-index".into(),
                    seq: 513,
                }),
                force_snapshot: false,
            },
        )
        .unwrap();
    assert_eq!(empty.ack.mode, SubscribeMode::Resume);
    let empty_res = empty.reservation.unwrap();
    assert_eq!(empty_res.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert_eq!(empty_res.frame.from_seq, 513);
    assert_eq!(empty_res.frame.to_seq, 513);
    assert!(index_frame_deltas(&empty_res.frame).is_empty());
    assert!(index.commit_reservation(&empty_res));

    let forced = index
        .resync_reserved(
            &sid,
            IndexResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "epoch-index".into(),
                    seq: 513,
                }),
                force_snapshot: true,
            },
        )
        .unwrap();
    assert_eq!(forced.ack.mode, SubscribeMode::Snapshot);
    let forced_res = forced.reservation.unwrap();
    assert_eq!(forced_res.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert!(matches!(
        forced_res.frame.payload,
        SessionsIndexFramePayload::Snapshot { .. }
    ));
    // Rollback restores the pre-resync watermark.
    assert!(index.rollback_resync(&sid, &forced_res.logical_frame_id));
}

#[test]
fn sessions_index_downgrade_defenses_keep_custom_title_and_activity() {
    let mut index = SessionsIndexPublisher::new("workspace-1", "epoch-index", None);
    let mut custom = titled_snapshot("session-a", "Custom Title");
    custom.meta.title_source = TitleSource::Custom;
    assert!(index.ingest_conversation(&custom, &index_extra(100, 200)));
    // A later generated summary (e.g. stale/older writer) must not overwrite the custom title.
    let mut generated = titled_snapshot("session-a", "Generated Title");
    generated.meta.title_source = TitleSource::Generated;
    let changed = index.ingest_conversation(&generated, &index_extra(100, 300));
    let snapshot = index.projection.get_snapshot();
    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.sessions[0].title, "Custom Title");
    assert_eq!(snapshot.sessions[0].title_source, Some(TitleSource::Custom));
    // lastActivityAt still advances even though the title is protected.
    assert_eq!(snapshot.sessions[0].last_activity_at, 300);
    assert!(changed);

    // Draft downgrade does not replace an active non-draft phase.
    let mut live = titled_snapshot("session-a", "Custom Title");
    live.meta.title_source = TitleSource::Custom;
    live.control.phase = witcode_v4::snapshot::SessionPhase::Running;
    assert!(index.ingest_conversation(&live, &index_extra(100, 400)));
    assert_eq!(
        index.projection.get("session-a").unwrap().phase,
        witcode_v4::snapshot::SessionPhase::Running
    );
    let mut draft = titled_snapshot("session-a", "Custom Title");
    draft.meta.title_source = TitleSource::Custom;
    // lastActivityAt is an activity fact and still advances; phase stays non-draft.
    assert!(index.ingest_conversation(&draft, &index_extra(100, 500)));
    let summary = index.projection.get("session-a").unwrap();
    assert_eq!(summary.phase, witcode_v4::snapshot::SessionPhase::Running);
    assert_eq!(summary.last_activity_at, 500);
    assert_eq!(summary.created_at, 100);
    // Identical draft repeat is conflated (no new delta).
    assert!(!index.ingest_conversation(&draft, &index_extra(100, 500)));
}

// ── workspace-config ──

fn config_state(flag: bool, slash_name: &str) -> WorkspaceConfigState {
    WorkspaceConfigState {
        config_options: vec![WorkspaceConfigOption {
            id: "theme.dark".to_string(),
            name: "Dark mode".to_string(),
            description: Some("Use dark theme".to_string()),
            category: Some("appearance".to_string()),
            option_type: WorkspaceConfigOptionType::Boolean,
            current_value: WorkspaceConfigCurrentValue::Bool(flag),
            options: None,
        }],
        slash_commands: vec![WorkspaceSlashCommand {
            name: slash_name.to_string(),
            description: "Run command".to_string(),
            input_hint: None,
            source: None,
        }],
    }
}

fn config_payload(
    frame: &witcode_v4::transport::WorkspaceConfigTopicFrame,
) -> &WorkspaceConfigFramePayload {
    &frame.payload
}

#[test]
fn workspace_config_publishes_only_changed_state_with_independent_seq() {
    let mut publisher = WorkspaceConfigPublisher::new("workspace-1", "epoch-config", None);
    assert_eq!(publisher.seq(), 0);
    let state_a = config_state(true, "/alpha");
    let state_b = config_state(false, "/beta");

    assert!(publisher.publish(state_a.clone()));
    assert_eq!(publisher.seq(), 1);
    // Deep-equal publish is a no-op.
    assert!(!publisher.publish(state_a.clone()));
    assert_eq!(publisher.seq(), 1);

    let first = publisher.subscribe_reserved("conn-1", None);
    assert_eq!(first.ack.mode, SubscribeMode::Snapshot);
    let sid = first.ack.subscription_id.clone();
    let reservation = first.reservation.expect("config snapshot");
    assert_eq!(reservation.delivery_kind, TopicFrameDeliveryKind::Initial);
    assert_eq!(reservation.frame.topic, "workspace-config/workspace-1");
    match config_payload(&reservation.frame) {
        WorkspaceConfigFramePayload::Snapshot { snapshot } => {
            assert_eq!(snapshot.protocol_version, 1);
            assert_eq!(snapshot.workspace_id, "workspace-1");
            assert_eq!(snapshot.log_epoch, "epoch-config");
            assert_eq!(snapshot.config, state_a);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(publisher.commit_reservation(&reservation));
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(1));

    assert!(publisher.publish(state_b.clone()));
    assert_eq!(publisher.seq(), 2);
    let frame = publisher.flush(&sid).expect("config delta frame");
    assert_eq!(frame.from_seq, 1);
    assert_eq!(frame.to_seq, 2);
    frame.validate().unwrap();
    match config_payload(&frame) {
        WorkspaceConfigFramePayload::Deltas { deltas } => {
            assert_eq!(deltas.len(), 1);
            assert_eq!(
                deltas[0],
                witcode_v4::workspace_config::WorkspaceConfigDelta::ConfigUpdated {
                    config: state_b.clone()
                }
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(2));

    // Delta-log gap (max 32): after 33 further publishes the oldest entries are evicted.
    for index in 0..33 {
        assert!(publisher.publish(config_state(index % 2 == 0, &format!("/cmd-{index}"))));
    }
    assert_eq!(publisher.seq(), 35);
    let gap = publisher.flush(&sid).expect("gap flush");
    assert_eq!(gap.from_seq, 0);
    assert_eq!(gap.to_seq, 35);
    match config_payload(&gap) {
        WorkspaceConfigFramePayload::Snapshot { snapshot } => {
            assert_eq!(snapshot.config.slash_commands[0].name, "/cmd-32");
        }
        other => panic!("expected snapshot for gap, got {other:?}"),
    }
    assert_eq!(publisher.subscription_sent_seq(&sid), Some(35));

    // Resume inside the delta window (base 34) -> one delta.
    let resume = publisher.subscribe_reserved(
        "conn-2",
        Some(SubscribeBase {
            log_epoch: "epoch-config".into(),
            seq: 34,
        }),
    );
    assert_eq!(resume.ack.mode, SubscribeMode::Resume);
    let resume_res = resume.reservation.expect("resume delta");
    assert_eq!(resume_res.frame.from_seq, 34);
    assert_eq!(resume_res.frame.to_seq, 35);
    assert!(matches!(
        resume_res.frame.payload,
        WorkspaceConfigFramePayload::Deltas { .. }
    ));

    // Base at current seq resumes without a frame.
    let at_current = publisher.subscribe_reserved(
        "conn-3",
        Some(SubscribeBase {
            log_epoch: "epoch-config".into(),
            seq: 35,
        }),
    );
    assert_eq!(at_current.ack.mode, SubscribeMode::Resume);
    assert!(at_current.reservation.is_none());

    // Base outside the window or wrong epoch -> snapshot.
    for base in [
        SubscribeBase {
            log_epoch: "epoch-config".into(),
            seq: 2,
        },
        SubscribeBase {
            log_epoch: "wrong".into(),
            seq: 35,
        },
    ] {
        let result = publisher.subscribe_reserved("conn-bad", Some(base));
        assert_eq!(result.ack.mode, SubscribeMode::Snapshot);
        assert!(matches!(
            result.reservation.unwrap().frame.payload,
            WorkspaceConfigFramePayload::Snapshot { .. }
        ));
    }

    // resync_reserved: current base -> empty recovery deltas; forceSnapshot -> snapshot.
    let empty = publisher
        .resync_reserved(
            &sid,
            witcode_v4::topic::ConfigResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "epoch-config".into(),
                    seq: 35,
                }),
                force_snapshot: false,
            },
        )
        .unwrap();
    assert_eq!(empty.ack.mode, SubscribeMode::Resume);
    let empty_res = empty.reservation.unwrap();
    assert_eq!(empty_res.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert_eq!(empty_res.frame.from_seq, 35);
    assert_eq!(empty_res.frame.to_seq, 35);
    match config_payload(&empty_res.frame) {
        WorkspaceConfigFramePayload::Deltas { deltas } => assert!(deltas.is_empty()),
        other => panic!("unexpected {other:?}"),
    }
    assert!(publisher.commit_reservation(&empty_res));

    let forced = publisher
        .resync_reserved(
            &sid,
            witcode_v4::topic::ConfigResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: "epoch-config".into(),
                    seq: 35,
                }),
                force_snapshot: true,
            },
        )
        .unwrap();
    assert_eq!(forced.ack.mode, SubscribeMode::Snapshot);
    let forced_res = forced.reservation.unwrap();
    assert_eq!(forced_res.delivery_kind, TopicFrameDeliveryKind::Recovery);
    assert!(matches!(
        forced_res.frame.payload,
        WorkspaceConfigFramePayload::Snapshot { .. }
    ));
    assert!(publisher.rollback_resync(&sid, &forced_res.logical_frame_id));
}
