//! Command envelope + payload schema coverage: all 39 command payload schemas, CAS
//! preconditions, discriminated results and ACK wire shapes.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::command::{parse_command_envelope, CommandAckStatus, CommandResult, CommandType};
use witcode_v4::constants::{methods, V4_WIRE_PROTOCOL_VERSION};
use witcode_v4::transport::HelloMessage;

fn sha(byte: char) -> String {
    std::iter::repeat_n(byte, 64).collect()
}

fn target() -> Value {
    json!({ "rowId": 7, "entityId": "row-entity-7" })
}

fn hook_target() -> Value {
    json!({
        "sessionId": "session-1",
        "taskId": "task-1",
        "runId": "run-1",
        "workspaceIdentity": "workspace-identity",
        "bundleDigest": sha('a'),
        "reviewFlowId": "flow-1",
        "generation": 2,
        "interactionId": "interaction-1"
    })
}

fn payload_cases() -> Vec<(CommandType, Value)> {
    let target = target();
    vec![
        (
            CommandType::CreateSession,
            json!({ "workspaceId": "workspace-1" }),
        ),
        (CommandType::CreateSelectionSideSession, json!({})),
        (CommandType::SendText, json!({ "text": "hello" })),
        (
            CommandType::SendGoalCommand,
            json!({ "text": "ship the feature" }),
        ),
        (CommandType::Stop, json!({})),
        (
            CommandType::StopSubagent,
            json!({ "taskId": "task-1", "executionId": "exec-1" }),
        ),
        (CommandType::Compact, json!({})),
        (CommandType::ForkAssistant, json!({ "target": target })),
        (CommandType::ApplyFileRewind, json!({ "target": target })),
        (
            CommandType::EditUserQuery,
            json!({ "target": target, "newText": "edited prompt" }),
        ),
        (CommandType::RetryTurn, json!({ "target": target })),
        (
            CommandType::SetAssistantFeedback,
            json!({ "target": target, "feedback": "like" }),
        ),
        (
            CommandType::SetHighspeedMetrics,
            json!({
                "target": target,
                "regularTps": 12.5,
                "outputTokens": 420,
                "durationMs": 33600.0,
                "highspeedTps": 40.0,
                "savedDurationMs": 23100.0
            }),
        ),
        (
            CommandType::SendQueuedNow,
            json!({ "queueItemId": "queue-1" }),
        ),
        (
            CommandType::LockQueueItemEdit,
            json!({ "queueItemId": "queue-1", "editorId": "editor-1" }),
        ),
        (
            CommandType::ReleaseQueueItemEdit,
            json!({ "queueItemId": "queue-1" }),
        ),
        (
            CommandType::EditQueueItem,
            json!({ "queueItemId": "queue-1", "newText": "queued edit" }),
        ),
        (
            CommandType::ApplyQueueItemsConfig,
            json!({ "queueItemIds": ["queue-1", "queue-2"], "mode": "build" }),
        ),
        (
            CommandType::ReorderQueueItem,
            json!({ "queueItemId": "queue-1", "beforeQueueItemId": "queue-2" }),
        ),
        (
            CommandType::DeleteQueueItem,
            json!({ "queueItemId": "queue-1" }),
        ),
        (CommandType::SetAutoDrain, json!({ "autoDrain": true })),
        (
            CommandType::ResolveInteraction,
            json!({ "interactionId": "interaction-1", "answer": { "optionId": "allow" } }),
        ),
        (CommandType::RespondWorkspaceHookReview, {
            let mut value = hook_target();
            value.as_object_mut().unwrap().insert(
                "decision".to_string(),
                json!({ "action": "trust_selected", "reviewItemIds": ["item-1"] }),
            );
            value
        }),
        (CommandType::ToggleWorkspaceHookReviewItem, {
            let mut value = hook_target();
            let object = value.as_object_mut().unwrap();
            object.insert("reviewItemId".to_string(), json!("item-1"));
            object.insert("enabled".to_string(), json!(true));
            value
        }),
        (
            CommandType::RevokeWorkspaceHookTrust,
            json!({
                "sessionId": "session-1",
                "workspaceIdentity": "workspace-identity",
                "bundleDigest": sha('a'),
                "hookDeclarationDigests": [sha('b'), sha('c')]
            }),
        ),
        (
            CommandType::RequestWorkspaceHookReview,
            json!({
                "sessionId": "session-1",
                "workspaceIdentity": "workspace-identity",
                "bundleDigest": sha('a')
            }),
        ),
        (
            CommandType::SnoozeInteractionAutoResolution,
            json!({ "interactionId": "interaction-1" }),
        ),
        (
            CommandType::SwitchModelConfig,
            json!({ "provider": "anthropic", "model": "claude-sonnet", "thought": "high" }),
        ),
        (
            CommandType::SwitchCollaborationMode,
            json!({ "mode": "plan" }),
        ),
        (CommandType::SetFollowupMode, json!({ "mode": "guide" })),
        (CommandType::PauseGoal, json!({})),
        (CommandType::ResumeGoal, json!({})),
        (
            CommandType::CancelBackgroundWork,
            json!({ "workId": "background-1" }),
        ),
        (
            CommandType::ResumeWorkflowRun,
            json!({ "workId": "workflow-run-1" }),
        ),
        (
            CommandType::StartSavedWorkflow,
            json!({ "name": "release" }),
        ),
        (
            CommandType::AmendWorkflowRunSettings,
            json!({ "workId": "workflow-run-1", "subagentModel": "claude-haiku" }),
        ),
        (CommandType::RenameSession, json!({ "title": "Renamed" })),
        (CommandType::DeleteSession, json!({})),
        (
            CommandType::DiscardSharedContext,
            json!({ "contextId": "shared-context-1" }),
        ),
    ]
}

