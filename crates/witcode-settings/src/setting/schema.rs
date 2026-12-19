//! Port of the upstream `AppSettings` schema (`validationAppSettings.ts`),
//! migrations, patch normalization (`normalizeSettingsPatch.ts`) and legacy
//! account connection migration (`legacyAccountConnectionSettings.ts`).
//!
//! Upstream uses Zod with preprocess migrations; this module keeps the same field
//! set, defaults, normalization and validation rules using `serde_json` values.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Number, Value};
use url::Url;

use crate::setting::error::SchemaError;

pub const SUPPORTED_LOCALES: [&str; 10] = [
    "zh-CN", "en-US", "ja-JP", "ko-KR", "es-ES", "pt-BR", "ru-RU", "id-ID", "hi-IN", "tr-TR",
];

pub const APP_SETTINGS_OCCUPATIONS: [&str; 14] = [
    "office",
    "developer",
    "independent",
    "infrastructure",
    "product",
    "design",
    "student",
    "creator",
    "operations",
    "marketing",
    "finance",
    "accounting",
    "legal",
    "other",
];

pub const WITCODE_ENABLED_AGENT_PROVIDERS: [&str; 1] = ["glm"];
pub const LEGACY_AGENT_CLI_PROVIDERS: [&str; 5] = ["claude", "opencode", "gemini", "codex", "glm"];
pub const TOOL_SEARCH_MODES: [&str; 3] = ["auto", "local", "off"];
pub const DYNAMIC_WORKFLOW_MODES: [&str; 3] = ["disabled", "onDemand", "alwaysOn"];
pub const WITCODE_INTERACTION_BEHAVIORS: [&str; 2] = ["queue", "guide"];
pub const BROWSER_USE_DEFAULT_BROWSERS: [&str; 3] = ["iab", "chrome", "edge"];
pub const REMOTE_ASSET_INSTALL_MODES: [&str; 2] = ["local-download-upload", "remote-download"];
pub const REMOTE_RESOURCE_PACKAGE_IDS: [&str; 7] = [
    "server-bundle",
    "node-runtime",
    "node-pty",
    "glm",
    "bfs",
    "ripgrep",
    "ugrep",
];
pub const BROWSER_VIEWPORT_ZOOMS: [&str; 7] = ["fit", "50", "75", "100", "125", "150", "200"];
pub const WSL_USER_MAX_LENGTH: usize = 64;
pub const WEB_SEARCH_AGGREGATE_PROXY_MODES: [&str; 3] = ["auto", "off", "manual"];
pub const WEB_SEARCH_AGGREGATE_ENGINE_IDS: [&str; 8] = [
    "baidu", "bing", "so", "sogou", "github", "google", "yahoo", "ddg",
];
pub const WEB_SEARCH_AGGREGATE_DEFAULT_ENGINES: [&str; 5] =
    ["baidu", "bing", "so", "sogou", "github"];
pub const WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS: i64 = 15_000;
pub const WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS: i64 = 1_000;
pub const WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS: i64 = 60_000;

pub const SETTINGS_KEYS: [&str; 78] = [
    "recentProjects",
    "locale",
    "shortcutBindings",
    "localePreference",
    "terminalInheritSystemProfile",
    "terminalFontFamily",
    "integratedTerminalShell",
    "httpProxy",
    "httpProxyNoProxy",
    "httpProxyCaCertPath",
    "webSearchEndpoint",
    "webSearchAggregateEnabled",
    "webSearchAggregateTimeoutMs",
    "webSearchAggregateProxyMode",
    "webSearchAggregateProxyUrl",
    "webSearchAggregateEngines",
    "preinstalledToolsAutoInstall",
    "preinstalledToolsAgentDisabled",
    "embeddedBrowserAllowInsecureCertificates",
    "fileTreeHtmlClickOpensBrowser",
    "browserUseDefaultBrowser",
    "embeddedBrowserViewportPreference",
    "computerUseComposerEntryHidden",
    "taskAutoArchiveEnabled",
    "taskAutoArchiveResetVersion",
    "taskAutoArchiveOlderThanDays",
    "closeToTrayOnWindows",
    "closeToTrayOnWindowsMigrationInitialized",
    "closeToTrayLinuxMigrationInitialized",
    "keepAwakeWhileRunning",
    "mobilePushEnabled",
    "desktopZoomLevel",
    "desktopWindowSize",
    "desktopChromiumHardwareAccelerationEnabled",
    "messageStreamShowReasoning",
    "messageStreamShowReasoningMigrationInitialized",
    "messageStreamShowTodos",
    "witcodeInteractionBehavior",
    "askUserQuestionAutoResolutionEnabled",
    "pluginAutoRecommendationEnabled",
    "modelIoFullRetentionEnabled",
    "dynamicWorkflowMode",
    "enabledBuiltinAgentCliProviders",
    "startPlanRecommendationDismissed",
    "providerFamilyConnectionSelections",
    "providerFamilyDomain",
    "providerFamilyDomainUpdatedAt",
    "providerFamilyDomainMigrated",
    "nativeSearchEnhancementsEnabled",
    "toolSearchMode",
    "totalTokensReminderEnabled",
    "agentAlwaysBackgroundEnabled",
    "onboardingOccupation",
    "proactiveSuggestionsEnabled",
    "memoryEnabled",
    "replyLanguage",
    "lastWorkspaceSession",
    "lastActiveWorkspace",
    "remoteConversationWorkspaceBySourceServerId",
    "sourceServers",
    "connectionProfiles",
    "sourceServerWorkspaceHistory",
    "remoteStartupAutoReconnectEnabled",
    "sourceServerDirectoryMigrationVersion",
    "remoteBoundaryOnboardingVersion",
    "remoteBoundaryIntroAcknowledgedVersion",
    "lastActiveTabIndex",
    "lastActiveTaskByWorkspace",
    "dataBaseDir",
    "pendingPostUpdateReleaseNotes",
    "receivePreviewUpdates",
    "autoDownloadAndInstallUpdates",
    "skippedElectronUpdateVersions",
    "settingsSyncFirstRunPromptHandled",
    "webRemoteControlRelayV2Device",
    "webRemoteControlExternalRelayDevice",
    "webRemoteControlLastEnabledContext",
    "witcodeEndpointOrigin",
];

/// `AppSettings` in memory, represented as the parsed settings object.
pub type AppSettings = Map<String, Value>;

/// Validated patch entries. `None` means the upstream normalized patch produced
/// `undefined` for the key (property removal on spread), as opposed to `Some(Null)`
/// for fields that legitimately accept `null`.
pub type PatchFields = BTreeMap<String, Option<Value>>;

/// Validation mode: full settings schema vs. `appSettingsPatchSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaMode {
    Full,
    Patch,
}

#[derive(Debug, Clone, PartialEq)]
enum FieldOutcome {
    Set(Value),
    Omit,
}

pub fn is_locale(value: &str) -> bool {
    SUPPORTED_LOCALES.contains(&value)
}

pub fn is_locale_preference(value: &str) -> bool {
    value == "system" || is_locale(value)
}

pub fn to_zh_or_en_locale(locale: &str) -> &'static str {
    if locale == "zh-CN" {
        "zh-CN"
    } else {
        "en-US"
    }
}

pub fn to_legacy_locale_preference(preference: &str) -> &'static str {
    if preference == "system" {
        "system"
    } else {
        to_zh_or_en_locale(preference)
    }
}

pub fn is_settings_key(key: &str) -> bool {
    SETTINGS_KEYS.contains(&key)
}

pub fn is_patch_key(key: &str) -> bool {
    is_settings_key(key) && key != "taskAutoArchiveResetVersion"
}

fn bool_field(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    match value {
        Value::Bool(inner) => Ok(Value::Bool(*inner)),
        _ => Err(SchemaError::new(format!("{ctx}: expected boolean"))),
    }
}

fn expect_string<'a>(value: &'a Value, ctx: &str) -> Result<&'a str, SchemaError> {
    value
        .as_str()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected string")))
}

fn nonempty_trimmed(value: &Value, ctx: &str) -> Result<String, SchemaError> {
    let text = expect_string(value, ctx)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Err(SchemaError::new(format!(
            "{ctx}: expected non-empty string"
        )))
    } else {
        Ok(trimmed.to_string())
    }
}

fn nonempty_raw(value: &Value, ctx: &str) -> Result<String, SchemaError> {
    let text = expect_string(value, ctx)?;
    if text.is_empty() {
        Err(SchemaError::new(format!(
            "{ctx}: expected non-empty string"
        )))
    } else {
        Ok(text.to_string())
    }
}

fn int_value(value: &Value, ctx: &str) -> Result<i64, SchemaError> {
    crate::wire::json_integer(value)
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected integer")))
}

fn int_in_range(
    value: &Value,
    ctx: &str,
    min: Option<i64>,
    max: Option<i64>,
) -> Result<Value, SchemaError> {
    let integer = int_value(value, ctx)?;
    if let Some(min) = min {
        if integer < min {
            return Err(SchemaError::new(format!(
                "{ctx}: expected integer >= {min}"
            )));
        }
    }
    if let Some(max) = max {
        if integer > max {
            return Err(SchemaError::new(format!(
                "{ctx}: expected integer <= {max}"
            )));
        }
    }
    Ok(Value::Number(Number::from(integer)))
}

fn enum_field(value: &Value, ctx: &str, allowed: &[&str]) -> Result<Value, SchemaError> {
    let text = expect_string(value, ctx)?;
    if allowed.contains(&text) {
        Ok(Value::String(text.to_string()))
    } else {
        Err(SchemaError::new(format!(
            "{ctx}: invalid enum value '{text}'"
        )))
    }
}

fn string_array_field(
    value: &Value,
    ctx: &str,
    require_nonempty: bool,
) -> Result<Value, SchemaError> {
    let items = value
        .as_array()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = expect_string(item, ctx)?;
        if require_nonempty && text.is_empty() {
            return Err(SchemaError::new(format!(
                "{ctx}: expected non-empty string element"
            )));
        }
        out.push(Value::String(text.to_string()));
    }
    Ok(Value::Array(out))
}

fn validate_wsl_user(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let text = expect_string(value, ctx)?;
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > WSL_USER_MAX_LENGTH {
        return Err(SchemaError::new(format!(
            "{ctx}: WSL user exceeds {WSL_USER_MAX_LENGTH} characters"
        )));
    }
    if !trimmed.is_empty() {
        let valid = trimmed.encode_utf16().count() > 0
            && !trimmed
                .chars()
                .any(|c| (c as u32) < 32 || (c as u32) == 127)
            && !trimmed.contains(':')
            && !trimmed.contains('/')
            && !trimmed.contains('\\');
        if !valid {
            return Err(SchemaError::new(format!("{ctx}: Invalid WSL user")));
        }
    }
    Ok(Value::String(trimmed.to_string()))
}

fn uuid_string(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let text = expect_string(value, ctx)?;
    if uuid::Uuid::parse_str(text).is_err() {
        return Err(SchemaError::new(format!("{ctx}: invalid uuid")));
    }
    Ok(Value::String(text.to_string()))
}

fn url_string(value: &Value, ctx: &str) -> Result<String, SchemaError> {
    let text = expect_string(value, ctx)?;
    Url::parse(text).map_err(|_| SchemaError::new(format!("{ctx}: invalid url")))?;
    Ok(text.to_string())
}

const WEB_SEARCH_ENDPOINT_MAX_CHARS: usize = 2048;

/// Validates the optional `WebSearch` HTTP endpoint override.
///
/// Empty strings are removed by `normalize_settings_patch` before validation
/// (absence means "not configured" and keeps `WebSearch` fail-closed). The
/// stored value is a trimmed absolute http/https URL without credentials.
fn validate_web_search_endpoint(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let text = expect_string(value, ctx)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(SchemaError::new(format!(
            "{ctx}: expected non-empty string"
        )));
    }
    if trimmed.chars().count() > WEB_SEARCH_ENDPOINT_MAX_CHARS {
        return Err(SchemaError::new(format!(
            "{ctx}: URL exceeds {WEB_SEARCH_ENDPOINT_MAX_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(SchemaError::new(format!(
            "{ctx}: URL must not contain control characters"
        )));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|error| SchemaError::new(format!("{ctx}: invalid URL: {error}")))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(SchemaError::new(format!(
            "{ctx}: URL must use http or https"
        )));
    }
    if parsed.host_str().map(str::is_empty).unwrap_or(true) {
        return Err(SchemaError::new(format!("{ctx}: URL must include a host")));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SchemaError::new(format!(
            "{ctx}: URL must not include credentials"
        )));
    }
    Ok(Value::String(trimmed.to_string()))
}

