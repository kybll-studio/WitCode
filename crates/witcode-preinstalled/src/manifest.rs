use std::collections::HashSet;

use serde_json::Value;

use crate::contract::{
    is_valid_download_url, resolve_preinstalled_tools_release, validate_catalog,
    PreinstalledToolArch, PreinstalledToolCatalogEntry, PreinstalledToolConfiguration,
    PreinstalledToolManifest, PreinstalledToolPlatform, PreinstalledToolResource,
    PreinstalledToolsRelease,
};
use crate::error::PreinstalledError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCatalog {
    pub tools: Vec<PreinstalledToolConfiguration>,
    /// Present when download base URLs are invalid. Tools then have manifest: null and the
    /// installer must not delete installed tools.
    pub download_base_urls_error: Option<String>,
}

fn encode_uri_component(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        match *byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => encoded.push(*byte as char),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

pub fn join_download_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let encoded_path = path
        .split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/");
    format!("{base}/{encoded_path}")
}

fn valid_base_urls(base_urls: &[String]) -> Option<Vec<String>> {
    if base_urls.is_empty() || !base_urls.iter().all(|url| is_valid_download_url(url)) {
        return None;
    }
    Some(base_urls.to_vec())
}

/// Mirrors resolvePreinstalledToolsCatalog from the shared contract.
pub fn resolve_preinstalled_tools_catalog(
    catalog: &[PreinstalledToolCatalogEntry],
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
    download_base_urls: &[String],
) -> Result<ResolvedCatalog, PreinstalledError> {
    validate_catalog(catalog)?;
    let base_urls = valid_base_urls(download_base_urls);
    let download_base_urls_error = if base_urls.is_none() {
        Some("invalid download base urls".to_owned())
    } else {
        None
    };
    let tools = catalog
        .iter()
        .map(|tool| {
            let resource = tool.resources.iter().find(|resource| {
                resource
                    .platforms
                    .iter()
                    .any(|target| target.platform == platform && target.arch == arch)
            });
            let manifest = match (resource, base_urls.as_deref()) {
                (Some(resource), Some(base_urls)) => Some(build_manifest(resource, base_urls)),
                _ => None,
            };
            PreinstalledToolConfiguration {
                tool_id: tool.tool_id.clone(),
                display_name: tool.display_name.clone(),
                manifest,
            }
        })
        .collect();
    Ok(ResolvedCatalog {
        tools,
        download_base_urls_error,
    })
}

fn build_manifest(
    resource: &PreinstalledToolResource,
    base_urls: &[String],
) -> PreinstalledToolManifest {
    let mut seen: HashSet<String> = HashSet::new();
    let mut download_urls = Vec::new();
    for base_url in base_urls {
        let url = join_download_url(base_url, &resource.archive.path);
        if seen.insert(url.clone()) {
            download_urls.push(url);
        }
    }
    PreinstalledToolManifest::from_resource(resource, download_urls)
}

pub fn parse_catalog_json(
    value: &Value,
) -> Result<Vec<PreinstalledToolCatalogEntry>, PreinstalledError> {
    serde_json::from_value(value.clone())
        .map_err(|_| PreinstalledError::invalid_manifest("invalid catalog json"))
}

pub fn resolve_catalog_from_json(
    value: &Value,
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
    download_base_urls: &[String],
) -> Result<ResolvedCatalog, PreinstalledError> {
    let catalog = parse_catalog_json(value)?;
    resolve_preinstalled_tools_catalog(&catalog, platform, arch, download_base_urls)
}

/// Injectable manifest source for the installer runtime.
pub trait ManifestProvider: Send + Sync {
    /// Returns configured tools for the current platform, or None when the catalog is
    /// unavailable (catalog-based cleanup of installed tools is then skipped).
    fn load(&self) -> Result<Option<Vec<PreinstalledToolConfiguration>>, PreinstalledError>;
}

/// Provider backed by an already resolved configuration list (contract Initialize.tools shape).
#[derive(Debug, Clone)]
pub struct StaticManifestProvider {
    configurations: Option<Vec<PreinstalledToolConfiguration>>,
}

impl StaticManifestProvider {
    pub fn new(configurations: Option<Vec<PreinstalledToolConfiguration>>) -> Self {
        Self { configurations }
    }
}

impl ManifestProvider for StaticManifestProvider {
    fn load(&self) -> Result<Option<Vec<PreinstalledToolConfiguration>>, PreinstalledError> {
        Ok(self.configurations.clone())
    }
}

/// Provider backed by a built-in catalog, current platform/arch and configured download bases.
#[derive(Debug, Clone)]
pub struct CatalogManifestProvider {
    catalog: Vec<PreinstalledToolCatalogEntry>,
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
    download_base_urls: Vec<String>,
}

impl CatalogManifestProvider {
    pub fn new(
        catalog: Vec<PreinstalledToolCatalogEntry>,
        platform: PreinstalledToolPlatform,
        arch: PreinstalledToolArch,
        download_base_urls: Vec<String>,
    ) -> Result<Self, PreinstalledError> {
        validate_catalog(&catalog)?;
        Ok(Self {
            catalog,
            platform,
            arch,
            download_base_urls,
        })
    }
}

impl ManifestProvider for CatalogManifestProvider {
    fn load(&self) -> Result<Option<Vec<PreinstalledToolConfiguration>>, PreinstalledError> {
        let resolved = resolve_preinstalled_tools_catalog(
            &self.catalog,
            self.platform,
            self.arch,
            &self.download_base_urls,
        )?;
        Ok(Some(resolved.tools))
    }
}

/// Mirrors resolvePreinstalledToolsRelease re-exported for manifest consumers.
pub fn resolve_release(
    runtime_env: &str,
    product_flavor: PreinstalledToolsRelease,
) -> PreinstalledToolsRelease {
    resolve_preinstalled_tools_release(runtime_env, product_flavor)
}
