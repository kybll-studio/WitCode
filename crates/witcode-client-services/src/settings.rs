//! Read-only view over the persisted app settings needed by the client
//! services (endpoint override and account provider connection selections).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value as Json;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths, DATA_ROOT_DIR_NAME};

pub const DEFAULT_WITCODE_ENDPOINT_ORIGIN: &str = "https://zcode.z.ai";
pub const DEFAULT_BIGMODEL_API_ORIGIN: &str = "https://bigmodel.cn";
pub const DEFAULT_ZAI_BUSINESS_BASE_URL: &str = "https://api.z.ai";
pub const WITCODE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const WITCODE_COMMIT: &str = "unknown";
pub const WITCODE_BUILD_TIME: &str = "unknown";

#[derive(Debug, Clone, Default)]
pub struct ConnectionSelection {
    pub kind: String,
    pub product_id: Option<String>,
    pub organization_id: Option<String>,
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SettingsSnapshot {
    pub provider_family_domain: Option<String>,
    pub selections: BTreeMap<String, ConnectionSelection>,
    pub witcode_endpoint_origin: Option<String>,
    pub raw: Json,
}

fn parse_selection(value: &Json) -> Option<ConnectionSelection> {
    let object = value.as_object()?;
    let kind = object.get("kind")?.as_str()?.trim();
    if kind.is_empty() {
        return None;
    }
    fn non_empty(object: &serde_json::Map<String, Json>, key: &str) -> Option<String> {
        object
            .get(key)
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    }
    let selection = ConnectionSelection {
        kind: kind.to_owned(),
        product_id: non_empty(object, "productId"),
        organization_id: non_empty(object, "organizationId"),
        project_id: non_empty(object, "projectId"),
    };
    match kind {
        "start-plan" | "individual-coding-plan" => Some(selection),
        "team-coding-plan" => {
            if selection.product_id.is_some()
                && selection.organization_id.is_some()
                && selection.project_id.is_some()
            {
                Some(selection)
            } else {
                None
            }
        }
        _ => None,
    }
}

impl SettingsSnapshot {
    pub fn from_json(raw: Json) -> Self {
        let provider_family_domain = raw
            .get("providerFamilyDomain")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| *value == "zai" || *value == "bigmodel")
            .map(ToOwned::to_owned);
        let witcode_endpoint_origin = raw
            .get("witcodeEndpointOrigin")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let mut selections = BTreeMap::new();
        if let Some(map) = raw
            .get("providerFamilyConnectionSelections")
            .and_then(Json::as_object)
        {
            for family in ["zai", "bigmodel"] {
                if let Some(value) = map.get(family) {
                    if let Some(selection) = parse_selection(value) {
                        selections.insert(family.to_owned(), selection);
                    }
                }
            }
        }
        Self {
            provider_family_domain,
            selections,
            witcode_endpoint_origin,
            raw,
        }
    }

    pub fn selection(&self, family: &str) -> Option<&ConnectionSelection> {
        self.selections.get(family)
    }
}

/// Loads the settings JSON from the active app config dir, resolving the
/// bootstrap pointer when it carries only a `dataBaseDir` relocation.
pub fn load_settings_snapshot(paths: &WitcodePaths) -> SettingsSnapshot {
    let candidates = [paths.setting_file(), paths.bootstrap_setting_file()];
    for path in candidates {
        if let Some(raw) = read_json_file(&path) {
            let has_settings_fields = raw.get("providerFamilyDomain").is_some()
                || raw.get("providerFamilyConnectionSelections").is_some()
                || raw.get("witcodeEndpointOrigin").is_some()
                || raw.get("model").is_some();
            if !has_settings_fields {
                if let Some(base) = raw
                    .get("dataBaseDir")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    let relocated = Path::new(base)
                        .join(DATA_ROOT_DIR_NAME)
                        .join("v2")
                        .join("setting.json");
                    if let Some(relocated_raw) = read_json_file(&relocated) {
                        return SettingsSnapshot::from_json(relocated_raw);
                    }
                }
            }
            return SettingsSnapshot::from_json(raw);
        }
    }
    SettingsSnapshot::default()
}

fn read_json_file(path: &Path) -> Option<Json> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn resolve_witcode_env(env: &WitcodeEnv) -> &'static str {
    match env.get_trimmed("WITCODE_ENV") {
        Some(value) if value.eq_ignore_ascii_case("test") => "test",
        _ => "production",
    }
}

fn normalize_origin(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        None
    } else {
        Some(origin)
    }
}

fn pick_origin(raw: Option<String>) -> Option<String> {
    raw.and_then(|value| normalize_origin(&value))
}

