//! Node binary resolution and the extension host child environment.
//!
//! Mirrors the vendor supervisor rules (`extensionHostSupervisor.ts`):
//! environment allowlist only, `WITCODE_PROCESS_LABEL=extension-host`, and
//! network settings translated into proxy / no-proxy / extra CA variables.
//! The Node executable is resolved from an explicit override,
//! `WITCODE_NODE_BINARY`, the preinstalled tools `bin` directory
//! (`<data_root>/preinstalled-tools/<release>/bin`), or `PATH` — never from a
//! hard-coded path.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::errors::SupervisorError;
use witcode_shared::PreinstalledEnvironment;

/// Runtime override consumed by the preinstalled tools release resolution.
pub const WITCODE_RUNTIME_ENV: &str = "WITCODE_RUNTIME_ENV";
/// Optional data root (`<data_root>/preinstalled-tools/<release>/bin`) for preinstalled
/// tool binaries. Used when no explicit bin dir is configured.
pub const WITCODE_PREINSTALLED_TOOLS_DATA_ROOT_ENV: &str = "WITCODE_PREINSTALLED_TOOLS_DATA_ROOT";
/// Explicit preinstalled tools `bin` directory (overrides the data-root derivation).
pub const WITCODE_PREINSTALLED_TOOLS_BIN_DIR_ENV: &str = "WITCODE_PREINSTALLED_TOOLS_BIN_DIR";

/// Release directory names under `<data_root>/preinstalled-tools/<release>/bin`.
/// Mirrors `PreinstalledToolsRelease` in `witcode-preinstalled` and the shared TS helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreinstalledToolsRelease {
    Production,
    Preview,
    Development,
}

impl PreinstalledToolsRelease {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Preview => "preview",
            Self::Development => "development",
        }
    }
}

/// Mirrors `resolvePreinstalledToolsRelease`: `WITCODE_RUNTIME_ENV=development` overrides the
/// build/product flavor, which otherwise maps debug builds to `development` and release
/// builds to `production`.
pub fn resolve_preinstalled_tools_release(
    runtime_env: &str,
    product_flavor: PreinstalledToolsRelease,
) -> PreinstalledToolsRelease {
    if runtime_env == "development" {
        PreinstalledToolsRelease::Development
    } else {
        product_flavor
    }
}

/// Resolves the preinstalled tools release from the build profile and `WITCODE_RUNTIME_ENV`,
/// matching `src-tauri/src/platform/preinstalled.rs`.
pub fn current_preinstalled_tools_release() -> PreinstalledToolsRelease {
    let runtime_env = std::env::var(WITCODE_RUNTIME_ENV).unwrap_or_default();
    let product_flavor = if cfg!(debug_assertions) {
        PreinstalledToolsRelease::Development
    } else {
        PreinstalledToolsRelease::Production
    };
    resolve_preinstalled_tools_release(runtime_env.trim(), product_flavor)
}

/// `<data_root>/preinstalled-tools/<release>/bin`.
pub fn preinstalled_tools_bin_dir(data_root: &Path, release: PreinstalledToolsRelease) -> PathBuf {
    data_root
        .join("preinstalled-tools")
        .join(release.as_str())
        .join("bin")
}

/// Preinstalled tools bin directory configured for this process through
/// `WITCODE_PREINSTALLED_TOOLS_BIN_DIR` or
/// `WITCODE_PREINSTALLED_TOOLS_DATA_ROOT` + the resolved release.
pub fn preinstalled_bin_dir_from_env() -> Option<PathBuf> {
    if let Some(dir) = env_non_empty_os(WITCODE_PREINSTALLED_TOOLS_BIN_DIR_ENV) {
        return Some(PathBuf::from(dir));
    }
    let data_root = env_non_empty_os(WITCODE_PREINSTALLED_TOOLS_DATA_ROOT_ENV)?;
    Some(preinstalled_tools_bin_dir(
        Path::new(&data_root),
        current_preinstalled_tools_release(),
    ))
}

fn env_non_empty_os(key: &str) -> Option<OsString> {
    std::env::var_os(key).filter(|value| !value.is_empty())
}

