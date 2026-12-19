//! `cloud-content` service channel (mirrors upstream `cloudContentService.ts`
//! and its content bundle cache).
//!
//! Bundles are fetched only from URLs that were published by a verified
//! marketing-touch snapshot, verified by sha256, extracted with strict limits
//! into a per-host cache directory, and served through a loopback-only HTTP
//! server guarded by short-lived leases.

pub mod cache;
pub mod server;
pub mod zip;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use url::Url;
use uuid::Uuid;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::CLOUD_CONTENT;
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};
use crate::http::{no_redirect_http_client, HttpClientSlot};
use crate::marketing_touch::{MarketingAsset, MarketingAssetRegistry};
use crate::util::lock;
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, required_arg, value_to_json,
};

use cache::{encode_uri_component, trusted_from_assets, ContentBundle, ContentBundleCache};

pub use cache::{
    validate_content_bundle_path, AcquiredBundle, ContentBundle as CloudContentBundle, CACHE_LIMIT,
    EXPANDED_LIMIT, ZIP_LIMIT,
};
pub use server::LeaseResourceServer;

/// Result of `prepare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudContentPrepareResult {
    pub lease_id: String,
    pub url: String,
    pub cache_hit: bool,
}

pub type CloudContentTrustedUrlPredicate = Arc<dyn Fn(&Url) -> bool + Send + Sync>;

pub struct CloudContentServiceOptions {
    pub cache_root: PathBuf,
    pub published_assets: Option<Arc<MarketingAssetRegistry>>,
    pub client: Option<Client>,
    pub is_trusted_url: Option<CloudContentTrustedUrlPredicate>,
    pub download_timeout: Option<Duration>,
}

impl CloudContentServiceOptions {
    pub fn new(cache_root: impl Into<PathBuf>) -> Self {
        Self {
            cache_root: cache_root.into(),
            published_assets: None,
            client: None,
            is_trusted_url: None,
            download_timeout: None,
        }
    }

    /// Builds the default per-host cache root from `WitcodePaths`.
    pub fn for_paths(
        paths: &WitcodePaths,
        published_assets: Option<Arc<MarketingAssetRegistry>>,
    ) -> Self {
        let cache_root = paths
            .app_config_dir()
            .join("cache")
            .join("content-bundles")
            .join(Uuid::new_v4().to_string());
        Self {
            cache_root,
            published_assets,
            client: None,
            is_trusted_url: None,
            download_timeout: None,
        }
    }

    pub fn with_published_assets(mut self, assets: Arc<MarketingAssetRegistry>) -> Self {
        self.published_assets = Some(assets);
        self
    }

    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    pub fn with_is_trusted_url(
        mut self,
        is_trusted_url: Arc<dyn Fn(&Url) -> bool + Send + Sync>,
    ) -> Self {
        self.is_trusted_url = Some(is_trusted_url);
        self
    }

    pub fn with_download_timeout(mut self, timeout: Duration) -> Self {
        self.download_timeout = Some(timeout);
        self
    }
}

struct Inner {
    published_assets: Option<Arc<MarketingAssetRegistry>>,
    cache: Arc<ContentBundleCache>,
    disposed: AtomicBool,
    used_cache: AtomicBool,
    leases: std::sync::Mutex<HashSet<String>>,
    server: tokio::sync::Mutex<Option<LeaseResourceServer>>,
    cache_root: PathBuf,
}

/// `cloud-content` service implementation.
pub struct CloudContentService {
    inner: Arc<Inner>,
}

