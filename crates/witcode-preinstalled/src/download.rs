use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::contract::is_valid_download_url;
use crate::error::{IoStage, PreinstalledError};
use crate::proxy::{apply_proxy, ProxyConfigError, ProxyConfigErrorKind, ProxySettings};

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_MAX_REDIRECTS: usize = 3;
pub const DEFAULT_USER_AGENT: &str = "WitCode-Preinstalled-Tools/4.2";

/// Cooperative cancellation token (watch-based, cloneable, async-aware).
#[derive(Clone)]
pub struct CancellationToken {
    sender: Arc<watch::Sender<bool>>,
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        let (sender, _receiver) = watch::channel(false);
        Self {
            sender: Arc::new(sender),
        }
    }

    pub fn cancel(&self) {
        let _ = self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    pub async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Hard upper bound of bytes accepted from the server (the manifest archive size).
    pub max_bytes: u64,
    /// Timeout for connect-phase stalls while waiting for headers or the next chunk.
    pub idle_timeout: Duration,
}

impl DownloadOptions {
    pub fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub bytes_written: u64,
}

pub type DownloadFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DownloadOutcome, PreinstalledError>> + Send + 'a>>;

/// Injectable transfer used by the installer runtime. Implementations stream bytes to
/// destination, enforce max_bytes, observe cancel and report cumulative bytes via progress.
pub trait DownloadTransport: Send + Sync {
    fn download<'a>(
        &'a self,
        url: &'a str,
        destination: &'a Path,
        options: &'a DownloadOptions,
        cancel: &'a CancellationToken,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> DownloadFuture<'a>;
}

#[derive(Debug, Clone)]
pub struct ReqwestTransportConfig {
    pub connect_timeout: Duration,
    pub max_redirects: usize,
    pub user_agent: String,
    pub allow_cross_host_redirects: bool,
    /// Whether to honour system proxy configuration. Production keeps this enabled and the
    /// crate enables reqwest's `system-proxy` feature, so clients read OS proxy settings
    /// (Windows/macOS) as well as proxy environment variables; loopback tests disable it so
    /// local requests never leave the machine.
    pub use_system_proxy: bool,
    /// Explicit app proxy settings (`httpProxy` / `httpProxyNoProxy` /
    /// `httpProxyCaCertPath`). When either a proxy or a custom CA is configured the shared
    /// proxy rules from `witcode-settings` are applied (HTTP/HTTPS proxies only — SOCKS is
    /// rejected fail-closed — plus `noProxy` bypass rules and custom root certificates).
    /// When neither is configured, `use_system_proxy` keeps the previous behaviour.
    pub proxy: ProxySettings,
}

impl Default for ReqwestTransportConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            allow_cross_host_redirects: false,
            use_system_proxy: true,
            proxy: ProxySettings::none(),
        }
    }
}

/// Maps a shared proxy-configuration error onto the closed installer error contract without
/// echoing proxy URLs, credentials or local paths. The detail only carries a fixed category.
pub fn proxy_configuration_error(error: &ProxyConfigError) -> PreinstalledError {
    let reason = match error.kind() {
        ProxyConfigErrorKind::SettingType => "invalid-setting-type",
        ProxyConfigErrorKind::InvalidProxyUrl => "invalid-proxy-url",
        ProxyConfigErrorKind::UnsupportedProxyScheme => {
            "unsupported-proxy-scheme (only http/https proxies are supported)"
        }
        ProxyConfigErrorKind::InvalidNoProxy => "invalid-no-proxy",
        ProxyConfigErrorKind::CertificateFile => "certificate-file",
        ProxyConfigErrorKind::InvalidCertificate => "invalid-certificate",
        ProxyConfigErrorKind::SettingsFile => "settings-file",
        ProxyConfigErrorKind::ClientBuild => "client-build",
    };
    PreinstalledError::network(format!("proxy configuration rejected: {reason}"))
}

/// Production download transport using reqwest with rustls, streaming writes, size caps,
/// cancellation and a strict redirect policy (bounded hops, http/https only, no credentials,
/// no https downgrade, same-host by default).
pub struct ReqwestTransport {
    client: reqwest::Client,
    config: ReqwestTransportConfig,
}

impl fmt::Debug for ReqwestTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReqwestTransport")
            .field("max_redirects", &self.config.max_redirects)
            .finish()
    }
}

