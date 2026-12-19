//! Stage A [`CapabilityHost`] implementation backed by `ExtensionRuntime`.
//!
//! The supervisor authorizes every capability call/subscription against the
//! plugin declarations, protocols and user grants before delegating here. This
//! host performs the remaining strict input validation, maps the Stage A
//! ("renderer relay") capabilities onto the existing `ExtensionRuntime` relays
//! and subscription buses, and fails every other capability closed with
//! `host-unavailable`.
//!
//! Stage A capabilities:
//!
//! - `workbench.visibleSessions`, `workbench.onDidChange`, `workbench.startDraft`
//! - `env.get`, `env.onDidChange`
//! - `grants.request`
//! - `notifications.show`
//! - `views.open` (`app`, `workspace` and optional `sessionId` scope)
//!
//! All other capabilities (`settings.*`, `models.*`, `sessions.*`, `context.*`)
//! return `host-unavailable` until a later stage wires their backends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Map, Value as Json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use witcode_extension_supervisor::{
    get_capability, CapabilityFuture, CapabilityHost, CapabilitySubscriptionMessage,
    ExtensionError, ExtensionSupervisor, SupervisorError,
};
use witcode_extensions::wire::value_to_json;
use witcode_extensions::ExtensionRuntime;
use witcode_rpc::{EventListener, Subscription};

static NEXT_SUBSCRIPTION_TOKEN: AtomicU64 = AtomicU64::new(0);

const SUBSCRIPTION_ACK_RETRY_WINDOW: Duration = Duration::from_secs(2);
const SUBSCRIPTION_ACK_RETRY_DELAY: Duration = Duration::from_millis(5);
/// Maximum number of concurrently active capability subscriptions per host
/// (Stage A is not expected to need more). A bounded subscription table keeps
/// the per-subscription listener + pusher task + event channel bounded even for
/// a misbehaving plugin.
pub const MAX_CAPABILITY_SUBSCRIPTIONS: usize = 64;
const WORKBENCH_DRAFT_TEXT_MAX_LENGTH: usize = 4000;
const NOTIFICATION_TITLE_MAX_LENGTH: usize = 64;
const NOTIFICATION_BODY_MAX_LENGTH: usize = 240;
const SESSION_ID_MAX_LENGTH: usize = 200;

/// Resolves a session id to the workspace reference (`{workspacePath, workspaceIdentity?}`)
/// required to turn a `views.open` `{sessionId}` scope into a resolved session scope.
///
/// Stage A only needs this for `views.open`; it lets the host wire any session
/// service/lookup without pulling that dependency into the capability host.
pub trait ExtensionSessionWorkspaceResolver: Send + Sync + 'static {
    /// Returns `Ok(Some(workspace))` with a `{workspacePath, workspaceIdentity?}` object,
    /// `Ok(None)` when the session does not exist, or `Err(message)` when resolution failed.
    fn resolve_workspace(&self, session_id: &str) -> Result<Option<Json>, String>;
}

impl<F> ExtensionSessionWorkspaceResolver for F
where
    F: Fn(&str) -> Result<Option<Json>, String> + Send + Sync + 'static,
{
    fn resolve_workspace(&self, session_id: &str) -> Result<Option<Json>, String> {
        self(session_id)
    }
}

struct SubscriptionEntry {
    /// Dropping the runtime subscription removes the listener (and closes the event sender).
    _guard: Subscription,
    task: Option<JoinHandle<()>>,
    token: u64,
    #[allow(dead_code)]
    plugin_id: String,
    #[allow(dead_code)]
    capability_id: String,
}

/// Host capability bridge for Stage A.
pub struct HostCapabilityHost {
    runtime: Arc<ExtensionRuntime>,
    /// Supervisor handle injected after `ExtensionSupervisor::new` (the
    /// supervisor owns this host, so it cannot be a constructor argument).
    ///
    /// This is deliberately clearable (`Option`), not a `OnceLock`: the
    /// supervisor actor holds `Arc<Self>`, so permanently storing an
    /// `ExtensionSupervisor` here would form an `Arc` cycle
    /// (`Host -> Supervisor -> Actor -> Host`) that prevents both the actor's
    /// `Shutdown` from ever being sent and the host/runtime from being released.
    /// `dispose()` clears it, and the bridge clears it in `Drop`.
    supervisor: Arc<Mutex<Option<ExtensionSupervisor>>>,
    session_resolver: Option<Arc<dyn ExtensionSessionWorkspaceResolver>>,
    subscriptions: Arc<Mutex<HashMap<String, SubscriptionEntry>>>,
    runtime_handle: Option<tokio::runtime::Handle>,
    disposed: AtomicBool,
}

impl HostCapabilityHost {
    pub fn new(runtime: Arc<ExtensionRuntime>) -> Self {
        Self {
            runtime,
            supervisor: Arc::new(Mutex::new(None)),
            session_resolver: None,
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            // Capture the runtime handle eagerly so subscription listeners invoked from
            // synchronous callers can still spawn the push task.
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
            disposed: AtomicBool::new(false),
        }
    }

    pub fn with_session_resolver(
        mut self,
        resolver: Arc<dyn ExtensionSessionWorkspaceResolver>,
    ) -> Self {
        self.session_resolver = Some(resolver);
        self
    }

