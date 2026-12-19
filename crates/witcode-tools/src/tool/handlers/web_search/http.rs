//! HTTP client, local proxy discovery and bounded response reading for the
//! native search aggregator.
//!
//! Proxy detection is a plain TCP connect probe (300ms each) against the
//! conventional local proxy ports, tried in order. It never reads or writes
//! `HTTP_PROXY`/`HTTPS_PROXY` environment variables: choosing "no proxy"
//! explicitly calls `ClientBuilder::no_proxy()` so the process environment
//! cannot silently route traffic.

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use reqwest::Client;

use crate::tool::ports::{
    WebSearchAggregateConfig, WebSearchProxyMode, WEB_SEARCH_AGGREGATE_MAX_PROXY_URL_CHARS,
};

/// Conventional local proxy ports, probed in this order (Clash, Clash Verge,
/// v2rayN). Keep in sync with the settings description.
pub(crate) const LOCAL_PROXY_PORTS: [u16; 3] = [7890, 7897, 10809];
const PROXY_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

pub(crate) const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36";

/// Result of an HTTP request before engine-specific status/block handling.
pub(crate) enum FetchError {
    Timeout,
    Unreachable(String),
}

pub(crate) struct FetchResponse {
    pub status: u16,
    pub body: String,
}

/// Builds the shared HTTP client and resolves the proxy actually used.
///
/// `manual` mode without a valid `proxy_url` is a configuration error (the
/// tool must not silently fall back to a direct connection).
pub(crate) async fn build_client(
    config: &WebSearchAggregateConfig,
) -> Result<(Client, Option<String>), String> {
    let proxy_url = match config.proxy_mode {
        WebSearchProxyMode::Off => None,
        WebSearchProxyMode::Auto => detect_local_proxy(&LOCAL_PROXY_PORTS).await,
        WebSearchProxyMode::Manual => match config.proxy_url.as_deref() {
            Some(url) => Some(url.to_string()),
            None => {
                return Err(format!(
                    "webSearchAggregateProxyMode is `manual` but webSearchAggregateProxyUrl is missing or invalid (must be an http/https URL without credentials, ≤{WEB_SEARCH_AGGREGATE_MAX_PROXY_URL_CHARS} chars)"
                ))
            }
        },
    };
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::limited(4))
        .user_agent(BROWSER_USER_AGENT);
    match proxy_url.as_deref() {
        Some(url) => {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|error| format!("Invalid web search proxy URL: {error}"))?;
            builder = builder.proxy(proxy);
        }
        None => {
            // Ignore process-level proxy environment variables.
            builder = builder.no_proxy();
        }
    }
    let client = builder
        .build()
        .map_err(|error| format!("Failed to build web search HTTP client: {error}"))?;
    Ok((client, proxy_url))
}

/// Probes the given ports sequentially; the first accepting port wins.
pub(crate) async fn detect_local_proxy(ports: &[u16]) -> Option<String> {
    for &port in ports {
        let open = tokio::task::spawn_blocking(move || probe_port(port))
            .await
            .unwrap_or(false);
        if open {
            return Some(format!("http://127.0.0.1:{port}"));
        }
    }
    None
}

fn probe_port(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&address, PROXY_PROBE_TIMEOUT).is_ok()
}

/// Sends one GET request and returns at most 2 MiB of body text.
pub(crate) async fn fetch(
    client: &Client,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> Result<FetchResponse, FetchError> {
    let mut request = client
        .get(url)
        .timeout(Duration::from_millis(timeout_ms))
        // No `gzip` reqwest feature is enabled for this crate: ask servers for
        // an uncompressed response instead.
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send().await.map_err(classify)?;
    let status = response.status().as_u16();
    let mut body: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(FetchError::Unreachable(
                        "response exceeds the 2 MiB limit".to_string(),
                    ));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => return Err(classify(error)),
        }
    }
    Ok(FetchResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn classify(error: reqwest::Error) -> FetchError {
    if error.is_timeout() {
        FetchError::Timeout
    } else {
        FetchError::Unreachable(format!("request failed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detects_first_open_port_from_a_local_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        // A closed port first proves the probe keeps trying in order.
        let closed = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = probe.local_addr().unwrap().port();
            drop(probe);
            port
        };
        let detected = detect_local_proxy(&[closed, port]).await;
        assert_eq!(detected, Some(format!("http://127.0.0.1:{port}")));
        let _ = accept.join();
    }

    #[tokio::test]
    async fn manual_mode_requires_a_valid_proxy_url() {
        let config = WebSearchAggregateConfig {
            proxy_mode: WebSearchProxyMode::Manual,
            proxy_url: None,
            ..Default::default()
        };
        assert!(build_client(&config).await.is_err());
    }

    #[tokio::test]
    async fn off_mode_never_probes_and_builds_a_direct_client() {
        let config = WebSearchAggregateConfig {
            proxy_mode: WebSearchProxyMode::Off,
            ..Default::default()
        };
        let (_, proxy) = build_client(&config).await.unwrap();
        assert!(proxy.is_none());
    }

    #[test]
    fn probe_port_rejects_closed_ports() {
        let closed = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        assert!(!probe_port(closed));
    }
}