/// `webSearchAggregateTimeoutMs`: out-of-range/malformed values fall back to
/// the 15s default instead of failing the whole settings object.
fn validate_web_search_aggregate_timeout(value: &Value, _ctx: &str) -> Result<Value, SchemaError> {
    let timeout = crate::wire::json_integer(value)
        .filter(|value| {
            (WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS..=WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS)
                .contains(value)
        })
        .unwrap_or(WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS);
    Ok(Value::Number(Number::from(timeout)))
}

/// `webSearchAggregateEngines`: only known canonical ids survive (deduped,
/// order preserved). An empty array/object or an array with no valid id falls
/// back to the default mainland engines + GitHub.
fn validate_web_search_aggregate_engines(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let items = value
        .as_array()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
    let mut engines: Vec<String> = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        if WEB_SEARCH_AGGREGATE_ENGINE_IDS.contains(&text) && !engines.iter().any(|id| id == text) {
            engines.push(text.to_string());
        }
    }
    if engines.is_empty() {
        engines = WEB_SEARCH_AGGREGATE_DEFAULT_ENGINES
            .iter()
            .map(|id| (*id).to_string())
            .collect();
    }
    Ok(Value::Array(
        engines.into_iter().map(Value::String).collect(),
    ))
}

fn normalize_endpoint_origin_value(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

fn validate_integrated_terminal_shell(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let mode = object
        .get("mode")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.mode: expected value")))?;
    match expect_string(mode, &format!("{ctx}.mode"))? {
        "auto" => Ok(json!({ "mode": "auto" })),
        "shell" => {
            let dialect = object
                .get("dialect")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.dialect: expected value")))?;
            let dialect = enum_field(dialect, &format!("{ctx}.dialect"), &["cmd", "git-bash"])?;
            let id = object
                .get("id")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.id: expected value")))?;
            let label = object
                .get("label")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.label: expected value")))?;
            let path = object
                .get("path")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.path: expected value")))?;
            let mut out = Map::new();
            out.insert("mode".to_string(), Value::String("shell".to_string()));
            out.insert("dialect".to_string(), dialect);
            out.insert(
                "id".to_string(),
                Value::String(nonempty_trimmed(id, &format!("{ctx}.id"))?),
            );
            out.insert(
                "label".to_string(),
                Value::String(nonempty_trimmed(label, &format!("{ctx}.label"))?),
            );
            out.insert(
                "path".to_string(),
                Value::String(nonempty_trimmed(path, &format!("{ctx}.path"))?),
            );
            Ok(Value::Object(out))
        }
        _ => Err(SchemaError::new(format!(
            "{ctx}.mode: expected auto or shell"
        ))),
    }
}

fn validate_desktop_window_size(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let width = object
        .get("width")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.width: expected value")))?;
    let height = object
        .get("height")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.height: expected value")))?;
    let maximized = object
        .get("maximized")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.maximized: expected value")))?;
    let mut out = Map::new();
    out.insert(
        "width".to_string(),
        int_in_range(width, &format!("{ctx}.width"), Some(480), None)?,
    );
    out.insert(
        "height".to_string(),
        int_in_range(height, &format!("{ctx}.height"), Some(640), None)?,
    );
    out.insert(
        "maximized".to_string(),
        bool_field(maximized, &format!("{ctx}.maximized"))?,
    );
    Ok(Value::Object(out))
}

fn validate_viewport_preference(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "mode" | "viewport" | "zoom"))
    {
        return Err(SchemaError::new(format!("{ctx}: unexpected key")));
    }
    let mode = object
        .get("mode")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.mode: expected value")))?;
    let mode = enum_field(mode, &format!("{ctx}.mode"), &["normal", "responsive"])?;
    let viewport = object
        .get("viewport")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.viewport: expected value")))?;
    let viewport_obj = viewport
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}.viewport: expected object")))?;
    if viewport_obj
        .keys()
        .any(|key| key != "width" && key != "height")
    {
        return Err(SchemaError::new(format!("{ctx}.viewport: unexpected key")));
    }
    let width = viewport_obj
        .get("width")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.viewport.width: expected value")))?;
    let height = viewport_obj
        .get("height")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.viewport.height: expected value")))?;
    let width = int_in_range(
        width,
        &format!("{ctx}.viewport.width"),
        Some(320),
        Some(3840),
    )?;
    let height = int_in_range(
        height,
        &format!("{ctx}.viewport.height"),
        Some(320),
        Some(2160),
    )?;
    let zoom = object
        .get("zoom")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.zoom: expected value")))?;
    let zoom = enum_field(zoom, &format!("{ctx}.zoom"), &BROWSER_VIEWPORT_ZOOMS)?;
    let mut viewport_out = Map::new();
    viewport_out.insert("width".to_string(), width);
    viewport_out.insert("height".to_string(), height);
    let mut out = Map::new();
    out.insert("mode".to_string(), mode);
    out.insert("viewport".to_string(), Value::Object(viewport_out));
    out.insert("zoom".to_string(), zoom);
    Ok(Value::Object(out))
}

fn validate_provider_family_connection_selection(
    value: &Value,
    ctx: &str,
) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let kind = object
        .get("kind")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.kind: expected value")))?;
    match expect_string(kind, &format!("{ctx}.kind"))? {
        "start-plan" | "individual-coding-plan" => {
            if object.len() != 1 {
                return Err(SchemaError::new(format!(
                    "{ctx}: unexpected key for {kind:?}"
                )));
            }
            Ok(json!({ "kind": kind }))
        }
        "team-coding-plan" => {
            for key in object.keys() {
                if !matches!(
                    key.as_str(),
                    "kind" | "productId" | "organizationId" | "projectId"
                ) {
                    return Err(SchemaError::new(format!("{ctx}: unexpected key {key}")));
                }
            }
            let product_id = object
                .get("productId")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.productId: expected value")))?;
            let organization_id = object
                .get("organizationId")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.organizationId: expected value")))?;
            let project_id = object
                .get("projectId")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.projectId: expected value")))?;
            Ok(json!({
                "kind": "team-coding-plan",
                "productId": nonempty_trimmed(product_id, &format!("{ctx}.productId"))?,
                "organizationId": nonempty_trimmed(organization_id, &format!("{ctx}.organizationId"))?,
                "projectId": nonempty_trimmed(project_id, &format!("{ctx}.projectId"))?,
            }))
        }
        other => Err(SchemaError::new(format!(
            "{ctx}.kind: invalid value '{other}'"
        ))),
    }
}

fn validate_connection_selection_settings(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let mut out = Map::new();
    for family in ["zai", "bigmodel"] {
        if let Some(selection) = object.get(family) {
            let validated = validate_provider_family_connection_selection(
                selection,
                &format!("{ctx}.{family}"),
            )?;
            out.insert(family.to_string(), validated);
        }
    }
    Ok(Value::Object(out))
}

fn validate_remote_target(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let kind_val = object
        .get("kind")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.kind: expected value")))?;
    let kind = expect_string(kind_val, &format!("{ctx}.kind"))?;
    let mut out = Map::new();
    match kind {
        "ssh" => {
            out.insert("kind".to_string(), Value::String("ssh".to_string()));
            let host = object
                .get("host")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.host: expected value")))?;
            out.insert(
                "host".to_string(),
                Value::String(nonempty_trimmed(host, &format!("{ctx}.host"))?),
            );
            if let Some(port) = object.get("port") {
                out.insert(
                    "port".to_string(),
                    int_in_range(port, &format!("{ctx}.port"), Some(1), Some(65535))?,
                );
            }
            let username = object
                .get("username")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.username: expected value")))?;
            out.insert(
                "username".to_string(),
                Value::String(nonempty_trimmed(username, &format!("{ctx}.username"))?),
            );
            if let Some(alias) = object.get("sshConfigAlias") {
                out.insert(
                    "sshConfigAlias".to_string(),
                    Value::String(nonempty_trimmed(alias, &format!("{ctx}.sshConfigAlias"))?),
                );
            }
            if let Some(private_key_path) = object.get("privateKeyPath") {
                out.insert(
                    "privateKeyPath".to_string(),
                    Value::String(
                        expect_string(private_key_path, &format!("{ctx}.privateKeyPath"))?
                            .to_string(),
                    ),
                );
            }
            if let Some(mode) = object.get("assetInstallMode") {
                out.insert(
                    "assetInstallMode".to_string(),
                    enum_field(
                        mode,
                        &format!("{ctx}.assetInstallMode"),
                        &REMOTE_ASSET_INSTALL_MODES,
                    )?,
                );
            }
            if let Some(resource_packages) = object.get("resourcePackages") {
                let packages = resource_packages.as_object().ok_or_else(|| {
                    SchemaError::new(format!("{ctx}.resourcePackages: expected object"))
                })?;
                let mut packages_out = Map::new();
                if let Some(selected) = packages.get("selectedPackageIds") {
                    let items = selected.as_array().ok_or_else(|| {
                        SchemaError::new(format!(
                            "{ctx}.resourcePackages.selectedPackageIds: expected array"
                        ))
                    })?;
                    let mut ids = Vec::with_capacity(items.len());
                    for item in items {
                        let id = expect_string(
                            item,
                            &format!("{ctx}.resourcePackages.selectedPackageIds"),
                        )?;
                        if !REMOTE_RESOURCE_PACKAGE_IDS.contains(&id) {
                            return Err(SchemaError::new(format!(
                                "{ctx}.resourcePackages.selectedPackageIds: unknown package id '{id}'"
                            )));
                        }
                        ids.push(Value::String(id.to_string()));
                    }
                    packages_out.insert("selectedPackageIds".to_string(), Value::Array(ids));
                }
                out.insert("resourcePackages".to_string(), Value::Object(packages_out));
            }
            if let Some(key) = object.get("passwordCredentialKey") {
                out.insert(
                    "passwordCredentialKey".to_string(),
                    Value::String(nonempty_trimmed(
                        key,
                        &format!("{ctx}.passwordCredentialKey"),
                    )?),
                );
            }
            if let Some(key) = object.get("privateKeyPassphraseCredentialKey") {
                out.insert(
                    "privateKeyPassphraseCredentialKey".to_string(),
                    Value::String(nonempty_trimmed(
                        key,
                        &format!("{ctx}.privateKeyPassphraseCredentialKey"),
                    )?),
                );
            }
            Ok(Value::Object(out))
        }
        "wsl" => {
            out.insert("kind".to_string(), Value::String("wsl".to_string()));
            if let Some(distro) = object.get("distro") {
                out.insert(
                    "distro".to_string(),
                    Value::String(expect_string(distro, &format!("{ctx}.distro"))?.to_string()),
                );
            }
            if let Some(user) = object.get("user") {
                out.insert(
                    "user".to_string(),
                    validate_wsl_user(user, &format!("{ctx}.user"))?,
                );
            }
            Ok(Value::Object(out))
        }
        "docker" => {
            out.insert("kind".to_string(), Value::String("docker".to_string()));
            let container = object
                .get("container")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.container: expected value")))?;
            out.insert(
                "container".to_string(),
                Value::String(nonempty_trimmed(container, &format!("{ctx}.container"))?),
            );
            Ok(Value::Object(out))
        }
        "server" => {
            out.insert("kind".to_string(), Value::String("server".to_string()));
            let url = object
                .get("url")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.url: expected value")))?;
            out.insert(
                "url".to_string(),
                Value::String(url_string(url, &format!("{ctx}.url"))?),
            );
            if let Some(name) = object.get("name") {
                out.insert(
                    "name".to_string(),
                    Value::String(nonempty_trimmed(name, &format!("{ctx}.name"))?),
                );
            }
            if let Some(workspace_path) = object.get("workspacePath") {
                out.insert(
                    "workspacePath".to_string(),
                    Value::String(
                        expect_string(workspace_path, &format!("{ctx}.workspacePath"))?.to_string(),
                    ),
                );
            }
            if let Some(server_id) = object.get("serverId") {
                out.insert(
                    "serverId".to_string(),
                    Value::String(nonempty_trimmed(server_id, &format!("{ctx}.serverId"))?),
                );
            }
            if let Some(key) = object.get("tokenCredentialKey") {
                out.insert(
                    "tokenCredentialKey".to_string(),
                    Value::String(nonempty_trimmed(key, &format!("{ctx}.tokenCredentialKey"))?),
                );
            }
            Ok(Value::Object(out))
        }
        other => Err(SchemaError::new(format!(
            "{ctx}.kind: invalid target kind '{other}'"
        ))),
    }
}

