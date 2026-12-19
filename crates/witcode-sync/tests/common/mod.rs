#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value as Json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{ChannelClient, ChannelServer, Error, FrameSink, Value};

pub type TestServer = ChannelServer<String>;

/// Unique temporary directory under the OS temp dir, removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-sync-test-{prefix}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Wires a Rust `ChannelClient` and `ChannelServer` through two async frame
/// queues.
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

pub fn to_json(value: &Value) -> Json {
    witcode_sync::util::value_to_json(value)
}

pub fn read_json(path: &Path) -> Json {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("unable to read {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("invalid json in {}: {error}", path.display()))
}

pub fn write_text(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent directories");
    }
    std::fs::write(path, content).expect("write fixture file");
}

pub fn error_message(error: &Error) -> String {
    error.message()
}

pub async fn call_json(channel: &witcode_rpc::Channel, method: &str, params: Json) -> Json {
    let result = channel
        .call(method, args(vec![params]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"));
    to_json(&result)
}

pub async fn call_no_args(channel: &witcode_rpc::Channel, method: &str) -> Value {
    channel
        .call(method, args(Vec::new()))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"))
}

pub async fn call_void(channel: &witcode_rpc::Channel, method: &str, params: Json) {
    let result = channel
        .call(method, args(vec![params]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"));
    assert!(
        matches!(result, Value::Undefined),
        "{method} should return void"
    );
}

pub async fn call_error(channel: &witcode_rpc::Channel, method: &str, params: Json) -> String {
    match channel.call(method, args(vec![params])).await {
        Ok(value) => panic!("{method} unexpectedly succeeded: {value:?}"),
        Err(error) => error_message(&error),
    }
}

pub fn write_json(path: &Path, value: &Json) {
    let mut content = serde_json::to_string_pretty(value).expect("serialize fixture");
    content.push('\n');
    write_text(path, &content);
}
