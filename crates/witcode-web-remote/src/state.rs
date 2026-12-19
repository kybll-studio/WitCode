//! Pure `WebRemoteController` state machine.
//!
//! States match `WebRemoteControlStatusKind` (`web-remote-control.ts:49-56`):
//! `idle`, `starting`, `connecting`, `running`, `active`, `error`, `auth-required`.
//!
//! Normal lifecycle (aligned with the report's `idle → starting → running ⇄ active → error`):
//!
//! ```text
//! idle → starting → running ⇄ active
//!          │  ↘ connecting ↗        ↘ error
//!          └──────────────→ error       ↑
//! any state → auth-required (auth lost) → idle (auth restored)
//! any state → idle (stop / settings changed), except auth-required which stays locked
//! until credentials are restored
//! ```
//!
//! Every transition is explicit; illegal transitions return [`TransitionError`] and leave state
//! untouched so callers can fail closed.

use serde::{Deserialize, Serialize};

/// Controller state, serialized as the contract's `WebRemoteControlStatusKind` string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RemoteState {
    Idle,
    Starting,
    Connecting,
    Running,
    Active,
    Error,
    AuthRequired,
}

impl RemoteState {
    /// Contract status string (`WebRemoteControlStatusKind`).
    pub fn status_kind(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Connecting => "connecting",
            Self::Running => "running",
            Self::Active => "active",
            Self::Error => "error",
            Self::AuthRequired => "auth-required",
        }
    }

    /// Whether a session may currently be active (credentials / pairing valid).
    pub fn has_live_session(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Connecting | Self::Running | Self::Active
        )
    }

    /// Whether a mobile/window client may present a session token in this state.
    pub fn accepts_session_tokens(self) -> bool {
        matches!(self, Self::Running | Self::Active)
    }
}

/// Inputs driving [`transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControllerEvent {
    /// `startWebRemoteControl` requested from `idle` or retried from `error`.
    Start,
    /// Relay transport is still establishing (Relay V2 asynchronous connect).
    TransportConnecting,
    /// Transport is ready; a pairing code is outstanding and the controller waits for a mobile.
    TransportReady,
    /// Transport failed or was dropped.
    TransportFailed,
    /// A mobile/window client completed pairing and connected.
    MobileConnected,
    /// The connected mobile/window client disconnected; controller returns to waiting.
    MobileDisconnected,
    /// OAuth credentials are missing or signed out.
    AuthLost,
    /// OAuth credentials were restored (only moves `auth-required` back to `idle`).
    AuthRestored,
    /// `stopWebRemoteControl` requested.
    Stop,
    /// Clear an error state without starting a new session.
    Reset,
    /// Remote settings changed (limits/transport/security); credentials are revoked.
    SettingsUpdated,
}

/// Side effects the controller executes after a successful transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControllerEffects {
    /// Revoke session tokens, pairing codes, and close any open transport link.
    pub revoke_credentials: bool,
    /// The externally visible status changed and should be published.
    pub status_changed: bool,
}

/// Result of a successful state transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub from: RemoteState,
    pub to: RemoteState,
    pub effects: ControllerEffects,
}

/// Rejected transition (state is unchanged).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    #[error("event {event:?} is not allowed in state {from:?}")]
    InvalidTransition {
        from: RemoteState,
        event: ControllerEvent,
    },
}

/// Pure transition function. See the module docs for the diagram.
pub fn transition(
    from: RemoteState,
    event: ControllerEvent,
) -> Result<Transition, TransitionError> {
    use ControllerEvent as E;
    use RemoteState as S;

    let to = match (from, event) {
        (S::Idle | S::Error, E::Start) => S::Starting,
        (S::Starting, E::TransportConnecting) => S::Connecting,
        (S::Starting | S::Connecting, E::TransportReady) => S::Running,
        (S::Starting | S::Connecting | S::Running | S::Active, E::TransportFailed) => S::Error,
        (S::Running, E::MobileConnected) => S::Active,
        (S::Active, E::MobileDisconnected) => S::Running,
        (_, E::AuthLost) => S::AuthRequired,
        (S::AuthRequired, E::AuthRestored) => S::Idle,
        (_, E::AuthRestored) => from,
        // Stopping clears session state but must not clear the signed-out lock: only
        // `AuthRestored` may leave `AuthRequired`.
        (S::AuthRequired, E::Stop) => S::AuthRequired,
        (_, E::Stop) => S::Idle,
        (S::Error, E::Reset) => S::Idle,
        (S::Starting | S::Connecting | S::Running | S::Active | S::Error, E::SettingsUpdated) => {
            S::Idle
        }
        (S::Idle, E::SettingsUpdated) => S::Idle,
        (S::AuthRequired, E::SettingsUpdated) => S::AuthRequired,
        _ => return Err(TransitionError::InvalidTransition { from, event }),
    };

    let revoke_credentials = matches!(
        event,
        E::TransportFailed | E::AuthLost | E::Stop | E::SettingsUpdated
    );

    Ok(Transition {
        from,
        to,
        effects: ControllerEffects {
            revoke_credentials,
            status_changed: from != to,
        },
    })
}

