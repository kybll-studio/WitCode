//! Real-socket tests proving `ProviderClient::new` reads persisted proxy
//! settings, routes LLM traffic through `httpProxy`, honors
//! `httpProxyNoProxy`, and fails closed on invalid proxy / CA configuration.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use witcode_provider::client::proxy::ProxySettings;
use witcode_provider::{
    ApiType, ChatRequest, ModelConfig, ModelFailureReason, ModelInputMessage, ModelOptions,
    ProviderClient,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-provider-{prefix}-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
}

type Handler = Arc<dyn Fn(&RecordedRequest) -> String + Send + Sync + 'static>;

struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: JoinHandle<()>,
}

impl MockServer {
    async fn start(handler: impl Fn(&RecordedRequest) -> String + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let handler: Handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    handle_connection(stream, handler, recorded).await;
                });
            }
        });
        Self {
            addr,
            requests,
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    handler: Handler,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let request = RecordedRequest { method, target };
    recorded
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(request.clone());
    let body = handler(&request);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn openai_response() -> String {
    json!({
        "id": "chatcmpl-proxy",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-test",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
    })
    .to_string()
}

fn model_config() -> ModelConfig {
    serde_json::from_value(json!({
        "enabled": true,
        "properties": {
            "supportsToolCall": true,
            "supportsJsonSchemaOutput": true,
            "inputFormat": {"supportsText": true, "supportsImage": true},
            "outputFormat": {"supportsText": true}
        },
        "optionSpecs": {
            "reasoningLevel": {
                "values": ["low", "high"],
                "map": r#"{"reasoning_effort":reasoningLevel}"#
            },
            "maxOutputTokens": {
                "max": 4096,
                "map": r#"{"max_tokens":maxOutputTokens}"#
            }
        }
    }))
    .expect("model config")
}

fn provider_client(base_url: &str) -> ProviderClient {
    ProviderClient::new(
        ApiType::OpenAiChatCompletions,
        "gpt-test",
        base_url,
        model_config(),
    )
    .with_api_key("proxy-test-key")
    .with_options(ModelOptions {
        reasoning_level: Some("low".into()),
        max_output_tokens: Some(256),
    })
}

fn write_setting(data_base: &Path, value: Value) {
    let dir = data_base.join(".witcode").join("v2");
    std::fs::create_dir_all(&dir).expect("create setting dir");
    std::fs::write(
        dir.join("setting.json"),
        serde_json::to_vec(&value).expect("serialize setting"),
    )
    .expect("write setting");
}

#[tokio::test]
async fn provider_client_applies_persisted_proxy_no_proxy_and_fails_closed() {
    let temp = TempDir::new("client-proxy");
    let data_base = temp.path().join("data");
    let desktop_home = temp.path().join("home");
    std::fs::create_dir_all(&data_base).expect("create data base");
    std::fs::create_dir_all(&desktop_home).expect("create desktop home");

    let previous_data_base = std::env::var_os("WITCODE_DATA_BASE_DIR");
    let previous_desktop = std::env::var_os("WITCODE_DESKTOP_HOME_DIR");
    std::env::set_var("WITCODE_DATA_BASE_DIR", &data_base);
    std::env::set_var("WITCODE_DESKTOP_HOME_DIR", &desktop_home);

    let proxy = MockServer::start(|_| openai_response()).await;
    let origin = MockServer::start(|_| openai_response()).await;
    let request = ChatRequest::new("gpt-test", vec![ModelInputMessage::user("hello")]);

    // 1. Persisted httpProxy routes the default LLM client through the proxy.
    write_setting(&data_base, json!({"httpProxy": proxy.base_url()}));
    let client = provider_client("http://origin.example.test/v1/");
    let response = client.complete(&request).await.expect("proxied complete");
    assert_eq!(response.text, "ok");
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "POST");
    assert_eq!(
        proxy_requests[0].target,
        "http://origin.example.test/v1/chat/completions"
    );
    assert_eq!(origin.request_count(), 0);

    // 2. httpProxyNoProxy sends the LLM request directly to the origin.
    write_setting(
        &data_base,
        json!({
            "httpProxy": proxy.base_url(),
            "httpProxyNoProxy": "127.0.0.1, localhost",
        }),
    );
    let direct = provider_client(&format!("{}/v1/", origin.base_url()));
    let response = direct.complete(&request).await.expect("direct complete");
    assert_eq!(response.text, "ok");
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(origin_requests[0].method, "POST");
    assert_eq!(origin_requests[0].target, "/v1/chat/completions");
    assert_eq!(proxy.request_count(), 1);

    // 3. Invalid proxy URL fails closed without any outbound request.
    write_setting(&data_base, json!({"httpProxy": "ftp://127.0.0.1:21"}));
    let invalid = provider_client("http://origin.example.test/v1/");
    let error = invalid
        .complete(&request)
        .await
        .expect_err("invalid proxy must fail closed");
    assert_eq!(error.reason, ModelFailureReason::ProxyError);
    assert!(!error.is_retryable(), "configuration error must not retry");
    assert!(error.message.contains("httpProxy"), "{}", error.message);
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);

    // 4. Unavailable custom CA file fails closed as well.
    let missing_ca = temp.path().join("missing-ca.pem");
    write_setting(
        &data_base,
        json!({
            "httpProxy": proxy.base_url(),
            "httpProxyCaCertPath": missing_ca.to_string_lossy(),
        }),
    );
    let missing_ca_client = provider_client("http://origin.example.test/v1/");
    let error = missing_ca_client
        .complete(&request)
        .await
        .expect_err("missing CA must fail closed");
    assert_eq!(error.reason, ModelFailureReason::ProxyError);
    assert!(
        error.message.contains("httpProxyCaCertPath"),
        "{}",
        error.message
    );
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);

    // 5. Explicit proxy settings injection honors no_proxy as well.
    let settings = ProxySettings::from_values(Some(&proxy.base_url()), Some("127.0.0.1"), None)
        .expect("valid proxy settings");
    let injected =
        provider_client(&format!("{}/v1/", origin.base_url())).with_proxy_settings(&settings);
    injected
        .complete(&request)
        .await
        .expect("injected direct complete");
    assert_eq!(origin.request_count(), 2);
    assert_eq!(proxy.request_count(), 1);

    match previous_data_base {
        Some(value) => std::env::set_var("WITCODE_DATA_BASE_DIR", value),
        None => std::env::remove_var("WITCODE_DATA_BASE_DIR"),
    }
    match previous_desktop {
        Some(value) => std::env::set_var("WITCODE_DESKTOP_HOME_DIR", value),
        None => std::env::remove_var("WITCODE_DESKTOP_HOME_DIR"),
    }
}
