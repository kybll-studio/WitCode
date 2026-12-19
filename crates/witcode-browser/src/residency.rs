//! Explicit per-tab residency state machine aligned with the platform contract
//! (`live-visible`, `live-background`, `suspend-pending`, `suspended`, `restoring`) and opencode's
//! `browser-pane/src/residency.rs` (`step(state, event) -> effects`).
//!
//! Illegal states are not representable: each variant carries only the data valid in that phase,
//! including the monotonic `generation` echoed by `browserViewSuspendReady` / `attachGuest`.

use serde::{Deserialize, Serialize};

/// States exposed to the renderer in residency transition payloads
/// (`BrowserViewResidencyTransitionPayload["residency"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotifiedResidency {
    LiveVisible,
    LiveBackground,
    Suspended,
    Restoring,
}

impl NotifiedResidency {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveVisible => "live-visible",
            Self::LiveBackground => "live-background",
            Self::Suspended => "suspended",
            Self::Restoring => "restoring",
        }
    }

    pub fn is_restore_channel(self) -> bool {
        matches!(self, Self::Restoring)
    }
}

/// Which platform event carries a residency transition: `onBrowserViewSuspend` or
/// `onBrowserViewRestore`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidencyChannel {
    Suspend,
    Restore,
}

/// Explicit residency phase for one logical browser tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidencyState {
    /// Tab guest is mounted and selected/visible in the current task.
    LiveVisible { generation: u64 },
    /// Tab guest is mounted but hidden/background since `since_ms`.
    LiveBackground { since_ms: u64, generation: u64 },
    /// Main asked the renderer to unmount the guest for `generation` and is waiting for
    /// `SuspendReady` or the suspend timeout.
    SuspendPending { since_ms: u64, generation: u64 },
    /// Guest is unloaded; only the logical shell remains (metadata + restore URL).
    Suspended { since_ms: u64, generation: u64 },
    /// Renderer was asked to remount the guest for `generation`; awaiting guest attach.
    Restoring { since_ms: u64, generation: u64 },
}

impl ResidencyState {
    pub fn live(visible: bool, generation: u64, now_ms: u64) -> Self {
        if visible {
            Self::LiveVisible { generation }
        } else {
            Self::LiveBackground {
                since_ms: now_ms,
                generation,
            }
        }
    }

    pub fn suspended(since_ms: u64, generation: u64) -> Self {
        Self::Suspended {
            since_ms,
            generation,
        }
    }

    /// Platform contract state name (`live-visible` | `live-background` | `suspend-pending` |
    /// `suspended` | `restoring`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LiveVisible { .. } => "live-visible",
            Self::LiveBackground { .. } => "live-background",
            Self::SuspendPending { .. } => "suspend-pending",
            Self::Suspended { .. } => "suspended",
            Self::Restoring { .. } => "restoring",
        }
    }

    pub fn generation(&self) -> u64 {
        match *self {
            Self::LiveVisible { generation }
            | Self::LiveBackground { generation, .. }
            | Self::SuspendPending { generation, .. }
            | Self::Suspended { generation, .. }
            | Self::Restoring { generation, .. } => generation,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self, Self::LiveVisible { .. } | Self::LiveBackground { .. })
    }

    pub fn is_live_visible(&self) -> bool {
        matches!(self, Self::LiveVisible { .. })
    }

    pub fn is_live_background(&self) -> bool {
        matches!(self, Self::LiveBackground { .. })
    }

    pub fn is_suspend_pending(&self) -> bool {
        matches!(self, Self::SuspendPending { .. })
    }

    pub fn is_suspended(&self) -> bool {
        matches!(self, Self::Suspended { .. })
    }

    pub fn is_restoring(&self) -> bool {
        matches!(self, Self::Restoring { .. })
    }

    /// Whether the renderer shell should keep the guest mounted (`shouldMountBrowserTabGuest`).
    pub fn shell_mounts_guest(&self) -> bool {
        !matches!(self, Self::Suspended { .. } | Self::SuspendPending { .. })
    }

    /// Whether a guest attach is admissible in this phase.
    pub fn allows_guest_attach(&self) -> bool {
        matches!(
            self,
            Self::LiveVisible { .. } | Self::LiveBackground { .. } | Self::Restoring { .. }
        )
    }

    pub fn notified(&self) -> Option<NotifiedResidency> {
        match self {
            Self::LiveVisible { .. } => Some(NotifiedResidency::LiveVisible),
            Self::LiveBackground { .. } => Some(NotifiedResidency::LiveBackground),
            Self::Suspended { .. } => Some(NotifiedResidency::Suspended),
            Self::Restoring { .. } => Some(NotifiedResidency::Restoring),
            Self::SuspendPending { .. } => None,
        }
    }
}

