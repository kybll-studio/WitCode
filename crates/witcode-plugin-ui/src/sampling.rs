//! `plugin-ui-sampling` service (mirrors upstream
//! `pluginUiSamplingService.ts` plus the agent-side `McpUiSamplingCalls` state
//! machine in `apps/witcode-cli/.../mcp-ui/samplingCalls.ts`).
//!
//! The service owns the per-instance operation ledger: duplicate operation ids
//! are rejected, terminal markers prevent replay after cancel, concurrency is
//! bounded per agent / per session and per instance, operations time out after
//! `MCP_APPS_SAMPLING_TIMEOUT_MS` by default, and cancellation aborts the
//! in-flight backend call.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use witcode_rpc::{CancellationToken, CancellationTokenSource, Error};

use crate::bridge::{PluginUiBridgeService, PluginUiFuture};
use crate::error::{bridge_error, invalid_params, protocol_error};
use crate::model::*;

/// Maximum number of per-instance ledgers kept in memory. Idle ledgers (no
/// in-flight sampling call) are evicted oldest-first when the cap is reached so
/// forged/random instance tokens cannot grow the ledger map without bound.
pub const MCP_APPS_SAMPLING_MAX_LEDGERS: usize = 256;

/// Maximum total operation markers (active + terminal) retained across every
/// ledger. Together with [`MCP_APPS_SAMPLING_MAX_OPERATIONS`] this bounds the
/// memory a hostile caller can pin by spraying operation ids.
pub const MCP_APPS_SAMPLING_MAX_TOTAL_OPERATIONS: usize = 8192;

/// Injectable execution backend for sampling requests.
pub trait PluginUiSamplingBackend: Send + Sync {
    fn sample(
        &self,
        _params: PluginUiSamplingParams,
        _cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, McpAppsSamplingResult> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI sampling is unavailable in this runtime",
            ))
        })
    }

    fn cancel_sampling(
        &self,
        _params: &PluginUiCancelSamplingParams,
    ) -> PluginUiFuture<'_, PluginUiCancelCallResult> {
        Box::pin(async { Ok(PluginUiCancelCallResult { cancelled: false }) })
    }
}

/// Injectable instance/scope validator for sampling requests.
///
/// Every `sample` / `cancelSampling` entry validates the caller-supplied
/// workspace/session/plugin/server/instance scope through this validator
/// before touching ledgers or the backend. Without one the service fails
/// closed (`unavailable`) instead of skipping validation.
pub trait PluginUiSamplingInstanceValidator: Send + Sync {
    fn validate_instance<'a>(&'a self, scope: &'a PluginUiPluginScope) -> PluginUiFuture<'a, ()>;
}

impl PluginUiSamplingInstanceValidator for PluginUiBridgeService {
    fn validate_instance<'a>(&'a self, scope: &'a PluginUiPluginScope) -> PluginUiFuture<'a, ()> {
        Box::pin(async move { PluginUiBridgeService::validate_instance(self, scope).await })
    }
}

/// Options for [`PluginUiSamplingService`].
#[derive(Clone)]
pub struct PluginUiSamplingOptions {
    pub backend: Option<Arc<dyn PluginUiSamplingBackend>>,
    pub timeout: Duration,
    /// Instance/scope validator invoked before every sampling operation (and
    /// again before a successful result is released). `None` fails closed.
    pub validator: Option<Arc<dyn PluginUiSamplingInstanceValidator>>,
}

impl Default for PluginUiSamplingOptions {
    fn default() -> Self {
        Self {
            backend: None,
            timeout: Duration::from_millis(MCP_APPS_SAMPLING_TIMEOUT_MS),
            validator: None,
        }
    }
}

impl std::fmt::Debug for PluginUiSamplingOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiSamplingOptions")
            .field("backend", &self.backend.as_ref().map(|_| "<backend>"))
            .field("timeout", &self.timeout)
            .field("validator", &self.validator.as_ref().map(|_| "<validator>"))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortReason {
    Cancelled,
    TimedOut,
}

struct ActiveCall {
    /// Unique per call attempt. Completion cleanup only clears the ledger slot
    /// when the stored call id still matches, so a stale cancelled call can
    /// never overwrite a newer call that reused the same token/operationId
    /// after `invalidate_instance`.
    id: u64,
    source: CancellationTokenSource,
    reason: Arc<Mutex<Option<AbortReason>>>,
}