fn envelope(command_type: CommandType, payload: Value, with_cas: bool) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("commandId".into(), json!("cmd-1"));
    object.insert("clientId".into(), json!("client-1"));
    object.insert(
        "sessionId".into(),
        if command_type == CommandType::CreateSession {
            Value::Null
        } else {
            json!("session-1")
        },
    );
    object.insert("issuedAt".into(), json!(1_700_000_000_000i64));
    object.insert("type".into(), json!(command_type.as_str()));
    object.insert("payload".into(), payload);
    if with_cas && command_type.requires_base_revision() {
        object.insert("baseRevision".into(), json!(0));
    }
    if with_cas && command_type.targets_row() {
        object.insert("baseLogEpoch".into(), json!("epoch-1"));
    }
    Value::Object(object)
}

#[test]
fn method_and_payload_counts_match_upstream() {
    assert_eq!(V4_WIRE_PROTOCOL_VERSION, 3);
    assert_eq!(methods::ALL.len(), 40);
    assert_eq!(CommandType::ALL.len(), 39);
    let mut names: Vec<&str> = CommandType::ALL
        .iter()
        .map(|command| command.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 39, "command type wire names must be unique");
}

#[test]
fn all_39_command_payloads_parse_and_round_trip() {
    let cases = payload_cases();
    assert_eq!(cases.len(), 39);
    for (command_type, payload) in cases {
        let raw = envelope(command_type, payload.clone(), true);
        let parsed = parse_command_envelope(raw.clone())
            .unwrap_or_else(|error| panic!("{} failed to parse: {error}", command_type.as_str()));
        assert_eq!(parsed.command_type, command_type);
        assert_eq!(parsed.payload.command_type(), command_type);
        assert_eq!(
            parsed.payload.to_json(),
            payload,
            "{}",
            command_type.as_str()
        );
        assert_eq!(parsed.command_id, "cmd-1");
        assert_eq!(parsed.client_id, "client-1");
        // Re-encoded envelope payload is accepted again.
        let again = envelope(command_type, parsed.payload.to_json(), true);
        assert!(parse_command_envelope(again).is_ok());
    }
}

