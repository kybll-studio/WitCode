//! Runtime endpoint resolution mirroring the upstream shared endpoint resolver.
//!
//! All origins honor the upstream environment variable overrides so tests and
//! self-hosted compatible endpoints can be injected without touching code.

use url::Url;
use witcode_storage::paths::WitcodeEnv;

pub const WITCODE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_WITCODE_ENDPOINT_ORIGIN: &str = "https://zcode.z.ai";
pub const DEFAULT_BIGMODEL_API_ORIGIN: &str = "https://bigmodel.cn";
pub const DEFAULT_ZAI_OAUTH_ORIGIN: &str = "https://chat.z.ai";
pub const DEFAULT_ZAI_BUSINESS_BASE_URL: &str = "https://api.z.ai";
pub const DEFAULT_ZAI_OAUTH_CLIENT_ID: &str = "client_P8X5CMWmlaRO9gyO-KSqtg";
// Callback scheme follows the brand migration to `witcode`; the login service
// must register `witcode://oauth/callback` as the desktop callback URI.
pub const DESKTOP_OAUTH_CALLBACK_URI: &str = "witcode://oauth/callback";

fn read_trimmed(env: &WitcodeEnv, key: &str) -> Option<String> {
    env.get_trimmed(key)
}

pub fn resolve_runtime_witcode_env_is_test(env: &WitcodeEnv) -> bool {
    env.get("WITCODE_ENV")
        .map(|value| value.trim().to_lowercase() == "test")
        .unwrap_or(false)
}

pub fn normalize_origin(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("WitCode endpoint origin is empty".to_owned());
    }
    let parsed = Url::parse(trimmed).map_err(|error| error.to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("WitCode endpoint origin must use http or https".to_owned()),
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        return Err("WitCode endpoint origin is invalid".to_owned());
    }
    Ok(origin)
}

fn scoped_value(env: &WitcodeEnv, test_key: &str, production_key: &str) -> Option<String> {
    if resolve_runtime_witcode_env_is_test(env) {
        read_trimmed(env, test_key)
    } else {
        read_trimmed(env, production_key)
    }
}

pub fn resolve_witcode_endpoint_origin(env: &WitcodeEnv) -> String {
    let scoped = scoped_value(env, "WITCODE_TEST_BASE_URL", "WITCODE_PRODUCTION_BASE_URL");
    let candidate = read_trimmed(env, "WITCODE_BASE_URL")
        .or_else(|| read_trimmed(env, "WITCODE_ENDPOINT_ORIGIN"))
        .or(scoped)
        .unwrap_or_else(|| DEFAULT_WITCODE_ENDPOINT_ORIGIN.to_owned());
    normalize_origin(&candidate).unwrap_or_else(|_| DEFAULT_WITCODE_ENDPOINT_ORIGIN.to_owned())
}

pub fn build_witcode_api_url(env: &WitcodeEnv, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!(
        "{}{}",
        resolve_witcode_endpoint_origin(env),
        normalized_path
    )
}

pub fn resolve_bigmodel_api_origin(env: &WitcodeEnv) -> String {
    let scoped = scoped_value(
        env,
        "BIGMODEL_TEST_API_BASE_URL",
        "BIGMODEL_PRODUCTION_API_BASE_URL",
    );
    let candidate = read_trimmed(env, "BIGMODEL_API_BASE_URL")
        .or(scoped)
        .unwrap_or_else(|| DEFAULT_BIGMODEL_API_ORIGIN.to_owned());
    normalize_origin(&candidate).unwrap_or_else(|_| DEFAULT_BIGMODEL_API_ORIGIN.to_owned())
}

pub fn build_bigmodel_api_url(env: &WitcodeEnv, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("{}{}", resolve_bigmodel_api_origin(env), normalized_path)
}

pub fn resolve_zai_oauth_origin(env: &WitcodeEnv) -> String {
    let scoped = scoped_value(env, "ZAI_TEST_OAUTH_ORIGIN", "ZAI_PRODUCTION_OAUTH_ORIGIN");
    let candidate = read_trimmed(env, "ZAI_OAUTH_ORIGIN")
        .or(scoped)
        .unwrap_or_else(|| DEFAULT_ZAI_OAUTH_ORIGIN.to_owned());
    normalize_origin(&candidate).unwrap_or_else(|_| DEFAULT_ZAI_OAUTH_ORIGIN.to_owned())
}

pub fn resolve_zai_business_base_url(env: &WitcodeEnv) -> String {
    let scoped = scoped_value(
        env,
        "ZAI_TEST_BUSINESS_BASE_URL",
        "ZAI_PRODUCTION_BUSINESS_BASE_URL",
    );
    let candidate = read_trimmed(env, "ZAI_BUSINESS_BASE_URL")
        .or(scoped)
        .unwrap_or_else(|| DEFAULT_ZAI_BUSINESS_BASE_URL.to_owned());
    normalize_origin(&candidate).unwrap_or_else(|_| DEFAULT_ZAI_BUSINESS_BASE_URL.to_owned())
}

pub fn resolve_zai_oauth_client_id(env: &WitcodeEnv) -> String {
    let scoped = scoped_value(
        env,
        "ZAI_TEST_OAUTH_CLIENT_ID",
        "ZAI_PRODUCTION_OAUTH_CLIENT_ID",
    );
    read_trimmed(env, "ZAI_OAUTH_CLIENT_ID")
        .or(scoped)
        .or_else(|| read_trimmed(env, "ZAI_OAUTH_APP_ID"))
        .unwrap_or_else(|| DEFAULT_ZAI_OAUTH_CLIENT_ID.to_owned())
}

pub fn build_runtime_zai_oauth_url(env: &WitcodeEnv, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("{}{}", resolve_zai_oauth_origin(env), normalized_path)
}

pub fn build_runtime_zai_business_url(env: &WitcodeEnv, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("{}{}", resolve_zai_business_base_url(env), normalized_path)
}

/// Builds the desktop redirect endpoint handed to the website login page
/// (`.../app/oauth/login?redirect=witcode%3A%2F%2Foauth%2Fcallback&app_version=...`).
pub fn build_desktop_oauth_redirect_uri(env: &WitcodeEnv) -> String {
    let origin = resolve_witcode_endpoint_origin(env);
    let mut url = Url::parse(&format!("{origin}/app/oauth/login"))
        .unwrap_or_else(|_| Url::parse("https://zcode.z.ai/app/oauth/login").expect("static url"));
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("redirect", DESKTOP_OAUTH_CALLBACK_URI);
        pairs.append_pair("app_version", WITCODE_VERSION);
    }
    url.to_string()
}

pub fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(
        host,
        Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]")
    )
}

/// Node-style platform-arch key (`win32-x64`, `darwin-arm64`, ...).
pub fn resolve_client_platform_key() -> String {
    let platform = if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "arm" => "arm",
        other => other,
    };
    format!("{platform}-{arch}")
}
