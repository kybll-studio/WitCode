mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::TestDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use witcode_preinstalled::{
    proxy_configuration_error, CancellationToken, DownloadOptions, DownloadTransport,
    PreinstalledErrorKind, ProxySettings, ReqwestTransport, ReqwestTransportConfig,
};

#[derive(Clone)]
enum Route {
    Ok {
        body: Vec<u8>,
    },
    Redirect {
        location: String,
    },
    Status {
        code: u16,
    },
    OversizeNoLength {
        body: Vec<u8>,
    },
    OversizeContentLength {
        length: u64,
    },
    Stall {
        started: Arc<Notify>,
        partial: Vec<u8>,
    },
}

struct TestServer {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(routes: Vec<(&str, Route)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let routes: HashMap<String, Route> = routes
            .into_iter()
            .map(|(path, route)| (path.to_owned(), route))
            .collect();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let mut total = 0usize;
                    loop {
                        match socket.read(&mut buffer[total..]).await {
                            Ok(0) => break,
                            Ok(read) => {
                                total += read;
                                if buffer[..total]
                                    .windows(4)
                                    .any(|window| window == b"\r\n\r\n")
                                    || total == buffer.len()
                                {
                                    break;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                    let request = String::from_utf8_lossy(&buffer[..total]).into_owned();
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    let Some(route) = routes.get(&path).cloned() else {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    };
                    match route {
                        Route::Ok { body } => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&body).await;
                            let _ = socket.shutdown().await;
                        }
                        Route::Redirect { location } => {
                            let header = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                        }
                        Route::Status { code } => {
                            let header = format!(
                                "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                        }
                        Route::OversizeNoLength { body } => {
                            let _ = socket
                                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                                .await;
                            let _ = socket.write_all(&body).await;
                        }
                        Route::OversizeContentLength { length } => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        Route::Stall { started, partial } => {
                            // Chunked body without a declared length so the only failure
                            // path exercised here is the idle timeout (not the size cap).
                            let header =
                                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            let _ = socket.write_all(header.as_bytes()).await;
                            let chunk = format!("{:X}\r\n", partial.len());
                            let _ = socket.write_all(chunk.as_bytes()).await;
                            let _ = socket.write_all(&partial).await;
                            let _ = socket.write_all(b"\r\n").await;
                            let _ = socket.flush().await;
                            started.notify_one();
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    }
                });
            }
        });
        Self { port, task }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn options(max_bytes: u64) -> DownloadOptions {
    DownloadOptions {
        max_bytes,
        idle_timeout: Duration::from_secs(5),
    }
}

fn loopback_transport() -> ReqwestTransport {
    ReqwestTransport::new(ReqwestTransportConfig {
        use_system_proxy: false,
        ..ReqwestTransportConfig::default()
    })
    .expect("loopback transport")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reqwest_transport_downloads_streams_and_reports_progress() {
    let dir = TestDir::new("reqwest-ok");
    let body = b"hello loopback archive payload".to_vec();
    let server = TestServer::start(vec![("/ok", Route::Ok { body: body.clone() })]).await;
    let transport = loopback_transport();
    let destination = dir.child("archive.tar.gz");
    let cancel = CancellationToken::new();
    let progress_values = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progress_sink = Arc::clone(&progress_values);
    let progress = move |bytes: u64| {
        progress_sink.lock().expect("lock progress").push(bytes);
    };
    let outcome = transport
        .download(
            &server.url("/ok"),
            &destination,
            &options(body.len() as u64),
            &cancel,
            &progress,
        )
        .await
        .expect("download");
    assert_eq!(outcome.bytes_written, body.len() as u64);
    assert_eq!(std::fs::read(&destination).expect("read file"), body);
    let recorded = progress_values.lock().expect("lock progress").clone();
    assert_eq!(recorded.first().copied(), Some(0));
    assert_eq!(recorded.last().copied(), Some(body.len() as u64));
    assert!(recorded.windows(2).all(|pair| pair[0] <= pair[1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reqwest_transport_follows_same_host_redirect_and_limits_hops() {
    let dir = TestDir::new("reqwest-redirect");
    let server = TestServer::start(vec![
        (
            "/start",
            Route::Redirect {
                location: "/ok".to_owned(),
            },
        ),
        (
            "/ok",
            Route::Ok {
                body: b"redirected".to_vec(),
            },
        ),
        (
            "/loop1",
            Route::Redirect {
                location: "/loop2".to_owned(),
            },
        ),
        (
            "/loop2",
            Route::Redirect {
                location: "/loop1".to_owned(),
            },
        ),
        (
            "/cross",
            Route::Redirect {
                location: String::new(),
            },
        ),
        (
            "/file",
            Route::Redirect {
                location: "file:///etc/passwd".to_owned(),
            },
        ),
    ])
    .await;
    let transport = loopback_transport();
    let cancel = CancellationToken::new();
    let noop = |_: u64| {};

    let destination = dir.child("redirected.bin");
    transport
        .download(
            &server.url("/start"),
            &destination,
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect("same host redirect");
    assert_eq!(std::fs::read(&destination).expect("read"), b"redirected");

    let loop_error = transport
        .download(
            &server.url("/loop1"),
            &dir.child("loop.bin"),
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect_err("redirect limit");
    assert_eq!(loop_error.code(), PreinstalledErrorKind::Network.code());

    let file_error = transport
        .download(
            &server.url("/file"),
            &dir.child("file.bin"),
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect_err("unsupported scheme redirect");
    assert_eq!(file_error.code(), PreinstalledErrorKind::Network.code());

    let cross_transport = loopback_transport();
    let cross_server = TestServer::start(vec![
        (
            "/cross",
            Route::Redirect {
                location: format!("http://localhost:{}/ok", server.port),
            },
        ),
        (
            "/ok",
            Route::Ok {
                body: b"cross".to_vec(),
            },
        ),
    ])
    .await;
    let cross_error = cross_transport
        .download(
            &cross_server.url("/cross"),
            &dir.child("cross.bin"),
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect_err("cross-host redirect");
    assert_eq!(cross_error.code(), PreinstalledErrorKind::Network.code());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reqwest_transport_rejects_oversized_responses_and_bad_scheme() {
    let dir = TestDir::new("reqwest-limits");
    let server = TestServer::start(vec![
        ("/big-length", Route::OversizeContentLength { length: 100 }),
        (
            "/big-stream",
            Route::OversizeNoLength {
                body: vec![b'x'; 100],
            },
        ),
        ("/status", Route::Status { code: 500 }),
        ("/missing", Route::Ok { body: Vec::new() }),
    ])
    .await;
    let transport = loopback_transport();
    let cancel = CancellationToken::new();
    let noop = |_: u64| {};

    for (path, label) in [
        ("/big-length", "content-length cap"),
        ("/big-stream", "streaming cap"),
    ] {
        let destination = dir.child("big.bin");
        let error = transport
            .download(
                &server.url(path),
                &destination,
                &options(10),
                &cancel,
                &noop,
            )
            .await
            .expect_err(label);
        assert_eq!(
            error.code(),
            PreinstalledErrorKind::Checksum.code(),
            "{label}"
        );
        assert!(!destination.exists(), "{label} left partial file");
    }

    let status_error = transport
        .download(
            &server.url("/status"),
            &dir.child("status.bin"),
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect_err("http 500");
    assert_eq!(status_error.code(), PreinstalledErrorKind::Network.code());

    let missing_error = transport
        .download(
            &server.url("/missing-not-there"),
            &dir.child("missing.bin"),
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect_err("http 404");
    assert_eq!(missing_error.code(), PreinstalledErrorKind::Network.code());

    let scheme_error = transport
        .download(
            "file:///etc/passwd",
            &dir.child("scheme.bin"),
            &options(1024),
            &cancel,
            &noop,
        )
        .await
        .expect_err("file scheme");
    assert_eq!(scheme_error.code(), PreinstalledErrorKind::Network.code());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reqwest_transport_cancels_stalled_download_and_applies_idle_timeout() {
    let dir = TestDir::new("reqwest-cancel");
    let started = Arc::new(Notify::new());
    let server = TestServer::start(vec![(
        "/stall",
        Route::Stall {
            started: Arc::clone(&started),
            partial: b"partial".to_vec(),
        },
    )])
    .await;
    let transport = loopback_transport();
    let cancel = CancellationToken::new();
    let destination = dir.child("stalled.bin");
    let noop = |_: u64| {};
    let url = server.url("/stall");
    let cancel_clone = cancel.clone();
    let started_clone = Arc::clone(&started);
    let cancel_task = tokio::spawn(async move {
        started_clone.notified().await;
        cancel_clone.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        transport.download(&url, &destination, &options(1024), &cancel, &noop),
    )
    .await
    .expect("cancel completes");
    let _ = cancel_task.await;
    assert_eq!(
        result.expect_err("cancelled").code(),
        PreinstalledErrorKind::Interrupted.code()
    );
    assert!(!destination.exists(), "partial file must be removed");

    let timeout_dir = TestDir::new("reqwest-timeout");
    let timeout_started = Arc::new(Notify::new());
    let timeout_server = TestServer::start(vec![(
        "/stall",
        Route::Stall {
            started: Arc::clone(&timeout_started),
            partial: b"partial".to_vec(),
        },
    )])
    .await;
    let timeout_transport = loopback_transport();
    let timeout_cancel = CancellationToken::new();
    let timeout_destination = timeout_dir.child("timeout.bin");
    let timeout_options = DownloadOptions {
        max_bytes: 1024,
        idle_timeout: Duration::from_millis(150),
    };
    let noop = |_: u64| {};
    let timeout_result = timeout_transport
        .download(
            &timeout_server.url("/stall"),
            &timeout_destination,
            &timeout_options,
            &timeout_cancel,
            &noop,
        )
        .await
        .expect_err("idle timeout");
    assert_eq!(timeout_result.code(), PreinstalledErrorKind::Network.code());
    assert!(!timeout_destination.exists());
}

#[test]
fn reqwest_transport_configuration_compiles() {
    let transport = loopback_transport();
    let debug = format!("{transport:?}");
    assert!(debug.contains("ReqwestTransport"));
}

struct ProxyServer {
    port: u16,
    hits: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl ProxyServer {
    async fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let port = listener.local_addr().expect("proxy addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let hits = Arc::clone(&hits_task);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let mut total = 0usize;
                    loop {
                        match socket.read(&mut buffer[total..]).await {
                            Ok(0) => break,
                            Ok(read) => {
                                total += read;
                                if buffer[..total]
                                    .windows(4)
                                    .any(|window| window == b"\r\n\r\n")
                                    || total == buffer.len()
                                {
                                    break;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { port, hits, task }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for ProxyServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reqwest_transport_routes_through_configured_http_proxy_and_honours_no_proxy() {
    let dir = TestDir::new("reqwest-proxy");
    let cancel = CancellationToken::new();
    let noop = |_: u64| {};
    let proxied_body = b"downloaded through proxy".to_vec();
    let proxy = ProxyServer::start(proxied_body.clone()).await;
    let proxy_settings = ProxySettings::from_values(Some(&proxy.url()), None, None)
        .expect("valid http proxy settings");
    let transport = ReqwestTransport::new(ReqwestTransportConfig {
        use_system_proxy: false,
        proxy: proxy_settings,
        ..ReqwestTransportConfig::default()
    })
    .expect("proxy transport");

    let destination = dir.child("proxied.bin");
    transport
        .download(
            "http://downloads.example.invalid/archives/tool.tar.gz",
            &destination,
            &options(proxied_body.len() as u64),
            &cancel,
            &noop,
        )
        .await
        .expect("proxied download");
    assert_eq!(std::fs::read(&destination).expect("read"), proxied_body);
    assert_eq!(proxy.hits.load(Ordering::SeqCst), 1);

    // A matching `httpProxyNoProxy` entry bypasses the configured proxy and connects directly.
    let direct_body = b"direct loopback payload".to_vec();
    let server = TestServer::start(vec![(
        "/direct",
        Route::Ok {
            body: direct_body.clone(),
        },
    )])
    .await;
    let bypass_proxy = ProxyServer::start(b"proxy must not be used".to_vec()).await;
    let bypass_settings = ProxySettings::from_values(
        Some(&bypass_proxy.url()),
        Some("localhost, 127.0.0.1"),
        None,
    )
    .expect("proxy + no_proxy settings");
    let bypass_transport = ReqwestTransport::new(ReqwestTransportConfig {
        use_system_proxy: false,
        proxy: bypass_settings,
        ..ReqwestTransportConfig::default()
    })
    .expect("bypass transport");
    let direct_destination = dir.child("direct.bin");
    bypass_transport
        .download(
            &server.url("/direct"),
            &direct_destination,
            &options(direct_body.len() as u64),
            &cancel,
            &noop,
        )
        .await
        .expect("direct download");
    assert_eq!(
        std::fs::read(&direct_destination).expect("read direct"),
        direct_body
    );
    assert_eq!(
        bypass_proxy.hits.load(Ordering::SeqCst),
        0,
        "noProxy host must bypass the configured proxy"
    );
}

#[test]
fn reqwest_transport_rejects_socks_and_invalid_proxy_settings_without_leaking_credentials() {
    // SOCKS is not compiled into this crate: construction fails closed instead of mis-routing
    // or silently connecting directly, and credentials never appear in errors or Debug.
    let socks =
        ProxySettings::from_values(Some("socks5://user:supersecret@127.0.0.1:1080"), None, None)
            .expect("socks settings parse");
    let config = ReqwestTransportConfig {
        use_system_proxy: false,
        proxy: socks,
        ..ReqwestTransportConfig::default()
    };
    let debug = format!("{config:?}");
    assert!(!debug.contains("supersecret"), "{debug}");
    assert!(!debug.contains("user:"), "{debug}");
    let error = match ReqwestTransport::new(config) {
        Ok(_) => panic!("SOCKS proxy must be rejected fail-closed"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), PreinstalledErrorKind::Network);
    assert!(
        error
            .detail()
            .is_some_and(|detail| detail.contains("unsupported-proxy-scheme")),
        "unexpected detail: {:?}",
        error.detail()
    );
    let rendered = format!("{error:?} {error}");
    assert!(!rendered.contains("supersecret"), "{rendered}");
    assert!(!rendered.contains("user:"), "{rendered}");

    // A custom CA file that does not exist also fails construction (no silent direct fallback)
    // without echoing the local path.
    let dir = TestDir::new("reqwest-proxy-ca");
    let missing_ca = dir.child("missing-ca.pem");
    let ca_settings = ProxySettings::from_values(None, None, Some(&missing_ca.to_string_lossy()))
        .expect("ca settings parse");
    let ca_error = match ReqwestTransport::new(ReqwestTransportConfig {
        use_system_proxy: false,
        proxy: ca_settings,
        ..ReqwestTransportConfig::default()
    }) {
        Ok(_) => panic!("missing CA must fail transport construction"),
        Err(error) => error,
    };
    assert_eq!(ca_error.kind(), PreinstalledErrorKind::Network);
    assert!(
        ca_error
            .detail()
            .is_some_and(|detail| detail.contains("certificate-file")),
        "unexpected detail: {:?}",
        ca_error.detail()
    );
    let rendered = format!("{ca_error:?} {ca_error}");
    assert!(!rendered.contains("missing-ca.pem"), "{rendered}");

    // Malformed setting values map onto fixed, credential-free categories.
    let invalid_url =
        ProxySettings::from_values(Some("ftp://user:supersecret@127.0.0.1:21"), None, None)
            .expect_err("unsupported scheme must be rejected while parsing settings");
    let mapped = proxy_configuration_error(&invalid_url);
    assert!(
        mapped
            .detail()
            .is_some_and(|detail| detail.contains("unsupported-proxy-scheme")),
        "unexpected detail: {:?}",
        mapped.detail()
    );
    let rendered = format!("{mapped:?} {mapped}");
    assert!(!rendered.contains("supersecret"), "{rendered}");

    let invalid_no_proxy =
        ProxySettings::from_values(Some("http://127.0.0.1:7890"), Some("bad host:port"), None)
            .expect_err("invalid no_proxy must be rejected");
    let mapped = proxy_configuration_error(&invalid_no_proxy);
    assert!(
        mapped
            .detail()
            .is_some_and(|detail| detail.contains("invalid-no-proxy")),
        "unexpected detail: {:?}",
        mapped.detail()
    );
}
