//! Pure argument parsing for the G8 B1–B3 embedded-browser platform bridge methods.
//!
//! The parsed [`BrowserAction`]s carry only validated Rust values; all Tauri/engine work lives in
//! [`super::BrowserManager`], so argument shapes and error messages stay unit-testable without a
//! running WebView2 runtime.

use std::collections::HashSet;

use serde_json::{Map, Value};
use witcode_browser::permissions::SitePermissionInput;
use witcode_browser::tabs::ViewportSize;
use witcode_browser_webview2::{SurfaceScaleMode, ViewportMode};

/// Platform method names implemented by this module (G8 B1 core set + B2 residency + B3
/// permissions/preview + S5 surface/data/extension methods).
pub const BROWSER_METHODS: [&str; 28] = [
    "browserViewRestoreTabs",
    "browserViewReportResidency",
    "browserViewUpdateViewport",
    "browserViewAttachGuest",
    "browserViewDetachGuest",
    "browserViewLoadUrl",
    "browserViewCloseTab",
    "captureBrowserGuestPage",
    "browserViewPromoteDraftTabs",
    "browserViewSuspendReady",
    "browserViewEnsureResident",
    "resolveEmbeddedBrowserPermissionPrompt",
    "getEmbeddedBrowserSitePermissions",
    "setEmbeddedBrowserSitePermission",
    "resetEmbeddedBrowserSitePermission",
    "clearEmbeddedBrowserSitePermissions",
    "resolveBrowserPreviewSource",
    "signBrowserPreviewUrl",
    "browserViewScreenshotSurfaceReady",
    "importChromeBrowserData",
    "clearEmbeddedBrowserData",
    "openChromeExtensionDirectory",
    "openBrowserExtensionsPage",
    "browserViewGoBack",
    "browserViewGoForward",
    "browserViewReload",
    "browserViewStop",
    "browserViewGetViewState",
];

/// Maximum number of tab ids accepted by `browserViewPromoteDraftTabs` in one call.
const MAX_PROMOTE_TAB_IDS: usize = 64;
/// Maximum character count for a single tab id accepted by `browserViewPromoteDraftTabs`.
const MAX_TAB_ID_CHARS: usize = 128;
/// Maximum character count for a `witcode-html://` preview URL accepted by `resolveBrowserPreviewSource`.
const MAX_PREVIEW_URL_CHARS: usize = 8192;
/// Maximum character count for a permission prompt `requestId`.
const MAX_PROMPT_REQUEST_ID_CHARS: usize = 128;
/// Maximum character count for a `share-screen` `sourceId` / `select-device` `deviceId`.
const MAX_PROMPT_SELECTION_ID_CHARS: usize = 512;
/// Maximum character count for a site permission `origin`.
const MAX_SITE_ORIGIN_CHARS: usize = 2048;
/// Maximum character count for a site permission key (`PermissionKey` limit is 64).
const MAX_SITE_PERMISSION_CHARS: usize = 64;

/// Tri-state string field used by `browserViewReportResidency`: an absent key leaves the stored
/// value untouched, `null` clears it, and a string updates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NullableField {
    Absent,
    Null,
    Value(String),
}

impl NullableField {
    /// Converts to the host's `Option<String>` update semantic (`Some("")` clears the value).
    pub fn into_host_update(self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Null => Some(String::new()),
            Self::Value(value) => Some(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTabsArgs {
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidencyArgs {
    pub tab_id: String,
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub selected: bool,
    pub visible: bool,
    pub current_task: bool,
    pub loading: bool,
    pub restore_url: NullableField,
    pub title: NullableField,
    pub favicon_url: NullableField,
}

/// Placeholder `<webview>` geometry reported by the renderer (CSS px relative to the window's
/// webview viewport). This is a B1 bridge extension field accepted alongside `viewport`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaceholderRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateViewportArgs {
    pub tab_id: String,
    /// `None` = key absent (geometry-only update); `Some(None)` = `null` (natural viewport);
    /// `Some(Some(size))` = free-size viewport.
    pub viewport: Option<Option<ViewportSize>>,
    pub rect: Option<PlaceholderRect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachGuestArgs {
    pub key: String,
    pub web_contents_id: i64,
    pub active: bool,
    pub workspace_key: Option<String>,
    pub remote_session_id: Option<String>,
    pub session_id: Option<String>,
    pub residency_generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignPreviewUrlArgs {
    pub workspace_root: String,
    pub file_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteDraftTabsArgs {
    pub tab_ids: Vec<String>,
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendReadyArgs {
    pub tab_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureResidentArgs {
    pub tab_id: String,
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipArgs {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
}

/// Resolution action returned by the renderer for an embedded-browser permission prompt
/// (`EmbeddedBrowserPermissionResolution`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionPromptAction {
    AllowAlways,
    AllowSession,
    BlockAlways,
    Dismiss,
    Cancel,
    ShareScreen { source_id: String },
    SelectDevice { device_id: String },
}

/// A validated `resolveEmbeddedBrowserPermissionPrompt` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvePermissionPromptArgs {
    pub request_id: String,
    pub action: PermissionPromptAction,
}

/// Parsed `resolveEmbeddedBrowserPermissionPrompt` payload. Malformed/unknown/incomplete payloads
/// are silently ignored (`Ok(Null)` with a warning) instead of erroring the invoke, matching the
/// upstream `parseEmbeddedBrowserPermissionResolveRequest` + `registerResolveListener` behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionPromptResolveArgs {
    Resolved(ResolvePermissionPromptArgs),
    Ignored { reason: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitePermissionSetArgs {
    pub origin: String,
    pub permission: String,
    pub state: SitePermissionInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitePermissionResetArgs {
    pub origin: String,
}

/// Cleared embedded-browser data scope for `clearEmbeddedBrowserData`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedDataClearMode {
    Cache,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearEmbeddedDataArgs {
    pub mode: EmbeddedDataClearMode,
}

/// Options for `importChromeBrowserData` (never persisted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportChromeDataArgs {
    pub allow_elevated_chrome_decryption: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionBrowser {
    Chrome,
    Edge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenBrowserExtensionsPageArgs {
    pub browser: ExtensionBrowser,
}

/// Validated `browserViewScreenshotSurfaceReady` acknowledgement payload.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenshotSurfaceReadyArgs {
    pub request_id: String,
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub tab_id: String,
    pub browser_id: String,
    pub browser_generation: u64,
    pub web_contents_id: i64,
    pub viewport: ViewportSize,
    pub viewport_mode: Option<ViewportMode>,
    pub surface_scale_mode: Option<SurfaceScaleMode>,
    pub timeout_ms: Option<u64>,
    pub surface_scale: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BrowserAction {
    RestoreTabs(RestoreTabsArgs),
    ReportResidency(ResidencyArgs),
    UpdateViewport(UpdateViewportArgs),
    AttachGuest(AttachGuestArgs),
    DetachGuest {
        key: String,
        web_contents_id: i64,
    },
    LoadUrl {
        web_contents_id: i64,
        url: String,
    },
    GoBack {
        web_contents_id: i64,
    },
    GoForward {
        web_contents_id: i64,
    },
    Reload {
        web_contents_id: i64,
    },
    Stop {
        web_contents_id: i64,
    },
    GetViewState {
        web_contents_id: i64,
    },
    CloseTab {
        tab_id: String,
        workspace_key: String,
        remote_session_id: Option<String>,
        session_id: String,
    },
    CaptureGuestPage {
        web_contents_id: i64,
        clip: Option<ClipArgs>,
    },
    PromoteDraftTabs(PromoteDraftTabsArgs),
    SuspendReady(SuspendReadyArgs),
    EnsureResident(EnsureResidentArgs),
    ResolvePermissionPrompt(PermissionPromptResolveArgs),
    GetSitePermissions,
    SetSitePermission(SitePermissionSetArgs),
    ResetSitePermission(SitePermissionResetArgs),
    ClearSitePermissions,
    ResolvePreviewSource {
        url: String,
    },
    SignPreviewUrl(SignPreviewUrlArgs),
    ScreenshotSurfaceReady(ScreenshotSurfaceReadyArgs),
    ClearEmbeddedData(ClearEmbeddedDataArgs),
    ImportChromeData(ImportChromeDataArgs),
    OpenBrowserExtensionsPage(OpenBrowserExtensionsPageArgs),
    OpenChromeExtensionDirectory,
}

fn object_arg<'a>(args: &'a [Value], method: &str) -> Result<&'a Map<String, Value>, String> {
    match args.first() {
        Some(Value::Object(map)) => Ok(map),
        Some(Value::Null) | None => Err(format!(
            "invalid arguments for {method}: missing payload object"
        )),
        Some(_) => Err(format!(
            "invalid arguments for {method}: expected an object"
        )),
    }
}

fn invalid(method: &str, detail: impl AsRef<str>) -> String {
    format!("invalid arguments for {method}: {}", detail.as_ref())
}

fn required_string_in(map: &Map<String, Value>, method: &str, key: &str) -> Result<String, String> {
    match map.get(key) {
        Some(Value::String(value)) => {
            if value.trim().is_empty() {
                Err(invalid(method, format!("{key} must not be empty")))
            } else {
                Ok(value.clone())
            }
        }
        Some(_) => Err(invalid(method, format!("{key} must be a string"))),
        None => Err(invalid(method, format!("missing {key}"))),
    }
}

fn optional_string_in(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid(method, format!("{key} must be a string"))),
    }
}

fn nullable_string_in(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
) -> Result<NullableField, String> {
    match map.get(key) {
        None => Ok(NullableField::Absent),
        Some(Value::Null) => Ok(NullableField::Null),
        Some(Value::String(value)) => Ok(NullableField::Value(value.clone())),
        Some(_) => Err(invalid(method, format!("{key} must be a string or null"))),
    }
}

fn required_bool_in(map: &Map<String, Value>, method: &str, key: &str) -> Result<bool, String> {
    match map.get(key) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(method, format!("{key} must be a boolean"))),
        None => Err(invalid(method, format!("missing {key}"))),
    }
}

fn optional_bool_in(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
) -> Result<Option<bool>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(method, format!("{key} must be a boolean"))),
    }
}

fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value)
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value).ok()
            } else if let Some(value) = number.as_f64() {
                if value.is_finite()
                    && value.fract() == 0.0
                    && value >= i64::MIN as f64
                    && value <= i64::MAX as f64
                {
                    Some(value as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn required_i64_in(map: &Map<String, Value>, method: &str, key: &str) -> Result<i64, String> {
    match map.get(key) {
        Some(value) => {
            integer_of(value).ok_or_else(|| invalid(method, format!("{key} must be an integer")))
        }
        None => Err(invalid(method, format!("missing {key}"))),
    }
}

fn optional_u64_in(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
) -> Result<Option<u64>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match integer_of(value) {
            Some(integer) if integer >= 0 => Ok(Some(integer as u64)),
            _ => Err(invalid(
                method,
                format!("{key} must be a non-negative integer"),
            )),
        },
    }
}

fn required_u64_in(map: &Map<String, Value>, method: &str, key: &str) -> Result<u64, String> {
    match map.get(key) {
        Some(value) => match integer_of(value) {
            Some(integer) if integer >= 0 => Ok(integer as u64),
            _ => Err(invalid(
                method,
                format!("{key} must be a non-negative integer"),
            )),
        },
        None => Err(invalid(method, format!("missing {key}"))),
    }
}

fn parse_promote_tab_ids(map: &Map<String, Value>, method: &str) -> Result<Vec<String>, String> {
    let Some(value) = map.get("tabIds") else {
        return Err(invalid(method, "missing tabIds"));
    };
    let Value::Array(items) = value else {
        return Err(invalid(method, "tabIds must be an array"));
    };
    if items.is_empty() {
        return Err(invalid(method, "tabIds must not be empty"));
    }
    if items.len() > MAX_PROMOTE_TAB_IDS {
        return Err(invalid(
            method,
            format!("tabIds must contain at most {MAX_PROMOTE_TAB_IDS} entries"),
        ));
    }
    let mut ids = Vec::with_capacity(items.len());
    let mut seen = HashSet::new();
    for item in items {
        let Value::String(id) = item else {
            return Err(invalid(method, "tabIds entries must be strings"));
        };
        if id.trim().is_empty() {
            return Err(invalid(method, "tabIds entries must not be empty"));
        }
        if id.chars().count() > MAX_TAB_ID_CHARS {
            return Err(invalid(
                method,
                format!("tabIds entries must be at most {MAX_TAB_ID_CHARS} characters"),
            ));
        }
        if seen.insert(id.clone()) {
            ids.push(id.clone());
        }
    }
    Ok(ids)
}

fn finite_f64_of(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        _ => None,
    }
}

