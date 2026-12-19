//! Host adapters bridging shared host runtimes into service-crate ports.
//!
//! The service crates keep every external dependency injectable. This module
//! supplies the Host-backed implementations that reuse the shared resources
//! assembled by [`crate::services::HostServices`]:
//!
//! - managed-worktrees runtime port: terminal probing through the shared
//!   [`TerminalService`] and resident session release through the shared
//!   [`WorkspaceAgentRuntime`];
//! - managed-worktrees agent port: V4 command dispatch/query through the shared
//!   [`InMemoryRuntime`];
//! - account material resolution shared by `highspeed-card`, `off-peak-task`
//!   and credential providers (Host `CredentialStore` + encrypted OAuth
//!   session + provider config + settings);
//! - credential/token/device-mid providers for `marketing-touch` and
//!   `conversation-share`.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value as Json;
use uuid::Uuid;
use witcode_files::TerminalService;
use witcode_misc_services::highspeed::BoolResolver;
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    build_highspeed_coding_plan_auth_headers, HealthyIdentityResolver, HighspeedHeaderProvider,
    HighspeedHealthyIdentity, HighspeedInferenceAuth, InferenceAuthResolver,
    MarketingDeviceMidProvider, MarketingTokenProvider, ModelCoveredResolver,
    OffPeakBatchStatusResult, OffPeakCodingPlanSupport, OffPeakCodingPlanSupportResolver,
    OffPeakCredentials, OffPeakModelSelectionQuery, OffPeakModelSelectionResolver,
    OffPeakServerClient, OffPeakTakeNumberAvailability, OffPeakTakeTicketResult, ServiceError,
    ServiceResult,
};
use witcode_oauth::oauth::repo::resolve_start_plan_family_from_oauth_provider;
use witcode_oauth::oauth::{OAuthCredentialRepo, OAuthIdentityMaterial};
use witcode_oauth::CredentialAccess as OAuthCredentialAccess;
use witcode_provider_services::ProviderRuntime;
use witcode_rpc::{CancellationToken, Error as RpcError, ServerChannel, Value};
use witcode_settings::SettingService;
use witcode_share::{ShareTokenProvider, TokenFuture};
use witcode_storage::credentials::CredentialStore;
use witcode_storage::paths::WitcodePaths;
use witcode_v4::command::{CommandAck, CommandQueryResultValue, CommandsQueryParams};
use witcode_v4::runtime::InMemoryRuntime;
use witcode_worktrees::{
    CommandQueryTarget, ManagedWorktreeCommand, ManagedWorktreeUsage, ManagedWorktreeWorkspace,
    NativeWorktreeRuntimePort, SessionRelease, WorktreeAgentPort, WorktreeRuntimePort,
};

use crate::agent::WorkspaceAgentRuntime;

/// Type-erased `'static` future helper used by the misc-service injectable
/// callback types.
fn boxed_static<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> StaticFuture<T> {
    Box::pin(future)
}

/// Resolves the device mid stored in the telemetry state file, creating and
/// persisting a fresh UUID when missing (the upstream desktop behaviour).
fn load_or_create_device_mid(state_file: &Path) -> Option<String> {
    if let Some(existing) = std::fs::read_to_string(state_file)
        .ok()
        .and_then(|raw| serde_json::from_str::<Json>(&raw).ok())
        .and_then(|value| {
            value
                .get("deviceMid")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| Uuid::parse_str(value).is_ok())
                .map(ToOwned::to_owned)
        })
    {
        return Some(existing);
    }

    let mid = Uuid::new_v4().to_string();
    if let Some(parent) = state_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut root = std::fs::read_to_string(state_file)
        .ok()
        .and_then(|raw| serde_json::from_str::<Json>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    root.insert("deviceMid".to_owned(), Json::String(mid.clone()));
    if let Ok(text) = serde_json::to_string_pretty(&Json::Object(root)) {
        let _ = std::fs::write(state_file, text);
    }
    Some(mid)
}

