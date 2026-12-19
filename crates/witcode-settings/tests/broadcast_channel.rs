mod support;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use witcode_rpc::{ServerChannel, Value};
use witcode_settings::channels::register_broadcast_channel;
use witcode_settings::{BroadcastService, BroadcastServiceOptions};

fn broadcast_service(clock: Arc<AtomicI64>) -> Arc<BroadcastService> {
    Arc::new(BroadcastService::new(
        BroadcastServiceOptions::new().with_now_ms(Arc::new(move || clock.load(Ordering::SeqCst))),
    ))
}

#[tokio::test]
async fn broadcast_send_listens_locally_and_unknowns_are_errors() {
    let clock = Arc::new(AtomicI64::new(10_000));
    let service = broadcast_service(Arc::clone(&clock));
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_broadcast_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("broadcast");

    let mut subscription = channel
        .listen("onMessage", args(vec![]))
        .await
        .expect("onMessage listen");

    // send validates broadcastMessageSchema (trimmed non-empty channel, optional int sourceWindowId).
    let sent = channel
        .call(
            "send",
            args(vec![json!({ "channel": "  state:theme  ", "payload": { "theme": "dark" }, "sourceWindowId": 7, "extra": true })]),
        )
        .await
        .unwrap();
    assert!(matches!(sent, Value::Undefined));

    let event = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("event timeout")
        .expect("event value");
    let event = to_json(&event);
    assert_eq!(
        event,
        json!({ "channel": "state:theme", "payload": { "theme": "dark" }, "sourceWindowId": 7 })
    );

    // Missing payload becomes null; unknown fields are stripped.
    channel
        .call(
            "send",
            args(vec![json!({ "channel": "state:locale", "other": 1 })]),
        )
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("event timeout")
        .expect("event value");
    assert_eq!(
        to_json(&event),
        json!({ "channel": "state:locale", "payload": null })
    );

    // Invalid messages are rejected before emitting anything.
    for invalid in [
        json!({ "channel": "   ", "payload": 1 }),
        json!({ "channel": 42, "payload": 1 }),
        json!({ "payload": 1 }),
        json!({ "channel": "c", "payload": 1, "sourceWindowId": 1.5 }),
        json!({ "channel": "c", "payload": 1, "sourceWindowId": "7" }),
        json!("not-an-object"),
        json!(null),
    ] {
        let error = channel
            .call("send", args(vec![invalid.clone()]))
            .await
            .unwrap_err();
        assert!(
            error.message().starts_with("Invalid broadcast message"),
            "invalid message {invalid}: {}",
            error.message()
        );
    }
    // Nothing was emitted for the invalid messages.
    assert!(
        tokio::time::timeout(Duration::from_millis(80), subscription.recv())
            .await
            .is_err(),
        "no event should be delivered for invalid sends"
    );
    // Missing argument error.
    let error = channel.call("send", args(vec![])).await.unwrap_err();
    assert_eq!(error.message(), "Missing argument: message");

    // Unknown method / event.
    let error = channel.call("nope", args(vec![])).await.unwrap_err();
    assert_eq!(error.message(), "Method not found: nope");
    {
        let direct = witcode_settings::channels::BroadcastChannel::new(Arc::clone(&service));
        let error = match ServerChannel::<String>::listen(
            &direct,
            Arc::new("ctx".to_string()),
            "onUnknown",
            Value::Undefined,
            Arc::new(|_| {}),
        ) {
            Ok(_) => panic!("unknown event must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.message(), "Event not found: onUnknown");
    }

    // Multiple subscribers each receive events; disposing one leaves the other active.
    let mut second = channel.listen("onMessage", args(vec![])).await.unwrap();
    channel
        .call(
            "send",
            args(vec![json!({ "channel": "multi", "payload": [] })]),
        )
        .await
        .unwrap();
    let first_event = to_json(
        &tokio::time::timeout(Duration::from_secs(2), subscription.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    let second_event = to_json(
        &tokio::time::timeout(Duration::from_secs(2), second.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(first_event, json!({ "channel": "multi", "payload": [] }));
    assert_eq!(second_event, first_event);
    subscription.dispose();
    channel
        .call(
            "send",
            args(vec![json!({ "channel": "after-dispose", "payload": 1 })]),
        )
        .await
        .unwrap();
    let second_event = to_json(
        &tokio::time::timeout(Duration::from_secs(2), second.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(second_event["channel"], "after-dispose");
}

#[tokio::test]
async fn broadcast_claims_follow_local_reservation_semantics() {
    let clock = Arc::new(AtomicI64::new(1_000));
    let service = broadcast_service(Arc::clone(&clock));
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_broadcast_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("broadcast");

    // Empty key -> unavailable.
    let result = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("   ")]))
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "status": "unavailable" }));

    // Acquire reservation.
    let acquired = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("  state:migration  ")]))
            .await
            .unwrap(),
    );
    assert_eq!(acquired["status"], "acquired");
    let lease = acquired["lease"].clone();
    assert_eq!(lease["key"], "state:migration");
    let token = lease["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("local-"));
    assert!(uuid::Uuid::parse_str(&token["local-".len()..]).is_ok());

    // Busy while reserved: retryAfterMs = clamp(expiresAt - now, 0, 250).
    let busy = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(busy, json!({ "status": "busy", "retryAfterMs": 250 }));
    clock.store(1_000 + 4_900, Ordering::SeqCst);
    let busy = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(busy, json!({ "status": "busy", "retryAfterMs": 100 }));

    // tryClaim on a reserved key -> false.
    assert_eq!(
        channel
            .call("tryClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );

    // Wrong token cannot commit or release.
    let wrong = json!({ "key": "state:migration", "token": "local-wrong" });
    channel
        .call("commitClaim", args(vec![wrong.clone()]))
        .await
        .unwrap();
    channel
        .call("releaseClaim", args(vec![wrong]))
        .await
        .unwrap();
    let busy = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(busy["status"], "busy");

    // Reservation expires after 5000ms TTL -> pruned, new acquire succeeds.
    clock.store(1_000 + 5_000, Ordering::SeqCst);
    let reacquired = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(reacquired["status"], "acquired");
    let lease2 = reacquired["lease"].clone();
    let lease2_token = lease2["token"].as_str().unwrap().to_string();
    assert_ne!(lease2_token, token);
    // The stale lease from the expired reservation cannot release the new one.
    channel
        .call("releaseClaim", args(vec![lease.clone()]))
        .await
        .unwrap();
    let busy = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(busy["status"], "busy");

    // Commit with matching lease -> permanent committed claim.
    channel
        .call("commitClaim", args(vec![lease2.clone()]))
        .await
        .unwrap();
    let committed = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(committed, json!({ "status": "committed" }));
    assert_eq!(
        channel
            .call("tryClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );
    // Committed claims survive TTL and cannot be released.
    clock.store(1_000_000, Ordering::SeqCst);
    channel
        .call("releaseClaim", args(vec![lease2]))
        .await
        .unwrap();
    let committed = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("state:migration")]))
            .await
            .unwrap(),
    );
    assert_eq!(committed, json!({ "status": "committed" }));

    // tryClaim on a fresh key acquires + commits atomically; second attempt is false.
    assert_eq!(
        channel
            .call("tryClaim", args(vec![json!("once")]))
            .await
            .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        channel
            .call("tryClaim", args(vec![json!("once")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );
    let committed = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("once")]))
            .await
            .unwrap(),
    );
    assert_eq!(committed, json!({ "status": "committed" }));

    // Release with the matching token frees a reservation.
    let acquired = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("releasable")]))
            .await
            .unwrap(),
    );
    let lease = acquired["lease"].clone();
    channel
        .call("releaseClaim", args(vec![lease]))
        .await
        .unwrap();
    let again = to_json(
        &channel
            .call("acquireClaim", args(vec![json!("releasable")]))
            .await
            .unwrap(),
    );
    assert_eq!(again["status"], "acquired");

    // Missing lease argument is structured.
    let error = channel.call("commitClaim", args(vec![])).await.unwrap_err();
    assert_eq!(error.message(), "Missing argument: lease");
    let error = channel
        .call("commitClaim", args(vec![json!({ "key": "k" })]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "lease.token must be a string");

    // Max local claims pruning: acquiring 1100 keys keeps the table bounded and
    // the newest key still acquires.
    for index in 0..1_100 {
        let result = service.acquire_claim(&format!("bulk-{index}"));
        assert!(matches!(
            result,
            witcode_settings::broadcast::BroadcastClaimAcquireResult::Acquired { .. }
        ));
    }
    let newest = service.acquire_claim("bulk-1099");
    assert!(!matches!(
        newest,
        witcode_settings::broadcast::BroadcastClaimAcquireResult::Acquired { .. }
    ));
    let _: Json = Json::Null;
}
