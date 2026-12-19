//! G8 P1 integration coverage: real loopback HTTP/WebSocket server + `WebRemoteRuntime`
//! lifecycle, pairing exchange, WS auth, explicit unsupported payload errors, stop/teardown and
//! shutdown hooks. No HTTP or WebSocket layer is mocked; the client is a minimal raw TCP client.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use witcode_desktop_lib::platform::web_remote_control::{
    PendingConfig, RpcChannelFactory, WebRemoteEventEmitter, WebRemotePlatformExecutor,
    WebRemoteRuntime, WebRemoteServerOverrides, UNSUPPORTED_PAYLOAD_ERROR,
    WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT, WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
    WEB_REMOTE_CONTROL_STATUS_EVENT,
};
use witcode_desktop_lib::RpcContext;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error as RpcServerError, EventListener, FrameSink,
    RequestType, ResponseType, ServerChannel, Subscription, Value as RpcValue,
};
use witcode_web_remote::rpc_frame::{
    RpcAssembler, RpcAssemblerOptions, RpcAssemblyEvent, RpcFrameLimits, RpcOutboundEncoder,
    RpcTransportAck, RpcTransportIdentity,
};
use witcode_web_remote::{LoopbackHost, RemoteLimits, RemoteState, StartContext};

const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
const TOKEN_PATH: &str = "/api/v1/remote/token";
const WS_PATH: &str = "/api/v1/remote/ws2";
const WRONG_PAIR_CODE: &str = "AAAAAAAAAAAAAAAAAAAAAA";

/// Stop outcome published to the test thread via a condvar.
type StopSlot = Arc<(Mutex<Option<Result<Value, String>>>, std::sync::Condvar)>;