/// Reads `witcodejwt` from the shared Host credential store.
fn load_jwt_token(store: &CredentialStore) -> Result<Option<String>, String> {
    let value = store
        .load("witcodejwt")
        .map_err(|error| format!("credential store error: {error}"))?;
    Ok(value
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty()))
}

// ---------------------------------------------------------------------------
// Managed worktrees: runtime + agent ports
// ---------------------------------------------------------------------------

/// Worktree runtime port backed by the Host's shared terminal registry and
/// agent runtime.
///
/// - `has_terminals_under` calls the real `terminal.listTerminalIdsUnderPath`
///   channel on the shared [`TerminalService`].
/// - `release_sessions_under` releases resident Host sessions whose workspace
///   lies under the directory through [`WorkspaceAgentRuntime`].
/// - `measure_directory` delegates to the native filesystem walker.
pub struct HostWorktreeRuntimePort {
    terminal_service: Arc<TerminalService>,
    agent: Arc<WorkspaceAgentRuntime>,
    native: NativeWorktreeRuntimePort,
}

impl HostWorktreeRuntimePort {
    pub fn new(terminal_service: Arc<TerminalService>, agent: Arc<WorkspaceAgentRuntime>) -> Self {
        Self {
            terminal_service,
            agent,
            native: NativeWorktreeRuntimePort::new(),
        }
    }
}

impl WorktreeRuntimePort for HostWorktreeRuntimePort {
    fn has_terminals_under<'a>(
        &'a self,
        path: &'a str,
    ) -> witcode_rpc::BoxFuture<'a, Result<bool, RpcError>> {
        let path = path.to_owned();
        Box::pin(async move {
            let result = ServerChannel::<()>::call(
                self.terminal_service.as_ref(),
                Arc::new(()),
                "listTerminalIdsUnderPath",
                Value::from(serde_json::json!([{ "path": path }])),
                CancellationToken::never(),
            )
            .await?;
            match result {
                Value::Array(ids) => Ok(!ids.is_empty()),
                _ => Err(RpcError::new("terminal probe returned a non-array result")),
            }
        })
    }

    fn release_sessions_under<'a>(
        &'a self,
        directory: &'a str,
    ) -> witcode_rpc::BoxFuture<'a, Result<SessionRelease, RpcError>> {
        let directory = directory.to_owned();
        Box::pin(async move {
            let (released, busy) = self.agent.release_sessions_under(&directory);
            Ok(SessionRelease { released, busy })
        })
    }

    fn measure_directory<'a>(
        &'a self,
        path: &'a str,
    ) -> witcode_rpc::BoxFuture<'a, Result<ManagedWorktreeUsage, RpcError>> {
        self.native.measure_directory(path)
    }
}

/// Worktree agent port backed by the Host's shared V4 runtime.
///
/// The Host V4 runtime understands `cwd`, `worktreeCreation` and `targetCwd`
/// payloads, so worktree-cwd support is reported as `true`; commands are
/// dispatched through the shared [`InMemoryRuntime`] command inbox and
/// queryable through its `commands/query` equivalent.
pub struct HostWorktreeAgentPort {
    v4_runtime: Arc<InMemoryRuntime>,
}

impl HostWorktreeAgentPort {
    pub fn new(v4_runtime: Arc<InMemoryRuntime>) -> Self {
        Self { v4_runtime }
    }
}

