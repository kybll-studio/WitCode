mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use support::golden_data::INITIALIZE_FRAME;
use support::{decode_hex, encode_hex, Harness};
use witcode_rpc::{
    serialize_frame, BoxFuture, CancellationToken, CancellationTokenSource, ChannelServer,
    DecodeError, Error, EventListener, ServerChannel, Subscription, Value,
};

#[derive(Default)]
struct TestChannel {
    listeners: Arc<Mutex<HashMap<usize, EventListener>>>,
    listen_args: Arc<Mutex<Vec<Value>>>,
    cancel_tokens: Arc<Mutex<Vec<CancellationToken>>>,
    disposed_count: Arc<AtomicUsize>,
    next_listener_id: AtomicUsize,
}

impl TestChannel {
    fn new() -> Self {
        Self::default()
    }

    fn emit(&self, value: Value) {
        let listeners: Vec<EventListener> =
            self.listeners.lock().unwrap().values().cloned().collect();
        for listener in listeners {
            listener(value.clone());
        }
    }

    fn listener_count(&self) -> usize {
        self.listeners.lock().unwrap().len()
    }

    fn disposed_count(&self) -> usize {
        self.disposed_count.load(Ordering::SeqCst)
    }

    fn cancel_tokens(&self) -> Vec<CancellationToken> {
        self.cancel_tokens.lock().unwrap().clone()
    }

    fn listen_args(&self) -> Vec<Value> {
        self.listen_args.lock().unwrap().clone()
    }
}

impl ServerChannel<String> for TestChannel {
    fn call<'a>(
        &'a self,
        ctx: Arc<String>,
        command: &'a str,
        arg: Value,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        match command {
            "echo" => Box::pin(async move { Ok(arg) }),
            "context" => Box::pin(async move { Ok(Value::String((*ctx).clone())) }),
            "delay" => {
                let delay_ms = arg.as_i32().unwrap_or(0).max(0) as u64;
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    Ok(arg)
                })
            }
            "fail" => {
                let error = Error::named("TestError", "boom")
                    .with_code("E_TEST")
                    .with_status(500)
                    .with_details(Value::Array(vec![Value::Int(1), Value::Int(2)]));
                Box::pin(async move { Err(error) })
            }
            "throw_raw" => {
                Box::pin(async move { Err(Error::Thrown(Value::String("raw failure".to_owned()))) })
            }
            "cancel_me" => {
                self.cancel_tokens
                    .lock()
                    .unwrap()
                    .push(cancellation_token.clone());
                Box::pin(async move {
                    cancellation_token.cancelled().await;
                    Err(Error::named("CancelledHandler", "handler cancelled"))
                })
            }
            other => {
                let message = format!("Unknown method: {other}");
                Box::pin(async move { Err(Error::named("UnknownMethod", message)) })
            }
        }
    }

    fn listen(
        &self,
        _ctx: Arc<String>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "ticks" => {
                self.listen_args.lock().unwrap().push(arg);
                let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
                self.listeners.lock().unwrap().insert(id, listener);
                let listeners = Arc::clone(&self.listeners);
                let disposed = Arc::clone(&self.disposed_count);
                Ok(Subscription::new(move || {
                    listeners.lock().unwrap().remove(&id);
                    disposed.fetch_add(1, Ordering::SeqCst);
                }))
            }
            "bad" => Err(Error::named("ListenFailed", "cannot listen")
                .with_stack(vec!["ListenFailed: cannot listen".to_owned()])),
            other => Err(Error::named(
                "UnknownEvent",
                format!("Unknown event: {other}"),
            )),
        }
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn call_success_error_raw_error_and_unknown_entries() {
    let harness = Harness::new(Duration::from_millis(30)).await;
    assert_eq!(
        encode_hex(&harness.server_frames()[0]),
        INITIALIZE_FRAME,
        "server emits Initialize before any request"
    );
    harness
        .server
        .register_channel("test", Arc::new(TestChannel::new()));
    let channel = harness.client.get_channel("test");

    let arg = Value::Object(vec![
        ("text".to_owned(), Value::String("hello".to_owned())),
        ("count".to_owned(), Value::Int(3)),
        (
            "bytes".to_owned(),
            Value::Object(vec![("inner".to_owned(), Value::Buffer(vec![0, 255]))]),
        ),
        (
            "list".to_owned(),
            Value::Array(vec![Value::Int(1), Value::String("two".to_owned())]),
        ),
    ]);
    assert_eq!(channel.call("echo", arg.clone()).await.unwrap(), arg);
    assert_eq!(
        channel.call("context", Value::Undefined).await.unwrap(),
        Value::String("ctx".to_owned())
    );

    let error = channel.call("fail", Value::Undefined).await.unwrap_err();
    let rpc = error.as_rpc().expect("Rpc error");
    assert_eq!(rpc.name, "TestError");
    assert_eq!(rpc.message, "boom");
    assert_eq!(rpc.code, Some(Value::String("E_TEST".to_owned())));
    assert_eq!(rpc.status, Some(Value::Int(500)));
    assert_eq!(
        rpc.details,
        Some(Value::Array(vec![Value::Int(1), Value::Int(2)]))
    );

    assert_eq!(
        channel
            .call("throw_raw", Value::Undefined)
            .await
            .unwrap_err(),
        Error::Thrown(Value::String("raw failure".to_owned()))
    );

    let error = channel.call("nope", Value::Undefined).await.unwrap_err();
    let rpc = error.as_rpc().expect("Rpc error");
    assert_eq!(rpc.name, "UnknownMethod");
    assert_eq!(rpc.message, "Unknown method: nope");

    let started = Instant::now();
    let error = harness
        .client
        .get_channel("missing")
        .call("foo", Value::Undefined)
        .await
        .unwrap_err();
    let rpc = error.as_rpc().expect("unknown channel error");
    assert_eq!(rpc.name, "Unknown channel");
    assert_eq!(rpc.message, "Channel name 'missing' timed out after 30ms");
    assert!(started.elapsed() >= Duration::from_millis(25));
}