fn strip_ssh_resource_packages(target: &Value) -> Value {
    let Some(object) = target.as_object() else {
        return target.clone();
    };
    if object.get("kind").and_then(Value::as_str) != Some("ssh")
        || !object.contains_key("resourcePackages")
    {
        return target.clone();
    }
    let mut next = object.clone();
    next.remove("resourcePackages");
    Value::Object(next)
}

fn validate_workspace_session_entry(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let kind_val = object
        .get("kind")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.kind: expected value")))?;
    match expect_string(kind_val, &format!("{ctx}.kind"))? {
        "local" => {
            let workspace_path = object
                .get("workspacePath")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.workspacePath: expected value")))?;
            let purpose = match object.get("workspacePurpose") {
                None => "project".to_string(),
                Some(value) => {
                    expect_string(value, &format!("{ctx}.workspacePurpose"))?.to_string()
                }
            };
            if purpose != "project" && purpose != "conversation" {
                return Err(SchemaError::new(format!(
                    "{ctx}.workspacePurpose: invalid value '{purpose}'"
                )));
            }
            Ok(json!({
                "kind": "local",
                "workspacePath": nonempty_trimmed(workspace_path, &format!("{ctx}.workspacePath"))?,
                "workspacePurpose": purpose,
            }))
        }
        "remote" => {
            let mut out = Map::new();
            out.insert("kind".to_string(), Value::String("remote".to_string()));
            let workspace_path = object
                .get("workspacePath")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.workspacePath: expected value")))?;
            out.insert(
                "workspacePath".to_string(),
                Value::String(nonempty_trimmed(
                    workspace_path,
                    &format!("{ctx}.workspacePath"),
                )?),
            );
            let purpose = match object.get("workspacePurpose") {
                None => "project".to_string(),
                Some(value) => {
                    expect_string(value, &format!("{ctx}.workspacePurpose"))?.to_string()
                }
            };
            if purpose != "project" && purpose != "conversation" {
                return Err(SchemaError::new(format!(
                    "{ctx}.workspacePurpose: invalid value '{purpose}'"
                )));
            }
            out.insert("workspacePurpose".to_string(), Value::String(purpose));
            if let Some(value) = object.get("localWorkspacePath") {
                out.insert(
                    "localWorkspacePath".to_string(),
                    Value::String(nonempty_trimmed(
                        value,
                        &format!("{ctx}.localWorkspacePath"),
                    )?),
                );
            }
            if let Some(value) = object.get("workspaceIdentity") {
                out.insert(
                    "workspaceIdentity".to_string(),
                    Value::String(nonempty_trimmed(
                        value,
                        &format!("{ctx}.workspaceIdentity"),
                    )?),
                );
            }
            let target = object
                .get("target")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.target: expected value")))?;
            out.insert(
                "target".to_string(),
                validate_remote_target(target, &format!("{ctx}.target"))?,
            );
            let last_opened_at = object
                .get("lastOpenedAt")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.lastOpenedAt: expected value")))?;
            out.insert(
                "lastOpenedAt".to_string(),
                int_in_range(
                    last_opened_at,
                    &format!("{ctx}.lastOpenedAt"),
                    Some(0),
                    None,
                )?,
            );
            let status = object.get("lastConnectionStatus").ok_or_else(|| {
                SchemaError::new(format!("{ctx}.lastConnectionStatus: expected value"))
            })?;
            out.insert(
                "lastConnectionStatus".to_string(),
                enum_field(
                    status,
                    &format!("{ctx}.lastConnectionStatus"),
                    &["connected", "failed"],
                )?,
            );
            if let Some(value) = object.get("lastConnectionError") {
                out.insert(
                    "lastConnectionError".to_string(),
                    Value::String(
                        expect_string(value, &format!("{ctx}.lastConnectionError"))?.to_string(),
                    ),
                );
            }
            if let Some(value) = object.get("lastConnectionErrorCode") {
                out.insert(
                    "lastConnectionErrorCode".to_string(),
                    Value::String(
                        expect_string(value, &format!("{ctx}.lastConnectionErrorCode"))?
                            .to_string(),
                    ),
                );
            }
            Ok(Value::Object(out))
        }
        other => Err(SchemaError::new(format!(
            "{ctx}.kind: invalid session kind '{other}'"
        ))),
    }
}

fn validate_record_strict_unknown(
    object: &Map<String, Value>,
    ctx: &str,
    allowed: &[&str],
) -> Result<(), SchemaError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(SchemaError::new(format!("{ctx}: unexpected key '{key}'")));
        }
    }
    Ok(())
}

fn validate_profile_target(
    value: &Value,
    ctx: &str,
    expected_kind: &str,
) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let kind = object
        .get("kind")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.kind: expected value")))?;
    let kind_text = expect_string(kind, &format!("{ctx}.kind"))?;
    if kind_text != expected_kind {
        return Err(SchemaError::new(format!(
            "{ctx}.kind: expected '{expected_kind}'"
        )));
    }
    match kind_text {
        "ssh" => {
            validate_record_strict_unknown(
                object,
                ctx,
                &[
                    "kind",
                    "host",
                    "port",
                    "username",
                    "sshConfigAlias",
                    "privateKeyPath",
                    "assetInstallMode",
                    "resourcePackages",
                    "passwordCredentialKey",
                    "privateKeyPassphraseCredentialKey",
                ],
            )?;
            let host = object
                .get("host")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.host: expected value")))?;
            let username = object
                .get("username")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.username: expected value")))?;
            let mut out = Map::new();
            out.insert("kind".to_string(), Value::String("ssh".to_string()));
            out.insert(
                "host".to_string(),
                Value::String(nonempty_trimmed(host, &format!("{ctx}.host"))?),
            );
            if let Some(port) = object.get("port") {
                out.insert(
                    "port".to_string(),
                    int_in_range(port, &format!("{ctx}.port"), Some(1), Some(65535))?,
                );
            }
            out.insert(
                "username".to_string(),
                Value::String(nonempty_trimmed(username, &format!("{ctx}.username"))?),
            );
            if let Some(alias) = object.get("sshConfigAlias") {
                out.insert(
                    "sshConfigAlias".to_string(),
                    Value::String(nonempty_trimmed(alias, &format!("{ctx}.sshConfigAlias"))?),
                );
            }
            if let Some(path) = object.get("privateKeyPath") {
                out.insert(
                    "privateKeyPath".to_string(),
                    Value::String(
                        expect_string(path, &format!("{ctx}.privateKeyPath"))?.to_string(),
                    ),
                );
            }
            if let Some(mode) = object.get("assetInstallMode") {
                out.insert(
                    "assetInstallMode".to_string(),
                    enum_field(
                        mode,
                        &format!("{ctx}.assetInstallMode"),
                        &REMOTE_ASSET_INSTALL_MODES,
                    )?,
                );
            }
            if let Some(packages) = object.get("resourcePackages") {
                let packages_object = packages.as_object().ok_or_else(|| {
                    SchemaError::new(format!("{ctx}.resourcePackages: expected object"))
                })?;
                validate_record_strict_unknown(
                    packages_object,
                    &format!("{ctx}.resourcePackages"),
                    &["selectedPackageIds"],
                )?;
                let mut packages_out = Map::new();
                if let Some(items) = packages_object.get("selectedPackageIds") {
                    let items = items.as_array().ok_or_else(|| {
                        SchemaError::new(format!(
                            "{ctx}.resourcePackages.selectedPackageIds: expected array"
                        ))
                    })?;
                    let mut ids = Vec::with_capacity(items.len());
                    for item in items {
                        let id = expect_string(
                            item,
                            &format!("{ctx}.resourcePackages.selectedPackageIds"),
                        )?;
                        if !REMOTE_RESOURCE_PACKAGE_IDS.contains(&id) {
                            return Err(SchemaError::new(format!(
                                "{ctx}.resourcePackages.selectedPackageIds: unknown package id '{id}'"
                            )));
                        }
                        ids.push(Value::String(id.to_string()));
                    }
                    packages_out.insert("selectedPackageIds".to_string(), Value::Array(ids));
                }
                out.insert("resourcePackages".to_string(), Value::Object(packages_out));
            }
            if let Some(key) = object.get("passwordCredentialKey") {
                out.insert(
                    "passwordCredentialKey".to_string(),
                    Value::String(nonempty_trimmed(
                        key,
                        &format!("{ctx}.passwordCredentialKey"),
                    )?),
                );
            }
            if let Some(key) = object.get("privateKeyPassphraseCredentialKey") {
                out.insert(
                    "privateKeyPassphraseCredentialKey".to_string(),
                    Value::String(nonempty_trimmed(
                        key,
                        &format!("{ctx}.privateKeyPassphraseCredentialKey"),
                    )?),
                );
            }
            Ok(Value::Object(out))
        }
        "wsl" => {
            validate_record_strict_unknown(object, ctx, &["kind", "distro", "user"])?;
            let mut out = Map::new();
            out.insert("kind".to_string(), Value::String("wsl".to_string()));
            if let Some(distro) = object.get("distro") {
                out.insert(
                    "distro".to_string(),
                    Value::String(expect_string(distro, &format!("{ctx}.distro"))?.to_string()),
                );
            }
            if let Some(user) = object.get("user") {
                out.insert(
                    "user".to_string(),
                    validate_wsl_user(user, &format!("{ctx}.user"))?,
                );
            }
            Ok(Value::Object(out))
        }
        "docker" => {
            validate_record_strict_unknown(object, ctx, &["kind", "container"])?;
            let container = object
                .get("container")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.container: expected value")))?;
            Ok(json!({
                "kind": "docker",
                "container": nonempty_trimmed(container, &format!("{ctx}.container"))?,
            }))
        }
        other => Err(SchemaError::new(format!(
            "{ctx}.kind: invalid profile target '{other}'"
        ))),
    }
}