struct RawHttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl RawHttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("invalid json body ({error}): {:?}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

struct Conn {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect to loopback server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.set_nodelay(true).unwrap();
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    fn send(&mut self, data: &[u8]) {
        self.stream.write_all(data).expect("write request");
    }

    fn read_more(&mut self) -> bool {
        let mut tmp = [0u8; 4096];
        match self.stream.read(&mut tmp) {
            Ok(0) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                true
            }
            Err(error) => panic!(
                "read failed: {error}; buffered={:?}",
                String::from_utf8_lossy(&self.buf)
            ),
        }
    }

    fn read_exact_from(&mut self, n: usize) -> Vec<u8> {
        while self.buf.len() < n {
            if !self.read_more() {
                panic!(
                    "eof while reading {n} bytes (have {}): {:?}",
                    self.buf.len(),
                    String::from_utf8_lossy(&self.buf)
                );
            }
        }
        let rest = self.buf.split_off(n);
        std::mem::replace(&mut self.buf, rest)
    }

    fn read_until(&mut self, needle: &[u8]) -> Vec<u8> {
        loop {
            if let Some(pos) = find_subslice(&self.buf, needle) {
                let end = pos + needle.len();
                let rest = self.buf.split_off(end);
                let mut found = std::mem::replace(&mut self.buf, rest);
                found.truncate(end);
                return found;
            }
            if !self.read_more() {
                panic!(
                    "eof while waiting for {:?}: {:?}",
                    needle,
                    String::from_utf8_lossy(&self.buf)
                );
            }
        }
    }

    fn http_roundtrip(&mut self) -> RawHttpResponse {
        let head = self.read_until(b"\r\n\r\n");
        let text = String::from_utf8(head[..head.len() - 4].to_vec()).expect("ascii head");
        let mut lines = text.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let mut parts = status_line.split(' ');
        assert_eq!(parts.next(), Some("HTTP/1.1"), "status line: {status_line}");
        let status: u16 = parts.next().unwrap_or("0").parse().expect("status code");
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let length = if status == 101 {
            0
        } else {
            headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0)
        };
        let body = self.read_exact_from(length);
        RawHttpResponse {
            status,
            headers,
            body,
        }
    }

    fn read_ws_frame(&mut self) -> (bool, u8, Vec<u8>) {
        let header = self.read_exact_from(2);
        let fin = header[0] & 0x80 != 0;
        assert_eq!(header[0] & 0x70, 0, "server frame RSV bits must be zero");
        let opcode = header[0] & 0x0f;
        assert_eq!(header[1] & 0x80, 0, "server frames must be unmasked");
        let len_code = header[1] & 0x7f;
        let len = match len_code {
            0..=125 => usize::from(len_code),
            126 => {
                let raw = self.read_exact_from(2);
                usize::from(u16::from_be_bytes([raw[0], raw[1]]))
            }
            127 => {
                let raw = self.read_exact_from(8);
                u64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]) as usize
            }
            _ => unreachable!(),
        };
        let payload = self.read_exact_from(len);
        (fin, opcode, payload)
    }

    fn read_ws_text(&mut self) -> Value {
        let (fin, opcode, payload) = self.read_ws_frame();
        assert!(fin, "text frame must be final");
        assert_eq!(opcode, 1, "expected text frame, got opcode {opcode}");
        serde_json::from_slice(&payload).expect("relay frame json")
    }

    fn read_ws_until_close(&mut self) -> (Vec<Value>, Option<u16>) {
        let mut texts = Vec::new();
        loop {
            let (fin, opcode, payload) = self.read_ws_frame();
            assert!(fin);
            match opcode {
                1 => texts.push(serde_json::from_slice(&payload).expect("relay frame json")),
                8 => {
                    let code = if payload.len() >= 2 {
                        Some(u16::from_be_bytes([payload[0], payload[1]]))
                    } else {
                        None
                    };
                    return (texts, code);
                }
                9 | 10 => {}
                other => panic!("unexpected server opcode {other}"),
            }
        }
    }

    fn send_close_and_expect_close(&mut self, code: u16) -> Option<u16> {
        let bytes = code.to_be_bytes();
        self.send(&ws_frame(true, 8, Some(MASK), &bytes));
        let (_, close_code) = self.read_ws_until_close();
        close_code
    }

    fn expect_no_data(&mut self, wait: Duration) {
        assert!(
            self.buf.is_empty(),
            "expected no buffered data, found {:?}",
            String::from_utf8_lossy(&self.buf)
        );
        let previous = self
            .stream
            .read_timeout()
            .expect("read timeout query must succeed");
        self.stream
            .set_read_timeout(Some(wait))
            .expect("set short read timeout");
        let mut tmp = [0u8; 512];
        let outcome = self.stream.read(&mut tmp);
        self.stream
            .set_read_timeout(previous)
            .expect("restore read timeout");
        match outcome {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Ok(0) => panic!("connection closed while expecting no data"),
            Ok(n) => panic!(
                "expected no data for {wait:?}, received {n} byte(s): {:?}",
                String::from_utf8_lossy(&tmp[..n])
            ),
            Err(error) => panic!("unexpected read error while expecting no data: {error}"),
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn ws_frame(fin: bool, opcode: u8, mask: Option<[u8; 4]>, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push((if fin { 0x80 } else { 0 }) | (opcode & 0x0f));
    let len = payload.len();
    let mask_bit = if mask.is_some() { 0x80 } else { 0 };
    if len <= 125 {
        out.push(mask_bit | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if let Some(mask) = mask {
        out.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            out.push(byte ^ mask[index & 3]);
        }
    } else {
        out.extend_from_slice(payload);
    }
    out
}

fn ws_text_frame(value: &Value) -> Vec<u8> {
    ws_frame(true, 1, Some(MASK), value.to_string().as_bytes())
}

fn http_raw(addr: SocketAddr, request: &[u8]) -> RawHttpResponse {
    let mut conn = Conn::connect(addr);
    conn.send(request);
    conn.http_roundtrip()
}

fn token_request(
    host: &str,
    origin: Option<&str>,
    path: &str,
    code: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("POST {path} HTTP/1.1\r\nHost: {host}\r\n");
    if let Some(origin) = origin {
        head.push_str(&format!("Origin: {origin}\r\n"));
    }
    head.push_str("Content-Type: application/json\r\n");
    if let Some(code) = code {
        head.push_str(&format!("X-Witcode-Pair-Code: {code}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn ws_upgrade_request(
    host: &str,
    path: &str,
    origin: Option<&str>,
    token: Option<&str>,
    key: &str,
    version: &str,
) -> Vec<u8> {
    let mut head = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n");
    if let Some(origin) = origin {
        head.push_str(&format!("Origin: {origin}\r\n"));
    }
    head.push_str("Upgrade: websocket\r\nConnection: Upgrade\r\n");
    head.push_str(&format!("Sec-WebSocket-Version: {version}\r\n"));
    head.push_str(&format!("Sec-WebSocket-Key: {key}\r\n"));
    if let Some(token) = token {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    head.push_str("\r\n");
    head.into_bytes()
}

fn ws_upgrade_at(
    addr: SocketAddr,
    host: &str,
    origin: Option<&str>,
    token: Option<&str>,
    path: &str,
) -> (Conn, RawHttpResponse) {
    let request = ws_upgrade_request(host, path, origin, token, WS_KEY, "13");
    let mut conn = Conn::connect(addr);
    conn.send(&request);
    let response = conn.http_roundtrip();
    (conn, response)
}

fn exchange_token_at(addr: SocketAddr, host: &str, origin: &str, code: &str) -> RawHttpResponse {
    http_raw(
        addr,
        &token_request(
            host,
            Some(origin),
            TOKEN_PATH,
            Some(code),
            br#"{"role":"terminal"}"#,
        ),
    )
}

/// Independent test-side parser for `#pair=<code>` (mirrors the contract fragment format).
fn extract_pair_code(connect_url: &str) -> Option<String> {
    let (_, fragment) = connect_url.split_once('#')?;
    for parameter in fragment.split('&') {
        if let Some(code) = parameter.strip_prefix("pair=") {
            if !code.is_empty() {
                return Some(code.to_owned());
            }
        }
    }
    None
}

type Events = Arc<Mutex<Vec<(String, Value)>>>;

fn status_events(events: &Events) -> Vec<Value> {
    events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|(event, _)| event == WEB_REMOTE_CONTROL_STATUS_EVENT)
        .map(|(_, payload)| payload.clone())
        .collect()
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "condition was not met before timeout"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn send_data(conn: &mut Conn, payload: Value) {
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": payload,
    })));
}

fn read_data(conn: &mut Conn) -> Value {
    let frame = conn.read_ws_text();
    assert_eq!(frame["type"], json!("data"), "unexpected frame: {frame}");
    frame["payload"].clone()
}

fn local_target(path: &str, identity: Option<&str>, label: &str) -> Value {
    let mut target = json!({
        "workspacePath": path,
        "label": label,
        "kind": "local",
    });
    if let Some(identity) = identity {
        target["workspaceIdentity"] = json!(identity);
    }
    target
}

fn remote_target(
    path: &str,
    identity: Option<&str>,
    remote_session_id: Option<&str>,
    label: &str,
) -> Value {
    let mut target = json!({
        "workspacePath": path,
        "label": label,
        "kind": "remote",
    });
    if let Some(identity) = identity {
        target["workspaceIdentity"] = json!(identity);
    }
    if let Some(session_id) = remote_session_id {
        target["remoteSessionId"] = json!(session_id);
    }
    target
}

fn workspace_list_probe(conn: &mut Conn, request_id: &str) -> Value {
    send_data(
        conn,
        json!({
            "witcode_type": "workspace-list-request",
            "requestId": request_id,
        }),
    );
    let reply = read_data(conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "unexpected probe reply: {reply}"
    );
    assert_eq!(reply["requestId"], json!(request_id));
    assert_eq!(reply["success"], json!(true));
    reply
}

fn spawn_runtime(
    port: u16,
    limits: RemoteLimits,
    overrides: WebRemoteServerOverrides,
) -> (Arc<WebRemoteRuntime>, Events) {
    spawn_runtime_configured(
        port,
        limits,
        overrides,
        PendingConfig::default(),
        None,
        1,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_runtime_configured(
    port: u16,
    limits: RemoteLimits,
    overrides: WebRemoteServerOverrides,
    pending: PendingConfig,
    executor: Option<WebRemotePlatformExecutor>,
    renderer_subscribers: usize,
    rpc_factory: Option<RpcChannelFactory>,
    rpc_assembly_timeout_ms: Option<u64>,
) -> (Arc<WebRemoteRuntime>, Events) {
    let mut runtime = WebRemoteRuntime::with_loopback(LoopbackHost::V4, port, limits)
        .expect("valid loopback runtime settings")
        .with_server_overrides(overrides)
        .with_pending_config(pending);
    if let Some(executor) = executor {
        runtime = runtime.with_platform_executor(executor);
    }
    if let Some(factory) = rpc_factory {
        runtime = runtime.with_rpc_channel_factory(factory);
    }
    if let Some(timeout_ms) = rpc_assembly_timeout_ms {
        runtime = runtime.with_rpc_assembly_timeout_ms(timeout_ms);
    }
    let runtime = Arc::new(runtime);
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let emitter: WebRemoteEventEmitter = Arc::new(move |event, payload| {
        sink.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((event.to_owned(), payload));
        if event == WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT
            || event == WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT
        {
            renderer_subscribers
        } else {
            1
        }
    });
    runtime.set_event_emitter(emitter);
    (runtime, events)
}

struct TestRuntime {
    runtime: Arc<WebRemoteRuntime>,
    events: Events,
    start: Value,
    port: u16,
    addr: SocketAddr,
    host: String,
    origin: String,
    pair_code: String,
    session_id: String,
}

impl TestRuntime {
    fn exchange_token(&self, code: &str) -> RawHttpResponse {
        exchange_token_at(self.addr, &self.host, &self.origin, code)
    }

    fn token_request_raw(
        &self,
        code: Option<&str>,
        origin: Option<&str>,
        path: &str,
    ) -> RawHttpResponse {
        http_raw(
            self.addr,
            &token_request(&self.host, origin, path, code, br#"{"role":"terminal"}"#),
        )
    }

    fn pair_token(&self) -> String {
        let response = self.exchange_token(&self.pair_code);
        assert_eq!(
            response.status,
            200,
            "token exchange failed: {}",
            String::from_utf8_lossy(&response.body)
        );
        let value = response.json();
        assert_eq!(value["code"], json!(0));
        value["data"]["token"]
            .as_str()
            .expect("token string")
            .to_owned()
    }

    fn ws_connect_raw(
        &self,
        origin: Option<&str>,
        token: Option<&str>,
        path: &str,
        host: Option<&str>,
    ) -> (Conn, RawHttpResponse) {
        let host = host.unwrap_or(&self.host);
        ws_upgrade_at(self.addr, host, origin, token, path)
    }

    fn ws_open(&self, token: &str) -> Conn {
        let (conn, response) = self.ws_connect_raw(Some(&self.origin), Some(token), WS_PATH, None);
        assert_eq!(
            response.status,
            101,
            "upgrade failed: {}",
            String::from_utf8_lossy(&response.body)
        );
        assert_eq!(response.header("upgrade"), Some("websocket"));
        assert_eq!(response.header("cache-control"), Some("no-store"));
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        conn
    }

    fn authenticate(&self, conn: &mut Conn) {
        conn.send(&ws_text_frame(&json!({
            "type": "auth_init",
            "device_sid": self.session_id,
        })));
        let ack = conn.read_ws_text();
        assert_eq!(ack["type"], json!("auth_ack"));
        assert_eq!(ack["device_sid"], json!(self.session_id));
        assert_eq!(ack["pair_status"], json!("matched"));
        assert!(ack["terminal_sid"].is_string());
        assert!(ack["server_ts"].as_u64().is_some());
    }

    fn pair_and_connect(&self) -> (String, Conn) {
        let token = self.pair_token();
        let mut conn = self.ws_open(&token);
        self.authenticate(&mut conn);
        (token, conn)
    }

    fn wait_active(&self) {
        // The active status event is emitted by the handler after it records the active
        // terminal, so waiting for it avoids racing direct runtime sync/complete calls.
        wait_until(|| {
            status_events(&self.events)
                .last()
                .and_then(|event| event.get("status"))
                .and_then(Value::as_str)
                == Some("active")
        });
    }

    fn wait_running(&self) {
        // The running status event is emitted by the handler after pending/terminal cleanup.
        wait_until(|| {
            status_events(&self.events)
                .last()
                .and_then(|event| event.get("status"))
                .and_then(Value::as_str)
                == Some("running")
        });
    }

    fn renderer_events(&self) -> Vec<(String, Value)> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|(event, _)| {
                event == WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT
                    || event == WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT
            })
            .cloned()
            .collect()
    }

    fn wait_renderer_request(&self, request_id: &str) -> (String, Value) {
        wait_until(|| {
            self.renderer_events().iter().any(|(_, payload)| {
                payload.get("requestId").and_then(Value::as_str) == Some(request_id)
            })
        });
        self.renderer_events()
            .into_iter()
            .find(|(_, payload)| {
                payload.get("requestId").and_then(Value::as_str) == Some(request_id)
            })
            .expect("renderer event with request id")
    }

    fn sync_workspaces(&self, targets: &Value) {
        self.runtime
            .sync_workspaces(targets)
            .expect("workspace targets must validate");
    }
}

struct RuntimeOptions {
    port: u16,
    limits: RemoteLimits,
    overrides: WebRemoteServerOverrides,
    pending: PendingConfig,
    executor: Option<WebRemotePlatformExecutor>,
    renderer_subscribers: usize,
    rpc_factory: Option<RpcChannelFactory>,
    rpc_assembly_timeout_ms: Option<u64>,
    context: StartContext,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            port: 0,
            limits: RemoteLimits::default(),
            overrides: WebRemoteServerOverrides::default(),
            pending: PendingConfig::default(),
            executor: None,
            renderer_subscribers: 1,
            rpc_factory: None,
            rpc_assembly_timeout_ms: None,
            context: StartContext {
                workspace_path: "C:\\work\\project".to_owned(),
                workspace_identity: Some("local:C:\\work\\project".to_owned()),
                remote_session_id: Some("remote-session-1".to_owned()),
                initial_task_id: Some("task-1".to_owned()),
            },
        }
    }
}

fn start_runtime_with_options(options: RuntimeOptions) -> TestRuntime {
    let RuntimeOptions {
        port,
        limits,
        overrides,
        pending,
        executor,
        renderer_subscribers,
        rpc_factory,
        rpc_assembly_timeout_ms,
        context,
    } = options;
    let (runtime, events) = spawn_runtime_configured(
        port,
        limits,
        overrides,
        pending,
        executor,
        renderer_subscribers,
        rpc_factory,
        rpc_assembly_timeout_ms,
    );
    let start = runtime.start(context).expect("runtime start");
    let port = runtime.bound_port().expect("bound port");
    assert!(port > 0);
    let connect_url = start["connectUrl"].as_str().expect("connectUrl");
    let pair_code = extract_pair_code(connect_url).expect("connectUrl must embed #pair=<code>");
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let host = format!("127.0.0.1:{port}");
    let origin = format!("http://{host}");
    let session_id = start["sessionId"].as_str().unwrap().to_owned();
    TestRuntime {
        runtime,
        events,
        start,
        port,
        addr,
        host,
        origin,
        pair_code,
        session_id,
    }
}

fn start_runtime() -> TestRuntime {
    start_runtime_with_options(RuntimeOptions::default())
}

#[test]
fn start_binds_loopback_and_returns_real_pairing_result() {
    let st = start_runtime();
    let started = &st.start;
    assert_eq!(started["status"], json!("running"));
    assert_eq!(started["tokenKind"], json!("window-pairing"));
    assert_eq!(started["workspacePath"], json!("C:\\work\\project"));
    assert_eq!(
        started["workspaceIdentity"],
        json!("local:C:\\work\\project")
    );
    assert_eq!(started["remoteSessionId"], json!("remote-session-1"));
    assert_eq!(started["initialTaskId"], json!("task-1"));
    for field in [
        "sessionId",
        "windowControlSessionId",
        "deviceToken",
        "qrUrl",
        "connectUrl",
    ] {
        assert!(
            started[field].as_str().is_some_and(|v| !v.is_empty()),
            "missing {field} in {started}"
        );
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires_at = started["expiresAt"].as_u64().unwrap();
    assert!(
        expires_at >= now + 86_400 - 10 && expires_at <= now + 86_400 + 10,
        "expiresAt {expires_at} now {now}"
    );

    let connect_url = started["connectUrl"].as_str().unwrap();
    assert_eq!(started["qrUrl"].as_str().unwrap(), connect_url);
    assert!(!connect_url.contains('?'));
    assert_eq!(
        connect_url,
        format!("http://127.0.0.1:{}/remote#pair={}", st.port, st.pair_code)
    );
    assert_eq!(st.pair_code.len(), 22);
    assert!(st
        .pair_code
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));

    let status = st.runtime.status_json();
    assert_eq!(status["status"], json!("running"));
    assert_eq!(status["mobileConnected"], json!(false));
    assert_eq!(status["sessionId"], started["sessionId"]);
    assert_eq!(
        status["windowControlSessionId"],
        started["windowControlSessionId"]
    );
    assert_eq!(status["connectUrl"], started["connectUrl"]);
    assert_eq!(status["qrUrl"], started["qrUrl"]);
    assert_eq!(status["workspacePath"], started["workspacePath"]);
    assert_eq!(status["tokenKind"], json!("window-pairing"));

    let events = status_events(&st.events);
    assert_eq!(events.len(), 1, "events: {events:?}");
    assert_eq!(events[0], status);
    assert!(st.runtime.is_running());
    assert_eq!(st.runtime.bound_port(), Some(st.port));
    assert_eq!(st.runtime.state(), RemoteState::Running);

    // The listener really accepts loopback TCP connections.
    let probe = TcpStream::connect_timeout(&st.addr, Duration::from_secs(2))
        .expect("loopback listener reachable");
    drop(probe);

    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn pairing_token_exchange_ws_auth_data_roundtrip_and_status_events() {
    let st = start_runtime();
    let response = st.exchange_token(&st.pair_code);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        response.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    let value = response.json();
    assert_eq!(value["code"], json!(0));
    assert_eq!(value["msg"], json!("ok"));
    assert_eq!(
        value["data"]["window_control_session_id"],
        json!(st.start["windowControlSessionId"])
    );
    assert_eq!(value["data"]["token_kind"], json!("window-pairing"));
    assert_eq!(value["data"]["expires_at"], st.start["expiresAt"]);
    assert!(value["data"]["expires_in"].as_u64().unwrap() > 0);
    let token = value["data"]["token"].as_str().unwrap().to_owned();
    assert!(token.contains('.'));

    let mut conn = st.ws_open(&token);
    st.authenticate(&mut conn);
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    assert_eq!(st.runtime.status_json()["mobileConnected"], json!(true));
    let events = status_events(&st.events);
    assert_eq!(events.len(), 2, "events: {events:?}");
    assert_eq!(events[0]["status"], json!("running"));
    assert_eq!(events[1]["status"], json!("active"));
    assert_eq!(events[1]["mobileConnected"], json!(true));
    assert_eq!(events[1], st.runtime.status_json());

    conn.send(&ws_text_frame(&json!({"type": "pair_status_query"})));
    let ack = conn.read_ws_text();
    assert_eq!(ack["type"], json!("pair_status_ack"));
    assert_eq!(ack["pair_status"], json!("matched"));
    assert!(ack["terminal_sid"].is_string());

    // Unknown request-shaped payloads keep the P1 explicit unsupported error, never a fake
    // success.
    for (witcode_type, request_id) in [("workspace-bridge-open", "r8"), ("future-request", "r9")] {
        conn.send(&ws_text_frame(&json!({
            "type": "data",
            "payload": {
                "witcode_type": witcode_type,
                "requestId": request_id,
                "extra": "ignored-field"
            }
        })));
        let reply = conn.read_ws_text();
        assert_eq!(reply["type"], json!("data"));
        assert_eq!(
            reply["payload"],
            json!({
                "witcode_type": "app-error",
                "requestId": request_id,
                "reason": "unsupported-action",
                "error": UNSUPPORTED_PAYLOAD_ERROR,
            }),
            "{witcode_type}"
        );
        assert!(reply["payload"].get("success").is_none());
        assert!(!reply.to_string().contains("ignored-field"));
    }

    // Known P2a requests reject malformed/extra-field payloads explicitly and never echo
    // unknown fields or fabricate success.
    for (witcode_type, request_id) in [
        ("bootstrap-request", "r1"),
        ("workspace-list-request", "r2"),
        ("workspace-reconnect-request", "r3"),
        ("task-pin-request", "r5"),
        ("task-archive-request", "r6"),
        ("platform-request", "r7"),
    ] {
        conn.send(&ws_text_frame(&json!({
            "type": "data",
            "payload": {
                "witcode_type": witcode_type,
                "requestId": request_id,
                "extra": "ignored-field"
            }
        })));
        let reply = conn.read_ws_text();
        assert_eq!(reply["type"], json!("data"));
        let payload = &reply["payload"];
        assert_eq!(
            payload["witcode_type"],
            json!("app-error"),
            "{witcode_type}"
        );
        assert_eq!(payload["requestId"], json!(request_id), "{witcode_type}");
        assert_eq!(
            payload["reason"],
            json!("unsupported-action"),
            "{witcode_type}"
        );
        assert_ne!(
            payload["error"],
            json!(UNSUPPORTED_PAYLOAD_ERROR),
            "{witcode_type}"
        );
        assert!(payload.get("success").is_none());
        assert!(!reply.to_string().contains("ignored-field"));
    }
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {
            "witcode_type": "workspace-create-request",
            "requestId": "r4",
            "extra": "ignored-field"
        }
    })));
    let reply = conn.read_ws_text();
    assert_eq!(reply["type"], json!("data"));
    assert_eq!(
        reply["payload"],
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "r4",
            "success": false,
            "error": "invalid workspace-create-request payload",
        })
    );
    assert!(!reply.to_string().contains("ignored-field"));

    // Raw RPC transport frames with a valid identity but no host bridge degrade explicitly
    // (never a fabricated success) and retire the failed identity.
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {"witcode_type": "rpc-frame", "bridgeSessionId": "b1", "seq": 1}
    })));
    let reply = conn.read_ws_text();
    assert_eq!(reply["type"], json!("data"));
    assert_eq!(
        reply["payload"],
        json!({
            "witcode_type": "bridge-degraded",
            "bridgeSessionId": "b1",
            "reason": "rpc-transport-fault",
        })
    );

    // Non-request payloads are ignored silently: send several, then a request; the next frame
    // must be the reply to that request (nothing was emitted for the ignored payloads).
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {"witcode_type": "bootstrap-response", "requestId": "ignored", "success": true}
    })));
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {"witcode_type": "mobile-view-state-update", "viewState": {}}
    })));
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {"witcode_type": "bootstrap-request"}
    })));
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {"witcode_type": "bootstrap-request", "requestId": "after-ignored"}
    })));
    let reply = conn.read_ws_text();
    assert_eq!(reply["type"], json!("data"));
    assert_eq!(reply["payload"]["requestId"], json!("after-ignored"));
    assert_eq!(
        reply["payload"]["witcode_type"],
        json!("bootstrap-response")
    );
    assert_eq!(reply["payload"]["success"], json!(true));
    assert_eq!(
        reply["payload"]["result"]["windowControlSessionId"],
        st.start["windowControlSessionId"]
    );
    assert_eq!(reply["payload"]["result"]["workspaces"], json!([]));

    // Client close → controller returns to running, `mobileConnected:false`, and emits an event.
    let close_code = conn.send_close_and_expect_close(1000);
    assert_eq!(close_code, Some(1000));
    wait_until(|| st.runtime.status_json()["status"] == json!("running"));
    assert_eq!(st.runtime.status_json()["mobileConnected"], json!(false));
    wait_until(|| status_events(&st.events).len() == 3);
    let events = status_events(&st.events);
    assert_eq!(events[2]["status"], json!("running"));
    assert_eq!(events[2]["mobileConnected"], json!(false));

    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn pairing_errors_are_fail_closed_end_to_end() {
    let st = start_runtime();

    // Missing pairing code header.
    let missing = http_raw(
        st.addr,
        &token_request(
            &st.host,
            Some(&st.origin),
            TOKEN_PATH,
            None,
            br#"{"role":"terminal"}"#,
        ),
    );
    assert_eq!(missing.status, 400);
    assert_eq!(missing.json()["code"], json!(1000));

    // Wrong well-formed pairing code → 401 code 4013.
    let wrong = st.exchange_token(WRONG_PAIR_CODE);
    assert_eq!(wrong.status, 401);
    assert_eq!(wrong.json()["code"], json!(4013));

    // Wrong / missing / cross-family Origin, query string, bad Host, wrong role.
    let wrong_origin = st.token_request_raw(
        Some(&st.pair_code),
        Some("https://evil.example"),
        TOKEN_PATH,
    );
    assert_eq!(wrong_origin.status, 403);
    assert_eq!(wrong_origin.json()["code"], json!(1003));
    let missing_origin = st.token_request_raw(Some(&st.pair_code), None, TOKEN_PATH);
    assert_eq!(missing_origin.status, 403);
    let v6_origin = format!("http://[::1]:{}", st.port);
    let cross_family = st.token_request_raw(Some(&st.pair_code), Some(&v6_origin), TOKEN_PATH);
    assert_eq!(cross_family.status, 403);
    assert_eq!(cross_family.json()["code"], json!(1003));
    let query = st.token_request_raw(
        Some(&st.pair_code),
        Some(&st.origin),
        &format!("{TOKEN_PATH}?pair=abc"),
    );
    assert_eq!(query.status, 400);
    assert_eq!(query.json()["code"], json!(1001));
    let bad_host = http_raw(
        st.addr,
        &token_request(
            "evil.example",
            Some(&st.origin),
            TOKEN_PATH,
            Some(&st.pair_code),
            br#"{"role":"terminal"}"#,
        ),
    );
    assert_eq!(bad_host.status, 400);
    assert_eq!(bad_host.json()["code"], json!(1002));
    let wrong_role = http_raw(
        st.addr,
        &token_request(
            &st.host,
            Some(&st.origin),
            TOKEN_PATH,
            Some(&st.pair_code),
            br#"{"role":"device"}"#,
        ),
    );
    assert_eq!(wrong_role.status, 400);

    // None of the rejected requests consumed the pairing code: exchange succeeds, replay fails.
    let token = st.pair_token();
    let replay = st.exchange_token(&st.pair_code);
    assert_eq!(replay.status, 401);
    assert_eq!(replay.json()["code"], json!(4013));

    // WebSocket upgrade guards: no/invalid bearer, missing/bad Origin, query string, bad Host.
    let (_, no_bearer) = st.ws_connect_raw(Some(&st.origin), None, WS_PATH, None);
    assert_eq!(no_bearer.status, 401);
    let (_, bad_bearer) = st.ws_connect_raw(Some(&st.origin), Some("not-a-token"), WS_PATH, None);
    assert_eq!(bad_bearer.status, 401);
    let (_, bad_origin) =
        st.ws_connect_raw(Some("https://evil.example"), Some(&token), WS_PATH, None);
    assert_eq!(bad_origin.status, 403);
    assert_eq!(bad_origin.json()["code"], json!(1003));
    let (_, no_origin) = st.ws_connect_raw(None, Some(&token), WS_PATH, None);
    assert_eq!(no_origin.status, 403);
    let (_, cross_family_ws) = st.ws_connect_raw(Some(&v6_origin), Some(&token), WS_PATH, None);
    assert_eq!(cross_family_ws.status, 403);
    let (_, ws_query) = st.ws_connect_raw(
        Some(&st.origin),
        Some(&token),
        &format!("{WS_PATH}?ticket=abc"),
        None,
    );
    assert_eq!(ws_query.status, 400);
    assert_eq!(ws_query.json()["code"], json!(1001));
    let (_, ws_bad_host) = st.ws_connect_raw(
        Some(&st.origin),
        Some(&token),
        WS_PATH,
        Some("evil.example"),
    );
    assert_eq!(ws_bad_host.status, 400);

    // Frames before auth_init are rejected and close the socket with 4013.
    let mut unauth = st.ws_open(&token);
    unauth.send(&ws_text_frame(&json!({"type": "data", "payload": {}})));
    let error = unauth.read_ws_text();
    assert_eq!(error["type"], json!("error"));
    assert_eq!(error["code"], json!("WRONG_PARAM"));
    let (_, close_code) = unauth.read_ws_until_close();
    assert_eq!(close_code, Some(4013));
    assert_eq!(st.runtime.status_json()["status"], json!("running"));

    // Wrong device_sid → auth_failed error frame + close 4004; session remains unpaired/inactive.
    let mut wrong_sid = st.ws_open(&token);
    wrong_sid.send(&ws_text_frame(&json!({
        "type": "auth_init",
        "device_sid": "not-this-session"
    })));
    let error = wrong_sid.read_ws_text();
    assert_eq!(error["type"], json!("error"));
    assert_eq!(error["code"], json!("AUTH_FAILED"));
    let (_, close_code) = wrong_sid.read_ws_until_close();
    assert_eq!(close_code, Some(4004));
    assert_eq!(st.runtime.status_json()["status"], json!("running"));

    // A valid auth_init still connects afterwards with the same token.
    let mut conn = st.ws_open(&token);
    st.authenticate(&mut conn);
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    let _ = conn.send_close_and_expect_close(1000);
    wait_until(|| st.runtime.status_json()["status"] == json!("running"));
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rate_limit_after_ten_failed_pairing_attempts_returns_429() {
    let st = start_runtime();
    for attempt in 0..10 {
        let response = st.exchange_token(WRONG_PAIR_CODE);
        assert_eq!(response.status, 401, "attempt {attempt}");
        assert_eq!(response.json()["code"], json!(4013));
    }
    // The 11th attempt is rate-limited even with the correct pairing code.
    let locked = st.exchange_token(&st.pair_code);
    assert_eq!(locked.status, 429);
    let body = locked.json();
    assert_eq!(body["code"], json!(4013));
    assert!(body["msg"]
        .as_str()
        .unwrap()
        .contains("too many failed pairing attempts"));
    let again = st.exchange_token(&st.pair_code);
    assert_eq!(again.status, 429);

    // The live session is untouched until the user stops it.
    assert_eq!(st.runtime.status_json()["status"], json!("running"));
    assert_eq!(status_events(&st.events).len(), 1);
    assert!(st.runtime.is_running());
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn repeated_start_rejected_and_live_session_untouched() {
    let st = start_runtime();
    let (token, mut conn) = st.pair_and_connect();
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    let events_before = status_events(&st.events).len();
    let session_before = st.start["sessionId"].clone();
    let connect_url_before = st.start["connectUrl"].clone();

    let error = st.runtime.start(StartContext::new("C:/other")).unwrap_err();
    assert_eq!(error, "web remote control session is already running");
    assert_eq!(st.runtime.status_json()["status"], json!("active"));
    assert_eq!(st.runtime.status_json()["sessionId"], session_before);
    assert_eq!(status_events(&st.events).len(), events_before);

    // The existing terminal still works and was not disconnected.
    conn.send(&ws_text_frame(&json!({"type": "pair_status_query"})));
    let ack = conn.read_ws_text();
    assert_eq!(ack["type"], json!("pair_status_ack"));
    let _ = conn.send_close_and_expect_close(1000);
    wait_until(|| st.runtime.status_json()["status"] == json!("running"));

    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
    let restarted = st.runtime.start(StartContext::new("C:/other")).unwrap();
    assert_eq!(restarted["status"], json!("running"));
    assert_ne!(restarted["sessionId"], session_before);
    assert_ne!(restarted["connectUrl"], connect_url_before);

    let new_port = st.runtime.bound_port().unwrap();
    let new_addr = SocketAddr::from(([127, 0, 0, 1], new_port));
    let new_host = format!("127.0.0.1:{new_port}");
    let new_origin = format!("http://{new_host}");
    let new_connect = restarted["connectUrl"].as_str().unwrap();
    let new_code = extract_pair_code(new_connect).expect("new pairing code");
    assert_ne!(new_code, st.pair_code);

    // Old pairing code and old session token are rejected by the new session.
    let old_code = exchange_token_at(new_addr, &new_host, &new_origin, &st.pair_code);
    assert_eq!(old_code.status, 401);
    assert_eq!(old_code.json()["code"], json!(4013));
    let (_, old_token_upgrade) = ws_upgrade_at(
        new_addr,
        &new_host,
        Some(&new_origin),
        Some(&token),
        WS_PATH,
    );
    assert_eq!(old_token_upgrade.status, 401);

    // The fresh pairing code works.
    let fresh = exchange_token_at(new_addr, &new_host, &new_origin, &new_code);
    assert_eq!(fresh.status, 200);
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn stop_closes_terminal_revokes_and_emits_final_idle() {
    let st = start_runtime();
    let (token, mut conn) = st.pair_and_connect();
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    let port = st.port;

    let runtime = Arc::clone(&st.runtime);
    let stop_thread = std::thread::spawn(move || runtime.stop());
    let (frames, close_code) = conn.read_ws_until_close();
    assert!(
        frames.is_empty(),
        "unexpected frames before close: {frames:?}"
    );
    assert_eq!(close_code, Some(4010));
    let stopped = stop_thread.join().expect("stop thread").expect("stop ok");
    assert_eq!(stopped, json!({"status":"idle"}));
    assert_eq!(st.runtime.status_json(), json!({"status":"idle"}));
    assert_eq!(st.runtime.state(), RemoteState::Idle);
    assert!(!st.runtime.is_running());
    assert_eq!(st.runtime.bound_port(), None);

    let events = status_events(&st.events);
    assert_eq!(events.len(), 3, "events: {events:?}");
    assert_eq!(events[0]["status"], json!("running"));
    assert_eq!(events[1]["status"], json!("active"));
    assert_eq!(events[2], json!({"status":"idle"}));

    // Second stop is idempotent and emits nothing.
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
    assert_eq!(status_events(&st.events).len(), 3);

    // The listener socket is really closed after stop.
    assert!(
        TcpStream::connect_timeout(&st.addr, Duration::from_millis(500)).is_err(),
        "loopback listener must be closed after stop"
    );

    // Restart on a new ephemeral port succeeds; old credentials are rejected by the new session.
    let restarted = st
        .runtime
        .start(StartContext::new("C:/work/again"))
        .unwrap();
    assert_eq!(restarted["status"], json!("running"));
    assert!(st.runtime.is_running());
    let new_port = st.runtime.bound_port().unwrap();
    assert_ne!(new_port, port);
    let new_addr = SocketAddr::from(([127, 0, 0, 1], new_port));
    let new_host = format!("127.0.0.1:{new_port}");
    let new_origin = format!("http://{new_host}");
    let old_code = exchange_token_at(new_addr, &new_host, &new_origin, &st.pair_code);
    assert_eq!(old_code.status, 401);
    assert_eq!(old_code.json()["code"], json!(4013));
    let (_, old_token_upgrade) = ws_upgrade_at(
        new_addr,
        &new_host,
        Some(&new_origin),
        Some(&token),
        WS_PATH,
    );
    assert_eq!(old_token_upgrade.status, 401);
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn port_in_use_fails_explicitly_and_keeps_idle() {
    let blocker = TcpListener::bind("127.0.0.1:0").expect("bind blocker");
    let port = blocker.local_addr().unwrap().port();
    let (runtime, events) = spawn_runtime(
        port,
        RemoteLimits::default(),
        WebRemoteServerOverrides::default(),
    );

    let error = runtime
        .start(StartContext::new("C:/work/project"))
        .unwrap_err();
    assert!(
        error.contains("failed to bind"),
        "unexpected error: {error}"
    );
    assert!(
        error.contains(&format!("127.0.0.1:{port}")),
        "unexpected error: {error}"
    );
    assert_eq!(error.lines().count(), 1);
    assert_eq!(runtime.status_json(), json!({"status":"idle"}));
    assert_eq!(runtime.state(), RemoteState::Idle);
    assert!(!runtime.is_running());
    assert_eq!(runtime.bound_port(), None);
    assert!(status_events(&events).is_empty());

    drop(blocker);
    // Retry once the port is free: the same runtime starts successfully on the fixed port.
    let started = runtime.start(StartContext::new("C:/work/project")).unwrap();
    assert_eq!(started["status"], json!("running"));
    let connect_url = started["connectUrl"].as_str().unwrap();
    assert!(connect_url.starts_with(&format!("http://127.0.0.1:{port}/remote#pair=")));
    assert_eq!(status_events(&events).len(), 1);
    assert_eq!(runtime.bound_port(), Some(port));
    assert_eq!(runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn auth_required_blocks_start_and_auth_loss_tears_down_active_session() {
    let st = start_runtime();
    let (token, mut conn) = st.pair_and_connect();
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));

    let auth_status = st.runtime.apply_auth_state(false).unwrap();
    assert_eq!(auth_status, json!({"status":"auth-required"}));
    assert_eq!(st.runtime.state(), RemoteState::AuthRequired);
    assert_eq!(st.runtime.status_json(), json!({"status":"auth-required"}));
    assert!(!st.runtime.is_running());
    assert_eq!(st.runtime.bound_port(), None);

    let (_, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4010));

    let events = status_events(&st.events);
    assert_eq!(events.last().unwrap(), &json!({"status":"auth-required"}));
    // Once `auth-required` is emitted no stale running/idle snapshot follows.
    if let Some(index) = events
        .iter()
        .position(|payload| payload["status"] == json!("auth-required"))
    {
        assert!(events[index..]
            .iter()
            .all(|payload| payload["status"] == json!("auth-required")));
    }

    // The listener is released after auth loss.
    assert!(
        TcpStream::connect_timeout(&st.addr, Duration::from_millis(500)).is_err(),
        "loopback listener must be closed after auth loss"
    );

    // Start is refused while signed out; stop preserves the signed-out lock; no new event.
    let events_before = status_events(&st.events).len();
    assert_eq!(
        st.runtime
            .start(StartContext::new("C:/work/project"))
            .unwrap_err(),
        "remote auth is required"
    );
    assert_eq!(
        st.runtime.stop().unwrap(),
        json!({"status":"auth-required"})
    );
    assert_eq!(st.runtime.state(), RemoteState::AuthRequired);
    assert_eq!(status_events(&st.events).len(), events_before);

    // Signed-in restores idle and allows a fresh session; the old token stays invalid.
    assert_eq!(
        st.runtime.apply_auth_state(true).unwrap(),
        json!({"status":"idle"})
    );
    let restarted = st
        .runtime
        .start(StartContext::new("C:/work/project"))
        .unwrap();
    assert_eq!(restarted["status"], json!("running"));
    let new_port = st.runtime.bound_port().unwrap();
    let new_addr = SocketAddr::from(([127, 0, 0, 1], new_port));
    let new_host = format!("127.0.0.1:{new_port}");
    let new_origin = format!("http://{new_host}");
    let new_code = extract_pair_code(restarted["connectUrl"].as_str().unwrap()).unwrap();
    let exchanged = exchange_token_at(new_addr, &new_host, &new_origin, &new_code);
    assert_eq!(exchanged.status, 200);
    let (_, old_token_upgrade) = ws_upgrade_at(
        new_addr,
        &new_host,
        Some(&new_origin),
        Some(&token),
        WS_PATH,
    );
    assert_eq!(old_token_upgrade.status, 401);
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));

    // Auth loss from idle (no server) lands in auth-required and blocks start as well.
    let (runtime, events) = spawn_runtime(
        0,
        RemoteLimits::default(),
        WebRemoteServerOverrides::default(),
    );
    assert_eq!(
        runtime.apply_auth_state(false).unwrap(),
        json!({"status":"auth-required"})
    );
    assert_eq!(
        status_events(&events),
        vec![json!({"status":"auth-required"})]
    );
    assert_eq!(
        runtime
            .start(StartContext::new("C:/work/project"))
            .unwrap_err(),
        "remote auth is required"
    );
    assert_eq!(
        runtime.apply_auth_state(true).unwrap(),
        json!({"status":"idle"})
    );
    assert_eq!(
        status_events(&events).last().unwrap(),
        &json!({"status":"idle"})
    );
}

#[test]
fn concurrent_start_and_stop_are_serialized() {
    // Concurrent starts: exactly one wins, the other gets an explicit "already running" error.
    let (runtime, _events) = spawn_runtime(
        0,
        RemoteLimits::default(),
        WebRemoteServerOverrides::default(),
    );
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|index| {
            let runtime = Arc::clone(&runtime);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                runtime.start(StartContext::new(format!("C:/work/{index}")))
            })
        })
        .collect();
    let outcomes: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("start thread"))
        .collect();
    let successes = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    let failures = outcomes.iter().filter(|outcome| outcome.is_err()).count();
    assert_eq!(successes, 1, "outcomes: {outcomes:?}");
    assert_eq!(failures, 1, "outcomes: {outcomes:?}");
    let error = outcomes
        .iter()
        .find_map(|outcome| outcome.as_ref().err())
        .expect("one start must fail");
    assert_eq!(error, "web remote control session is already running");
    assert!(runtime.is_running());
    assert_eq!(runtime.stop().unwrap(), json!({"status":"idle"}));
    assert_eq!(runtime.status_json(), json!({"status":"idle"}));

    // Concurrent stop + start on an active session never deadlocks or panics.
    let st = start_runtime();
    let (_, mut conn) = st.pair_and_connect();
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    let barrier = Arc::new(Barrier::new(2));
    let stop_runtime = Arc::clone(&st.runtime);
    let stop_barrier = Arc::clone(&barrier);
    let stopper = std::thread::spawn(move || {
        stop_barrier.wait();
        stop_runtime.stop()
    });
    let start_runtime = Arc::clone(&st.runtime);
    let start_barrier = Arc::clone(&barrier);
    let starter = std::thread::spawn(move || {
        start_barrier.wait();
        start_runtime.start(StartContext::new("C:/work/new"))
    });
    stopper
        .join()
        .expect("stop thread")
        .expect("stop must not fail");
    let start_result = starter.join().expect("start thread");
    match start_result {
        Ok(value) => assert_eq!(value["status"], json!("running")),
        Err(error) => assert!(
            error == "web remote control is stopping; retry shortly"
                || error == "web remote control session is already running",
            "unexpected concurrent start error: {error}"
        ),
    }
    let final_status = st.runtime.status_json()["status"].clone();
    assert!(
        final_status == json!("idle") || final_status == json!("running"),
        "unexpected final status: {final_status}"
    );
    let (_, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4010));
    if final_status == json!("running") {
        assert!(st.runtime.is_running());
        assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
    }

    // Repeated start/stop cycles on a fixed port do not leak the listener.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixed_port = listener.local_addr().unwrap().port();
    drop(listener);
    let (fixed_runtime, _events) = spawn_runtime(
        fixed_port,
        RemoteLimits::default(),
        WebRemoteServerOverrides::default(),
    );
    for cycle in 0..5 {
        let started = fixed_runtime
            .start(StartContext::new("C:/work/cycle"))
            .unwrap_or_else(|error| panic!("cycle {cycle}: {error}"));
        assert_eq!(started["status"], json!("running"));
        assert_eq!(fixed_runtime.bound_port(), Some(fixed_port));
        assert_eq!(fixed_runtime.stop().unwrap(), json!({"status":"idle"}));
    }
    let probe = TcpListener::bind(("127.0.0.1", fixed_port));
    assert!(probe.is_ok(), "port leaked after start/stop cycles");
    drop(probe);
}