#[tokio::test]
async fn concurrent_calls_match_responses_by_request_id() {
    let harness = Harness::new(Duration::from_millis(50)).await;
    harness
        .server
        .register_channel("test", Arc::new(TestChannel::new()));

    let delays = [40_i32, 5, 25, 0, 15];
    let mut tasks = Vec::new();
    for delay in delays {
        let channel = harness.client.get_channel("test");
        tasks.push(tokio::spawn(async move {
            let result = channel.call("delay", Value::Int(delay)).await;
            (delay, result)
        }));
    }
    for task in tasks {
        let (delay, result) = task.await.unwrap();
        assert_eq!(result.unwrap(), Value::Int(delay));
    }
}

#[tokio::test]
async fn events_fire_multiple_times_and_dispose_stops_delivery() {
    let harness = Harness::new(Duration::from_millis(50)).await;
    let channel_impl = Arc::new(TestChannel::new());
    harness
        .server
        .register_channel("test", channel_impl.clone());
    let channel = harness.client.get_channel("test");

    let listen_arg = Value::Object(vec![("from".to_owned(), Value::Int(0))]);
    let mut subscription = channel.listen("ticks", listen_arg.clone()).await.unwrap();
    wait_until(
        || channel_impl.listener_count() == 1,
        "listener registration",
    )
    .await;
    assert_eq!(channel_impl.listen_args(), vec![listen_arg]);

    channel_impl.emit(Value::Object(vec![
        ("seq".to_owned(), Value::Int(1)),
        ("payload".to_owned(), Value::Buffer(vec![1, 2])),
    ]));
    assert_eq!(
        subscription.recv().await.unwrap(),
        Value::Object(vec![
            ("seq".to_owned(), Value::Int(1)),
            ("payload".to_owned(), Value::Buffer(vec![1, 2])),
        ])
    );

    channel_impl.emit(Value::Object(vec![
        ("seq".to_owned(), Value::Int(2)),
        ("done".to_owned(), Value::Bool(true)),
    ]));
    assert_eq!(
        subscription.recv().await.unwrap(),
        Value::Object(vec![
            ("seq".to_owned(), Value::Int(2)),
            ("done".to_owned(), Value::Bool(true)),
        ])
    );

    drop(subscription);
    wait_until(
        || channel_impl.disposed_count() == 1,
        "subscription disposal",
    )
    .await;
    assert_eq!(channel_impl.listener_count(), 0);

    let frames_before = harness.server_frames().len();
    channel_impl.emit(Value::Object(vec![("seq".to_owned(), Value::Int(3))]));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        harness.server_frames().len(),
        frames_before,
        "no EventFire frame should be emitted after dispose"
    );
}