impl ActiveCall {
    fn abort(&self, reason: AbortReason) {
        {
            let mut slot = self
                .reason
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        self.source.cancel();
    }
}

#[derive(Default)]
struct Ledger {
    /// `Some(active)` while running; `None` is a terminal marker (cancelled or
    /// completed) that permanently retires the operation id.
    calls: HashMap<String, Option<ActiveCall>>,
}

#[derive(Default)]
struct SamplingState {
    ledgers: HashMap<String, Ledger>,
    /// Least-recently-used order of ledger tokens (oldest at the front).
    ledger_order: VecDeque<String>,
    session_active: HashMap<String, usize>,
    /// In-flight call ids mapped to their session key. Counts are released
    /// exactly once per live call: either by the call's own completion cleanup
    /// or by `invalidate_instance`, whichever removes the id first.
    live_calls: HashMap<u64, String>,
    active: usize,
    /// Total operation markers (active + terminal) across all ledgers.
    ledger_entries: usize,
    next_call_id: u64,
}

impl SamplingState {
    fn touch(&mut self, token: &str) {
        if let Some(index) = self.ledger_order.iter().position(|entry| entry == token) {
            self.ledger_order.remove(index);
        }
        self.ledger_order.push_back(token.to_owned());
    }

    fn drop_ledger(&mut self, token: &str) -> Option<Ledger> {
        let ledger = self.ledgers.remove(token)?;
        self.ledger_entries = self.ledger_entries.saturating_sub(ledger.calls.len());
        if let Some(index) = self.ledger_order.iter().position(|entry| entry == token) {
            self.ledger_order.remove(index);
        }
        Some(ledger)
    }

    fn evict_one_idle_ledger(&mut self, protect: &str) -> bool {
        let candidate = self.ledger_order.iter().find_map(|token| {
            if token == protect {
                return None;
            }
            self.ledgers
                .get(token)
                .filter(|ledger| ledger.calls.values().all(Option::is_none))
                .map(|_| token.clone())
        });
        match candidate {
            Some(token) => {
                self.drop_ledger(&token);
                true
            }
            None => false,
        }
    }

    /// Makes room for one new ledger/operation marker, evicting idle ledgers
    /// oldest-first. Active calls are never evicted.
    fn ensure_capacity(&mut self, token: &str) -> Result<(), Error> {
        let creating_ledger = !self.ledgers.contains_key(token);
        while (creating_ledger && self.ledgers.len() >= MCP_APPS_SAMPLING_MAX_LEDGERS)
            || self.ledger_entries >= MCP_APPS_SAMPLING_MAX_TOTAL_OPERATIONS
        {
            if !self.evict_one_idle_ledger(token) {
                return Err(protocol_error(
                    -32000,
                    "Sampling operation limit reached; reopen the App",
                ));
            }
        }
        Ok(())
    }