/// Contract failure reasons (`web-remote-control.ts:58-71`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebRemoteFailureReason {
    DeviceNotOwned,
    AuthRequired,
    SessionNotFound,
    SessionExpired,
    SessionConflict,
    WorkspaceClosed,
    DesktopDisconnected,
    InvalidMobileConnection,
    DesktopBootstrapTimeout,
    ConnectionRecoveryTimeout,
    RelayUnavailable,
    UnsupportedAction,
    UnexpectedError,
}

impl WebRemoteFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeviceNotOwned => "device-not-owned",
            Self::AuthRequired => "auth-required",
            Self::SessionNotFound => "session-not-found",
            Self::SessionExpired => "session-expired",
            Self::SessionConflict => "session-conflict",
            Self::WorkspaceClosed => "workspace-closed",
            Self::DesktopDisconnected => "desktop-disconnected",
            Self::InvalidMobileConnection => "invalid-mobile-connection",
            Self::DesktopBootstrapTimeout => "desktop-bootstrap-timeout",
            Self::ConnectionRecoveryTimeout => "connection-recovery-timeout",
            Self::RelayUnavailable => "relay-unavailable",
            Self::UnsupportedAction => "unsupported-action",
            Self::UnexpectedError => "unexpected-error",
        }
    }
}

/// Close codes defined by the contract (`web-remote-control.ts:214-221`).
pub const CLOSE_CODE_SESSION_NOT_FOUND: u16 = 4004;
pub const CLOSE_CODE_SESSION_CONFLICT: u16 = 4009;
pub const CLOSE_CODE_DESKTOP_DISCONNECTED: u16 = 4010;
pub const CLOSE_CODE_SESSION_EXPIRED: u16 = 4011;
pub const CLOSE_CODE_WORKSPACE_CLOSED: u16 = 4012;
pub const CLOSE_CODE_INVALID_MOBILE_CONNECTION: u16 = 4013;

