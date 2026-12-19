use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use witcode_web_remote::{
    extract_pairing_code, ChannelHandler, ConnectionId, LoopbackHost, LoopbackHostHandler,
    LoopbackServer, LoopbackServerConfig, RemoteLimits, RemoteSettings, RemoteState, ServerError,
    ServerEvent, StartContext, TimeSource, WebRemoteController,
};

const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
const MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

struct RawHttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl RawHttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|err| panic!("invalid json body ({err}): {:?}", self.body))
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
            Err(err) => panic!(
                "read failed: {err}; buffered={:?}",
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

struct TestHandler {
    sender: std::sync::mpsc::Sender<ServerEvent>,
}

impl LoopbackHostHandler for TestHandler {
    fn on_event(&self, event: ServerEvent) -> Option<Value> {
        let reply = match &event {
            ServerEvent::TerminalData { payload, .. }
                if payload.get("witcode_type").and_then(Value::as_str)
                    == Some("bootstrap-request") =>
            {
                Some(json!({
                    "witcode_type": "bootstrap-response",
                    "requestId": payload.get("requestId").cloned().unwrap_or(Value::Null),
                    "echo": payload.clone(),
                }))
            }
            _ => None,
        };
        let _ = self.sender.send(event);
        reply
    }
}

struct TestContext {
    server: LoopbackServer,
    controller: Arc<Mutex<WebRemoteController>>,
    events: std::sync::mpsc::Receiver<ServerEvent>,
    #[allow(dead_code)]
    port: u16,
    addr: SocketAddr,
    host: String,
    origin: String,
    code: String,
    session_id: String,
    window_id: String,
    #[allow(dead_code)]
    device_token: String,
    now: u64,
}

impl TestContext {
    fn token(&self, code: &str) -> RawHttpResponse {
        let request = token_request(
            &self.host,
            Some(&self.origin),
            "/api/v1/remote/token",
            Some(code),
            br#"{"role":"terminal"}"#,
        );
        http_raw(self.addr, &request)
    }

    fn exchange_token(&self, code: &str) -> String {
        let response = self.token(code);
        assert_eq!(
            response.status,
            200,
            "token exchange failed: {}",
            String::from_utf8_lossy(&response.body)
        );
        let value = response.json();
        assert_eq!(value["code"], 0);
        value["data"]["token"]
            .as_str()
            .expect("token string")
            .to_owned()
    }

    fn ws_connect_raw(&self, token: Option<&str>) -> (Conn, RawHttpResponse) {
        let request = ws_upgrade_request(
            &self.host,
            "/api/v1/remote/ws2",
            Some(&self.origin),
            token,
            WS_KEY,
            "13",
        );
        let mut conn = Conn::connect(self.addr);
        conn.send(&request);
        let response = conn.http_roundtrip();
        (conn, response)
    }

    fn ws_open(&self, token: &str) -> Conn {
        let (conn, response) = self.ws_connect_raw(Some(token));
        assert_eq!(
            response.status,
            101,
            "upgrade failed: {}",
            String::from_utf8_lossy(&response.body)
        );
        conn
    }

    fn ws_connect(&self, token: &str) -> Conn {
        let (mut conn, response) = self.ws_connect_raw(Some(token));
        assert_eq!(
            response.status,
            101,
            "upgrade failed: {}",
            String::from_utf8_lossy(&response.body)
        );
        assert_eq!(response.header("upgrade"), Some("websocket"));
        assert_eq!(response.header("connection"), Some("Upgrade"));
        assert_eq!(response.header("sec-websocket-accept"), Some(WS_ACCEPT));
        assert_eq!(response.header("cache-control"), Some("no-store"));
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        conn.send(&ws_text_frame(&json!({
            "type": "auth_init",
            "device_sid": self.session_id,
        })));
        let ack = conn.read_ws_text();
        assert_eq!(ack["type"], "auth_ack");
        assert_eq!(ack["device_sid"], self.session_id);
        assert_eq!(ack["pair_status"], "matched");
        assert!(ack["terminal_sid"].is_string());
        conn
    }
}

fn start_v4(limits: RemoteLimits) -> TestContext {
    start_with(
        LoopbackHost::V4,
        limits,
        TimeSource::fixed(1_000_000),
        1_000_000,
        |config| config,
    )
}

fn start_v4_with(
    limits: RemoteLimits,
    time: TimeSource,
    now: u64,
    customize: impl FnOnce(LoopbackServerConfig) -> LoopbackServerConfig,
) -> TestContext {
    start_with(LoopbackHost::V4, limits, time, now, customize)
}

fn start_with(
    host: LoopbackHost,
    limits: RemoteLimits,
    time: TimeSource,
    now: u64,
    customize: impl FnOnce(LoopbackServerConfig) -> LoopbackServerConfig,
) -> TestContext {
    let config = customize(
        LoopbackServerConfig::new(host, 0)
            .with_limits(limits.clone())
            .with_time_source(time),
    );
    let controller = Arc::new(Mutex::new(
        WebRemoteController::new(RemoteSettings::loopback(host, 4311)).unwrap(),
    ));
    let (sender, events) = std::sync::mpsc::channel();
    let handler = Arc::new(TestHandler { sender });
    let server = LoopbackServer::start(config, Arc::clone(&controller), handler).unwrap();
    let port = server.bound_port();
    let host_header = server.host_header();
    let origin = server.local_origin();
    let addr = server.bound_addr();

    let mut settings = RemoteSettings::loopback(host, port);
    settings.limits = limits;
    {
        let mut controller = controller.lock().unwrap();
        controller.apply_settings(settings).unwrap();
    }
    let result = {
        let mut controller = controller.lock().unwrap();
        controller
            .start(StartContext::new("C:/work/project"), now)
            .unwrap()
    };
    let code = extract_pairing_code(&result.connect_url)
        .expect("connect url embeds #pair")
        .to_owned();
    assert_eq!(
        server.connect_url(&code),
        format!("{origin}/remote#pair={code}")
    );
    TestContext {
        server,
        controller,
        events,
        port,
        addr,
        host: host_header,
        origin,
        code,
        session_id: result.session_id,
        window_id: result.window_control_session_id,
        device_token: result.device_token,
        now,
    }
}

fn recv_event(rx: &std::sync::mpsc::Receiver<ServerEvent>) -> ServerEvent {
    rx.recv_timeout(Duration::from_secs(3))
        .expect("server event")
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(condition(), "condition not reached before timeout");
}

#[test]
fn token_exchange_ws_auth_data_roundtrip_and_events() {
    let ctx = start_v4(RemoteLimits::default());
    let response = ctx.token(&ctx.code);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        response.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(response.header("connection"), Some("close"));
    let value = response.json();
    assert_eq!(value["code"], 0);
    assert_eq!(value["msg"], "ok");
    let token = value["data"]["token"].as_str().unwrap().to_owned();
    assert!(token.contains('.'));
    assert!(value["data"]["expires_in"].as_u64().unwrap() > 0);
    assert_eq!(
        value["data"]["expires_at"].as_u64().unwrap(),
        ctx.now + RemoteLimits::default().session_ttl_secs
    );
    assert_eq!(value["data"]["window_control_session_id"], ctx.window_id);
    assert_eq!(value["data"]["token_kind"], "window-pairing");

    // Pairing code is single-use.
    let replay = ctx.token(&ctx.code);
    assert_eq!(replay.status, 401);
    let replay_json = replay.json();
    assert_eq!(replay_json["code"], 4013);
    assert!(replay_json["data"].is_null());

    // Unauthenticated frames are rejected.
    let (mut unauth, upgrade) = ctx.ws_connect_raw(Some(&token));
    assert_eq!(upgrade.status, 101);
    assert_eq!(
        upgrade.header("cache-control"),
        Some("no-store"),
        "101 response must carry security headers"
    );
    assert_eq!(upgrade.header("x-content-type-options"), Some("nosniff"));
    unauth.send(&ws_text_frame(&json!({"type": "data", "payload": {}})));
    let error = unauth.read_ws_text();
    assert_eq!(error["type"], "error");
    assert_eq!(error["code"], "WRONG_PARAM");
    let (_, close_code) = unauth.read_ws_until_close();
    assert_eq!(close_code, Some(4013));
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Running);

    // Ping before auth still receives a pong.
    let mut conn = Conn::connect(ctx.addr);
    conn.send(&ws_upgrade_request(
        &ctx.host,
        "/api/v1/remote/ws2",
        Some(&ctx.origin),
        Some(&token),
        WS_KEY,
        "13",
    ));
    assert_eq!(conn.http_roundtrip().status, 101);
    conn.send(&ws_frame(true, 9, Some(MASK), b"ping!"));
    let (fin, opcode, payload) = conn.read_ws_frame();
    assert!(fin);
    assert_eq!(opcode, 0xA);
    assert_eq!(payload, b"ping!");
    conn.send(&ws_text_frame(&json!({
        "type": "auth_init",
        "device_sid": ctx.session_id,
    })));
    let ack = conn.read_ws_text();
    assert_eq!(ack["type"], "auth_ack");
    assert_eq!(ack["pair_status"], "matched");
    assert_eq!(ack["device_sid"], ctx.session_id);
    assert_eq!(ack["server_ts"], ctx.now);
    let terminal_sid = ack["terminal_sid"].as_str().unwrap().to_owned();

    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Active);
    assert_eq!(
        ctx.controller.lock().unwrap().status().mobile_connected,
        Some(true)
    );
    let connection_id = match recv_event(&ctx.events) {
        ServerEvent::TerminalConnected {
            connection_id,
            terminal_sid: sid,
            window_control_session_id,
        } => {
            assert_eq!(sid, terminal_sid);
            assert_eq!(window_control_session_id, ctx.window_id);
            connection_id
        }
        other => panic!("unexpected event: {other:?}"),
    };
    assert_eq!(ctx.server.connection_ids(), vec![connection_id]);

    // Pairing is unavailable once active (fresh code rejected by controller state).
    let active_token = ctx.token("AAAAAAAAAAAAAAAAAAAAAA");
    assert_eq!(active_token.status, 409);
    assert_eq!(active_token.json()["code"], 4009);

    // pair_status_query -> pair_status_ack
    conn.send(&ws_text_frame(&json!({"type": "pair_status_query"})));
    let status_ack = conn.read_ws_text();
    assert_eq!(status_ack["type"], "pair_status_ack");
    assert_eq!(status_ack["pair_status"], "matched");
    assert_eq!(status_ack["terminal_sid"], terminal_sid);

    // data roundtrip via handler immediate reply
    let payload = json!({"witcode_type": "bootstrap-request", "requestId": "r1"});
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": payload.clone(),
        "client_ts": 42,
    })));
    match recv_event(&ctx.events) {
        ServerEvent::TerminalData {
            connection_id: cid,
            terminal_sid: sid,
            payload: got,
        } => {
            assert_eq!(cid, connection_id);
            assert_eq!(sid, terminal_sid);
            assert_eq!(got, payload);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let reply = conn.read_ws_text();
    assert_eq!(reply["type"], "data");
    assert_eq!(reply["payload"]["witcode_type"], "bootstrap-response");
    assert_eq!(reply["payload"]["requestId"], "r1");
    assert_eq!(reply["server_ts"], ctx.now);

    // Host push and broadcast through ServerHandle.
    let handle = ctx.server.handle();
    handle.send_data(connection_id, json!({"push": 1})).unwrap();
    let pushed = conn.read_ws_text();
    assert_eq!(pushed["type"], "data");
    assert_eq!(pushed["payload"], json!({"push": 1}));
    assert_eq!(handle.broadcast_data(json!({"all": true})).unwrap(), 1);
    let broadcast = conn.read_ws_text();
    assert_eq!(broadcast["payload"], json!({"all": true}));

    // Clean client close -> echo close code, controller returns to running.
    assert_eq!(conn.send_close_and_expect_close(1000), Some(1000));
    match recv_event(&ctx.events) {
        ServerEvent::TerminalDisconnected {
            connection_id: cid,
            terminal_sid: sid,
            close_code,
        } => {
            assert_eq!(cid, connection_id);
            assert_eq!(sid, terminal_sid);
            assert_eq!(close_code, Some(1000));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Running);
    assert_eq!(
        ctx.controller.lock().unwrap().status().mobile_connected,
        Some(false)
    );
    wait_until(|| ctx.server.connection_ids().is_empty());
    wait_until(|| ctx.server.active_connections() == 0);
}

#[test]
fn rejects_bad_or_missing_origin() {
    let ctx = start_v4(RemoteLimits::default());
    for (origin, expected_status) in [
        (Some("https://evil.example"), 403u16),
        (Some("null"), 403),
        (Some("http://localhost:1"), 403),
        (None, 403),
    ] {
        let request = token_request(
            &ctx.host,
            origin,
            "/api/v1/remote/token",
            Some(&ctx.code),
            br#"{"role":"terminal"}"#,
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, expected_status, "origin={origin:?}");
        let json = response.json();
        assert_eq!(json["code"], 1003);
        assert!(json["data"].is_null());
        assert_eq!(response.header("cache-control"), Some("no-store"));
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    }
    let wrong_port_origin = format!("http://127.0.0.1:{}", ctx.port.wrapping_add(1));
    let response = http_raw(
        ctx.addr,
        &token_request(
            &ctx.host,
            Some(&wrong_port_origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            br#"{"role":"terminal"}"#,
        ),
    );
    assert_eq!(response.status, 403);

    // The origin policy is narrowed to the bound address family: the IPv6 loopback origin is
    // rejected on a v4 server and the pairing code stays unconsumed.
    let v6_origin = format!("http://[::1]:{}", ctx.port);
    let response = http_raw(
        ctx.addr,
        &token_request(
            &ctx.host,
            Some(&v6_origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            br#"{"role":"terminal"}"#,
        ),
    );
    assert_eq!(response.status, 403);
    assert_eq!(response.json()["code"], 1003);
    let response = http_raw(
        ctx.addr,
        &token_request(
            &ctx.host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            br#"{"role":"terminal"}"#,
        ),
    );
    assert_eq!(response.status, 200);
    let token = response.json()["data"]["token"]
        .as_str()
        .unwrap()
        .to_owned();

    // WS upgrade with forbidden origin is refused before upgrade.
    for origin in [Some("https://evil.example"), Some("null"), None] {
        let request = ws_upgrade_request(
            &ctx.host,
            "/api/v1/remote/ws2",
            origin,
            Some(&token),
            WS_KEY,
            "13",
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 403, "origin={origin:?}");
        assert_eq!(response.json()["code"], 1003);
    }
}

#[test]
fn rejects_any_query_string_and_query_ticket() {
    let ctx = start_v4(RemoteLimits::default());
    for path in [
        "/api/v1/remote/token?ticket=abc",
        "/api/v1/remote/token?t=T",
        "/api/v1/remote/token?pair=abc",
        "/api/v1/remote/token?foo=1",
        "/api/v1/remote/token?t%69cket=abc",
        "/api/v1/remote/token?",
        "/api/v1/remote/ws2?ticket=abc",
    ] {
        let request = token_request(
            &ctx.host,
            Some(&ctx.origin),
            path,
            Some(&ctx.code),
            br#"{"role":"terminal"}"#,
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 400, "path={path}");
        assert_eq!(response.json()["code"], 1001, "path={path}");
        assert_eq!(response.header("cache-control"), Some("no-store"));
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    }
    // Query attempts did not consume the pairing code.
    let token = ctx.exchange_token(&ctx.code);
    for path in ["/api/v1/remote/ws2?ticket=abc", "/api/v1/remote/ws2?foo=1"] {
        let request = ws_upgrade_request(
            &ctx.host,
            path,
            Some(&ctx.origin),
            Some(&token),
            WS_KEY,
            "13",
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 400, "path={path}");
        assert_eq!(response.json()["code"], 1001);
    }
}

#[test]
fn rejects_invalid_host_headers() {
    let ctx = start_v4(RemoteLimits::default());
    let body = br#"{"role":"terminal"}"#;
    let bad_hosts = [
        format!("evil.example:{}", ctx.port),
        format!("127.0.0.1:{}", ctx.port.wrapping_add(1)),
        "127.0.0.1".to_owned(),
        format!("localhost:{}", ctx.port),
        format!("127.0.0.2:{}", ctx.port),
        format!("127.0.0.1:{}@evil", ctx.port),
        format!("[::1]:{}", ctx.port.wrapping_add(1)),
    ];
    for host in &bad_hosts {
        let request = token_request(
            host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            body,
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 400, "host={host}");
        assert_eq!(response.json()["code"], 1002, "host={host}");
    }

    // Missing Host header.
    let request = format!(
        "POST /api/v1/remote/token HTTP/1.1\r\nOrigin: {}\r\nContent-Type: application/json\r\nX-Witcode-Pair-Code: {}\r\nContent-Length: {}\r\n\r\n{}",
        ctx.origin,
        ctx.code,
        body.len(),
        String::from_utf8_lossy(body)
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 400);
    assert_eq!(response.json()["code"], 1002);

    // Malformed Host headers did not consume the pairing code.
    let token_response = ctx.token(&ctx.code);
    assert_eq!(token_response.status, 200);

    // IPv6 loopback Host header is accepted with the bound port.
    let token = token_response.json()["data"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let v6_host = format!("[::1]:{}", ctx.port);
    let request = ws_upgrade_request(
        &v6_host,
        "/api/v1/remote/ws2",
        Some(&ctx.origin),
        Some(&token),
        WS_KEY,
        "13",
    );
    assert_eq!(http_raw(ctx.addr, &request).status, 101);
}

#[test]
fn malformed_requests_return_clear_status_codes() {
    let ctx = start_v4(RemoteLimits::default());
    let body = br#"{"role":"terminal"}"#;

    // Unknown / relay-only routes.
    for (method, path) in [
        ("GET", "/api/v1/remote/device"),
        ("POST", "/api/v1/remote/device"),
        ("POST", "/api/v1/remote/device/delete"),
        ("GET", "/nope"),
    ] {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Length: 0\r\n\r\n",
            ctx.host, ctx.origin
        );
        let response = http_raw(ctx.addr, request.as_bytes());
        assert_eq!(response.status, 404, "{method} {path}");
        assert_eq!(response.json()["code"], 1004);
    }

    // Wrong methods.
    let request = format!(
        "GET /api/v1/remote/token HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\n\r\n",
        ctx.host, ctx.origin
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 405);
    assert_eq!(response.header("allow"), Some("POST"));
    assert_eq!(response.json()["code"], 1005);
    let request = format!(
        "POST /api/v1/remote/ws2 HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Length: 0\r\n\r\n",
        ctx.host, ctx.origin
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 405);
    assert_eq!(response.header("allow"), Some("GET"));

    // WS route without upgrade.
    let request = format!(
        "GET /api/v1/remote/ws2 HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\n\r\n",
        ctx.host, ctx.origin
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 426);
    assert_eq!(response.header("upgrade"), Some("websocket"));
    assert_eq!(response.header("sec-websocket-version"), Some("13"));
    assert_eq!(response.json()["code"], 1008);

    // WS with wrong version gets 426 advertising 13.
    let request = ws_upgrade_request(
        &ctx.host,
        "/api/v1/remote/ws2",
        Some(&ctx.origin),
        Some("token"),
        WS_KEY,
        "8",
    );
    let response = http_raw(ctx.addr, &request);
    assert_eq!(response.status, 426);
    assert_eq!(response.header("sec-websocket-version"), Some("13"));

    // WS with invalid key gets 400.
    for key in [
        "short",
        "AAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAA",
        "not base64!!",
    ] {
        let request = ws_upgrade_request(
            &ctx.host,
            "/api/v1/remote/ws2",
            Some(&ctx.origin),
            Some("token"),
            key,
            "13",
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 400, "key={key}");
        assert_eq!(response.json()["code"], 1000);
    }

    // Missing/wrong content type.
    let request = format!(
        "POST /api/v1/remote/token HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nX-Witcode-Pair-Code: {}\r\nContent-Length: {}\r\n\r\n{}",
        ctx.host,
        ctx.origin,
        ctx.code,
        body.len(),
        String::from_utf8_lossy(body)
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 415);
    assert_eq!(response.json()["code"], 1007);
    let request = format!(
        "POST /api/v1/remote/token HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Type: text/plain\r\nX-Witcode-Pair-Code: {}\r\nContent-Length: {}\r\n\r\n{}",
        ctx.host,
        ctx.origin,
        ctx.code,
        body.len(),
        String::from_utf8_lossy(body)
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 415);

    // Transfer-Encoding is refused (no request smuggling).
    let request = format!(
        "POST /api/v1/remote/token HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nX-Witcode-Pair-Code: {}\r\n\r\n0\r\n\r\n",
        ctx.host, ctx.origin, ctx.code
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 400);

    // Invalid JSON / strict schema / missing pairing header.
    let invalid_requests: Vec<Vec<u8>> = vec![
        token_request(
            &ctx.host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            b"not json",
        ),
        token_request(
            &ctx.host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            br#"{"role":"terminal","extra":1}"#,
        ),
        token_request(
            &ctx.host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            Some(&ctx.code),
            br#"{"role":"device"}"#,
        ),
        token_request(
            &ctx.host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            None,
            body,
        ),
    ];
    for request in invalid_requests {
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["code"], 1000);
    }
    // Unknown or malformed pairing code is unauthorized (controller rejects it).
    for code in ["BBBBBBBBBBBBBBBBBBBBBB", "short"] {
        let request = token_request(
            &ctx.host,
            Some(&ctx.origin),
            "/api/v1/remote/token",
            Some(code),
            body,
        );
        let response = http_raw(ctx.addr, &request);
        assert_eq!(response.status, 401, "code={code}");
        assert_eq!(response.json()["code"], 4013, "code={code}");
    }

    // Malformed request line and unsupported HTTP version.
    let response = http_raw(ctx.addr, b"GARBAGE\r\n\r\n");
    assert_eq!(response.status, 400);
    assert_eq!(response.json()["code"], 1000);
    let request = format!(
        "POST /api/v1/remote/token HTTP/1.0\r\nHost: {}\r\n\r\n",
        ctx.host
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 505);
    assert_eq!(response.json()["code"], 1010);

    // Oversized headers -> 431.
    let padding = "a".repeat(20 * 1024);
    let request = format!(
        "GET /api/v1/remote/token HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nX-Pad: {}\r\n\r\n",
        ctx.host, ctx.origin, padding
    );
    let response = http_raw(ctx.addr, request.as_bytes());
    assert_eq!(response.status, 431);
    assert_eq!(response.json()["code"], 1009);

    // Pairing code still valid after all rejected requests.
    assert_eq!(ctx.token(&ctx.code).status, 200);
}

#[test]
fn rejects_oversized_request_body_with_413() {
    let limits = RemoteLimits::default();
    let ctx = start_v4_with(limits, TimeSource::fixed(1_000_000), 1_000_000, |config| {
        config.with_max_http_body_bytes(64)
    });
    let body = format!("{{\"role\":\"terminal\"}}{}", " ".repeat(100));
    let request = token_request(
        &ctx.host,
        Some(&ctx.origin),
        "/api/v1/remote/token",
        Some(&ctx.code),
        body.as_bytes(),
    );
    let response = http_raw(ctx.addr, &request);
    assert_eq!(response.status, 413);
    assert_eq!(response.json()["code"], 1006);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    // Code was not consumed.
    assert_eq!(ctx.token(&ctx.code).status, 200);
}

#[test]
fn rejects_expired_and_tampered_tokens() {
    let clock = Arc::new(AtomicU64::new(2_000_000));
    let time = TimeSource::from_fn({
        let clock = Arc::clone(&clock);
        move || clock.load(Ordering::SeqCst)
    });
    let limits = RemoteLimits {
        session_ttl_secs: 60,
        ..RemoteLimits::default()
    };
    let ctx = start_v4_with(limits, time, 2_000_000, |config| config);
    let token = ctx.exchange_token(&ctx.code);
    assert_eq!(clock.load(Ordering::SeqCst), 2_000_000);

    // Tampered expiry and tampered signature are refused at upgrade.
    let (expiry, sig) = token.split_once('.').unwrap();
    let tampered_expiry = format!("9999999999.{sig}");
    let mut sig_bytes = sig.as_bytes().to_vec();
    sig_bytes[0] = if sig_bytes[0] == b'A' { b'B' } else { b'A' };
    let tampered_sig = format!("{expiry}.{}", String::from_utf8(sig_bytes).unwrap());
    let (_, bad_sig_response) = ctx.ws_connect_raw(Some(&tampered_sig));
    assert_eq!(bad_sig_response.status, 401);
    assert_eq!(bad_sig_response.json()["code"], 4013);
    let (_, bad_expiry_response) = ctx.ws_connect_raw(Some(&tampered_expiry));
    assert_eq!(bad_expiry_response.status, 401);
    assert_eq!(bad_expiry_response.json()["code"], 4013);
    let (_, no_token_response) = ctx.ws_connect_raw(None);
    assert_eq!(no_token_response.status, 401);
    assert_eq!(no_token_response.json()["code"], 4013);

    // Token expires at `now == expires_at` (exclusive upper bound).
    clock.store(2_000_060, Ordering::SeqCst);
    let (_, expired_response) = ctx.ws_connect_raw(Some(&token));
    assert_eq!(expired_response.status, 401);
    assert_eq!(expired_response.json()["code"], 4011);
}

#[test]
fn session_expiry_mid_connection_closes_with_4011() {
    let clock = Arc::new(AtomicU64::new(3_000_000));
    let time = TimeSource::from_fn({
        let clock = Arc::clone(&clock);
        move || clock.load(Ordering::SeqCst)
    });
    let limits = RemoteLimits {
        session_ttl_secs: 30,
        ..RemoteLimits::default()
    };
    let ctx = start_v4_with(limits, time, 3_000_000, |config| config);
    let token = ctx.exchange_token(&ctx.code);
    let mut conn = ctx.ws_connect(&token);
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Active);

    clock.store(3_000_030, Ordering::SeqCst);
    conn.send(&ws_text_frame(&json!({"type": "pair_status_query"})));
    let (texts, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4011));
    assert!(texts
        .iter()
        .any(|frame| { frame["type"] == "error" && frame["code"] == "AUTH_FAILED" }));
    wait_until(|| ctx.controller.lock().unwrap().state() == RemoteState::Running);
}

#[test]
fn revoked_session_mid_connection_closes_with_4004() {
    let ctx = start_v4(RemoteLimits::default());
    let token = ctx.exchange_token(&ctx.code);
    let mut conn = ctx.ws_connect(&token);
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Active);

    ctx.controller.lock().unwrap().stop().unwrap();
    conn.send(&ws_text_frame(&json!({"type": "pair_status_query"})));
    let (texts, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4004));
    assert!(texts
        .iter()
        .any(|frame| { frame["type"] == "error" && frame["code"] == "AUTH_FAILED" }));
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Idle);
}