impl CloudContentService {
    pub fn new(options: CloudContentServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: CloudContentServiceOptions) -> Self {
        let trusted: Arc<dyn Fn(&Url) -> bool + Send + Sync> = options
            .is_trusted_url
            .or_else(|| {
                options
                    .published_assets
                    .as_ref()
                    .map(|assets| trusted_from_assets(Arc::clone(assets)))
            })
            .unwrap_or_else(|| Arc::new(|_: &Url| false));
        let cache_root = options.cache_root;
        let cache = Arc::new(ContentBundleCache::new_with_slot(
            cache_root.clone(),
            options
                .client
                .map(HttpClientSlot::explicit)
                .unwrap_or_else(no_redirect_http_client),
            trusted,
            options.download_timeout,
        ));
        let inner = Arc::new(Inner {
            published_assets: options.published_assets,
            cache,
            disposed: AtomicBool::new(false),
            used_cache: AtomicBool::new(false),
            leases: std::sync::Mutex::new(HashSet::new()),
            server: tokio::sync::Mutex::new(None),
            cache_root,
        });
        Self { inner }
    }

    /// Convenience constructor wiring the cache root under `paths`.
    pub fn with_paths(
        paths: &WitcodePaths,
        published_assets: Option<Arc<MarketingAssetRegistry>>,
    ) -> Self {
        Self::new(CloudContentServiceOptions::for_paths(
            paths,
            published_assets,
        ))
    }

    pub fn cache_root(&self) -> &std::path::Path {
        &self.inner.cache_root
    }

    async fn ensure_server(&self) -> ServiceResult<String> {
        let mut guard = self.inner.server.lock().await;
        if let Some(server) = guard.as_ref() {
            return Ok(server.origin().to_owned());
        }
        let inner = Arc::clone(&self.inner);
        let lease_check: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |lease_id| {
            if inner.disposed.load(Ordering::SeqCst) {
                return false;
            }
            lock(&inner.leases).contains(lease_id)
        });
        let server = LeaseResourceServer::start(Arc::clone(&self.inner.cache), lease_check).await?;
        let origin = server.origin().to_owned();
        *guard = Some(server);
        Ok(origin)
    }

    async fn cleanup_lease(&self, lease_id: &str) {
        lock(&self.inner.leases).remove(lease_id);
        let _ = self.inner.cache.release(lease_id).await;
    }

    /// Downloads (or reuses) a published content bundle and returns a leased
    /// loopback URL.
    pub async fn prepare(&self, bundle_json: &Json) -> ServiceResult<CloudContentPrepareResult> {
        let bundle = ContentBundle::from_json(bundle_json)?;
        if self.inner.disposed.load(Ordering::SeqCst) {
            return Err(ServiceError::new("cloud_content_disposed"));
        }
        let allowed = self.inner.published_assets.as_ref().is_some_and(|assets| {
            assets.allows(&MarketingAsset {
                src: bundle.url.clone(),
                sha256: bundle.sha256.clone(),
            })
        });
        if !allowed {
            return Err(ServiceError::new("cloud_content_source"));
        }
        let acquired = self.inner.cache.acquire(&bundle).await?;
        self.inner.used_cache.store(true, Ordering::SeqCst);
        let lease_id = acquired.lease_id.clone();
        lock(&self.inner.leases).insert(lease_id.clone());
        if self.inner.disposed.load(Ordering::SeqCst) {
            self.cleanup_lease(&lease_id).await;
            return Err(ServiceError::new("cloud_content_disposed"));
        }
        let origin = match self.ensure_server().await {
            Ok(origin) => origin,
            Err(error) => {
                self.cleanup_lease(&lease_id).await;
                return Err(error);
            }
        };
        if self.inner.disposed.load(Ordering::SeqCst) {
            self.cleanup_lease(&lease_id).await;
            return Err(ServiceError::new("cloud_content_disposed"));
        }
        let encoded_entry = acquired
            .entry
            .split('/')
            .map(encode_uri_component)
            .collect::<Vec<_>>()
            .join("/");
        let url = format!("{origin}/{lease_id}/{encoded_entry}");
        Ok(CloudContentPrepareResult {
            lease_id,
            url,
            cache_hit: acquired.cache_hit,
        })
    }

    /// Releases a lease (idempotent).
    pub async fn release(&self, lease_id: &str) -> ServiceResult<()> {
        lock(&self.inner.leases).remove(lease_id);
        self.inner.cache.release(lease_id).await
    }

    /// Reads a published media asset as a verified data URL.
    pub async fn read_published_media(
        &self,
        asset: &MarketingAsset,
        kind: &str,
    ) -> ServiceResult<String> {
        if self.inner.disposed.load(Ordering::SeqCst) || self.inner.published_assets.is_none() {
            return Err(ServiceError::new("cloud_content_disabled"));
        }
        let assets = self
            .inner
            .published_assets
            .as_ref()
            .expect("published assets checked above");
        assets.read_media(asset, kind).await
    }

    /// Parses the `{ asset, kind }` request shape and delegates to
    /// [`Self::read_published_media`].
    pub async fn read_published_media_input(&self, input: &Json) -> ServiceResult<String> {
        if self.inner.disposed.load(Ordering::SeqCst) || self.inner.published_assets.is_none() {
            return Err(ServiceError::new("cloud_content_disabled"));
        }
        let object = input
            .as_object()
            .ok_or_else(|| ServiceError::new("input must be an object"))?;
        let asset_value = object
            .get("asset")
            .ok_or_else(|| ServiceError::new("asset is required"))?;
        let asset = MarketingAsset::from_json(asset_value)
            .map_err(|error| ServiceError::new(error.message))?;
        let kind = object
            .get("kind")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("kind must be a string"))?;
        self.read_published_media(&asset, kind).await
    }

    pub fn is_disposed(&self) -> bool {
        self.inner.disposed.load(Ordering::SeqCst)
    }

    /// Marks the service disposed, stops the resource server, releases all
    /// leases and removes the cache root if it was used.
    pub async fn dispose_all_and_wait(&self) {
        if self.inner.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let server = self.inner.server.lock().await.take();
        if let Some(server) = server {
            server.shutdown().await;
        }
        let lease_ids: Vec<String> = {
            let mut leases = lock(&self.inner.leases);
            leases.drain().collect()
        };
        for lease_id in lease_ids {
            let _ = self.inner.cache.release(&lease_id).await;
        }
        self.inner.cache.release_all_leases();
        if self.inner.used_cache.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&self.inner.cache_root);
        }
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