/// `resolveRuntimeWitCodeEndpointOrigin(env, { overrideOrigin })`.
pub fn resolve_runtime_witcode_endpoint_origin(
    env: &WitcodeEnv,
    override_origin: Option<&str>,
) -> String {
    let witcode_env = resolve_witcode_env(env);
    let scoped = if witcode_env == "production" {
        env.get_trimmed("WITCODE_PRODUCTION_BASE_URL")
    } else {
        env.get_trimmed("WITCODE_TEST_BASE_URL")
    };
    let env_base = env
        .get_trimmed("WITCODE_BASE_URL")
        .or_else(|| env.get_trimmed("WITCODE_ENDPOINT_ORIGIN"))
        .or(scoped);
    resolve_witcode_endpoint_origin(witcode_env, env_base, override_origin)
}

pub fn resolve_witcode_endpoint_origin(
    witcode_env: &str,
    env_base_origin: Option<String>,
    override_origin: Option<&str>,
) -> String {
    let env_base = pick_origin(env_base_origin);
    if witcode_env == "production" {
        return env_base.unwrap_or_else(|| DEFAULT_WITCODE_ENDPOINT_ORIGIN.to_owned());
    }
    if let Some(origin) = pick_origin(override_origin.map(ToOwned::to_owned)) {
        return origin;
    }
    env_base.unwrap_or_else(|| DEFAULT_WITCODE_ENDPOINT_ORIGIN.to_owned())
}

pub fn resolve_runtime_witcode_api_url(
    env: &WitcodeEnv,
    override_origin: Option<&str>,
    path: &str,
) -> String {
    let origin = resolve_runtime_witcode_endpoint_origin(env, override_origin);
    let normalized = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("{origin}{normalized}")
}

pub fn resolve_runtime_bigmodel_api_origin(env: &WitcodeEnv) -> String {
    let witcode_env = resolve_witcode_env(env);
    let scoped = if witcode_env == "production" {
        env.get_trimmed("BIGMODEL_PRODUCTION_API_BASE_URL")
    } else {
        env.get_trimmed("BIGMODEL_TEST_API_BASE_URL")
    };
    pick_origin(env.get_trimmed("BIGMODEL_API_BASE_URL").or(scoped))
        .unwrap_or_else(|| DEFAULT_BIGMODEL_API_ORIGIN.to_owned())
}

pub fn resolve_runtime_zai_business_base_url(env: &WitcodeEnv) -> String {
    let witcode_env = resolve_witcode_env(env);
    let scoped = if witcode_env == "production" {
        env.get_trimmed("ZAI_PRODUCTION_BUSINESS_BASE_URL")
    } else {
        env.get_trimmed("ZAI_TEST_BUSINESS_BASE_URL")
    };
    pick_origin(env.get_trimmed("ZAI_BUSINESS_BASE_URL").or(scoped))
        .unwrap_or_else(|| DEFAULT_ZAI_BUSINESS_BASE_URL.to_owned())
}

pub fn build_bigmodel_api_url(env: &WitcodeEnv, path: &str) -> String {
    let origin = resolve_runtime_bigmodel_api_origin(env);
    format!("{origin}{}", normalize_path(path))
}

pub fn build_runtime_zai_business_url(env: &WitcodeEnv, path: &str) -> String {
    let origin = resolve_runtime_zai_business_base_url(env);
    format!("{origin}{}", normalize_path(path))
}

fn normalize_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    }
}

pub fn resolve_client_config_platform(os_platform: &str, os_arch: &str) -> Option<String> {
    if os_platform.trim().is_empty() {
        return None;
    }
    let target = match os_platform {
        "darwin" => "darwin",
        "linux" => "linux",
        "win32" => "windows",
        other => other,
    };
    let arch = match os_arch {
        "x64" => "x86_64",
        "arm64" => "aarch64",
        other => other,
    };
    Some(format!("{target}-{arch}"))
}

/// Result of resolving the feedback service's base URL.
pub fn resolve_feedback_api_base_url(
    explicit: Option<&str>,
    env: &WitcodeEnv,
    settings: &SettingsSnapshot,
) -> String {
    if let Some(value) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
        return value.to_owned();
    }
    if let Some(value) = env
        .get_trimmed("WITCODE_FEEDBACK_API_BASE")
        .filter(|value| !value.is_empty())
    {
        return value;
    }
    let override_origin = if resolve_witcode_env(env) == "test" {
        settings.witcode_endpoint_origin.as_deref()
    } else {
        None
    };
    resolve_runtime_witcode_api_url(env, override_origin, "/api/v1")
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