#[test]
fn window_and_exit_shutdown_hooks_clean_up() {
    // shutdown_blocking behaves like stop and releases the listener.
    let st = start_runtime();
    let (_, mut conn) = st.pair_and_connect();
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    st.runtime.shutdown_blocking();
    assert_eq!(st.runtime.status_json(), json!({"status":"idle"}));
    assert!(!st.runtime.is_running());
    let (_, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4010));
    assert!(TcpStream::connect_timeout(&st.addr, Duration::from_millis(500)).is_err());

    // shutdown_async stops on a worker thread (window destroyed path).
    let st = start_runtime();
    let (_, mut conn) = st.pair_and_connect();
    wait_until(|| st.runtime.status_json()["status"] == json!("active"));
    let port = st.port;
    st.runtime.shutdown_async();
    wait_until(|| st.runtime.status_json() == json!({"status":"idle"}));
    assert!(!st.runtime.is_running());
    let (_, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4010));
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    wait_until(|| TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());

    // Defensive Drop cleanup stops the server thread and releases the listener.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    {
        let (runtime, _events) = spawn_runtime(
            port,
            RemoteLimits::default(),
            WebRemoteServerOverrides::default(),
        );
        runtime
            .start(StartContext::new("C:/work/drop"))
            .expect("start before drop");
        assert!(runtime.is_running());
    }
    let rebound =
        TcpListener::bind(("127.0.0.1", port)).expect("listener must be released on drop");
    drop(rebound);
}