impl Default for ResidencyState {
    fn default() -> Self {
        Self::LiveVisible { generation: 0 }
    }
}

/// Inputs driving [`step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidencyEvent {
    /// Renderer display facts from `browserViewReportResidency`.
    Report {
        selected: bool,
        visible: bool,
        current_task: bool,
        loading: bool,
        now_ms: u64,
    },
    /// Budget suspend requested; must supply a newer generation.
    BeginSuspend { generation: u64, now_ms: u64 },
    /// Renderer unmounted the guest for `generation` (`browserViewSuspendReady`).
    SuspendReady { generation: u64, now_ms: u64 },
    /// Suspend wait expired; main force-releases the guest.
    SuspendTimedOut { generation: u64, now_ms: u64 },
    /// `browserViewEnsureResident` requested a restore with a newer generation.
    BeginRestore { generation: u64, now_ms: u64 },
    /// Guest attached while restoring.
    GuestAttached { awake: bool, now_ms: u64 },
    /// Restore failed before attach (e.g. renderer error/cancel).
    RestoreFailed { now_ms: u64 },
    /// Restore wait expired; fall back to suspended shell.
    RestoreTimedOut { generation: u64, now_ms: u64 },
}

/// Transition notification payload (maps to `onBrowserViewSuspend` / `onBrowserViewRestore`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResidencyNotice {
    pub residency: NotifiedResidency,
    pub generation: u64,
}

/// Side effects the caller executes after [`step`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResidencyEffects {
    /// Emit a residency transition event to the owner renderer.
    pub notify: Option<ResidencyNotice>,
    /// Wait for `browserViewSuspendReady { tab_id, generation }` (or timeout).
    pub await_suspend_ready: Option<u64>,
    /// The guest webview/CDP binding should be destroyed or hidden now.
    pub destroy_guest: bool,
    /// Wait for `browserViewAttachGuest` with this generation.
    pub await_attach: Option<u64>,
    /// Stop the restore timeout timer.
    pub cancel_restore_timer: bool,
}

impl ResidencyEffects {
    pub fn is_noop(&self) -> bool {
        self.notify.is_none()
            && self.await_suspend_ready.is_none()
            && !self.destroy_guest
            && self.await_attach.is_none()
            && !self.cancel_restore_timer
    }
}

/// Whether a residency report should keep the guest awake.
///
/// A tab is awake only while it is selected, visible, and belongs to the current task; `loading`
/// is informational and does not keep a background tab alive.
pub fn report_awake(selected: bool, visible: bool, current_task: bool, _loading: bool) -> bool {
    selected && visible && current_task
}

