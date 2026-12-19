mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::golden_data::*;
use support::{decode_hex, encode_hex};
use tokio::sync::mpsc;
use witcode_rpc::{
    BoxFuture, CancellationToken, CancellationTokenSource, ChannelClient, ChannelServer, Error,
    EventListener, FrameSink, RpcError, ServerChannel, Subscription, Value,
};

struct CallSuccessChannel {
    received: Arc<Mutex<Option<Value>>>,
}

impl ServerChannel<String> for CallSuccessChannel {
    fn call<'a>(
        &'a self,
        ctx: Arc<String>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let received = Arc::clone(&self.received);
        let command = command.to_owned();
        let note = arg.get("note").cloned().unwrap_or(Value::Undefined);
        let arg_bytes = arg.get("bytes").cloned().unwrap_or(Value::Undefined);
        *received.lock().unwrap() = Some(arg);
        let context_ok = *ctx == "ctx";
        Box::pin(async move {
            if command != "echo" || !context_ok {
                return Err(Error::named("Unexpected", "unexpected command or context"));
            }
            Ok(Value::Object(vec![
                ("ok".to_owned(), Value::Bool(true)),
                ("n".to_owned(), Value::Int(42)),
                ("bytes".to_owned(), Value::Buffer(vec![1, 2, 255])),
                ("note".to_owned(), note),
                ("argBytes".to_owned(), arg_bytes),
            ]))
        })
    }

    fn listen(
        &self,
        _ctx: Arc<String>,
        _event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Ok(Subscription::empty())
    }
}

struct ErrorChannel {
    error: Error,
}

impl ServerChannel<String> for ErrorChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<String>,
        _command: &'a str,
        _arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let error = self.error.clone();
        Box::pin(async move { Err(error) })
    }

    fn listen(
        &self,
        _ctx: Arc<String>,
        _event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Ok(Subscription::empty())
    }
}

struct EventChannel {
    listener: Arc<Mutex<Option<EventListener>>>,
    disposed: Arc<AtomicBool>,
}

impl ServerChannel<String> for EventChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<String>,
        _command: &'a str,
        _arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async { Ok(Value::Undefined) })
    }

    fn listen(
        &self,
        _ctx: Arc<String>,
        _event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let slot = Arc::clone(&self.listener);
        let disposed = Arc::clone(&self.disposed);
        *slot.lock().unwrap() = Some(listener);
        Ok(Subscription::new(move || {
            disposed.store(true, Ordering::SeqCst);
            *slot.lock().unwrap() = None;
        }))
    }
}

struct PendingChannel {
    token: Arc<Mutex<Option<CancellationToken>>>,
}

impl ServerChannel<String> for PendingChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<String>,
        _command: &'a str,
        _arg: Value,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        *self.token.lock().unwrap() = Some(cancellation_token);
        Box::pin(std::future::pending::<Result<Value, Error>>())
    }

    fn listen(
        &self,
        _ctx: Arc<String>,
        _event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Ok(Subscription::empty())
    }
}

struct RawServer {
    server: ChannelServer<String>,
    frames: mpsc::UnboundedReceiver<Vec<u8>>,
}

fn raw_server(timeout: Duration) -> RawServer {
    let (sender, frames) = mpsc::unbounded_channel();
    let sink: FrameSink = Arc::new(move |frame| {
        let _ = sender.send(frame);
    });
    let server = ChannelServer::<String>::with_options(sink, "ctx".to_owned(), timeout, false);
    RawServer { server, frames }
}

async fn next_frame(frames: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .expect("timed out waiting for frame")
        .expect("frame channel closed")
}

#[test]
fn initialize_frame_is_emitted_on_construction_or_ready() {
    let RawServer {
        server: _server,
        mut frames,
    } = raw_server(Duration::from_millis(5));
    assert_eq!(encode_hex(&frames.try_recv().unwrap()), INITIALIZE_FRAME);

    let (sender, mut frames) = mpsc::unbounded_channel();
    let sink: FrameSink = Arc::new(move |frame| {
        let _ = sender.send(frame);
    });
    let server = ChannelServer::<String>::with_options(
        sink,
        "ctx".to_owned(),
        Duration::from_millis(5),
        true,
    );
    assert!(frames.try_recv().is_err());
    server.ready();
    assert_eq!(encode_hex(&frames.try_recv().unwrap()), INITIALIZE_FRAME);
}

