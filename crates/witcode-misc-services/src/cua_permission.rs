//! `cua-permission` service channel (mirrors upstream `cuaPermissionService` in `node.ts`).
//!
//! The real helper / broker integration is an injectable backend. Without a
//! backend the service fails closed with `available: false` / `ok: false` and
//! never reports permissions as granted.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::CUA_PERMISSION;

use crate::error::ServiceResult;
use crate::util::StaticFuture;
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, optional_arg,
    optional_string_arg, required_string_arg, value_to_json,
};

pub const CUA_NOT_AVAILABLE_REASON: &str = "Computer Use is not available in this build.";
pub const CUA_NOT_ENABLED_REASON: &str =
    "WitCode Computer Use is not enabled (plugin off or not product mode).";
pub const CUA_PLATFORM_UNSUPPORTED_REASON: &str =
    "CUA permissions are only available on macOS and Windows.";
pub const CUA_RESTART_PLATFORM_UNSUPPORTED_REASON: &str =
    "CUA permissions are only available on macOS.";
pub const CUA_LIFECYCLE_DISPOSED_REASON: &str = "WitCode Computer Use lifecycle is disposed.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CuaPermissionState {
    Granted,
    Stale,
    Denied,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CuaPermissionStatusAvailable {
    pub available: bool,
    pub grant_owner: Option<String>,
    pub grant_owner_display_name: Option<String>,
    pub accessibility: CuaPermissionState,
    pub accessibility_probe_ok: bool,
    pub screen_recording: CuaPermissionState,
    pub screen_capture_probe_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CuaPermissionStatusUnavailable {
    pub available: bool,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CuaPermissionStatusResult {
    Available(CuaPermissionStatusAvailable),
    Unavailable(CuaPermissionStatusUnavailable),
}

impl CuaPermissionStatusResult {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable(CuaPermissionStatusUnavailable {
            available: false,
            reason: reason.into(),
            idle: None,
        })
    }

    pub fn unavailable_idle(reason: impl Into<String>, idle: bool) -> Self {
        Self::Unavailable(CuaPermissionStatusUnavailable {
            available: false,
            reason: reason.into(),
            idle: idle.then_some(true),
        })
    }

    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CuaPermissionRestartResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CuaPermissionRestartResult {
    pub fn ok() -> Self {
        Self {
            ok: true,
            reason: None,
        }
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaPermissionQuery {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    /// Raw `queryOptions` object (for example `{"probeScreenCapture":true}`).
    pub options: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaPermissionRestartParams {
    pub workspace_path: Option<String>,
    pub workspace_identity: Option<String>,
    pub onboarding_session_id: Option<String>,
    pub reason: Option<String>,
    /// Raw restart options object minus the typed fields above.
    pub options: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaPermissionBackendStatus {
    pub grant_owner: Option<String>,
    pub grant_owner_display_name: Option<String>,
    pub accessibility: CuaPermissionState,
    pub accessibility_probe_ok: bool,
    pub screen_recording: CuaPermissionState,
    pub screen_capture_probe_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CuaPermissionBackendOutcome {
    Available(CuaPermissionBackendStatus),
    Unavailable { reason: String, idle: bool },
}

/// Injectable Computer Use Helper permission backend.
///
/// `restart_helper` errors named `"CuaLifecycleDisposed"` map to the upstream
/// lifecycle-disposed reason, errors named `"CuaNotEnabled"` map to the
/// not-enabled reason, and every other error is wrapped as
/// `Failed to restart WitCode Computer Use: <message>`.
pub trait CuaPermissionBackend: Send + Sync + 'static {
    fn query_status(
        &self,
        query: CuaPermissionQuery,
    ) -> StaticFuture<ServiceResult<CuaPermissionBackendOutcome>>;

    fn restart_helper(&self, params: CuaPermissionRestartParams)
        -> StaticFuture<ServiceResult<()>>;
}

pub fn default_node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn is_supported_platform(platform: &str) -> bool {
    matches!(platform, "darwin" | "macos" | "win32" | "windows")
}

fn is_mac_platform(platform: &str) -> bool {
    matches!(platform, "darwin" | "macos")
}

pub struct CuaPermissionServiceOptions {
    pub platform: Option<String>,
    pub cua_enabled: bool,
    pub backend: Option<Arc<dyn CuaPermissionBackend>>,
}

impl CuaPermissionServiceOptions {
    pub fn new() -> Self {
        Self {
            platform: None,
            cua_enabled: true,
            backend: None,
        }
    }

    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = Some(platform.into());
        self
    }

    pub fn with_cua_enabled(mut self, enabled: bool) -> Self {
        self.cua_enabled = enabled;
        self
    }

    pub fn with_backend(mut self, backend: Arc<dyn CuaPermissionBackend>) -> Self {
        self.backend = Some(backend);
        self
    }
}

impl Default for CuaPermissionServiceOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// `cua-permission` service implementation.
pub struct CuaPermissionService {
    platform: String,
    cua_enabled: bool,
    backend: Option<Arc<dyn CuaPermissionBackend>>,
}

impl CuaPermissionService {
    pub fn new(options: CuaPermissionServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: CuaPermissionServiceOptions) -> Self {
        Self {
            platform: options
                .platform
                .unwrap_or_else(|| default_node_platform().to_owned()),
            cua_enabled: options.cua_enabled,
            backend: options.backend,
        }
    }

    /// Creates a fail-closed service with no backend attached.
    pub fn unavailable() -> Self {
        Self::new(CuaPermissionServiceOptions::new())
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub async fn get_status(&self, query: CuaPermissionQuery) -> CuaPermissionStatusResult {
        if !is_supported_platform(&self.platform) {
            return CuaPermissionStatusResult::unavailable(CUA_PLATFORM_UNSUPPORTED_REASON);
        }
        if !self.cua_enabled {
            return CuaPermissionStatusResult::unavailable(CUA_NOT_ENABLED_REASON);
        }
        let Some(backend) = &self.backend else {
            return CuaPermissionStatusResult::unavailable(CUA_NOT_AVAILABLE_REASON);
        };
        match backend.query_status(query).await {
            Ok(CuaPermissionBackendOutcome::Available(status)) => {
                CuaPermissionStatusResult::Available(CuaPermissionStatusAvailable {
                    available: true,
                    grant_owner_display_name: status
                        .grant_owner_display_name
                        .or_else(|| status.grant_owner.clone()),
                    grant_owner: status.grant_owner,
                    accessibility: status.accessibility,
                    accessibility_probe_ok: status.accessibility_probe_ok,
                    screen_recording: status.screen_recording,
                    screen_capture_probe_ok: status.screen_capture_probe_ok,
                })
            }
            Ok(CuaPermissionBackendOutcome::Unavailable { reason, idle }) => {
                CuaPermissionStatusResult::unavailable_idle(reason, idle)
            }
            Err(error) => CuaPermissionStatusResult::unavailable(format!(
                "Could not read Computer Use Helper permission status: {}",
                error.message
            )),
        }
    }

    pub async fn restart_helper(
        &self,
        params: CuaPermissionRestartParams,
    ) -> CuaPermissionRestartResult {
        if !is_mac_platform(&self.platform) {
            return CuaPermissionRestartResult::failed(CUA_RESTART_PLATFORM_UNSUPPORTED_REASON);
        }
        if !self.cua_enabled {
            return CuaPermissionRestartResult::failed(CUA_NOT_ENABLED_REASON);
        }
        let Some(backend) = &self.backend else {
            return CuaPermissionRestartResult::failed(CUA_NOT_AVAILABLE_REASON);
        };
        match backend.restart_helper(params).await {
            Ok(()) => CuaPermissionRestartResult::ok(),
            Err(error) => {
                if error.name == "CuaLifecycleDisposed" {
                    CuaPermissionRestartResult::failed(CUA_LIFECYCLE_DISPOSED_REASON)
                } else if error.name == "CuaNotEnabled" {
                    CuaPermissionRestartResult::failed(CUA_NOT_ENABLED_REASON)
                } else {
                    CuaPermissionRestartResult::failed(format!(
                        "Failed to restart WitCode Computer Use: {}",
                        error.message
                    ))
                }
            }
        }
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

fn options_object_arg(value: &Value, name: &str) -> Result<Option<Json>, Error> {
    match value {
        Value::Undefined | Value::Null => Ok(None),
        _ => {
            let json = value_to_json(value);
            if json.is_object() {
                Ok(Some(json))
            } else {
                Err(Error::new(format!("{name} must be an object")))
            }
        }
    }
}

fn optional_field_string(object: &Json, key: &str) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(Error::new(format!("{key} must be a string"))),
    }
}

pub struct CuaPermissionChannel {
    service: Arc<CuaPermissionService>,
}

impl CuaPermissionChannel {
    pub fn new(service: Arc<CuaPermissionService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        CUA_PERMISSION
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for CuaPermissionChannel {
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
                "getStatus" => {
                    let workspace_path = required_string_arg(&args, 0, "workspacePath")?;
                    let workspace_identity = optional_string_arg(&args, 1, "workspaceIdentity")?;
                    let options = match optional_arg(&args, 2) {
                        None => None,
                        Some(value) => options_object_arg(value, "options")?,
                    };
                    let result = self
                        .service
                        .get_status(CuaPermissionQuery {
                            workspace_path,
                            workspace_identity,
                            options,
                        })
                        .await;
                    Ok(json_to_value(serde_json::to_value(result)?))
                }
                "restartHelper" => {
                    let workspace_path = optional_string_arg(&args, 0, "workspacePath")?;
                    let workspace_identity = optional_string_arg(&args, 1, "workspaceIdentity")?;
                    let options = match optional_arg(&args, 2) {
                        None => None,
                        Some(value) => options_object_arg(value, "options")?,
                    };
                    let onboarding_session_id = match &options {
                        Some(object) => optional_field_string(object, "onboardingSessionId")?,
                        None => None,
                    };
                    let reason = match &options {
                        Some(object) => optional_field_string(object, "reason")?,
                        None => None,
                    };
                    let mut remaining: Option<Json> = options.clone().map(|options| {
                        let mut object: Map<String, Json> =
                            options.as_object().cloned().unwrap_or_default();
                        object.remove("onboardingSessionId");
                        object.remove("reason");
                        Json::Object(object)
                    });
                    if remaining
                        .as_ref()
                        .is_some_and(|object| object.as_object().is_none_or(Map::is_empty))
                    {
                        remaining = None;
                    }
                    let result = self
                        .service
                        .restart_helper(CuaPermissionRestartParams {
                            workspace_path,
                            workspace_identity,
                            onboarding_session_id,
                            reason,
                            options: remaining,
                        })
                        .await;
                    Ok(json_to_value(serde_json::to_value(result)?))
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

pub fn register_cua_permission_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<CuaPermissionService>,
) {
    server.register_channel(CUA_PERMISSION, Arc::new(CuaPermissionChannel::new(service)));
}
