//! Per-turn host [`SessionModePort`] for `EnterPlanMode` / `ExitPlanMode`
//! (G12 Tier 1).
//!
//! State is initialized from the turn's collaboration mode and updated by the
//! two plan-mode tools, mirroring the reference `InMemorySessionState`
//! transitions (`witcode-tools/src/tool/context.rs`). The returned transition
//! JSON is what the model sees; this minimal implementation does not mutate
//! the V4 snapshot (documented deviation — the session runtime owns the
//! authoritative mode and persists/forwards changes through its own CAS path).

use std::sync::{Arc, Mutex};

use witcode_tools::tool::context::SessionModeTransitionInput;
use witcode_tools::{
    CollaborationMode, CoreError, CoreErrorType, EnterPlanModeTransition, ExitPlanModeTransition,
    SessionModePort,
};

/// Callback invoked after a successful `EnterPlanMode` / `ExitPlanMode`
/// transition with the new collaboration mode (never invoked on failed
/// transitions or authoritative-mode syncs).
pub type SessionModeChangeCallback = Arc<dyn Fn(CollaborationMode) + Send + Sync>;

#[derive(Debug)]
struct HostSessionModeInner {
    mode: CollaborationMode,
    plan_enabled: Option<bool>,
    pre_plan_mode: Option<CollaborationMode>,
}

/// Host session-mode state (shared per session across turns by the runtime).
pub struct HostSessionModeState {
    inner: Mutex<HostSessionModeInner>,
    on_change: Option<SessionModeChangeCallback>,
}

impl std::fmt::Debug for HostSessionModeState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        formatter
            .debug_struct("HostSessionModeState")
            .field("mode", &inner.mode)
            .field("plan_enabled", &inner.plan_enabled)
            .field("pre_plan_mode", &inner.pre_plan_mode)
            .field("has_on_change", &self.on_change.is_some())
            .finish()
    }
}

impl HostSessionModeState {
    pub fn new(mode: CollaborationMode) -> Self {
        Self {
            inner: Mutex::new(HostSessionModeInner {
                mode,
                plan_enabled: None,
                pre_plan_mode: None,
            }),
            on_change: None,
        }
    }

    /// Creates a state that notifies `on_change` after successful plan-mode
    /// transitions (used by the runtime to persist the authoritative session
    /// mode through `witcode-session` / V4).
    pub fn with_on_change(mode: CollaborationMode, on_change: SessionModeChangeCallback) -> Self {
        Self {
            inner: Mutex::new(HostSessionModeInner {
                mode,
                plan_enabled: None,
                pre_plan_mode: None,
            }),
            on_change: Some(on_change),
        }
    }

    pub fn set_mode(&self, mode: CollaborationMode, plan_enabled: Option<bool>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.mode = mode;
        inner.plan_enabled = if mode == CollaborationMode::Plan {
            Some(true)
        } else {
            plan_enabled
        };
    }

    /// Adopts the authoritative mode observed in the V4 session snapshot
    /// without emitting a change callback.
    pub fn sync_authoritative_mode(&self, mode: CollaborationMode, plan_enabled: Option<bool>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.mode == mode
            && inner.plan_enabled
                == if mode == CollaborationMode::Plan {
                    Some(true)
                } else {
                    plan_enabled
                }
        {
            return;
        }
        inner.mode = mode;
        inner.plan_enabled = if mode == CollaborationMode::Plan {
            Some(true)
        } else {
            plan_enabled
        };
        if mode != CollaborationMode::Plan {
            inner.pre_plan_mode = None;
        }
    }

    fn notify_change(&self, mode: CollaborationMode) {
        if let Some(callback) = &self.on_change {
            callback(mode);
        }
    }
}

impl Default for HostSessionModeState {
    fn default() -> Self {
        Self::new(CollaborationMode::Build)
    }
}

fn ensure_non_plan_mode(mode: CollaborationMode) -> CollaborationMode {
    match mode {
        CollaborationMode::Plan | CollaborationMode::Auto => CollaborationMode::Build,
        other => other,
    }
}

