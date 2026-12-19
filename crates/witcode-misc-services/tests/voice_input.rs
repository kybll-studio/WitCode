mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    args, direct_listen_error, error_message, expect_no_event, recv_event, wait_until, Harness,
};
use serde_json::json;
use tokio::sync::mpsc;
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    map_asr_error_code, register_voice_input_channel, ServiceError, ServiceResult,
    VoiceBackendConnection, VoiceBackendEvent, VoiceInputBackend, VoiceInputBackendSession,
    VoiceInputChannel, VoiceInputErrorCode, VoiceInputEvent, VoiceInputLanguage,
    VoiceInputOpenParams, VoiceInputService,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::VOICE_INPUT;

#[derive(Default)]
struct SessionFlags {
    fail_send_audio: AtomicBool,
    fail_finish: AtomicBool,
}

struct SessionCtl {
    params: VoiceInputOpenParams,
    log: Arc<Mutex<Vec<String>>>,
    flags: Arc<SessionFlags>,
    tx: Option<mpsc::UnboundedSender<VoiceBackendEvent>>,
    closed: Arc<AtomicBool>,
}

struct FakeBackendInner {
    open_errors: Mutex<VecDeque<ServiceError>>,
    sessions: Mutex<Vec<SessionCtl>>,
    via_proxy: AtomicBool,
}

#[derive(Clone)]
struct FakeBackend {
    inner: Arc<FakeBackendInner>,
}

impl FakeBackend {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeBackendInner {
                open_errors: Mutex::new(VecDeque::new()),
                sessions: Mutex::new(Vec::new()),
                via_proxy: AtomicBool::new(false),
            }),
        }
    }

    fn push_open_error(&self, error: ServiceError) {
        self.inner.open_errors.lock().unwrap().push_back(error);
    }

    fn set_via_proxy(&self, via_proxy: bool) {
        self.inner.via_proxy.store(via_proxy, Ordering::SeqCst);
    }

    fn session_count(&self) -> usize {
        self.inner.sessions.lock().unwrap().len()
    }

    fn params(&self, index: usize) -> VoiceInputOpenParams {
        self.inner.sessions.lock().unwrap()[index].params.clone()
    }

    fn log(&self, index: usize) -> Vec<String> {
        self.inner.sessions.lock().unwrap()[index]
            .log
            .lock()
            .unwrap()
            .clone()
    }

    fn flags(&self, index: usize) -> Arc<SessionFlags> {
        Arc::clone(&self.inner.sessions.lock().unwrap()[index].flags)
    }

    fn closed(&self, index: usize) -> bool {
        self.inner.sessions.lock().unwrap()[index]
            .closed
            .load(Ordering::SeqCst)
    }

    fn send_event(&self, index: usize, event: VoiceBackendEvent) {
        let sessions = self.inner.sessions.lock().unwrap();
        if let Some(tx) = sessions[index].tx.as_ref() {
            // The service may already have stopped the backend driver for this
            // session (for example after cancellation); late events are dropped.
            let _ = tx.send(event);
        }
    }

    fn end_session(&self, index: usize) {
        let mut sessions = self.inner.sessions.lock().unwrap();
        sessions[index].tx = None;
    }
}