pub struct CloudContentChannel {
    service: Arc<CloudContentService>,
}

impl CloudContentChannel {
    pub fn new(service: Arc<CloudContentService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        CLOUD_CONTENT
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for CloudContentChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move {
            let args = args_from_value(&arg);
            match command {
                "prepare" => {
                    let input = required_arg(&args, 0, "input")?;
                    let input = value_to_json(input);
                    let object = input
                        .as_object()
                        .ok_or_else(|| Error::new("input must be an object"))?;
                    let bundle = object
                        .get("bundle")
                        .ok_or_else(|| Error::new("bundle is required"))?;
                    let result = self.service.prepare(bundle).await?;
                    Ok(json_to_value(serde_json::to_value(result)?))
                }
                "readPublishedMedia" => {
                    let input = required_arg(&args, 0, "input")?;
                    let input = value_to_json(input);
                    let data = self.service.read_published_media_input(&input).await?;
                    Ok(Value::String(data))
                }
                "release" => {
                    let input = required_arg(&args, 0, "input")?;
                    let input = value_to_json(input);
                    let object = input
                        .as_object()
                        .ok_or_else(|| Error::new("input must be an object"))?;
                    let lease_id = object
                        .get("leaseId")
                        .and_then(Json::as_str)
                        .ok_or_else(|| Error::new("leaseId must be a string"))?;
                    self.service.release(lease_id).await?;
                    Ok(Value::Undefined)
                }
                other => Err(method_not_found(other)),
            }
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub fn register_cloud_content_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<CloudContentService>,
) {
    server.register_channel(CLOUD_CONTENT, Arc::new(CloudContentChannel::new(service)));
}