fn validate_connection_profile(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    validate_record_strict_unknown(
        object,
        ctx,
        &[
            "profileId",
            "sourceServerId",
            "displayName",
            "lastConnectedAt",
            "lastConnectError",
            "createdAt",
            "lifecycleState",
            "retiredReason",
            "retiredAt",
            "transport",
            "target",
        ],
    )?;
    let transport = object
        .get("transport")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.transport: expected value")))?;
    let transport = expect_string(transport, &format!("{ctx}.transport"))?;
    if !matches!(transport, "ssh" | "wsl" | "docker") {
        return Err(SchemaError::new(format!(
            "{ctx}.transport: invalid value '{transport}'"
        )));
    }
    let mut out = Map::new();
    let profile_id = object
        .get("profileId")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.profileId: expected value")))?;
    out.insert(
        "profileId".to_string(),
        uuid_string(profile_id, &format!("{ctx}.profileId"))?,
    );
    if let Some(value) = object.get("sourceServerId") {
        out.insert(
            "sourceServerId".to_string(),
            uuid_string(value, &format!("{ctx}.sourceServerId"))?,
        );
    }
    if let Some(value) = object.get("displayName") {
        out.insert(
            "displayName".to_string(),
            Value::String(nonempty_trimmed(value, &format!("{ctx}.displayName"))?),
        );
    }
    if let Some(value) = object.get("lastConnectedAt") {
        out.insert(
            "lastConnectedAt".to_string(),
            int_in_range(value, &format!("{ctx}.lastConnectedAt"), Some(0), None)?,
        );
    }
    if let Some(value) = object.get("lastConnectError") {
        out.insert(
            "lastConnectError".to_string(),
            Value::String(expect_string(value, &format!("{ctx}.lastConnectError"))?.to_string()),
        );
    }
    let created_at = object
        .get("createdAt")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.createdAt: expected value")))?;
    out.insert(
        "createdAt".to_string(),
        int_in_range(created_at, &format!("{ctx}.createdAt"), Some(0), None)?,
    );
    let lifecycle_state = match object.get("lifecycleState") {
        None => Value::String("active".to_string()),
        Some(value) => enum_field(
            value,
            &format!("{ctx}.lifecycleState"),
            &["active", "retired"],
        )?,
    };
    out.insert("lifecycleState".to_string(), lifecycle_state);
    if let Some(value) = object.get("retiredReason") {
        if value.as_str() != Some("source-reinstalled") {
            return Err(SchemaError::new(format!(
                "{ctx}.retiredReason: expected 'source-reinstalled'"
            )));
        }
        out.insert(
            "retiredReason".to_string(),
            Value::String("source-reinstalled".to_string()),
        );
    }
    if let Some(value) = object.get("retiredAt") {
        out.insert(
            "retiredAt".to_string(),
            int_in_range(value, &format!("{ctx}.retiredAt"), Some(0), None)?,
        );
    }
    out.insert(
        "transport".to_string(),
        Value::String(transport.to_string()),
    );
    let target = object
        .get("target")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.target: expected value")))?;
    out.insert(
        "target".to_string(),
        validate_profile_target(target, &format!("{ctx}.target"), transport)?,
    );
    Ok(Value::Object(out))
}

fn validate_source_server_record(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    validate_record_strict_unknown(
        object,
        ctx,
        &[
            "sourceServerId",
            "displayName",
            "osUser",
            "hostname",
            "lastSeenVersion",
            "lastOnlineAt",
            "preferredProfileId",
            "installState",
            "declaredWorkspaces",
        ],
    )?;
    let mut out = Map::new();
    let server_id = object
        .get("sourceServerId")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.sourceServerId: expected value")))?;
    out.insert(
        "sourceServerId".to_string(),
        uuid_string(server_id, &format!("{ctx}.sourceServerId"))?,
    );
    let display_name = object
        .get("displayName")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.displayName: expected value")))?;
    out.insert(
        "displayName".to_string(),
        Value::String(nonempty_trimmed(
            display_name,
            &format!("{ctx}.displayName"),
        )?),
    );
    for key in ["osUser", "hostname", "lastSeenVersion"] {
        if let Some(value) = object.get(key) {
            out.insert(
                key.to_string(),
                Value::String(nonempty_trimmed(value, &format!("{ctx}.{key}"))?),
            );
        }
    }
    if let Some(value) = object.get("lastOnlineAt") {
        out.insert(
            "lastOnlineAt".to_string(),
            int_in_range(value, &format!("{ctx}.lastOnlineAt"), Some(0), None)?,
        );
    }
    if let Some(value) = object.get("preferredProfileId") {
        out.insert(
            "preferredProfileId".to_string(),
            uuid_string(value, &format!("{ctx}.preferredProfileId"))?,
        );
    }
    let install_state = match object.get("installState") {
        None => Value::String("installed".to_string()),
        Some(value) => enum_field(
            value,
            &format!("{ctx}.installState"),
            &["installed", "uninstalled"],
        )?,
    };
    out.insert("installState".to_string(), install_state);
    let declared = match object.get("declaredWorkspaces") {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .cloned()
            .ok_or_else(|| SchemaError::new(format!("{ctx}.declaredWorkspaces: expected array")))?,
    };
    let mut workspaces = Vec::with_capacity(declared.len());
    for (index, item) in declared.iter().enumerate() {
        let item_ctx = format!("{ctx}.declaredWorkspaces[{index}]");
        let ws = item
            .as_object()
            .ok_or_else(|| SchemaError::new(format!("{item_ctx}: expected object")))?;
        validate_record_strict_unknown(
            ws,
            &item_ctx,
            &["workspacePath", "workspaceIdentity", "label"],
        )?;
        let workspace_path = ws
            .get("workspacePath")
            .ok_or_else(|| SchemaError::new(format!("{item_ctx}.workspacePath: expected value")))?;
        let workspace_identity = ws.get("workspaceIdentity").ok_or_else(|| {
            SchemaError::new(format!("{item_ctx}.workspaceIdentity: expected value"))
        })?;
        let mut ws_out = Map::new();
        ws_out.insert(
            "workspacePath".to_string(),
            Value::String(nonempty_trimmed(
                workspace_path,
                &format!("{item_ctx}.workspacePath"),
            )?),
        );
        ws_out.insert(
            "workspaceIdentity".to_string(),
            Value::String(nonempty_trimmed(
                workspace_identity,
                &format!("{item_ctx}.workspaceIdentity"),
            )?),
        );
        if let Some(label) = ws.get("label") {
            ws_out.insert(
                "label".to_string(),
                Value::String(nonempty_trimmed(label, &format!("{item_ctx}.label"))?),
            );
        }
        workspaces.push(Value::Object(ws_out));
    }
    out.insert("declaredWorkspaces".to_string(), Value::Array(workspaces));
    Ok(Value::Object(out))
}

fn validate_source_workspace_history_entry(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    validate_record_strict_unknown(
        object,
        ctx,
        &[
            "workspacePath",
            "workspaceIdentity",
            "legacyWorkspaceIdentity",
            "profileId",
            "sourceServerId",
            "lastOpenedAt",
        ],
    )?;
    let mut out = Map::new();
    let workspace_path = object
        .get("workspacePath")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.workspacePath: expected value")))?;
    out.insert(
        "workspacePath".to_string(),
        Value::String(nonempty_trimmed(
            workspace_path,
            &format!("{ctx}.workspacePath"),
        )?),
    );
    for key in ["workspaceIdentity", "legacyWorkspaceIdentity"] {
        if let Some(value) = object.get(key) {
            out.insert(
                key.to_string(),
                Value::String(nonempty_trimmed(value, &format!("{ctx}.{key}"))?),
            );
        }
    }
    let profile_id = object
        .get("profileId")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.profileId: expected value")))?;
    out.insert(
        "profileId".to_string(),
        uuid_string(profile_id, &format!("{ctx}.profileId"))?,
    );
    if let Some(value) = object.get("sourceServerId") {
        out.insert(
            "sourceServerId".to_string(),
            uuid_string(value, &format!("{ctx}.sourceServerId"))?,
        );
    }
    let last_opened_at = object
        .get("lastOpenedAt")
        .ok_or_else(|| SchemaError::new(format!("{ctx}.lastOpenedAt: expected value")))?;
    out.insert(
        "lastOpenedAt".to_string(),
        int_in_range(
            last_opened_at,
            &format!("{ctx}.lastOpenedAt"),
            Some(0),
            None,
        )?,
    );
    Ok(Value::Object(out))
}

fn validate_pending_release_notes(value: &Value, ctx: &str) -> Result<Value, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
    let mut out = Map::new();
    for key in ["version", "title", "markdown"] {
        let field = object
            .get(key)
            .ok_or_else(|| SchemaError::new(format!("{ctx}.{key}: expected value")))?;
        out.insert(
            key.to_string(),
            Value::String(nonempty_trimmed(field, &format!("{ctx}.{key}"))?),
        );
    }
    if let Some(release_date) = object.get("releaseDate") {
        out.insert(
            "releaseDate".to_string(),
            Value::String(nonempty_trimmed(
                release_date,
                &format!("{ctx}.releaseDate"),
            )?),
        );
    }
    if let Some(by_locale) = object.get("releaseNotesByLocale") {
        let by_locale_object = by_locale.as_object().ok_or_else(|| {
            SchemaError::new(format!("{ctx}.releaseNotesByLocale: expected object"))
        })?;
        let mut locale_out = Map::new();
        for (locale, entry) in by_locale_object {
            if !is_locale(locale) {
                continue;
            }
            let entry_ctx = format!("{ctx}.releaseNotesByLocale.{locale}");
            let entry_object = entry
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{entry_ctx}: expected object")))?;
            let title = entry_object
                .get("title")
                .ok_or_else(|| SchemaError::new(format!("{entry_ctx}.title: expected value")))?;
            let markdown = entry_object
                .get("markdown")
                .ok_or_else(|| SchemaError::new(format!("{entry_ctx}.markdown: expected value")))?;
            locale_out.insert(
                locale.clone(),
                json!({
                    "title": nonempty_trimmed(title, &format!("{entry_ctx}.title"))?,
                    "markdown": nonempty_trimmed(markdown, &format!("{entry_ctx}.markdown"))?,
                }),
            );
        }
        out.insert(
            "releaseNotesByLocale".to_string(),
            Value::Object(locale_out),
        );
    }
    Ok(Value::Object(out))
}

