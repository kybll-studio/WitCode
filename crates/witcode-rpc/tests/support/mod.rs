#![allow(dead_code)]

pub mod golden_data;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{ChannelClient, ChannelServer, FrameSink};

pub fn decode_hex(text: &str) -> Vec<u8> {
    assert!(
        text.len().is_multiple_of(2),
        "hex string must have an even length"
    );
    (0..text.len() / 2)
        .map(|index| {
            u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).expect("valid hex digits")
        })
        .collect()
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub type TestServer = ChannelServer<String>;

/// Wires a Rust `ChannelClient` and `ChannelServer` through two async frame
/// queues, mirroring the in-memory message-passing protocol from `protocol.ts`.
pub struct Harness {
    pub client: ChannelClient,
    pub server: TestServer,
    pub client_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    pub server_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Harness {
    pub async fn new(timeout: Duration) -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let client_frames = Arc::new(Mutex::new(Vec::new()));
        let server_frames = Arc::new(Mutex::new(Vec::new()));

        let recorded_client_frames = Arc::clone(&client_frames);
        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            recorded_client_frames.lock().unwrap().push(frame.clone());
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let recorded_server_frames = Arc::clone(&server_frames);
        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            recorded_server_frames.lock().unwrap().push(frame.clone());
            let _ = server_to_client_tx.send(frame);
        });
        let server =
            ChannelServer::<String>::with_options(server_sink, "ctx".to_owned(), timeout, false);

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
            .expect("client should receive Initialize");

        Self {
            client,
            server,
            client_frames,
            server_frames,
            tasks: vec![server_pump, client_pump],
        }
    }

    pub fn client_frames(&self) -> Vec<Vec<u8>> {
        self.client_frames.lock().unwrap().clone()
    }

    pub fn server_frames(&self) -> Vec<Vec<u8>> {
        self.server_frames.lock().unwrap().clone()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