#[test]
fn cas_and_row_target_command_sets_match_rules() {
    let requires: Vec<CommandType> = CommandType::ALL
        .iter()
        .copied()
        .filter(|command| command.requires_base_revision())
        .collect();
    assert_eq!(requires.len(), 14);
    let row_targets: Vec<CommandType> = CommandType::ALL
        .iter()
        .copied()
        .filter(|command| command.targets_row())
        .collect();
    assert_eq!(
        row_targets,
        vec![
            CommandType::ForkAssistant,
            CommandType::ApplyFileRewind,
            CommandType::EditUserQuery,
            CommandType::RetryTurn,
            CommandType::SetAssistantFeedback,
            CommandType::SetHighspeedMetrics
        ]
    );
    // `setHighspeedMetrics` targets a row (needs baseLogEpoch) without requiring baseRevision.
    for command in &row_targets {
        if *command != CommandType::SetHighspeedMetrics {
            assert!(requires.contains(command));
        }
    }
}

#[test]
fn cas_commands_require_base_revision_and_row_targets_require_log_epoch() {
    for (command_type, payload) in payload_cases() {
        let mut missing_cas = envelope(command_type, payload.clone(), false);
        if !command_type.requires_base_revision() {
            // Row-targeting-only `setHighspeedMetrics` still needs baseLogEpoch.
            if command_type.targets_row() {
                missing_cas
                    .as_object_mut()
                    .unwrap()
                    .insert("baseLogEpoch".into(), json!("epoch-1"));
            }
            assert!(
                parse_command_envelope(missing_cas).is_ok(),
                "{} unexpectedly required baseRevision",
                command_type.as_str()
            );
        } else {
            let error = parse_command_envelope(missing_cas).expect_err("CAS baseRevision required");
            assert_eq!(error.path, "baseRevision");
            assert!(error.message.contains("CAS commands require baseRevision"));
        }
        if command_type.targets_row() {
            let mut raw = envelope(command_type, payload, true);
            raw.as_object_mut().unwrap().remove("baseLogEpoch");
            let error = parse_command_envelope(raw).expect_err("row target needs baseLogEpoch");
            assert_eq!(error.path, "baseLogEpoch");
        }
    }
}

#[test]
fn invalid_payload_envelopes_are_rejected_with_explicit_paths() {
    // Unknown envelope keys are tolerated but malformed fields are not.
    let mut raw = envelope(CommandType::SendText, json!({ "text": 42 }), false);
    assert!(parse_command_envelope(raw.clone()).is_err());
    raw = envelope(CommandType::SendText, json!({ "text": "ok" }), false);
    raw.as_object_mut().unwrap().remove("type");
    assert_eq!(parse_command_envelope(raw).unwrap_err().path, "type");

    let mut raw = envelope(CommandType::SendText, json!({ "text": "ok" }), false);
    raw.as_object_mut().unwrap().remove("sessionId");
    assert_eq!(parse_command_envelope(raw).unwrap_err().path, "sessionId");

    let mut raw = envelope(CommandType::CreateSession, json!({}), false);
    raw.as_object_mut()
        .unwrap()
        .insert("baseRevision".into(), json!("zero"));
    assert_eq!(
        parse_command_envelope(raw).unwrap_err().path,
        "baseRevision"
    );

    // Missing workspaceId fails payload validation.
    let raw = envelope(CommandType::CreateSession, json!({}), false);
    assert!(parse_command_envelope(raw).is_err());

    // setAssistantFeedback must carry an explicit `feedback` key even when null-ish.
    let raw = envelope(
        CommandType::SetAssistantFeedback,
        json!({ "target": target() }),
        true,
    );
    assert!(parse_command_envelope(raw).is_err());

    // StopSubagent payload requires both identifiers.
    let raw = envelope(CommandType::StopSubagent, json!({ "taskId": "t" }), false);
    assert!(parse_command_envelope(raw).is_err());

    // Invalid opens: non-positive highspeed tps.
    let raw = envelope(
        CommandType::SetHighspeedMetrics,
        json!({
            "target": target(),
            "regularTps": 0.0,
            "outputTokens": 1,
            "durationMs": 1.0,
            "highspeedTps": 2.0,
            "savedDurationMs": 0.0
        }),
        true,
    );
    assert!(parse_command_envelope(raw).is_err());

    // Unknown command type.
    let raw = json!({
        "commandId": "c", "clientId": "cl", "sessionId": null, "issuedAt": 1,
        "type": "notACommand", "payload": {}
    });
    assert_eq!(parse_command_envelope(raw).unwrap_err().path, "type");
}