/// Snapshot of the environment inputs that participate in Node resolution. Kept injectable so
/// tests can assert the search order without mutating process-global environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeSearchEnvironment {
    pub witcode_node_binary: Option<OsString>,
    pub preinstalled_bin_dir: Option<PathBuf>,
    pub path: Option<OsString>,
}

impl NodeSearchEnvironment {
    pub fn from_process() -> Self {
        Self {
            witcode_node_binary: env_non_empty_os("WITCODE_NODE_BINARY"),
            preinstalled_bin_dir: preinstalled_bin_dir_from_env(),
            path: std::env::var_os("PATH"),
        }
    }
}

/// Environment variables inherited by the extension host child.
pub const EXTENSION_HOST_ENV_ALLOWLIST: [&str; 13] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "SystemRoot",
    "windir",
    "APPDATA",
    "LOCALAPPDATA",
];

/// Proxy and certificate settings from the host's settings page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkSettings {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub node_extra_ca_certs: Option<PathBuf>,
}

/// Resolves the Node executable: explicit override, then `WITCODE_NODE_BINARY`,
/// then the preinstalled tools `bin` directory, then `PATH`.
pub fn resolve_node_binary(override_path: Option<&Path>) -> Result<PathBuf, SupervisorError> {
    resolve_node_binary_with_environment(override_path, &NodeSearchEnvironment::from_process())
}

/// Resolves the Node executable against an explicit environment snapshot. Search order:
/// explicit override, `WITCODE_NODE_BINARY`, preinstalled tools `bin` directory, then `PATH`.
pub fn resolve_node_binary_with_environment(
    override_path: Option<&Path>,
    environment: &NodeSearchEnvironment,
) -> Result<PathBuf, SupervisorError> {
    let configured = match override_path {
        Some(path) => Some(path.to_path_buf()),
        None => environment
            .witcode_node_binary
            .as_ref()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
    };
    if let Some(candidate) = configured {
        let text = candidate.to_string_lossy();
        if text.trim().is_empty() {
            return Err(SupervisorError::Spawn(
                "Node binary path is empty".to_owned(),
            ));
        }
        return locate_configured_with_path(&candidate, environment.path.as_deref()).ok_or_else(
            || {
                SupervisorError::Spawn(format!(
                    "Node binary not found: {} (from WITCODE_NODE_BINARY/config)",
                    candidate.display()
                ))
            },
        );
    }
    if let Some(found) = environment
        .preinstalled_bin_dir
        .as_deref()
        .and_then(|directory| locate_in_directory(directory, "node"))
    {
        return Ok(found);
    }
    locate_in_path_from(environment.path.as_deref(), "node").ok_or_else(|| {
        SupervisorError::Spawn(
            "Node executable not found in PATH; install Node.js or set WITCODE_NODE_BINARY"
                .to_owned(),
        )
    })
}

fn locate_configured_with_path(candidate: &Path, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let has_separator = candidate.components().count() > 1 || candidate.is_absolute();
    if has_separator {
        if candidate.is_file() {
            return Some(candidate.to_path_buf());
        }
        if cfg!(windows) && candidate.extension().is_none() {
            let with_exe = candidate.with_extension("exe");
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
        None
    } else {
        locate_in_path_from(path_var, &candidate.to_string_lossy())
    }
}

/// Searches the configured preinstalled tools `bin` directory (when present in the process
/// environment) and then `PATH` for an executable named `name`, honoring Windows executable
/// extensions.
pub fn locate_in_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path_var = std::env::var_os("PATH");
    let preinstalled = preinstalled_bin_dir_from_env();
    locate_preinstalled_or_path(preinstalled.as_deref(), path_var.as_deref(), name)
}

/// Searches `candidate_dirs` first and then `PATH` for an executable named `name`.
pub fn locate_in_path_with_candidates(name: &str, candidate_dirs: &[PathBuf]) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    for directory in candidate_dirs {
        if let Some(found) = locate_in_directory(directory, name) {
            return Some(found);
        }
    }
    let path_var = std::env::var_os("PATH");
    locate_in_path_from(path_var.as_deref(), name)
}

