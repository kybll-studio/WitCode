//! Environment construction for stdio MCP child processes.
//!
//! WitCode v4.2.0 (`packages/shared/src/runtimeEnv.ts`, `adapters/src/mcp/network.ts`) sanitizes
//! the inherited environment by removing WitCode runtime/telemetry/credential variables and
//! package-manager proxy settings before overlaying the server's explicit `env` map.
//!
//! This crate keeps that sanitization as defense in depth and additionally defaults to an
//! inherited-environment allowlist (only essential OS/runtime variables are copied from the
//! parent process). Server-specific `env` entries are always passed through unchanged.

use std::collections::BTreeMap;

/// Keys removed from every inherited environment (case-insensitive), matching
/// `SANITIZED_RUNTIME_ENV_KEYS` in `packages/shared/src/runtimeEnv.ts`.
pub const SANITIZED_RUNTIME_ENV_KEYS: &[&str] = &[
    "NODE_ENV",
    "ELECTRON_RUN_AS_NODE",
    "NODE_NO_WARNINGS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "WITCODE_REMOTE_RUNTIME_NETWORK_AUTHORITY",
    "WITCODE_REMOTE_HTTP_PROXY",
    "WITCODE_REMOTE_NO_PROXY",
    "WITCODE_CUA_PERMISSION_BROKER_SOCKET",
    "WITCODE_CUA_PERMISSION_BROKER_TOKEN",
    "WITCODE_CUA_PERMISSION_BROKER_REFRESH_MARKER",
    "WITCODE_CUA_PLUGIN_AUTHORITY",
    "WITCODE_OFFICIAL_ENDPOINT",
    "WITCODE_OFFICIAL_ENDPOINT_TOKEN",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_SERVICE_NAME",
    "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_EXPORTER_OTLP_COMPRESSION",
    "WITCODE_MODEL_TELEMETRY_ENABLED",
    "WITCODE_TELEMETRY_DEVICE_MID",
    "WITCODE_TELEMETRY_USER_ID",
    "WITCODE_TELEMETRY_USER_ID_HASH",
    "WITCODE_TELEMETRY_USER_SUBJECT_ID",
    "WITCODE_TELEMETRY_IDENTITY_STATE",
    "WITCODE_TELEMETRY_RUNTIME_SURFACE",
    "WITCODE_TELEMETRY_RUNTIME_DISTRIBUTION",
];

/// Exact keys (uppercase) safe to inherit from the parent process under the default policy.
const ALLOWLIST_EXACT: &[&str] = &[
    // Cross-platform basics
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TMPDIR",
    "TMP",
    "TEMP",
    "TZ",
    // Windows essentials
    "PATHEXT",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "HOMESHARE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "COMMONPROGRAMFILES",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "NUMBER_OF_PROCESSORS",
    "USERNAME",
    "USERDOMAIN",
    "COMPUTERNAME",
    "PUBLIC",
    "ALLUSERSPROFILE",
    "LOGONSERVER",
    "SESSIONNAME",
    // Unix desktop/session essentials
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SSH_AUTH_SOCK",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Prefixes (uppercase) safe to inherit from the parent process under the default policy.
const ALLOWLIST_PREFIXES: &[&str] = &["LC_", "XDG_", "PROGRAMFILES(", "COMMONPROGRAMFILES("];

/// Policy for inheriting the parent process environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InheritedEnvPolicy {
    /// Only copy safe OS/runtime allowlisted variables (default; least privilege).
    #[default]
    Allowlist,
    /// Upstream WitCode behavior: inherit everything except the sanitized runtime/credential keys.
    SanitizedInherit,
    /// Inherit nothing; only server-specific `env` and network overlay are passed.
    None,
}

/// Unified network egress settings equivalent to upstream `NetworkEgressEnvPolicy`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkEnvPolicy {
    pub http_proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub ca_cert_file: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StdioEnvOptions {
    pub inherited_env_policy: InheritedEnvPolicy,
    pub extra_env_allowlist: Vec<String>,
    pub network: Option<NetworkEnvPolicy>,
}

pub fn current_host_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

pub fn is_sanitized_runtime_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if SANITIZED_RUNTIME_ENV_KEYS
        .iter()
        .any(|candidate| *candidate == upper)
    {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    for prefix in ["npm_config_", "yarn_", "pnpm_"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if matches!(
                rest,
                "http_proxy" | "https_proxy" | "proxy" | "all_proxy" | "no_proxy" | "cafile" | "ca"
            ) {
                return true;
            }
        }
    }
    false
}

fn is_allowlisted_inherited_key(key: &str, extra_allowlist: &[String]) -> bool {
    if is_sanitized_runtime_env_key(key) {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    if ALLOWLIST_EXACT.contains(&upper.as_str()) {
        return true;
    }
    if ALLOWLIST_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
    {
        return true;
    }
    extra_allowlist
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(key))
}

