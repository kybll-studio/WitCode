//! Isolated test proving `StreamableHttpTransport::new` reads persisted
//! desktop proxy settings from the process environment without host injection.

#[path = "support/proxy_fixture.rs"]
mod proxy_fixture;

use std::collections::BTreeMap;

use proxy_fixture::MockHttpEndpoint;
use serde_json::json;
use witcode_mcp::{HttpTransportConfig, StreamableHttpTransport, Transport};

#[tokio::test]
async fn streamable_http_new_reads_persisted_proxy_settings() {
    let proxy = MockHttpEndpoint::start_json_rpc().await;
    let dir = tempfile::tempdir().unwrap();
    let desktop_home = dir.path().join("desktop-home");
    let setting_file = desktop_home
        .join(".witcode")
        .join("v2")
        .join("setting.json");
    std::fs::create_dir_all(setting_file.parent().unwrap()).unwrap();
    std::fs::write(
        &setting_file,
        serde_json::to_vec(&json!({"httpProxy": proxy.base_url()})).unwrap(),
    )
    .unwrap();
    let empty_data_base = dir.path().join("empty-data-base");
    std::fs::create_dir_all(&empty_data_base).unwrap();

    let previous_desktop = std::env::var_os("WITCODE_DESKTOP_HOME_DIR");
    let previous_data_base = std::env::var_os("WITCODE_DATA_BASE_DIR");
    std::env::set_var("WITCODE_DESKTOP_HOME_DIR", &desktop_home);
    std::env::set_var("WITCODE_DATA_BASE_DIR", &empty_data_base);

    let transport = StreamableHttpTransport::new(
        HttpTransportConfig::new("http://origin.example.test/mcp", BTreeMap::new()).unwrap(),
    );

    match previous_desktop {
        Some(value) => std::env::set_var("WITCODE_DESKTOP_HOME_DIR", value),
        None => std::env::remove_var("WITCODE_DESKTOP_HOME_DIR"),
    }
    match previous_data_base {
        Some(value) => std::env::set_var("WITCODE_DATA_BASE_DIR", value),
        None => std::env::remove_var("WITCODE_DATA_BASE_DIR"),
    }

    let transport = transport.expect("transport builds from persisted settings");
    transport
        .send(json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}))
        .await
        .expect("send through persisted proxy");
    let requests = proxy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].request_line,
        "POST http://origin.example.test/mcp HTTP/1.1"
    );
}
