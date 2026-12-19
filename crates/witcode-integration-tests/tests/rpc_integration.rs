//! RPC integration: an in-process `ChannelClient` <-> `ChannelServer` pair
//! wired through async frame queues, exercising a test channel registered
//! under the shared `witcode-shared` service channel name `witcode-agent`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelClient, ChannelServer, Error, EventListener, FrameSink,
    ServerChannel, Subscription, Value,
};
use witcode_shared::channels::{service_channels, SERVICE_CHANNELS};

type TestServer = ChannelServer<String>;

struct Harness {
    client: ChannelClient,
    server: TestServer,
    client_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    server_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Harness {
    async fn new(timeout: Duration) -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let client_frames = Arc::new(Mutex::new(Vec::new()));
        let server_frames = Arc::new(Mutex::new(Vec::new()));

        let recorded_client_frames = Arc::clone(&client_frames);
        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            recorded_client_frames.lock().unwrap().push(frame.clone());
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let recorded_server_frames = Arc::clone(&server_frames);
        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            recorded_server_frames.lock().unwrap().push(frame.clone());
            let _ = server_to_client_tx.send(frame);
        });
        let server = ChannelServer::<String>::with_options(
            server_sink,
            "rpc-context".to_owned(),
            timeout,
            false,
        );

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                server_for_pump
                    .handle_message(&frame)
                    .expect("server decodes client frame");
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                client_for_pump
                    .handle_message(&frame)
                    .expect("client decodes server frame");
            }
        });

        client
            .wait_initialized()
            .await
            .expect("client receives Initialize");

        Self {
            client,
            server,
            client_frames,
            server_frames,
            tasks: vec![server_pump, client_pump],
        }
    }

    fn client_frames(&self) -> Vec<Vec<u8>> {
        self.client_frames.lock().unwrap().clone()
    }

    fn server_frames(&self) -> Vec<Vec<u8>> {
        self.server_frames.lock().unwrap().clone()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[derive(Default)]
struct IntegrationChannel {
    listeners: Arc<Mutex<HashMap<usize, EventListener>>>,
    listen_args: Arc<Mutex<Vec<Value>>>,
    next_listener_id: AtomicUsize,
    calls: AtomicUsize,
}

impl IntegrationChannel {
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

    fn listen_args(&self) -> Vec<Value> {
        self.listen_args.lock().unwrap().clone()
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ServerChannel<String> for IntegrationChannel {
    fn call<'a>(
        &'a self,
        ctx: Arc<String>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match command {
            "echo" => Box::pin(async move { Ok(arg) }),
            "context" => Box::pin(async move { Ok(Value::string((*ctx).clone())) }),
            "fail" => {
                let error = Error::named("IntegrationRpcError", "rpc boom")
                    .with_code("E_INTEGRATION")
                    .with_status(400)
                    .with_details(Value::array([Value::int(1), Value::string("two")]));
                Box::pin(async move { Err(error) })
            }
            other => {
                let message = format!("Unknown command: {other}");
                Box::pin(async move { Err(Error::named("UnknownCommand", message)) })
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
            "state_changed" => {
                self.listen_args.lock().unwrap().push(arg);
                let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
                self.listeners.lock().unwrap().insert(id, listener);
                let listeners = Arc::clone(&self.listeners);
                Ok(Subscription::new(move || {
                    listeners.lock().unwrap().remove(&id);
                }))
            }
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
async fn service_channel_constant_roundtrips_nested_values_through_channel_rpc() {
    assert_eq!(service_channels::WITCODE_AGENT, "witcode-agent");
    assert!(
        SERVICE_CHANNELS
            .iter()
            .any(|(key, name)| *key == "WitCodeAgent" && *name == service_channels::WITCODE_AGENT),
        "shared SERVICE_CHANNELS must expose WitCodeAgent = witcode-agent"
    );

    let harness = Harness::new(Duration::from_millis(50)).await;
    let channel_impl = Arc::new(IntegrationChannel::new());
    harness
        .server
        .register_channel(service_channels::WITCODE_AGENT, channel_impl.clone());
    let channel = harness.client.get_channel(service_channels::WITCODE_AGENT);

    let payload = Value::object([
        ("sessionId", Value::string("ses-rpc-1")),
        ("turnNumber", Value::int(3)),
        ("streaming", Value::Bool(true)),
        ("finished", Value::Null),
        ("ratio", Value::Float(0.5)),
        (
            "nested",
            Value::array([
                Value::object([
                    ("toolCallId", Value::string("call_1")),
                    (
                        "input",
                        Value::object([("path", Value::string("a.txt")), ("lines", Value::int(2))]),
                    ),
                ]),
                Value::string("plain"),
                Value::int(-7),
            ]),
        ),
        ("binary", Value::Buffer(vec![0, 1, 255])),
    ]);
    let echoed = tokio::time::timeout(
        Duration::from_secs(2),
        channel.call("echo", payload.clone()),
    )
    .await
    .expect("echo call timeout")
    .expect("echo call succeeds");
    assert_eq!(echoed, payload);

    let undefined = tokio::time::timeout(
        Duration::from_secs(2),
        channel.call("echo", Value::Undefined),
    )
    .await
    .expect("undefined call timeout")
    .expect("undefined echo succeeds");
    assert_eq!(undefined, Value::Undefined);

    let context =
        tokio::time::timeout(Duration::from_secs(2), channel.call("context", Value::Null))
            .await
            .expect("context call timeout")
            .expect("context call succeeds");
    assert_eq!(context, Value::string("rpc-context"));
    assert_eq!(channel_impl.call_count(), 3);

    let client_frames = harness.client_frames();
    let server_frames = harness.server_frames();
    assert!(
        client_frames.len() >= 3,
        "expected client frames for 3 calls, got {}",
        client_frames.len()
    );
    assert!(
        server_frames.len() >= 4,
        "expected Initialize + 3 responses, got {}",
        server_frames.len()
    );
    assert!(client_frames.iter().all(|frame| !frame.is_empty()));
    assert!(server_frames.iter().all(|frame| !frame.is_empty()));
}

#[tokio::test]
async fn channel_call_errors_and_event_subscriptions_roundtrip() {
    let harness = Harness::new(Duration::from_millis(50)).await;
    let channel_impl = Arc::new(IntegrationChannel::new());
    harness
        .server
        .register_channel(service_channels::WITCODE_AGENT, channel_impl.clone());
    let channel = harness.client.get_channel(service_channels::WITCODE_AGENT);

    let error = tokio::time::timeout(Duration::from_secs(2), channel.call("fail", Value::Null))
        .await
        .expect("fail call timeout")
        .expect_err("fail command must return an error");
    let rpc = error.as_rpc().expect("structured RPC error");
    assert_eq!(rpc.name, "IntegrationRpcError");
    assert_eq!(rpc.message, "rpc boom");
    assert_eq!(rpc.code, Some(Value::string("E_INTEGRATION")));
    assert_eq!(rpc.status, Some(Value::int(400)));
    assert_eq!(
        rpc.details,
        Some(Value::array([Value::int(1), Value::string("two")]))
    );

    let unknown = tokio::time::timeout(
        Duration::from_secs(2),
        channel.call("does_not_exist", Value::Undefined),
    )
    .await
    .expect("unknown command timeout")
    .expect_err("unknown command must return an error");
    let rpc = unknown.as_rpc().expect("structured RPC error");
    assert_eq!(rpc.name, "UnknownCommand");
    assert_eq!(rpc.message, "Unknown command: does_not_exist");

    let listen_arg = Value::object([("fromSeq", Value::int(0))]);
    let mut subscription = tokio::time::timeout(
        Duration::from_secs(2),
        channel.listen("state_changed", listen_arg.clone()),
    )
    .await
    .expect("listen timeout")
    .expect("listen registered");
    wait_until(
        || channel_impl.listener_count() == 1,
        "listener registration",
    )
    .await;
    assert_eq!(channel_impl.listen_args(), vec![listen_arg]);

    let first_event = Value::object([
        ("seq", Value::int(1)),
        ("type", Value::string("tool_call_result")),
    ]);
    channel_impl.emit(first_event.clone());
    let received = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("event timeout")
        .expect("event frame");
    assert_eq!(received, first_event);

    let second_event = Value::object([
        ("seq", Value::int(2)),
        ("type", Value::string("turn_complete")),
    ]);
    channel_impl.emit(second_event.clone());
    let received = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("event timeout")
        .expect("event frame");
    assert_eq!(received, second_event);

    subscription.dispose();
    wait_until(|| channel_impl.listener_count() == 0, "listener disposal").await;
    channel_impl.emit(Value::Null);
    assert_eq!(channel_impl.listener_count(), 0);

    let client_frames = harness.client_frames();
    assert!(
        client_frames.len() >= 4,
        "expected fail + unknown + listen + dispose client frames, got {}",
        client_frames.len()
    );
}