/// Apply the WitCode sanitization rule to a full environment map.
pub fn sanitize_runtime_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, _)| !is_sanitized_runtime_env_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn normalize_proxy_url(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

/// Build the final environment for a stdio MCP server.
///
/// Order: inherited host environment (filtered by policy) → network egress overlay →
/// explicit server `env` (wins over inherited/network values).
pub fn build_stdio_env(
    host_env: &BTreeMap<String, String>,
    server_env: &BTreeMap<String, String>,
    options: &StdioEnvOptions,
) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();

    match options.inherited_env_policy {
        InheritedEnvPolicy::Allowlist => {
            for (key, value) in host_env {
                if is_allowlisted_inherited_key(key, &options.extra_env_allowlist) {
                    insert_env_case_insensitive(&mut result, key, value);
                }
            }
        }
        InheritedEnvPolicy::SanitizedInherit => {
            for (key, value) in sanitize_runtime_env(host_env) {
                insert_env_case_insensitive(&mut result, &key, &value);
            }
        }
        InheritedEnvPolicy::None => {}
    }

    if let Some(network) = &options.network {
        if let Some(proxy) = &network.http_proxy {
            let normalized = normalize_proxy_url(proxy);
            for key in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                insert_env_case_insensitive(&mut result, key, &normalized);
            }
        }
        if let Some(no_proxy) = &network.no_proxy {
            for key in ["NO_PROXY", "no_proxy"] {
                insert_env_case_insensitive(&mut result, key, no_proxy.trim());
            }
        }
        if let Some(ca_file) = &network.ca_cert_file {
            for key in [
                "NODE_EXTRA_CA_CERTS",
                "SSL_CERT_FILE",
                "REQUESTS_CA_BUNDLE",
                "CURL_CA_BUNDLE",
                "GIT_SSL_CAINFO",
            ] {
                insert_env_case_insensitive(&mut result, key, ca_file.trim());
            }
        }
    }

    for (key, value) in server_env {
        insert_env_case_insensitive(&mut result, key, value);
    }

    result
}

fn insert_env_case_insensitive(env: &mut BTreeMap<String, String>, key: &str, value: &str) {
    #[cfg(windows)]
    {
        // Keep the first-seen key spelling (e.g. uppercase `HTTP_PROXY`) and replace its value.
        if let Some(existing) = env
            .keys()
            .find(|candidate| candidate.eq_ignore_ascii_case(key))
            .cloned()
        {
            env.insert(existing, value.to_string());
            return;
        }
    }
    env.insert(key.to_string(), value.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn allowlist_drops_secret_and_runtime_parent_variables() {
        let host = map(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/home/user"),
            ("LC_ALL", "C.UTF-8"),
            ("SECRET_PARENT_TOKEN", "leak"),
            ("WITCODE_OFFICIAL_ENDPOINT_TOKEN", "leak"),
            ("HTTP_PROXY", "http://proxy:8080"),
            ("npm_config_proxy", "http://proxy:8080"),
        ]);
        let server = map(&[
            ("MCP_TOKEN", "configured"),
            ("SECRET_PARENT_TOKEN", "explicit"),
        ]);
        let env = build_stdio_env(&host, &server, &StdioEnvOptions::default());
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/user"));
        assert_eq!(env.get("LC_ALL").map(String::as_str), Some("C.UTF-8"));
        assert_eq!(env.get("MCP_TOKEN").map(String::as_str), Some("configured"));
        // Explicit server env is trusted config and wins over the allowlist.
        assert_eq!(
            env.get("SECRET_PARENT_TOKEN").map(String::as_str),
            Some("explicit")
        );
        assert!(!env.contains_key("WITCODE_OFFICIAL_ENDPOINT_TOKEN"));
        assert!(!env.contains_key("HTTP_PROXY"));
        assert!(!env.contains_key("npm_config_proxy"));
    }

    #[test]
    fn sanitized_inherit_matches_upstream_denylist() {
        let host = map(&[
            ("PATH", "/usr/bin"),
            ("CUSTOM_API_KEY", "kept-by-upstream"),
            ("WITCODE_OFFICIAL_ENDPOINT_TOKEN", "drop"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "drop"),
            ("HTTP_PROXY", "drop"),
            ("pnpm_ca", "drop"),
        ]);
        let options = StdioEnvOptions {
            inherited_env_policy: InheritedEnvPolicy::SanitizedInherit,
            ..StdioEnvOptions::default()
        };
        let env = build_stdio_env(&host, &BTreeMap::new(), &options);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            env.get("CUSTOM_API_KEY").map(String::as_str),
            Some("kept-by-upstream")
        );
        for denied in [
            "WITCODE_OFFICIAL_ENDPOINT_TOKEN",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "HTTP_PROXY",
            "pnpm_ca",
        ] {
            assert!(!env.contains_key(denied), "{denied} must be sanitized");
        }
    }

    #[test]
    fn network_policy_injects_normalized_proxy_and_ca_variables() {
        let options = StdioEnvOptions {
            network: Some(NetworkEnvPolicy {
                http_proxy: Some("127.0.0.1:7890".to_string()),
                no_proxy: Some("localhost,127.0.0.1".to_string()),
                ca_cert_file: Some("/tmp/ca.pem".to_string()),
            }),
            ..StdioEnvOptions::default()
        };
        let env = build_stdio_env(&BTreeMap::new(), &BTreeMap::new(), &options);
        assert_eq!(
            env.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            env.get("ALL_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            env.get("NO_PROXY").map(String::as_str),
            Some("localhost,127.0.0.1")
        );
        assert_eq!(
            env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
            Some("/tmp/ca.pem")
        );
    }
}