    /// Injects the supervisor handle after `ExtensionSupervisor::new` has been called
    /// (the supervisor owns this capability host, so the handle cannot be a constructor
    /// argument).
    pub fn set_supervisor(&self, supervisor: ExtensionSupervisor) {
        *lock(&self.supervisor) = Some(supervisor);
    }

    /// Drops the stored supervisor handle (breaking the host <-> actor cycle).
    pub(crate) fn clear_supervisor(&self) {
        let previous = lock(&self.supervisor).take();
        drop(previous);
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// Fails every subscription closed: aborts pusher tasks, drops the runtime
    /// listeners and releases the supervisor handle. Idempotent.
    pub fn dispose(&self) {
        // Flipping `disposed` and draining the table under the same lock as
        // `subscribe`'s final registration guarantees that a subscription
        // cannot be inserted after dispose has drained the table.
        let entries: Vec<SubscriptionEntry> = {
            let mut map = lock(&self.subscriptions);
            self.disposed.store(true, Ordering::SeqCst);
            map.drain().map(|(_, entry)| entry).collect()
        };
        self.clear_supervisor();
        for mut entry in entries {
            if let Some(task) = entry.task.take() {
                task.abort();
            }
        }
    }

    fn current_handle(&self) -> Option<tokio::runtime::Handle> {
        self.runtime_handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
    }

    fn resolve_views_scope(&self, scope: ScopeInput) -> Result<Json, ExtensionError> {
        resolve_scope(self.session_resolver.as_ref(), scope)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn map_ext_failure(failure: witcode_extensions::ExtFailure) -> ExtensionError {
    ExtensionError::new(failure.code, failure.message)
}

// ── input validation (mirrors the vendor zod schemas) ───────────────────────

fn invalid(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(message)
}

fn reject_unknown(
    map: &Map<String, Json>,
    allowed: &[&str],
    what: &str,
) -> Result<(), ExtensionError> {
    if let Some(field) = map
        .keys()
        .find(|candidate| !allowed.contains(&candidate.as_str()))
    {
        return Err(invalid(format!("{what}: unknown field: {field}")));
    }
    Ok(())
}

/// `z.undefined()` capabilities: over the JSON-RPC wire a missing input arrives as
/// `null`; an empty object is accepted as an equivalent no-argument payload.
fn ensure_no_input(input: &Json, capability_id: &str) -> Result<(), ExtensionError> {
    match input {
        Json::Null => Ok(()),
        Json::Object(map) if map.is_empty() => Ok(()),
        Json::Object(map) => Err(invalid(format!(
            "{capability_id}: unknown field: {}",
            map.keys().next().map(String::as_str).unwrap_or("")
        ))),
        _ => Err(invalid(format!("{capability_id}: takes no input"))),
    }
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn is_valid_local_id(value: &str) -> bool {
    let length = utf16_len(value);
    (1..=64).contains(&length)
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

fn parse_workspace_ref(value: &Json, what: &str) -> Result<Json, ExtensionError> {
    let Some(map) = value.as_object() else {
        return Err(invalid(format!("{what} must be an object")));
    };
    reject_unknown(map, &["workspacePath", "workspaceIdentity"], what)?;
    let workspace_path = match map.get("workspacePath") {
        Some(Json::String(text)) if !text.is_empty() => text.clone(),
        _ => {
            return Err(invalid(format!(
                "{what}.workspacePath must be a non-empty string"
            )))
        }
    };
    let mut out = Map::new();
    out.insert("workspacePath".to_owned(), Json::String(workspace_path));
    if let Some(identity) = map.get("workspaceIdentity") {
        match identity {
            Json::String(text) if !text.is_empty() => {
                out.insert("workspaceIdentity".to_owned(), Json::String(text.clone()));
            }
            _ => {
                return Err(invalid(format!(
                    "{what}.workspaceIdentity must be a non-empty string"
                )))
            }
        }
    }
    Ok(Json::Object(out))
}

fn parse_start_draft(input: &Json) -> Result<(String, Option<Json>), ExtensionError> {
    let what = "workbench.startDraft";
    let Some(map) = input.as_object() else {
        return Err(invalid(format!("{what}: input must be an object")));
    };
    reject_unknown(map, &["text", "workspace"], what)?;
    let text = match map.get("text") {
        Some(Json::String(text)) => {
            if text.trim().is_empty() {
                return Err(invalid(format!("{what}.text must not be blank")));
            }
            if utf16_len(text) > WORKBENCH_DRAFT_TEXT_MAX_LENGTH {
                return Err(invalid(format!(
                    "{what}.text must be at most {WORKBENCH_DRAFT_TEXT_MAX_LENGTH} characters"
                )));
            }
            text.clone()
        }
        _ => return Err(invalid(format!("{what}.text must be a string"))),
    };
    let workspace = match map.get("workspace") {
        Some(value) => Some(parse_workspace_ref(value, &format!("{what}.workspace"))?),
        None => None,
    };
    Ok((text, workspace))
}

fn parse_notifications_show(
    input: &Json,
) -> Result<(String, String, Option<String>), ExtensionError> {
    let what = "notifications.show";
    let Some(map) = input.as_object() else {
        return Err(invalid(format!("{what}: input must be an object")));
    };
    reject_unknown(map, &["title", "body", "target"], what)?;
    let title = match map.get("title") {
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || utf16_len(trimmed) > NOTIFICATION_TITLE_MAX_LENGTH {
                return Err(invalid(format!(
                    "{what}.title must be 1-{NOTIFICATION_TITLE_MAX_LENGTH} characters"
                )));
            }
            trimmed.to_owned()
        }
        _ => return Err(invalid(format!("{what}.title must be a string"))),
    };
    let body = match map.get("body") {
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || utf16_len(trimmed) > NOTIFICATION_BODY_MAX_LENGTH {
                return Err(invalid(format!(
                    "{what}.body must be 1-{NOTIFICATION_BODY_MAX_LENGTH} characters"
                )));
            }
            trimmed.to_owned()
        }
        _ => return Err(invalid(format!("{what}.body must be a string"))),
    };
    let view = match map.get("target") {
        None => None,
        Some(Json::Object(target)) => {
            reject_unknown(target, &["view"], &format!("{what}.target"))?;
            match target.get("view") {
                Some(Json::String(view)) if is_valid_local_id(view) => Some(view.clone()),
                _ => {
                    return Err(invalid(format!(
                        "{what}.target.view must be a valid local id"
                    )))
                }
            }
        }
        Some(_) => return Err(invalid(format!("{what}.target must be an object"))),
    };
    Ok((title, body, view))
}

#[derive(Debug, Clone, PartialEq)]
enum ScopeInput {
    App,
    Workspace(Json),
    SessionId(String),
}

fn parse_views_open(input: &Json) -> Result<(String, ScopeInput), ExtensionError> {
    let what = "views.open";
    let Some(map) = input.as_object() else {
        return Err(invalid(format!("{what}: input must be an object")));
    };
    reject_unknown(map, &["viewId", "scope"], what)?;
    let view_id = match map.get("viewId") {
        Some(Json::String(view_id)) if is_valid_local_id(view_id) => view_id.clone(),
        _ => return Err(invalid(format!("{what}.viewId must be a valid local id"))),
    };
    let scope = match map.get("scope") {
        None => ScopeInput::App,
        Some(Json::String(text)) if text == "app" => ScopeInput::App,
        Some(Json::String(_)) => {
            return Err(invalid(format!(
                "{what}.scope must be \"app\" or an object"
            )))
        }
        Some(Json::Object(object)) => {
            if object.len() != 1 {
                return Err(invalid(format!(
                    "{what}.scope must be \"app\", {{ workspace }} or {{ sessionId }}"
                )));
            }
            if let Some(workspace) = object.get("workspace") {
                ScopeInput::Workspace(parse_workspace_ref(
                    workspace,
                    &format!("{what}.scope.workspace"),
                )?)
            } else if let Some(session_id) = object.get("sessionId") {
                match session_id {
                    Json::String(text)
                        if !text.is_empty() && utf16_len(text) <= SESSION_ID_MAX_LENGTH =>
                    {
                        ScopeInput::SessionId(text.clone())
                    }
                    _ => {
                        return Err(invalid(format!(
                            "{what}.scope.sessionId must be a non-empty string of at most {SESSION_ID_MAX_LENGTH} characters"
                        )))
                    }
                }
            } else {
                return Err(invalid(format!(
                    "{what}.scope must be \"app\", {{ workspace }} or {{ sessionId }}"
                )));
            }
        }
        Some(_) => {
            return Err(invalid(format!(
                "{what}.scope must be \"app\" or an object"
            )))
        }
    };
    Ok((view_id, scope))
}

fn resolve_scope(
    resolver: Option<&Arc<dyn ExtensionSessionWorkspaceResolver>>,
    scope: ScopeInput,
) -> Result<Json, ExtensionError> {
    match scope {
        ScopeInput::App => Ok(json!({ "kind": "app" })),
        ScopeInput::Workspace(workspace) => {
            Ok(json!({ "kind": "workspace", "workspace": workspace }))
        }
        ScopeInput::SessionId(session_id) => {
            let resolver = resolver.ok_or_else(|| {
                ExtensionError::host_unavailable(
                    "views.open session scope requires a session workspace resolver",
                )
            })?;
            let resolved = match resolver.resolve_workspace(&session_id) {
                Ok(Some(workspace)) => workspace,
                Ok(None) => {
                    // Preserve the established `invalid-input` contract for an
                    // unknown session (covered by extension_supervisor_wiring),
                    // but use the same generic message as resolver failures so
                    // internal error details never reach the plugin.
                    return Err(ExtensionError::invalid_input(
                        "views.open: session workspace is not available",
                    ));
                }
                Err(message) => {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %message,
                        "views.open session workspace resolver failed"
                    );
                    return Err(ExtensionError::host_unavailable(
                        "views.open: session workspace is not available",
                    ));
                }
            };
            let workspace = parse_workspace_ref(&resolved, "views.open resolved workspace")
                .map_err(|_| {
                    ExtensionError::internal(
                        "session workspace resolver returned an invalid workspace",
                    )
                })?;
            Ok(json!({
                "kind": "session",
                "workspace": workspace,
                "sessionId": session_id,
            }))
        }
    }
}

// ── workbench projection (drops draftModel) ─────────────────────────────────

fn visible_sessions(report: Option<&Json>) -> Vec<Json> {
    let Some(sessions) = report
        .and_then(|report| report.get("sessions"))
        .and_then(Json::as_array)
    else {
        return Vec::new();
    };
    sessions
        .iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let session_id = object.get("sessionId")?.as_str()?;
            let workspace = object.get("workspace")?;
            let is_draft = object.get("isDraft")?.as_bool()?;
            let focused = object.get("focused")?.as_bool()?;
            Some(json!({
                "sessionId": session_id,
                "workspace": workspace,
                "isDraft": is_draft,
                "focused": focused,
            }))
        })
        .collect()
}