#[tokio::test]
async fn server_accepts_upstream_client_frame_and_matches_response_bytes() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    assert_eq!(encode_hex(&frames.try_recv().unwrap()), INITIALIZE_FRAME);

    let received = Arc::new(Mutex::new(None));
    server.register_channel(
        "test",
        Arc::new(CallSuccessChannel {
            received: Arc::clone(&received),
        }),
    );
    server
        .handle_message(&decode_hex(CALL_SUCCESS_REQUEST))
        .unwrap();
    let response = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&response), CALL_SUCCESS_RESPONSE);

    let arg = received.lock().unwrap().clone().unwrap();
    assert_eq!(
        arg,
        Value::Object(vec![
            ("note".to_owned(), Value::String("hello".to_owned())),
            ("bytes".to_owned(), Value::Buffer(vec![9, 8, 7])),
        ])
    );
}

#[tokio::test]
async fn server_encodes_promise_error_fields_byte_identically() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    let _init = frames.try_recv().unwrap();

    let error = Error::named("CustomError", "boom")
        .with_stack(vec![
            "CustomError: boom".to_owned(),
            "    at handler (test.ts:1:1)".to_owned(),
            "    at second (test.ts:2:2)".to_owned(),
        ])
        .with_code("E_CODE")
        .with_kind("kind-x")
        .with_status(418)
        .with_retry_after_ms(1500)
        .with_data(Value::Object(vec![
            ("nested".to_owned(), Value::Int(1)),
            ("bin".to_owned(), Value::Buffer(vec![5, 6])),
        ]))
        .with_detail("detail-x")
        .with_details(Value::Array(vec![Value::Int(1), Value::Int(2)]))
        .with_task_id("task-1")
        .with_trace_id("trace-1")
        .with_retryable(false)
        .with_profile_id("profile-1");

    server.register_channel("test", Arc::new(ErrorChannel { error }));
    server
        .handle_message(&decode_hex(PROMISE_ERROR_REQUEST))
        .unwrap();
    let response = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&response), PROMISE_ERROR_RESPONSE);
}

#[tokio::test]
async fn server_encodes_promise_error_object_byte_identically() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    let _init = frames.try_recv().unwrap();

    server.register_channel(
        "test",
        Arc::new(ErrorChannel {
            error: Error::Thrown(Value::Object(vec![
                ("reason".to_owned(), Value::String("plain".to_owned())),
                ("code".to_owned(), Value::Int(7)),
                ("bytes".to_owned(), Value::Buffer(vec![4, 5])),
            ])),
        }),
    );
    server
        .handle_message(&decode_hex(PROMISE_ERROR_OBJ_REQUEST))
        .unwrap();
    let response = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&response), PROMISE_ERROR_OBJ_RESPONSE);
}

#[tokio::test]
async fn server_event_frames_match_reference_bytes_and_dispose_unsubscribes() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    let _init = frames.try_recv().unwrap();

    let listener_slot = Arc::new(Mutex::new(None));
    let disposed = Arc::new(AtomicBool::new(false));
    server.register_channel(
        "test",
        Arc::new(EventChannel {
            listener: Arc::clone(&listener_slot),
            disposed: Arc::clone(&disposed),
        }),
    );

    server
        .handle_message(&decode_hex(EVENT_LISTEN_REQUEST))
        .unwrap();
    let listener = listener_slot
        .lock()
        .unwrap()
        .clone()
        .expect("listener stored");
    listener(Value::Object(vec![
        ("seq".to_owned(), Value::Int(1)),
        ("payload".to_owned(), Value::Buffer(vec![1, 2])),
    ]));
    listener(Value::Object(vec![
        ("seq".to_owned(), Value::Int(2)),
        ("done".to_owned(), Value::Bool(true)),
    ]));

    let first = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&first), EVENT_FIRE_RESPONSE_1);
    let second = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&second), EVENT_FIRE_RESPONSE_2);

    assert!(!disposed.load(Ordering::SeqCst));
    server
        .handle_message(&decode_hex(EVENT_DISPOSE_REQUEST))
        .unwrap();
    assert!(disposed.load(Ordering::SeqCst));
    assert!(listener_slot.lock().unwrap().is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), frames.recv())
            .await
            .is_err(),
        "no frame should be emitted after EventDispose"
    );
}