#[test]
fn bootstrap_and_workspace_list_payloads_reflect_synced_targets() {
    let st = start_runtime();
    let (token, mut conn) = st.pair_and_connect();
    st.wait_active();

    // Before any sync the list is empty, yet bootstrap still describes the live session.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "bootstrap-request",
            "requestId": "boot-empty",
            "terminalClientSessionId": "client-123",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(reply["witcode_type"], json!("bootstrap-response"));
    assert_eq!(reply["requestId"], json!("boot-empty"));
    assert_eq!(reply["success"], json!(true));
    let result = &reply["result"];
    assert_eq!(
        result["windowControlSessionId"],
        st.start["windowControlSessionId"]
    );
    assert_eq!(
        result["desktopAppVersion"],
        json!(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(result["workspaces"], json!([]));
    assert_eq!(
        result["initialViewState"]["activeWorkspaceKey"],
        json!("local:C:\\work\\project")
    );
    assert_eq!(result["initialViewState"]["activeTaskId"], json!("task-1"));
    assert!(result["initialViewState"]["updatedAt"].as_u64().is_some());
    let serialized = reply.to_string();
    assert!(!serialized.contains(&st.pair_code));
    assert!(!serialized.contains(&token));
    assert!(result.get("deviceToken").is_none());
    assert!(result.get("connectUrl").is_none());

    // Invalid bootstrap payloads fail explicitly and never echo unknown fields.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "bootstrap-request",
            "requestId": "boot-bad",
            "terminalClientSessionId": "bad sid",
            "extra": "leak",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "app-error",
            "requestId": "boot-bad",
            "reason": "unsupported-action",
            "error": "invalid bootstrap-request payload",
        })
    );
    assert!(!reply.to_string().contains("leak"));

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-list-request",
            "requestId": "list-bad",
            "extra": 1,
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "app-error",
            "requestId": "list-bad",
            "reason": "unsupported-action",
            "error": "invalid workspace-list-request payload",
        })
    );

    // Syncing a changed list pushes workspace-list-updated to the connected terminal.
    let targets = json!([
        local_target(
            "C:\\work\\project",
            Some("local:C:\\work\\project"),
            "Project"
        ),
        remote_target(
            "/remote/demo",
            Some("remote:demo"),
            Some("rs-1"),
            "Remote Demo"
        ),
    ]);
    st.sync_workspaces(&targets);
    let pushed = read_data(&mut conn);
    assert_eq!(pushed["witcode_type"], json!("workspace-list-updated"));
    assert_eq!(pushed["result"]["workspaces"], targets);
    assert_eq!(
        pushed["result"]["activeWorkspaceKey"],
        json!("local:C:\\work\\project")
    );
    assert_eq!(pushed["result"]["activeTaskId"], json!("task-1"));
    assert!(pushed.get("requestId").is_none());

    send_data(
        &mut conn,
        json!({
            "witcode_type": "bootstrap-request",
            "requestId": "boot-synced",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(reply["witcode_type"], json!("bootstrap-response"));
    assert_eq!(reply["requestId"], json!("boot-synced"));
    assert_eq!(reply["result"]["workspaces"], targets);
    let serialized = reply.to_string();
    assert!(!serialized.contains(&st.pair_code));
    assert!(!serialized.contains(&token));

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-list-request",
            "requestId": "list-synced",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(reply["witcode_type"], json!("workspace-list-response"));
    assert_eq!(reply["requestId"], json!("list-synced"));
    assert_eq!(reply["success"], json!(true));
    assert_eq!(reply["result"]["workspaces"], targets);
    assert_eq!(
        reply["result"]["activeWorkspaceKey"],
        json!("local:C:\\work\\project")
    );
    assert_eq!(reply["result"]["activeTaskId"], json!("task-1"));

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn workspace_list_updated_pushed_only_on_change_to_connected_terminal() {
    let st = start_runtime();
    let (token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let first = json!([local_target("C:\\work\\a", Some("local:a"), "A")]);
    st.sync_workspaces(&first);
    let pushed = read_data(&mut conn);
    assert_eq!(pushed["witcode_type"], json!("workspace-list-updated"));
    assert_eq!(pushed["result"]["workspaces"], first);
    assert_eq!(
        pushed["result"]["activeWorkspaceKey"],
        json!("local:C:\\work\\project")
    );

    // Re-syncing an identical list must not push again.
    st.sync_workspaces(&first);
    let probe = workspace_list_probe(&mut conn, "after-identical");
    assert_eq!(probe["result"]["workspaces"], first);

    let second = json!([
        local_target("C:\\work\\a", Some("local:a"), "A"),
        local_target("C:\\work\\b", None, "B"),
    ]);
    st.sync_workspaces(&second);
    let pushed = read_data(&mut conn);
    assert_eq!(pushed["witcode_type"], json!("workspace-list-updated"));
    assert_eq!(pushed["result"]["workspaces"], second);

    // Disconnecting clears the active terminal; syncing while no terminal is connected is a
    // silent success, and the next connection sees the stored list without a stale push.
    let close_code = conn.send_close_and_expect_close(1000);
    assert_eq!(close_code, Some(1000));
    st.wait_running();
    let third = json!([local_target("C:\\work\\c", Some("local:c"), "C")]);
    st.sync_workspaces(&third);
    let mut conn = st.ws_open(&token);
    st.authenticate(&mut conn);
    st.wait_active();
    let probe = workspace_list_probe(&mut conn, "after-reconnect");
    assert_eq!(probe["result"]["workspaces"], third);

    // The unchanged stored list on the new connection is still not re-pushed.
    st.sync_workspaces(&third);
    let probe = workspace_list_probe(&mut conn, "after-same-reconnect");
    assert_eq!(probe["result"]["workspaces"], third);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn unknown_requests_get_app_error_and_non_requests_ignored() {
    let st = start_runtime();
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    for (payload, expected) in [
        (
            json!({"witcode_type": "future-request", "requestId": "f1"}),
            json!({
                "witcode_type": "app-error",
                "requestId": "f1",
                "reason": "unsupported-action",
                "error": UNSUPPORTED_PAYLOAD_ERROR,
            }),
        ),
        (
            json!({"witcode_type": "another-request", "requestId": "f2", "anything": true}),
            json!({
                "witcode_type": "app-error",
                "requestId": "f2",
                "reason": "unsupported-action",
                "error": UNSUPPORTED_PAYLOAD_ERROR,
            }),
        ),
        (
            json!({"witcode_type": "workspace-bridge-open", "requestId": "b1"}),
            json!({
                "witcode_type": "app-error",
                "requestId": "b1",
                "reason": "unsupported-action",
                "error": UNSUPPORTED_PAYLOAD_ERROR,
            }),
        ),
    ] {
        send_data(&mut conn, payload);
        assert_eq!(read_data(&mut conn), expected);
    }

    // Request-shaped payloads without a usable requestId are ignored (no error frame).
    for payload in [
        json!({"witcode_type": "bootstrap-request"}),
        json!({"witcode_type": "bootstrap-request", "requestId": ""}),
        json!({"witcode_type": "bootstrap-request", "requestId": "   "}),
        json!({"witcode_type": "bootstrap-request", "requestId": 123}),
        json!({"witcode_type": "bootstrap-request", "requestId": "x".repeat(129)}),
        json!({"witcode_type": "future-request"}),
        json!({"witcode_type": "workspace-bridge-open", "requestId": "   "}),
    ] {
        send_data(&mut conn, payload);
    }

    // Non-request payloads and malformed containers are ignored without panicking.
    for payload in [
        json!({"witcode_type": "bootstrap-response", "requestId": "ignored", "success": true}),
        json!({"witcode_type": "platform-response", "requestId": "ignored", "success": true}),
        json!({"witcode_type": "mobile-view-state-update", "viewState": {}}),
        json!({"witcode_type": "rpc-frame", "requestId": "ignored", "seq": 7}),
        json!({"witcode_type": "rpc-frame-ack", "seq": 8}),
        json!({"witcode_type": 123, "requestId": "ignored"}),
        json!({}),
        json!(["not", "an", "object"]),
        json!("not-an-object"),
    ] {
        send_data(&mut conn, payload);
    }
    let probe = workspace_list_probe(&mut conn, "probe-after-ignored");
    assert_eq!(probe["result"]["workspaces"], json!([]));

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn renderer_reconnect_bridge_roundtrip() {
    let st = start_runtime();
    let targets = json!([
        local_target("C:\\work\\project", Some("ws-key-1"), "Project"),
        local_target("C:\\work\\path-only", None, "Path Only"),
    ]);
    st.sync_workspaces(&targets);
    let (token, mut conn) = st.pair_and_connect();
    st.wait_active();

    // Success round-trip keyed by workspaceIdentity.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc1",
            "workspaceKey": "ws-key-1",
        }),
    );
    let event = st.wait_renderer_request("rc1");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT.to_owned(),
            json!({"requestId": "rc1", "workspaceKey": "ws-key-1"}),
        )
    );
    assert_eq!(st.renderer_events().len(), 1);
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc1",
            json!({"requestId": "rc1", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc1",
            "workspaceKey": "ws-key-1",
            "success": true,
        })
    );

    // Workspace key falls back to workspacePath when a target has no identity.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-path",
            "workspaceKey": "C:\\work\\path-only",
        }),
    );
    let event = st.wait_renderer_request("rc-path");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT.to_owned(),
            json!({"requestId": "rc-path", "workspaceKey": "C:\\work\\path-only"}),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-path",
            json!({"requestId": "rc-path", "workspaceKey": "C:\\work\\path-only", "success": true}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["success"], json!(true));
    assert_eq!(reply["workspaceKey"], json!("C:\\work\\path-only"));

    // TS failure fallback omits workspaceKey; the pending key is echoed back.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc2",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc2");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc2",
            json!({"requestId": "rc2", "success": false, "error": "reconnect failed"}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc2",
            "workspaceKey": "ws-key-1",
            "success": false,
            "error": "reconnect failed",
        })
    );

    // Error text is stripped of control characters and bounded.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-sanitize",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-sanitize");
    let raw_error = format!("\n\u{0007}{}  ", "x".repeat(400));
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-sanitize",
            json!({"requestId": "rc-sanitize", "success": false, "error": raw_error}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["success"], json!(false));
    let error = reply["error"].as_str().expect("error text");
    assert!(!error.chars().any(char::is_control));
    assert!(error.chars().count() <= 243);
    assert!(error.starts_with('x'));

    // Credential-shaped renderer errors are redacted across the full loopback path (L1).
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-redact",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-redact");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-redact",
            json!({
                "requestId": "rc-redact",
                "success": false,
                "error": "connect failed Authorization:Bearer secret-token; token = secret-value; password: \"hunter two\""
            }),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["success"], json!(false));
    let error = reply["error"].as_str().expect("error text");
    for secret in ["secret-token", "secret-value", "hunter", "two"] {
        assert!(!error.contains(secret), "leaked {secret:?} in {error:?}");
    }
    assert!(error.contains("[redacted]"), "unexpected error: {error:?}");

    // Invalid renderer results are rebuilt into explicit contract failures.
    for (request_id, response) in [
        (
            "rc-bad-extra",
            json!({"requestId": "rc-bad-extra", "workspaceKey": "ws-key-1", "success": true, "extra": 1}),
        ),
        (
            "rc-bad-id",
            json!({"requestId": "someone-else", "workspaceKey": "ws-key-1", "success": true}),
        ),
        (
            "rc-bad-key",
            json!({"requestId": "rc-bad-key", "workspaceKey": "other", "success": true}),
        ),
        (
            "rc-bad-success",
            json!({"requestId": "rc-bad-success", "workspaceKey": "ws-key-1"}),
        ),
        (
            "rc-bad-success-type",
            json!({"requestId": "rc-bad-success-type", "workspaceKey": "ws-key-1", "success": "true"}),
        ),
        (
            "rc-bad-error-on-success",
            json!({"requestId": "rc-bad-error-on-success", "workspaceKey": "ws-key-1", "success": true, "error": "no"}),
        ),
        (
            "rc-bad-fail-key",
            json!({"requestId": "rc-bad-fail-key", "workspaceKey": "other", "success": false, "error": "x"}),
        ),
        (
            "rc-bad-fail-no-error",
            json!({"requestId": "rc-bad-fail-no-error", "workspaceKey": "ws-key-1", "success": false}),
        ),
        ("rc-bad-string", json!("nope")),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "workspace-reconnect-request",
                "requestId": request_id,
                "workspaceKey": "ws-key-1",
            }),
        );
        st.wait_renderer_request(request_id);
        st.runtime
            .complete_renderer_response(
                WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
                request_id,
                response,
            )
            .unwrap();
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "workspace-reconnect-response",
                "requestId": request_id,
                "workspaceKey": "ws-key-1",
                "success": false,
                "error": "renderer returned an invalid response",
            }),
            "{request_id}"
        );
    }

    // Unknown workspace keys and invalid request shapes fail without emitting renderer events.
    let events_before = st.renderer_events().len();
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-unknown",
            "workspaceKey": "not-synced",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc-unknown",
            "workspaceKey": "not-synced",
            "success": false,
            "error": "workspace is not available",
        })
    );
    for (request_id, payload) in [
        (
            "rc-missing-key",
            json!({"witcode_type": "workspace-reconnect-request", "requestId": "rc-missing-key"}),
        ),
        (
            "rc-bad-key-type",
            json!({"witcode_type": "workspace-reconnect-request", "requestId": "rc-bad-key-type", "workspaceKey": 7}),
        ),
        (
            "rc-blank-key",
            json!({"witcode_type": "workspace-reconnect-request", "requestId": "rc-blank-key", "workspaceKey": "   "}),
        ),
    ] {
        send_data(&mut conn, payload);
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "app-error",
                "requestId": request_id,
                "reason": "unsupported-action",
                "error": "invalid workspace-reconnect-request payload",
            }),
            "{request_id}"
        );
    }
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-extra",
            "workspaceKey": "ws-key-1",
            "extra": "ignored-field",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc-extra",
            "workspaceKey": "ws-key-1",
            "success": false,
            "error": "invalid workspace-reconnect-request payload",
        })
    );
    assert!(!reply.to_string().contains("ignored-field"));
    assert_eq!(st.renderer_events().len(), events_before);

    // Only the two renderer events are accepted by the response bridge; empty ids no-op.
    assert_eq!(
        st.runtime
            .complete_renderer_response("onUnrelatedPlatformEvent", "rc1", json!({}))
            .unwrap_err(),
        "unsupported web remote control renderer event"
    );
    assert!(st
        .runtime
        .complete_renderer_response(WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT, "", json!({}))
        .is_ok());

    // A mismatched event kind does not consume the pending reconnect request.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-mismatch",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-mismatch");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "rc-mismatch",
            json!({"requestId": "rc-mismatch", "success": true}),
        )
        .unwrap();
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-mismatch",
            json!({"requestId": "rc-mismatch", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["requestId"], json!("rc-mismatch"));
    assert_eq!(reply["success"], json!(true));

    // Duplicate pending request ids fail without overwriting the first pending entry.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-dup",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-dup");
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-dup",
            "workspaceKey": "ws-key-1",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc-dup",
            "workspaceKey": "ws-key-1",
            "success": false,
            "error": "duplicate pending renderer request",
        })
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-dup",
            json!({"requestId": "rc-dup", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["requestId"], json!("rc-dup"));
    assert_eq!(reply["success"], json!(true));

    // Duplicate and unknown completions are idempotent no-ops that never send frames.
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-dup",
            json!({"requestId": "rc-dup", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let probe = workspace_list_probe(&mut conn, "after-duplicate-completion");
    assert_eq!(probe["requestId"], json!("after-duplicate-completion"));
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "never-registered",
            json!({"requestId": "never-registered", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let probe = workspace_list_probe(&mut conn, "after-unknown-completion");
    assert_eq!(probe["requestId"], json!("after-unknown-completion"));

    // Terminal disconnect clears pending entries; reconnecting on the same token stays clean.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-disconnect",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-disconnect");
    let close_code = conn.send_close_and_expect_close(1000);
    assert_eq!(close_code, Some(1000));
    st.wait_running();
    let mut conn = st.ws_open(&token);
    st.authenticate(&mut conn);
    st.wait_active();
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-disconnect",
            json!({"requestId": "rc-disconnect", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let probe = workspace_list_probe(&mut conn, "after-disconnect-cleanup");
    assert_eq!(probe["requestId"], json!("after-disconnect-cleanup"));

    // Stop clears pending entries and closes the terminal without any late response frame.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-stop",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-stop");
    let runtime = Arc::clone(&st.runtime);
    let stopper = std::thread::spawn(move || runtime.stop());
    let (frames, close_code) = conn.read_ws_until_close();
    assert!(
        frames.is_empty(),
        "unexpected frames before close: {frames:?}"
    );
    assert_eq!(close_code, Some(4010));
    assert_eq!(
        stopper.join().expect("stop thread").unwrap(),
        json!({"status": "idle"})
    );
    assert!(st
        .runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-stop",
            json!({"requestId": "rc-stop", "workspaceKey": "ws-key-1", "success": true}),
        )
        .is_ok());
}

#[test]
fn renderer_action_workspace_create_validation_and_roundtrip() {
    let st = start_runtime();
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let too_long_name = "n".repeat(256);
    let invalid_cases = [
        (
            "wc-empty",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-empty", "name": "   "}),
            "Workspace name is required.",
        ),
        (
            "wc-slash",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-slash", "name": "a/b"}),
            "Workspace name cannot contain path separators.",
        ),
        (
            "wc-backslash",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-backslash", "name": "a\\b"}),
            "Workspace name cannot contain path separators.",
        ),
        (
            "wc-dot",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-dot", "name": "."}),
            "Workspace name is invalid.",
        ),
        (
            "wc-dotdot",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-dotdot", "name": ".."}),
            "Workspace name is invalid.",
        ),
        (
            "wc-long",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-long", "name": too_long_name}),
            "Workspace name is too long.",
        ),
        (
            "wc-extra",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-extra", "name": "Demo", "ignored-field": 1}),
            "invalid workspace-create-request payload",
        ),
        (
            "wc-missing",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-missing"}),
            "invalid workspace-create-request payload",
        ),
        (
            "wc-non-string",
            json!({"witcode_type": "workspace-create-request", "requestId": "wc-non-string", "name": 7}),
            "invalid workspace-create-request payload",
        ),
    ];
    let events_before = st.renderer_events().len();
    for (request_id, payload, expected_error) in invalid_cases {
        send_data(&mut conn, payload);
        let reply = read_data(&mut conn);
        assert_eq!(
            reply,
            json!({
                "witcode_type": "workspace-create-response",
                "requestId": request_id,
                "success": false,
                "error": expected_error,
            }),
            "{request_id}"
        );
        assert!(!reply.to_string().contains("ignored-field"));
    }
    assert_eq!(st.renderer_events().len(), events_before);

    // Valid request trims the name, emits the renderer action and maps a full success result.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-create-request",
            "requestId": "wc1",
            "name": "  demo project  ",
        }),
    );
    let event = st.wait_renderer_request("wc1");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT.to_owned(),
            json!({
                "requestId": "wc1",
                "kind": "workspace-create",
                "name": "demo project",
            }),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc1",
            json!({
                "requestId": "wc1",
                "success": true,
                "workspacePath": "C:\\Users\\x\\WitCodeProject\\demo",
                "projectId": "p1",
                "hostId": "h1",
            }),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "wc1",
            "success": true,
            "workspacePath": "C:\\Users\\x\\WitCodeProject\\demo",
            "workspaceKey": "C:\\Users\\x\\WitCodeProject\\demo",
            "projectId": "p1",
            "hostId": "h1",
        })
    );

    // Minimal success omits absent optional fields.
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-create-request", "requestId": "wc2", "name": "Minimal"}),
    );
    st.wait_renderer_request("wc2");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc2",
            json!({"requestId": "wc2", "success": true, "workspacePath": "C:\\work\\minimal"}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "wc2",
            "success": true,
            "workspacePath": "C:\\work\\minimal",
            "workspaceKey": "C:\\work\\minimal",
        })
    );

    // Renderer failures map to success:false and sanitize error text.
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-create-request", "requestId": "wc3", "name": "Fail"}),
    );
    st.wait_renderer_request("wc3");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc3",
            json!({"requestId": "wc3", "success": false, "error": "disk full"}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "wc3",
            "success": false,
            "error": "disk full",
        })
    );
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-create-request", "requestId": "wc-sanitize", "name": "Sanitize"}),
    );
    st.wait_renderer_request("wc-sanitize");
    let raw_error = format!("\n\u{0007}{}  ", "z".repeat(400));
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc-sanitize",
            json!({"requestId": "wc-sanitize", "success": false, "error": raw_error}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["success"], json!(false));
    assert!(reply.get("workspacePath").is_none());
    let error = reply["error"].as_str().expect("error text");
    assert!(!error.chars().any(char::is_control));
    assert!(error.chars().count() <= 243);
    assert!(error.starts_with('z'));

    // Invalid renderer results never yield success and are rebuilt with a bounded error.
    for (request_id, response) in [
        (
            "wc-bad-missing-path",
            json!({"requestId": "wc-bad-missing-path", "success": true}),
        ),
        (
            "wc-bad-blank-path",
            json!({"requestId": "wc-bad-blank-path", "success": true, "workspacePath": "   "}),
        ),
        (
            "wc-bad-numeric-path",
            json!({"requestId": "wc-bad-numeric-path", "success": true, "workspacePath": 7}),
        ),
        (
            "wc-bad-extra",
            json!({"requestId": "wc-bad-extra", "success": true, "workspacePath": "C:\\work\\x", "extra": 1}),
        ),
        (
            "wc-bad-success-error",
            json!({"requestId": "wc-bad-success-error", "success": true, "workspacePath": "C:\\work\\x", "error": "no"}),
        ),
        (
            "wc-bad-fail-path",
            json!({"requestId": "wc-bad-fail-path", "success": false, "workspacePath": "C:\\work\\x", "error": "no"}),
        ),
        (
            "wc-bad-overlong",
            json!({"requestId": "wc-bad-overlong", "success": true, "workspacePath": "p".repeat(4097)}),
        ),
        (
            "wc-bad-wrong-id",
            json!({"requestId": "other", "success": true, "workspacePath": "C:\\work\\x"}),
        ),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "workspace-create-request",
                "requestId": request_id,
                "name": "Demo",
            }),
        );
        st.wait_renderer_request(request_id);
        st.runtime
            .complete_renderer_response(
                WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
                request_id,
                response,
            )
            .unwrap();
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "workspace-create-response",
                "requestId": request_id,
                "success": false,
                "error": "renderer returned an invalid response",
            }),
            "{request_id}"
        );
    }

    // A reconnect response for a pending action request does not consume it.
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-create-request", "requestId": "wc-mismatch", "name": "Mismatch"}),
    );
    st.wait_renderer_request("wc-mismatch");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "wc-mismatch",
            json!({"requestId": "wc-mismatch", "workspaceKey": "C:\\w", "success": true}),
        )
        .unwrap();
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc-mismatch",
            json!({"requestId": "wc-mismatch", "success": true, "workspacePath": "C:\\w"}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["requestId"], json!("wc-mismatch"));
    assert_eq!(reply["success"], json!(true));
    assert_eq!(reply["workspacePath"], json!("C:\\w"));

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn renderer_action_task_pin_archive_requires_synced_target_and_roundtrips() {
    let st = start_runtime();
    let targets = json!([
        local_target("C:\\work\\local", Some("local:id"), "Local"),
        remote_target("/remote/proj", Some("remote:id"), Some("rs-1"), "Remote"),
        remote_target("/remote/broken", Some("remote:broken"), None, "Broken"),
    ]);
    st.sync_workspaces(&targets);
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    // Unsynced, ambiguous or missing remote identity/session targets fail immediately.
    let unavailable_cases = [
        (
            "pin-missing-workspace",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-missing-workspace",
                "taskId": "t1",
                "workspacePath": "/missing",
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "pin-remote-no-identity",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-remote-no-identity",
                "taskId": "t1",
                "workspacePath": "/remote/proj",
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "pin-remote-wrong-identity",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-remote-wrong-identity",
                "taskId": "t1",
                "workspacePath": "/remote/proj",
                "workspaceIdentity": "remote:other",
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "pin-broken-remote",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-broken-remote",
                "taskId": "t1",
                "workspacePath": "/remote/broken",
                "workspaceIdentity": "remote:broken",
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "pin-local-wrong-identity",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-local-wrong-identity",
                "taskId": "t1",
                "workspacePath": "C:\\work\\local",
                "workspaceIdentity": "local:other",
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "archive-missing-workspace",
            json!({
                "witcode_type": "task-archive-request",
                "requestId": "archive-missing-workspace",
                "taskId": "t1",
                "workspacePath": "/missing",
            }),
            "task-archive-response",
        ),
    ];
    let events_before = st.renderer_events().len();
    for (request_id, payload, expected_type) in unavailable_cases {
        send_data(&mut conn, payload);
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": expected_type,
                "requestId": request_id,
                "taskId": "t1",
                "success": false,
                "error": "workspace is not available",
            }),
            "{request_id}"
        );
    }
    assert_eq!(st.renderer_events().len(), events_before);

    // Task id failures use app-error (the failure response requires a valid taskId).
    for (request_id, witcode_type) in [
        ("pin-missing-task", "task-pin-request"),
        ("archive-missing-task", "task-archive-request"),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": witcode_type,
                "requestId": request_id,
                "workspacePath": "C:\\work\\local",
                "pinned": true,
            }),
        );
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "app-error",
                "requestId": request_id,
                "reason": "unsupported-action",
                "error": format!("invalid {witcode_type} payload"),
            }),
            "{request_id}"
        );
    }
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-pin-request",
            "requestId": "pin-long-task",
            "taskId": "t".repeat(513),
            "workspacePath": "C:\\work\\local",
            "pinned": true,
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "app-error",
            "requestId": "pin-long-task",
            "reason": "unsupported-action",
            "error": "invalid task-pin-request payload",
        })
    );

    // Field validation failures fail explicitly on the matching response type, no events.
    let invalid_field_cases = [
        (
            "pin-missing-path",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-missing-path",
                "taskId": "t1",
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "pin-missing-pinned",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-missing-pinned",
                "taskId": "t1",
                "workspacePath": "C:\\work\\local",
            }),
            "task-pin-response",
        ),
        (
            "pin-bad-pinned",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-bad-pinned",
                "taskId": "t1",
                "workspacePath": "C:\\work\\local",
                "pinned": "yes",
            }),
            "task-pin-response",
        ),
        (
            "pin-extra",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-extra",
                "taskId": "t1",
                "workspacePath": "C:\\work\\local",
                "pinned": true,
                "workspaceIdentity": "local:id",
                "extra": 1,
            }),
            "task-pin-response",
        ),
        (
            "pin-null-identity",
            json!({
                "witcode_type": "task-pin-request",
                "requestId": "pin-null-identity",
                "taskId": "t1",
                "workspacePath": "C:\\work\\local",
                "workspaceIdentity": null,
                "pinned": true,
            }),
            "task-pin-response",
        ),
        (
            "archive-bad-archived",
            json!({
                "witcode_type": "task-archive-request",
                "requestId": "archive-bad-archived",
                "taskId": "t1",
                "workspacePath": "C:\\work\\local",
                "archived": "yes",
            }),
            "task-archive-response",
        ),
    ];
    for (request_id, payload, expected_type) in invalid_field_cases {
        let expected_error = format!(
            "invalid {} payload",
            payload["witcode_type"].as_str().unwrap()
        );
        send_data(&mut conn, payload);
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": expected_type,
                "requestId": request_id,
                "taskId": "t1",
                "success": false,
                "error": expected_error,
            }),
            "{request_id}"
        );
    }
    assert_eq!(st.renderer_events().len(), events_before);

    // Local task-pin without workspaceIdentity succeeds and echoes only pending values.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-pin-request",
            "requestId": "tp1",
            "taskId": "task-1",
            "workspacePath": "C:\\work\\local",
            "pinned": true,
        }),
    );
    let event = st.wait_renderer_request("tp1");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT.to_owned(),
            json!({
                "requestId": "tp1",
                "kind": "task-pin",
                "taskId": "task-1",
                "workspacePath": "C:\\work\\local",
                "pinned": true,
            }),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "tp1",
            json!({
                "requestId": "tp1",
                "success": true,
                "workspacePath": "C:\\work\\local",
                "projectId": "p1",
            }),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-pin-response",
            "requestId": "tp1",
            "taskId": "task-1",
            "success": true,
            "pinned": true,
        })
    );

    // Remote target requires matching workspaceIdentity; renderer cannot override pinned.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-pin-request",
            "requestId": "tp2",
            "taskId": "task-2",
            "workspacePath": "/remote/proj",
            "workspaceIdentity": "remote:id",
            "pinned": false,
        }),
    );
    let event = st.wait_renderer_request("tp2");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT.to_owned(),
            json!({
                "requestId": "tp2",
                "kind": "task-pin",
                "taskId": "task-2",
                "workspacePath": "/remote/proj",
                "workspaceIdentity": "remote:id",
                "pinned": false,
            }),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "tp2",
            json!({"requestId": "tp2", "success": true}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-pin-response",
            "requestId": "tp2",
            "taskId": "task-2",
            "success": true,
            "pinned": false,
        })
    );

    // Renderer failure and invalid results.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-pin-request",
            "requestId": "tp3",
            "taskId": "task-3",
            "workspacePath": "C:\\work\\local",
            "pinned": true,
        }),
    );
    st.wait_renderer_request("tp3");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "tp3",
            json!({"requestId": "tp3", "success": false, "error": "cannot pin"}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-pin-response",
            "requestId": "tp3",
            "taskId": "task-3",
            "success": false,
            "error": "cannot pin",
        })
    );
    for (request_id, response) in [
        (
            "tp-bad-success-error",
            json!({"requestId": "tp-bad-success-error", "success": true, "error": "x"}),
        ),
        (
            "tp-bad-pinned-field",
            json!({"requestId": "tp-bad-pinned-field", "success": true, "pinned": true}),
        ),
        (
            "tp-bad-fail-path",
            json!({"requestId": "tp-bad-fail-path", "success": false, "workspacePath": "C:\\work\\local", "error": "x"}),
        ),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "task-pin-request",
                "requestId": request_id,
                "taskId": "task-bad",
                "workspacePath": "C:\\work\\local",
                "pinned": true,
            }),
        );
        st.wait_renderer_request(request_id);
        st.runtime
            .complete_renderer_response(
                WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
                request_id,
                response,
            )
            .unwrap();
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "task-pin-response",
                "requestId": request_id,
                "taskId": "task-bad",
                "success": false,
                "error": "renderer returned an invalid response",
            }),
            "{request_id}"
        );
    }

    // Task archive defaults archived=true and echoes explicit values from the pending request.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-archive-request",
            "requestId": "ta1",
            "taskId": "task-a1",
            "workspacePath": "C:\\work\\local",
        }),
    );
    let event = st.wait_renderer_request("ta1");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT.to_owned(),
            json!({
                "requestId": "ta1",
                "kind": "task-archive",
                "taskId": "task-a1",
                "workspacePath": "C:\\work\\local",
                "archived": true,
            }),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "ta1",
            json!({"requestId": "ta1", "success": true}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-archive-response",
            "requestId": "ta1",
            "taskId": "task-a1",
            "success": true,
            "archived": true,
        })
    );
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-archive-request",
            "requestId": "ta2",
            "taskId": "task-a2",
            "workspacePath": "C:\\work\\local",
            "workspaceIdentity": "local:id",
            "archived": false,
        }),
    );
    let event = st.wait_renderer_request("ta2");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT.to_owned(),
            json!({
                "requestId": "ta2",
                "kind": "task-archive",
                "taskId": "task-a2",
                "workspacePath": "C:\\work\\local",
                "workspaceIdentity": "local:id",
                "archived": false,
            }),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "ta2",
            json!({"requestId": "ta2", "success": true}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-archive-response",
            "requestId": "ta2",
            "taskId": "task-a2",
            "success": true,
            "archived": false,
        })
    );
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-archive-request",
            "requestId": "ta3",
            "taskId": "task-a3",
            "workspacePath": "C:\\work\\local",
        }),
    );
    st.wait_renderer_request("ta3");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "ta3",
            json!({"requestId": "ta3", "success": false, "error": "locked"}),
        )
        .unwrap();
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-archive-response",
            "requestId": "ta3",
            "taskId": "task-a3",
            "success": false,
            "error": "locked",
        })
    );

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn renderer_timeouts_use_injected_pending_config() {
    let options = RuntimeOptions {
        pending: PendingConfig {
            reconnect_timeout: Duration::from_millis(60),
            renderer_action_timeout: Duration::from_millis(60),
            ..PendingConfig::default()
        },
        ..RuntimeOptions::default()
    };
    let st = start_runtime_with_options(options);
    let targets = json!([local_target(
        "C:\\work\\project",
        Some("ws-key-1"),
        "Project"
    )]);
    st.sync_workspaces(&targets);
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    // Reconnect timeout emits the contract failure with the pending workspace key.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-timeout",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-timeout");
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc-timeout",
            "workspaceKey": "ws-key-1",
            "success": false,
            "error": "workspace reconnect timed out",
        })
    );
    // Completing an expired request is a silent no-op.
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-timeout",
            json!({"requestId": "rc-timeout", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let probe = workspace_list_probe(&mut conn, "after-timeout-complete");
    assert_eq!(probe["requestId"], json!("after-timeout-complete"));

    // Renderer action timeout maps to workspace-create-response.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-create-request",
            "requestId": "wc-timeout",
            "name": "TimedOut",
        }),
    );
    st.wait_renderer_request("wc-timeout");
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "wc-timeout",
            "success": false,
            "error": "renderer action timed out",
        })
    );

    // Renderer action timeout maps to task-pin-response with the pending task id.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-pin-request",
            "requestId": "tp-timeout",
            "taskId": "task-9",
            "workspacePath": "C:\\work\\project",
            "workspaceIdentity": "ws-key-1",
            "pinned": true,
        }),
    );
    st.wait_renderer_request("tp-timeout");
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-pin-response",
            "requestId": "tp-timeout",
            "taskId": "task-9",
            "success": false,
            "error": "renderer action timed out",
        })
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "tp-timeout",
            json!({"requestId": "tp-timeout", "success": true}),
        )
        .unwrap();
    let probe = workspace_list_probe(&mut conn, "after-action-timeout-complete");
    assert_eq!(probe["requestId"], json!("after-action-timeout-complete"));

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn renderer_pending_limit_is_enforced_and_freed() {
    let options = RuntimeOptions {
        pending: PendingConfig {
            max_pending: 1,
            reconnect_timeout: Duration::from_secs(5),
            renderer_action_timeout: Duration::from_secs(5),
            ..PendingConfig::default()
        },
        ..RuntimeOptions::default()
    };
    let st = start_runtime_with_options(options);
    let targets = json!([local_target(
        "C:\\work\\project",
        Some("ws-key-1"),
        "Project"
    )]);
    st.sync_workspaces(&targets);
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-hold",
            "workspaceKey": "ws-key-1",
        }),
    );
    st.wait_renderer_request("rc-hold");

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-create-request",
            "requestId": "wc-over-limit",
            "name": "Demo",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "wc-over-limit",
            "success": false,
            "error": "too many pending renderer requests",
        })
    );

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-over-limit",
            "workspaceKey": "ws-key-1",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc-over-limit",
            "workspaceKey": "ws-key-1",
            "success": false,
            "error": "too many pending renderer requests",
        })
    );

    // Completing the held request frees the slot.
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-hold",
            json!({"requestId": "rc-hold", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["requestId"], json!("rc-hold"));
    assert_eq!(reply["success"], json!(true));

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-create-request",
            "requestId": "wc-after-free",
            "name": "Demo",
        }),
    );
    st.wait_renderer_request("wc-after-free");
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc-after-free",
            json!({"requestId": "wc-after-free", "success": true, "workspacePath": "C:\\work\\freed"}),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(reply["requestId"], json!("wc-after-free"));
    assert_eq!(reply["success"], json!(true));

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn renderer_events_without_subscribers_fail_immediately() {
    let options = RuntimeOptions {
        renderer_subscribers: 0,
        ..RuntimeOptions::default()
    };
    let st = start_runtime_with_options(options);
    let targets = json!([local_target(
        "C:\\work\\project",
        Some("ws-key-1"),
        "Project"
    )]);
    st.sync_workspaces(&targets);
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc-no-sub",
            "workspaceKey": "ws-key-1",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": "rc-no-sub",
            "workspaceKey": "ws-key-1",
            "success": false,
            "error": "desktop renderer is unavailable",
        })
    );

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-create-request",
            "requestId": "wc-no-sub",
            "name": "Demo",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "workspace-create-response",
            "requestId": "wc-no-sub",
            "success": false,
            "error": "desktop renderer is unavailable",
        })
    );

    send_data(
        &mut conn,
        json!({
            "witcode_type": "task-archive-request",
            "requestId": "ta-no-sub",
            "taskId": "task-1",
            "workspacePath": "C:\\work\\project",
            "workspaceIdentity": "ws-key-1",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "task-archive-response",
            "requestId": "ta-no-sub",
            "taskId": "task-1",
            "success": false,
            "error": "desktop renderer is unavailable",
        })
    );

    // No pending entry survived the immediate failures.
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "rc-no-sub",
            json!({"requestId": "rc-no-sub", "workspaceKey": "ws-key-1", "success": true}),
        )
        .unwrap();
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
            "wc-no-sub",
            json!({"requestId": "wc-no-sub", "success": true, "workspacePath": "C:\\work\\x"}),
        )
        .unwrap();
    let probe = workspace_list_probe(&mut conn, "after-no-subscriber");
    assert_eq!(probe["requestId"], json!("after-no-subscriber"));

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn platform_request_whitelist_only() {
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let docker_calls = Arc::new(Mutex::new(0usize));
    let executor_calls = Arc::clone(&calls);
    let executor_docker = Arc::clone(&docker_calls);
    let executor: WebRemotePlatformExecutor = Arc::new(move |method, args| {
        executor_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((method.to_owned(), args.clone()));
        match method {
            "isDockerAvailable" => Ok(json!(true)),
            "listWSLDistros" => Ok(json!(["Ubuntu-24.04"])),
            "listDockerContainers" => {
                let mut count = executor_docker
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *count += 1;
                match *count {
                    1 => Ok(json!([{"id": "c1", "name": "web"}])),
                    2 => Ok(json!("x".repeat(1024))),
                    _ => Err(format!("\u{0007}docker failed\n{}", "e".repeat(400))),
                }
            }
            "listSSHConfigAliases" => Ok(json!(["prod", "staging"])),
            "createTempTextAttachment" => Ok(json!({
                "filename": "pasted-text.txt",
                "localPath": "C:\\tmp\\pasted-text.txt",
                "mimeType": "text/plain",
                "sizeBytes": 5,
            })),
            "loadMcpFromUserDirectory" => Ok(json!({"servers": [{"name": "demo"}]})),
            other => Err(format!("unexpected executor call: {other}")),
        }
    });
    let options = RuntimeOptions {
        pending: PendingConfig {
            max_response_bytes: 512,
            ..PendingConfig::default()
        },
        executor: Some(executor),
        ..RuntimeOptions::default()
    };
    let st = start_runtime_with_options(options);
    let targets = json!([local_target(
        "C:\\work\\project",
        Some("local:C:\\work\\project"),
        "Project"
    )]);
    st.sync_workspaces(&targets);
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    for (request_id, method, payload, expected_result) in [
        (
            "p-docker",
            "isDockerAvailable",
            json!({"witcode_type": "platform-request", "requestId": "p-docker", "method": "isDockerAvailable"}),
            json!(true),
        ),
        (
            "p-wsl",
            "listWSLDistros",
            json!({"witcode_type": "platform-request", "requestId": "p-wsl", "method": "listWSLDistros", "args": null}),
            json!(["Ubuntu-24.04"]),
        ),
        (
            "p-containers",
            "listDockerContainers",
            json!({"witcode_type": "platform-request", "requestId": "p-containers", "method": "listDockerContainers", "args": {}}),
            json!([{"id": "c1", "name": "web"}]),
        ),
        (
            "p-ssh",
            "listSSHConfigAliases",
            json!({"witcode_type": "platform-request", "requestId": "p-ssh", "method": "listSSHConfigAliases", "args": {}}),
            json!(["prod", "staging"]),
        ),
    ] {
        send_data(&mut conn, payload);
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "platform-response",
                "requestId": request_id,
                "method": method,
                "success": true,
                "result": expected_result,
            }),
            "{method}"
        );
    }

    send_data(
        &mut conn,
        json!({
            "witcode_type": "platform-request",
            "requestId": "p-temp",
            "method": "createTempTextAttachment",
            "args": {"text": "hello", "filename": "note.txt"},
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "platform-response",
            "requestId": "p-temp",
            "method": "createTempTextAttachment",
            "success": true,
            "result": {
                "filename": "pasted-text.txt",
                "localPath": "C:\\tmp\\pasted-text.txt",
                "mimeType": "text/plain",
                "sizeBytes": 5,
            },
        })
    );
    for (request_id, args, expected_error) in [
        (
            "p-temp-extra",
            json!({"text": "hello", "extra": 1}),
            "invalid arguments for platform-request",
        ),
        (
            "p-temp-empty",
            json!({"text": ""}),
            "Temporary text attachment content is empty",
        ),
        (
            "p-temp-missing-text",
            json!({}),
            "invalid arguments for createTempTextAttachment: missing text",
        ),
        (
            "p-temp-wrong-type",
            json!("not-an-object"),
            "invalid arguments for platform-request",
        ),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "platform-request",
                "requestId": request_id,
                "method": "createTempTextAttachment",
                "args": args,
            }),
        );
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "platform-response",
                "requestId": request_id,
                "method": "createTempTextAttachment",
                "success": false,
                "error": expected_error,
            }),
            "{request_id}"
        );
    }

    for (request_id, payload) in [
        (
            "p-mcp-omitted",
            json!({"witcode_type": "platform-request", "requestId": "p-mcp-omitted", "method": "loadMcpFromUserDirectory"}),
        ),
        (
            "p-mcp-empty",
            json!({"witcode_type": "platform-request", "requestId": "p-mcp-empty", "method": "loadMcpFromUserDirectory", "args": {}}),
        ),
        (
            "p-mcp-synced",
            json!({"witcode_type": "platform-request", "requestId": "p-mcp-synced", "method": "loadMcpFromUserDirectory", "args": {"workspacePath": "C:\\work\\project"}}),
        ),
    ] {
        send_data(&mut conn, payload);
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "platform-response",
                "requestId": request_id,
                "method": "loadMcpFromUserDirectory",
                "success": true,
                "result": {"servers": [{"name": "demo"}]},
            }),
            "{request_id}"
        );
    }
    for (request_id, args, expected_error) in [
        (
            "p-mcp-other",
            json!({"workspacePath": "/other"}),
            "workspace is not available",
        ),
        (
            "p-mcp-extra",
            json!({"workspacePath": "C:\\work\\project", "extra": 1}),
            "invalid arguments for platform-request",
        ),
        (
            "p-mcp-wrong-type",
            json!("not-an-object"),
            "invalid arguments for platform-request",
        ),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "platform-request",
                "requestId": request_id,
                "method": "loadMcpFromUserDirectory",
                "args": args,
            }),
        );
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "platform-response",
                "requestId": request_id,
                "method": "loadMcpFromUserDirectory",
                "success": false,
                "error": expected_error,
            }),
            "{request_id}"
        );
    }

    // Oversized platform results are replaced by a smaller explicit failure.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "platform-request",
            "requestId": "p-huge",
            "method": "listDockerContainers",
        }),
    );
    assert_eq!(
        read_data(&mut conn),
        json!({
            "witcode_type": "platform-response",
            "requestId": "p-huge",
            "method": "listDockerContainers",
            "success": false,
            "error": "platform response exceeds the payload limit",
        })
    );

    // Executor error text is sanitized and bounded.
    send_data(
        &mut conn,
        json!({
            "witcode_type": "platform-request",
            "requestId": "p-fail",
            "method": "listDockerContainers",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(reply["witcode_type"], json!("platform-response"));
    assert_eq!(reply["requestId"], json!("p-fail"));
    assert_eq!(reply["method"], json!("listDockerContainers"));
    assert_eq!(reply["success"], json!(false));
    let error = reply["error"].as_str().expect("error text");
    assert!(!error.chars().any(char::is_control));
    assert!(error.chars().count() <= 243);
    assert!(error.starts_with("docker failed"));

    // Methods outside the shared whitelist are refused without reaching the executor.
    for (request_id, method, args) in [
        (
            "p-open",
            "openExternal",
            json!({"url": "file:///etc/passwd"}),
        ),
        (
            "p-exec",
            "executeDesktopCommand",
            json!({"command": "rm -rf /"}),
        ),
        ("p-unknown", "totallyUnknownMethod", json!({})),
        ("p-space", " isDockerAvailable", json!({})),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "platform-request",
                "requestId": request_id,
                "method": method,
                "args": args,
            }),
        );
        let reply = read_data(&mut conn);
        assert_eq!(
            reply,
            json!({
                "witcode_type": "platform-response",
                "requestId": request_id,
                "method": method,
                "success": false,
                "error": "unsupported platform method",
            }),
            "{method}"
        );
        assert!(!reply.to_string().contains("passwd"));
        assert!(!reply.to_string().contains("rm -rf"));
    }

    // Whitelisted but unwired methods fail honestly and never reach the executor.
    for (request_id, method, args) in [
        (
            "p-save",
            "saveMcpToUserDirectory",
            json!({"action": "upsert", "source": "claude"}),
        ),
        (
            "p-migrate",
            "migrateLegacyCommonMcp",
            json!({"legacyStorageDir": "C:\\secrets"}),
        ),
    ] {
        send_data(
            &mut conn,
            json!({
                "witcode_type": "platform-request",
                "requestId": request_id,
                "method": method,
                "args": args,
            }),
        );
        let reply = read_data(&mut conn);
        assert_eq!(
            reply,
            json!({
                "witcode_type": "platform-response",
                "requestId": request_id,
                "method": method,
                "success": false,
                "error": "platform method is not available in this build",
            }),
            "{method}"
        );
        assert!(!reply.to_string().contains("secrets"));
        assert!(!reply.to_string().contains("upsert"));
    }

    for (request_id, payload) in [
        (
            "p-no-method",
            json!({"witcode_type": "platform-request", "requestId": "p-no-method"}),
        ),
        (
            "p-method-type",
            json!({"witcode_type": "platform-request", "requestId": "p-method-type", "method": 7}),
        ),
        (
            "p-method-empty",
            json!({"witcode_type": "platform-request", "requestId": "p-method-empty", "method": "   "}),
        ),
        (
            "p-method-control",
            json!({"witcode_type": "platform-request", "requestId": "p-method-control", "method": "bad\u{0007}method"}),
        ),
        (
            "p-method-long",
            json!({"witcode_type": "platform-request", "requestId": "p-method-long", "method": "m".repeat(129)}),
        ),
    ] {
        send_data(&mut conn, payload);
        assert_eq!(
            read_data(&mut conn),
            json!({
                "witcode_type": "app-error",
                "requestId": request_id,
                "reason": "unsupported-action",
                "error": "invalid platform-request payload",
            }),
            "{request_id}"
        );
    }
    send_data(
        &mut conn,
        json!({
            "witcode_type": "platform-request",
            "requestId": "p-extra",
            "method": "isDockerAvailable",
            "args": {},
            "extra": "ignored-field",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "platform-response",
            "requestId": "p-extra",
            "method": "isDockerAvailable",
            "success": false,
            "error": "invalid platform-request payload",
        })
    );
    assert!(!reply.to_string().contains("ignored-field"));

    let calls = calls
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (method, _) in calls.iter() {
        assert!(
            matches!(
                method.as_str(),
                "isDockerAvailable"
                    | "listWSLDistros"
                    | "listDockerContainers"
                    | "listSSHConfigAliases"
                    | "createTempTextAttachment"
                    | "loadMcpFromUserDirectory"
            ),
            "executor reached by rejected method: {method}"
        );
    }
    let count_for = |name: &str| calls.iter().filter(|(method, _)| method == name).count();
    assert_eq!(count_for("isDockerAvailable"), 1);
    assert_eq!(count_for("listWSLDistros"), 1);
    assert_eq!(count_for("listDockerContainers"), 3);
    assert_eq!(count_for("listSSHConfigAliases"), 1);
    assert_eq!(count_for("createTempTextAttachment"), 1);
    assert_eq!(count_for("loadMcpFromUserDirectory"), 3);
    assert_eq!(calls.len(), 10);
    for name in [
        "isDockerAvailable",
        "listWSLDistros",
        "listDockerContainers",
        "listSSHConfigAliases",
    ] {
        for (method, args) in calls.iter().filter(|(method, _)| method == name) {
            assert_eq!(args, &Value::Null, "{method} args must normalize to null");
        }
    }
    assert!(calls.iter().any(|(method, args)| {
        method == "createTempTextAttachment"
            && args == &json!({"text": "hello", "filename": "note.txt"})
    }));
    for expected in [
        Value::Null,
        json!({}),
        json!({"workspacePath": "C:\\work\\project"}),
    ] {
        assert!(
            calls
                .iter()
                .any(|(method, args)| method == "loadMcpFromUserDirectory" && args == &expected),
            "missing loadMcp call with {expected}"
        );
    }

    drop(calls);
    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn oversized_responses_fall_back_to_bounded_errors() {
    const MAX_RESPONSE_BYTES: usize = 400;
    let options = RuntimeOptions {
        pending: PendingConfig {
            max_response_bytes: MAX_RESPONSE_BYTES,
            ..PendingConfig::default()
        },
        ..RuntimeOptions::default()
    };
    let st = start_runtime_with_options(options);
    let big_path = format!("C:\\{}", "p".repeat(600));
    let targets = json!([local_target(&big_path, None, "Big")]);
    st.sync_workspaces(&targets);
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-list-request",
            "requestId": "big-list",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "app-error",
            "requestId": "big-list",
            "reason": "unexpected-error",
            "error": "web remote control response exceeds the payload limit",
        })
    );
    assert!(serde_json::to_string(&reply).unwrap().len() <= MAX_RESPONSE_BYTES);

    send_data(
        &mut conn,
        json!({
            "witcode_type": "bootstrap-request",
            "requestId": "big-boot",
        }),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "app-error",
            "requestId": "big-boot",
            "reason": "unexpected-error",
            "error": "web remote control response exceeds the payload limit",
        })
    );
    assert!(serde_json::to_string(&reply).unwrap().len() <= MAX_RESPONSE_BYTES);

    send_data(
        &mut conn,
        json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "big-reconnect",
            "workspaceKey": big_path,
        }),
    );
    let event = st.wait_renderer_request("big-reconnect");
    assert_eq!(
        event,
        (
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT.to_owned(),
            json!({"requestId": "big-reconnect", "workspaceKey": big_path}),
        )
    );
    st.runtime
        .complete_renderer_response(
            WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
            "big-reconnect",
            json!({
                "requestId": "big-reconnect",
                "workspaceKey": big_path,
                "success": true,
            }),
        )
        .unwrap();
    let reply = read_data(&mut conn);
    assert_eq!(
        reply,
        json!({
            "witcode_type": "app-error",
            "requestId": "big-reconnect",
            "reason": "unexpected-error",
            "error": "web remote control response exceeds the payload limit",
        })
    );
    assert!(serde_json::to_string(&reply).unwrap().len() <= MAX_RESPONSE_BYTES);

    // Pushes exceeding the budget use the smaller app-error without a request id.
    let second_path = format!("C:\\{}", "q".repeat(600));
    let second_targets = json!([local_target(&second_path, None, "Big2")]);
    st.sync_workspaces(&second_targets);
    let pushed = read_data(&mut conn);
    assert_eq!(
        pushed,
        json!({
            "witcode_type": "app-error",
            "reason": "unexpected-error",
            "error": "web remote control response exceeds the payload limit",
        })
    );
    assert!(serde_json::to_string(&pushed).unwrap().len() <= MAX_RESPONSE_BYTES);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}