fn required_f64_field(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
    label: &str,
) -> Result<f64, String> {
    match map.get(key) {
        Some(value) => finite_f64_of(value)
            .ok_or_else(|| invalid(method, format!("{label} must be a finite number"))),
        None => Err(invalid(method, format!("missing {label}"))),
    }
}

fn required_i64_field(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
    label: &str,
) -> Result<i64, String> {
    match map.get(key) {
        Some(value) => {
            integer_of(value).ok_or_else(|| invalid(method, format!("{label} must be an integer")))
        }
        None => Err(invalid(method, format!("missing {label}"))),
    }
}

fn required_bool_field(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
    label: &str,
) -> Result<bool, String> {
    match map.get(key) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(method, format!("{label} must be a boolean"))),
        None => Err(invalid(method, format!("missing {label}"))),
    }
}

fn parse_viewport_size(value: &Value, method: &str, field: &str) -> Result<ViewportSize, String> {
    let Value::Object(map) = value else {
        return Err(invalid(
            method,
            format!("{field} must be an object or null"),
        ));
    };
    let width = required_i64_field(map, method, "width", &format!("{field}.width"))?;
    let height = required_i64_field(map, method, "height", &format!("{field}.height"))?;
    let width = u32::try_from(width)
        .map_err(|_| invalid(method, format!("{field}.width is out of range")))?;
    let height = u32::try_from(height)
        .map_err(|_| invalid(method, format!("{field}.height is out of range")))?;
    Ok(ViewportSize { width, height })
}

fn parse_placeholder_rect(
    map: &Map<String, Value>,
    method: &str,
) -> Result<Option<PlaceholderRect>, String> {
    let rect = match map.get("rect") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(rect)) => rect,
        Some(_) => return Err(invalid(method, "rect must be an object or null")),
    };
    let x = required_f64_field(rect, method, "x", "rect.x")?;
    let y = required_f64_field(rect, method, "y", "rect.y")?;
    let width = required_f64_field(rect, method, "width", "rect.width")?;
    let height = required_f64_field(rect, method, "height", "rect.height")?;
    if width < 0.0 || height < 0.0 {
        return Err(invalid(
            method,
            "rect width and height must not be negative",
        ));
    }
    let visible = match rect.get("visible") {
        None | Some(Value::Null) => true,
        Some(_) => required_bool_field(rect, method, "visible", "rect.visible")?,
    };
    Ok(Some(PlaceholderRect {
        x,
        y,
        width,
        height,
        visible,
    }))
}

fn parse_clip(map: &Map<String, Value>, method: &str) -> Result<Option<ClipArgs>, String> {
    let clip = match map.get("clip") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(clip)) => clip,
        Some(_) => return Err(invalid(method, "clip must be an object")),
    };
    Ok(Some(ClipArgs {
        x: required_f64_field(clip, method, "x", "clip.x")?,
        y: required_f64_field(clip, method, "y", "clip.y")?,
        width: required_f64_field(clip, method, "width", "clip.width")?,
        height: required_f64_field(clip, method, "height", "clip.height")?,
        viewport_width: required_f64_field(clip, method, "viewportWidth", "clip.viewportWidth")?,
        viewport_height: required_f64_field(clip, method, "viewportHeight", "clip.viewportHeight")?,
    }))
}

