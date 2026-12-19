//! `witcode-rpc` channel handlers for the implemented Host services.
//!
//! The dispatch convention mirrors upstream `ProxyChannel.fromService`: the wire
//! argument of a `call` is a positional argument array (`[]` for zero-arg
//! methods), results are JSON values (`Value::Undefined` for `void`), unknown
//! methods return `Method not found: <command>` and unknown events return
//! `Event not found: <event>` (never a silent success).

use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value as Json};
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::SERVICE_CHANNELS;

use crate::broadcast::{broadcast_message_to_wire, BroadcastClaimLease, BroadcastService};
use crate::contract::channels as channel_names;
use crate::credential::{CredentialService, RecoverStoreResult};
use crate::error::feature_disabled;
use crate::onboarding::OnboardingRecordService;
use crate::setting::SettingService;
use crate::system::SystemService;
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, optional_arg, required_arg,
    string_arg, value_to_json,
};

const RECOVERY_FEATURE_DISABLED_ERROR: &str =
    "Credential store recovery is only available from local Desktop";

/// Looks up the channel name constant in `witcode_shared::SERVICE_CHANNELS`.
fn shared_channel_name(key: &str) -> &'static str {
    SERVICE_CHANNELS
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, name)| *name)
        .expect("witcode-shared SERVICE_CHANNELS must contain the WitCode v4.2 service key")
}

fn channel_name_setting() -> &'static str {
    shared_channel_name("Setting")
}

fn channel_name_credential() -> &'static str {
    shared_channel_name("Credential")
}

fn channel_name_system() -> &'static str {
    shared_channel_name("System")
}

fn channel_name_onboarding_record() -> &'static str {
    shared_channel_name("OnboardingRecord")
}

fn channel_name_broadcast() -> &'static str {
    shared_channel_name("Broadcast")
}

fn to_json<T: Serialize>(value: &T) -> Result<Json, Error> {
    serde_json::to_value(value)
        .map_err(|error| Error::new(format!("Unable to serialize result: {error}")))
}

fn to_wire<T: Serialize>(value: &T) -> Result<Value, Error> {
    Ok(json_to_value(to_json(value)?))
}

fn void_result() -> Value {
    Value::Undefined
}

fn optional_json_arg(args: &[&Value], index: usize) -> Result<Option<Json>, Error> {
    match optional_arg(args, index) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(value_to_json(value))),
    }
}

fn lease_from_arg(arg: &Value) -> Result<BroadcastClaimLease, Error> {
    let lease_json = value_to_json(arg);
    let object = lease_json
        .as_object()
        .ok_or_else(|| Error::new("lease must be an object"))?;
    let key = match object.get("key") {
        Some(Json::String(text)) => text.clone(),
        _ => return Err(Error::new("lease.key must be a string")),
    };
    let token = match object.get("token") {
        Some(Json::String(text)) => text.clone(),
        _ => return Err(Error::new("lease.token must be a string")),
    };
    Ok(BroadcastClaimLease { key, token })
}

// ── Setting channel ───────────────────────────────────────────────────────────

pub struct SettingChannel {
    service: Arc<SettingService>,
}

impl SettingChannel {
    pub fn new(service: Arc<SettingService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_setting()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "get" => {
                let settings = self.service.get().await?;
                to_wire(&settings)
            }
            "getUserInstructions" => {
                let instructions = self.service.get_user_instructions().await?;
                to_wire(&instructions)
            }
            "saveUserInstructions" => {
                let content_arg = required_arg(&args, 0, "content")?;
                let content = string_arg(content_arg, "content")?;
                let result = self.service.save_user_instructions(&content).await?;
                to_wire(&result)
            }
            "update" => {
                let patch_arg = required_arg(&args, 0, "patch")?;
                let patch = value_to_json(patch_arg);
                let keys: Vec<String> = match patch_arg {
                    Value::Object(entries) => entries.iter().map(|(key, _)| key.clone()).collect(),
                    _ => Vec::new(),
                };
                let expected = optional_json_arg(&args, 1)?;
                self.service
                    .update_ordered(&patch, expected.as_ref(), keys)
                    .await?;
                Ok(void_result())
            }
            "updateDataBaseDir" => {
                let new_dir = match optional_arg(&args, 0) {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(string_arg(value, "newDir")?),
                };
                self.service
                    .update_data_base_dir(new_dir.as_deref())
                    .await?;
                Ok(void_result())
            }
            other => Err(method_not_found(other)),
        }
    }

    fn subscribe(&self, event: &str, listener: EventListener) -> Result<Subscription, Error> {
        if event != "onDidUpdate" {
            return Err(event_not_found(event));
        }
        let service = Arc::clone(&self.service);
        let id = service.subscribe_updates(Arc::new(move |updated| {
            let payload = json!({ "keys": updated.keys });
            listener(json_to_value(payload));
        }));
        let subscription_service = Arc::clone(&self.service);
        Ok(Subscription::new(move || {
            subscription_service.unsubscribe_updates(id);
        }))
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for SettingChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.subscribe(event, listener)
    }
}