#[tokio::test]
async fn event_listen_failure_ends_subscription_stream() {
    let harness = Harness::new(Duration::from_millis(50)).await;
    harness
        .server
        .register_channel("test", Arc::new(TestChannel::new()));
    let channel = harness.client.get_channel("test");

    let mut subscription = channel.listen("bad", Value::Undefined).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(1), subscription.recv())
        .await
        .expect("EventError should close the stream");
    assert_eq!(next, None);
}

#[tokio::test]
async fn promise_cancel_notifies_server_handler_and_rejects_client() {
    let harness = Harness::new(Duration::from_millis(500)).await;
    let channel_impl = Arc::new(TestChannel::new());
    harness
        .server
        .register_channel("test", channel_impl.clone());

    let source = CancellationTokenSource::new();
    let channel = harness.client.get_channel("test");
    let token = source.token();
    let call = tokio::spawn(async move {
        channel
            .call_with_cancel("cancel_me", Value::Undefined, token)
            .await
    });

    wait_until(|| channel_impl.cancel_tokens().len() == 1, "handler token").await;
    let server_token = channel_impl.cancel_tokens().remove(0);
    assert!(!server_token.is_cancellation_requested());

    source.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), call)
        .await
        .expect("call finishes after cancel")
        .unwrap();
    let error = result.unwrap_err();
    let rpc = error.as_rpc().expect("cancelled client error");
    assert_eq!(rpc.name, "Error");
    assert_eq!(rpc.message, "Cancelled");

    wait_until(
        || server_token.is_cancellation_requested(),
        "server cancellation token",
    )
    .await;
    server_token.cancelled().await;
}