// ---------------------------------------------------------------------------
// P2b raw RPC bridge (rpc-frame / rpc-frame-ack) integration coverage
// ---------------------------------------------------------------------------

struct TestRpcChannel {
    calls: Arc<AtomicUsize>,
}

impl ServerChannel<RpcContext> for TestRpcChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<RpcContext>,
        command: &'a str,
        arg: RpcValue,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<RpcValue, RpcServerError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match command {
                "echo" => Ok(arg),
                "ping" => Ok(RpcValue::String("pong".to_owned())),
                "fail" => Err(RpcServerError::new("test failure")),
                _ => Err(RpcServerError::new("unknown test command")),
            }
        })
    }

    fn listen(
        &self,
        _ctx: Arc<RpcContext>,
        _event: &str,
        _arg: RpcValue,
        _listener: EventListener,
    ) -> Result<Subscription, RpcServerError> {
        Ok(Subscription::empty())
    }
}

struct PausingRpcProbe {
    calls: AtomicUsize,
    listen_calls: AtomicUsize,
    disposed: AtomicBool,
    entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release_rx: Mutex<std::sync::mpsc::Receiver<()>>,
}

struct PausingRpcChannel {
    probe: Arc<PausingRpcProbe>,
}

impl ServerChannel<RpcContext> for PausingRpcChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<RpcContext>,
        command: &'a str,
        arg: RpcValue,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<RpcValue, RpcServerError>> {
        let probe = Arc::clone(&self.probe);
        Box::pin(async move {
            probe.calls.fetch_add(1, Ordering::SeqCst);
            match command {
                "echo" => Ok(arg),
                "ping" => Ok(RpcValue::String("pong".to_owned())),
                "fail" => Err(RpcServerError::new("test failure")),
                _ => Err(RpcServerError::new("unknown test command")),
            }
        })
    }

    fn listen(
        &self,
        _ctx: Arc<RpcContext>,
        _event: &str,
        _arg: RpcValue,
        _listener: EventListener,
    ) -> Result<Subscription, RpcServerError> {
        self.probe.listen_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self
            .probe
            .entered_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        let _ = self
            .probe
            .release_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv();
        let probe = Arc::clone(&self.probe);
        Ok(Subscription::new(move || {
            probe.disposed.store(true, Ordering::SeqCst);
        }))
    }
}