struct FakeSession {
    log: Arc<Mutex<Vec<String>>>,
    rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<VoiceBackendEvent>>>,
    flags: Arc<SessionFlags>,
    closed: Arc<AtomicBool>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl VoiceInputBackendSession for FakeSession {
    fn send_audio(&self, chunk: Vec<u8>) -> StaticFuture<ServiceResult<()>> {
        let log = Arc::clone(&self.log);
        let flags = Arc::clone(&self.flags);
        Box::pin(async move {
            log.lock().unwrap().push(format!("audio:{}", hex(&chunk)));
            if flags.fail_send_audio.load(Ordering::SeqCst) {
                return Err(ServiceError::new("send failed"));
            }
            Ok(())
        })
    }

    fn finish(&self) -> StaticFuture<ServiceResult<()>> {
        let log = Arc::clone(&self.log);
        let flags = Arc::clone(&self.flags);
        Box::pin(async move {
            log.lock().unwrap().push("finish".to_owned());
            if flags.fail_finish.load(Ordering::SeqCst) {
                return Err(ServiceError::new("finish failed"));
            }
            Ok(())
        })
    }

    fn cancel(&self) -> StaticFuture<ServiceResult<()>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            log.lock().unwrap().push("cancel".to_owned());
            Ok(())
        })
    }

    fn next_event(&self) -> StaticFuture<Option<VoiceBackendEvent>> {
        let rx = Arc::clone(&self.rx);
        Box::pin(async move {
            let mut rx = rx.lock().await;
            rx.recv().await
        })
    }

    fn close(&self) -> StaticFuture<ServiceResult<()>> {
        let log = Arc::clone(&self.log);
        let closed = Arc::clone(&self.closed);
        Box::pin(async move {
            log.lock().unwrap().push("close".to_owned());
            closed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

impl VoiceInputBackend for FakeBackend {
    fn open(
        &self,
        params: VoiceInputOpenParams,
    ) -> StaticFuture<ServiceResult<VoiceBackendConnection>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if let Some(error) = inner.open_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            let (tx, rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(Vec::new()));
            let flags = Arc::new(SessionFlags::default());
            let closed = Arc::new(AtomicBool::new(false));
            let session = Arc::new(FakeSession {
                log: Arc::clone(&log),
                rx: Arc::new(tokio::sync::Mutex::new(rx)),
                flags: Arc::clone(&flags),
                closed: Arc::clone(&closed),
            });
            let via_proxy = inner.via_proxy.load(Ordering::SeqCst);
            inner.sessions.lock().unwrap().push(SessionCtl {
                params,
                log,
                flags,
                tx: Some(tx),
                closed,
            });
            Ok(VoiceBackendConnection { session, via_proxy })
        })
    }
}

async fn wait_session_count(backend: &FakeBackend, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if backend.session_count() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("backend session should open");
}

async fn send_start(channel: &witcode_rpc::Channel, attempt_id: &str, language: &str) {
    let result = channel
        .call(
            "start",
            args(vec![
                json!({ "attemptId": attempt_id, "language": language }),
            ]),
        )
        .await
        .expect("start");
    assert!(matches!(result, Value::Undefined));
}

async fn send_audio(channel: &witcode_rpc::Channel, attempt_id: &str, chunk: Vec<u8>) {
    let chunk_json: Vec<u8> = chunk;
    let result = channel
        .call(
            "sendAudio",
            args(vec![
                json!({ "attemptId": attempt_id, "chunk": chunk_json }),
            ]),
        )
        .await
        .expect("sendAudio");
    assert!(matches!(result, Value::Undefined));
}

async fn send_finish(channel: &witcode_rpc::Channel, attempt_id: &str) {
    let result = channel
        .call("finish", args(vec![json!({ "attemptId": attempt_id })]))
        .await
        .expect("finish");
    assert!(matches!(result, Value::Undefined));
}

async fn send_cancel(channel: &witcode_rpc::Channel, attempt_id: &str) {
    let result = channel
        .call("cancel", args(vec![json!({ "attemptId": attempt_id })]))
        .await
        .expect("cancel");
    assert!(matches!(result, Value::Undefined));
}