/// Pure transition function for [`ResidencyState`].
///
/// Invalid or stale events leave the state untouched and return default (no-op) effects.
/// Transitions that start a suspend/restore require a strictly newer `generation`.
pub fn step(state: &mut ResidencyState, event: ResidencyEvent) -> ResidencyEffects {
    let current = *state;
    match (current, event) {
        (
            ResidencyState::LiveVisible { generation },
            ResidencyEvent::Report {
                selected,
                visible,
                current_task,
                loading,
                now_ms,
            },
        ) => {
            if report_awake(selected, visible, current_task, loading) {
                ResidencyEffects::default()
            } else {
                *state = ResidencyState::LiveBackground {
                    since_ms: now_ms,
                    generation,
                };
                ResidencyEffects {
                    notify: Some(ResidencyNotice {
                        residency: NotifiedResidency::LiveBackground,
                        generation,
                    }),
                    ..ResidencyEffects::default()
                }
            }
        }
        (
            ResidencyState::LiveBackground { generation, .. },
            ResidencyEvent::Report {
                selected,
                visible,
                current_task,
                loading,
                now_ms: _,
            },
        ) => {
            if report_awake(selected, visible, current_task, loading) {
                *state = ResidencyState::LiveVisible { generation };
                ResidencyEffects {
                    notify: Some(ResidencyNotice {
                        residency: NotifiedResidency::LiveVisible,
                        generation,
                    }),
                    ..ResidencyEffects::default()
                }
            } else {
                ResidencyEffects::default()
            }
        }
        (
            ResidencyState::LiveBackground {
                generation: current_generation,
                ..
            },
            ResidencyEvent::BeginSuspend { generation, now_ms },
        ) if generation > current_generation => {
            *state = ResidencyState::SuspendPending {
                since_ms: now_ms,
                generation,
            };
            ResidencyEffects {
                notify: Some(ResidencyNotice {
                    residency: NotifiedResidency::Suspended,
                    generation,
                }),
                await_suspend_ready: Some(generation),
                ..ResidencyEffects::default()
            }
        }
        (
            ResidencyState::SuspendPending {
                generation: pending,
                ..
            },
            ResidencyEvent::SuspendReady { generation, now_ms },
        ) if generation == pending => {
            *state = ResidencyState::Suspended {
                since_ms: now_ms,
                generation: pending,
            };
            ResidencyEffects {
                destroy_guest: true,
                ..ResidencyEffects::default()
            }
        }
        (
            ResidencyState::SuspendPending {
                generation: pending,
                ..
            },
            ResidencyEvent::SuspendTimedOut { generation, now_ms },
        ) if generation == pending => {
            *state = ResidencyState::Suspended {
                since_ms: now_ms,
                generation: pending,
            };
            ResidencyEffects {
                destroy_guest: true,
                ..ResidencyEffects::default()
            }
        }
        (
            ResidencyState::Suspended {
                generation: current_generation,
                ..
            },
            ResidencyEvent::BeginRestore { generation, now_ms },
        ) if generation > current_generation => {
            *state = ResidencyState::Restoring {
                since_ms: now_ms,
                generation,
            };
            ResidencyEffects {
                notify: Some(ResidencyNotice {
                    residency: NotifiedResidency::Restoring,
                    generation,
                }),
                await_attach: Some(generation),
                ..ResidencyEffects::default()
            }
        }
        (
            ResidencyState::Restoring { generation, .. },
            ResidencyEvent::GuestAttached { awake, now_ms },
        ) => {
            *state = if awake {
                ResidencyState::LiveVisible { generation }
            } else {
                ResidencyState::LiveBackground {
                    since_ms: now_ms,
                    generation,
                }
            };
            ResidencyEffects {
                notify: Some(ResidencyNotice {
                    residency: if awake {
                        NotifiedResidency::LiveVisible
                    } else {
                        NotifiedResidency::LiveBackground
                    },
                    generation,
                }),
                cancel_restore_timer: true,
                ..ResidencyEffects::default()
            }
        }
        (
            ResidencyState::Restoring { generation, .. },
            ResidencyEvent::RestoreFailed { now_ms },
        ) => {
            *state = ResidencyState::Suspended {
                since_ms: now_ms,
                generation,
            };
            ResidencyEffects {
                notify: Some(ResidencyNotice {
                    residency: NotifiedResidency::Suspended,
                    generation,
                }),
                destroy_guest: true,
                cancel_restore_timer: true,
                ..ResidencyEffects::default()
            }
        }
        (
            ResidencyState::Restoring {
                generation: restoring,
                ..
            },
            ResidencyEvent::RestoreTimedOut { generation, now_ms },
        ) if generation == restoring => {
            *state = ResidencyState::Suspended {
                since_ms: now_ms,
                generation: restoring,
            };
            ResidencyEffects {
                notify: Some(ResidencyNotice {
                    residency: NotifiedResidency::Suspended,
                    generation: restoring,
                }),
                destroy_guest: true,
                cancel_restore_timer: true,
                ..ResidencyEffects::default()
            }
        }
        _ => ResidencyEffects::default(),
    }
}