fn pausing_rpc_probe_and_factory() -> (
    Arc<PausingRpcProbe>,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    RpcChannelFactory,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let probe = Arc::new(PausingRpcProbe {
        calls: AtomicUsize::new(0),
        listen_calls: AtomicUsize::new(0),
        disposed: AtomicBool::new(false),
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(release_rx),
    });
    let factory: RpcChannelFactory = {
        let probe = Arc::clone(&probe);
        Arc::new(
            move |sink: FrameSink| -> Result<ChannelServer<RpcContext>, String> {
                let server = ChannelServer::<RpcContext>::with_options(
                    sink,
                    RpcContext {
                        client_mode: Some("web-remote-replayable".to_owned()),
                    },
                    Duration::from_millis(200),
                    true,
                );
                let channel: Arc<dyn ServerChannel<RpcContext>> = Arc::new(PausingRpcChannel {
                    probe: Arc::clone(&probe),
                });
                server.register_channel("test-channel", channel);
                Ok(server)
            },
        )
    };
    (probe, entered_rx, release_tx, factory)
}

fn test_rpc_channel_factory(calls: Arc<AtomicUsize>) -> RpcChannelFactory {
    Arc::new(
        move |sink: FrameSink| -> Result<ChannelServer<RpcContext>, String> {
            let server = ChannelServer::<RpcContext>::with_options(
                sink,
                RpcContext {
                    client_mode: Some("web-remote-replayable".to_owned()),
                },
                Duration::from_millis(200),
                true,
            );
            let channel: Arc<dyn ServerChannel<RpcContext>> = Arc::new(TestRpcChannel {
                calls: Arc::clone(&calls),
            });
            server.register_channel("test-channel", channel);
            Ok(server)
        },
    )
}