impl WorktreeAgentPort for HostWorktreeAgentPort {
    fn supports_worktree_cwd<'a>(
        &'a self,
        _target: &'a ManagedWorktreeWorkspace,
    ) -> witcode_rpc::BoxFuture<'a, Result<bool, RpcError>> {
        Box::pin(async { Ok(true) })
    }

    fn send_command<'a>(
        &'a self,
        command: &'a ManagedWorktreeCommand,
    ) -> witcode_rpc::BoxFuture<'a, Result<CommandAck, RpcError>> {
        let runtime = Arc::clone(&self.v4_runtime);
        let mut envelope = command.envelope.clone();
        let workspace_path = command.workspace_path.clone();
        let workspace_identity = command.workspace_identity.clone();
        Box::pin(async move {
            let Some(object) = envelope.as_object_mut() else {
                return Err(RpcError::new(
                    "managed worktree command envelope must be an object",
                ));
            };
            let Some(payload) = object.get_mut("payload").and_then(Json::as_object_mut) else {
                return Err(RpcError::new(
                    "managed worktree command envelope is missing payload",
                ));
            };
            let existing_workspace_id = payload
                .get("workspaceId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let workspace_id = match existing_workspace_id {
                Some(id) => id,
                None => {
                    let fallback = workspace_identity
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or(workspace_path);
                    payload.insert("workspaceId".to_owned(), Json::String(fallback.clone()));
                    fallback
                }
            };
            runtime.ensure_workspace(&workspace_id);
            Ok(runtime.dispatch_command(envelope).await)
        })
    }

    fn query_command_result<'a>(
        &'a self,
        target: &'a CommandQueryTarget,
    ) -> witcode_rpc::BoxFuture<'a, Result<CommandQueryResultValue, RpcError>> {
        let runtime = Arc::clone(&self.v4_runtime);
        let key = target.key.clone();
        Box::pin(async move {
            let params = CommandsQueryParams {
                commands: vec![key],
                clock: None,
            };
            let result = runtime
                .query_commands(&params)
                .await
                .map_err(|error| RpcError::new(error.to_string()))?;
            Ok(result
                .results
                .into_iter()
                .next()
                .map(|item| item.result)
                .unwrap_or(CommandQueryResultValue::Unknown))
        })
    }
}

// ---------------------------------------------------------------------------
// Account material shared by highspeed-card / off-peak-task
// ---------------------------------------------------------------------------

/// Resolved upstream account credentials reused by `highspeed-card` and
/// `off-peak-task`.
///
/// The material is derived from the Host's encrypted OAuth session
/// (`witcodejwt`, active provider access token), the personal provider
/// config (`zhipu-coding-plan-api-key`) and the account connection selection
/// stored in settings.
#[derive(Debug, Clone)]
pub struct HostAccountMaterial {
    pub family: String,
    pub witcode_user_id: String,
    pub account_identity: String,
    pub jwt: String,
    pub access_token: String,
    /// Explicit coding-plan API key when the Host has one on disk. `None`
    /// fails off-peak requests closed instead of substituting the OAuth access
    /// token for a coding-plan key.
    pub coding_plan_api_key: Option<String>,
    pub kind: String,
    pub organization_id: Option<String>,
    pub project_id: Option<String>,
}

/// Stable per-user owner key shared with the V4 `highspeedMessageMeta`
/// contract: `v1:<sha256(witcodeUserId)>`.
fn owner_key_for_user(user_id: &str) -> String {
    format!("v1:{}", witcode_plugin_ui::sha256_hex(user_id))
}

fn normalize_bearer(token: &str) -> String {
    let trimmed = token.trim();
    let has_bearer_prefix = trimmed
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer"))
        && trimmed
            .as_bytes()
            .get(6)
            .is_some_and(u8::is_ascii_whitespace);
    if has_bearer_prefix {
        trimmed.to_owned()
    } else {
        format!("Bearer {trimmed}")
    }
}

async fn resolve_identity_material(
    oauth_credentials: &Arc<dyn OAuthCredentialAccess>,
) -> ServiceResult<Option<OAuthIdentityMaterial>> {
    let repo = OAuthCredentialRepo::new(Arc::clone(oauth_credentials), &[]);
    repo.load_identity_material()
        .await
        .map_err(|error| material_error("oauth identity", error.message))
}