fn required_bounded_text_in(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
    max_chars: usize,
) -> Result<String, String> {
    let value = required_string_in(map, method, key)?;
    if value.chars().count() > max_chars {
        return Err(invalid(
            method,
            format!("{key} must be at most {max_chars} characters"),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(invalid(
            method,
            format!("{key} must not contain control characters"),
        ));
    }
    Ok(value)
}

fn selection_id_in(map: &Map<String, Value>, key: &str) -> Option<String> {
    let value = map.get(key)?.as_str()?;
    if value.trim().is_empty()
        || value.chars().count() > MAX_PROMPT_SELECTION_ID_CHARS
        || value.chars().any(char::is_control)
    {
        return None;
    }
    Some(value.to_owned())
}

fn parse_permission_prompt_resolve(map: &Map<String, Value>) -> PermissionPromptResolveArgs {
    let ignored = |reason: &'static str| PermissionPromptResolveArgs::Ignored { reason };
    let Some(request_id) = map.get("requestId").and_then(Value::as_str) else {
        return ignored("missing or non-string requestId");
    };
    if request_id.trim().is_empty()
        || request_id.chars().count() > MAX_PROMPT_REQUEST_ID_CHARS
        || request_id.chars().any(char::is_control)
    {
        return ignored("invalid requestId");
    }
    let Some(Value::Object(resolution)) = map.get("resolution") else {
        return ignored("missing or non-object resolution");
    };
    let Some(action) = resolution.get("action").and_then(Value::as_str) else {
        return ignored("missing or non-string resolution.action");
    };
    let action = match action {
        "allow-always" => PermissionPromptAction::AllowAlways,
        "allow-session" => PermissionPromptAction::AllowSession,
        "block-always" => PermissionPromptAction::BlockAlways,
        "dismiss" => PermissionPromptAction::Dismiss,
        "cancel" => PermissionPromptAction::Cancel,
        "share-screen" => match selection_id_in(resolution, "sourceId") {
            Some(source_id) => PermissionPromptAction::ShareScreen { source_id },
            None => return ignored("share-screen requires a non-empty sourceId"),
        },
        "select-device" => match selection_id_in(resolution, "deviceId") {
            Some(device_id) => PermissionPromptAction::SelectDevice { device_id },
            None => return ignored("select-device requires a non-empty deviceId"),
        },
        _ => return ignored("unknown resolution action"),
    };
    PermissionPromptResolveArgs::Resolved(ResolvePermissionPromptArgs {
        request_id: request_id.to_owned(),
        action,
    })
}

fn parse_site_permission_set(
    map: &Map<String, Value>,
    method: &str,
) -> Result<SitePermissionSetArgs, String> {
    let origin = required_bounded_text_in(map, method, "origin", MAX_SITE_ORIGIN_CHARS)?;
    let permission =
        required_bounded_text_in(map, method, "permission", MAX_SITE_PERMISSION_CHARS)?;
    let state_raw = required_string_in(map, method, "state")?;
    let state = SitePermissionInput::parse(&state_raw)
        .map_err(|_| invalid(method, "state must be \"allow\", \"deny\", or \"ask\""))?;
    Ok(SitePermissionSetArgs {
        origin,
        permission,
        state,
    })
}

fn parse_resolve_preview_source(args: &[Value], method: &str) -> Result<BrowserAction, String> {
    let Some(value) = args.first() else {
        return Err(invalid(method, "missing url"));
    };
    let Value::String(url) = value else {
        return Err(invalid(method, "url must be a string"));
    };
    if url.chars().count() > MAX_PREVIEW_URL_CHARS {
        return Err(invalid(
            method,
            format!("url must be at most {MAX_PREVIEW_URL_CHARS} characters"),
        ));
    }
    if url.chars().any(char::is_control) {
        return Err(invalid(method, "url must not contain control characters"));
    }
    Ok(BrowserAction::ResolvePreviewSource { url: url.clone() })
}

fn parse_sign_preview_url(args: &[Value], method: &str) -> Result<BrowserAction, String> {
    let map = object_arg(args, method)?;
    let workspace_root =
        required_bounded_text_in(map, method, "workspaceRoot", MAX_PREVIEW_URL_CHARS)?;
    let file_path = required_bounded_text_in(map, method, "filePath", MAX_PREVIEW_URL_CHARS)?;
    Ok(BrowserAction::SignPreviewUrl(SignPreviewUrlArgs {
        workspace_root,
        file_path,
    }))
}

fn parse_clear_embedded_data(args: &[Value], method: &str) -> Result<BrowserAction, String> {
    let raw = match args.first() {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Object(map)) => match map.get("mode") {
            Some(Value::String(value)) => value.clone(),
            Some(_) => return Err(invalid(method, "mode must be a string")),
            None => return Err(invalid(method, "missing mode")),
        },
        None | Some(Value::Null) => return Err(invalid(method, "missing mode")),
        Some(_) => return Err(invalid(method, "mode must be a string")),
    };
    let mode = match raw.as_str() {
        "cache" => EmbeddedDataClearMode::Cache,
        "all" => EmbeddedDataClearMode::All,
        _ => return Err(invalid(method, "mode must be \"cache\" or \"all\"")),
    };
    Ok(BrowserAction::ClearEmbeddedData(ClearEmbeddedDataArgs {
        mode,
    }))
}

fn parse_import_chrome_data(args: &[Value], method: &str) -> Result<BrowserAction, String> {
    let mut allow_elevated_chrome_decryption = false;
    match args.first() {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => match map.get("allowElevatedChromeDecryption") {
            None | Some(Value::Null) => {}
            Some(Value::Bool(value)) => allow_elevated_chrome_decryption = *value,
            Some(_) => {
                return Err(invalid(
                    method,
                    "allowElevatedChromeDecryption must be a boolean",
                ))
            }
        },
        Some(_) => return Err(invalid(method, "expected an object")),
    }
    Ok(BrowserAction::ImportChromeData(ImportChromeDataArgs {
        allow_elevated_chrome_decryption,
    }))
}

fn parse_open_browser_extensions_page(
    args: &[Value],
    method: &str,
) -> Result<BrowserAction, String> {
    let raw = match args.first() {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Object(map)) => match map.get("browser") {
            Some(Value::String(value)) => value.clone(),
            Some(_) => return Err(invalid(method, "browser must be a string")),
            None => return Err(invalid(method, "missing browser")),
        },
        None | Some(Value::Null) => return Err(invalid(method, "missing browser")),
        Some(_) => return Err(invalid(method, "browser must be a string")),
    };
    let browser = match raw.as_str() {
        "chrome" => ExtensionBrowser::Chrome,
        "edge" => ExtensionBrowser::Edge,
        _ => return Err(invalid(method, "browser must be \"chrome\" or \"edge\"")),
    };
    Ok(BrowserAction::OpenBrowserExtensionsPage(
        OpenBrowserExtensionsPageArgs { browser },
    ))
}

fn parse_screenshot_surface_ready(
    map: &Map<String, Value>,
    method: &str,
) -> Result<BrowserAction, String> {
    let request_id =
        required_bounded_text_in(map, method, "requestId", MAX_PROMPT_REQUEST_ID_CHARS)?;
    let workspace_key = required_string_in(map, method, "workspaceKey")?;
    let remote_session_id = optional_string_in(map, method, "remoteSessionId")?;
    let session_id = required_string_in(map, method, "sessionId")?;
    let tab_id = required_string_in(map, method, "tabId")?;
    let browser_id = required_string_in(map, method, "browserId")?;
    let browser_generation = required_u64_in(map, method, "browserGeneration")?;
    let web_contents_id = required_i64_in(map, method, "webContentsId")?;
    if web_contents_id <= 0 {
        return Err(invalid(method, "webContentsId must be a positive integer"));
    }
    let viewport_value = map
        .get("viewport")
        .ok_or_else(|| invalid(method, "missing viewport"))?;
    let viewport = parse_viewport_size(viewport_value, method, "viewport")?;
    if viewport.width == 0 || viewport.height == 0 {
        return Err(invalid(method, "viewport must be positive"));
    }
    let viewport_mode = match map.get("viewportMode") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => match value.as_str() {
            "natural" => Some(ViewportMode::Natural),
            "emulated" => Some(ViewportMode::Emulated),
            _ => {
                return Err(invalid(
                    method,
                    "viewportMode must be \"natural\" or \"emulated\"",
                ))
            }
        },
        Some(_) => return Err(invalid(method, "viewportMode must be a string")),
    };
    let surface_scale_mode = match map.get("surfaceScaleMode") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => match value.as_str() {
            "current" => Some(SurfaceScaleMode::Current),
            "unscaled" => Some(SurfaceScaleMode::Unscaled),
            _ => {
                return Err(invalid(
                    method,
                    "surfaceScaleMode must be \"current\" or \"unscaled\"",
                ))
            }
        },
        Some(_) => return Err(invalid(method, "surfaceScaleMode must be a string")),
    };
    let timeout_ms = optional_u64_in(map, method, "timeoutMs")?;
    let surface_scale = required_f64_field(map, method, "surfaceScale", "surfaceScale")?;
    Ok(BrowserAction::ScreenshotSurfaceReady(
        ScreenshotSurfaceReadyArgs {
            request_id,
            workspace_key,
            remote_session_id,
            session_id,
            tab_id,
            browser_id,
            browser_generation,
            web_contents_id,
            viewport,
            viewport_mode,
            surface_scale_mode,
            timeout_ms,
            surface_scale,
        },
    ))
}