#[tokio::test]
async fn voice_unavailable_and_channel_argument_validation() {
    let service = Arc::new(VoiceInputService::new());
    assert!(!service.has_backend());
    let harness = Harness::new().await;
    register_voice_input_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(VOICE_INPUT);
    let mut events = channel
        .listen("onEvent", Value::Undefined)
        .await
        .expect("listen onEvent");

    // Without a backend the session fails explicitly with `unavailable`.
    send_start(&channel, "a1", "zh-CN").await;
    let event = recv_event(&mut events).await;
    assert_eq!(
        event,
        json!({ "type": "error", "attemptId": "a1", "code": "unavailable" })
    );
    assert!(expect_no_event(&mut events, Duration::from_millis(80)).await);

    // Channel argument validation.
    let error = channel
        .call(
            "start",
            args(vec![json!({ "attemptId": "a2", "language": "fr-FR" })]),
        )
        .await
        .expect_err("bad language");
    assert_eq!(
        error_message(&error),
        "language must be \"zh-CN\" or \"en-US\""
    );
    let error = channel
        .call("start", args(vec![json!({ "attemptId": "a2" })]))
        .await
        .expect_err("missing language");
    assert_eq!(error_message(&error), "language must be a string");
    let error = channel
        .call("start", args(vec![json!({ "language": "en-US" })]))
        .await
        .expect_err("missing attempt");
    assert_eq!(error_message(&error), "attemptId must be a string");
    let error = channel
        .call("start", args(vec![json!(5)]))
        .await
        .expect_err("non object params");
    assert_eq!(error_message(&error), "params must be an object");
    let error = channel
        .call("start", args(vec![]))
        .await
        .expect_err("no params");
    assert!(!error_message(&error).is_empty());

    let error = channel
        .call("sendAudio", args(vec![json!({ "attemptId": "a2" })]))
        .await
        .expect_err("missing chunk");
    assert_eq!(error_message(&error), "chunk is required");
    let error = channel
        .call(
            "sendAudio",
            args(vec![json!({ "attemptId": "a2", "chunk": "abc" })]),
        )
        .await
        .expect_err("string chunk");
    assert_eq!(error_message(&error), "chunk must be a Uint8Array");
    let error = channel
        .call(
            "sendAudio",
            args(vec![json!({ "attemptId": "a2", "chunk": [256] })]),
        )
        .await
        .expect_err("out of range chunk");
    assert_eq!(error_message(&error), "chunk must be a Uint8Array");
    let error = channel
        .call(
            "sendAudio",
            args(vec![json!({ "attemptId": "a2", "chunk": [1.5] })]),
        )
        .await
        .expect_err("fractional chunk");
    assert_eq!(error_message(&error), "chunk must be a Uint8Array");

    // With no active session finish/cancel are harmless no-ops.
    send_finish(&channel, "missing").await;
    send_cancel(&channel, "missing").await;
    // Valid audio shape without a session is accepted and ignored.
    send_audio(&channel, "missing", vec![0, 255]).await;

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = VoiceInputChannel::new(Arc::clone(&service));
    let error = direct_listen_error(&direct, "missingEvent", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: missingEvent");

    // Disposed service rejects new sessions.
    service.dispose_all().await;
    let error = channel
        .call(
            "start",
            args(vec![json!({ "attemptId": "a3", "language": "en-US" })]),
        )
        .await
        .expect_err("disposed");
    assert_eq!(error_message(&error), "Voice input service is disposed");
}

#[tokio::test]
async fn voice_happy_flow_buffers_pending_audio_and_orders_events() {
    let backend = Arc::new(FakeBackend::new());
    let service = Arc::new(VoiceInputService::with_backend(backend.clone()));
    assert!(service.has_backend());
    let harness = Harness::new().await;
    register_voice_input_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(VOICE_INPUT);
    let mut events = channel
        .listen("onEvent", Value::Undefined)
        .await
        .expect("listen onEvent");

    send_start(&channel, "a1", "en-US").await;
    wait_session_count(&backend, 1).await;
    let params = backend.params(0);
    assert_eq!(params.attempt_id, "a1");
    assert_eq!(params.language, VoiceInputLanguage::EnUs);

    // Audio before `started` is buffered; finish before `started` waits.
    send_audio(&channel, "a1", vec![1, 2, 3]).await;
    send_audio(&channel, "a1", vec![4, 5]).await;
    send_finish(&channel, "a1").await;
    send_audio(&channel, "a1", vec![9]).await;
    assert!(backend.log(0).is_empty());

    backend.send_event(
        0,
        VoiceBackendEvent::Started {
            server_session_id: Some("srv-1".to_owned()),
            provider: Some("zai".to_owned()),
        },
    );
    let started = recv_event(&mut events).await;
    assert_eq!(started, json!({ "type": "started", "attemptId": "a1" }));
    let log = Arc::clone(&backend.inner.sessions.lock().unwrap()[0].log);
    wait_until("pending audio and finish", || {
        let log = log.lock().unwrap();
        log.len() >= 3 && log.last().is_some_and(|entry| entry == "finish")
    })
    .await;
    assert_eq!(
        backend.log(0),
        vec![
            "audio:010203".to_owned(),
            "audio:0405".to_owned(),
            "finish".to_owned()
        ]
    );

    backend.send_event(
        0,
        VoiceBackendEvent::Result {
            text: "hel".to_owned(),
        },
    );
    backend.send_event(
        0,
        VoiceBackendEvent::Result {
            text: "hello".to_owned(),
        },
    );
    backend.send_event(
        0,
        VoiceBackendEvent::Completed {
            text: "hello world".to_owned(),
        },
    );
    // Events after completion are ignored.
    backend.send_event(
        0,
        VoiceBackendEvent::Result {
            text: "late".to_owned(),
        },
    );

    let first = recv_event(&mut events).await;
    assert_eq!(
        first,
        json!({ "type": "result", "attemptId": "a1", "text": "hel" })
    );
    let second = recv_event(&mut events).await;
    assert_eq!(
        second,
        json!({ "type": "result", "attemptId": "a1", "text": "hello" })
    );
    let completed = recv_event(&mut events).await;
    assert_eq!(
        completed,
        json!({ "type": "completed", "attemptId": "a1", "text": "hello world" })
    );
    assert!(expect_no_event(&mut events, Duration::from_millis(100)).await);
    wait_until("session closed", || backend.closed(0)).await;
    assert_eq!(backend.log(0).last().unwrap(), "close");

    // Completed session is released; later operations are no-ops.
    send_audio(&channel, "a1", vec![1]).await;
    send_finish(&channel, "a1").await;
    send_cancel(&channel, "a1").await;
    assert_eq!(backend.log(0).last().unwrap(), "close");
}

#[tokio::test]
async fn voice_replacement_cancel_and_send_errors() {
    let backend = Arc::new(FakeBackend::new());
    let service = Arc::new(VoiceInputService::with_backend(backend.clone()));
    let harness = Harness::new().await;
    register_voice_input_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(VOICE_INPUT);
    let mut events = channel
        .listen("onEvent", Value::Undefined)
        .await
        .expect("listen");

    send_start(&channel, "a1", "zh-CN").await;
    wait_session_count(&backend, 1).await;
    backend.send_event(
        0,
        VoiceBackendEvent::Started {
            server_session_id: None,
            provider: None,
        },
    );
    assert_eq!(
        recv_event(&mut events).await,
        json!({ "type": "started", "attemptId": "a1" })
    );
    backend.send_event(
        0,
        VoiceBackendEvent::Result {
            text: "one".to_owned(),
        },
    );
    assert_eq!(
        recv_event(&mut events).await,
        json!({ "type": "result", "attemptId": "a1", "text": "one" })
    );

    // Starting a new attempt cancels/closes the previous session and ignores its events.
    send_start(&channel, "a2", "zh-CN").await;
    wait_session_count(&backend, 2).await;
    wait_until("previous session canceled and closed", || {
        let log = backend.log(0);
        log.contains(&"cancel".to_owned()) && log.contains(&"close".to_owned())
    })
    .await;
    backend.send_event(
        0,
        VoiceBackendEvent::Completed {
            text: "stale".to_owned(),
        },
    );
    assert!(expect_no_event(&mut events, Duration::from_millis(80)).await);

    backend.send_event(
        1,
        VoiceBackendEvent::Started {
            server_session_id: None,
            provider: None,
        },
    );
    assert_eq!(
        recv_event(&mut events).await,
        json!({ "type": "started", "attemptId": "a2" })
    );
    // Audio errors propagate through sendAudio.
    backend
        .flags(1)
        .fail_send_audio
        .store(true, Ordering::SeqCst);
    let error = channel
        .call(
            "sendAudio",
            args(vec![json!({ "attemptId": "a2", "chunk": [7] })]),
        )
        .await
        .expect_err("send error");
    assert_eq!(error_message(&error), "send failed");
    backend
        .flags(1)
        .fail_send_audio
        .store(false, Ordering::SeqCst);
    send_audio(&channel, "a2", vec![8]).await;
    assert_eq!(
        backend.log(1),
        vec!["audio:07".to_owned(), "audio:08".to_owned()]
    );

    // Cancel stops the session, cancels/closes the backend and suppresses later events.
    send_cancel(&channel, "a2").await;
    assert_eq!(
        backend.log(1),
        vec![
            "audio:07".to_owned(),
            "audio:08".to_owned(),
            "cancel".to_owned(),
            "close".to_owned()
        ]
    );
    backend.send_event(
        1,
        VoiceBackendEvent::Completed {
            text: "after cancel".to_owned(),
        },
    );
    assert!(expect_no_event(&mut events, Duration::from_millis(80)).await);
    // Canceled session is no longer current.
    send_finish(&channel, "a2").await;
    send_audio(&channel, "a2", vec![1]).await;
    send_cancel(&channel, "a2").await;

    // finish() errors propagate once started.
    send_start(&channel, "a3", "en-US").await;
    wait_session_count(&backend, 3).await;
    backend.send_event(
        2,
        VoiceBackendEvent::Started {
            server_session_id: None,
            provider: None,
        },
    );
    assert_eq!(
        recv_event(&mut events).await,
        json!({ "type": "started", "attemptId": "a3" })
    );
    backend.flags(2).fail_finish.store(true, Ordering::SeqCst);
    let error = channel
        .call("finish", args(vec![json!({ "attemptId": "a3" })]))
        .await
        .expect_err("finish error");
    assert_eq!(error_message(&error), "finish failed");
    // A second finish is ignored because finish_requested was already latched.
    let second = channel
        .call("finish", args(vec![json!({ "attemptId": "a3" })]))
        .await
        .expect("second finish");
    assert!(matches!(second, Value::Undefined));
    assert_eq!(backend.log(2), vec!["finish".to_owned()]);
    send_cancel(&channel, "a3").await;
}

#[tokio::test]
async fn voice_open_errors_and_backend_event_error_classification() {
    let backend = Arc::new(FakeBackend::new());
    let service = Arc::new(VoiceInputService::with_backend(backend.clone()));
    let harness = Harness::new().await;
    register_voice_input_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(VOICE_INPUT);
    let mut events = channel
        .listen("onEvent", Value::Undefined)
        .await
        .expect("listen");

    // open() failure mappings.
    let cases: Vec<(ServiceError, &str)> = vec![
        (
            ServiceError::named("VoiceHandshakeFailed", "bad handshake"),
            "failed",
        ),
        (
            ServiceError::new("unauthorized").with_status(401),
            "unauthorized",
        ),
        (
            ServiceError::new("limited").with_status(429),
            "rate_limited",
        ),
        (
            ServiceError::new("unavailable").with_status(503),
            "unavailable",
        ),
        (ServiceError::new("boom").with_status(500), "failed"),
        (
            ServiceError::named("VoiceInputError", "rate")
                .with_code(Value::String("rate_limited".to_owned())),
            "rate_limited",
        ),
        (ServiceError::new("dns failure"), "network"),
    ];
    for (index, (error, expected_code)) in cases.into_iter().enumerate() {
        backend.push_open_error(error);
        let attempt = format!("open-{index}");
        send_start(&channel, &attempt, "zh-CN").await;
        let event = recv_event(&mut events).await;
        assert_eq!(event["type"], json!("error"));
        assert_eq!(event["attemptId"], json!(attempt));
        assert_eq!(event["code"], json!(expected_code));
    }
    assert_eq!(backend.session_count(), 0);

    // Session event error codes map through the ASR error table.
    let error_cases: Vec<(&str, VoiceBackendEvent, &str)> = vec![
        (
            "err-unauthorized",
            VoiceBackendEvent::Error {
                code: "unauthorized".to_owned(),
            },
            "unauthorized",
        ),
        (
            "err-empty",
            VoiceBackendEvent::Error {
                code: "empty_audio".to_owned(),
            },
            "audio_too_short",
        ),
        (
            "err-timeout",
            VoiceBackendEvent::Error {
                code: "upstream_timeout".to_owned(),
            },
            "upstream_timeout",
        ),
        (
            "err-limit",
            VoiceBackendEvent::Error {
                code: "audio_limit_exceeded".to_owned(),
            },
            "audio_limit_exceeded",
        ),
        (
            "err-unknown",
            VoiceBackendEvent::Error {
                code: "something_else".to_owned(),
            },
            "failed",
        ),
        (
            "err-handshake",
            VoiceBackendEvent::HandshakeFailed,
            "failed",
        ),
    ];
    for (offset, (attempt, backend_event, expected_code)) in error_cases.into_iter().enumerate() {
        let index = offset;
        send_start(&channel, attempt, "en-US").await;
        wait_session_count(&backend, index + 1).await;
        backend.send_event(index, backend_event);
        let event = recv_event(&mut events).await;
        assert_eq!(
            event,
            json!({ "type": "error", "attemptId": attempt, "code": expected_code })
        );
        wait_until("session close after error", || backend.closed(index)).await;
        let _ = index;
    }
    let base = backend.session_count();

    // Closed classification: proxy + opened + !started + !was_clean -> proxy.
    backend.set_via_proxy(true);
    send_start(&channel, "closed-proxy", "zh-CN").await;
    wait_session_count(&backend, base + 1).await;
    backend.send_event(
        base,
        VoiceBackendEvent::Closed {
            was_clean: false,
            close_code: Some(1006),
            reason: String::new(),
        },
    );
    let event = recv_event(&mut events).await;
    assert_eq!(
        event,
        json!({ "type": "error", "attemptId": "closed-proxy", "code": "proxy" })
    );

    // Clean close before started is a generic failure even via proxy.
    send_start(&channel, "closed-clean", "zh-CN").await;
    wait_session_count(&backend, base + 2).await;
    backend.send_event(
        base + 1,
        VoiceBackendEvent::Closed {
            was_clean: true,
            close_code: Some(1000),
            reason: String::new(),
        },
    );
    let event = recv_event(&mut events).await;
    assert_eq!(
        event,
        json!({ "type": "error", "attemptId": "closed-clean", "code": "failed" })
    );

    // Unclean close after started is a generic failure.
    send_start(&channel, "closed-started", "zh-CN").await;
    wait_session_count(&backend, base + 3).await;
    backend.send_event(
        base + 2,
        VoiceBackendEvent::Started {
            server_session_id: Some("srv".to_owned()),
            provider: None,
        },
    );
    assert_eq!(
        recv_event(&mut events).await,
        json!({ "type": "started", "attemptId": "closed-started" })
    );
    backend.send_event(
        base + 2,
        VoiceBackendEvent::Closed {
            was_clean: false,
            close_code: None,
            reason: "boom".to_owned(),
        },
    );
    let event = recv_event(&mut events).await;
    assert_eq!(
        event,
        json!({ "type": "error", "attemptId": "closed-started", "code": "failed" })
    );

    // Stream end without a terminal backend event fails explicitly.
    backend.set_via_proxy(false);
    send_start(&channel, "stream-end", "en-US").await;
    wait_session_count(&backend, base + 4).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    backend.end_session(base + 3);
    let event = recv_event(&mut events).await;
    assert_eq!(
        event,
        json!({ "type": "error", "attemptId": "stream-end", "code": "failed" })
    );
    assert!(expect_no_event(&mut events, Duration::from_millis(60)).await);
}

#[test]
fn voice_helper_mappings_and_event_serialization() {
    assert_eq!(
        map_asr_error_code(Some("unauthorized"), None),
        VoiceInputErrorCode::Unauthorized
    );
    assert_eq!(
        map_asr_error_code(Some("rate_limited"), None),
        VoiceInputErrorCode::RateLimited
    );
    assert_eq!(
        map_asr_error_code(Some("upstream_unavailable"), None),
        VoiceInputErrorCode::Unavailable
    );
    assert_eq!(
        map_asr_error_code(Some("upstream_timeout"), None),
        VoiceInputErrorCode::UpstreamTimeout
    );
    assert_eq!(
        map_asr_error_code(Some("audio_limit_exceeded"), None),
        VoiceInputErrorCode::AudioLimitExceeded
    );
    assert_eq!(
        map_asr_error_code(Some("audio_too_short"), None),
        VoiceInputErrorCode::AudioTooShort
    );
    assert_eq!(
        map_asr_error_code(None, Some(401)),
        VoiceInputErrorCode::Unauthorized
    );
    assert_eq!(
        map_asr_error_code(None, Some(429)),
        VoiceInputErrorCode::RateLimited
    );
    assert_eq!(
        map_asr_error_code(None, Some(503)),
        VoiceInputErrorCode::Unavailable
    );
    assert_eq!(
        map_asr_error_code(None, Some(500)),
        VoiceInputErrorCode::Failed
    );
    assert_eq!(
        map_asr_error_code(Some("unknown"), Some(401)),
        VoiceInputErrorCode::Unauthorized
    );
    for code in [
        VoiceInputErrorCode::Network,
        VoiceInputErrorCode::Proxy,
        VoiceInputErrorCode::Unauthorized,
        VoiceInputErrorCode::RateLimited,
        VoiceInputErrorCode::Unavailable,
        VoiceInputErrorCode::UpstreamTimeout,
        VoiceInputErrorCode::AudioLimitExceeded,
        VoiceInputErrorCode::AudioTooShort,
        VoiceInputErrorCode::Failed,
    ] {
        assert_eq!(VoiceInputErrorCode::parse(code.as_str()), Some(code));
    }
    assert_eq!(VoiceInputErrorCode::parse("other"), None);

    assert_eq!(
        VoiceInputLanguage::parse("zh-CN"),
        Some(VoiceInputLanguage::ZhCn)
    );
    assert_eq!(
        VoiceInputLanguage::parse("en-US"),
        Some(VoiceInputLanguage::EnUs)
    );
    assert_eq!(VoiceInputLanguage::parse("fr-FR"), None);
    assert_eq!(VoiceInputLanguage::ZhCn.as_str(), "zh-CN");
    assert_eq!(VoiceInputLanguage::EnUs.as_str(), "en-US");

    let event = VoiceInputEvent::Completed {
        attempt_id: "a1".to_owned(),
        text: "done".to_owned(),
    };
    assert_eq!(event.attempt_id(), "a1");
    assert!(event.is_terminal());
    let json_value = serde_json::to_value(VoiceInputEvent::Started {
        attempt_id: "a1".to_owned(),
    })
    .unwrap();
    assert_eq!(json_value["type"], json!("started"));
    assert_eq!(json_value["attemptId"], json!("a1"));
    assert!(!VoiceInputEvent::Result {
        attempt_id: "a".to_owned(),
        text: String::new()
    }
    .is_terminal());
    let error_value = serde_json::to_value(VoiceInputEvent::Error {
        attempt_id: "a".to_owned(),
        code: VoiceInputErrorCode::AudioTooShort,
    })
    .unwrap();
    assert_eq!(error_value["code"], json!("audio_too_short"));
}