#[tokio::test]
async fn server_encodes_event_error_byte_identically() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    let _init = frames.try_recv().unwrap();

    struct ListenErrorChannel;
    impl ServerChannel<String> for ListenErrorChannel {
        fn call<'a>(
            &'a self,
            _ctx: Arc<String>,
            _command: &'a str,
            _arg: Value,
            _cancellation_token: CancellationToken,
        ) -> BoxFuture<'a, Result<Value, Error>> {
            Box::pin(async { Ok(Value::Undefined) })
        }

        fn listen(
            &self,
            _ctx: Arc<String>,
            _event: &str,
            _arg: Value,
            _listener: EventListener,
        ) -> Result<Subscription, Error> {
            Err(Error::named("SubscribeError", "denied").with_stack(vec![
                "SubscribeError: denied".to_owned(),
                "    at listen (test.ts:3:3)".to_owned(),
            ]))
        }
    }

    server.register_channel("test", Arc::new(ListenErrorChannel));
    server
        .handle_message(&decode_hex(EVENT_ERROR_REQUEST))
        .unwrap();
    let response = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&response), EVENT_ERROR_RESPONSE);
}

#[tokio::test]
async fn server_unknown_channel_timeout_matches_reference_bytes() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    let _init = frames.try_recv().unwrap();

    server
        .handle_message(&decode_hex(UNKNOWN_CHANNEL_REQUEST))
        .unwrap();
    let response = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&response), UNKNOWN_CHANNEL_RESPONSE);
}

#[tokio::test]
async fn server_promise_cancel_cancels_handler_token() {
    let RawServer { server, mut frames } = raw_server(Duration::from_millis(5));
    let _init = frames.try_recv().unwrap();

    let token_slot = Arc::new(Mutex::new(None));
    server.register_channel(
        "test",
        Arc::new(PendingChannel {
            token: Arc::clone(&token_slot),
        }),
    );
    server
        .handle_message(&decode_hex(PROMISE_CANCEL_REQUEST))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let token = loop {
        if let Some(token) = token_slot.lock().unwrap().clone() {
            break token;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "handler token was not created"
        );
        tokio::task::yield_now().await;
    };
    assert!(!token.is_cancellation_requested());

    server
        .handle_message(&decode_hex(PROMISE_CANCEL_FRAME))
        .unwrap();
    assert!(token.is_cancellation_requested());
    token.cancelled().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(30), frames.recv())
            .await
            .is_err(),
        "pending handler should not emit a frame"
    );
    server.dispose();
}

fn initialized_client() -> (ChannelClient, mpsc::UnboundedReceiver<Vec<u8>>) {
    let (sender, frames) = mpsc::unbounded_channel::<Vec<u8>>();
    let sink: FrameSink = Arc::new(move |frame| {
        let _ = sender.send(frame);
    });
    let client = ChannelClient::new(sink);
    client
        .handle_message(&decode_hex(INITIALIZE_FRAME))
        .unwrap();
    assert!(client.is_initialized());
    (client, frames)
}

#[tokio::test]
async fn client_call_success_matches_reference_frames() {
    let (client, mut frames) = initialized_client();
    let channel = client.get_channel("test");
    let call = channel.call(
        "echo",
        Value::Object(vec![
            ("note".to_owned(), Value::String("hello".to_owned())),
            ("bytes".to_owned(), Value::Buffer(vec![9, 8, 7])),
        ]),
    );
    let driver = async {
        let request = next_frame(&mut frames).await;
        client
            .handle_message(&decode_hex(CALL_SUCCESS_RESPONSE))
            .unwrap();
        request
    };
    let (result, request) = tokio::join!(call, driver);
    assert_eq!(encode_hex(&request), CALL_SUCCESS_REQUEST);
    assert_eq!(
        result.unwrap(),
        Value::Object(vec![
            ("ok".to_owned(), Value::Bool(true)),
            ("n".to_owned(), Value::Int(42)),
            ("bytes".to_owned(), Value::Buffer(vec![1, 2, 255])),
            ("note".to_owned(), Value::String("hello".to_owned())),
            ("argBytes".to_owned(), Value::Buffer(vec![9, 8, 7])),
        ])
    );
}