/// Shared `webContentsId` validation for the navigation-history methods (same 1..=i64::MAX
/// constraint as `browserViewLoadUrl`).
fn parse_positive_web_contents_id(map: &Map<String, Value>, method: &str) -> Result<i64, String> {
    let web_contents_id = required_i64_in(map, method, "webContentsId")?;
    if web_contents_id <= 0 {
        return Err(invalid(method, "webContentsId must be a positive integer"));
    }
    Ok(web_contents_id)
}

/// Parses `method` if it is one of [`BROWSER_METHODS`]; returns `None` for any other method so
/// the caller can fall through to the canonical `Platform method not implemented` error.
pub fn parse_browser_action(method: &str, args: &[Value]) -> Option<Result<BrowserAction, String>> {
    if !BROWSER_METHODS.contains(&method) {
        return None;
    }
    Some(parse_known_method(method, args))
}

fn parse_known_method(method: &str, args: &[Value]) -> Result<BrowserAction, String> {
    // No-argument (and positional string) methods do not take a payload object.
    match method {
        "getEmbeddedBrowserSitePermissions" => return Ok(BrowserAction::GetSitePermissions),
        "clearEmbeddedBrowserSitePermissions" => return Ok(BrowserAction::ClearSitePermissions),
        "openChromeExtensionDirectory" => return Ok(BrowserAction::OpenChromeExtensionDirectory),
        "clearEmbeddedBrowserData" => return parse_clear_embedded_data(args, method),
        "importChromeBrowserData" => return parse_import_chrome_data(args, method),
        "openBrowserExtensionsPage" => return parse_open_browser_extensions_page(args, method),
        "resolveBrowserPreviewSource" => {
            return parse_resolve_preview_source(args, method);
        }
        "signBrowserPreviewUrl" => {
            return parse_sign_preview_url(args, method);
        }
        // Malformed non-object payloads are silently ignored (the renderer contract treats
        // resolve as void / `Ok(Null)`) without touching pending prompts.
        "resolveEmbeddedBrowserPermissionPrompt" => {
            let map = match args.first() {
                Some(Value::Object(map)) => map,
                _ => {
                    return Ok(BrowserAction::ResolvePermissionPrompt(
                        PermissionPromptResolveArgs::Ignored {
                            reason: "non-object payload",
                        },
                    ));
                }
            };
            return Ok(BrowserAction::ResolvePermissionPrompt(
                parse_permission_prompt_resolve(map),
            ));
        }
        _ => {}
    }
    let map = object_arg(args, method)?;
    match method {
        "browserViewRestoreTabs" => Ok(BrowserAction::RestoreTabs(RestoreTabsArgs {
            workspace_key: required_string_in(map, method, "workspaceKey")?,
            remote_session_id: optional_string_in(map, method, "remoteSessionId")?,
            session_id: optional_string_in(map, method, "sessionId")?,
        })),
        "browserViewReportResidency" => Ok(BrowserAction::ReportResidency(ResidencyArgs {
            tab_id: required_string_in(map, method, "tabId")?,
            workspace_key: required_string_in(map, method, "workspaceKey")?,
            remote_session_id: optional_string_in(map, method, "remoteSessionId")?,
            session_id: required_string_in(map, method, "sessionId")?,
            selected: required_bool_in(map, method, "selected")?,
            visible: required_bool_in(map, method, "visible")?,
            current_task: required_bool_in(map, method, "currentTask")?,
            loading: required_bool_in(map, method, "loading")?,
            restore_url: nullable_string_in(map, method, "restoreUrl")?,
            title: nullable_string_in(map, method, "title")?,
            favicon_url: nullable_string_in(map, method, "faviconUrl")?,
        })),
        "browserViewUpdateViewport" => {
            let tab_id = required_string_in(map, method, "tabId")?;
            let viewport = match map.get("viewport") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(value) => Some(Some(parse_viewport_size(value, method, "viewport")?)),
            };
            let rect = parse_placeholder_rect(map, method)?;
            if viewport.is_none() && rect.is_none() {
                return Err(invalid(method, "missing viewport or rect"));
            }
            Ok(BrowserAction::UpdateViewport(UpdateViewportArgs {
                tab_id,
                viewport,
                rect,
            }))
        }
        "browserViewAttachGuest" => {
            let web_contents_id = required_i64_in(map, method, "webContentsId")?;
            if web_contents_id <= 0 {
                return Err(invalid(method, "webContentsId must be a positive integer"));
            }
            Ok(BrowserAction::AttachGuest(AttachGuestArgs {
                key: required_string_in(map, method, "key")?,
                web_contents_id,
                active: optional_bool_in(map, method, "active")?.unwrap_or(false),
                workspace_key: optional_string_in(map, method, "workspaceKey")?,
                remote_session_id: optional_string_in(map, method, "remoteSessionId")?,
                session_id: optional_string_in(map, method, "sessionId")?,
                residency_generation: optional_u64_in(map, method, "residencyGeneration")?,
            }))
        }
        "browserViewDetachGuest" => {
            let web_contents_id = required_i64_in(map, method, "webContentsId")?;
            Ok(BrowserAction::DetachGuest {
                key: required_string_in(map, method, "key")?,
                web_contents_id,
            })
        }
        "browserViewLoadUrl" => {
            let web_contents_id = required_i64_in(map, method, "webContentsId")?;
            if web_contents_id <= 0 {
                return Err(invalid(method, "webContentsId must be a positive integer"));
            }
            Ok(BrowserAction::LoadUrl {
                web_contents_id,
                url: required_string_in(map, method, "url")?,
            })
        }
        "browserViewGoBack" => {
            let web_contents_id = parse_positive_web_contents_id(map, method)?;
            Ok(BrowserAction::GoBack { web_contents_id })
        }
        "browserViewGoForward" => {
            let web_contents_id = parse_positive_web_contents_id(map, method)?;
            Ok(BrowserAction::GoForward { web_contents_id })
        }
        "browserViewReload" => {
            let web_contents_id = parse_positive_web_contents_id(map, method)?;
            Ok(BrowserAction::Reload { web_contents_id })
        }
        "browserViewStop" => {
            let web_contents_id = parse_positive_web_contents_id(map, method)?;
            Ok(BrowserAction::Stop { web_contents_id })
        }
        "browserViewGetViewState" => {
            let web_contents_id = parse_positive_web_contents_id(map, method)?;
            Ok(BrowserAction::GetViewState { web_contents_id })
        }
        "browserViewCloseTab" => Ok(BrowserAction::CloseTab {
            tab_id: required_string_in(map, method, "tabId")?,
            workspace_key: required_string_in(map, method, "workspaceKey")?,
            remote_session_id: optional_string_in(map, method, "remoteSessionId")?,
            session_id: required_string_in(map, method, "sessionId")?,
        }),
        "captureBrowserGuestPage" => {
            let web_contents_id = required_i64_in(map, method, "webContentsId")?;
            if web_contents_id <= 0 {
                return Err(invalid(method, "webContentsId must be a positive integer"));
            }
            Ok(BrowserAction::CaptureGuestPage {
                web_contents_id,
                clip: parse_clip(map, method)?,
            })
        }
        "browserViewPromoteDraftTabs" => {
            Ok(BrowserAction::PromoteDraftTabs(PromoteDraftTabsArgs {
                tab_ids: parse_promote_tab_ids(map, method)?,
                workspace_key: required_string_in(map, method, "workspaceKey")?,
                remote_session_id: optional_string_in(map, method, "remoteSessionId")?,
                session_id: required_string_in(map, method, "sessionId")?,
            }))
        }
        "browserViewSuspendReady" => Ok(BrowserAction::SuspendReady(SuspendReadyArgs {
            tab_id: required_string_in(map, method, "tabId")?,
            generation: required_u64_in(map, method, "generation")?,
        })),
        "browserViewEnsureResident" => Ok(BrowserAction::EnsureResident(EnsureResidentArgs {
            tab_id: required_string_in(map, method, "tabId")?,
            workspace_key: required_string_in(map, method, "workspaceKey")?,
            remote_session_id: optional_string_in(map, method, "remoteSessionId")?,
            session_id: required_string_in(map, method, "sessionId")?,
        })),
        "setEmbeddedBrowserSitePermission" => Ok(BrowserAction::SetSitePermission(
            parse_site_permission_set(map, method)?,
        )),
        "resetEmbeddedBrowserSitePermission" => Ok(BrowserAction::ResetSitePermission(
            SitePermissionResetArgs {
                origin: required_bounded_text_in(map, method, "origin", MAX_SITE_ORIGIN_CHARS)?,
            },
        )),
        "browserViewScreenshotSurfaceReady" => parse_screenshot_surface_ready(map, method),
        other => Err(format!(
            "invalid arguments for {other}: unknown browser method"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(method: &str, payload: Value) -> Result<BrowserAction, String> {
        parse_browser_action(method, &[payload]).expect("browser method")
    }

    #[test]
    fn unknown_and_non_browser_methods_are_not_claimed() {
        assert!(parse_browser_action("openExternal", &[]).is_none());
        assert!(parse_browser_action("someFutureBrowserMethod", &[]).is_none());
        assert_eq!(BROWSER_METHODS.len(), 28);
        for method in BROWSER_METHODS {
            assert!(
                parse_browser_action(method, &[json!({})]).is_some(),
                "{method} should be claimed"
            );
        }
    }

    #[test]
    fn restore_tabs_and_close_tab_parse_scope_fields() {
        assert_eq!(
            parse(
                "browserViewRestoreTabs",
                json!({ "workspaceKey": "ws-1", "remoteSessionId": "rs-1", "sessionId": "s-1" })
            )
            .unwrap(),
            BrowserAction::RestoreTabs(RestoreTabsArgs {
                workspace_key: "ws-1".to_owned(),
                remote_session_id: Some("rs-1".to_owned()),
                session_id: Some("s-1".to_owned()),
            })
        );
        assert_eq!(
            parse("browserViewRestoreTabs", json!({ "workspaceKey": "ws-1" })).unwrap(),
            BrowserAction::RestoreTabs(RestoreTabsArgs {
                workspace_key: "ws-1".to_owned(),
                remote_session_id: None,
                session_id: None,
            })
        );
        assert_eq!(
            parse(
                "browserViewCloseTab",
                json!({ "tabId": "tab-1", "workspaceKey": "ws", "sessionId": "s" })
            )
            .unwrap(),
            BrowserAction::CloseTab {
                tab_id: "tab-1".to_owned(),
                workspace_key: "ws".to_owned(),
                remote_session_id: None,
                session_id: "s".to_owned(),
            }
        );
        assert_eq!(
            parse("browserViewRestoreTabs", json!({})).unwrap_err(),
            "invalid arguments for browserViewRestoreTabs: missing workspaceKey"
        );
        assert_eq!(
            parse("browserViewRestoreTabs", json!({ "workspaceKey": "  " })).unwrap_err(),
            "invalid arguments for browserViewRestoreTabs: workspaceKey must not be empty"
        );
        assert!(parse_browser_action("browserViewCloseTab", &[json!("bad")])
            .unwrap()
            .unwrap_err()
            .contains("expected an object"));
    }

    #[test]
    fn report_residency_parses_tri_state_metadata() {
        let action = parse(
            "browserViewReportResidency",
            json!({
                "tabId": "tab-1", "workspaceKey": "ws", "sessionId": "s",
                "selected": true, "visible": false, "currentTask": true, "loading": false,
                "restoreUrl": null, "title": "Hello", "faviconUrl": "https://example.test/f.ico"
            }),
        )
        .unwrap();
        assert_eq!(
            action,
            BrowserAction::ReportResidency(ResidencyArgs {
                tab_id: "tab-1".to_owned(),
                workspace_key: "ws".to_owned(),
                remote_session_id: None,
                session_id: "s".to_owned(),
                selected: true,
                visible: false,
                current_task: true,
                loading: false,
                restore_url: NullableField::Null,
                title: NullableField::Value("Hello".to_owned()),
                favicon_url: NullableField::Value("https://example.test/f.ico".to_owned()),
            })
        );
        let action = parse(
            "browserViewReportResidency",
            json!({
                "tabId": "t", "workspaceKey": "w", "sessionId": "s",
                "selected": false, "visible": false, "currentTask": false, "loading": true
            }),
        )
        .unwrap();
        match action {
            BrowserAction::ReportResidency(args) => {
                assert_eq!(args.restore_url, NullableField::Absent);
                assert_eq!(args.title, NullableField::Absent);
                assert_eq!(args.favicon_url, NullableField::Absent);
                assert_eq!(args.restore_url.into_host_update(), None);
                assert_eq!(NullableField::Null.into_host_update(), Some(String::new()));
                assert_eq!(
                    NullableField::Value("x".to_owned()).into_host_update(),
                    Some("x".to_owned())
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        let error = parse(
            "browserViewReportResidency",
            json!({ "tabId": "t", "workspaceKey": "w", "sessionId": "s", "selected": "yes" }),
        )
        .unwrap_err();
        assert!(error.contains("selected must be a boolean"));
    }

    #[test]
    fn update_viewport_distinguishes_absent_null_and_rect() {
        assert_eq!(
            parse(
                "browserViewUpdateViewport",
                json!({ "tabId": "tab-1", "viewport": { "width": 800, "height": 600 } })
            )
            .unwrap(),
            BrowserAction::UpdateViewport(UpdateViewportArgs {
                tab_id: "tab-1".to_owned(),
                viewport: Some(Some(ViewportSize {
                    width: 800,
                    height: 600
                })),
                rect: None,
            })
        );
        assert_eq!(
            parse(
                "browserViewUpdateViewport",
                json!({ "tabId": "tab-1", "viewport": null })
            )
            .unwrap(),
            BrowserAction::UpdateViewport(UpdateViewportArgs {
                tab_id: "tab-1".to_owned(),
                viewport: Some(None),
                rect: None,
            })
        );
        assert_eq!(
            parse(
                "browserViewUpdateViewport",
                json!({
                    "tabId": "tab-1",
                    "rect": { "x": 10.5, "y": 20, "width": 640, "height": 400, "visible": false }
                })
            )
            .unwrap(),
            BrowserAction::UpdateViewport(UpdateViewportArgs {
                tab_id: "tab-1".to_owned(),
                viewport: None,
                rect: Some(PlaceholderRect {
                    x: 10.5,
                    y: 20.0,
                    width: 640.0,
                    height: 400.0,
                    visible: false,
                }),
            })
        );
        assert_eq!(
            parse(
                "browserViewUpdateViewport",
                json!({ "tabId": "tab-1", "rect": { "x": 0, "y": 0, "width": 100, "height": 50 } })
            )
            .unwrap(),
            BrowserAction::UpdateViewport(UpdateViewportArgs {
                tab_id: "tab-1".to_owned(),
                viewport: None,
                rect: Some(PlaceholderRect {
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 50.0,
                    visible: true,
                }),
            })
        );
        assert_eq!(
            parse("browserViewUpdateViewport", json!({ "tabId": "tab-1" })).unwrap_err(),
            "invalid arguments for browserViewUpdateViewport: missing viewport or rect"
        );
        assert!(parse(
            "browserViewUpdateViewport",
            json!({ "tabId": "tab-1", "viewport": { "width": "800", "height": 600 } })
        )
        .unwrap_err()
        .contains("viewport.width must be an integer"));
        assert!(parse(
            "browserViewUpdateViewport",
            json!({ "tabId": "tab-1", "rect": { "x": 0, "y": 0, "width": -1, "height": 5 } })
        )
        .unwrap_err()
        .contains("must not be negative"));
    }

    #[test]
    fn attach_detach_and_load_url_parse_identifiers() {
        assert_eq!(
            parse(
                "browserViewAttachGuest",
                json!({
                    "key": "tab-1", "webContentsId": 41, "active": true,
                    "workspaceKey": "ws", "remoteSessionId": "rs", "sessionId": "s",
                    "residencyGeneration": 1
                })
            )
            .unwrap(),
            BrowserAction::AttachGuest(AttachGuestArgs {
                key: "tab-1".to_owned(),
                web_contents_id: 41,
                active: true,
                workspace_key: Some("ws".to_owned()),
                remote_session_id: Some("rs".to_owned()),
                session_id: Some("s".to_owned()),
                residency_generation: Some(1),
            })
        );
        assert_eq!(
            parse(
                "browserViewAttachGuest",
                json!({ "key": "tab-1", "webContentsId": 41 })
            )
            .unwrap(),
            BrowserAction::AttachGuest(AttachGuestArgs {
                key: "tab-1".to_owned(),
                web_contents_id: 41,
                active: false,
                workspace_key: None,
                remote_session_id: None,
                session_id: None,
                residency_generation: None,
            })
        );
        assert_eq!(
            parse(
                "browserViewDetachGuest",
                json!({ "key": "tab-1", "webContentsId": 41 })
            )
            .unwrap(),
            BrowserAction::DetachGuest {
                key: "tab-1".to_owned(),
                web_contents_id: 41,
            }
        );
        assert_eq!(
            parse(
                "browserViewLoadUrl",
                json!({ "webContentsId": 41, "url": "https://example.test/" })
            )
            .unwrap(),
            BrowserAction::LoadUrl {
                web_contents_id: 41,
                url: "https://example.test/".to_owned(),
            }
        );
        assert_eq!(
            parse("browserViewAttachGuest", json!({ "key": "k", "webContentsId": 0 })).unwrap_err(),
            "invalid arguments for browserViewAttachGuest: webContentsId must be a positive integer"
        );
        assert_eq!(
            parse(
                "browserViewAttachGuest",
                json!({ "key": "k", "webContentsId": 1.5 })
            )
            .unwrap_err(),
            "invalid arguments for browserViewAttachGuest: webContentsId must be an integer"
        );
        assert_eq!(
            parse(
                "browserViewLoadUrl",
                json!({ "webContentsId": 1, "url": "" })
            )
            .unwrap_err(),
            "invalid arguments for browserViewLoadUrl: url must not be empty"
        );
    }

    #[test]
    fn navigation_history_methods_parse_positive_web_contents_ids() {
        for (method, expected) in [
            (
                "browserViewGoBack",
                BrowserAction::GoBack {
                    web_contents_id: 41,
                },
            ),
            (
                "browserViewGoForward",
                BrowserAction::GoForward {
                    web_contents_id: 41,
                },
            ),
            (
                "browserViewReload",
                BrowserAction::Reload {
                    web_contents_id: 41,
                },
            ),
            (
                "browserViewStop",
                BrowserAction::Stop {
                    web_contents_id: 41,
                },
            ),
            (
                "browserViewGetViewState",
                BrowserAction::GetViewState {
                    web_contents_id: 41,
                },
            ),
        ] {
            assert_eq!(
                parse(method, json!({ "webContentsId": 41 })).unwrap(),
                expected
            );
            assert!(
                parse(method, json!({ "webContentsId": i64::MAX })).is_ok(),
                "{method} accepts i64::MAX"
            );
            assert_eq!(
                parse(method, json!({ "webContentsId": 0 })).unwrap_err(),
                format!("invalid arguments for {method}: webContentsId must be a positive integer")
            );
            assert_eq!(
                parse(method, json!({ "webContentsId": -3 })).unwrap_err(),
                format!("invalid arguments for {method}: webContentsId must be a positive integer")
            );
            assert_eq!(
                parse(method, json!({ "webContentsId": "41" })).unwrap_err(),
                format!("invalid arguments for {method}: webContentsId must be an integer")
            );
            assert_eq!(
                parse(method, json!({ "webContentsId": 1.5 })).unwrap_err(),
                format!("invalid arguments for {method}: webContentsId must be an integer")
            );
            assert_eq!(
                parse(method, json!({})).unwrap_err(),
                format!("invalid arguments for {method}: missing webContentsId")
            );
        }
        assert!(parse_browser_action("browserViewGoBack", &[json!("bad")])
            .unwrap()
            .unwrap_err()
            .contains("expected an object"));
        assert!(parse_browser_action("browserViewNavigateNowhere", &[]).is_none());
    }

    #[test]
    fn capture_guest_page_parses_clip() {
        let action = parse(
            "captureBrowserGuestPage",
            json!({
                "webContentsId": 41,
                "clip": {
                    "x": 1, "y": 2, "width": 100, "height": 50,
                    "viewportWidth": 640, "viewportHeight": 400
                }
            }),
        )
        .unwrap();
        assert_eq!(
            action,
            BrowserAction::CaptureGuestPage {
                web_contents_id: 41,
                clip: Some(ClipArgs {
                    x: 1.0,
                    y: 2.0,
                    width: 100.0,
                    height: 50.0,
                    viewport_width: 640.0,
                    viewport_height: 400.0,
                }),
            }
        );
        assert_eq!(
            parse("captureBrowserGuestPage", json!({ "webContentsId": 41 })).unwrap(),
            BrowserAction::CaptureGuestPage {
                web_contents_id: 41,
                clip: None,
            }
        );
        assert!(parse(
            "captureBrowserGuestPage",
            json!({ "webContentsId": 41, "clip": { "x": 1 } })
        )
        .unwrap_err()
        .contains("clip.y"));
        assert!(parse(
            "captureBrowserGuestPage",
            json!({ "webContentsId": 41, "clip": 5 })
        )
        .unwrap_err()
        .contains("clip must be an object"));
    }

    #[test]
    fn promote_draft_tabs_parses_and_bounds_tab_ids() {
        assert_eq!(
            parse(
                "browserViewPromoteDraftTabs",
                json!({
                    "tabIds": ["tab-a", "tab-b", "tab-a"],
                    "workspaceKey": "ws-1",
                    "remoteSessionId": "rs-1",
                    "sessionId": "s-1"
                })
            )
            .unwrap(),
            BrowserAction::PromoteDraftTabs(PromoteDraftTabsArgs {
                tab_ids: vec!["tab-a".to_owned(), "tab-b".to_owned()],
                workspace_key: "ws-1".to_owned(),
                remote_session_id: Some("rs-1".to_owned()),
                session_id: "s-1".to_owned(),
            })
        );
        assert_eq!(
            parse(
                "browserViewPromoteDraftTabs",
                json!({ "tabIds": ["tab-a"], "workspaceKey": "ws-1", "sessionId": "s-1" })
            )
            .unwrap(),
            BrowserAction::PromoteDraftTabs(PromoteDraftTabsArgs {
                tab_ids: vec!["tab-a".to_owned()],
                workspace_key: "ws-1".to_owned(),
                remote_session_id: None,
                session_id: "s-1".to_owned(),
            })
        );
        assert_eq!(
            parse(
                "browserViewPromoteDraftTabs",
                json!({ "tabIds": [], "workspaceKey": "ws-1", "sessionId": "s-1" })
            )
            .unwrap_err(),
            "invalid arguments for browserViewPromoteDraftTabs: tabIds must not be empty"
        );
        assert!(parse(
            "browserViewPromoteDraftTabs",
            json!({ "tabIds": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" })
        )
        .unwrap_err()
        .contains("tabIds must be an array"));
        assert!(parse(
            "browserViewPromoteDraftTabs",
            json!({ "tabIds": ["tab-a", ""], "workspaceKey": "ws-1", "sessionId": "s-1" })
        )
        .unwrap_err()
        .contains("tabIds entries must not be empty"));
        assert!(parse(
            "browserViewPromoteDraftTabs",
            json!({ "tabIds": ["tab-a", 7], "workspaceKey": "ws-1", "sessionId": "s-1" })
        )
        .unwrap_err()
        .contains("tabIds entries must be strings"));
        let too_long = "x".repeat(129);
        assert!(parse(
            "browserViewPromoteDraftTabs",
            json!({ "tabIds": [too_long], "workspaceKey": "ws-1", "sessionId": "s-1" })
        )
        .unwrap_err()
        .contains("at most 128 characters"));
        let too_many: Vec<String> = (0..65).map(|index| format!("tab-{index}")).collect();
        assert!(parse(
            "browserViewPromoteDraftTabs",
            json!({ "tabIds": too_many, "workspaceKey": "ws-1", "sessionId": "s-1" })
        )
        .unwrap_err()
        .contains("at most 64 entries"));
        assert_eq!(
            parse(
                "browserViewPromoteDraftTabs",
                json!({ "tabIds": ["tab-a"], "workspaceKey": "ws-1" })
            )
            .unwrap_err(),
            "invalid arguments for browserViewPromoteDraftTabs: missing sessionId"
        );
    }

    #[test]
    fn suspend_ready_and_ensure_resident_parse_payloads() {
        assert_eq!(
            parse(
                "browserViewSuspendReady",
                json!({ "tabId": "tab-1", "generation": 3 })
            )
            .unwrap(),
            BrowserAction::SuspendReady(SuspendReadyArgs {
                tab_id: "tab-1".to_owned(),
                generation: 3,
            })
        );
        assert_eq!(
            parse(
                "browserViewSuspendReady",
                json!({ "tabId": "tab-1", "generation": 0 })
            )
            .unwrap(),
            BrowserAction::SuspendReady(SuspendReadyArgs {
                tab_id: "tab-1".to_owned(),
                generation: 0,
            })
        );
        assert_eq!(
            parse("browserViewSuspendReady", json!({ "tabId": "tab-1" })).unwrap_err(),
            "invalid arguments for browserViewSuspendReady: missing generation"
        );
        assert!(parse(
            "browserViewSuspendReady",
            json!({ "tabId": "tab-1", "generation": -1 })
        )
        .unwrap_err()
        .contains("non-negative integer"));
        assert!(parse(
            "browserViewSuspendReady",
            json!({ "tabId": "tab-1", "generation": 1.5 })
        )
        .unwrap_err()
        .contains("non-negative integer"));
        assert!(parse(
            "browserViewSuspendReady",
            json!({ "tabId": "", "generation": 1 })
        )
        .unwrap_err()
        .contains("tabId must not be empty"));
        assert_eq!(
            parse(
                "browserViewEnsureResident",
                json!({
                    "tabId": "tab-1",
                    "workspaceKey": "ws-1",
                    "remoteSessionId": "rs-1",
                    "sessionId": "s-1"
                })
            )
            .unwrap(),
            BrowserAction::EnsureResident(EnsureResidentArgs {
                tab_id: "tab-1".to_owned(),
                workspace_key: "ws-1".to_owned(),
                remote_session_id: Some("rs-1".to_owned()),
                session_id: "s-1".to_owned(),
            })
        );
        assert_eq!(
            parse(
                "browserViewEnsureResident",
                json!({ "tabId": "tab-1", "workspaceKey": "ws-1", "sessionId": "s-1" })
            )
            .unwrap(),
            BrowserAction::EnsureResident(EnsureResidentArgs {
                tab_id: "tab-1".to_owned(),
                workspace_key: "ws-1".to_owned(),
                remote_session_id: None,
                session_id: "s-1".to_owned(),
            })
        );
        assert!(parse(
            "browserViewEnsureResident",
            json!({ "tabId": "tab-1", "workspaceKey": "ws-1" })
        )
        .unwrap_err()
        .contains("missing sessionId"));
    }

    #[test]
    fn resolve_permission_prompt_parses_valid_and_ignores_malformed_shapes() {
        let expected = PermissionPromptResolveArgs::Resolved(ResolvePermissionPromptArgs {
            request_id: "req-1".to_owned(),
            action: PermissionPromptAction::AllowAlways,
        });
        assert_eq!(
            parse(
                "resolveEmbeddedBrowserPermissionPrompt",
                json!({ "requestId": "req-1", "resolution": { "action": "allow-always" } })
            )
            .unwrap(),
            BrowserAction::ResolvePermissionPrompt(expected)
        );
        for (action, expected) in [
            ("allow-session", PermissionPromptAction::AllowSession),
            ("block-always", PermissionPromptAction::BlockAlways),
            ("dismiss", PermissionPromptAction::Dismiss),
            ("cancel", PermissionPromptAction::Cancel),
        ] {
            assert_eq!(
                parse(
                    "resolveEmbeddedBrowserPermissionPrompt",
                    json!({ "requestId": "req-1", "resolution": { "action": action } })
                )
                .unwrap(),
                BrowserAction::ResolvePermissionPrompt(PermissionPromptResolveArgs::Resolved(
                    ResolvePermissionPromptArgs {
                        request_id: "req-1".to_owned(),
                        action: expected,
                    }
                ))
            );
        }
        assert_eq!(
            parse(
                "resolveEmbeddedBrowserPermissionPrompt",
                json!({
                    "requestId": "req-1",
                    "resolution": { "action": "share-screen", "sourceId": "screen:0:0" }
                })
            )
            .unwrap(),
            BrowserAction::ResolvePermissionPrompt(PermissionPromptResolveArgs::Resolved(
                ResolvePermissionPromptArgs {
                    request_id: "req-1".to_owned(),
                    action: PermissionPromptAction::ShareScreen {
                        source_id: "screen:0:0".to_owned(),
                    },
                }
            ))
        );
        assert_eq!(
            parse(
                "resolveEmbeddedBrowserPermissionPrompt",
                json!({
                    "requestId": "req-1",
                    "resolution": { "action": "select-device", "deviceId": "dev-1" }
                })
            )
            .unwrap(),
            BrowserAction::ResolvePermissionPrompt(PermissionPromptResolveArgs::Resolved(
                ResolvePermissionPromptArgs {
                    request_id: "req-1".to_owned(),
                    action: PermissionPromptAction::SelectDevice {
                        device_id: "dev-1".to_owned(),
                    },
                }
            ))
        );

        // Structurally valid objects with missing/malformed/unknown fields are ignored (not errors).
        for payload in [
            json!({}),
            json!({ "action": "bogus" }),
            json!({ "requestId": "", "resolution": { "action": "dismiss" } }),
            json!({ "requestId": 7, "resolution": { "action": "dismiss" } }),
            json!({ "requestId": "req-1" }),
            json!({ "requestId": "req-1", "resolution": "dismiss" }),
            json!({ "requestId": "req-1", "resolution": { "action": "bogus" } }),
            json!({ "requestId": "req-1", "resolution": { "action": "share-screen" } }),
            json!({ "requestId": "req-1", "resolution": { "action": "share-screen", "sourceId": "" } }),
            json!({ "requestId": "req-1", "resolution": { "action": "select-device" } }),
            json!({ "requestId": "req-1", "resolution": { "action": "select-device", "deviceId": " " } }),
        ] {
            match parse("resolveEmbeddedBrowserPermissionPrompt", payload).unwrap() {
                BrowserAction::ResolvePermissionPrompt(PermissionPromptResolveArgs::Ignored {
                    ..
                }) => {}
                other => panic!("expected ignored resolve payload, got {other:?}"),
            }
        }

        // Non-object (and missing) top-level payloads are silently ignored, not parse errors.
        for payload in [json!("bad"), json!(["bad"]), json!(7), Value::Null] {
            match parse("resolveEmbeddedBrowserPermissionPrompt", payload).unwrap() {
                BrowserAction::ResolvePermissionPrompt(PermissionPromptResolveArgs::Ignored {
                    ..
                }) => {}
                other => panic!("expected ignored resolve payload, got {other:?}"),
            }
        }
        assert!(matches!(
            parse_browser_action("resolveEmbeddedBrowserPermissionPrompt", &[])
                .unwrap()
                .unwrap(),
            BrowserAction::ResolvePermissionPrompt(PermissionPromptResolveArgs::Ignored { .. })
        ));
    }

    #[test]
    fn site_permission_methods_parse_crud_payloads() {
        assert_eq!(
            parse_browser_action("getEmbeddedBrowserSitePermissions", &[])
                .unwrap()
                .unwrap(),
            BrowserAction::GetSitePermissions
        );
        assert_eq!(
            parse_browser_action("getEmbeddedBrowserSitePermissions", &[json!({})])
                .unwrap()
                .unwrap(),
            BrowserAction::GetSitePermissions
        );
        assert_eq!(
            parse_browser_action("clearEmbeddedBrowserSitePermissions", &[])
                .unwrap()
                .unwrap(),
            BrowserAction::ClearSitePermissions
        );
        assert_eq!(
            parse(
                "setEmbeddedBrowserSitePermission",
                json!({
                    "origin": "https://example.com",
                    "permission": "media",
                    "state": "allow"
                })
            )
            .unwrap(),
            BrowserAction::SetSitePermission(SitePermissionSetArgs {
                origin: "https://example.com".to_owned(),
                permission: "media".to_owned(),
                state: SitePermissionInput::Allow,
            })
        );
        for (state, expected) in [
            ("deny", SitePermissionInput::Deny),
            ("ask", SitePermissionInput::Ask),
        ] {
            assert_eq!(
                parse(
                    "setEmbeddedBrowserSitePermission",
                    json!({ "origin": "https://example.com", "permission": "geolocation", "state": state })
                )
                .unwrap(),
                BrowserAction::SetSitePermission(SitePermissionSetArgs {
                    origin: "https://example.com".to_owned(),
                    permission: "geolocation".to_owned(),
                    state: expected,
                })
            );
        }
        assert_eq!(
            parse(
                "resetEmbeddedBrowserSitePermission",
                json!({ "origin": "https://example.com" })
            )
            .unwrap(),
            BrowserAction::ResetSitePermission(SitePermissionResetArgs {
                origin: "https://example.com".to_owned(),
            })
        );

        assert!(parse(
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": "https://example.com", "permission": "media", "state": "always" })
        )
        .unwrap_err()
        .contains("state must be"));
        assert!(parse(
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": "https://example.com", "permission": "media" })
        )
        .unwrap_err()
        .contains("missing state"));
        assert!(parse(
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": "", "permission": "media", "state": "allow" })
        )
        .unwrap_err()
        .contains("origin must not be empty"));
        assert!(parse(
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": "https://example.com", "permission": "x".repeat(65), "state": "allow" })
        )
        .unwrap_err()
        .contains("at most 64 characters"));
        assert!(parse(
            "resetEmbeddedBrowserSitePermission",
            json!({ "origin": "https://example.com\u{0000}" })
        )
        .unwrap_err()
        .contains("control characters"));
    }

    #[test]
    fn resolve_preview_source_parses_positional_url_strings() {
        let url = "witcode-html://123.aaaa.bbbb/x/index.html";
        assert_eq!(
            parse_browser_action("resolveBrowserPreviewSource", &[json!(url)])
                .unwrap()
                .unwrap(),
            BrowserAction::ResolvePreviewSource {
                url: url.to_owned(),
            }
        );
        assert!(parse_browser_action("resolveBrowserPreviewSource", &[])
            .unwrap()
            .unwrap_err()
            .contains("missing url"));
        assert!(
            parse_browser_action("resolveBrowserPreviewSource", &[json!({ "url": url })])
                .unwrap()
                .unwrap_err()
                .contains("url must be a string")
        );
        assert!(
            parse_browser_action("resolveBrowserPreviewSource", &[json!("x".repeat(8193))])
                .unwrap()
                .unwrap_err()
                .contains("at most 8192 characters")
        );
        assert!(parse_browser_action(
            "resolveBrowserPreviewSource",
            &[json!("witcode-html://a\u{0007}b")]
        )
        .unwrap()
        .unwrap_err()
        .contains("control characters"));
    }
    #[test]
    fn sign_browser_preview_url_parses_workspace_root_and_file_path() {
        assert_eq!(
            parse(
                "signBrowserPreviewUrl",
                json!({
                    "workspaceRoot": "C:\\work\\demo",
                    "filePath": "file:///C:/work/demo/pelican%20bike.html"
                })
            )
            .unwrap(),
            BrowserAction::SignPreviewUrl(SignPreviewUrlArgs {
                workspace_root: "C:\\work\\demo".to_owned(),
                file_path: "file:///C:/work/demo/pelican%20bike.html".to_owned(),
            })
        );
        for (payload, expected) in [
            (
                json!({ "filePath": "file:///C:/a.html" }),
                "missing workspaceRoot",
            ),
            (
                json!({ "workspaceRoot": "  ", "filePath": "file:///C:/a.html" }),
                "workspaceRoot must not be empty",
            ),
            (json!({ "workspaceRoot": "C:\\work" }), "missing filePath"),
            (
                json!({ "workspaceRoot": "C:\\work", "filePath": 1 }),
                "filePath must be a string",
            ),
            (
                json!({ "workspaceRoot": "C:\\work", "filePath": "C:/a.html\u{0000}" }),
                "filePath must not contain control characters",
            ),
        ] {
            let error = parse("signBrowserPreviewUrl", payload).unwrap_err();
            assert!(
                error.contains(expected),
                "expected {expected:?} in error: {error}"
            );
        }
        let too_long = parse(
            "signBrowserPreviewUrl",
            json!({ "workspaceRoot": "C:\\work", "filePath": "x".repeat(8193) }),
        )
        .unwrap_err();
        assert!(too_long.contains("at most 8192 characters"));
        assert!(
            parse_browser_action("signBrowserPreviewUrl", &[json!("not-an-object")])
                .unwrap()
                .unwrap_err()
                .contains("expected an object")
        );
    }

    #[test]
    fn s5_surface_data_and_extension_methods_parse_payloads() {
        assert_eq!(
            parse_browser_action("openChromeExtensionDirectory", &[])
                .unwrap()
                .unwrap(),
            BrowserAction::OpenChromeExtensionDirectory
        );
        assert_eq!(
            parse_browser_action("clearEmbeddedBrowserData", &[json!("cache")])
                .unwrap()
                .unwrap(),
            BrowserAction::ClearEmbeddedData(ClearEmbeddedDataArgs {
                mode: EmbeddedDataClearMode::Cache,
            })
        );
        assert_eq!(
            parse("clearEmbeddedBrowserData", json!("all")).unwrap(),
            BrowserAction::ClearEmbeddedData(ClearEmbeddedDataArgs {
                mode: EmbeddedDataClearMode::All,
            })
        );
        assert_eq!(
            parse("clearEmbeddedBrowserData", json!({ "mode": "all" })).unwrap(),
            BrowserAction::ClearEmbeddedData(ClearEmbeddedDataArgs {
                mode: EmbeddedDataClearMode::All,
            })
        );
        assert!(parse_browser_action("clearEmbeddedBrowserData", &[])
            .unwrap()
            .unwrap_err()
            .contains("missing mode"));
        assert!(parse("clearEmbeddedBrowserData", json!("bogus"))
            .unwrap_err()
            .contains("mode must be"));

        assert_eq!(
            parse_browser_action("importChromeBrowserData", &[])
                .unwrap()
                .unwrap(),
            BrowserAction::ImportChromeData(ImportChromeDataArgs {
                allow_elevated_chrome_decryption: false,
            })
        );
        assert_eq!(
            parse("importChromeBrowserData", json!({})).unwrap(),
            BrowserAction::ImportChromeData(ImportChromeDataArgs {
                allow_elevated_chrome_decryption: false,
            })
        );
        assert_eq!(
            parse(
                "importChromeBrowserData",
                json!({ "allowElevatedChromeDecryption": true })
            )
            .unwrap(),
            BrowserAction::ImportChromeData(ImportChromeDataArgs {
                allow_elevated_chrome_decryption: true,
            })
        );
        for bad in [json!("bad"), json!(7), json!([true])] {
            assert!(parse_browser_action("importChromeBrowserData", &[bad])
                .unwrap()
                .unwrap_err()
                .contains("expected an object"));
        }
        assert!(parse(
            "importChromeBrowserData",
            json!({ "allowElevatedChromeDecryption": "yes" })
        )
        .unwrap_err()
        .contains("must be a boolean"));

        assert_eq!(
            parse_browser_action("openBrowserExtensionsPage", &[json!("chrome")])
                .unwrap()
                .unwrap(),
            BrowserAction::OpenBrowserExtensionsPage(OpenBrowserExtensionsPageArgs {
                browser: ExtensionBrowser::Chrome,
            })
        );
        assert_eq!(
            parse("openBrowserExtensionsPage", json!({ "browser": "edge" })).unwrap(),
            BrowserAction::OpenBrowserExtensionsPage(OpenBrowserExtensionsPageArgs {
                browser: ExtensionBrowser::Edge,
            })
        );
        assert!(parse("openBrowserExtensionsPage", json!("firefox"))
            .unwrap_err()
            .contains("browser must be"));

        let payload = json!({
            "requestId": "req-1",
            "workspaceKey": "ws-1",
            "remoteSessionId": "rs-1",
            "sessionId": "s-1",
            "tabId": "tab-1",
            "browserId": "iab:1",
            "browserGeneration": 3,
            "webContentsId": 42,
            "viewport": { "width": 800, "height": 600 },
            "viewportMode": "natural",
            "surfaceScaleMode": "unscaled",
            "timeoutMs": 3000,
            "surfaceScale": 1.25
        });
        let parsed = parse("browserViewScreenshotSurfaceReady", payload).unwrap();
        match parsed {
            BrowserAction::ScreenshotSurfaceReady(args) => {
                assert_eq!(args.request_id, "req-1");
                assert_eq!(args.remote_session_id.as_deref(), Some("rs-1"));
                assert_eq!(args.browser_generation, 3);
                assert_eq!(args.web_contents_id, 42);
                assert_eq!(args.viewport.width, 800);
                assert_eq!(args.viewport.height, 600);
                assert_eq!(args.viewport_mode, Some(ViewportMode::Natural));
                assert_eq!(args.surface_scale_mode, Some(SurfaceScaleMode::Unscaled));
                assert_eq!(args.timeout_ms, Some(3000));
                assert_eq!(args.surface_scale, 1.25);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(parse("browserViewScreenshotSurfaceReady", json!({}))
            .unwrap_err()
            .contains("missing requestId"));
        assert!(parse(
            "browserViewScreenshotSurfaceReady",
            json!({
                "requestId": "req-1", "workspaceKey": "ws", "sessionId": "s",
                "tabId": "tab", "browserId": "b", "browserGeneration": 1,
                "webContentsId": 42, "viewport": { "width": 0, "height": 600 },
                "surfaceScale": 1.0
            })
        )
        .unwrap_err()
        .contains("viewport must be positive"));
        assert!(parse(
            "browserViewScreenshotSurfaceReady",
            json!({
                "requestId": "req-1", "workspaceKey": "ws", "sessionId": "s",
                "tabId": "tab", "browserId": "b", "browserGeneration": 1,
                "webContentsId": 42, "viewport": { "width": 800, "height": 600 },
                "surfaceScale": "bad"
            })
        )
        .unwrap_err()
        .contains("surfaceScale must be a finite number"));
    }
}