impl ReqwestTransport {
    pub fn new(config: ReqwestTransportConfig) -> Result<Self, PreinstalledError> {
        let max_redirects = config.max_redirects;
        let allow_cross_host = config.allow_cross_host_redirects;
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > max_redirects {
                return attempt.error("too many redirects");
            }
            let target = attempt.url();
            if !matches!(target.scheme(), "http" | "https") {
                return attempt.error("unsupported redirect scheme");
            }
            if !target.username().is_empty() || target.password().is_some() {
                return attempt.error("redirect credentials are not allowed");
            }
            if let Some(initial) = attempt.previous().first() {
                if initial.scheme() == "https" && target.scheme() == "http" {
                    return attempt.error("https downgrade redirect is not allowed");
                }
                if !allow_cross_host && initial.host_str() != target.host_str() {
                    return attempt.error("cross-host redirect is not allowed");
                }
            }
            attempt.follow()
        });
        let builder = reqwest::Client::builder()
            .redirect(policy)
            .connect_timeout(config.connect_timeout)
            .user_agent(config.user_agent.clone());
        let builder = if config.proxy.has_proxy() || config.proxy.has_custom_ca() {
            apply_proxy(builder, &config.proxy, false)
                .map_err(|error| proxy_configuration_error(&error))?
        } else if config.use_system_proxy {
            builder
        } else {
            builder.no_proxy()
        };
        let client = builder
            .build()
            .map_err(|_| PreinstalledError::network("http client build failed"))?;
        Ok(Self { client, config })
    }

    pub fn with_defaults() -> Result<Self, PreinstalledError> {
        Self::new(ReqwestTransportConfig::default())
    }

    async fn download_inner(
        &self,
        url: &str,
        destination: &Path,
        options: &DownloadOptions,
        cancel: &CancellationToken,
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<DownloadOutcome, PreinstalledError> {
        if !is_valid_download_url(url) {
            return Err(PreinstalledError::network("invalid download url"));
        }
        if cancel.is_cancelled() {
            return Err(PreinstalledError::interrupted());
        }
        let mut response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(PreinstalledError::interrupted()),
            result = tokio::time::timeout(options.idle_timeout, self.client.get(url).send()) => {
                match result {
                    Ok(Ok(response)) => response,
                    Ok(Err(_)) => return Err(PreinstalledError::network("download request failed")),
                    Err(_) => return Err(PreinstalledError::network("download request timed out")),
                }
            }
        };
        if !response.status().is_success() {
            return Err(PreinstalledError::network(format!(
                "http status {}",
                response.status().as_u16()
            )));
        }
        if let Some(length) = response.content_length() {
            if length > options.max_bytes {
                return Err(PreinstalledError::checksum(
                    "response exceeds expected archive size",
                ));
            }
        }
        let mut file = tokio::fs::File::create(destination)
            .await
            .map_err(|error| PreinstalledError::from_io(IoStage::Download, &error))?;
        progress(0);
        let stream_result: Result<u64, PreinstalledError> = async {
            let mut written: u64 = 0;
            loop {
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(PreinstalledError::interrupted()),
                    result = tokio::time::timeout(options.idle_timeout, response.chunk()) => result,
                };
                let chunk = match next {
                    Ok(Ok(Some(chunk))) => chunk,
                    Ok(Ok(None)) => break,
                    Ok(Err(_)) => return Err(PreinstalledError::network("download stream failed")),
                    Err(_) => return Err(PreinstalledError::network("download stream timed out")),
                };
                written = written.saturating_add(chunk.len() as u64);
                if written > options.max_bytes {
                    return Err(PreinstalledError::checksum(
                        "response exceeds expected archive size",
                    ));
                }
                if let Err(error) = file.write_all(&chunk).await {
                    return Err(PreinstalledError::from_io(IoStage::Download, &error));
                }
                progress(written);
            }
            Ok(written)
        }
        .await;
        match stream_result {
            Ok(written) => {
                if let Err(error) = file.flush().await {
                    drop(file);
                    let _ = tokio::fs::remove_file(destination).await;
                    return Err(PreinstalledError::from_io(IoStage::Download, &error));
                }
                if let Err(error) = file.sync_all().await {
                    drop(file);
                    let _ = tokio::fs::remove_file(destination).await;
                    return Err(PreinstalledError::from_io(IoStage::Download, &error));
                }
                Ok(DownloadOutcome {
                    bytes_written: written,
                })
            }
            Err(error) => {
                drop(file);
                let _ = tokio::fs::remove_file(destination).await;
                Err(error)
            }
        }
    }
}

impl DownloadTransport for ReqwestTransport {
    fn download<'a>(
        &'a self,
        url: &'a str,
        destination: &'a Path,
        options: &'a DownloadOptions,
        cancel: &'a CancellationToken,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> DownloadFuture<'a> {
        Box::pin(self.download_inner(url, destination, options, cancel, progress))
    }
}
