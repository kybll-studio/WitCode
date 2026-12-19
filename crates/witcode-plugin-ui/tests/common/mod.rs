#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{Channel, ChannelClient, ChannelServer, Error, FrameSink, Value};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temporary directory under `std::env::temp_dir()`; removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let unique = format!(
            "witcode-plugin-ui-{prefix}-{}-{nanos}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub type TestServer = ChannelServer<String>;

/// Wires a `ChannelClient` and `ChannelServer` through in-memory frame queues,
/// mirroring the real binary RPC transport.
pub struct Harness {
    pub client: ChannelClient,
    pub server: TestServer,
    tasks: Vec<JoinHandle<()>>,
    server_frames: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Harness {
    pub async fn new() -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let server_frames = Arc::new(Mutex::new(Vec::new()));

        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let recorded = Arc::clone(&server_frames);
        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            recorded.lock().unwrap().push(frame.clone());
            let _ = server_to_client_tx.send(frame);
        });
        let server = ChannelServer::<String>::new(server_sink, "test-context".to_owned());

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                if let Err(error) = server_for_pump.handle_message(&frame) {
                    eprintln!("test harness server decode error: {error}");
                }
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                if let Err(error) = client_for_pump.handle_message(&frame) {
                    eprintln!("test harness client decode error: {error}");
                }
            }
        });

        client
            .wait_initialized()
            .await
            .expect("client receives Initialize");

        Self {
            client,
            server,
            tasks: vec![server_pump, client_pump],
            server_frames,
        }
    }

    pub fn channel(&self, name: &str) -> Channel {
        self.client.get_channel(name)
    }

    pub fn server_frame_count(&self) -> usize {
        self.server_frames.lock().unwrap().len()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

pub fn args(items: Vec<Value>) -> Value {
    Value::Array(items)
}

pub fn s(value: &str) -> Value {
    Value::String(value.to_owned())
}

pub fn call_args(params: Value) -> Value {
    Value::Array(vec![params])
}

pub fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field '{key}' in {value:?}"))
}

pub fn get_bool(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(flag)) => *flag,
        other => panic!("expected bool field '{key}', got {other:?}"),
    }
}

pub fn get_i64(value: &Value, key: &str) -> i64 {
    match value.get(key) {
        Some(Value::Int(number)) => *number as i64,
        Some(Value::Float(number)) => *number as i64,
        other => panic!("expected number field '{key}', got {other:?}"),
    }
}

pub fn rpc_error(error: &Error) -> &witcode_rpc::RpcError {
    error.as_rpc().expect("expected structured RpcError")
}

pub async fn recv_within<T>(duration: Duration, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(duration, future)
        .await
        .expect("timed out waiting for RPC event")
}

pub async fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !predicate() {
        if start.elapsed() > timeout {
            panic!("condition not met within {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}