#[test]
fn close_codes_targets_conflicts_mismatches_and_host_close() {
    let limits = RemoteLimits {
        max_connections: 16,
        ..RemoteLimits::default()
    };
    let ctx = start_v4(limits);
    let token = ctx.exchange_token(&ctx.code);

    let mut first = ctx.ws_connect(&token);
    let first_id = match recv_event(&ctx.events) {
        ServerEvent::TerminalConnected { connection_id, .. } => connection_id,
        other => panic!("unexpected event: {other:?}"),
    };
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Active);

    // Second terminal conflicts with the active one -> 4009 + KICKED error frame.
    let mut second = Conn::connect(ctx.addr);
    second.send(&ws_upgrade_request(
        &ctx.host,
        "/api/v1/remote/ws2",
        Some(&ctx.origin),
        Some(&token),
        WS_KEY,
        "13",
    ));
    assert_eq!(second.http_roundtrip().status, 101);
    second.send(&ws_text_frame(&json!({
        "type": "auth_init",
        "device_sid": ctx.session_id,
    })));
    let (texts, close_code) = second.read_ws_until_close();
    assert_eq!(close_code, Some(4009));
    assert!(texts
        .iter()
        .any(|frame| frame["type"] == "error" && frame["code"] == "KICKED"));
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Active);

    // Host-initiated close with 4012 (workspace-closed).
    ctx.server
        .close_terminal(first_id, 4012, "workspace-closed")
        .unwrap();
    let (_, first_close) = first.read_ws_until_close();
    assert_eq!(first_close, Some(4012));
    match recv_event(&ctx.events) {
        ServerEvent::TerminalDisconnected {
            connection_id,
            close_code,
            ..
        } => {
            assert_eq!(connection_id, first_id);
            assert_eq!(close_code, Some(4012));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Running);

    // Wrong device_sid -> 4004 AUTH_FAILED.
    let mut wrong_device = Conn::connect(ctx.addr);
    wrong_device.send(&ws_upgrade_request(
        &ctx.host,
        "/api/v1/remote/ws2",
        Some(&ctx.origin),
        Some(&token),
        WS_KEY,
        "13",
    ));
    assert_eq!(wrong_device.http_roundtrip().status, 101);
    wrong_device.send(&ws_text_frame(&json!({
        "type": "auth_init",
        "device_sid": "some-other-session",
    })));
    let (texts, close_code) = wrong_device.read_ws_until_close();
    assert_eq!(close_code, Some(4004));
    assert!(texts
        .iter()
        .any(|frame| { frame["type"] == "error" && frame["code"] == "AUTH_FAILED" }));
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Running);

    // Duplicate auth_init after auth -> WRONG_PARAM + 4013.
    let mut dup = ctx.ws_connect(&token);
    let _ = recv_event(&ctx.events);
    dup.send(&ws_text_frame(&json!({
        "type": "auth_init",
        "device_sid": ctx.session_id,
    })));
    let (texts, close_code) = dup.read_ws_until_close();
    assert_eq!(close_code, Some(4013));
    assert!(texts
        .iter()
        .any(|frame| frame["type"] == "error" && frame["code"] == "WRONG_PARAM"));
    wait_until(|| ctx.controller.lock().unwrap().state() == RemoteState::Running);
}