fn validate_field(key: &str, value: &Value, mode: SchemaMode) -> Result<FieldOutcome, SchemaError> {
    let ctx = key.to_string();
    let set = |value: Value| Ok(FieldOutcome::Set(value));

    match key {
        "recentProjects" => set(string_array_field(value, &ctx, false)?),
        "locale" => set(enum_field(value, &ctx, &SUPPORTED_LOCALES)?),
        "localePreference" => {
            let allowed: Vec<&str> = std::iter::once("system")
                .chain(SUPPORTED_LOCALES.iter().copied())
                .collect();
            set(enum_field(value, &ctx, &allowed)?)
        }
        "shortcutBindings" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let mut out = Map::new();
            for (binding, commands) in object {
                out.insert(
                    binding.clone(),
                    string_array_field(commands, &format!("{ctx}.{binding}"), false)?,
                );
            }
            set(Value::Object(out))
        }
        "terminalInheritSystemProfile"
        | "preinstalledToolsAutoInstall"
        | "embeddedBrowserAllowInsecureCertificates"
        | "fileTreeHtmlClickOpensBrowser"
        | "computerUseComposerEntryHidden"
        | "taskAutoArchiveEnabled"
        | "closeToTrayOnWindows"
        | "closeToTrayOnWindowsMigrationInitialized"
        | "closeToTrayLinuxMigrationInitialized"
        | "keepAwakeWhileRunning"
        | "mobilePushEnabled"
        | "desktopChromiumHardwareAccelerationEnabled"
        | "messageStreamShowReasoning"
        | "messageStreamShowReasoningMigrationInitialized"
        | "messageStreamShowTodos"
        | "askUserQuestionAutoResolutionEnabled"
        | "pluginAutoRecommendationEnabled"
        | "modelIoFullRetentionEnabled"
        | "startPlanRecommendationDismissed"
        | "providerFamilyDomainMigrated"
        | "nativeSearchEnhancementsEnabled"
        | "webSearchAggregateEnabled"
        | "totalTokensReminderEnabled"
        | "agentAlwaysBackgroundEnabled"
        | "proactiveSuggestionsEnabled"
        | "memoryEnabled"
        | "remoteStartupAutoReconnectEnabled"
        | "receivePreviewUpdates"
        | "autoDownloadAndInstallUpdates"
        | "settingsSyncFirstRunPromptHandled" => set(bool_field(value, &ctx)?),
        "terminalFontFamily" | "httpProxy" | "httpProxyNoProxy" | "httpProxyCaCertPath" => {
            set(Value::String(nonempty_trimmed(value, &ctx)?))
        }
        "webSearchEndpoint" => set(validate_web_search_endpoint(value, &ctx)?),
        "webSearchAggregateTimeoutMs" => set(validate_web_search_aggregate_timeout(value, &ctx)?),
        "webSearchAggregateProxyMode" => {
            set(enum_field(value, &ctx, &WEB_SEARCH_AGGREGATE_PROXY_MODES)?)
        }
        "webSearchAggregateProxyUrl" => set(validate_web_search_endpoint(value, &ctx)?),
        "webSearchAggregateEngines" => set(validate_web_search_aggregate_engines(value, &ctx)?),
        "integratedTerminalShell" => set(validate_integrated_terminal_shell(value, &ctx)?),
        "preinstalledToolsAgentDisabled" => set(string_array_field(value, &ctx, true)?),
        "browserUseDefaultBrowser" => {
            let text = expect_string(value, &ctx)?;
            if BROWSER_USE_DEFAULT_BROWSERS.contains(&text) {
                set(Value::String(text.to_string()))
            } else if mode == SchemaMode::Full {
                set(Value::String("iab".to_string()))
            } else {
                Err(SchemaError::new(format!(
                    "{ctx}: invalid enum value '{text}'"
                )))
            }
        }
        "embeddedBrowserViewportPreference" => set(validate_viewport_preference(value, &ctx)?),
        "taskAutoArchiveResetVersion" => {
            if int_value(value, &ctx)? == 1 {
                set(json!(1))
            } else {
                Err(SchemaError::new(format!("{ctx}: expected 1")))
            }
        }
        "taskAutoArchiveOlderThanDays" => set(int_in_range(value, &ctx, Some(1), Some(365))?),
        "desktopZoomLevel" => set(int_in_range(value, &ctx, Some(-3), Some(5))?),
        "desktopWindowSize" => set(validate_desktop_window_size(value, &ctx)?),
        "witcodeInteractionBehavior" => {
            set(enum_field(value, &ctx, &WITCODE_INTERACTION_BEHAVIORS)?)
        }
        "dynamicWorkflowMode" => {
            let text = expect_string(value, &ctx)?;
            if DYNAMIC_WORKFLOW_MODES.contains(&text) {
                set(Value::String(text.to_string()))
            } else {
                Err(SchemaError::new(format!(
                    "{ctx}: invalid enum value '{text}'"
                )))
            }
        }
        "enabledBuiltinAgentCliProviders" => {
            let items = value
                .as_array()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
            for item in items {
                let text = expect_string(item, &ctx)?;
                if !LEGACY_AGENT_CLI_PROVIDERS.contains(&text) {
                    return Err(SchemaError::new(format!(
                        "{ctx}: invalid provider '{text}'"
                    )));
                }
            }
            set(json!(WITCODE_ENABLED_AGENT_PROVIDERS))
        }
        "providerFamilyConnectionSelections" => {
            set(validate_connection_selection_settings(value, &ctx)?)
        }
        "providerFamilyDomain" => set(enum_field(value, &ctx, &["zai", "bigmodel"])?),
        "providerFamilyDomainUpdatedAt" => set(int_in_range(value, &ctx, Some(0), None)?),
        "toolSearchMode" => set(enum_field(value, &ctx, &TOOL_SEARCH_MODES)?),
        "onboardingOccupation" => {
            if value.is_null() {
                set(Value::Null)
            } else {
                set(enum_field(value, &ctx, &APP_SETTINGS_OCCUPATIONS)?)
            }
        }
        "replyLanguage" => {
            let text = expect_string(value, &ctx)?;
            let trimmed = text.trim();
            let valid = !trimmed.is_empty() && trimmed.encode_utf16().count() <= 256;
            if valid {
                set(Value::String(trimmed.to_string()))
            } else if mode == SchemaMode::Full {
                Ok(FieldOutcome::Omit)
            } else {
                Err(SchemaError::new(format!("{ctx}: invalid reply language")))
            }
        }
        "lastWorkspaceSession" => {
            let items = value
                .as_array()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.push(validate_workspace_session_entry(
                    item,
                    &format!("{ctx}[{index}]"),
                )?);
            }
            set(Value::Array(out))
        }
        "lastActiveWorkspace" => {
            if value.is_null() {
                set(Value::Null)
            } else {
                set(validate_workspace_session_entry(value, &ctx)?)
            }
        }
        "remoteConversationWorkspaceBySourceServerId" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let mut out = Map::new();
            for (source_server_id, entry) in object {
                let trimmed_key = source_server_id.trim();
                if trimmed_key.is_empty() {
                    return Err(SchemaError::new(format!(
                        "{ctx}: record key must be non-empty"
                    )));
                }
                let entry_ctx = format!("{ctx}.{trimmed_key}");
                let entry_object = entry
                    .as_object()
                    .ok_or_else(|| SchemaError::new(format!("{entry_ctx}: expected object")))?;
                validate_record_strict_unknown(
                    entry_object,
                    &entry_ctx,
                    &["workspacePath", "lastResolvedAt"],
                )?;
                let workspace_path = entry_object.get("workspacePath").ok_or_else(|| {
                    SchemaError::new(format!("{entry_ctx}.workspacePath: expected value"))
                })?;
                let last_resolved_at = entry_object.get("lastResolvedAt").ok_or_else(|| {
                    SchemaError::new(format!("{entry_ctx}.lastResolvedAt: expected value"))
                })?;
                out.insert(
                    trimmed_key.to_string(),
                    json!({
                        "workspacePath": nonempty_trimmed(workspace_path, &format!("{entry_ctx}.workspacePath"))?,
                        "lastResolvedAt": int_in_range(last_resolved_at, &format!("{entry_ctx}.lastResolvedAt"), Some(0), None)?,
                    }),
                );
            }
            set(Value::Object(out))
        }
        "sourceServers" => {
            let items = value
                .as_array()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.push(validate_source_server_record(
                    item,
                    &format!("{ctx}[{index}]"),
                )?);
            }
            set(Value::Array(out))
        }
        "connectionProfiles" => {
            let items = value
                .as_array()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.push(validate_connection_profile(
                    item,
                    &format!("{ctx}[{index}]"),
                )?);
            }
            set(Value::Array(out))
        }
        "sourceServerWorkspaceHistory" => {
            let items = value
                .as_array()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected array")))?;
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.push(validate_source_workspace_history_entry(
                    item,
                    &format!("{ctx}[{index}]"),
                )?);
            }
            set(Value::Array(out))
        }
        "sourceServerDirectoryMigrationVersion" => {
            if int_value(value, &ctx)? == 1 {
                set(json!(1))
            } else {
                Err(SchemaError::new(format!("{ctx}: expected 1")))
            }
        }
        "remoteBoundaryOnboardingVersion" => {
            if int_value(value, &ctx)? == 2 {
                set(json!(2))
            } else {
                Err(SchemaError::new(format!("{ctx}: expected 2")))
            }
        }
        "remoteBoundaryIntroAcknowledgedVersion" => {
            if int_value(value, &ctx)? == 1 {
                set(json!(1))
            } else {
                Err(SchemaError::new(format!("{ctx}: expected 1")))
            }
        }
        "lastActiveTabIndex" => set(int_in_range(value, &ctx, Some(0), None)?),
        "lastActiveTaskByWorkspace" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let mut out = Map::new();
            for (workspace, task_id) in object {
                out.insert(
                    workspace.clone(),
                    Value::String(
                        expect_string(task_id, &format!("{ctx}.{workspace}"))?.to_string(),
                    ),
                );
            }
            set(Value::Object(out))
        }
        "dataBaseDir" => set(Value::String(nonempty_trimmed(value, &ctx)?)),
        "pendingPostUpdateReleaseNotes" => set(validate_pending_release_notes(value, &ctx)?),
        "skippedElectronUpdateVersions" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let mut out = Map::new();
            for channel in ["stable", "preview"] {
                if let Some(item) = object.get(channel) {
                    out.insert(
                        channel.to_string(),
                        Value::String(nonempty_trimmed(item, &format!("{ctx}.{channel}"))?),
                    );
                }
            }
            set(Value::Object(out))
        }
        "webRemoteControlRelayV2Device" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let device_sid = object
                .get("deviceSid")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.deviceSid: expected value")))?;
            let user_id = object
                .get("userId")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.userId: expected value")))?;
            let endpoint_origin = object
                .get("endpointOrigin")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.endpointOrigin: expected value")))?;
            set(json!({
                "deviceSid": nonempty_raw(device_sid, &format!("{ctx}.deviceSid"))?,
                "userId": nonempty_raw(user_id, &format!("{ctx}.userId"))?,
                "endpointOrigin": url_string(endpoint_origin, &format!("{ctx}.endpointOrigin"))?,
            }))
        }
        "webRemoteControlExternalRelayDevice" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let device_sid = object
                .get("deviceSid")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.deviceSid: expected value")))?;
            set(json!({
                "deviceSid": nonempty_trimmed(device_sid, &format!("{ctx}.deviceSid"))?,
            }))
        }
        "webRemoteControlLastEnabledContext" => {
            let object = value
                .as_object()
                .ok_or_else(|| SchemaError::new(format!("{ctx}: expected object")))?;
            let workspace_path = object
                .get("workspacePath")
                .ok_or_else(|| SchemaError::new(format!("{ctx}.workspacePath: expected value")))?;
            let mut out = Map::new();
            out.insert(
                "workspacePath".to_string(),
                Value::String(nonempty_trimmed(
                    workspace_path,
                    &format!("{ctx}.workspacePath"),
                )?),
            );
            if let Some(value) = object.get("workspaceIdentity") {
                out.insert(
                    "workspaceIdentity".to_string(),
                    Value::String(nonempty_trimmed(
                        value,
                        &format!("{ctx}.workspaceIdentity"),
                    )?),
                );
            }
            if let Some(value) = object.get("initialTaskId") {
                out.insert(
                    "initialTaskId".to_string(),
                    Value::String(nonempty_trimmed(value, &format!("{ctx}.initialTaskId"))?),
                );
            }
            set(Value::Object(out))
        }
        "witcodeEndpointOrigin" => {
            let text = nonempty_trimmed(value, &ctx)?;
            set(Value::String(text))
        }
        other => Err(SchemaError::new(format!("Unknown settings field: {other}"))),
    }
}

/// Default values from `appSettingsObjectSchema` (`.default(...)` / `.catch(...)`).
pub fn default_fields() -> Vec<(&'static str, Value)> {
    vec![
        ("recentProjects", json!([])),
        ("locale", json!("zh-CN")),
        ("localePreference", json!("system")),
        ("terminalInheritSystemProfile", json!(true)),
        ("embeddedBrowserAllowInsecureCertificates", json!(false)),
        ("fileTreeHtmlClickOpensBrowser", json!(false)),
        ("browserUseDefaultBrowser", json!("iab")),
        (
            "embeddedBrowserViewportPreference",
            json!({
                "mode": "normal",
                "viewport": { "width": 393, "height": 852 },
                "zoom": "fit"
            }),
        ),
        ("computerUseComposerEntryHidden", json!(true)),
        ("taskAutoArchiveEnabled", json!(false)),
        ("taskAutoArchiveResetVersion", json!(1)),
        ("taskAutoArchiveOlderThanDays", json!(30)),
        ("closeToTrayOnWindows", json!(true)),
        ("closeToTrayOnWindowsMigrationInitialized", json!(true)),
        ("closeToTrayLinuxMigrationInitialized", json!(false)),
        ("keepAwakeWhileRunning", json!(false)),
        ("mobilePushEnabled", json!(true)),
        ("desktopChromiumHardwareAccelerationEnabled", json!(true)),
        ("messageStreamShowReasoning", json!(true)),
        (
            "messageStreamShowReasoningMigrationInitialized",
            json!(true),
        ),
        ("messageStreamShowTodos", json!(false)),
        ("witcodeInteractionBehavior", json!("queue")),
        ("askUserQuestionAutoResolutionEnabled", json!(true)),
        ("pluginAutoRecommendationEnabled", json!(false)),
        ("modelIoFullRetentionEnabled", json!(false)),
        (
            "enabledBuiltinAgentCliProviders",
            json!(WITCODE_ENABLED_AGENT_PROVIDERS),
        ),
        ("startPlanRecommendationDismissed", json!(false)),
        ("providerFamilyConnectionSelections", json!({})),
        ("providerFamilyDomainMigrated", json!(false)),
        ("nativeSearchEnhancementsEnabled", json!(true)),
        ("webSearchAggregateEnabled", json!(true)),
        (
            "webSearchAggregateTimeoutMs",
            json!(WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS),
        ),
        ("webSearchAggregateProxyMode", json!("auto")),
        (
            "webSearchAggregateEngines",
            json!(WEB_SEARCH_AGGREGATE_DEFAULT_ENGINES),
        ),
        ("toolSearchMode", json!("off")),
        ("totalTokensReminderEnabled", json!(false)),
        ("agentAlwaysBackgroundEnabled", json!(true)),
        ("memoryEnabled", json!(false)),
        ("lastWorkspaceSession", json!([])),
        ("sourceServers", json!([])),
        ("connectionProfiles", json!([])),
        ("sourceServerWorkspaceHistory", json!([])),
        ("lastActiveTabIndex", json!(0)),
        ("receivePreviewUpdates", json!(false)),
        ("autoDownloadAndInstallUpdates", json!(false)),
        ("skippedElectronUpdateVersions", json!({})),
    ]
}