// ── Credential channel ────────────────────────────────────────────────────────

pub struct CredentialChannel {
    service: Arc<CredentialService>,
    /// Effective RPC recovery scope (`scopeCredentialServiceForRpc`).
    local_desktop_recovery: bool,
}

impl CredentialChannel {
    pub fn new(service: Arc<CredentialService>) -> Self {
        let local_desktop_recovery = service.local_desktop_recovery_enabled();
        Self {
            service,
            local_desktop_recovery,
        }
    }

    pub fn with_local_desktop_recovery(mut self, enabled: bool) -> Self {
        self.local_desktop_recovery = enabled || self.local_desktop_recovery;
        self
    }

    pub fn channel_name() -> &'static str {
        channel_name_credential()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "load" => {
                let key = string_arg(required_arg(&args, 0, "key")?, "key")?;
                match self.service.rpc_load(&key)? {
                    Some(value) => Ok(Value::String(value)),
                    None => Ok(Value::Null),
                }
            }
            "save" => {
                let key = string_arg(required_arg(&args, 0, "key")?, "key")?;
                let value = string_arg(required_arg(&args, 1, "value")?, "value")?;
                self.service.rpc_save(&key, &value)?;
                Ok(void_result())
            }
            "delete" => {
                let key = string_arg(required_arg(&args, 0, "key")?, "key")?;
                self.service.rpc_delete(&key)?;
                Ok(void_result())
            }
            "inspectStore" => {
                if !self.local_desktop_recovery {
                    return Err(feature_disabled(RECOVERY_FEATURE_DISABLED_ERROR));
                }
                let result = self.service.inspect_store()?;
                to_wire(&result)
            }
            "recoverStore" => {
                if !self.local_desktop_recovery {
                    return Err(feature_disabled(RECOVERY_FEATURE_DISABLED_ERROR));
                }
                let expected = string_arg(required_arg(&args, 0, "expected")?, "expected")?;
                let result: RecoverStoreResult = self.service.recover_store(&expected)?;
                to_wire(&result)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for CredentialChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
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

// ── System channel ────────────────────────────────────────────────────────────

pub struct SystemChannel {
    service: Arc<SystemService>,
}

impl SystemChannel {
    pub fn new(service: Arc<SystemService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_system()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "info" => {
                let info = self.service.info().await?;
                to_wire(&info)
            }
            "listIntegratedTerminalShells" => {
                let shells = self.service.list_integrated_terminal_shells().await?;
                to_wire(&shells)
            }
            "probeIntranet" => {
                let request = value_to_json(required_arg(&args, 0, "request")?);
                let result = self.service.probe_intranet(&request).await?;
                to_wire(&result)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for SystemChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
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

// ── Onboarding record channel ─────────────────────────────────────────────────

pub struct OnboardingRecordChannel {
    service: Arc<OnboardingRecordService>,
}

impl OnboardingRecordChannel {
    pub fn new(service: Arc<OnboardingRecordService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_onboarding_record()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "appendRecord" => {
                let device_mid = string_arg(required_arg(&args, 0, "deviceMid")?, "deviceMid")?;
                let entry_input = optional_json_arg(&args, 1)?.unwrap_or(Json::Null);
                self.service
                    .append_record(&device_mid, &entry_input)
                    .await?;
                Ok(void_result())
            }
            "claimAnonymousRecord" => {
                self.service.claim_anonymous_record().await?;
                Ok(void_result())
            }
            "clearRecords" => {
                self.service.clear_records().await?;
                Ok(void_result())
            }
            "dismissOnboarding" => {
                let device_mid = string_arg(required_arg(&args, 0, "deviceMid")?, "deviceMid")?;
                self.service.dismiss_onboarding(&device_mid).await?;
                Ok(void_result())
            }
            "getLatestEntry" => match self.service.get_latest_entry().await? {
                Some(entry) => to_wire(&entry),
                None => Ok(Value::Null),
            },
            "getRecords" => match self.service.get_records().await? {
                Some(records) => to_wire(&records),
                None => Ok(Value::Null),
            },
            "shouldOnboard" => {
                let device_mid = string_arg(required_arg(&args, 0, "deviceMid")?, "deviceMid")?;
                let result = self.service.should_onboard(&device_mid).await?;
                Ok(Value::Bool(result))
            }
            "syncSettingsFromRecord" => match self.service.sync_settings_from_record().await? {
                Some(patch) => to_wire(&patch),
                None => Ok(Value::Null),
            },
            "updateRecordPreferences" => {
                let patch = optional_json_arg(&args, 0)?.unwrap_or(Json::Null);
                self.service.update_record_preferences(&patch).await?;
                Ok(void_result())
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for OnboardingRecordChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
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

// ── Broadcast channel ─────────────────────────────────────────────────────────

pub struct BroadcastChannel {
    service: Arc<BroadcastService>,
}

impl BroadcastChannel {
    pub fn new(service: Arc<BroadcastService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_broadcast()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "send" => {
                let message = value_to_json(required_arg(&args, 0, "message")?);
                self.service.send(&message)?;
                Ok(void_result())
            }
            "acquireClaim" => {
                let key = string_arg(required_arg(&args, 0, "key")?, "key")?;
                let result = self.service.acquire_claim(&key);
                to_wire(&result)
            }
            "commitClaim" => {
                let lease = lease_from_arg(required_arg(&args, 0, "lease")?)?;
                self.service.commit_claim(&lease);
                Ok(void_result())
            }
            "releaseClaim" => {
                let lease = lease_from_arg(required_arg(&args, 0, "lease")?)?;
                self.service.release_claim(&lease);
                Ok(void_result())
            }
            "tryClaim" => {
                let key = string_arg(required_arg(&args, 0, "key")?, "key")?;
                Ok(Value::Bool(self.service.try_claim(&key)))
            }
            other => Err(method_not_found(other)),
        }
    }

    fn subscribe(&self, event: &str, listener: EventListener) -> Result<Subscription, Error> {
        if event != "onMessage" {
            return Err(event_not_found(event));
        }
        let id = self.service.subscribe_messages(Arc::new(move |message| {
            listener(broadcast_message_to_wire(&message));
        }));
        let subscription_service = Arc::clone(&self.service);
        Ok(Subscription::new(move || {
            subscription_service.unsubscribe_messages(id);
        }))
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for BroadcastChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.subscribe(event, listener)
    }
}

// ── Registration helpers ──────────────────────────────────────────────────────

/// Services to register on a `ChannelServer` via [`register_all`].
pub struct LocalServiceSet {
    pub setting: Arc<SettingService>,
    pub credential: Arc<CredentialService>,
    pub system: Arc<SystemService>,
    pub onboarding_record: Arc<OnboardingRecordService>,
    pub broadcast: Arc<BroadcastService>,
}

impl LocalServiceSet {
    pub fn new(
        setting: Arc<SettingService>,
        credential: Arc<CredentialService>,
        system: Arc<SystemService>,
        onboarding_record: Arc<OnboardingRecordService>,
        broadcast: Arc<BroadcastService>,
    ) -> Self {
        Self {
            setting,
            credential,
            system,
            onboarding_record,
            broadcast,
        }
    }
}

/// Registration options. `local_desktop_recovery` mirrors the upstream
/// `scopeCredentialServiceForRpc(service, localDesktopRecovery)` opt-in: it is
/// `false` by default so `credential.inspectStore` / `credential.recoverStore`
/// fail closed with `feature_disabled`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegisterOptions {
    pub local_desktop_recovery: bool,
}

impl RegisterOptions {
    pub fn local_desktop() -> Self {
        Self {
            local_desktop_recovery: true,
        }
    }
}

pub fn register_setting_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<SettingService>,
) {
    server.register_channel(
        channel_name_setting(),
        Arc::new(SettingChannel::new(service)),
    );
}

pub fn register_credential_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<CredentialService>,
) {
    server.register_channel(
        channel_name_credential(),
        Arc::new(CredentialChannel::new(service)),
    );
}

pub fn register_system_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<SystemService>,
) {
    server.register_channel(channel_name_system(), Arc::new(SystemChannel::new(service)));
}

pub fn register_onboarding_record_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<OnboardingRecordService>,
) {
    server.register_channel(
        channel_name_onboarding_record(),
        Arc::new(OnboardingRecordChannel::new(service)),
    );
}

pub fn register_broadcast_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<BroadcastService>,
) {
    server.register_channel(
        channel_name_broadcast(),
        Arc::new(BroadcastChannel::new(service)),
    );
}

/// Registers all five channel handlers (`setting`, `credential`, `system`,
/// `onboarding-record`, `broadcast`) on the given server.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    services: &LocalServiceSet,
    options: RegisterOptions,
) {
    register_setting_channel(server, Arc::clone(&services.setting));
    let credential_channel = CredentialChannel::new(Arc::clone(&services.credential))
        .with_local_desktop_recovery(options.local_desktop_recovery);
    server.register_channel(channel_name_credential(), Arc::new(credential_channel));
    register_system_channel(server, Arc::clone(&services.system));
    register_onboarding_record_channel(server, Arc::clone(&services.onboarding_record));
    register_broadcast_channel(server, Arc::clone(&services.broadcast));
}

/// Channel names implemented by this crate (resolved from
/// `witcode_shared::SERVICE_CHANNELS`), for self-checks against contract JSON.
pub fn implemented_channel_names() -> [&'static str; 5] {
    [
        channel_name_setting(),
        channel_name_credential(),
        channel_name_system(),
        channel_name_onboarding_record(),
        channel_name_broadcast(),
    ]
}

/// Returns the contract channel names for this crate, checked against the
/// local `contract::channels` constants.
pub fn contract_channel_name_matches_shared(name: &str) -> bool {
    name == channel_names::SETTING
        || name == channel_names::CREDENTIAL
        || name == channel_names::SYSTEM
        || name == channel_names::ONBOARDING_RECORD
        || name == channel_names::BROADCAST
}
