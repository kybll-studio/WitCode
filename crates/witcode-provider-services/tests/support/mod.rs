#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value as Json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_provider_services::{
    ModelSelectionService, ProviderProvisioningStatusService, ProviderProvisioningTargetService,
    ProviderRuntime, ProviderSettingsService,
};
use witcode_rpc::{ChannelClient, ChannelServer, Error, FrameSink, Value};
use witcode_settings::{SettingService, SettingServiceOptions};
use witcode_storage::credentials::{
    CredentialEnv, CredentialStore, InMemorySecretStore, KeyCache, SystemCredentialCipher,
    SystemCredentialCipherOptions, SystemKeyring,
};
use witcode_storage::paths::WitcodePaths;

pub type TestServer = ChannelServer<String>;

/// Wires a Rust `ChannelClient` and `ChannelServer` through two async frame
/// queues (same in-memory protocol bridge as the `witcode-rpc` tests).
pub struct Harness {
    pub client: ChannelClient,
    pub server: TestServer,
    tasks: Vec<JoinHandle<()>>,
}

impl Harness {
    pub async fn new(timeout: Duration) -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = server_to_client_tx.send(frame);
        });
        let server = ChannelServer::<String>::with_options(
            server_sink,
            "test-ctx".to_owned(),
            timeout,
            false,
        );

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                if let Err(error) = server_for_pump.handle_message(&frame) {
                    eprintln!("harness server decode error: {error}");
                }
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                if let Err(error) = client_for_pump.handle_message(&frame) {
                    eprintln!("harness client decode error: {error}");
                }
            }
        });

        client
            .wait_initialized()
            .await
            .expect("client should receive Initialize");

        Self {
            client,
            server,
            tasks: vec![server_pump, client_pump],
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Temporary directory under `std::env::temp_dir()` removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-provider-services-{prefix}-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Builds the positional-argument array for a channel `call`.
pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

/// Converts a wire value to JSON for assertions.
pub fn to_json(value: &Value) -> Json {
    witcode_provider_services::wire::value_to_json(value)
}

pub fn test_paths(root: &Path) -> WitcodePaths {
    WitcodePaths::with_base_dir(root)
}

pub fn read_json(path: &Path) -> Json {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("unable to read {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("invalid json in {}: {error}", path.display()))
}

pub fn test_setting_service(paths: &WitcodePaths) -> Arc<SettingService> {
    Arc::new(SettingService::new(SettingServiceOptions::new(
        paths.clone(),
    )))
}

/// Credential store backed by the real system cipher implementation with an
/// in-memory keyring and a fake file-fallback secret (no OS keyring touched).
pub fn test_credential_store(paths: &WitcodePaths) -> CredentialStore {
    let credentials_file = paths.credentials_file().expect("credentials file path");
    let keyring = Arc::new(SystemKeyring::with_store(Arc::new(
        InMemorySecretStore::new(),
    )));
    let env = CredentialEnv::empty().with_secret("witcode-provider-services-test-secret");
    let mut options = SystemCredentialCipherOptions::new(credentials_file.clone(), env);
    options.keyring = Some(keyring);
    options.cache = Some(Arc::new(KeyCache::new()));
    options.private_file_fallback = true;
    let cipher = Arc::new(SystemCredentialCipher::new(options));
    CredentialStore::new(credentials_file, cipher)
}

/// Full set of services sharing one runtime and paths.
pub struct TestServices {
    pub paths: WitcodePaths,
    pub runtime: Arc<ProviderRuntime>,
    pub provider_settings: Arc<ProviderSettingsService>,
    pub model_selection: Arc<ModelSelectionService>,
    pub setting_service: Arc<SettingService>,
    pub credential_store: CredentialStore,
    pub provisioning_target: Arc<ProviderProvisioningTargetService>,
    pub provisioning_status: Arc<ProviderProvisioningStatusService>,
}

pub fn build_services(paths: WitcodePaths) -> TestServices {
    let runtime = ProviderRuntime::new(paths.clone()).expect("runtime");
    let provider_settings = Arc::new(ProviderSettingsService::new(Arc::clone(&runtime)));
    let model_selection = Arc::new(ModelSelectionService::new(Arc::clone(&runtime)));
    let setting_service = test_setting_service(&paths);
    let credential_store = test_credential_store(&paths);
    let provisioning_target = Arc::new(ProviderProvisioningTargetService::new(
        Arc::clone(&runtime),
        Arc::clone(&setting_service),
        credential_store.clone(),
    ));
    let provisioning_status = Arc::new(ProviderProvisioningStatusService::from_runtime(&runtime));
    TestServices {
        paths,
        runtime,
        provider_settings,
        model_selection,
        setting_service,
        credential_store,
        provisioning_target,
        provisioning_status,
    }
}

/// Receives the next event within `timeout` seconds.
pub async fn recv_event(
    subscription: &mut witcode_rpc::EventSubscription,
    timeout_secs: u64,
) -> Json {
    let value = tokio::time::timeout(Duration::from_secs(timeout_secs), subscription.recv())
        .await
        .expect("event timeout")
        .expect("event value");
    to_json(&value)
}

pub fn find_provider(view: &Json, provider_id: impl AsRef<str>) -> &Json {
    let provider_id = provider_id.as_ref();
    view.get("providers")
        .and_then(Json::as_array)
        .and_then(|providers| {
            providers.iter().find(|provider| {
                provider.get("providerId").and_then(Json::as_str) == Some(provider_id)
            })
        })
        .unwrap_or_else(|| panic!("provider {provider_id} missing in view {view}"))
}

pub fn find_model(provider: &Json, model_id: impl AsRef<str>) -> &Json {
    let model_id = model_id.as_ref();
    provider
        .get("models")
        .and_then(Json::as_array)
        .and_then(|models| {
            models
                .iter()
                .find(|model| model.get("modelId").and_then(Json::as_str) == Some(model_id))
        })
        .unwrap_or_else(|| panic!("model {model_id} missing in provider {provider}"))
}

pub fn find_provider_in_selection(view: &Json, provider_id: impl AsRef<str>) -> &Json {
    let provider_id = provider_id.as_ref();
    view.get("providers")
        .and_then(Json::as_array)
        .and_then(|providers| {
            providers.iter().find(|provider| {
                provider.get("providerId").and_then(Json::as_str) == Some(provider_id)
            })
        })
        .unwrap_or_else(|| panic!("provider {provider_id} missing in selection view {view}"))
}

/// Minimal HTTP response used by the local mock server.
#[derive(Clone)]
pub struct MockHttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

/// Spawns a local mock HTTP server on `127.0.0.1:0`. Returns the base URL and
/// a shared slot holding the latest raw request text received.
pub async fn spawn_mock_http(response: MockHttpResponse) -> (String, Arc<Mutex<Option<String>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind mock http listener");
    let addr = listener.local_addr().expect("local addr");
    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_for_task = Arc::clone(&captured);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _peer)) = listener.accept().await else {
                break;
            };
            let response = response.clone();
            let captured = Arc::clone(&captured_for_task);
            tokio::spawn(async move {
                let request = read_http_request(&mut socket).await;
                *captured.lock().unwrap_or_else(|p| p.into_inner()) = Some(request);
                let body_bytes = response.body.as_bytes();
                let reason = match response.status {
                    200 => "OK",
                    401 => "Unauthorized",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let head = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.status,
                    reason,
                    response.content_type,
                    body_bytes.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body_bytes).await;
                let _ = socket.flush().await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), captured)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match socket.read(&mut chunk).await {
            Ok(0) => return String::from_utf8_lossy(&buf).to_string(),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    break pos + 4;
                }
            }
            Err(_) => return String::from_utf8_lossy(&buf).to_string(),
        }
    };
    let headers_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = headers_text
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let target_len = header_end + content_length;
    while buf.len() < target_len {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// Minimal valid Anthropic streaming response with a finish stop reason.
pub fn anthropic_sse_success(model: &str) -> String {
    let events = [
        format!(
            "event: message_start\ndata: {}",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "usage": { "input_tokens": 5, "output_tokens": 1 }
                }
            })
        ),
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}".to_string(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"pong\"}}".to_string(),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}".to_string(),
    ];
    events.join("\n\n") + "\n\n"
}

/// Extracts the JSON body after the HTTP headers and parses it.
pub fn request_json_body(request: &str) -> Json {
    let (_, body) = request
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("request has no headers/body separator: {request}"));
    serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("request body is not JSON ({error}): {body}"))
}

pub fn error_message(error: &Error) -> String {
    error.to_string()
}