/// `appSettingsSchema.parse({})` (default settings).
pub fn default_settings() -> AppSettings {
    let mut out = Map::new();
    for (key, value) in default_fields() {
        out.insert(key.to_string(), value);
    }
    out
}

fn migrate_task_auto_archive_reset(map: &mut Map<String, Value>) {
    if crate::wire::json_integer(
        map.get("taskAutoArchiveResetVersion")
            .unwrap_or(&Value::Null),
    ) != Some(1)
    {
        map.insert("taskAutoArchiveEnabled".to_string(), json!(false));
        map.insert("taskAutoArchiveResetVersion".to_string(), json!(1));
    }
}

fn migrate_remote_boundary_intro(map: &mut Map<String, Value>) {
    if crate::wire::json_integer(
        map.get("remoteBoundaryOnboardingVersion")
            .unwrap_or(&Value::Null),
    ) == Some(3)
    {
        map.insert("remoteBoundaryOnboardingVersion".to_string(), json!(2));
        map.insert(
            "remoteBoundaryIntroAcknowledgedVersion".to_string(),
            json!(1),
        );
    }
}

fn migrate_legacy_builtin_agent_cli_providers(map: &mut Map<String, Value>) {
    map.insert(
        "enabledBuiltinAgentCliProviders".to_string(),
        json!(WITCODE_ENABLED_AGENT_PROVIDERS),
    );
}

fn is_object_non_array(value: &Value) -> bool {
    value.is_object()
}

fn record_object(value: &Value) -> Option<&Map<String, Value>> {
    if is_object_non_array(value) {
        value.as_object()
    } else {
        None
    }
}

fn legacy_remote_history_entry_valid(entry: &Value) -> Option<(String, Value)> {
    let object = entry.as_object()?;
    let id = object.get("id")?.as_str()?.to_string();
    if id.is_empty() {
        return None;
    }
    if object.get("workspacePath")?.as_str()?.is_empty() {
        return None;
    }
    for key in ["localWorkspacePath", "workspaceIdentity"] {
        if let Some(value) = object.get(key) {
            if value.as_str().is_none_or(str::is_empty) {
                return None;
            }
        }
    }
    let target = object.get("target")?;
    let target = validate_remote_target(target, "legacyRemoteHistory.target").ok()?;
    let last_opened_at = crate::wire::json_integer(object.get("lastOpenedAt")?)?;
    if last_opened_at < 0 {
        return None;
    }
    let status = object.get("lastConnectionStatus")?.as_str()?;
    if status != "connected" && status != "failed" {
        return None;
    }
    if let Some(error) = object.get("lastConnectionError") {
        error.as_str()?;
    }
    let mut migrated = Map::new();
    migrated.insert(
        "workspacePath".to_string(),
        object.get("workspacePath")?.clone(),
    );
    for key in ["localWorkspacePath", "workspaceIdentity"] {
        if let Some(value) = object.get(key) {
            migrated.insert(key.to_string(), value.clone());
        }
    }
    migrated.insert("target".to_string(), strip_ssh_resource_packages(&target));
    migrated.insert("lastOpenedAt".to_string(), json!(last_opened_at));
    migrated.insert(
        "lastConnectionStatus".to_string(),
        Value::String(status.to_string()),
    );
    if let Some(error) = object.get("lastConnectionError") {
        migrated.insert("lastConnectionError".to_string(), error.clone());
    }
    Some((id, Value::Object(migrated)))
}