#[tokio::test]
async fn pending_requests_flush_when_channel_registers() {
    let harness = Harness::new(Duration::from_millis(120)).await;
    let channel_impl = Arc::new(TestChannel::new());

    let call_channel = harness.client.get_channel("late-call");
    let call_task = tokio::spawn(async move {
        call_channel
            .call("echo", Value::String("pending".to_owned()))
            .await
    });
    let listen_channel = harness.client.get_channel("late-events");
    let listen_task = tokio::spawn(async move {
        listen_channel
            .listen(
                "ticks",
                Value::Object(vec![("from".to_owned(), Value::Int(7))]),
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    harness
        .server
        .register_channel("late-call", channel_impl.clone());
    harness
        .server
        .register_channel("late-events", channel_impl.clone());

    let call_result = tokio::time::timeout(Duration::from_secs(1), call_task)
        .await
        .expect("pending call flushed before timeout")
        .unwrap();
    assert_eq!(call_result.unwrap(), Value::String("pending".to_owned()));

    let mut subscription = tokio::time::timeout(Duration::from_secs(1), listen_task)
        .await
        .expect("pending listen flushed before timeout")
        .unwrap()
        .unwrap();
    wait_until(|| channel_impl.listener_count() == 1, "flushed listener").await;
    channel_impl.emit(Value::String("event".to_owned()));
    assert_eq!(
        subscription.recv().await.unwrap(),
        Value::String("event".to_owned())
    );
}

#[tokio::test]
async fn client_dispose_rejects_pending_calls_with_connection_closed() {
    let harness = Harness::new(Duration::from_millis(500)).await;
    let channel_impl = Arc::new(TestChannel::new());
    harness
        .server
        .register_channel("test", channel_impl.clone());

    let channel = harness.client.get_channel("test");
    let call_channel = channel.clone();
    let pending =
        tokio::spawn(async move { call_channel.call("cancel_me", Value::Undefined).await });
    wait_until(
        || channel_impl.cancel_tokens().len() == 1,
        "in-flight request",
    )
    .await;

    harness.client.dispose();
    let result = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("dispose rejects pending call")
        .unwrap();
    let error = result.unwrap_err();
    let rpc = error.as_rpc().expect("connection closed error");
    assert_eq!(rpc.name, "ConnectionClosed");
    assert_eq!(rpc.message, "ChannelClient disposed");

    let after = channel.call("echo", Value::Undefined).await.unwrap_err();
    assert_eq!(after.message(), "ChannelClient is disposed");
    harness.server.dispose();
}

#[tokio::test]
async fn server_dispose_cancels_active_requests_and_subscriptions() {
    let harness = Harness::new(Duration::from_millis(500)).await;
    let channel_impl = Arc::new(TestChannel::new());
    harness
        .server
        .register_channel("test", channel_impl.clone());

    let channel = harness.client.get_channel("test");
    let mut subscription = channel.listen("ticks", Value::Undefined).await.unwrap();
    wait_until(|| channel_impl.listener_count() == 1, "listener").await;

    let call_channel = channel.clone();
    let pending =
        tokio::spawn(async move { call_channel.call("cancel_me", Value::Undefined).await });
    wait_until(|| channel_impl.cancel_tokens().len() == 1, "handler token").await;
    let server_token = channel_impl.cancel_tokens().remove(0);

    harness.server.dispose();
    wait_until(
        || server_token.is_cancellation_requested(),
        "server dispose cancels request token",
    )
    .await;
    wait_until(
        || channel_impl.disposed_count() == 1,
        "server dispose disposes subscription",
    )
    .await;
    assert_eq!(channel_impl.listener_count(), 0);

    // Cancel the still-pending client side call; the server no longer responds.
    harness.client.dispose();
    let result = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("client dispose rejects call")
        .unwrap();
    assert!(result.is_err());
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(20), subscription.recv())
            .await
            .expect("client dispose closes event stream"),
        None
    );
}

#[tokio::test]
async fn large_payload_and_nested_binary_roundtrip_through_channels() {
    let harness = Harness::new(Duration::from_millis(100)).await;
    harness
        .server
        .register_channel("test", Arc::new(TestChannel::new()));
    let channel = harness.client.get_channel("test");

    let payload = Value::Object(vec![
        ("text".to_owned(), Value::String("a".repeat(60_000))),
        (
            "bytes".to_owned(),
            Value::Buffer((0..40_000).map(|index| (index % 251) as u8).collect()),
        ),
        (
            "nested".to_owned(),
            Value::Object(vec![(
                "items".to_owned(),
                Value::Array((0..1_500).map(|index| Value::Int(index - 750)).collect()),
            )]),
        ),
    ]);
    let echoed = tokio::time::timeout(
        Duration::from_secs(2),
        channel.call("echo", payload.clone()),
    )
    .await
    .expect("large call completes")
    .unwrap();
    assert_eq!(echoed, payload);

    let mixed = Value::Array(vec![
        Value::Buffer(vec![1, 2, 3]),
        Value::VSBuffer(vec![4, 5]),
        Value::Object(vec![("blob".to_owned(), Value::Buffer(vec![6, 7]))]),
        Value::Undefined,
    ]);
    let echoed = channel.call("echo", mixed.clone()).await.unwrap();
    assert_eq!(echoed, mixed);
}

#[tokio::test]
async fn malformed_frames_are_rejected_and_non_request_frames_ignored() {
    let frames = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let recorded = Arc::clone(&frames);
    let sink: witcode_rpc::FrameSink = Arc::new(move |frame| {
        recorded.lock().unwrap().push(frame);
    });
    let server = ChannelServer::<String>::new(sink, "ctx".to_owned());

    assert_eq!(server.handle_message(&[]), Err(DecodeError::UnexpectedEof));
    assert!(matches!(
        server.handle_message(&[0]),
        Err(DecodeError::InvalidHeader(_))
    ));
    assert!(matches!(
        server.handle_message(&[1, 1, b'x']),
        Err(DecodeError::InvalidHeader(_))
    ));
    let missing_fields = serialize_frame(&[Value::Int(100), Value::Int(1)], &Value::Undefined);
    assert!(matches!(
        server.handle_message(&missing_fields),
        Err(DecodeError::InvalidHeader(_))
    ));

    // Response-type frames (e.g. from a reverse ChannelClient) are ignored.
    let response_frame = serialize_frame(
        &[Value::Int(201), Value::Int(0)],
        &Value::String("ignored".to_owned()),
    );
    server.handle_message(&decode_hex("00")).unwrap_err();
    assert_eq!(server.handle_message(&response_frame), Ok(()));

    server.dispose();
    let init_frame = serialize_frame(&[Value::Int(200)], &Value::Undefined);
    assert_eq!(server.handle_message(&init_frame), Ok(()));
    assert_eq!(
        frames.lock().unwrap().len(),
        1,
        "only constructor Initialize"
    );
}