fn project_workbench_event(report: &Json) -> Json {
    json!({ "sessions": visible_sessions(Some(report)) })
}

// ── subscription pusher ─────────────────────────────────────────────────────

fn remove_entry_if_token(
    subscriptions: &Arc<Mutex<HashMap<String, SubscriptionEntry>>>,
    subscription_id: &str,
    token: u64,
) {
    let removed = {
        let mut map = lock(subscriptions);
        let matches = map
            .get(subscription_id)
            .map(|entry| entry.token == token)
            .unwrap_or(false);
        if matches {
            map.remove(subscription_id)
        } else {
            None
        }
    };
    // Dropping the guard removes the runtime listener and closes the event sender;
    // this pusher returns right after cleanup, so detaching its own handle is fine.
    drop(removed);
}

async fn run_subscription_pusher(
    supervisor: Arc<Mutex<Option<ExtensionSupervisor>>>,
    subscriptions: Arc<Mutex<HashMap<String, SubscriptionEntry>>>,
    subscription_id: String,
    token: u64,
    mut rx: mpsc::UnboundedReceiver<Json>,
) {
    let mut initial_pending = true;
    while let Some(event) = rx.recv().await {
        let retry_deadline = tokio::time::Instant::now() + SUBSCRIPTION_ACK_RETRY_WINDOW;
        loop {
            let Some(handle) = lock(&supervisor).clone() else {
                if !initial_pending || tokio::time::Instant::now() >= retry_deadline {
                    tracing::warn!(
                        %subscription_id,
                        "capability subscription push failed: supervisor handle is not attached"
                    );
                    remove_entry_if_token(&subscriptions, &subscription_id, token);
                    return;
                }
                tokio::time::sleep(SUBSCRIPTION_ACK_RETRY_DELAY).await;
                continue;
            };
            match handle
                .push_subscription_message(
                    subscription_id.clone(),
                    CapabilitySubscriptionMessage::Event {
                        event: event.clone(),
                    },
                )
                .await
            {
                Ok(()) => {
                    initial_pending = false;
                    break;
                }
                Err(SupervisorError::Unavailable(message))
                    if initial_pending && message.contains("unknown subscription") =>
                {
                    // The initial event is queued synchronously during `subscribe`, before the
                    // supervisor actor has processed the `HostSubscribeFinished` acknowledgement.
                    // Retry briefly until the subscription becomes active.
                    if tokio::time::Instant::now() >= retry_deadline {
                        tracing::warn!(
                            %subscription_id,
                            "capability subscription initial event could not be delivered: {message}"
                        );
                        remove_entry_if_token(&subscriptions, &subscription_id, token);
                        return;
                    }
                    tokio::time::sleep(SUBSCRIPTION_ACK_RETRY_DELAY).await;
                }
                Err(error) => {
                    tracing::warn!(
                        %subscription_id,
                        "capability subscription push failed: {error}"
                    );
                    remove_entry_if_token(&subscriptions, &subscription_id, token);
                    return;
                }
            }
        }
    }
}

