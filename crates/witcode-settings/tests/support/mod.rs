#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value as Json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{ChannelClient, ChannelServer, Error, FrameSink, Value};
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

/// Builds the positional-argument array for a channel `call`.
pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

/// Converts a wire value to JSON for assertions.
pub fn to_json(value: &Value) -> Json {
    witcode_settings::wire::value_to_json(value)
}

pub fn rpc_code(error: &Error) -> Option<String> {
    error.as_rpc()?.code.as_ref().and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        _ => None,
    })
}

pub fn rpc_kind(error: &Error) -> Option<String> {
    error.as_rpc()?.kind.as_ref().and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        _ => None,
    })
}

/// `WitcodePaths` rooted at `root` with an empty env snapshot (HOME/dataBaseDir = root).
pub fn test_paths(root: &std::path::Path) -> WitcodePaths {
    WitcodePaths::with_base_dir(root)
}

/// Extracts a JSON string field; panics when absent.
pub fn str_field<'a>(value: &'a Json, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("missing string field {key} in {value}"))
}

pub fn read_json(path: &std::path::Path) -> Json {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("unable to read {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("invalid json in {}: {error}", path.display()))
}