fn high_speed_healthy_identity(identity: &OAuthIdentityMaterial) -> HighspeedHealthyIdentity {
    let session_scope = serde_json::json!({
        "loginProvider": &identity.login_provider,
        "witcodeUserId": &identity.witcode_user_id,
        "sessionRevision": &identity.session_revision,
        "witcodeJwtToken": &identity.witcode_jwt_token,
    });
    HighspeedHealthyIdentity {
        owner_key: owner_key_for_user(&identity.witcode_user_id),
        session_scope: serde_json::to_string(&session_scope).unwrap_or_default(),
        witcode_jwt: identity.witcode_jwt_token.clone(),
    }
}

fn material_error(stage: &str, error: impl std::fmt::Display) -> ServiceError {
    ServiceError::named(
        "AccountMaterialUnavailable",
        format!("{stage} unavailable: {error}"),
    )
}

async fn read_coding_plan_api_key(paths: &WitcodePaths) -> Option<String> {
    let raw = tokio::fs::read_to_string(paths.provider_config_file())
        .await
        .ok()?;
    let parsed: Json = serde_json::from_str(&raw).ok()?;
    let rules = parsed
        .get("config")?
        .get("providerConfigRules")?
        .get("providerRules")?
        .as_array()?;
    for rule in rules {
        let access = rule.get("config").and_then(|config| config.get("access"));
        if access
            .and_then(|value| value.get("type"))
            .and_then(Json::as_str)
            != Some("zhipu-coding-plan-api-key")
        {
            continue;
        }
        if let Some(api_key) = access
            .and_then(|value| value.get("apiKey"))
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(api_key.to_owned());
        }
    }
    None
}