fn rpc_identity(session: &str) -> RpcTransportIdentity {
    RpcTransportIdentity::new(session, Some(1), Some("recovery-test")).expect("valid identity")
}

#[derive(Debug, Clone)]
struct RpcMessage {
    message_seq: u64,
    header: Vec<RpcValue>,
    body: RpcValue,
}

fn parse_rpc_message(bytes: &[u8]) -> (Vec<RpcValue>, RpcValue) {
    let mut reader = witcode_rpc::BufferReader::new(bytes);
    let header = witcode_rpc::deserialize(&mut reader).expect("rpc header");
    let body = witcode_rpc::deserialize(&mut reader).expect("rpc body");
    match header {
        RpcValue::Array(items) => (items, body),
        other => panic!("rpc header must be an array, got {other:?}"),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

struct RpcPeer {
    identity: RpcTransportIdentity,
    encoder: RpcOutboundEncoder,
    assembler: RpcAssembler,
    next_request_id: i32,
    messages: Vec<RpcMessage>,
    acks: Vec<Value>,
    degraded: Vec<Value>,
    direct: Vec<Value>,
}

impl RpcPeer {
    fn new(identity: RpcTransportIdentity, limits: RpcFrameLimits) -> Self {
        let encoder = RpcOutboundEncoder::new(identity.clone(), limits).expect("rpc encoder");
        let mut options = RpcAssemblerOptions::new(identity.clone()).with_limits(limits);
        options.timeout_ms = Some(30_000);
        let assembler = RpcAssembler::new(options).expect("rpc assembler");
        Self {
            identity,
            encoder,
            assembler,
            next_request_id: 1,
            messages: Vec::new(),
            acks: Vec::new(),
            degraded: Vec::new(),
            direct: Vec::new(),
        }
    }

    fn encode_call(&mut self, channel: &str, method: &str, arg: RpcValue) -> Vec<Value> {
        let id = self.next_request_id;
        self.next_request_id += 1;
        let frame = witcode_rpc::serialize_frame(
            &[
                RpcValue::Int(RequestType::Promise.as_i32()),
                RpcValue::Int(id),
                RpcValue::String(channel.to_owned()),
                RpcValue::String(method.to_owned()),
            ],
            &arg,
        );
        self.encoder
            .encode(&frame)
            .expect("encode rpc call")
            .into_payloads()
    }

    fn encode_listen(&mut self, channel: &str, event: &str, arg: RpcValue) -> Vec<Value> {
        let id = self.next_request_id;
        self.next_request_id += 1;
        let frame = witcode_rpc::serialize_frame(
            &[
                RpcValue::Int(RequestType::EventListen.as_i32()),
                RpcValue::Int(id),
                RpcValue::String(channel.to_owned()),
                RpcValue::String(event.to_owned()),
            ],
            &arg,
        );
        self.encoder
            .encode(&frame)
            .expect("encode rpc listen")
            .into_payloads()
    }

    fn ack_payload(&self, message_seq: u64) -> Value {
        RpcTransportAck::new(self.identity.clone(), message_seq)
            .expect("valid ack")
            .to_value()
    }

    fn identity_matches(&self, payload: &Value) -> bool {
        payload.get("bridgeSessionId").and_then(Value::as_str)
            == Some(self.identity.bridge_session_id())
            && payload.get("bridgeGeneration").and_then(Value::as_u64)
                == self.identity.bridge_generation()
            && payload.get("recoveryId").and_then(Value::as_str) == self.identity.recovery_id()
    }

    fn feed(&mut self, payload: &Value) {
        match payload.get("witcode_type").and_then(Value::as_str) {
            Some("rpc-frame") => {
                if !self.identity_matches(payload) {
                    return;
                }
                match self.assembler.accept(payload, now_ms()) {
                    RpcAssemblyEvent::Complete { message_seq, bytes } => {
                        let (header, body) = parse_rpc_message(&bytes);
                        self.messages.push(RpcMessage {
                            message_seq,
                            header,
                            body,
                        });
                    }
                    RpcAssemblyEvent::Accepted { .. }
                    | RpcAssemblyEvent::Duplicate { .. }
                    | RpcAssemblyEvent::IgnoredForeignIdentity(_) => {}
                    RpcAssemblyEvent::Fault(fault) => {
                        panic!("unexpected client-side rpc assembly fault: {fault:?}");
                    }
                }
            }
            Some("rpc-frame-ack") => {
                if self.identity_matches(payload) {
                    self.acks.push(payload.clone());
                }
            }
            Some("bridge-degraded") => {
                if self.identity_matches(payload) {
                    self.degraded.push(payload.clone());
                }
            }
            _ => self.direct.push(payload.clone()),
        }
    }
}

fn pump_until(conn: &mut Conn, peer: &mut RpcPeer, mut done: impl FnMut(&RpcPeer) -> bool) {
    while !done(peer) {
        let payload = read_data(conn);
        peer.feed(&payload);
    }
}

fn pump_peers(conn: &mut Conn, peers: &mut [RpcPeer], mut done: impl FnMut(&[RpcPeer]) -> bool) {
    while !done(peers) {
        let payload = read_data(conn);
        let session = payload
            .get("bridgeSessionId")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("payload without bridge identity: {payload}"));
        let peer = peers
            .iter_mut()
            .find(|peer| peer.identity.bridge_session_id() == session)
            .unwrap_or_else(|| panic!("payload for unknown identity: {payload}"));
        peer.feed(&payload);
    }
}

#[test]
fn rpc_bridge_reassembles_fragments_acks_and_interleaves_with_app_payloads() {
    let limits = RemoteLimits {
        max_frame_bytes: 8192,
        ..RemoteLimits::default()
    };
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        limits,
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let identity = rpc_identity("bridge-1");
    let mut peer = RpcPeer::new(identity, rpc_limits);
    let blob = "b".repeat(12_000);
    let frames = peer.encode_call(
        "test-channel",
        "echo",
        RpcValue::from(json!({ "blob": blob.clone() })),
    );
    assert!(
        frames.len() > 1,
        "echo call must be fragmented, got {} frame(s)",
        frames.len()
    );
    for frame in &frames {
        send_data(&mut conn, frame.clone());
    }
    // Interleave a P2a request while the fragmented RPC call is being reassembled and handled.
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "wl-1"}),
    );
    pump_until(&mut conn, &mut peer, |peer| {
        peer.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(1))
            && peer.messages.len() >= 2
            && peer.direct.iter().any(|payload| {
                payload["witcode_type"] == json!("workspace-list-response")
                    && payload["requestId"] == json!("wl-1")
            })
    });

    let init = &peer.messages[0];
    assert_eq!(init.message_seq, 1);
    assert_eq!(
        init.header,
        vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    );
    assert!(matches!(init.body, RpcValue::Undefined));
    let echo = peer
        .messages
        .iter()
        .find(|message| message.message_seq == 2)
        .expect("echo response message_seq 2");
    assert_eq!(
        echo.header,
        vec![
            RpcValue::Int(ResponseType::PromiseSuccess.as_i32()),
            RpcValue::Int(1),
        ]
    );
    assert_eq!(
        echo.body.get("blob").and_then(RpcValue::as_str),
        Some(blob.as_str())
    );
    let ack = peer
        .acks
        .iter()
        .find(|ack| ack["ackMessageSeq"] == json!(1))
        .expect("ack for client message_seq 1");
    assert_eq!(ack["bridgeSessionId"], json!("bridge-1"));
    let list = peer
        .direct
        .iter()
        .find(|payload| payload["requestId"] == json!("wl-1"))
        .expect("workspace-list response");
    assert_eq!(list["success"], json!(true));
    assert!(peer.degraded.is_empty(), "degraded: {:?}", peer.degraded);

    // Valid cumulative ACKs (and a duplicate) release server-side batches without degrading.
    send_data(&mut conn, peer.ack_payload(1));
    send_data(&mut conn, peer.ack_payload(2));
    send_data(&mut conn, peer.ack_payload(2));

    let ping = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    assert_eq!(ping.len(), 1);
    send_data(&mut conn, ping[0].clone());
    pump_until(&mut conn, &mut peer, |peer| {
        peer.messages.iter().any(|message| message.message_seq == 3)
            && peer.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(2))
    });
    let pong = peer
        .messages
        .iter()
        .find(|message| message.message_seq == 3)
        .expect("pong message");
    assert_eq!(
        pong.header,
        vec![
            RpcValue::Int(ResponseType::PromiseSuccess.as_i32()),
            RpcValue::Int(2),
        ]
    );
    assert_eq!(pong.body.as_str(), Some("pong"));
    assert!(peer.degraded.is_empty(), "degraded: {:?}", peer.degraded);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_returns_rpc_errors_without_degrading() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-error"), rpc_limits);
    let fail = peer.encode_call("test-channel", "fail", RpcValue::Undefined);
    assert_eq!(fail.len(), 1);
    send_data(&mut conn, fail[0].clone());
    pump_until(&mut conn, &mut peer, |peer| peer.messages.len() >= 2);
    let error = &peer.messages[1];
    assert_eq!(error.message_seq, 2);
    assert_eq!(
        error.header,
        vec![
            RpcValue::Int(ResponseType::PromiseError.as_i32()),
            RpcValue::Int(1),
        ]
    );
    assert_eq!(
        error.body.get("message").and_then(RpcValue::as_str),
        Some("test failure")
    );

    let ping = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    pump_until(&mut conn, &mut peer, |peer| {
        peer.messages.iter().any(|message| message.message_seq == 3)
    });
    let pong = peer
        .messages
        .iter()
        .find(|message| message.message_seq == 3)
        .expect("pong after rpc error");
    assert_eq!(pong.body.as_str(), Some("pong"));
    assert!(peer.degraded.is_empty(), "degraded: {:?}", peer.degraded);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_degrades_on_corrupt_frame_and_retires_identity() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-bad-crc"), rpc_limits);
    let mut frames = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    assert_eq!(frames.len(), 1);
    let mut bad = frames.pop().expect("encoded frame");
    bad["checksum"]["value"] = json!("00000000");
    send_data(&mut conn, bad);
    pump_until(&mut conn, &mut peer, |peer| !peer.degraded.is_empty());

    assert!(peer.messages.iter().any(|message| {
        message.message_seq == 1
            && message.header == vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    }));
    let degraded = &peer.degraded[0];
    assert_eq!(degraded["witcode_type"], json!("bridge-degraded"));
    assert_eq!(degraded["bridgeSessionId"], json!("bridge-bad-crc"));
    assert_eq!(degraded["reason"], json!("rpc-transport-fault"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // The failed identity is retired: another frame for it is ignored and the next frame is
    // the direct P2a reply (no Initialize, ACK or bridge-degraded for the retired identity).
    let retry = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, retry[0].clone());
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-crc"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "unexpected reply: {reply}"
    );
    assert_eq!(reply["requestId"], json!("after-crc"));
    assert_eq!(peer.degraded.len(), 1);
    assert_eq!(peer.messages.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_degrades_on_sequence_gap_and_retires_identity() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-gap"), rpc_limits);
    let mut frames = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    let mut skipped = frames.pop().expect("encoded frame");
    skipped["seq"] = json!(2);
    send_data(&mut conn, skipped);
    pump_until(&mut conn, &mut peer, |peer| !peer.degraded.is_empty());

    assert!(peer.messages.iter().any(|message| {
        message.message_seq == 1
            && message.header == vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    }));
    let degraded = &peer.degraded[0];
    assert_eq!(degraded["witcode_type"], json!("bridge-degraded"));
    assert_eq!(degraded["bridgeSessionId"], json!("bridge-gap"));
    assert_eq!(degraded["reason"], json!("rpc-frame-gap"));
    assert_eq!(degraded["seq"], json!(2));
    assert_eq!(degraded["expectedSeq"], json!(1));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-gap"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "unexpected reply: {reply}"
    );
    assert_eq!(peer.degraded.len(), 1);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_degrades_on_assembly_timeout() {
    let limits = RemoteLimits {
        max_frame_bytes: 4096,
        ..RemoteLimits::default()
    };
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        limits,
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        rpc_assembly_timeout_ms: Some(60),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-timeout"), rpc_limits);
    let blob = "t".repeat(9_000);
    let frames = peer.encode_call(
        "test-channel",
        "echo",
        RpcValue::from(json!({ "blob": blob })),
    );
    assert!(
        frames.len() > 1,
        "expected a fragmented call, got {} frame(s)",
        frames.len()
    );
    send_data(&mut conn, frames[0].clone());
    pump_until(&mut conn, &mut peer, |peer| !peer.degraded.is_empty());

    let degraded = &peer.degraded[0];
    assert_eq!(degraded["witcode_type"], json!("bridge-degraded"));
    assert_eq!(degraded["bridgeSessionId"], json!("bridge-timeout"));
    assert_eq!(degraded["reason"], json!("buffer-timeout"));
    assert!(peer.messages.iter().any(|message| message.message_seq == 1));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    for frame in &frames[1..] {
        send_data(&mut conn, frame.clone());
    }
    let ping = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-timeout"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "unexpected reply: {reply}"
    );
    assert_eq!(reply["requestId"], json!("after-timeout"));
    assert_eq!(peer.degraded.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_degrades_on_future_ack() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let identity = rpc_identity("bridge-future-ack");
    let mut peer = RpcPeer::new(identity.clone(), rpc_limits);
    let ping = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    pump_until(&mut conn, &mut peer, |peer| {
        peer.messages.len() >= 2 && peer.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(1))
    });

    // Highest sent message_seq is 2 (Initialize=1, ping response=2); acking 99 is a future ACK.
    let future_ack = RpcTransportAck::new(identity, 99)
        .expect("valid ack shape")
        .to_value();
    send_data(&mut conn, future_ack);
    pump_until(&mut conn, &mut peer, |peer| !peer.degraded.is_empty());
    let degraded = &peer.degraded[0];
    assert_eq!(degraded["witcode_type"], json!("bridge-degraded"));
    assert_eq!(degraded["bridgeSessionId"], json!("bridge-future-ack"));
    assert_eq!(degraded["reason"], json!("rpc-transport-fault"));
    assert!(
        degraded.get("seq").is_none(),
        "future ack must not carry seq: {degraded}"
    );
    assert!(
        degraded.get("expectedSeq").is_none(),
        "future ack must not carry expectedSeq: {degraded}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    send_data(&mut conn, peer.ack_payload(1));
    let retry = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, retry[0].clone());
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-ack"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "unexpected reply: {reply}"
    );
    assert_eq!(reply["requestId"], json!("after-ack"));
    assert_eq!(peer.degraded.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_replaces_identity_and_notifies_old_session() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let old_identity =
        RpcTransportIdentity::new("bridge-old", Some(1), Some("recovery-old")).expect("identity");
    let new_identity =
        RpcTransportIdentity::new("bridge-new", Some(2), Some("recovery-new")).expect("identity");
    let mut old = RpcPeer::new(old_identity, rpc_limits);
    let mut new = RpcPeer::new(new_identity, rpc_limits);

    let old_ping = old.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, old_ping[0].clone());
    while !(old.messages.len() >= 2 && old.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(1)))
    {
        let payload = read_data(&mut conn);
        old.feed(&payload);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let new_ping = new.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, new_ping[0].clone());
    loop {
        let ready = old
            .degraded
            .iter()
            .any(|payload| payload["reason"] == json!("source-session-replaced"))
            && new.messages.len() >= 2
            && new.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(1));
        if ready {
            break;
        }
        let payload = read_data(&mut conn);
        if payload.get("bridgeSessionId").and_then(Value::as_str) == Some("bridge-old") {
            old.feed(&payload);
        } else {
            new.feed(&payload);
        }
    }
    assert_eq!(old.degraded.len(), 1);
    assert_eq!(old.degraded[0]["reason"], json!("source-session-replaced"));
    assert_eq!(old.degraded[0]["bridgeSessionId"], json!("bridge-old"));
    assert_eq!(new.messages[0].message_seq, 1);
    assert_eq!(
        new.messages[0].header,
        vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    );
    assert_eq!(new.messages[1].message_seq, 2);
    assert_eq!(new.messages[1].body.as_str(), Some("pong"));
    assert!(new.degraded.is_empty(), "degraded: {:?}", new.degraded);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // The replaced identity is retired even though the new bridge is live.
    let stale_ping = old.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, stale_ping[0].clone());
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-replace"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "old identity frame must be ignored: {reply}"
    );
    assert_eq!(reply["requestId"], json!("after-replace"));
    assert_eq!(old.messages.len(), 2);
    assert_eq!(old.degraded.len(), 1);
    assert_eq!(new.messages.len(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_is_cleaned_up_on_disconnect_and_reconnect() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut first = RpcPeer::new(rpc_identity("bridge-conn-1"), rpc_limits);
    let ping = first.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    pump_until(&mut conn, &mut first, |peer| peer.messages.len() >= 2);
    assert_eq!(first.messages[1].body.as_str(), Some("pong"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let close_code = conn.send_close_and_expect_close(1000);
    assert_eq!(close_code, Some(1000));
    st.wait_running();

    // Reconnecting on the same token builds a fresh bridge for the new connection.
    let mut conn = st.ws_open(&token);
    st.authenticate(&mut conn);
    st.wait_active();
    let mut second = RpcPeer::new(rpc_identity("bridge-conn-2"), rpc_limits);
    let ping = second.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    pump_until(&mut conn, &mut second, |peer| peer.messages.len() >= 2);
    assert_eq!(
        second.messages[0].header,
        vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    );
    assert_eq!(second.messages[1].body.as_str(), Some("pong"));
    assert!(
        second.degraded.is_empty(),
        "degraded: {:?}",
        second.degraded
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_teardown_waits_for_in_flight_listen_and_disposes_late_subscription() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let (probe, entered_rx, release_tx, factory) = pausing_rpc_probe_and_factory();
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(factory),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-listen-race"), rpc_limits);
    let listen = peer.encode_listen("test-channel", "tick", RpcValue::Undefined);
    assert_eq!(listen.len(), 1);
    send_data(&mut conn, listen[0].clone());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker paused inside listen");
    // Initialize is emitted on bridge creation; consume it before probing for silence.
    pump_until(&mut conn, &mut peer, |peer| !peer.messages.is_empty());
    assert_eq!(probe.listen_calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    // Queue a host call while the worker is still inside handle_message; it must never run.
    let ping = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    assert!(!probe.disposed.load(Ordering::SeqCst));

    let stop_runtime = Arc::clone(&st.runtime);
    let stop_slot: StopSlot = Arc::new((Mutex::new(None), std::sync::Condvar::new()));
    let stop_slot_writer = Arc::clone(&stop_slot);
    let stopper = std::thread::spawn(move || {
        let outcome = stop_runtime.stop();
        let (lock, cv) = &*stop_slot_writer;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
        cv.notify_all();
    });
    {
        let (lock, cv) = &*stop_slot;
        let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (guard, timeout) = cv
            .wait_timeout_while(guard, Duration::from_millis(120), |slot| slot.is_none())
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            timeout.timed_out() && guard.is_none(),
            "stop must wait for the in-flight ChannelServer::handle_message to finish"
        );
    }
    assert!(
        !probe.disposed.load(Ordering::SeqCst),
        "the subscription cannot be disposed while listen itself is still executing"
    );

    release_tx.send(()).expect("release listen");
    let outcome = {
        let (lock, cv) = &*stop_slot;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let deadline = Instant::now() + Duration::from_secs(5);
        while guard.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "stop did not complete after listen finished"
            );
            let (next, _) = cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
        guard.take().expect("stop outcome")
    };
    stopper.join().unwrap();
    assert_eq!(outcome.unwrap(), json!({"status":"idle"}));
    assert_eq!(probe.listen_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        probe.calls.load(Ordering::SeqCst),
        0,
        "queued host channel calls must not run after teardown"
    );
    assert!(
        probe.disposed.load(Ordering::SeqCst),
        "a subscription registered after dispose began must still be disposed"
    );
}

#[test]
fn rpc_bridge_acks_only_after_worker_processing() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let (probe, entered_rx, release_tx, factory) = pausing_rpc_probe_and_factory();
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(factory),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-ack-order"), rpc_limits);
    let listen = peer.encode_listen("test-channel", "tick", RpcValue::Undefined);
    send_data(&mut conn, listen[0].clone());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker paused inside listen");
    pump_until(&mut conn, &mut peer, |peer| !peer.messages.is_empty());
    assert_eq!(peer.messages.len(), 1);
    assert_eq!(
        peer.messages[0].header,
        vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    );
    assert!(peer.acks.is_empty(), "initialize must not carry an ACK");

    let ping = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, ping[0].clone());
    conn.expect_no_data(Duration::from_millis(150));
    assert!(
        peer.acks.is_empty(),
        "no ACK may be sent before the worker finishes handle_message: {:?}",
        peer.acks
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
    assert_eq!(probe.listen_calls.load(Ordering::SeqCst), 1);

    release_tx.send(()).expect("release listen");
    pump_until(&mut conn, &mut peer, |peer| {
        peer.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(1))
            && peer.acks.iter().any(|ack| ack["ackMessageSeq"] == json!(2))
            && peer
                .messages
                .iter()
                .any(|message| message.message_seq == 2 && message.body.as_str() == Some("pong"))
    });
    assert_eq!(
        peer.acks
            .iter()
            .filter(|ack| ack["ackMessageSeq"] == json!(1))
            .count(),
        1
    );
    assert_eq!(
        peer.acks
            .iter()
            .filter(|ack| ack["ackMessageSeq"] == json!(2))
            .count(),
        1
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.listen_calls.load(Ordering::SeqCst), 1);
    assert!(peer.degraded.is_empty(), "degraded: {:?}", peer.degraded);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_decode_error_degrades_without_ack() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let mut peer = RpcPeer::new(rpc_identity("bridge-decode"), rpc_limits);
    // Valid transport frame whose inner msgpack payload is undecodable (reserved type byte).
    let malformed = [0xc1u8];
    let frames = peer
        .encoder
        .encode(&malformed)
        .expect("encode malformed rpc payload")
        .into_payloads();
    assert_eq!(frames.len(), 1);
    send_data(&mut conn, frames[0].clone());
    pump_until(&mut conn, &mut peer, |peer| !peer.degraded.is_empty());

    assert_eq!(
        peer.messages.len(),
        1,
        "only Initialize should be delivered: {:?}",
        peer.messages
    );
    assert_eq!(
        peer.messages[0].header,
        vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
    );
    assert!(
        peer.acks.is_empty(),
        "decode failures must not be acknowledged: {:?}",
        peer.acks
    );
    let degraded = &peer.degraded[0];
    assert_eq!(degraded["witcode_type"], json!("bridge-degraded"));
    assert_eq!(degraded["bridgeSessionId"], json!("bridge-decode"));
    assert_eq!(degraded["reason"], json!("rpc-transport-fault"));
    assert!(degraded.get("seq").is_none(), "{degraded}");
    assert!(degraded.get("expectedSeq").is_none(), "{degraded}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // The failed identity is retired: its frames stay ignored and direct P2a replies still work.
    let retry = peer.encode_call("test-channel", "ping", RpcValue::Undefined);
    send_data(&mut conn, retry[0].clone());
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-decode"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "unexpected reply: {reply}"
    );
    assert_eq!(reply["requestId"], json!("after-decode"));
    assert_eq!(peer.degraded.len(), 1);
    assert_eq!(peer.messages.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}

#[test]
fn rpc_bridge_retired_identity_cannot_resurrect_after_many_rotations() {
    let limits = RemoteLimits::default();
    let rpc_limits = RpcFrameLimits::for_remote_limits(&limits).expect("rpc limits");
    let calls = Arc::new(AtomicUsize::new(0));
    let st = start_runtime_with_options(RuntimeOptions {
        rpc_factory: Some(test_rpc_channel_factory(Arc::clone(&calls))),
        ..RuntimeOptions::default()
    });
    let (_token, mut conn) = st.pair_and_connect();
    st.wait_active();

    let identities: Vec<RpcTransportIdentity> = (0..12)
        .map(|index| {
            RpcTransportIdentity::new(
                &format!("bridge-rot-{index}"),
                Some(1),
                Some("recovery-rot"),
            )
            .expect("valid identity")
        })
        .collect();
    let mut peers: Vec<RpcPeer> = identities
        .iter()
        .map(|identity| RpcPeer::new(identity.clone(), rpc_limits))
        .collect();

    for index in 0..peers.len() {
        let ping = peers[index].encode_call("test-channel", "ping", RpcValue::Undefined);
        assert_eq!(ping.len(), 1);
        send_data(&mut conn, ping[0].clone());
        pump_peers(&mut conn, &mut peers, |peers| {
            peers[index].messages.len() >= 2
                && peers[index]
                    .acks
                    .iter()
                    .any(|ack| ack["ackMessageSeq"] == json!(1))
        });
        assert_eq!(calls.load(Ordering::SeqCst), index + 1);
    }
    for index in 0..peers.len() {
        let peer = &peers[index];
        if index + 1 < peers.len() {
            assert_eq!(
                peer.degraded.len(),
                1,
                "peer {index} notice: {:?}",
                peer.degraded
            );
            assert_eq!(
                peer.degraded[0]["reason"],
                json!("source-session-replaced"),
                "peer {index}"
            );
            assert_eq!(
                peer.degraded[0]["bridgeSessionId"],
                json!(format!("bridge-rot-{index}"))
            );
        } else {
            assert!(
                peer.degraded.is_empty(),
                "current peer degraded: {:?}",
                peer.degraded
            );
        }
        assert_eq!(peer.messages.len(), 2, "peer {index}");
        assert_eq!(
            peer.messages[0].header,
            vec![RpcValue::Int(ResponseType::Initialize.as_i32())]
        );
        assert_eq!(peer.messages[1].body.as_str(), Some("pong"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 12);

    // Reusing the oldest retired identity must not create a bridge or notify anyone.
    let stale = peers[0].encode_call("test-channel", "ping", RpcValue::Undefined);
    assert_eq!(stale.len(), 1);
    send_data(&mut conn, stale[0].clone());
    send_data(
        &mut conn,
        json!({"witcode_type": "workspace-list-request", "requestId": "after-rotations"}),
    );
    let reply = read_data(&mut conn);
    assert_eq!(
        reply["witcode_type"],
        json!("workspace-list-response"),
        "stale retired frame must be ignored; got {reply}"
    );
    assert_eq!(reply["requestId"], json!("after-rotations"));
    assert_eq!(calls.load(Ordering::SeqCst), 12);
    assert_eq!(peers[0].messages.len(), 2);
    assert_eq!(peers[0].degraded.len(), 1);
    for (index, peer) in peers.iter().enumerate() {
        assert_eq!(peer.messages.len(), 2, "peer {index}");
        assert_eq!(
            peer.acks
                .iter()
                .filter(|ack| ack["ackMessageSeq"] == json!(1))
                .count(),
            1,
            "peer {index}"
        );
    }

    let _ = conn.send_close_and_expect_close(1000);
    st.wait_running();
    assert_eq!(st.runtime.stop().unwrap(), json!({"status":"idle"}));
}