#[test]
fn hook_review_command_validation_requires_sha256_and_unique_items() {
    let mut payload = json!({
        "sessionId": "session-1",
        "taskId": "task-1",
        "runId": "run-1",
        "workspaceIdentity": "workspace-identity",
        "bundleDigest": "not-a-digest",
        "reviewFlowId": "flow-1",
        "generation": 1,
        "interactionId": "interaction-1",
        "decision": { "action": "trust_selected", "reviewItemIds": ["item-1"] }
    });
    assert!(parse_command_envelope(envelope(
        CommandType::RespondWorkspaceHookReview,
        payload.clone(),
        false
    ))
    .is_err());
    payload["bundleDigest"] = json!(sha('a'));
    payload["decision"]["reviewItemIds"] = json!([]);
    assert!(parse_command_envelope(envelope(
        CommandType::RespondWorkspaceHookReview,
        payload,
        false
    ))
    .is_err());

    let dup_direct = json!({
        "sessionId": "session-1",
        "workspaceIdentity": "workspace-identity",
        "bundleDigest": sha('a'),
        "hookDeclarationDigests": [sha('b'), sha('b')]
    });
    assert!(parse_command_envelope(envelope(
        CommandType::RevokeWorkspaceHookTrust,
        dup_direct,
        false
    ))
    .is_err());
}

#[test]
fn command_results_and_ack_serialize_camel_case() {
    let ack_json = json!({
        "commandId": "cmd-1",
        "status": "accepted",
        "reasonCode": "proto.example",
        "message": "ok",
        "revisionAtDecision": 3,
        "result": {
            "type": "editUserQuery",
            "disposition": "fork",
            "sessionId": "session-9",
            "replacementKind": "sendText",
            "reasonCode": "proto.ok",
            "preview": {
                "canApply": true,
                "ignoredFiles": [],
                "safeFiles": [],
                "unsafeFiles": []
            }
        }
    });
    let ack: witcode_v4::command::CommandAck = serde_json::from_value(ack_json.clone()).unwrap();
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    assert!(matches!(
        ack.result,
        Some(CommandResult::EditUserQuery { .. })
    ));
    ack.result.clone().unwrap().validate().unwrap();
    assert_eq!(serde_json::to_value(&ack).unwrap(), ack_json);

    let rejected = witcode_v4::command::CommandAck::rejected("cmd-2", "proto.staleRevision", 4);
    let value = serde_json::to_value(&rejected).unwrap();
    assert_eq!(value["status"], "rejected");
    assert_eq!(value["reasonCode"], "proto.staleRevision");
    assert!(value.get("message").is_none());

    let disposition = CommandResult::InputDisposition {
        delivery: witcode_v4::command::InputDelivery::Queue,
    };
    assert_eq!(
        serde_json::to_value(&disposition).unwrap(),
        json!({ "type": "inputDisposition", "delivery": "queue" })
    );

    let started = CommandResult::InputAccepted {
        delivery: witcode_v4::command::InputDelivery::StartNow,
        input_id: "input-1".into(),
        message_id: None,
    };
    assert_eq!(
        serde_json::to_value(&started).unwrap(),
        json!({ "type": "inputAccepted", "delivery": "startNow", "inputId": "input-1" })
    );
}

#[test]
fn hello_message_validation_and_profile_round_trip() {
    let hello = json!({
        "kind": "hello",
        "protocolVersion": 3,
        "connectionId": "connection-1",
        "clientMode": "desktop-continuous",
        "deliveryProfile": "continuous",
        "serverTime": 1_700_000_000_000i64,
        "capabilities": {
            "nativeDialogs": true,
            "localTerminal": true,
            "binaryFrames": true,
            "compression": "none"
        },
        "auth": {}
    });
    let parsed: HelloMessage = serde_json::from_value(hello.clone()).unwrap();
    parsed.validate().unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), hello);

    let mut invalid = hello.clone();
    invalid["deliveryProfile"] = json!("replayable");
    let parsed: HelloMessage = serde_json::from_value(invalid).unwrap();
    assert!(parsed.validate().is_err());

    let mut invalid = hello;
    invalid["protocolVersion"] = json!(2);
    let parsed: HelloMessage = serde_json::from_value(invalid).unwrap();
    assert!(parsed.validate().is_err());
}