#[test]
fn enforces_ws_mask_opcode_limits_and_fragmentation() {
    let limits = RemoteLimits {
        max_frame_bytes: 256,
        max_connections: 32,
        ..RemoteLimits::default()
    };
    let ctx = start_v4_with(limits, TimeSource::fixed(1_000_000), 1_000_000, |config| {
        config.with_max_fragments_per_message(4)
    });
    let token = ctx.exchange_token(&ctx.code);

    // Unmasked client frame -> 1002.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 1, None, br#"{"type":"pair_status_query"}"#));
    assert_eq!(conn.read_ws_until_close().1, Some(1002));

    // Reserved opcode -> 1002.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 3, Some(MASK), b"x"));
    assert_eq!(conn.read_ws_until_close().1, Some(1002));

    // Oversized control frame (>125) -> 1002.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 9, Some(MASK), &[b'p'; 126]));
    assert_eq!(conn.read_ws_until_close().1, Some(1002));

    // Fragmented control frame -> 1002.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(false, 9, Some(MASK), b"p"));
    assert_eq!(conn.read_ws_until_close().1, Some(1002));

    // Frame larger than max_frame_bytes -> 1009.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 1, Some(MASK), &vec![b'a'; 300]));
    assert_eq!(conn.read_ws_until_close().1, Some(1009));

    // Invalid UTF-8 text frame -> 1007.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 1, Some(MASK), &[0xff, 0xfe]));
    assert_eq!(conn.read_ws_until_close().1, Some(1007));

    // Binary frame -> 1003.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 2, Some(MASK), &[1, 2, 3]));
    assert_eq!(conn.read_ws_until_close().1, Some(1003));

    // Reassembled size over max_frame_bytes -> 1009.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(false, 1, Some(MASK), &[b'a'; 150]));
    conn.send(&ws_frame(false, 0, Some(MASK), &[b'a'; 150]));
    assert_eq!(conn.read_ws_until_close().1, Some(1009));

    // Too many fragments (initial + 4 continuations > 4) -> 1009.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(false, 1, Some(MASK), b"a"));
    for _ in 0..4 {
        conn.send(&ws_frame(false, 0, Some(MASK), b"a"));
    }
    assert_eq!(conn.read_ws_until_close().1, Some(1009));

    // Unexpected continuation -> 1002.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 0, Some(MASK), b"a"));
    assert_eq!(conn.read_ws_until_close().1, Some(1002));

    // Invalid close code in close frame -> 1002.
    let mut conn = ctx.ws_open(&token);
    conn.send(&ws_frame(true, 8, Some(MASK), &1005u16.to_be_bytes()));
    assert_eq!(conn.read_ws_until_close().1, Some(1002));

    // Valid fragmented auth_init with an interleaved ping.
    let mut conn = ctx.ws_open(&token);
    let auth = json!({"type": "auth_init", "device_sid": ctx.session_id}).to_string();
    let bytes = auth.as_bytes();
    let (first, rest) = bytes.split_at(10);
    let (second, third) = rest.split_at(10);
    conn.send(&ws_frame(false, 1, Some(MASK), first));
    conn.send(&ws_frame(true, 9, Some(MASK), b"mid"));
    let (fin, opcode, payload) = conn.read_ws_frame();
    assert!(fin);
    assert_eq!(opcode, 0xA);
    assert_eq!(payload, b"mid");
    conn.send(&ws_frame(false, 0, Some(MASK), second));
    conn.send(&ws_frame(true, 0, Some(MASK), third));
    let ack = conn.read_ws_text();
    assert_eq!(ack["type"], "auth_ack");
    assert_eq!(ack["pair_status"], "matched");
    let _ = recv_event(&ctx.events);

    // Fragmented data frame is reassembled and routed.
    let data = json!({
        "type": "data",
        "payload": {"witcode_type": "bootstrap-request", "requestId": "frag"},
    })
    .to_string();
    let (left, right) = data.as_bytes().split_at(20);
    conn.send(&ws_frame(false, 1, Some(MASK), left));
    conn.send(&ws_frame(true, 0, Some(MASK), right));
    match recv_event(&ctx.events) {
        ServerEvent::TerminalData { payload, .. } => {
            assert_eq!(payload["requestId"], "frag");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let reply = conn.read_ws_text();
    assert_eq!(reply["type"], "data");
    assert_eq!(reply["payload"]["requestId"], "frag");
    assert_eq!(conn.send_close_and_expect_close(1000), Some(1000));
    wait_until(|| ctx.controller.lock().unwrap().state() == RemoteState::Running);
}

#[test]
fn outbound_frame_limits_and_backpressure_are_reported() {
    let limits = RemoteLimits {
        max_frame_bytes: 1024,
        max_outbound_bytes: 256,
        ..RemoteLimits::default()
    };
    let ctx = start_v4_with(limits, TimeSource::fixed(1_000_000), 1_000_000, |config| {
        config
    });
    let token = ctx.exchange_token(&ctx.code);
    let _conn = ctx.ws_connect(&token);
    let _ = recv_event(&ctx.events);
    let connection_id = ctx.server.connection_ids()[0];

    // Frame exceeding max_frame_bytes is rejected by the codec.
    let big = json!({"data": "x".repeat(1200)});
    assert!(matches!(
        ctx.server.send_data(connection_id, big),
        Err(ServerError::Frame(_))
    ));
    // Payload within frame limit but over remaining outbound byte budget -> Backpressure.
    let medium = json!({"data": "x".repeat(400)});
    assert!(matches!(
        ctx.server.send_data(connection_id, medium),
        Err(ServerError::Backpressure)
    ));
    assert!(matches!(
        ctx.server
            .send_data(ConnectionId(999_999), json!({"hello": true})),
        Err(ServerError::UnknownTerminal)
    ));
    assert!(matches!(
        ctx.server
            .close_terminal(ConnectionId(999_999), 4012, "nope"),
        Err(ServerError::UnknownTerminal)
    ));
}

#[test]
fn enforces_connection_limit_and_releases_permit() {
    let limits = RemoteLimits {
        max_connections: 1,
        ..RemoteLimits::default()
    };
    let ctx = start_v4(limits);

    let raw = TcpStream::connect(ctx.addr).expect("hold first connection");
    wait_until(|| ctx.server.active_connections() == 1);

    let rejected = ctx.token(&ctx.code);
    assert_eq!(rejected.status, 503);
    let json = rejected.json();
    assert_eq!(json["code"], 1020);
    assert!(json["data"].is_null());
    assert_eq!(rejected.header("cache-control"), Some("no-store"));
    assert_eq!(rejected.header("x-content-type-options"), Some("nosniff"));

    drop(raw);
    wait_until(|| ctx.server.active_connections() == 0);
    let accepted = ctx.token(&ctx.code);
    assert_eq!(accepted.status, 200);
}

#[test]
fn supports_ipv6_loopback() {
    let ctx = start_with(
        LoopbackHost::V6,
        RemoteLimits::default(),
        TimeSource::fixed(1_000_000),
        1_000_000,
        |config| config,
    );
    assert!(ctx.addr.is_ipv6());
    assert_eq!(ctx.host, format!("[::1]:{}", ctx.port));
    assert_eq!(ctx.origin, format!("http://[::1]:{}", ctx.port));
    let token = ctx.exchange_token(&ctx.code);
    let mut conn = ctx.ws_connect(&token);
    let _ = recv_event(&ctx.events);
    conn.send(&ws_text_frame(&json!({
        "type": "data",
        "payload": {"witcode_type": "bootstrap-request", "requestId": "v6"},
    })));
    match recv_event(&ctx.events) {
        ServerEvent::TerminalData { payload, .. } => assert_eq!(payload["requestId"], "v6"),
        other => panic!("unexpected event: {other:?}"),
    }
    let reply = conn.read_ws_text();
    assert_eq!(reply["payload"]["requestId"], "v6");
    assert_eq!(conn.send_close_and_expect_close(1000), Some(1000));
}

#[test]
fn graceful_stop_closes_active_terminals_with_4010() {
    let mut ctx = start_v4(RemoteLimits::default());
    let token = ctx.exchange_token(&ctx.code);
    let mut conn = ctx.ws_connect(&token);
    let _ = recv_event(&ctx.events);
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Active);

    let started = Instant::now();
    ctx.server.stop();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!ctx.server.is_running());
    assert_eq!(ctx.server.active_connections(), 0);

    let (_, close_code) = conn.read_ws_until_close();
    assert_eq!(close_code, Some(4010));
    match recv_event(&ctx.events) {
        ServerEvent::TerminalDisconnected { close_code, .. } => {
            assert_eq!(close_code, Some(4010));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(ctx.controller.lock().unwrap().state(), RemoteState::Running);

    // Stop is idempotent and the listener no longer accepts connections.
    ctx.server.stop();
    assert!(TcpStream::connect_timeout(&ctx.addr, Duration::from_millis(300)).is_err());

    // Operations after stop fail with Stopped.
    assert!(matches!(
        ctx.server.broadcast_data(json!({"x": 1})),
        Err(ServerError::Stopped)
    ));
}

#[test]
fn pairing_requires_an_active_running_session() {
    let controller = Arc::new(Mutex::new(
        WebRemoteController::new(RemoteSettings::loopback(LoopbackHost::V4, 4311)).unwrap(),
    ));
    let config = LoopbackServerConfig::new(LoopbackHost::V4, 0)
        .with_time_source(TimeSource::fixed(1_000_000));
    let (handler, _events) = ChannelHandler::channel();
    let server = LoopbackServer::start(config, Arc::clone(&controller), Arc::new(handler)).unwrap();
    let host = server.host_header();
    let origin = server.local_origin();
    let request = token_request(
        &host,
        Some(&origin),
        "/api/v1/remote/token",
        Some("AAAAAAAAAAAAAAAAAAAAAA"),
        br#"{"role":"terminal"}"#,
    );
    let response = http_raw(server.bound_addr(), &request);
    assert_eq!(response.status, 409);
    assert_eq!(response.json()["code"], 4004);
}

#[test]
fn channel_handler_forwards_events() {
    let (handler, receiver) = ChannelHandler::channel();
    let event = ServerEvent::TerminalConnected {
        connection_id: ConnectionId(7),
        terminal_sid: "terminal-7".to_owned(),
        window_control_session_id: "window".to_owned(),
    };
    assert_eq!(handler.on_event(event.clone()), None);
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
        event
    );

    let noop = witcode_web_remote::NoopHandler;
    assert_eq!(
        noop.on_event(ServerEvent::TerminalDisconnected {
            connection_id: ConnectionId(1),
            terminal_sid: "t".to_owned(),
            close_code: None,
        }),
        None
    );
}