/// Maps a WebSocket close code to a contract failure reason (`resolveWebRemoteControlFailureReasonFromCloseCode`).
pub fn failure_reason_from_close_code(code: u16) -> Option<WebRemoteFailureReason> {
    match code {
        CLOSE_CODE_SESSION_NOT_FOUND => Some(WebRemoteFailureReason::SessionNotFound),
        CLOSE_CODE_SESSION_CONFLICT => Some(WebRemoteFailureReason::SessionConflict),
        CLOSE_CODE_DESKTOP_DISCONNECTED => Some(WebRemoteFailureReason::DesktopDisconnected),
        CLOSE_CODE_SESSION_EXPIRED => Some(WebRemoteFailureReason::SessionExpired),
        CLOSE_CODE_WORKSPACE_CLOSED => Some(WebRemoteFailureReason::WorkspaceClosed),
        CLOSE_CODE_INVALID_MOBILE_CONNECTION => {
            Some(WebRemoteFailureReason::InvalidMobileConnection)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATES: [RemoteState; 7] = [
        RemoteState::Idle,
        RemoteState::Starting,
        RemoteState::Connecting,
        RemoteState::Running,
        RemoteState::Active,
        RemoteState::Error,
        RemoteState::AuthRequired,
    ];

    const EVENTS: [ControllerEvent; 11] = [
        ControllerEvent::Start,
        ControllerEvent::TransportConnecting,
        ControllerEvent::TransportReady,
        ControllerEvent::TransportFailed,
        ControllerEvent::MobileConnected,
        ControllerEvent::MobileDisconnected,
        ControllerEvent::AuthLost,
        ControllerEvent::AuthRestored,
        ControllerEvent::Stop,
        ControllerEvent::Reset,
        ControllerEvent::SettingsUpdated,
    ];

    fn expected(from: RemoteState, event: ControllerEvent) -> Option<RemoteState> {
        use ControllerEvent as E;
        use RemoteState as S;
        match (from, event) {
            (S::Idle | S::Error, E::Start) => Some(S::Starting),
            (S::Starting, E::TransportConnecting) => Some(S::Connecting),
            (S::Starting | S::Connecting, E::TransportReady) => Some(S::Running),
            (S::Starting | S::Connecting | S::Running | S::Active, E::TransportFailed) => {
                Some(S::Error)
            }
            (S::Running, E::MobileConnected) => Some(S::Active),
            (S::Active, E::MobileDisconnected) => Some(S::Running),
            (_, E::AuthLost) => Some(S::AuthRequired),
            (S::AuthRequired, E::AuthRestored) => Some(S::Idle),
            (_, E::AuthRestored) => Some(from),
            (S::AuthRequired, E::Stop) => Some(S::AuthRequired),
            (_, E::Stop) => Some(S::Idle),
            (S::Error, E::Reset) => Some(S::Idle),
            (
                S::Starting | S::Connecting | S::Running | S::Active | S::Error,
                E::SettingsUpdated,
            ) => Some(S::Idle),
            (S::Idle, E::SettingsUpdated) => Some(S::Idle),
            (S::AuthRequired, E::SettingsUpdated) => Some(S::AuthRequired),
            _ => None,
        }
    }

    #[test]
    fn full_transition_matrix_matches_contract() {
        for from in STATES {
            for event in EVENTS {
                let result = transition(from, event);
                match (expected(from, event), result) {
                    (Some(to), Ok(t)) => {
                        assert_eq!(t.from, from);
                        assert_eq!(t.to, to);
                        assert_eq!(t.effects.status_changed, from != to);
                        let should_revoke = matches!(
                            event,
                            ControllerEvent::TransportFailed
                                | ControllerEvent::AuthLost
                                | ControllerEvent::Stop
                                | ControllerEvent::SettingsUpdated
                        );
                        assert_eq!(t.effects.revoke_credentials, should_revoke);
                    }
                    (None, Err(TransitionError::InvalidTransition { from: f, event: e })) => {
                        assert_eq!(f, from);
                        assert_eq!(e, event);
                    }
                    (Some(to), Err(err)) => {
                        panic!("expected {from:?} --{event:?}--> {to:?}, got error {err:?}")
                    }
                    (None, Ok(t)) => {
                        panic!("expected rejection for {from:?} --{event:?}-->, got {t:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn normal_lifecycle_running_active_roundtrip() {
        let mut state = RemoteState::Idle;
        for (event, next) in [
            (ControllerEvent::Start, RemoteState::Starting),
            (ControllerEvent::TransportReady, RemoteState::Running),
            (ControllerEvent::MobileConnected, RemoteState::Active),
            (ControllerEvent::MobileDisconnected, RemoteState::Running),
            (ControllerEvent::MobileConnected, RemoteState::Active),
            (ControllerEvent::Stop, RemoteState::Idle),
        ] {
            let t = transition(state, event).unwrap();
            assert_eq!(t.to, next);
            state = t.to;
        }
        // Stop from idle is an idempotent no-op with no status change.
        let t = transition(RemoteState::Idle, ControllerEvent::Stop).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        assert!(!t.effects.status_changed);
    }

    #[test]
    fn relay_connecting_path_and_error_retry() {
        let t = transition(RemoteState::Idle, ControllerEvent::Start).unwrap();
        assert_eq!(t.to, RemoteState::Starting);
        let t = transition(t.to, ControllerEvent::TransportConnecting).unwrap();
        assert_eq!(t.to, RemoteState::Connecting);
        let t = transition(t.to, ControllerEvent::TransportReady).unwrap();
        assert_eq!(t.to, RemoteState::Running);
        let t = transition(t.to, ControllerEvent::TransportFailed).unwrap();
        assert_eq!(t.to, RemoteState::Error);
        assert!(t.effects.revoke_credentials);
        // Retry from error is allowed.
        let t = transition(t.to, ControllerEvent::Start).unwrap();
        assert_eq!(t.to, RemoteState::Starting);
        // Reset returns error -> idle.
        let t = transition(RemoteState::Active, ControllerEvent::TransportFailed).unwrap();
        assert_eq!(t.to, RemoteState::Error);
        let t = transition(t.to, ControllerEvent::Reset).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        assert!(!t.effects.revoke_credentials);
    }

    #[test]
    fn auth_loss_and_restore() {
        for from in STATES {
            let t = transition(from, ControllerEvent::AuthLost).unwrap();
            assert_eq!(t.to, RemoteState::AuthRequired);
            assert!(t.effects.revoke_credentials);
            assert_eq!(t.effects.status_changed, from != RemoteState::AuthRequired);
        }
        let t = transition(RemoteState::AuthRequired, ControllerEvent::AuthRestored).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        // Signed-in while running is a no-op, not a state reset.
        let t = transition(RemoteState::Running, ControllerEvent::AuthRestored).unwrap();
        assert_eq!(t.to, RemoteState::Running);
        assert!(!t.effects.status_changed);
    }

    #[test]
    fn stop_in_auth_required_keeps_auth_required_lock() {
        let t = transition(RemoteState::AuthRequired, ControllerEvent::Stop).unwrap();
        assert_eq!(t.from, RemoteState::AuthRequired);
        assert_eq!(t.to, RemoteState::AuthRequired);
        assert!(t.effects.revoke_credentials);
        assert!(!t.effects.status_changed);
        // Other states still stop to idle.
        for from in [
            RemoteState::Idle,
            RemoteState::Starting,
            RemoteState::Connecting,
            RemoteState::Running,
            RemoteState::Active,
            RemoteState::Error,
        ] {
            let t = transition(from, ControllerEvent::Stop).unwrap();
            assert_eq!(t.to, RemoteState::Idle, "from {from:?}");
            assert!(t.effects.revoke_credentials);
        }
        // Only AuthRestored leaves auth-required.
        let t = transition(RemoteState::AuthRequired, ControllerEvent::AuthRestored).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
    }

    #[test]
    fn settings_update_revokes_and_returns_to_idle_except_auth_required() {
        for from in STATES {
            let t = transition(from, ControllerEvent::SettingsUpdated).unwrap();
            assert!(t.effects.revoke_credentials);
            let expected = if from == RemoteState::AuthRequired {
                RemoteState::AuthRequired
            } else {
                RemoteState::Idle
            };
            assert_eq!(t.to, expected, "from {from:?}");
        }
    }

    #[test]
    fn status_kind_strings_match_contract() {
        assert_eq!(RemoteState::Idle.status_kind(), "idle");
        assert_eq!(RemoteState::Starting.status_kind(), "starting");
        assert_eq!(RemoteState::Connecting.status_kind(), "connecting");
        assert_eq!(RemoteState::Running.status_kind(), "running");
        assert_eq!(RemoteState::Active.status_kind(), "active");
        assert_eq!(RemoteState::Error.status_kind(), "error");
        assert_eq!(RemoteState::AuthRequired.status_kind(), "auth-required");
    }

    #[test]
    fn failure_reasons_and_close_codes_match_contract() {
        assert_eq!(
            failure_reason_from_close_code(4004),
            Some(WebRemoteFailureReason::SessionNotFound)
        );
        assert_eq!(
            failure_reason_from_close_code(4009),
            Some(WebRemoteFailureReason::SessionConflict)
        );
        assert_eq!(
            failure_reason_from_close_code(4010),
            Some(WebRemoteFailureReason::DesktopDisconnected)
        );
        assert_eq!(
            failure_reason_from_close_code(4011),
            Some(WebRemoteFailureReason::SessionExpired)
        );
        assert_eq!(
            failure_reason_from_close_code(4012),
            Some(WebRemoteFailureReason::WorkspaceClosed)
        );
        assert_eq!(
            failure_reason_from_close_code(4013),
            Some(WebRemoteFailureReason::InvalidMobileConnection)
        );
        assert_eq!(failure_reason_from_close_code(1000), None);
        assert_eq!(
            serde_json::to_value(WebRemoteFailureReason::ConnectionRecoveryTimeout).unwrap(),
            serde_json::json!("connection-recovery-timeout")
        );
        assert_eq!(
            serde_json::from_value::<WebRemoteFailureReason>(serde_json::json!("auth-required"))
                .unwrap(),
            WebRemoteFailureReason::AuthRequired
        );
    }
}
