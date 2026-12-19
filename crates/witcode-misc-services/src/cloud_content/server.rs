//! Minimal loopback HTTP server that serves leased content-bundle files to
//! the renderer (mirrors the `node:http` server in `cloudContentService.ts`).

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::{ServiceError, ServiceResult};

use super::cache::ContentBundleCache;

const CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; sandbox allow-scripts";

fn mime_for_extension(extension: &str) -> Option<&'static str> {
    match extension {
        "html" => Some("text/html; charset=utf-8"),
        "js" => Some("text/javascript; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "woff2" => Some("font/woff2"),
        "json" => Some("application/json"),
        _ => None,
    }
}

/// Loopback resource server owned by a [`super::CloudContentService`].
pub struct LeaseResourceServer {
    origin: String,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl LeaseResourceServer {
    pub async fn start(
        cache: Arc<ContentBundleCache>,
        lease_check: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> ServiceResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| ServiceError::new(format!("cloud_content_address: {error}")))?;
        let address = listener
            .local_addr()
            .map_err(|error| ServiceError::new(format!("cloud_content_address: {error}")))?;
        let origin = format!("http://127.0.0.1:{}", address.port());
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let cache = Arc::clone(&cache);
                                let lease_check = Arc::clone(&lease_check);
                                tokio::spawn(async move {
                                    let _ = handle_connection(stream, cache, lease_check).await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        Ok(Self {
            origin,
            shutdown: Some(shutdown_tx),
            task,
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    cache: Arc<ContentBundleCache>,
    lease_check: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> std::io::Result<()> {
    let header =
        match tokio::time::timeout(Duration::from_secs(10), read_request_head(&mut stream)).await {
            Ok(Ok(header)) => header,
            _ => return write_not_found(&mut stream).await,
        };
    let request_line = header.lines().next().unwrap_or_default().trim();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" || target.is_empty() {
        return write_not_found(&mut stream).await;
    }
    let path_part = target.split('?').next().unwrap_or(target);
    let mut segments = path_part.split('/');
    let _leading = segments.next();
    let Some(lease_id) = segments.next().filter(|value| !value.is_empty()) else {
        return write_not_found(&mut stream).await;
    };
    if !lease_check(lease_id) {
        return write_not_found(&mut stream).await;
    }
    let raw_path = segments.collect::<Vec<_>>().join("/");
    let Some(path) = percent_decode(&raw_path) else {
        return write_not_found(&mut stream).await;
    };
    let extension = std::path::Path::new(&path)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    let Some(mime) = extension.as_deref().and_then(mime_for_extension) else {
        return write_not_found(&mut stream).await;
    };
    let Ok(content) = cache.read(lease_id, &path).await else {
        return write_not_found(&mut stream).await;
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nContent-Security-Policy: {CSP}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nCross-Origin-Resource-Policy: cross-origin\r\nConnection: close\r\n\r\n",
        content.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&content).await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn read_request_head(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 16 * 1024 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

async fn write_not_found(stream: &mut TcpStream) -> std::io::Result<()> {
    stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = (bytes[index + 1] as char).to_digit(16)?;
            let low = (bytes[index + 2] as char).to_digit(16)?;
            decoded.push(((high << 4) | low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}