fn migrate_legacy_workspace_session(map: &mut Map<String, Value>) {
    let last_workspace_session = map
        .get("lastWorkspaceSession")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_legacy_remote_entries = last_workspace_session.iter().any(|entry| {
        entry
            .as_object()
            .is_some_and(|object| object.contains_key("historyId"))
    });
    let mut legacy_remote_by_id: HashMap<String, Value> = HashMap::new();
    if let Some(history) = map.get("remoteWorkspaceHistory").and_then(Value::as_array) {
        for entry in history {
            if let Some((id, migrated)) = legacy_remote_history_entry_valid(entry) {
                legacy_remote_by_id.entry(id).or_insert(migrated);
            }
        }
    }
    let mut migrated_entries: Vec<Value> = Vec::new();
    for entry in &last_workspace_session {
        let Some(object) = entry.as_object() else {
            continue;
        };
        if object.get("kind").and_then(Value::as_str) == Some("local")
            && object
                .get("workspacePath")
                .and_then(Value::as_str)
                .is_some()
        {
            let workspace_path = object.get("workspacePath").cloned().unwrap_or(Value::Null);
            let purpose =
                if object.get("workspacePurpose").and_then(Value::as_str) == Some("conversation") {
                    "conversation"
                } else {
                    "project"
                };
            migrated_entries.push(json!({
                "kind": "local",
                "workspacePath": workspace_path,
                "workspacePurpose": purpose,
            }));
            continue;
        }
        if object.get("kind").and_then(Value::as_str) != Some("remote") {
            continue;
        }
        if object
            .get("workspacePath")
            .and_then(Value::as_str)
            .is_some()
            && object.get("target").is_some()
        {
            let mut next = object.clone();
            if let Some(target) = object.get("target") {
                next.insert("target".to_string(), strip_ssh_resource_packages(target));
            }
            migrated_entries.push(Value::Object(next));
            continue;
        }
        if let Some(history_id) = object.get("historyId").and_then(Value::as_str) {
            if let Some(legacy) = legacy_remote_by_id.get(history_id) {
                let Some(legacy_object) = legacy.as_object() else {
                    continue;
                };
                let mut entry_out = Map::new();
                entry_out.insert("kind".to_string(), json!("remote"));
                if let Some(value) = legacy_object.get("workspacePath") {
                    entry_out.insert("workspacePath".to_string(), value.clone());
                }
                for key in ["localWorkspacePath", "workspaceIdentity", "target"] {
                    if let Some(value) = legacy_object.get(key) {
                        entry_out.insert(key.to_string(), value.clone());
                    }
                }
                for key in [
                    "lastOpenedAt",
                    "lastConnectionStatus",
                    "lastConnectionError",
                ] {
                    if let Some(value) = legacy_object.get(key) {
                        entry_out.insert(key.to_string(), value.clone());
                    }
                }
                migrated_entries.push(Value::Object(entry_out));
            }
        }
    }
    let last_open_tabs = map.get("lastOpenTabs").and_then(Value::as_array).cloned();
    let legacy_local_entries: Vec<Value> = last_open_tabs
        .as_ref()
        .map(|tabs| {
            tabs.iter()
                .filter_map(|tab| {
                    let workspace_path = tab.as_str()?;
                    Some(json!({
                        "kind": "local",
                        "workspacePath": workspace_path,
                        "workspacePurpose": "project",
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut existing_local_paths: HashMap<String, ()> = HashMap::new();
    for entry in &migrated_entries {
        if let Some(object) = entry.as_object() {
            if object.get("kind").and_then(Value::as_str) == Some("local") {
                if let Some(path) = object.get("workspacePath").and_then(Value::as_str) {
                    existing_local_paths.insert(path.to_string(), ());
                }
            }
        }
    }
    let mut next_session = migrated_entries;
    for entry in legacy_local_entries {
        let path = entry
            .get("workspacePath")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if existing_local_paths.contains_key(&path) {
            continue;
        }
        existing_local_paths.insert(path, ());
        next_session.push(entry);
    }
    if !next_session.is_empty() || has_legacy_remote_entries || last_open_tabs.is_some() {
        map.insert(
            "lastWorkspaceSession".to_string(),
            Value::Array(next_session),
        );
    }
    map.remove("lastOpenTabs");
    map.remove("remoteWorkspaceHistory");
}

fn sanitize_witcode_endpoint_origin(map: &mut Map<String, Value>) {
    if !map.contains_key("witcodeEndpointOrigin") {
        return;
    }
    let normalized = map
        .get("witcodeEndpointOrigin")
        .and_then(normalize_endpoint_origin_value);
    match normalized {
        Some(origin) => {
            map.insert("witcodeEndpointOrigin".to_string(), Value::String(origin));
        }
        None => {
            map.remove("witcodeEndpointOrigin");
        }
    }
}

fn apply_persisted_ui_locale_fields(map: &mut Map<String, Value>) {
    if !map.contains_key("uiLocale") && !map.contains_key("uiLocalePreference") {
        return;
    }
    if let Some(Value::String(ui_locale)) = map.get("uiLocale").cloned() {
        if is_locale(&ui_locale) {
            let matches_legacy = match map.get("locale") {
                None => true,
                Some(Value::String(locale)) => to_zh_or_en_locale(&ui_locale) == locale,
                Some(_) => false,
            };
            if matches_legacy {
                map.insert("locale".to_string(), Value::String(ui_locale));
            }
        }
    }
    if let Some(Value::String(ui_preference)) = map.get("uiLocalePreference").cloned() {
        if is_locale_preference(&ui_preference) {
            let matches_legacy = match map.get("localePreference") {
                None => true,
                Some(Value::String(preference)) => {
                    to_legacy_locale_preference(&ui_preference) == preference
                }
                Some(_) => false,
            };
            if matches_legacy {
                map.insert("localePreference".to_string(), Value::String(ui_preference));
            }
        }
    }
}

fn migrate_legacy_locale_preference(map: &mut Map<String, Value>) {
    if map.contains_key("localePreference") || !map.contains_key("locale") {
        return;
    }
    if let Some(Value::String(locale)) = map.get("locale").cloned() {
        if is_locale(&locale) {
            map.insert("localePreference".to_string(), Value::String(locale));
        }
    }
}

fn migrate_close_to_tray_default(map: &mut Map<String, Value>) {
    if map.get("closeToTrayOnWindowsMigrationInitialized") != Some(&Value::Bool(true)) {
        map.insert("closeToTrayOnWindows".to_string(), json!(true));
        map.insert(
            "closeToTrayOnWindowsMigrationInitialized".to_string(),
            json!(true),
        );
    }
}

fn migrate_message_stream_show_reasoning(map: &mut Map<String, Value>) {
    if map.get("messageStreamShowReasoningMigrationInitialized") != Some(&Value::Bool(true)) {
        map.insert("messageStreamShowReasoning".to_string(), json!(true));
        map.insert(
            "messageStreamShowReasoningMigrationInitialized".to_string(),
            json!(true),
        );
    }
}

fn sanitize_invalid_strip_optional(
    map: &mut Map<String, Value>,
    key: &str,
    validator: fn(&Value, &str) -> Result<Value, SchemaError>,
) {
    let Some(value) = map.get(key) else {
        return;
    };
    if validator(value, key).is_err() {
        map.remove(key);
    }
}

/// Preprocess chain from `appSettingsSchema`, followed by field validation and defaults.
pub fn parse_settings(raw: &Value) -> Result<AppSettings, SchemaError> {
    let object = raw
        .as_object()
        .ok_or_else(|| SchemaError::new("Settings must be a JSON object"))?;
    let mut map = object.clone();
    migrate_task_auto_archive_reset(&mut map);
    migrate_remote_boundary_intro(&mut map);
    migrate_legacy_builtin_agent_cli_providers(&mut map);
    migrate_legacy_workspace_session(&mut map);
    sanitize_witcode_endpoint_origin(&mut map);
    apply_persisted_ui_locale_fields(&mut map);
    migrate_legacy_locale_preference(&mut map);
    migrate_close_to_tray_default(&mut map);
    migrate_message_stream_show_reasoning(&mut map);
    sanitize_invalid_strip_optional(&mut map, "desktopWindowSize", validate_desktop_window_size);
    sanitize_invalid_strip_optional(
        &mut map,
        "embeddedBrowserViewportPreference",
        validate_viewport_preference,
    );

    let mut out = Map::new();
    for (key, value) in &map {
        if !is_settings_key(key) {
            continue;
        }
        // dynamicWorkflowMode uses `.optional().catch(undefined)`: invalid values are
        // dropped rather than failing the whole settings object.
        if key == "dynamicWorkflowMode" {
            let text = value.as_str();
            if let Some(text) = text {
                if DYNAMIC_WORKFLOW_MODES.contains(&text) {
                    out.insert(key.clone(), Value::String(text.to_string()));
                }
            }
            continue;
        }
        let outcome = validate_field(key, value, SchemaMode::Full)?;
        if let FieldOutcome::Set(validated) = outcome {
            out.insert(key.clone(), validated);
        }
    }
    for (key, default) in default_fields() {
        if !out.contains_key(key) {
            out.insert(key.to_string(), default);
        }
    }
    Ok(out)
}

/// `normalizeSettingsPatch` followed by `appSettingsPatchSchema.parse`.
pub fn normalize_settings_patch(patch: &Value) -> Result<PatchFields, SchemaError> {
    let object = patch
        .as_object()
        .ok_or_else(|| SchemaError::new("Settings patch must be a JSON object"))?;
    let mut map = object.clone();
    let mut removals: Vec<String> = Vec::new();

    if map.contains_key("locale")
        && !map.contains_key("localePreference")
        && map.get("locale").is_some_and(Value::is_string)
    {
        let locale = map.get("locale").cloned().unwrap_or(Value::Null);
        map.insert("localePreference".to_string(), locale);
    }

    if let Some(Value::String(font)) = map.get("terminalFontFamily").cloned() {
        let trimmed = font.trim();
        if trimmed.is_empty() {
            removals.push("terminalFontFamily".to_string());
        } else {
            map.insert(
                "terminalFontFamily".to_string(),
                Value::String(trimmed.to_string()),
            );
        }
    }

    if let Some(shell) = map.get("integratedTerminalShell").cloned() {
        if let Some(shell_object) = shell.as_object() {
            match shell_object.get("mode").and_then(Value::as_str) {
                Some("auto") => removals.push("integratedTerminalShell".to_string()),
                Some("shell") => {
                    let mut next = shell_object.clone();
                    for key in ["id", "label", "path"] {
                        if let Some(Value::String(value)) = next.get(key).cloned() {
                            next.insert(key.to_string(), Value::String(value.trim().to_string()));
                        }
                    }
                    map.insert("integratedTerminalShell".to_string(), Value::Object(next));
                }
                _ => {}
            }
        }
    }

    for key in [
        "httpProxy",
        "httpProxyNoProxy",
        "httpProxyCaCertPath",
        "webSearchEndpoint",
        "webSearchAggregateProxyUrl",
    ] {
        if let Some(Value::String(value)) = map.get(key).cloned() {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                removals.push(key.to_string());
            } else {
                map.insert(key.to_string(), Value::String(trimmed.to_string()));
            }
        }
    }

    if map.contains_key("witcodeEndpointOrigin") {
        let normalized = map
            .get("witcodeEndpointOrigin")
            .and_then(normalize_endpoint_origin_value);
        match normalized {
            Some(origin) => {
                map.insert("witcodeEndpointOrigin".to_string(), Value::String(origin));
            }
            None => removals.push("witcodeEndpointOrigin".to_string()),
        }
    }

    if let Some(Value::String(domain)) = map.get("providerFamilyDomain").cloned() {
        let trimmed = domain.trim();
        if trimmed.is_empty() {
            removals.push("providerFamilyDomain".to_string());
        } else {
            map.insert(
                "providerFamilyDomain".to_string(),
                Value::String(trimmed.to_string()),
            );
        }
    }

    if map.get("dynamicWorkflowMode").and_then(Value::as_str) == Some("") {
        removals.push("dynamicWorkflowMode".to_string());
    }

    validate_patch_map(map, removals)
}

fn validate_patch_map(
    map: Map<String, Value>,
    removals: Vec<String>,
) -> Result<PatchFields, SchemaError> {
    let mut fields = PatchFields::new();
    for key in removals {
        if is_patch_key(&key) {
            fields.insert(key, None);
        }
    }
    for (key, value) in map {
        if !is_patch_key(&key) {
            continue;
        }
        if fields.get(&key) == Some(&None) {
            continue;
        }
        match validate_field(&key, &value, SchemaMode::Patch)? {
            FieldOutcome::Set(validated) => {
                fields.insert(key, Some(validated));
            }
            FieldOutcome::Omit => {
                // Patch schema has no catching fields that produce undefined;
                // witcodeEndpointOrigin/normalization removals were handled above.
            }
        }
    }
    Ok(fields)
}

/// Validate the optional `expectedAccountSettings` CAS snapshot with
/// `appSettingsPatchSchema.parse` (no patch normalization on the upstream path).
pub fn validate_expected_account_settings(value: &Value) -> Result<PatchFields, SchemaError> {
    let object = value
        .as_object()
        .ok_or_else(|| SchemaError::new("Expected account settings must be an object"))?;
    let mut fields = PatchFields::new();
    for (key, raw) in object {
        if !is_patch_key(key) {
            continue;
        }
        match validate_field(key, raw, SchemaMode::Patch)? {
            FieldOutcome::Set(validated) => {
                fields.insert(key.clone(), Some(validated));
            }
            FieldOutcome::Omit => {}
        }
    }
    Ok(fields)
}

// ── Legacy account connection migration ─────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyTeamConnection {
    pub family: String,
    pub product_id: String,
    pub project_id: String,
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hi = *bytes.get(index + 1)?;
            let lo = *bytes.get(index + 2)?;
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            out.push((hex(hi)? << 4) | hex(lo)?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn split_legacy_team_parts(rest: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for part in rest.split(':') {
        parts.push(percent_decode(part)?.trim().to_string());
    }
    if parts.iter().any(String::is_empty) {
        return None;
    }
    Some(parts)
}

/// `needsLegacyAccountConnectionMigration`.
pub fn needs_legacy_account_connection_migration(value: &Value) -> bool {
    let Some(raw) = record_object(value) else {
        return false;
    };
    !raw.contains_key("providerFamilyConnectionSelections")
        && (raw.contains_key("modelProviderFamilySelectedKeys")
            || raw.contains_key("modelProviderFamilyModes"))
}

/// `readIncompleteLegacyTeamConnections`.
pub fn read_incomplete_legacy_team_connections(value: &Value) -> Vec<LegacyTeamConnection> {
    if !needs_legacy_account_connection_migration(value) {
        return Vec::new();
    }
    let raw = record_object(value).cloned().unwrap_or_default();
    let modes = raw
        .get("modelProviderFamilyModes")
        .and_then(record_object)
        .cloned()
        .unwrap_or_default();
    let keys = raw
        .get("modelProviderFamilySelectedKeys")
        .and_then(record_object)
        .cloned()
        .unwrap_or_default();
    let mut result = Vec::new();
    for family in ["zai", "bigmodel"] {
        if modes.get(family).and_then(Value::as_str) == Some("apiKey") {
            continue;
        }
        let prefix = format!("team-plan:builtin:{family}-coding-plan:");
        let key = keys
            .get(family)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        let Some(parts) = split_legacy_team_parts(rest) else {
            continue;
        };
        if parts.len() == 2 {
            result.push(LegacyTeamConnection {
                family: family.to_string(),
                product_id: parts[0].clone(),
                project_id: parts[1].clone(),
            });
        }
    }
    result
}

/// `migrateLegacyAccountConnectionSettings`.
pub fn migrate_legacy_account_connection_settings(value: &Value) -> Value {
    if !needs_legacy_account_connection_migration(value) {
        return value.clone();
    }
    let Some(raw) = record_object(value) else {
        return value.clone();
    };
    let modes = raw
        .get("modelProviderFamilyModes")
        .and_then(record_object)
        .cloned()
        .unwrap_or_default();
    let keys = raw
        .get("modelProviderFamilySelectedKeys")
        .and_then(record_object)
        .cloned()
        .unwrap_or_default();
    let mut selections = Map::new();
    for family in ["zai", "bigmodel"] {
        if modes.get(family).and_then(Value::as_str) == Some("apiKey") {
            continue;
        }
        let key = keys
            .get(family)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if key == format!("coding-plan:builtin:{family}-start-plan") {
            selections.insert(family.to_string(), json!({ "kind": "start-plan" }));
        } else if key == format!("coding-plan:builtin:{family}-coding-plan") {
            selections.insert(
                family.to_string(),
                json!({ "kind": "individual-coding-plan" }),
            );
        } else {
            let prefix = format!("team-plan:builtin:{family}-coding-plan:");
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            let Some(parts) = split_legacy_team_parts(rest) else {
                continue;
            };
            if parts.len() != 3 {
                continue;
            }
            selections.insert(
                family.to_string(),
                json!({
                    "kind": "team-coding-plan",
                    "productId": parts[0],
                    "organizationId": parts[1],
                    "projectId": parts[2],
                }),
            );
        }
    }
    let mut next = raw.clone();
    next.insert(
        "providerFamilyConnectionSelections".to_string(),
        Value::Object(selections),
    );
    Value::Object(next)
}

/// `shouldPersistSettingsMigrations` from `settingService.ts`.
pub fn should_persist_migrations(raw_value: &Value) -> bool {
    let Some(raw) = record_object(raw_value) else {
        return false;
    };
    let has_legacy_incompatible_locale = {
        let locale_incompatible = match raw.get("locale") {
            None => false,
            Some(Value::String(locale)) => locale != "zh-CN" && locale != "en-US",
            Some(_) => true,
        };
        let preference_incompatible = match raw.get("localePreference") {
            None => false,
            Some(Value::String(preference)) => {
                preference != "system" && preference != "zh-CN" && preference != "en-US"
            }
            Some(_) => true,
        };
        locale_incompatible || preference_incompatible
    };
    crate::wire::json_integer(
        raw.get("remoteBoundaryOnboardingVersion")
            .unwrap_or(&Value::Null),
    ) == Some(3)
        || has_legacy_incompatible_locale
        || (needs_legacy_account_connection_migration(raw_value)
            && read_incomplete_legacy_team_connections(raw_value).is_empty())
        || raw.get("closeToTrayOnWindowsMigrationInitialized") != Some(&Value::Bool(true))
        || raw.get("messageStreamShowReasoningMigrationInitialized") != Some(&Value::Bool(true))
        || crate::wire::json_integer(
            raw.get("taskAutoArchiveResetVersion")
                .unwrap_or(&Value::Null),
        ) != Some(1)
}

/// Compose the persisted `setting.json` object written by `writeSettingsAt`.
///
/// `migration_selection_id` mirrors the upstream optional migration argument:
/// `None` for regular writes, `Some(Some(id))` for a committed migration, and
/// `Some(None)` for a migration without a new selection id.
pub fn build_persisted_settings(
    raw: &Map<String, Value>,
    settings: &Map<String, Value>,
    commit_account_selection: bool,
    migration_selection_id: Option<Option<String>>,
) -> Map<String, Value> {
    let mut persisted = Map::new();
    for key in [
        "modelProviderFamilyModes",
        "modelProviderFamilySelectedKeys",
    ] {
        if let Some(value) = raw.get(key) {
            persisted.insert(key.to_string(), value.clone());
        }
    }
    for (key, value) in settings {
        persisted.insert(key.clone(), value.clone());
    }
    let locale = settings
        .get("locale")
        .and_then(Value::as_str)
        .unwrap_or("zh-CN");
    persisted.insert(
        "locale".to_string(),
        Value::String(to_zh_or_en_locale(locale).to_string()),
    );
    persisted.insert("uiLocale".to_string(), Value::String(locale.to_string()));
    if let Some(preference) = settings.get("localePreference") {
        if let Some(preference) = preference.as_str() {
            persisted.insert(
                "localePreference".to_string(),
                Value::String(to_legacy_locale_preference(preference).to_string()),
            );
            persisted.insert(
                "uiLocalePreference".to_string(),
                Value::String(preference.to_string()),
            );
        }
    }
    match migration_selection_id {
        Some(selection_id) => match selection_id {
            Some(id) => {
                persisted.insert("dataDirectorySelectionId".to_string(), Value::String(id));
            }
            None => {
                persisted.remove("dataDirectorySelectionId");
            }
        },
        None => {
            let same_base_dir = raw.get("dataBaseDir") == settings.get("dataBaseDir");
            if same_base_dir {
                if let Some(selection_id) = raw.get("dataDirectorySelectionId") {
                    if !selection_id.is_null() {
                        persisted
                            .insert("dataDirectorySelectionId".to_string(), selection_id.clone());
                    }
                }
            }
        }
    }
    if !commit_account_selection
        && !read_incomplete_legacy_team_connections(&Value::Object(raw.clone())).is_empty()
    {
        persisted.remove("providerFamilyConnectionSelections");
    }
    persisted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_cover_schema_defaults() {
        let settings = parse_settings(&json!({})).unwrap();
        assert_eq!(settings["locale"], "zh-CN");
        assert_eq!(settings["localePreference"], "system");
        assert_eq!(settings["recentProjects"], json!([]));
        assert_eq!(settings["enabledBuiltinAgentCliProviders"], json!(["glm"]));
        assert_eq!(settings["browserUseDefaultBrowser"], "iab");
        assert_eq!(settings["closeToTrayOnWindows"], true);
        assert_eq!(settings["toolSearchMode"], "off");
        assert_eq!(settings["taskAutoArchiveResetVersion"], 1);
        assert_eq!(
            settings["embeddedBrowserViewportPreference"]["viewport"]["width"],
            393
        );
    }

    #[test]
    fn patch_normalization_matches_upstream() {
        let fields = normalize_settings_patch(&json!({
            "locale": "ja-JP",
            "terminalFontFamily": "  Fira Code  ",
            "httpProxy": "   ",
            "integratedTerminalShell": { "mode": "auto" },
            "providerFamilyDomain": " zai ",
            "dynamicWorkflowMode": "",
            "unknownField": 1
        }))
        .unwrap();
        assert_eq!(fields.get("locale"), Some(&Some(json!("ja-JP"))));
        assert_eq!(fields.get("localePreference"), Some(&Some(json!("ja-JP"))));
        assert_eq!(
            fields.get("terminalFontFamily"),
            Some(&Some(json!("Fira Code")))
        );
        assert_eq!(fields.get("httpProxy"), Some(&None));
        assert_eq!(fields.get("integratedTerminalShell"), Some(&None));
        assert_eq!(
            fields.get("providerFamilyDomain"),
            Some(&Some(json!("zai")))
        );
        assert_eq!(fields.get("dynamicWorkflowMode"), Some(&None));
        assert!(!fields.contains_key("unknownField"));
    }

    #[test]
    fn legacy_account_connection_migration_maps_keys() {
        let raw = json!({
            "modelProviderFamilyModes": { "zai": "codingPlan", "bigmodel": "apiKey" },
            "modelProviderFamilySelectedKeys": {
                "zai": "coding-plan:builtin:zai-start-plan",
                "bigmodel": "coding-plan:builtin:bigmodel-coding-plan"
            }
        });
        assert!(needs_legacy_account_connection_migration(&raw));
        assert!(read_incomplete_legacy_team_connections(&raw).is_empty());
        let migrated = migrate_legacy_account_connection_settings(&raw);
        assert_eq!(
            migrated["providerFamilyConnectionSelections"],
            json!({ "zai": { "kind": "start-plan" } })
        );
        let incomplete = json!({
            "closeToTrayOnWindowsMigrationInitialized": true,
            "messageStreamShowReasoningMigrationInitialized": true,
            "taskAutoArchiveResetVersion": 1,
            "modelProviderFamilyModes": {},
            "modelProviderFamilySelectedKeys": {
                "zai": "team-plan:builtin:zai-coding-plan:prod%201:proj%202"
            }
        });
        assert_eq!(
            read_incomplete_legacy_team_connections(&incomplete).len(),
            1
        );
        assert!(!should_persist_migrations(&incomplete));
    }

    #[test]
    fn persisted_locale_fields_roundtrip() {
        let settings = parse_settings(&json!({ "locale": "ja-JP" })).unwrap();
        let persisted = build_persisted_settings(&Map::new(), &settings, false, None);
        assert_eq!(persisted["locale"], "en-US");
        assert_eq!(persisted["localePreference"], "en-US");
        assert_eq!(persisted["uiLocale"], "ja-JP");
        assert_eq!(persisted["uiLocalePreference"], "ja-JP");
        let reparsed = parse_settings(&Value::Object(persisted)).unwrap();
        assert_eq!(reparsed["locale"], "ja-JP");
        assert_eq!(reparsed["localePreference"], "ja-JP");
        assert!(!reparsed.contains_key("uiLocale"));
    }

    #[test]
    fn web_search_endpoint_validates_url_trims_and_clears() {
        // Absent by default: WebSearch stays fail-closed.
        assert!(parse_settings(&json!({}))
            .unwrap()
            .get("webSearchEndpoint")
            .is_none());

        let parsed = parse_settings(&json!({
            "webSearchEndpoint": "  https://search.example.com/v1/search?engine=witcode  "
        }))
        .unwrap();
        assert_eq!(
            parsed["webSearchEndpoint"],
            json!("https://search.example.com/v1/search?engine=witcode")
        );

        // Patch normalization trims; blank clears the key (property removal).
        let fields = normalize_settings_patch(&json!({
            "webSearchEndpoint": "  http://127.0.0.1:8080/search  "
        }))
        .unwrap();
        assert_eq!(
            fields.get("webSearchEndpoint"),
            Some(&Some(json!("http://127.0.0.1:8080/search")))
        );
        for blank in ["", "   ", "\t\n"] {
            let fields = normalize_settings_patch(&json!({ "webSearchEndpoint": blank })).unwrap();
            assert_eq!(
                fields.get("webSearchEndpoint"),
                Some(&None),
                "blank clears: {blank:?}"
            );
        }
        assert!(normalize_settings_patch(&json!({ "webSearchEndpoint": 42 })).is_err());

        // Invalid values are rejected in both full and patch modes.
        let too_long = format!("https://example.com/{}", "a".repeat(2100));
        for bad in [
            json!("not a url"),
            json!("ftp://example.com/search"),
            json!("file:///etc/passwd"),
            json!("https://example.com/\nInjected: 1"),
            json!("https://user:secret@example.com/search"),
            json!("https://"),
            json!(too_long),
        ] {
            assert!(
                parse_settings(&json!({ "webSearchEndpoint": bad.clone() })).is_err(),
                "full schema must reject {bad:?}"
            );
            assert!(
                normalize_settings_patch(&json!({ "webSearchEndpoint": bad.clone() })).is_err(),
                "patch schema must reject {bad:?}"
            );
        }
        assert!(is_settings_key("webSearchEndpoint"));
        assert!(is_patch_key("webSearchEndpoint"));
    }

    #[test]
    fn web_search_aggregate_defaults_cover_enabled_timeout_proxy_and_engines() {
        let settings = parse_settings(&json!({})).unwrap();
        assert_eq!(settings["webSearchAggregateEnabled"], json!(true));
        assert_eq!(
            settings["webSearchAggregateTimeoutMs"],
            json!(WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS)
        );
        assert_eq!(settings["webSearchAggregateProxyMode"], json!("auto"));
        assert_eq!(
            settings["webSearchAggregateEngines"],
            json!(WEB_SEARCH_AGGREGATE_DEFAULT_ENGINES)
        );
        assert!(settings.get("webSearchAggregateProxyUrl").is_none());
        for key in [
            "webSearchAggregateEnabled",
            "webSearchAggregateTimeoutMs",
            "webSearchAggregateProxyMode",
            "webSearchAggregateProxyUrl",
            "webSearchAggregateEngines",
        ] {
            assert!(is_settings_key(key), "{key}");
            assert!(is_patch_key(key), "{key}");
        }
    }

    #[test]
    fn web_search_aggregate_timeout_falls_back_to_default() {
        for bad in [
            json!(0),
            json!(999),
            json!(60_001),
            json!(-1),
            json!("15000"),
            json!(15_000.5),
            json!(null),
        ] {
            let settings =
                parse_settings(&json!({ "webSearchAggregateTimeoutMs": bad.clone() })).unwrap();
            assert_eq!(
                settings["webSearchAggregateTimeoutMs"],
                json!(WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS),
                "{bad:?}"
            );
            let fields =
                normalize_settings_patch(&json!({ "webSearchAggregateTimeoutMs": bad.clone() }))
                    .unwrap();
            assert_eq!(
                fields.get("webSearchAggregateTimeoutMs"),
                Some(&Some(json!(WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS))),
                "{bad:?}"
            );
        }
        for good in [1_000, 15_000, 60_000] {
            let settings = parse_settings(&json!({ "webSearchAggregateTimeoutMs": good })).unwrap();
            assert_eq!(settings["webSearchAggregateTimeoutMs"], json!(good));
        }
    }

    #[test]
    fn web_search_aggregate_engines_drop_invalid_items_and_restore_defaults() {
        let settings = parse_settings(&json!({
            "webSearchAggregateEngines": ["bing", "nope", "bing", 42, "ddg", "so360"]
        }))
        .unwrap();
        assert_eq!(
            settings["webSearchAggregateEngines"],
            json!(["bing", "ddg"])
        );
        for empty in [json!([]), json!(["nope", 1, null])] {
            let settings = parse_settings(&json!({ "webSearchAggregateEngines": empty })).unwrap();
            assert_eq!(
                settings["webSearchAggregateEngines"],
                json!(WEB_SEARCH_AGGREGATE_DEFAULT_ENGINES)
            );
        }
        assert!(parse_settings(&json!({ "webSearchAggregateEngines": "baidu" })).is_err());
        assert!(normalize_settings_patch(&json!({ "webSearchAggregateEngines": {} })).is_err());
    }

    #[test]
    fn web_search_aggregate_proxy_settings_validate_trim_and_clear() {
        for mode in ["auto", "off", "manual"] {
            let settings = parse_settings(&json!({ "webSearchAggregateProxyMode": mode })).unwrap();
            assert_eq!(settings["webSearchAggregateProxyMode"], json!(mode));
        }
        assert!(parse_settings(&json!({ "webSearchAggregateProxyMode": "system" })).is_err());
        assert!(normalize_settings_patch(&json!({ "webSearchAggregateProxyMode": 1 })).is_err());

        let parsed = parse_settings(&json!({
            "webSearchAggregateProxyUrl": "  http://127.0.0.1:7890  "
        }))
        .unwrap();
        assert_eq!(
            parsed["webSearchAggregateProxyUrl"],
            json!("http://127.0.0.1:7890")
        );
        for blank in ["", "   ", "\t"] {
            let fields =
                normalize_settings_patch(&json!({ "webSearchAggregateProxyUrl": blank })).unwrap();
            assert_eq!(
                fields.get("webSearchAggregateProxyUrl"),
                Some(&None),
                "{blank:?}"
            );
        }
        let too_long = format!("https://example.com/{}", "a".repeat(2100));
        for bad in [
            json!("not a url"),
            json!("socks5://127.0.0.1:1080"),
            json!("file:///etc/passwd"),
            json!("https://user:secret@example.com/proxy"),
            json!(too_long),
            json!(42),
        ] {
            assert!(
                parse_settings(&json!({ "webSearchAggregateProxyUrl": bad.clone() })).is_err(),
                "{bad:?}"
            );
            assert!(
                normalize_settings_patch(&json!({ "webSearchAggregateProxyUrl": bad.clone() }))
                    .is_err(),
                "{bad:?}"
            );
        }
        assert!(parse_settings(&json!({ "webSearchAggregateEnabled": "yes" })).is_err());
    }
}