#[tokio::test]
async fn client_promise_error_matches_reference_frames() {
    let (client, mut frames) = initialized_client();
    let channel = client.get_channel("test");
    let call = channel.call("fail", Value::Undefined);
    let driver = async {
        let request = next_frame(&mut frames).await;
        client
            .handle_message(&decode_hex(PROMISE_ERROR_RESPONSE))
            .unwrap();
        request
    };
    let (result, request) = tokio::join!(call, driver);
    assert_eq!(encode_hex(&request), PROMISE_ERROR_REQUEST);
    let error = result.unwrap_err();
    let rpc = error
        .as_rpc()
        .expect("PromiseError must decode to RpcError");
    assert_eq!(
        rpc,
        &RpcError::named("CustomError", "boom")
            .with_stack(vec![
                "CustomError: boom".to_owned(),
                "    at handler (test.ts:1:1)".to_owned(),
                "    at second (test.ts:2:2)".to_owned(),
            ])
            .with_code("E_CODE")
            .with_kind("kind-x")
            .with_status(418)
            .with_retry_after_ms(1500)
            .with_data(Value::Object(vec![
                ("nested".to_owned(), Value::Int(1)),
                ("bin".to_owned(), Value::Buffer(vec![5, 6])),
            ]))
            .with_detail("detail-x")
            .with_details(Value::Array(vec![Value::Int(1), Value::Int(2)]))
            .with_task_id("task-1")
            .with_trace_id("trace-1")
            .with_retryable(false)
            .with_profile_id("profile-1")
    );
}

#[tokio::test]
async fn client_promise_error_object_matches_reference_frames() {
    let (client, mut frames) = initialized_client();
    let channel = client.get_channel("test");
    let call = channel.call("raw", Value::Undefined);
    let driver = async {
        let request = next_frame(&mut frames).await;
        client
            .handle_message(&decode_hex(PROMISE_ERROR_OBJ_RESPONSE))
            .unwrap();
        request
    };
    let (result, request) = tokio::join!(call, driver);
    assert_eq!(encode_hex(&request), PROMISE_ERROR_OBJ_REQUEST);
    assert_eq!(
        result.unwrap_err(),
        Error::Thrown(Value::Object(vec![
            ("reason".to_owned(), Value::String("plain".to_owned())),
            ("code".to_owned(), Value::Int(7)),
            ("bytes".to_owned(), Value::Buffer(vec![4, 5])),
        ]))
    );
}

#[tokio::test]
async fn client_events_match_reference_frames() {
    let (client, mut frames) = initialized_client();
    let channel = client.get_channel("test");
    let mut subscription = channel
        .listen(
            "ticks",
            Value::Object(vec![("from".to_owned(), Value::Int(0))]),
        )
        .await
        .unwrap();
    let request = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&request), EVENT_LISTEN_REQUEST);

    client
        .handle_message(&decode_hex(EVENT_FIRE_RESPONSE_1))
        .unwrap();
    client
        .handle_message(&decode_hex(EVENT_FIRE_RESPONSE_2))
        .unwrap();
    assert_eq!(
        subscription.recv().await.unwrap(),
        Value::Object(vec![
            ("seq".to_owned(), Value::Int(1)),
            ("payload".to_owned(), Value::Buffer(vec![1, 2])),
        ])
    );
    assert_eq!(
        subscription.recv().await.unwrap(),
        Value::Object(vec![
            ("seq".to_owned(), Value::Int(2)),
            ("done".to_owned(), Value::Bool(true)),
        ])
    );
    drop(subscription);
    let dispose = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&dispose), EVENT_DISPOSE_REQUEST);
}

#[tokio::test]
async fn client_promise_cancel_matches_reference_frames() {
    let (client, mut frames) = initialized_client();
    let channel = client.get_channel("test");
    let source = CancellationTokenSource::new();
    let token = source.token();
    let call = channel.call_with_cancel(
        "slow",
        Value::Object(vec![("id".to_owned(), Value::Int(1))]),
        token,
    );
    let driver = async {
        let request = next_frame(&mut frames).await;
        assert_eq!(encode_hex(&request), PROMISE_CANCEL_REQUEST);
        source.cancel();
    };
    let (result, ()) = tokio::join!(call, driver);
    let cancel_frame = next_frame(&mut frames).await;
    assert_eq!(encode_hex(&cancel_frame), PROMISE_CANCEL_FRAME);
    let error = result.unwrap_err();
    assert_eq!(error.as_rpc().unwrap().name, "Error");
    assert_eq!(error.as_rpc().unwrap().message, "Cancelled");
}