/// Chooses the platform event channel for a transition from `previous` to `next`.
pub fn notice_channel(previous: ResidencyState, next: ResidencyState) -> ResidencyChannel {
    if previous.is_restoring() || next.is_restoring() {
        ResidencyChannel::Restore
    } else {
        ResidencyChannel::Suspend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_visible() -> ResidencyState {
        ResidencyState::LiveVisible { generation: 0 }
    }

    fn live_background() -> ResidencyState {
        ResidencyState::LiveBackground {
            since_ms: 10,
            generation: 0,
        }
    }

    fn suspend_pending() -> ResidencyState {
        ResidencyState::SuspendPending {
            since_ms: 20,
            generation: 1,
        }
    }

    fn suspended() -> ResidencyState {
        ResidencyState::Suspended {
            since_ms: 30,
            generation: 1,
        }
    }

    fn restoring() -> ResidencyState {
        ResidencyState::Restoring {
            since_ms: 40,
            generation: 2,
        }
    }

    fn report(selected: bool, visible: bool, current_task: bool, now_ms: u64) -> ResidencyEvent {
        ResidencyEvent::Report {
            selected,
            visible,
            current_task,
            loading: false,
            now_ms,
        }
    }

    #[test]
    fn state_names_match_contract() {
        assert_eq!(live_visible().as_str(), "live-visible");
        assert_eq!(live_background().as_str(), "live-background");
        assert_eq!(suspend_pending().as_str(), "suspend-pending");
        assert_eq!(suspended().as_str(), "suspended");
        assert_eq!(restoring().as_str(), "restoring");
    }

    #[test]
    fn notified_residency_serde_is_kebab_case() {
        assert_eq!(
            serde_json::to_string(&NotifiedResidency::LiveVisible).unwrap(),
            "\"live-visible\""
        );
        assert_eq!(
            serde_json::to_string(&NotifiedResidency::LiveBackground).unwrap(),
            "\"live-background\""
        );
        assert_eq!(
            serde_json::to_string(&NotifiedResidency::Suspended).unwrap(),
            "\"suspended\""
        );
        assert_eq!(
            serde_json::to_string(&NotifiedResidency::Restoring).unwrap(),
            "\"restoring\""
        );
    }

    #[test]
    fn live_visible_to_background_and_back() {
        let mut state = live_visible();
        let effects = step(&mut state, report(true, false, true, 100));
        assert_eq!(
            state,
            ResidencyState::LiveBackground {
                since_ms: 100,
                generation: 0
            }
        );
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::LiveBackground,
                generation: 0
            })
        );
        assert!(effects.await_suspend_ready.is_none());

        // Staying background keeps `since_ms`.
        let effects = step(&mut state, report(false, false, false, 200));
        assert!(effects.is_noop());
        assert_eq!(
            state,
            ResidencyState::LiveBackground {
                since_ms: 100,
                generation: 0
            }
        );

        let effects = step(&mut state, report(true, true, true, 300));
        assert_eq!(state, ResidencyState::LiveVisible { generation: 0 });
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::LiveVisible,
                generation: 0
            })
        );
    }

    #[test]
    fn report_requires_selected_visible_and_current_task() {
        assert!(report_awake(true, true, true, false));
        assert!(!report_awake(true, true, false, true));
        assert!(!report_awake(true, false, true, true));
        assert!(!report_awake(false, true, true, true));
        // Loading does not keep a background tab alive.
        let mut state = live_background();
        let effects = step(&mut state, report(true, true, false, 500));
        assert!(effects.is_noop());
        assert!(state.is_live_background());
    }

    #[test]
    fn report_is_ignored_in_non_live_states() {
        for mut state in [suspend_pending(), suspended(), restoring()] {
            let before = state;
            let effects = step(&mut state, report(true, true, true, 999));
            assert_eq!(state, before);
            assert!(effects.is_noop());
        }
    }

    #[test]
    fn full_suspend_path() {
        let mut state = live_background();
        let effects = step(
            &mut state,
            ResidencyEvent::BeginSuspend {
                generation: 1,
                now_ms: 100,
            },
        );
        assert_eq!(
            state,
            ResidencyState::SuspendPending {
                since_ms: 100,
                generation: 1
            }
        );
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::Suspended,
                generation: 1
            })
        );
        assert_eq!(effects.await_suspend_ready, Some(1));
        assert!(!effects.destroy_guest);
        assert!(!state.shell_mounts_guest() || state.is_suspend_pending());

        // Stale ack for wrong generation is ignored.
        let stale = step(
            &mut state,
            ResidencyEvent::SuspendReady {
                generation: 2,
                now_ms: 110,
            },
        );
        assert!(stale.is_noop());
        assert!(state.is_suspend_pending());

        let effects = step(
            &mut state,
            ResidencyEvent::SuspendReady {
                generation: 1,
                now_ms: 120,
            },
        );
        assert_eq!(
            state,
            ResidencyState::Suspended {
                since_ms: 120,
                generation: 1
            }
        );
        assert!(effects.destroy_guest);
        assert!(effects.notify.is_none());
        assert!(!state.shell_mounts_guest());

        // Duplicate ack is ignored.
        let dup = step(
            &mut state,
            ResidencyEvent::SuspendReady {
                generation: 1,
                now_ms: 130,
            },
        );
        assert!(dup.is_noop());
    }

    #[test]
    fn suspend_timeout_completes_suspend() {
        let mut state = live_background();
        step(
            &mut state,
            ResidencyEvent::BeginSuspend {
                generation: 1,
                now_ms: 100,
            },
        );
        let wrong = step(
            &mut state,
            ResidencyEvent::SuspendTimedOut {
                generation: 9,
                now_ms: 200,
            },
        );
        assert!(wrong.is_noop());
        let effects = step(
            &mut state,
            ResidencyEvent::SuspendTimedOut {
                generation: 1,
                now_ms: 300,
            },
        );
        assert_eq!(
            state,
            ResidencyState::Suspended {
                since_ms: 300,
                generation: 1
            }
        );
        assert!(effects.destroy_guest);
    }

    #[test]
    fn suspend_is_refused_from_live_visible_and_suspended() {
        let mut visible = live_visible();
        let effects = step(
            &mut visible,
            ResidencyEvent::BeginSuspend {
                generation: 1,
                now_ms: 100,
            },
        );
        assert!(effects.is_noop());
        assert!(visible.is_live_visible());

        let mut already = suspended();
        let effects = step(
            &mut already,
            ResidencyEvent::BeginSuspend {
                generation: 5,
                now_ms: 100,
            },
        );
        assert!(effects.is_noop());
        assert!(already.is_suspended());
    }

    #[test]
    fn suspend_requires_newer_generation() {
        let mut state = live_background();
        let effects = step(
            &mut state,
            ResidencyEvent::BeginSuspend {
                generation: 0,
                now_ms: 100,
            },
        );
        assert!(effects.is_noop());
        assert!(state.is_live_background());
    }

    #[test]
    fn full_restore_path_awake_and_background() {
        let mut state = suspended();
        let effects = step(
            &mut state,
            ResidencyEvent::BeginRestore {
                generation: 2,
                now_ms: 200,
            },
        );
        assert_eq!(
            state,
            ResidencyState::Restoring {
                since_ms: 200,
                generation: 2
            }
        );
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::Restoring,
                generation: 2
            })
        );
        assert_eq!(effects.await_attach, Some(2));
        assert!(state.allows_guest_attach());

        // Single-flight: a second BeginRestore is ignored.
        let again = step(
            &mut state,
            ResidencyEvent::BeginRestore {
                generation: 3,
                now_ms: 210,
            },
        );
        assert!(again.is_noop());
        assert!(state.is_restoring());

        let effects = step(
            &mut state,
            ResidencyEvent::GuestAttached {
                awake: true,
                now_ms: 250,
            },
        );
        assert_eq!(state, ResidencyState::LiveVisible { generation: 2 });
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::LiveVisible,
                generation: 2
            })
        );
        assert!(effects.cancel_restore_timer);

        // Restore to a background tab.
        let mut state = suspended();
        step(
            &mut state,
            ResidencyEvent::BeginRestore {
                generation: 3,
                now_ms: 300,
            },
        );
        let effects = step(
            &mut state,
            ResidencyEvent::GuestAttached {
                awake: false,
                now_ms: 350,
            },
        );
        assert_eq!(
            state,
            ResidencyState::LiveBackground {
                since_ms: 350,
                generation: 3
            }
        );
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::LiveBackground,
                generation: 3
            })
        );
    }

    #[test]
    fn restore_requires_newer_generation_and_suspended_state() {
        let mut state = suspended();
        let effects = step(
            &mut state,
            ResidencyEvent::BeginRestore {
                generation: 1,
                now_ms: 100,
            },
        );
        assert!(effects.is_noop());
        assert!(state.is_suspended());

        for mut other in [live_visible(), live_background(), suspend_pending()] {
            let before = other;
            let effects = step(
                &mut other,
                ResidencyEvent::BeginRestore {
                    generation: 99,
                    now_ms: 100,
                },
            );
            assert!(effects.is_noop());
            assert_eq!(other, before);
        }
    }

    #[test]
    fn restore_failure_and_timeout_fall_back_to_suspended() {
        let mut state = restoring();
        let effects = step(&mut state, ResidencyEvent::RestoreFailed { now_ms: 500 });
        assert_eq!(
            state,
            ResidencyState::Suspended {
                since_ms: 500,
                generation: 2
            }
        );
        assert!(effects.destroy_guest);
        assert!(effects.cancel_restore_timer);
        assert_eq!(
            effects.notify,
            Some(ResidencyNotice {
                residency: NotifiedResidency::Suspended,
                generation: 2
            })
        );

        let mut state = restoring();
        let wrong = step(
            &mut state,
            ResidencyEvent::RestoreTimedOut {
                generation: 1,
                now_ms: 500,
            },
        );
        assert!(wrong.is_noop());
        assert!(state.is_restoring());
        let effects = step(
            &mut state,
            ResidencyEvent::RestoreTimedOut {
                generation: 2,
                now_ms: 600,
            },
        );
        assert_eq!(
            state,
            ResidencyState::Suspended {
                since_ms: 600,
                generation: 2
            }
        );
        assert!(effects.destroy_guest);
        assert!(effects.cancel_restore_timer);
    }

    #[test]
    fn guest_attached_ignored_outside_restoring() {
        for mut state in [
            live_visible(),
            live_background(),
            suspend_pending(),
            suspended(),
        ] {
            let before = state;
            let effects = step(
                &mut state,
                ResidencyEvent::GuestAttached {
                    awake: true,
                    now_ms: 100,
                },
            );
            assert!(effects.is_noop());
            assert_eq!(state, before);
        }
    }

    #[test]
    fn notice_channels() {
        assert_eq!(
            notice_channel(live_visible(), live_background()),
            ResidencyChannel::Suspend
        );
        assert_eq!(
            notice_channel(live_background(), suspend_pending()),
            ResidencyChannel::Suspend
        );
        assert_eq!(
            notice_channel(suspended(), restoring()),
            ResidencyChannel::Restore
        );
        assert_eq!(
            notice_channel(restoring(), live_visible()),
            ResidencyChannel::Restore
        );
        assert_eq!(
            notice_channel(restoring(), suspended()),
            ResidencyChannel::Restore
        );
    }

    #[test]
    fn full_state_event_matrix_invariants() {
        let states = [
            live_visible(),
            live_background(),
            suspend_pending(),
            suspended(),
            restoring(),
        ];
        let events = [
            report(true, true, true, 1),
            report(false, false, false, 2),
            ResidencyEvent::BeginSuspend {
                generation: 2,
                now_ms: 3,
            },
            ResidencyEvent::BeginSuspend {
                generation: 1,
                now_ms: 3,
            },
            ResidencyEvent::SuspendReady {
                generation: 1,
                now_ms: 4,
            },
            ResidencyEvent::SuspendReady {
                generation: 2,
                now_ms: 4,
            },
            ResidencyEvent::SuspendTimedOut {
                generation: 1,
                now_ms: 5,
            },
            ResidencyEvent::BeginRestore {
                generation: 2,
                now_ms: 6,
            },
            ResidencyEvent::BeginRestore {
                generation: 3,
                now_ms: 6,
            },
            ResidencyEvent::GuestAttached {
                awake: true,
                now_ms: 7,
            },
            ResidencyEvent::GuestAttached {
                awake: false,
                now_ms: 7,
            },
            ResidencyEvent::RestoreFailed { now_ms: 8 },
            ResidencyEvent::RestoreTimedOut {
                generation: 2,
                now_ms: 9,
            },
        ];
        for initial in states {
            for event in events {
                let mut state = initial;
                let effects = step(&mut state, event);
                if state == initial {
                    assert!(
                        effects.is_noop(),
                        "unchanged state for {initial:?} + {event:?} must be a no-op"
                    );
                } else {
                    assert!(
                        !effects.is_noop(),
                        "changed state for {initial:?} + {event:?} must report effects"
                    );
                    assert!(state.generation() >= initial.generation());
                }
                if effects.destroy_guest {
                    assert!(state.is_suspended());
                }
                if effects.await_suspend_ready.is_some() {
                    assert!(state.is_suspend_pending());
                }
                if effects.await_attach.is_some() {
                    assert!(state.is_restoring());
                }
            }
        }
    }
}
