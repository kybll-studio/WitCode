//! Isolated test proving default WebFetch / WebSearch clients read persisted
//! proxy settings from the process environment without upper-layer injection.

#[path = "support/web_proxy_fixture.rs"]
mod web_proxy_fixture;

use serde_json::json;
use web_proxy_fixture::{MockWebEndpoint, MockWebResponse};
use witcode_tools::tool::context::ToolContext;
use witcode_tools::tool::handlers::web::{HttpWebSearchBackend, WebFetchHandler};
use witcode_tools::tool::ports::{WebSearchBackend, WebSearchRequest};
use witcode_tools::ToolHandler;

#[tokio::test]
async fn default_webfetch_and_websearch_read_persisted_proxy_settings() {
    let proxy = MockWebEndpoint::start(|request| {
        if request.target.contains("/search") {
            MockWebResponse::json(
                r#"{"results":[{"title":"Persisted Search","url":"https://example.com/env"}]}"#,
            )
        } else {
            MockWebResponse::html(
                "<html><body><h1>Persisted Fetch</h1><p>via persisted proxy</p></body></html>",
            )
        }
    })
    .await;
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

    let search_result = async {
        let backend = HttpWebSearchBackend::new("http://origin.example.test/search");
        match backend {
            Ok(backend) => backend
                .search(WebSearchRequest {
                    query: "persisted".to_owned(),
                    ..WebSearchRequest::default()
                })
                .await
                .map_err(|error| error.message),
            Err(error) => Err(error.message),
        }
    }
    .await;
    let fetch_context = ToolContext::new(std::env::temp_dir(), std::env::temp_dir(), "session-env");
    let fetch_result = WebFetchHandler::default()
        .handle(
            json!({"url": "http://127.0.0.1:9/env-fetch", "prompt": "summarize"}),
            &fetch_context,
        )
        .await
        .map_err(|error| format!("{error:?}"));

    match previous_desktop {
        Some(value) => std::env::set_var("WITCODE_DESKTOP_HOME_DIR", value),
        None => std::env::remove_var("WITCODE_DESKTOP_HOME_DIR"),
    }
    match previous_data_base {
        Some(value) => std::env::set_var("WITCODE_DATA_BASE_DIR", value),
        None => std::env::remove_var("WITCODE_DATA_BASE_DIR"),
    }

    let search_result = search_result.expect("persisted WebSearch proxy");
    assert_eq!(search_result["results"][0]["title"], "Persisted Search");
    let fetch_output = fetch_result.expect("persisted WebFetch proxy");
    assert!(fetch_output["result"]
        .as_str()
        .unwrap()
        .contains("Persisted Fetch"));

    let requests = proxy.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]
        .target
        .starts_with("http://origin.example.test/search?"));
    assert_eq!(
        requests[1].request_line,
        "GET http://127.0.0.1:9/env-fetch HTTP/1.1"
    );
}