fn remove_subscription(
    subscriptions: &Arc<Mutex<HashMap<String, SubscriptionEntry>>>,
    subscription_id: &str,
) {
    let removed = {
        let mut map = lock(subscriptions);
        map.remove(subscription_id)
    };
    if let Some(mut entry) = removed {
        if let Some(task) = entry.task.take() {
            task.abort();
        }
    }
}

impl CapabilityHost for HostCapabilityHost {
    fn is_available(&self) -> bool {
        !self.is_disposed()
    }

    fn call<'a>(
        &'a self,
        plugin_id: &'a str,
        capability_id: &'a str,
        input: &'a Json,
    ) -> CapabilityFuture<'a, Result<Json, ExtensionError>> {
        Box::pin(async move {
            if self.is_disposed() {
                return Err(ExtensionError::new(
                    "disposed",
                    "host capability bridge is disposed",
                ));
            }
            match capability_id {
                "workbench.visibleSessions" => {
                    ensure_no_input(input, capability_id)?;
                    let report = self.runtime.workbench();
                    Ok(Json::Array(visible_sessions(report.as_ref())))
                }
                "workbench.startDraft" => {
                    let (text, workspace) = parse_start_draft(input)?;
                    self.runtime
                        .request_start_draft(plugin_id, &text, workspace)
                        .await
                        .map_err(map_ext_failure)?;
                    Ok(Json::Null)
                }
                "env.get" => {
                    ensure_no_input(input, capability_id)?;
                    self.runtime.env().ok_or_else(|| {
                        ExtensionError::host_unavailable(
                            "no window has reported the app environment",
                        )
                    })
                }
                "grants.request" => {
                    ensure_no_input(input, capability_id)?;
                    let granted = self
                        .runtime
                        .request_grant(plugin_id)
                        .await
                        .map_err(map_ext_failure)?;
                    Ok(json!({ "granted": granted }))
                }
                "notifications.show" => {
                    let (title, body, view) = parse_notifications_show(input)?;
                    self.runtime
                        .request_notification(plugin_id, &title, &body, view.as_deref())
                        .await
                        .map_err(map_ext_failure)
                }
                "views.open" => {
                    let (view_id, scope) = parse_views_open(input)?;
                    let resolved = self.resolve_views_scope(scope)?;
                    self.runtime
                        .request_open(plugin_id, &view_id, Some(resolved))
                        .await
                        .map_err(map_ext_failure)?;
                    Ok(Json::Null)
                }
                other => {
                    if get_capability(other).is_some() {
                        Err(ExtensionError::host_unavailable(format!(
                            "capability {other} is not available in this host"
                        )))
                    } else {
                        Err(ExtensionError::not_declared(format!(
                            "unknown capability: {other}"
                        )))
                    }
                }
            }
        })
    }

    fn subscribe<'a>(
        &'a self,
        plugin_id: &'a str,
        capability_id: &'a str,
        subscription_id: &'a str,
        input: &'a Json,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async move {
            if self.is_disposed() {
                return Err(ExtensionError::new(
                    "disposed",
                    "host capability bridge is disposed",
                ));
            }
            match capability_id {
                "workbench.onDidChange" | "env.onDidChange" => {}
                other => {
                    return if get_capability(other).is_some() {
                        Err(ExtensionError::host_unavailable(format!(
                            "capability subscription {other} is not available in this host"
                        )))
                    } else {
                        Err(ExtensionError::not_declared(format!(
                            "unknown capability: {other}"
                        )))
                    };
                }
            }
            ensure_no_input(input, capability_id)?;
            let Some(handle) = self.current_handle() else {
                return Err(ExtensionError::host_unavailable(
                    "no Tokio runtime handle is available for capability subscriptions",
                ));
            };

            let token = NEXT_SUBSCRIPTION_TOKEN.fetch_add(1, Ordering::SeqCst) + 1;
            let (tx, rx) = mpsc::unbounded_channel::<Json>();
            let project_events = capability_id == "workbench.onDidChange";
            let listener: EventListener = Arc::new(move |value: witcode_rpc::Value| {
                let event = value_to_json(&value);
                let event = if project_events {
                    project_workbench_event(&event)
                } else {
                    event
                };
                let _ = tx.send(event);
            });
            let mut guard_slot = Some(match capability_id {
                "workbench.onDidChange" => self.runtime.subscribe_workbench(listener),
                "env.onDidChange" => self.runtime.subscribe_env(listener),
                _ => unreachable!("capability kind validated above"),
            });

            let (start_tx, start_rx) = oneshot::channel::<()>();
            let supervisor = Arc::clone(&self.supervisor);
            let subscriptions = Arc::clone(&self.subscriptions);
            let task_subscription_id = subscription_id.to_owned();
            let mut task_slot = Some(handle.spawn(async move {
                if start_rx.await.is_err() {
                    return;
                }
                run_subscription_pusher(supervisor, subscriptions, task_subscription_id, token, rx)
                    .await;
            }));
            let mut replaced: Option<SubscriptionEntry> = None;
            let registration = {
                let mut map = lock(&self.subscriptions);
                if self.disposed.load(Ordering::SeqCst) {
                    Err(ExtensionError::new(
                        "disposed",
                        "host capability bridge is disposed",
                    ))
                } else if !map.contains_key(subscription_id)
                    && map.len() >= MAX_CAPABILITY_SUBSCRIPTIONS
                {
                    Err(ExtensionError::new(
                        "limit-exceeded",
                        format!(
                            "capability subscription limit exceeded (max {MAX_CAPABILITY_SUBSCRIPTIONS})"
                        ),
                    ))
                } else {
                    replaced = map.insert(
                        subscription_id.to_owned(),
                        SubscriptionEntry {
                            _guard: guard_slot
                                .take()
                                .expect("guard is present before registration"),
                            task: task_slot.take(),
                            token,
                            plugin_id: plugin_id.to_owned(),
                            capability_id: capability_id.to_owned(),
                        },
                    );
                    Ok(())
                }
            };
            if let Err(error) = registration {
                if let Some(task) = task_slot.take() {
                    task.abort();
                }
                drop(guard_slot);
                return Err(error);
            }
            if let Some(mut old) = replaced {
                if let Some(task) = old.task.take() {
                    task.abort();
                }
            }
            let _ = start_tx.send(());
            Ok(())
        })
    }

    fn unsubscribe<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async move {
            remove_subscription(&self.subscriptions, subscription_id);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use witcode_extensions::ExtensionOptions;
    use witcode_storage::paths::WitcodePaths;

    fn test_runtime(dir: &tempfile::TempDir) -> Arc<ExtensionRuntime> {
        ExtensionRuntime::new(ExtensionOptions::new(WitcodePaths::with_base_dir(
            dir.path().join("base"),
        )))
    }

    #[test]
    fn no_input_validation_accepts_null_and_empty_object() {
        assert!(ensure_no_input(&Json::Null, "env.get").is_ok());
        assert!(ensure_no_input(&json!({}), "env.get").is_ok());
        assert!(ensure_no_input(&json!({ "extra": true }), "env.get").is_err());
        assert!(ensure_no_input(&json!([]), "env.get").is_err());
        assert!(ensure_no_input(&json!("x"), "env.get").is_err());
    }

    #[test]
    fn draft_input_is_validated_strictly() {
        let (text, workspace) = parse_start_draft(&json!({
            "text": "  draft text ",
            "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "id-1" }
        }))
        .expect("valid draft input");
        assert_eq!(text, "  draft text ");
        assert_eq!(
            workspace,
            Some(json!({ "workspacePath": "C:/ws", "workspaceIdentity": "id-1" }))
        );

        assert_eq!(
            parse_start_draft(&json!({ "text": "ok" }))
                .expect("no workspace")
                .1,
            None
        );
        assert!(parse_start_draft(&json!({ "text": "   " })).is_err());
        assert!(parse_start_draft(&json!({ "text": "x".repeat(4001) })).is_err());
        assert!(parse_start_draft(&json!({ "text": "ok", "extra": 1 })).is_err());
        assert!(parse_start_draft(&json!({
            "text": "ok",
            "workspace": { "workspacePath": "" }
        }))
        .is_err());
        assert!(parse_start_draft(&json!({
            "text": "ok",
            "workspace": { "workspacePath": "C:/ws", "remoteSessionId": "r" }
        }))
        .is_err());
    }

    #[test]
    fn notification_input_is_trimmed_and_bounded() {
        let (title, body, view) = parse_notifications_show(&json!({
            "title": "  Hello  ",
            "body": "  Body  ",
            "target": { "view": "panel" }
        }))
        .expect("valid notification input");
        assert_eq!(title, "Hello");
        assert_eq!(body, "Body");
        assert_eq!(view.as_deref(), Some("panel"));

        assert!(parse_notifications_show(&json!({ "title": " ", "body": "b" })).is_err());
        assert!(parse_notifications_show(&json!({ "title": "t", "body": " " })).is_err());
        assert!(parse_notifications_show(&json!({
            "title": "x".repeat(65),
            "body": "b"
        }))
        .is_err());
        assert!(parse_notifications_show(&json!({
            "title": "t",
            "body": "x".repeat(241)
        }))
        .is_err());
        assert!(parse_notifications_show(&json!({
            "title": "t",
            "body": "b",
            "target": { "view": "Bad View" }
        }))
        .is_err());
        assert!(parse_notifications_show(&json!({
            "title": "t",
            "body": "b",
            "target": { "view": "panel", "extra": 1 }
        }))
        .is_err());
        assert!(parse_notifications_show(&json!({
            "title": "t",
            "body": "b",
            "extra": 1
        }))
        .is_err());
    }

    #[test]
    fn views_open_input_and_scope_resolution() {
        assert_eq!(
            parse_views_open(&json!({ "viewId": "panel" })).expect("default scope"),
            ("panel".to_owned(), ScopeInput::App)
        );
        assert_eq!(
            parse_views_open(&json!({ "viewId": "panel", "scope": "app" })).expect("app"),
            ("panel".to_owned(), ScopeInput::App)
        );
        let (_, workspace_scope) = parse_views_open(&json!({
            "viewId": "panel",
            "scope": { "workspace": { "workspacePath": "C:/ws" } }
        }))
        .expect("workspace scope");
        assert_eq!(
            workspace_scope,
            ScopeInput::Workspace(json!({ "workspacePath": "C:/ws" }))
        );
        let (_, session_scope) = parse_views_open(&json!({
            "viewId": "panel",
            "scope": { "sessionId": "session-1" }
        }))
        .expect("session scope");
        assert_eq!(session_scope, ScopeInput::SessionId("session-1".to_owned()));

        assert!(parse_views_open(&json!({ "viewId": "Bad" })).is_err());
        assert!(parse_views_open(&json!({ "viewId": "panel", "extra": 1 })).is_err());
        assert!(parse_views_open(&json!({ "viewId": "panel", "scope": "workspace" })).is_err());
        assert!(parse_views_open(&json!({
            "viewId": "panel",
            "scope": { "sessionId": "s", "workspace": { "workspacePath": "C:/ws" } }
        }))
        .is_err());
        assert!(parse_views_open(&json!({
            "viewId": "panel",
            "scope": { "sessionId": "" }
        }))
        .is_err());
        assert!(parse_views_open(&json!({
            "viewId": "panel",
            "scope": {}
        }))
        .is_err());

        // No resolver -> session scope fails closed with host-unavailable.
        let error = resolve_scope(None, ScopeInput::SessionId("s1".to_owned()))
            .expect_err("session scope needs a resolver");
        assert_eq!(error.code, "host-unavailable");

        let resolver: Arc<dyn ExtensionSessionWorkspaceResolver> =
            Arc::new(|session_id: &str| -> Result<Option<Json>, String> {
                match session_id {
                    "session-1" => Ok(Some(json!({
                        "workspacePath": "C:/ws/session",
                        "workspaceIdentity": "ws-1"
                    }))),
                    "boom" => Err("lookup failed".to_owned()),
                    _ => Ok(None),
                }
            });
        assert_eq!(
            resolve_scope(
                Some(&resolver),
                ScopeInput::SessionId("session-1".to_owned())
            )
            .expect("resolved"),
            json!({
                "kind": "session",
                "workspace": { "workspacePath": "C:/ws/session", "workspaceIdentity": "ws-1" },
                "sessionId": "session-1"
            })
        );
        let missing = resolve_scope(Some(&resolver), ScopeInput::SessionId("other".to_owned()))
            .expect_err("missing session");
        assert_eq!(missing.code, "invalid-input");
        let failed = resolve_scope(Some(&resolver), ScopeInput::SessionId("boom".to_owned()))
            .expect_err("failed lookup");
        assert_eq!(failed.code, "host-unavailable");
        assert_eq!(missing.message, failed.message);
        assert!(!missing.message.contains("other"));
        assert!(!failed.message.contains("lookup failed"));
    }

    #[test]
    fn length_limits_count_utf16_code_units() {
        assert_eq!(utf16_len("a"), 1);
        assert_eq!(utf16_len("😀"), 2);

        // 2000 emoji = 4000 UTF-16 code units (allowed); one more exceeds the limit.
        let allowed = "😀".repeat(2000);
        assert!(parse_start_draft(&json!({ "text": allowed })).is_ok());
        let too_long = "😀".repeat(2001);
        assert!(parse_start_draft(&json!({ "text": too_long })).is_err());

        // 32 emoji = 64 UTF-16 code units (allowed); 33 emoji exceeds.
        let title_allowed = "😀".repeat(32);
        assert!(parse_notifications_show(&json!({
            "title": title_allowed,
            "body": "b"
        }))
        .is_ok());
        let title_too_long = "😀".repeat(33);
        assert!(parse_notifications_show(&json!({
            "title": title_too_long,
            "body": "b"
        }))
        .is_err());

        // 120 emoji = 240 UTF-16 code units (allowed); 121 exceeds.
        let body_allowed = "😀".repeat(120);
        assert!(parse_notifications_show(&json!({
            "title": "t",
            "body": body_allowed
        }))
        .is_ok());
        assert!(parse_notifications_show(&json!({
            "title": "t",
            "body": "😀".repeat(121)
        }))
        .is_err());

        // 100 emoji = 200 UTF-16 code units (allowed); 101 exceeds.
        let session_allowed = "😀".repeat(100);
        assert!(parse_views_open(&json!({
            "viewId": "panel",
            "scope": { "sessionId": session_allowed }
        }))
        .is_ok());
        assert!(parse_views_open(&json!({
            "viewId": "panel",
            "scope": { "sessionId": "😀".repeat(101) }
        }))
        .is_err());
    }

    #[tokio::test]
    async fn stage_a_calls_are_validated_mapped_and_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = test_runtime(&dir);
        let host = HostCapabilityHost::new(Arc::clone(&runtime));

        let events = Arc::new(Mutex::new(Vec::<Json>::new()));
        let sink = Arc::clone(&events);
        let _workbench_sub =
            runtime.subscribe_workbench(Arc::new(move |value: witcode_rpc::Value| {
                sink.lock().unwrap().push(value_to_json(&value));
            }));
        // Initial workbench frame is the empty list.
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[json!({ "sessions": [] })]
        );

        // No workbench report yet -> empty session array.
        assert_eq!(
            host.call("demo", "workbench.visibleSessions", &Json::Null)
                .await
                .expect("visible sessions"),
            json!([])
        );
        // No env report yet -> host-unavailable.
        let error = host
            .call("demo", "env.get", &Json::Null)
            .await
            .expect_err("env must be unavailable before report");
        assert_eq!(error.code, "host-unavailable");

        // Report workbench with a draftModel: capability output must drop it.
        let report = json!({
            "sessions": [{
                "sessionId": "s1",
                "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
                "isDraft": false,
                "focused": true,
                "draftModel": { "providerId": "p", "modelId": "m" }
            }]
        });
        runtime.set_workbench(report);
        assert_eq!(
            host.call("demo", "workbench.visibleSessions", &Json::Null)
                .await
                .expect("visible sessions"),
            json!([{
                "sessionId": "s1",
                "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
                "isDraft": false,
                "focused": true
            }])
        );
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[1]["sessions"][0]["sessionId"], "s1");
        }

        // Env report: get returns {locale}; subscription delivers changes.
        let env_events = Arc::new(Mutex::new(Vec::<Json>::new()));
        let env_sink = Arc::clone(&env_events);
        let _env_sub = runtime.subscribe_env(Arc::new(move |value: witcode_rpc::Value| {
            env_sink.lock().unwrap().push(value_to_json(&value));
        }));
        assert!(env_events.lock().unwrap().is_empty());
        runtime.set_env(json!({ "locale": "zh-CN" }));
        assert_eq!(
            host.call("demo", "env.get", &Json::Null)
                .await
                .expect("env get"),
            json!({ "locale": "zh-CN" })
        );
        assert_eq!(
            *env_events.lock().unwrap(),
            vec![json!({ "locale": "zh-CN" })]
        );

        // Strict input validation on capability calls.
        let error = host
            .call("demo", "workbench.visibleSessions", &json!({ "extra": 1 }))
            .await
            .expect_err("unknown field rejected");
        assert_eq!(error.code, "invalid-input");
        let error = host
            .call("demo", "env.get", &json!("input"))
            .await
            .expect_err("non-object rejected");
        assert_eq!(error.code, "invalid-input");
        let error = host
            .call(
                "demo",
                "views.open",
                &json!({ "viewId": "panel", "scope": { "sessionId": "s1" } }),
            )
            .await
            .expect_err("session scope without resolver");
        assert_eq!(error.code, "host-unavailable");

        // grants.request without a declared manifest grants list returns empty granted set.
        assert_eq!(
            host.call("demo", "grants.request", &Json::Null)
                .await
                .expect("grants.request"),
            json!({ "granted": [] })
        );

        // Non-Stage-A capabilities fail closed; unknown ids are not declared.
        let error = host
            .call("demo", "models.list", &Json::Null)
            .await
            .expect_err("models.list is Stage B");
        assert_eq!(error.code, "host-unavailable");
        let error = host
            .call("demo", "does.notExist", &Json::Null)
            .await
            .expect_err("unknown capability");
        assert_eq!(error.code, "not-declared");
        let error = host
            .subscribe("demo", "context.onDidChange", "sub-1", &Json::Null)
            .await
            .expect_err("context.onDidChange is Stage C");
        assert_eq!(error.code, "host-unavailable");
        let error = host
            .subscribe(
                "demo",
                "workbench.onDidChange",
                "sub-2",
                &json!({ "extra": 1 }),
            )
            .await
            .expect_err("subscribe input is strict");
        assert_eq!(error.code, "invalid-input");
    }

    #[tokio::test]
    async fn subscriptions_register_and_unsubscribe_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = test_runtime(&dir);
        let host = HostCapabilityHost::new(runtime);

        host.subscribe("demo", "env.onDidChange", "sub-1", &Json::Null)
            .await
            .expect("subscribe env");
        assert_eq!(lock(&host.subscriptions).len(), 1);
        // Duplicate subscription id replaces the previous entry.
        let _ = host
            .subscribe("demo", "env.onDidChange", "sub-1", &Json::Null)
            .await;
        assert_eq!(lock(&host.subscriptions).len(), 1);

        host.unsubscribe("sub-1").await.expect("first unsubscribe");
        assert!(lock(&host.subscriptions).is_empty());
        host.unsubscribe("sub-1")
            .await
            .expect("idempotent unsubscribe");
        host.unsubscribe("missing")
            .await
            .expect("unknown unsubscribe");

        host.subscribe("demo", "workbench.onDidChange", "sub-2", &Json::Null)
            .await
            .expect("subscribe workbench");
        assert_eq!(lock(&host.subscriptions).len(), 1);
        host.dispose();
        assert!(host.is_disposed());
        assert!(!host.is_available());
        assert!(lock(&host.subscriptions).is_empty());
        let error = host
            .call("demo", "env.get", &Json::Null)
            .await
            .expect_err("disposed host fails closed");
        assert_eq!(error.code, "disposed");
        let error = host.unsubscribe("anything").await.err();
        assert!(
            error.is_none(),
            "unsubscribe stays idempotent after dispose"
        );
        let error = host
            .subscribe("demo", "env.onDidChange", "sub-after-dispose", &Json::Null)
            .await
            .expect_err("disposed host rejects new subscriptions");
        assert_eq!(error.code, "disposed");
        assert!(lock(&host.subscriptions).is_empty());
    }

    #[tokio::test]
    async fn subscriptions_are_bounded_and_dispose_cancels_concurrent_registration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = test_runtime(&dir);
        let host = Arc::new(HostCapabilityHost::new(runtime));

        for index in 0..MAX_CAPABILITY_SUBSCRIPTIONS {
            host.subscribe(
                "demo",
                "env.onDidChange",
                &format!("sub-{index}"),
                &Json::Null,
            )
            .await
            .expect("subscription within limit");
        }
        assert_eq!(
            lock(&host.subscriptions).len(),
            MAX_CAPABILITY_SUBSCRIPTIONS
        );
        let error = host
            .subscribe("demo", "env.onDidChange", "sub-over-limit", &Json::Null)
            .await
            .expect_err("subscription beyond limit must fail closed");
        assert_eq!(error.code, "limit-exceeded");
        assert_eq!(
            lock(&host.subscriptions).len(),
            MAX_CAPABILITY_SUBSCRIPTIONS
        );
        // Replacing an existing id does not count as an additional subscription.
        host.subscribe("demo", "env.onDidChange", "sub-0", &Json::Null)
            .await
            .expect("replacing same id stays within limit");
        assert_eq!(
            lock(&host.subscriptions).len(),
            MAX_CAPABILITY_SUBSCRIPTIONS
        );

        // Race concurrent registrations against disposal: no registration may survive.
        let mut tasks = Vec::new();
        for index in 0..8 {
            let host = Arc::clone(&host);
            let id = format!("race-{index}");
            tasks.push(tokio::spawn(async move {
                let _ = host
                    .subscribe("demo", "env.onDidChange", &id, &Json::Null)
                    .await;
            }));
        }
        host.dispose();
        for task in tasks {
            task.await.expect("registration task");
        }
        assert!(lock(&host.subscriptions).is_empty());
        let error = host
            .subscribe("demo", "env.onDidChange", "after", &Json::Null)
            .await
            .expect_err("disposed");
        assert_eq!(error.code, "disposed");
    }
}