/// Loads the active WitCode account material. Returns `Ok(None)` when no OAuth
/// session is active; OAuth/credential failures surface as structured errors.
pub async fn resolve_account_material(
    paths: &WitcodePaths,
    oauth_credentials: &Arc<dyn OAuthCredentialAccess>,
    setting_service: &Arc<SettingService>,
) -> ServiceResult<Option<HostAccountMaterial>> {
    let repo = OAuthCredentialRepo::new(Arc::clone(oauth_credentials), &[]);
    let snapshot = repo
        .load_session_snapshot()
        .await
        .map_err(|error| material_error("oauth session", error.message))?;
    let Some(provider) = snapshot.active_provider() else {
        return Ok(None);
    };
    let Some(family) = resolve_start_plan_family_from_oauth_provider(&provider) else {
        return Err(ServiceError::named(
            "AccountMaterialUnavailable",
            format!("unsupported OAuth provider: {provider}"),
        ));
    };
    let Some(account) = repo
        .load_family_material(family)
        .await
        .map_err(|error| material_error("oauth account", error.message))?
    else {
        return Ok(None);
    };
    let access_token = account.access_token.trim().to_owned();
    if access_token.is_empty() {
        return Ok(None);
    }
    let jwt = match account
        .witcode_jwt_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(token) => token.to_owned(),
        None => oauth_credentials
            .load("witcodejwt")
            .map_err(|error| self::material_error("credential store", error.message))?
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                ServiceError::named(
                    "AccountMaterialUnavailable",
                    "The active account has no WitCode JWT",
                )
            })?,
    };
    let api_key = read_coding_plan_api_key(paths).await;
    let settings = setting_service
        .get()
        .await
        .map_err(|error| material_error("settings", error.message()))?;
    let selection = settings
        .get("providerFamilyConnectionSelections")
        .and_then(Json::as_object)
        .and_then(|selections| selections.get(family))
        .and_then(Json::as_object);
    let selection_kind = selection
        .and_then(|value| value.get("kind"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if selection_kind == Some("start-plan") {
        return Err(ServiceError::named(
            "CodingPlanUnavailable",
            "start-plan accounts do not support coding plan services",
        ));
    }
    let team = selection_kind == Some("team-coding-plan");
    let organization_id = selection
        .and_then(|value| value.get("organizationId"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let project_id = selection
        .and_then(|value| value.get("projectId"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    if team && (organization_id.is_none() || project_id.is_none()) {
        return Err(ServiceError::named(
            "CodingPlanUnavailable",
            "team coding plan connection requires organizationId and projectId",
        ));
    }
    let kind = format!("{family}-{}", if team { "team" } else { "personal" });
    Ok(Some(HostAccountMaterial {
        family: family.to_owned(),
        witcode_user_id: account.witcode_user_id,
        account_identity: account.account_identity,
        jwt,
        access_token,
        coding_plan_api_key: api_key,
        kind,
        organization_id,
        project_id,
    }))
}

fn high_speed_auth(material: &HostAccountMaterial) -> HighspeedInferenceAuth {
    HighspeedInferenceAuth {
        account_scope: Some(material.account_identity.clone()),
        owner_key: Some(owner_key_for_user(&material.witcode_user_id)),
        witcode_jwt: material.jwt.clone(),
        family: material.family.clone(),
        coding_plan_authorization: material.access_token.clone(),
        target_type: if material.kind.ends_with("-team") {
            "TEAM".to_owned()
        } else {
            "INDIVIDUAL".to_owned()
        },
        organization_id: material.organization_id.clone(),
        project_id: material.project_id.clone(),
    }
}

fn off_peak_provider_id(family: &str) -> &'static str {
    if family == "zai" {
        witcode_misc_services::off_peak::OFF_PEAK_PROVIDER_ID_ZAI
    } else {
        witcode_misc_services::off_peak::OFF_PEAK_PROVIDER_ID_BIGMODEL
    }
}

/// Inference-auth resolver for the `highspeed-card` service.
pub fn high_speed_inference_auth_resolver(
    paths: &WitcodePaths,
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
    setting_service: Arc<SettingService>,
) -> InferenceAuthResolver {
    let paths = paths.clone();
    Arc::new(move || {
        let paths = paths.clone();
        let credentials = Arc::clone(&oauth_credentials);
        let settings = Arc::clone(&setting_service);
        boxed_static(async move {
            match resolve_account_material(&paths, &credentials, &settings).await? {
                Some(material) => Ok(high_speed_auth(&material)),
                None => Err(ServiceError::named(
                    "HighspeedUnavailable",
                    "highspeed inference requires an active WitCode account",
                )),
            }
        })
    })
}

/// Draw-request header provider for the high-speed HTTP transport.
pub fn high_speed_draw_headers_provider(
    paths: &WitcodePaths,
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
    setting_service: Arc<SettingService>,
) -> HighspeedHeaderProvider {
    let paths = paths.clone();
    Arc::new(move || {
        let paths = paths.clone();
        let credentials = Arc::clone(&oauth_credentials);
        let settings = Arc::clone(&setting_service);
        boxed_static(async move {
            let Some(material) = resolve_account_material(&paths, &credentials, &settings).await?
            else {
                return Err(ServiceError::named(
                    "HighspeedUnavailable",
                    "highspeed draw requires an active WitCode account",
                ));
            };
            build_highspeed_coding_plan_auth_headers(&high_speed_auth(&material))
        })
    })
}

/// Healthy-identity resolver for `highspeed-card` backed by the shared OAuth
/// session identity material (`v1:<sha256(witcodeUserId)>` owner key).
pub fn high_speed_healthy_identity_resolver(
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
) -> HealthyIdentityResolver {
    Arc::new(move || {
        let credentials = Arc::clone(&oauth_credentials);
        boxed_static(async move {
            match resolve_identity_material(&credentials).await? {
                Some(identity) => Ok(Some(high_speed_healthy_identity(&identity))),
                None => Ok(None),
            }
        })
    })
}

/// Healthy-request header provider for the high-speed HTTP transport backed by
/// the shared OAuth session identity; fails explicitly when signed out.
pub fn high_speed_healthy_headers_provider(
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
) -> HighspeedHeaderProvider {
    Arc::new(move || {
        let credentials = Arc::clone(&oauth_credentials);
        boxed_static(async move {
            let Some(identity) = resolve_identity_material(&credentials).await? else {
                return Err(ServiceError::named(
                    "HighspeedUnavailable",
                    "highspeed healthy requires a signed-in WitCode identity",
                ));
            };
            Ok(vec![(
                "Authorization".to_owned(),
                normalize_bearer(&identity.witcode_jwt_token),
            )])
        })
    })
}

/// Coding-plan entitlement gate for the `highspeed-card` service.
pub fn high_speed_coding_plan_supported_resolver(
    paths: &WitcodePaths,
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
    setting_service: Arc<SettingService>,
) -> BoolResolver {
    let paths = paths.clone();
    Arc::new(move || {
        let paths = paths.clone();
        let credentials = Arc::clone(&oauth_credentials);
        let settings = Arc::clone(&setting_service);
        boxed_static(async move {
            match resolve_account_material(&paths, &credentials, &settings).await {
                Ok(Some(_)) => Ok(true),
                Ok(None) => Ok(false),
                Err(_) => Ok(false),
            }
        })
    })
}

/// Model-coverage resolver backed by the shared provider runtime registry.
pub fn high_speed_model_covered_resolver(
    provider_runtime: Arc<ProviderRuntime>,
) -> ModelCoveredResolver {
    Arc::new(move |provider_id: String, model_id: String| {
        let runtime = Arc::clone(&provider_runtime);
        boxed_static(async move {
            let snapshot = runtime.ensure_started().await?;
            let covered = snapshot
                .resolution
                .registry_providers
                .iter()
                .any(|provider| {
                    provider.provider_id == provider_id
                        && provider
                            .models
                            .iter()
                            .any(|model| model.model_id == model_id)
                });
            Ok(covered)
        })
    })
}

/// Coding-plan support resolver for the `off-peak-task` service.
pub fn off_peak_coding_plan_support_resolver(
    paths: &WitcodePaths,
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
    setting_service: Arc<SettingService>,
) -> OffPeakCodingPlanSupportResolver {
    let paths = paths.clone();
    Arc::new(move || {
        let paths = paths.clone();
        let credentials = Arc::clone(&oauth_credentials);
        let settings = Arc::clone(&setting_service);
        boxed_static(async move {
            match resolve_account_material(&paths, &credentials, &settings).await {
                Ok(Some(material)) => Ok(OffPeakCodingPlanSupport::supported(
                    material.kind,
                    material.family.clone(),
                    off_peak_provider_id(&material.family),
                )),
                Ok(None) => Ok(OffPeakCodingPlanSupport::unsupported(
                    "connection_unselected",
                )),
                Err(error) => Ok(OffPeakCodingPlanSupport::unsupported(error.message)),
            }
        })
    })
}

/// Off-peak model selection resolver mapping the account family to the
/// built-in off-peak idle-plan provider.
pub fn off_peak_model_selection_resolver(
    paths: &WitcodePaths,
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
    setting_service: Arc<SettingService>,
) -> OffPeakModelSelectionResolver {
    let paths = paths.clone();
    Arc::new(move |query: OffPeakModelSelectionQuery| {
        let paths = paths.clone();
        let credentials = Arc::clone(&oauth_credentials);
        let settings = Arc::clone(&setting_service);
        boxed_static(async move {
            match resolve_account_material(&paths, &credentials, &settings).await? {
                Some(material) => Ok(Some(witcode_misc_services::ModelSelection::with_reasoning(
                    off_peak_provider_id(&material.family),
                    query.model_id,
                    query.reasoning_level,
                ))),
                None => Ok(None),
            }
        })
    })
}

/// `OffPeakServerClient` backed by the Host credential material and the
/// configured WitCode API origin. Each request resolves fresh credentials so
/// account switches take effect without restarting the Host.
#[derive(Clone)]
pub struct HostOffPeakServerClient {
    origin: String,
    paths: WitcodePaths,
    oauth_credentials: Arc<dyn OAuthCredentialAccess>,
    setting_service: Arc<SettingService>,
}

impl HostOffPeakServerClient {
    pub fn new(
        origin: impl Into<String>,
        paths: WitcodePaths,
        oauth_credentials: Arc<dyn OAuthCredentialAccess>,
        setting_service: Arc<SettingService>,
    ) -> Self {
        Self {
            origin: origin.into(),
            paths,
            oauth_credentials,
            setting_service,
        }
    }

    async fn client(&self) -> ServiceResult<witcode_misc_services::HttpOffPeakServerClient> {
        let Some(material) =
            resolve_account_material(&self.paths, &self.oauth_credentials, &self.setting_service)
                .await?
        else {
            return Err(ServiceError::named(
                "OffPeakCredentialsUnavailable",
                "No active WitCode account is signed in",
            ));
        };
        let Some(coding_plan_api_key) = material.coding_plan_api_key else {
            return Err(ServiceError::named(
                "OffPeakCredentialsUnavailable",
                "Coding plan API key is unavailable for the active account",
            ));
        };
        let credentials = OffPeakCredentials {
            jwt: material.jwt,
            coding_plan_api_key,
            kind: material.kind,
            organization_id: material.organization_id,
            project_id: material.project_id,
        };
        Ok(witcode_misc_services::HttpOffPeakServerClient::new(
            witcode_misc_services::HttpOffPeakServerClientOptions::new(
                self.origin.clone(),
                credentials,
            ),
        ))
    }
}

impl OffPeakServerClient for HostOffPeakServerClient {
    fn get_take_number_availability(
        &self,
    ) -> StaticFuture<ServiceResult<OffPeakTakeNumberAvailability>> {
        let client = self.clone();
        boxed_static(async move { client.client().await?.get_take_number_availability().await })
    }

    fn take_ticket(&self, task_id: String) -> StaticFuture<ServiceResult<OffPeakTakeTicketResult>> {
        let client = self.clone();
        boxed_static(async move { client.client().await?.take_ticket(task_id).await })
    }

    fn batch_status(
        &self,
        ticket_ids: Vec<String>,
    ) -> StaticFuture<ServiceResult<OffPeakBatchStatusResult>> {
        let client = self.clone();
        boxed_static(async move { client.client().await?.batch_status(ticket_ids).await })
    }

    fn settle(&self, ticket_id: String) -> StaticFuture<ServiceResult<()>> {
        let client = self.clone();
        boxed_static(async move { client.client().await?.settle(ticket_id).await })
    }
}

// ---------------------------------------------------------------------------
// Token / device-mid providers for misc services and conversation-share
// ---------------------------------------------------------------------------

/// Token provider for `marketing-touch` backed by the shared Host credential
/// store (`witcodejwt`).
pub fn marketing_token_provider(credential_store: CredentialStore) -> MarketingTokenProvider {
    Arc::new(move || {
        let store = credential_store.clone();
        boxed_static(async move {
            match tokio::task::spawn_blocking(move || load_jwt_token(&store)).await {
                Ok(Ok(token)) => Ok(token),
                Ok(Err(message)) => Err(ServiceError::named("CredentialStoreError", message)),
                Err(error) => Err(ServiceError::new(format!(
                    "credential load task failed: {error}"
                ))),
            }
        })
    })
}

/// Device-mid provider for `marketing-touch` reading the Host telemetry state
/// file.
pub fn marketing_device_mid_provider(paths: WitcodePaths) -> MarketingDeviceMidProvider {
    let state_file = paths.telemetry_state_file();
    Arc::new(move || load_or_create_device_mid(&state_file))
}

/// Token provider for `conversation-share` backed by the shared Host
/// credential store (`witcodejwt`).
pub fn share_token_provider(credential_store: CredentialStore) -> ShareTokenProvider {
    Arc::new(move || {
        let store = credential_store.clone();
        let future: TokenFuture = Box::pin(async move {
            tokio::task::spawn_blocking(move || load_jwt_token(&store))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
        });
        future
    })
}