impl SessionModePort for HostSessionModeState {
    fn is_plan_enabled(&self) -> Option<bool> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .plan_enabled
            .or_else(|| Some(inner.mode == CollaborationMode::Plan))
    }

    fn get_mode(&self) -> CollaborationMode {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).mode
    }

    fn get_pre_plan_mode(&self) -> Option<CollaborationMode> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pre_plan_mode
    }

    fn enter_plan_mode(
        &self,
        _input: Option<&SessionModeTransitionInput>,
    ) -> Result<EnterPlanModeTransition, CoreError> {
        let transition = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let previous_mode = inner.mode;
            let previous_plan_enabled = inner
                .plan_enabled
                .or_else(|| Some(previous_mode == CollaborationMode::Plan));
            if previous_mode != CollaborationMode::Plan {
                inner.pre_plan_mode = Some(previous_mode);
            }
            inner.mode = CollaborationMode::Plan;
            inner.plan_enabled = Some(true);
            EnterPlanModeTransition {
                mode: CollaborationMode::Plan,
                previous_mode,
                plan_enabled: Some(true),
                previous_plan_enabled,
            }
        };
        self.notify_change(transition.mode);
        Ok(transition)
    }

    fn exit_plan_mode(
        &self,
        _input: Option<&SessionModeTransitionInput>,
    ) -> Result<ExitPlanModeTransition, CoreError> {
        let transition = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let active = inner
                .plan_enabled
                .unwrap_or(inner.mode == CollaborationMode::Plan)
                || inner.mode == CollaborationMode::Plan;
            if !active {
                return Err(CoreError::new(
                    CoreErrorType::InvalidStateTransition,
                    "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.",
                )
                .recoverable(true));
            }
            let previous_mode = inner.mode;
            let previous_plan_enabled = inner.plan_enabled.or(Some(true));
            let next =
                ensure_non_plan_mode(inner.pre_plan_mode.unwrap_or(CollaborationMode::Build));
            inner.mode = next;
            inner.plan_enabled = Some(false);
            inner.pre_plan_mode = None;
            ExitPlanModeTransition {
                mode: next,
                previous_mode,
                plan_enabled: Some(false),
                previous_plan_enabled,
            }
        };
        self.notify_change(transition.mode);
        Ok(transition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_enter_exit_reenter_transitions() {
        let state = HostSessionModeState::new(CollaborationMode::Build);
        assert_eq!(state.get_mode(), CollaborationMode::Build);
        assert_eq!(state.is_plan_enabled(), Some(false));
        let error = state.exit_plan_mode(None).unwrap_err();
        assert_eq!(error.error_type, CoreErrorType::InvalidStateTransition);
        assert!(error.recoverable);

        let entered = state.enter_plan_mode(None).unwrap();
        assert_eq!(entered.mode, CollaborationMode::Plan);
        assert_eq!(entered.previous_mode, CollaborationMode::Build);
        assert_eq!(entered.plan_enabled, Some(true));
        assert_eq!(entered.previous_plan_enabled, Some(false));
        assert_eq!(state.get_mode(), CollaborationMode::Plan);
        assert_eq!(state.is_plan_enabled(), Some(true));
        assert_eq!(state.get_pre_plan_mode(), Some(CollaborationMode::Build));

        let exited = state.exit_plan_mode(None).unwrap();
        assert_eq!(exited.mode, CollaborationMode::Build);
        assert_eq!(exited.previous_mode, CollaborationMode::Plan);
        assert_eq!(exited.plan_enabled, Some(false));
        assert_eq!(exited.previous_plan_enabled, Some(true));
        assert_eq!(state.get_mode(), CollaborationMode::Build);
        assert_eq!(state.is_plan_enabled(), Some(false));
        assert_eq!(state.get_pre_plan_mode(), None);

        // Enter from Edit restores Edit on exit; enter from Auto falls back to
        // Build (ensure_non_plan_mode).
        state.set_mode(CollaborationMode::Edit, Some(false));
        state.enter_plan_mode(None).unwrap();
        assert_eq!(
            state.exit_plan_mode(None).unwrap().mode,
            CollaborationMode::Edit
        );
        state.set_mode(CollaborationMode::Auto, Some(false));
        state.enter_plan_mode(None).unwrap();
        assert_eq!(
            state.exit_plan_mode(None).unwrap().mode,
            CollaborationMode::Build
        );
    }

    #[test]
    fn on_change_fires_only_for_successful_transitions() {
        let changes = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&changes);
        let state = HostSessionModeState::with_on_change(
            CollaborationMode::Plan,
            Arc::new(move |mode| recorded.lock().unwrap().push(mode)),
        );
        let exited = state.exit_plan_mode(None).unwrap();
        assert_eq!(exited.mode, CollaborationMode::Build);
        assert_eq!(*changes.lock().unwrap(), vec![CollaborationMode::Build]);
        // Failed exit does not emit a change.
        assert!(state.exit_plan_mode(None).is_err());
        assert_eq!(changes.lock().unwrap().len(), 1);
        state.enter_plan_mode(None).unwrap();
        assert_eq!(
            *changes.lock().unwrap(),
            vec![CollaborationMode::Build, CollaborationMode::Plan]
        );
        // Authoritative sync does not echo back to persistence.
        state.sync_authoritative_mode(CollaborationMode::Edit, Some(false));
        assert_eq!(state.get_mode(), CollaborationMode::Edit);
        assert_eq!(changes.lock().unwrap().len(), 2);
    }
}
