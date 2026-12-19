//! Real-socket tests proving `MarketplaceHttp` (and the plugin-management
//! service built on it) applies persisted `httpProxy` / `httpProxyNoProxy` /
//! `httpProxyCaCertPath` settings and fails closed on invalid configuration.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{call_json, Harness, TempDir};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use witcode_extensions::plugin_marketplace::MarketplaceHttp;
use witcode_extensions::{
    register_plugin_management_channel, PluginManagementOptions, PluginManagementService,
};
use witcode_storage::paths::WitcodePaths;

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

fn manifest_body() -> String {
    json!({
        "name": "test-market",
        "description": "proxied manifest",
        "plugins": []
    })
    .to_string()
}

fn write_setting(paths: &WitcodePaths, value: Json) {
    let setting_file = paths.setting_file();
    std::fs::create_dir_all(setting_file.parent().expect("setting parent"))
        .expect("create setting dir");
    std::fs::write(
        setting_file,
        serde_json::to_vec(&value).expect("serialize setting"),
    )
    .expect("write setting");
}

#[tokio::test]
async fn marketplace_http_applies_proxy_no_proxy_and_fails_closed() {
    let proxy = MockServer::start(|_| manifest_body()).await;
    let origin = MockServer::start(|_| manifest_body()).await;
    let temp = TempDir::new("marketplace-proxy");

    // 1. Persisted httpProxy routes marketplace fetches through the proxy.
    let proxied_paths = WitcodePaths::with_base_dir(temp.join("proxied"));
    write_setting(&proxied_paths, json!({"httpProxy": proxy.base_url()}));
    let proxied = MarketplaceHttp::new_for_paths(
        Some("http://origin.example.test".to_owned()),
        5_000,
        &proxied_paths,
    );
    let manifest = proxied
        .fetch_json("https://cdn-zcode.z.ai/zcode/official-plugin/marketplace.json")
        .await
        .expect("proxied fetch");
    assert_eq!(manifest["name"], "test-market");
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "GET");
    assert_eq!(
        proxy_requests[0].target,
        "http://origin.example.test/zcode/official-plugin/marketplace.json"
    );
    assert_eq!(origin.request_count(), 0);

    // 2. httpProxyNoProxy sends the request directly to the origin.
    let direct_paths = WitcodePaths::with_base_dir(temp.join("direct"));
    write_setting(
        &direct_paths,
        json!({
            "httpProxy": proxy.base_url(),
            "httpProxyNoProxy": "127.0.0.1, localhost",
        }),
    );
    let direct = MarketplaceHttp::new_for_paths(Some(origin.base_url()), 5_000, &direct_paths);
    let manifest = direct
        .fetch_json("https://cdn-zcode.z.ai/zcode/official-plugin/marketplace.json")
        .await
        .expect("direct fetch");
    assert_eq!(manifest["name"], "test-market");
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(
        origin_requests[0].target,
        "/zcode/official-plugin/marketplace.json"
    );
    assert_eq!(proxy.request_count(), 1);

    // 3. Invalid proxy URL fails closed with an explicit error.
    let invalid_paths = WitcodePaths::with_base_dir(temp.join("invalid"));
    write_setting(&invalid_paths, json!({"httpProxy": "ftp://127.0.0.1:21"}));
    let invalid = MarketplaceHttp::new_for_paths(Some(origin.base_url()), 5_000, &invalid_paths);
    let error = invalid
        .fetch_json("https://cdn-zcode.z.ai/zcode/official-plugin/marketplace.json")
        .await
        .expect_err("invalid proxy must fail closed");
    assert!(error.contains("invalid proxy configuration"), "{error}");
    assert!(error.contains("httpProxy"), "{error}");
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);

    // 4. Unreadable / malformed settings file fails closed as well.
    let broken_paths = WitcodePaths::with_base_dir(temp.join("broken"));
    let broken_setting = broken_paths.setting_file();
    std::fs::create_dir_all(broken_setting.parent().expect("setting parent"))
        .expect("create setting dir");
    std::fs::write(&broken_setting, "{not json").expect("write broken setting");
    let broken = MarketplaceHttp::new_for_paths(Some(origin.base_url()), 5_000, &broken_paths);
    let error = broken
        .fetch_json("https://cdn-zcode.z.ai/zcode/official-plugin/marketplace.json")
        .await
        .expect_err("broken settings must fail closed");
    assert!(error.contains("invalid proxy configuration"), "{error}");
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);

    // 5. Missing custom CA file fails closed.
    let missing_ca = temp.join("missing-ca.pem");
    let missing_ca_paths = WitcodePaths::with_base_dir(temp.join("missing-ca"));
    write_setting(
        &missing_ca_paths,
        json!({
            "httpProxy": proxy.base_url(),
            "httpProxyCaCertPath": missing_ca.to_string_lossy(),
        }),
    );
    let missing_ca_http =
        MarketplaceHttp::new_for_paths(Some(origin.base_url()), 5_000, &missing_ca_paths);
    let error = missing_ca_http
        .fetch_json("https://cdn-zcode.z.ai/zcode/official-plugin/marketplace.json")
        .await
        .expect_err("missing CA must fail closed");
    assert!(error.contains("invalid proxy configuration"), "{error}");
    assert!(error.contains("httpProxyCaCertPath"), "{error}");
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);
}

#[tokio::test]
async fn plugin_management_service_uses_persisted_proxy_from_paths() {
    let proxy = MockServer::start(|_| {
        json!({
            "name": "zcode-plugins-official",
            "description": "proxied official manifest",
            "plugins": []
        })
        .to_string()
    })
    .await;
    let temp = TempDir::new("plugin-management-proxy");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    write_setting(
        &paths,
        json!({
            "httpProxy": proxy.base_url(),
            "httpProxyNoProxy": "localhost",
        }),
    );
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");

    let options = PluginManagementOptions {
        paths: paths.clone(),
        http_base_url: Some("http://origin.example.test".to_owned()),
        http_timeout_ms: 5_000,
    };
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::with_options(options),
    );
    let channel = harness.client.get_channel("plugin-management");
    let result = call_json(
        &channel,
        "updatePluginMarketplace",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "marketplace": "zcode-plugins-official",
        }),
    )
    .await;
    assert_eq!(result["diagnostics"], json!([]));
    let requests = proxy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].target,
        "http://origin.example.test/zcode/official-plugin/marketplace.json"
    );
}