fn locate_preinstalled_or_path(
    preinstalled_bin_dir: Option<&Path>,
    path_var: Option<&OsStr>,
    name: &str,
) -> Option<PathBuf> {
    if let Some(found) = preinstalled_bin_dir.and_then(|dir| locate_in_directory(dir, name)) {
        return Some(found);
    }
    locate_in_path_from(path_var, name)
}

/// Searches one directory for an executable named `name`, honoring Windows executable
/// extensions (`.exe`, `.cmd`, `.bat`, `.com`).
pub fn locate_in_directory(directory: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || directory.as_os_str().is_empty() {
        return None;
    }
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    for extension in extensions {
        let candidate = directory.join(format!("{name}{extension}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn locate_in_path_from(path_var: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path_var = path_var?;
    for directory in std::env::split_paths(path_var) {
        if let Some(found) = locate_in_directory(&directory, name) {
            return Some(found);
        }
    }
    None
}

/// Builds the child environment (allowlist + label + network settings).
pub fn build_extension_host_env(network: &NetworkSettings) -> Vec<(String, OsString)> {
    build_extension_host_env_with_preinstalled(network, &PreinstalledEnvironment::default(), None)
        .unwrap_or_default()
}

/// Builds the child environment with an explicit preinstalled-tools snapshot.
pub fn build_extension_host_env_with_preinstalled(
    network: &NetworkSettings,
    preinstalled: &PreinstalledEnvironment,
    parent_path: Option<&OsStr>,
) -> Result<Vec<(String, OsString)>, SupervisorError> {
    let mut env: Vec<(String, OsString)> = Vec::new();
    for key in EXTENSION_HOST_ENV_ALLOWLIST {
        let value = if key.eq_ignore_ascii_case("PATH") {
            parent_path
                .map(ToOwned::to_owned)
                .or_else(|| std::env::var_os(key))
        } else {
            std::env::var_os(key)
        };
        if let Some(value) = value {
            env.push((key.to_owned(), value));
        }
    }
    for (key, value) in preinstalled
        .child_env_overrides_with_path(parent_path)
        .map_err(|error| {
            SupervisorError::Spawn(format!("invalid preinstalled tools environment: {error}"))
        })?
    {
        if let Some(existing) = env
            .iter_mut()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(&key))
        {
            existing.1 = value;
        } else {
            env.push((key, value));
        }
    }
    env.push((
        "WITCODE_PROCESS_LABEL".to_owned(),
        OsString::from("extension-host"),
    ));

    if let Some(proxy) = normalize_proxy_url(network.http_proxy.as_deref()) {
        push_dual_case(&mut env, "http_proxy", "HTTP_PROXY", &proxy);
    }
    if let Some(proxy) = normalize_proxy_url(network.https_proxy.as_deref()) {
        push_dual_case(&mut env, "https_proxy", "HTTPS_PROXY", &proxy);
    }
    if let Some(no_proxy) = normalize_plain_value(network.no_proxy.as_deref()) {
        push_dual_case(&mut env, "no_proxy", "NO_PROXY", &no_proxy);
    }
    if let Some(cert) = &network.node_extra_ca_certs {
        if !cert.as_os_str().is_empty() {
            env.push((
                "NODE_EXTRA_CA_CERTS".to_owned(),
                cert.as_os_str().to_os_string(),
            ));
        }
    }
    Ok(env)
}

fn push_dual_case(env: &mut Vec<(String, OsString)>, lower: &str, upper: &str, value: &str) {
    env.push((lower.to_owned(), OsString::from(value)));
    if !cfg!(windows) {
        env.push((upper.to_owned(), OsString::from(value)));
    }
}

fn normalize_plain_value(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

/// Bare `host:port` proxy values get an `http://` scheme, matching the vendor
/// supervisor translation.
pub fn normalize_proxy_url(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains("://") {
        Some(value.to_owned())
    } else {
        Some(format!("http://{value}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_normalization_matches_vendor() {
        assert_eq!(
            normalize_proxy_url(Some("127.0.0.1:7890")),
            Some("http://127.0.0.1:7890".to_owned())
        );
        assert_eq!(
            normalize_proxy_url(Some("  http://proxy.local:8080  ")),
            Some("http://proxy.local:8080".to_owned())
        );
        assert_eq!(normalize_proxy_url(Some("   ")), None);
        assert_eq!(normalize_proxy_url(None), None);
    }

    #[test]
    fn extension_env_injects_preinstalled_snapshot_only_when_available() {
        let network = NetworkSettings::default();
        let unavailable = PreinstalledEnvironment::new(Some(PathBuf::from("candidate-bin")), false);
        let env = build_extension_host_env_with_preinstalled(
            &network,
            &unavailable,
            Some(OsStr::new("original")),
        )
        .expect("env");
        assert!(env
            .iter()
            .all(|(key, _)| key != "WITCODE_PREINSTALLED_TOOLS_AVAILABLE"));
        let available = PreinstalledEnvironment::new(Some(PathBuf::from("candidate-bin")), true);
        let env = build_extension_host_env_with_preinstalled(
            &network,
            &available,
            Some(OsStr::new("original")),
        )
        .expect("env");
        assert!(env
            .iter()
            .any(|(key, value)| key == "WITCODE_PREINSTALLED_TOOLS_AVAILABLE" && value == "1"));
    }

    #[test]
    fn env_contains_allowlist_label_and_network_settings() {
        let network = NetworkSettings {
            http_proxy: Some("127.0.0.1:7890".into()),
            https_proxy: Some("https://proxy.local:8443".into()),
            no_proxy: Some("localhost,127.0.0.1".into()),
            node_extra_ca_certs: Some(PathBuf::from("/tmp/ca.pem")),
        };
        let env = build_extension_host_env(&network);
        let map: std::collections::HashMap<String, OsString> = env.into_iter().collect();
        assert_eq!(
            map.get("WITCODE_PROCESS_LABEL"),
            Some(&OsString::from("extension-host"))
        );
        assert_eq!(
            map.get("http_proxy"),
            Some(&OsString::from("http://127.0.0.1:7890"))
        );
        assert_eq!(
            map.get("https_proxy"),
            Some(&OsString::from("https://proxy.local:8443"))
        );
        assert_eq!(
            map.get("no_proxy"),
            Some(&OsString::from("localhost,127.0.0.1"))
        );
        assert_eq!(
            map.get("NODE_EXTRA_CA_CERTS"),
            Some(&OsString::from("/tmp/ca.pem"))
        );
        assert!(!map.contains_key("WITCODE_NODE_BINARY"));
        if !cfg!(windows) {
            assert_eq!(
                map.get("HTTP_PROXY"),
                Some(&OsString::from("http://127.0.0.1:7890"))
            );
        }
    }

    #[test]
    fn locate_in_path_finds_node_or_configured_path_validation() {
        // Either PATH has Node (normal test environment) or the lookup returns None.
        if let Some(found) = locate_in_path("node") {
            assert!(found.is_file());
            assert!(resolve_node_binary(Some(&found)).is_ok());
        }
        assert!(resolve_node_binary(Some(Path::new(""))).is_err());
        let missing = std::env::temp_dir().join("witcode-supervisor-no-such-node-binary");
        assert!(resolve_node_binary(Some(&missing)).is_err());
    }

    fn env_temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let directory = std::env::temp_dir().join(format!(
            "witcode-supervisor-env-{label}-{}-{}-{nanos}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("create env test dir");
        directory
    }

    fn node_file_name() -> &'static str {
        if cfg!(windows) {
            "node.exe"
        } else {
            "node"
        }
    }

    #[test]
    fn preinstalled_release_and_bin_dir_match_preinstalled_rules() {
        assert_eq!(PreinstalledToolsRelease::Production.as_str(), "production");
        assert_eq!(PreinstalledToolsRelease::Preview.as_str(), "preview");
        assert_eq!(
            PreinstalledToolsRelease::Development.as_str(),
            "development"
        );
        assert_eq!(
            resolve_preinstalled_tools_release("", PreinstalledToolsRelease::Development),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            resolve_preinstalled_tools_release("", PreinstalledToolsRelease::Production),
            PreinstalledToolsRelease::Production
        );
        assert_eq!(
            resolve_preinstalled_tools_release("development", PreinstalledToolsRelease::Production),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            resolve_preinstalled_tools_release("preview", PreinstalledToolsRelease::Preview),
            PreinstalledToolsRelease::Preview
        );
        assert_eq!(
            resolve_preinstalled_tools_release("production", PreinstalledToolsRelease::Development),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            preinstalled_tools_bin_dir(
                Path::new("data-root"),
                PreinstalledToolsRelease::Production
            ),
            Path::new("data-root")
                .join("preinstalled-tools")
                .join("production")
                .join("bin")
        );
        assert_eq!(
            preinstalled_tools_bin_dir(
                Path::new("data-root"),
                PreinstalledToolsRelease::Development
            ),
            Path::new("data-root")
                .join("preinstalled-tools")
                .join("development")
                .join("bin")
        );
    }

    #[test]
    fn node_binary_search_order_is_override_env_preinstalled_then_path() {
        let root = env_temp_dir("order");
        let explicit = root.join("explicit-node");
        let env_binary = root.join("env-node");
        let preinstalled_bin = root.join("preinstalled").join("bin");
        let path_bin = root.join("path-bin");
        let empty_bin = root.join("empty-bin");
        for directory in [&preinstalled_bin, &path_bin, &empty_bin] {
            std::fs::create_dir_all(directory).expect("create search dir");
        }
        std::fs::write(&explicit, b"explicit").expect("write explicit node");
        std::fs::write(&env_binary, b"env").expect("write env node");
        std::fs::write(preinstalled_bin.join(node_file_name()), b"preinstalled")
            .expect("write preinstalled node");
        std::fs::write(path_bin.join(node_file_name()), b"path").expect("write path node");
        let path_var = std::env::join_paths([path_bin.as_os_str()]).expect("join PATH");

        let full_environment = NodeSearchEnvironment {
            witcode_node_binary: Some(env_binary.clone().into_os_string()),
            preinstalled_bin_dir: Some(preinstalled_bin.clone()),
            path: Some(path_var.clone()),
        };
        assert_eq!(
            resolve_node_binary_with_environment(Some(&explicit), &full_environment)
                .expect("explicit override wins"),
            explicit
        );
        assert_eq!(
            resolve_node_binary_with_environment(None, &full_environment)
                .expect("WITCODE_NODE_BINARY wins over preinstalled dir"),
            env_binary
        );

        let preinstalled_environment = NodeSearchEnvironment {
            witcode_node_binary: None,
            ..full_environment.clone()
        };
        assert_eq!(
            resolve_node_binary_with_environment(None, &preinstalled_environment)
                .expect("preinstalled bin dir wins over PATH"),
            preinstalled_bin.join(node_file_name())
        );

        let empty_preinstalled_environment = NodeSearchEnvironment {
            preinstalled_bin_dir: Some(empty_bin),
            ..preinstalled_environment.clone()
        };
        assert_eq!(
            resolve_node_binary_with_environment(None, &empty_preinstalled_environment)
                .expect("PATH fallback"),
            path_bin.join(node_file_name())
        );

        let path_only_environment = NodeSearchEnvironment {
            preinstalled_bin_dir: None,
            ..empty_preinstalled_environment.clone()
        };
        assert_eq!(
            resolve_node_binary_with_environment(None, &path_only_environment)
                .expect("PATH lookup"),
            path_bin.join(node_file_name())
        );
        assert_eq!(
            locate_in_path_with_candidates("node", std::slice::from_ref(&preinstalled_bin))
                .expect("candidate dir lookup"),
            preinstalled_bin.join(node_file_name())
        );

        let whitespace = NodeSearchEnvironment {
            witcode_node_binary: Some(OsString::from("   ")),
            ..NodeSearchEnvironment::default()
        };
        let error = resolve_node_binary_with_environment(None, &whitespace)
            .expect_err("whitespace binary path must be rejected");
        assert!(matches!(error, SupervisorError::Spawn(_)));

        let empty_environment = NodeSearchEnvironment::default();
        let error = resolve_node_binary_with_environment(None, &empty_environment)
            .expect_err("no binary anywhere must fail");
        assert!(matches!(error, SupervisorError::Spawn(_)));

        let _ = std::fs::remove_dir_all(&root);
    }
}