    fn release_live_call(&mut self, call_id: u64) {
        if let Some(session_key) = self.live_calls.remove(&call_id) {
            self.active = self.active.saturating_sub(1);
            let remaining = self
                .session_active
                .get(&session_key)
                .copied()
                .unwrap_or(0)
                .saturating_sub(1);
            if remaining == 0 {
                self.session_active.remove(&session_key);
            } else {
                self.session_active.insert(session_key, remaining);
            }
        }
    }
}

/// `plugin-ui-sampling` Host service.
pub struct PluginUiSamplingService {
    backend: Option<Arc<dyn PluginUiSamplingBackend>>,
    validator: Option<Arc<dyn PluginUiSamplingInstanceValidator>>,
    timeout: Duration,
    state: Mutex<SamplingState>,
}

impl std::fmt::Debug for PluginUiSamplingService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiSamplingService")
            .field("has_backend", &self.backend.is_some())
            .field("has_validator", &self.validator.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Default for PluginUiSamplingService {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancelled_error() -> Error {
    protocol_error(-32000, "Sampling cancelled")
}

fn timed_out_error() -> Error {
    protocol_error(-32000, "Sampling timed out")
}

fn abort_error(reason: Option<AbortReason>) -> Error {
    match reason {
        Some(AbortReason::TimedOut) => timed_out_error(),
        _ => cancelled_error(),
    }
}

fn validation_unavailable_error() -> Error {
    bridge_error(
        "unavailable",
        "Plugin UI sampling instance validation is unavailable in this runtime",
    )
}

impl PluginUiSamplingService {
    /// Creates a service with no backend; `sample` fails with `unavailable`
    /// and `cancelSampling` reports `{ cancelled: false }` like upstream.
    pub fn new() -> Self {
        Self::with_options(PluginUiSamplingOptions::default())
    }

    pub fn with_backend(backend: Arc<dyn PluginUiSamplingBackend>) -> Self {
        Self::with_options(PluginUiSamplingOptions {
            backend: Some(backend),
            ..PluginUiSamplingOptions::default()
        })
    }

    pub fn with_options(options: PluginUiSamplingOptions) -> Self {
        Self {
            backend: options.backend,
            validator: options.validator,
            timeout: options.timeout,
            state: Mutex::new(SamplingState::default()),
        }
    }

    /// Number of currently active sampling operations across all instances.
    pub fn active_operation_count(&self) -> usize {
        lock(&self.state).active
    }

    /// Number of per-instance ledgers currently retained.
    pub fn ledger_count(&self) -> usize {
        lock(&self.state).ledgers.len()
    }

    /// Total operation markers (active + terminal) retained across all ledgers.
    pub fn tracked_operation_count(&self) -> usize {
        lock(&self.state).ledger_entries
    }

    /// Aborts every active operation for an instance token and retires its
    /// ledger (mirrors upstream instance-close abort of `McpUiSamplingCalls`).
    /// Active counters are released synchronously so the invalidated
    /// instance's capacity is freed immediately and the stale tasks' cleanup
    /// cannot double-decrement them.
    pub fn invalidate_instance(&self, instance_token: &str) {
        let mut state = lock(&self.state);
        let Some(ledger) = state.drop_ledger(instance_token) else {
            return;
        };
        let mut aborted = 0usize;
        for slot in ledger.calls.into_values().flatten() {
            aborted += 1;
            state.release_live_call(slot.id);
            slot.abort(AbortReason::Cancelled);
        }
        if aborted > 0 {
            tracing::debug!(
                instance = instance_token,
                aborted,
                "Plugin UI sampling ledger invalidated"
            );
        }
    }

    pub async fn sample(
        &self,
        params: PluginUiSamplingParams,
    ) -> Result<McpAppsSamplingResult, Error> {
        params
            .validate()
            .map_err(|error| invalid_params("sample", error.message()))?;
        // Validate the caller-supplied instance/scope before touching local
        // ledgers or the sampling backend. The validator is awaited without
        // holding the sampling state lock so bridge lifecycle hooks cannot
        // deadlock with this service.
        let validator = self
            .validator
            .clone()
            .ok_or_else(validation_unavailable_error)?;
        validator.validate_instance(&params.scope).await?;
        let backend = self.backend.clone().ok_or_else(|| {
            bridge_error(
                "unavailable",
                "Plugin UI sampling is unavailable in this runtime",
            )
        })?;

        let token_key = params.scope.instance.token.clone();
        let session_key = params.scope.session_id.clone();
        let operation_id = params.operation_id.clone();
        let (source, reason, call_id) = {
            let mut state = lock(&self.state);
            let active_here = state
                .ledgers
                .get(&token_key)
                .map(|ledger| ledger.calls.values().any(Option::is_some))
                .unwrap_or(false);
            let ledger_len = state
                .ledgers
                .get(&token_key)
                .map(|ledger| ledger.calls.len())
                .unwrap_or(0);
            if state
                .ledgers
                .get(&token_key)
                .is_some_and(|ledger| ledger.calls.contains_key(&operation_id))
            {
                return Err(protocol_error(-32602, "Duplicate sampling operationId"));
            }
            if ledger_len >= MCP_APPS_SAMPLING_MAX_OPERATIONS {
                return Err(protocol_error(
                    -32000,
                    "Sampling operation limit reached; reopen the App",
                ));
            }
            let session_count = state.session_active.get(&session_key).copied().unwrap_or(0);
            if state.active >= MCP_APPS_SAMPLING_MAX_PER_AGENT
                || session_count >= MCP_APPS_SAMPLING_MAX_PER_SESSION
                || active_here
            {
                return Err(protocol_error(-32000, "Sampling busy"));
            }
            state.ensure_capacity(&token_key)?;
            state.next_call_id = state.next_call_id.wrapping_add(1);
            let call_id = state.next_call_id;
            let source = CancellationTokenSource::new();
            let reason = Arc::new(Mutex::new(None));
            let ledger = state.ledgers.entry(token_key.clone()).or_default();
            ledger.calls.insert(
                operation_id.clone(),
                Some(ActiveCall {
                    id: call_id,
                    source: source.clone(),
                    reason: Arc::clone(&reason),
                }),
            );
            state.ledger_entries += 1;
            state.live_calls.insert(call_id, session_key.clone());
            state.active += 1;
            *state.session_active.entry(session_key.clone()).or_insert(0) += 1;
            state.touch(&token_key);
            (source, reason, call_id)
        };

        let cancellation = source.token();
        let params_for_call = params.clone();
        let backend_for_call = Arc::clone(&backend);
        let timeout = self.timeout;
        let operation_for_timeout = operation_id.clone();
        let result = {
            let call_future = backend_for_call.sample(params_for_call, cancellation.clone());
            let timeout_future = async move {
                tokio::time::sleep(timeout).await;
                operation_for_timeout
            };
            tokio::pin!(call_future);
            tokio::pin!(timeout_future);
            tokio::select! {
                result = &mut call_future => result,
                _ = cancellation.cancelled() => {
                    let reason = *reason.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    Err(abort_error(reason))
                }
                _ = &mut timeout_future => {
                    // Mirror upstream: timeout aborts with the timeout reason.
                    {
                        let mut slot = reason.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if slot.is_none() {
                            *slot = Some(AbortReason::TimedOut);
                        }
                    }
                    source.cancel();
                    Err(timed_out_error())
                }
            }
        };

        // Late success after cancel/timeout is permanently discarded.
        let result = match result {
            Ok(value) => {
                let abort_reason = *reason
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(reason) = abort_reason {
                    Err(abort_error(Some(reason)))
                } else if let Err(message) = validate_sampling_result(&value) {
                    Err(Error::new(message))
                } else {
                    // Re-validate the instance before releasing a successful
                    // result (F12): an instance closed/invalidated while the
                    // backend call was running must not return success.
                    match validator.validate_instance(&params.scope).await {
                        Ok(()) => {
                            // `invalidate_instance` retires the ledger and
                            // releases counters; if it ran while the validator
                            // was awaiting, this exact call is no longer live.
                            let still_active = {
                                let state = lock(&self.state);
                                matches!(
                                    state
                                        .ledgers
                                        .get(&token_key)
                                        .and_then(|ledger| ledger.calls.get(&operation_id)),
                                    Some(Some(call)) if call.id == call_id
                                )
                            };
                            if still_active {
                                Ok(value)
                            } else {
                                let reason = *reason
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                Err(abort_error(reason))
                            }
                        }
                        Err(error) => {
                            let reason = *reason
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            match reason {
                                Some(reason) => Err(abort_error(Some(reason))),
                                None => Err(error),
                            }
                        }
                    }
                }
            }
            Err(error) => {
                let reason = *reason
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(reason) = reason {
                    Err(abort_error(Some(reason)))
                } else {
                    Err(error)
                }
            }
        };

        {
            let mut state = lock(&self.state);
            // Release the concurrency counters exactly once for this call. A
            // previous `invalidate_instance` may already have released them
            // (the live-call id was removed there); a newer call reusing the
            // same token/operationId has a different id and is left untouched.
            state.release_live_call(call_id);
            if let Some(ledger) = state.ledgers.get_mut(&token_key) {
                if matches!(
                    ledger.calls.get(&operation_id),
                    Some(Some(call)) if call.id == call_id
                ) {
                    ledger.calls.insert(operation_id.clone(), None);
                }
            }
        }

        result
    }

    pub async fn cancel_sampling(
        &self,
        params: &PluginUiCancelSamplingParams,
    ) -> Result<PluginUiCancelCallResult, Error> {
        params.validate().map_err(|error| {
            invalid_params("plugin-ui-sampling.cancelSampling", error.message())
        })?;
        let validator = self
            .validator
            .clone()
            .ok_or_else(validation_unavailable_error)?;
        validator.validate_instance(&params.scope).await?;
        let Some(backend) = &self.backend else {
            return Ok(PluginUiCancelCallResult { cancelled: false });
        };

        let token_key = params.scope.instance.token.clone();
        let operation_id = params.operation_id.clone();
        // Cancelling an unknown operation id is a no-op: it must not create a
        // ledger entry or a terminal marker, so arbitrary ids cannot consume
        // per-instance/global operation capacity. Only a live call (aborted
        // below) or an already-retired operation id reaches the backend.
        let known_operation = {
            let mut state = lock(&self.state);
            match state
                .ledgers
                .get_mut(&token_key)
                .and_then(|ledger| ledger.calls.get_mut(&operation_id))
            {
                Some(slot) => {
                    let active = slot.take();
                    state.touch(&token_key);
                    Some(active)
                }
                None => None,
            }
        };
        let Some(active) = known_operation else {
            return Ok(PluginUiCancelCallResult { cancelled: false });
        };
        let local_cancelled = match active {
            Some(active) => {
                active.abort(AbortReason::Cancelled);
                true
            }
            None => false,
        };

        let backend_result = backend.cancel_sampling(params).await?;
        Ok(PluginUiCancelCallResult {
            cancelled: local_cancelled || backend_result.cancelled,
        })
    }
}
