//! Pure state machine for the advisory screenshot-surface handshake.
//!
//! The renderer receives `onBrowserViewScreenshotSurfacePrepare` before a screenshot and confirms
//! with `browserViewScreenshotSurfaceReady`; the release event restores its preview scaling. The
//! WebView2/Tauri shell has no Electron-style composited surface, so this coordinator only tracks
//! leases, generations, deadlines and the serialized per-guest queue — actual capture still goes
//! through [`crate::engine::Engine::capture_png`].
//!
//! Invariants:
//! - At most one active lease; different guests queue (bounded to [`MAX_QUEUED_REQUESTS`]).
//! - A lease is released only once it is ready, timed out, or cancelled for its tab. Calling
//!   [`SurfaceCoordinator::release`] while waiting for ready is ignored so the renderer is never
//!   released before it reports a stable surface.
//! - Rebind to a newer `browser_generation` for the same logical tab discards the stale lease and
//!   stale queued requests; older generations are rejected as stale.

use std::collections::VecDeque;

use serde_json::{Map, Value};

/// Default prepare timeout in milliseconds (matches `BROWSER_SCREENSHOT_SURFACE_PREPARE_TIMEOUT_MS`).
pub const DEFAULT_PREPARE_TIMEOUT_MS: u64 = 3_000;
/// Maximum number of waiting (non-active) prepare requests.
pub const MAX_QUEUED_REQUESTS: usize = 8;
/// Inclusive lower bound of a valid renderer surface scale.
pub const MIN_SURFACE_SCALE: f64 = 0.001;
/// Inclusive upper bound of a valid renderer surface scale.
pub const MAX_SURFACE_SCALE: f64 = 8.0;

/// Requested viewport layout mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewportMode {
    Natural,
    Emulated,
}

impl ViewportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Natural => "natural",
            Self::Emulated => "emulated",
        }
    }
}

/// Requested surface scaling mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceScaleMode {
    Current,
    Unscaled,
}

impl SurfaceScaleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Unscaled => "unscaled",
        }
    }
}

/// Identity of the browser view scope (mirrors `BrowserViewOperationPayload`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceScope {
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub tab_id: String,
    pub browser_id: String,
    pub browser_generation: u64,
}

/// A prepare request for one guest surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceRequest {
    pub request_id: String,
    pub scope: SurfaceScope,
    pub web_contents_id: i64,
    pub viewport: (u32, u32),
    pub viewport_mode: Option<ViewportMode>,
    pub surface_scale_mode: Option<SurfaceScaleMode>,
    pub timeout_ms: Option<u64>,
}

impl SurfaceRequest {
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms.unwrap_or(DEFAULT_PREPARE_TIMEOUT_MS)
    }
}

/// Renderer's acknowledgement that the target surface is stable.
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceReady {
    pub request_id: String,
    /// Scope echoed by the renderer; every field must match the active request.
    pub scope: SurfaceScope,
    pub web_contents_id: i64,
    pub viewport: (u32, u32),
    pub surface_scale: f64,
}

/// Outcome of [`SurfaceCoordinator::request_prepare`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareOutcome {
    /// Emit `onBrowserViewScreenshotSurfacePrepare` for this request; the lease is active.
    Emit {
        request: SurfaceRequest,
        deadline_ms: u64,
    },
    /// The same guest already has an active lease (or a queued, not-yet-emitted request); reuse
    /// its request id instead of emitting a duplicate prepare event.
    Reuse { request_id: String },
    /// A different guest is active; the request was queued.
    Queued,
    /// The request was rejected without disturbing the active lease.
    Rejected { reason: &'static str },
}

/// Outcome of [`SurfaceCoordinator::acknowledge_ready`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadyOutcome {
    Matched { request_id: String },
    Ignored { reason: &'static str },
}

/// Release payload sent to the renderer: prepare payload without
/// `viewport` / `viewportMode` / `surfaceScaleMode` / `timeoutMs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceReleasePayload {
    pub request_id: String,
    pub scope: SurfaceScope,
    pub web_contents_id: i64,
}

impl SurfaceReleasePayload {
    pub fn from_request(request: &SurfaceRequest) -> Self {
        Self {
            request_id: request.request_id.clone(),
            scope: request.scope.clone(),
            web_contents_id: request.web_contents_id,
        }
    }

    /// JSON in contract camelCase shape. Deliberately omits viewport/viewportMode/
    /// surfaceScaleMode/timeoutMs.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "requestId".to_owned(),
            Value::String(self.request_id.clone()),
        );
        map.insert(
            "workspaceKey".to_owned(),
            Value::String(self.scope.workspace_key.clone()),
        );
        if let Some(remote) = &self.scope.remote_session_id {
            map.insert("remoteSessionId".to_owned(), Value::String(remote.clone()));
        }
        map.insert(
            "sessionId".to_owned(),
            Value::String(self.scope.session_id.clone()),
        );
        map.insert("tabId".to_owned(), Value::String(self.scope.tab_id.clone()));
        map.insert(
            "browserId".to_owned(),
            Value::String(self.scope.browser_id.clone()),
        );
        map.insert(
            "browserGeneration".to_owned(),
            Value::from(self.scope.browser_generation),
        );
        map.insert(
            "webContentsId".to_owned(),
            Value::from(self.web_contents_id),
        );
        Value::Object(map)
    }
}

/// Outcome of [`SurfaceCoordinator::release`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseOutcome {
    Release {
        request_id: String,
        payload: SurfaceReleasePayload,
    },
    Ignored,
}

/// Actions the platform layer must translate into renderer events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorAction {
    Emit {
        request: SurfaceRequest,
        deadline_ms: u64,
    },
    Release {
        request_id: String,
        payload: SurfaceReleasePayload,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum LeaseState {
    Prepared { deadline_ms: u64 },
    Ready { surface_scale: f64 },
}

#[derive(Clone, Debug, PartialEq)]
struct Lease {
    request: SurfaceRequest,
    state: LeaseState,
}

/// Serialized lease/queue state machine for screenshot surface preparation.
#[derive(Default)]
pub struct SurfaceCoordinator {
    active: Option<Lease>,
    next: VecDeque<SurfaceRequest>,
}

impl SurfaceCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_request(&self) -> Option<&SurfaceRequest> {
        self.active.as_ref().map(|lease| &lease.request)
    }

    pub fn active_surface_scale(&self) -> Option<f64> {
        match self.active.as_ref().map(|lease| &lease.state) {
            Some(LeaseState::Ready { surface_scale }) => Some(*surface_scale),
            _ => None,
        }
    }

    pub fn queued_len(&self) -> usize {
        self.next.len()
    }

    /// Requests a prepared surface for `request`. See [`PrepareOutcome`].
    pub fn request_prepare(&mut self, request: SurfaceRequest, now_ms: u64) -> PrepareOutcome {
        if request.request_id.trim().is_empty() {
            return PrepareOutcome::Rejected {
                reason: "empty_request_id",
            };
        }
        if request.viewport.0 == 0 || request.viewport.1 == 0 {
            return PrepareOutcome::Rejected {
                reason: "invalid_viewport",
            };
        }

        // Generation ordering for the same logical tab: reject stale generations, discard the
        // active lease when a newer generation rebinds, and drop queued stale generations.
        let mut max_generation = None;
        if let Some(active) = &self.active {
            if same_logical_tab(&active.request.scope, &request.scope) {
                max_generation = Some(active.request.scope.browser_generation);
            }
        }
        for queued in &self.next {
            if same_logical_tab(&queued.scope, &request.scope) {
                max_generation = Some(
                    max_generation.map_or(queued.scope.browser_generation, |current| {
                        current.max(queued.scope.browser_generation)
                    }),
                );
            }
        }
        if max_generation.is_some_and(|max| request.scope.browser_generation < max) {
            return PrepareOutcome::Rejected {
                reason: "stale_generation",
            };
        }
        if let Some(active) = &self.active {
            if same_logical_tab(&active.request.scope, &request.scope)
                && active.request.scope.browser_generation < request.scope.browser_generation
            {
                self.active = None;
            }
        }
        self.next.retain(|queued| {
            !same_logical_tab(&queued.scope, &request.scope)
                || queued.scope.browser_generation >= request.scope.browser_generation
        });

        if let Some(active) = &self.active {
            if same_guest(&active.request, &request) {
                return PrepareOutcome::Reuse {
                    request_id: active.request.request_id.clone(),
                };
            }
            if let Some(queued) = self.next.iter().find(|queued| same_guest(queued, &request)) {
                return PrepareOutcome::Reuse {
                    request_id: queued.request_id.clone(),
                };
            }
            if self.next.len() >= MAX_QUEUED_REQUESTS {
                return PrepareOutcome::Rejected {
                    reason: "queue_full",
                };
            }
            self.next.push_back(request);
            return PrepareOutcome::Queued;
        }

        if let Some(queued) = self.next.iter().find(|queued| same_guest(queued, &request)) {
            return PrepareOutcome::Reuse {
                request_id: queued.request_id.clone(),
            };
        }
        if !self.next.is_empty() {
            if self.next.len() >= MAX_QUEUED_REQUESTS {
                return PrepareOutcome::Rejected {
                    reason: "queue_full",
                };
            }
            self.next.push_back(request);
            return PrepareOutcome::Queued;
        }

        let deadline_ms = now_ms.saturating_add(request.timeout_ms());
        let outcome = PrepareOutcome::Emit {
            request: request.clone(),
            deadline_ms,
        };
        self.active = Some(Lease {
            request,
            state: LeaseState::Prepared { deadline_ms },
        });
        outcome
    }

    /// Validates and accepts the renderer's ready acknowledgement. Invalid/unknown/mismatched
    /// acknowledgements are ignored without mutating state (fail-closed).
    pub fn acknowledge_ready(&mut self, ready: &SurfaceReady, now_ms: u64) -> ReadyOutcome {
        let Some(active) = self.active.as_mut() else {
            return ReadyOutcome::Ignored {
                reason: "no_active_lease",
            };
        };
        let deadline_ms = match active.state {
            LeaseState::Prepared { deadline_ms } => deadline_ms,
            LeaseState::Ready { .. } => {
                return ReadyOutcome::Ignored {
                    reason: "already_ready",
                }
            }
        };
        if now_ms >= deadline_ms {
            return ReadyOutcome::Ignored {
                reason: "prepare_timed_out",
            };
        }
        if ready.request_id != active.request.request_id {
            return ReadyOutcome::Ignored {
                reason: "request_id_mismatch",
            };
        }
        if ready.scope != active.request.scope {
            return ReadyOutcome::Ignored {
                reason: "scope_mismatch",
            };
        }
        if ready.web_contents_id != active.request.web_contents_id {
            return ReadyOutcome::Ignored {
                reason: "web_contents_id_mismatch",
            };
        }
        if ready.viewport != active.request.viewport {
            return ReadyOutcome::Ignored {
                reason: "viewport_mismatch",
            };
        }
        if !ready.surface_scale.is_finite()
            || !(MIN_SURFACE_SCALE..=MAX_SURFACE_SCALE).contains(&ready.surface_scale)
        {
            return ReadyOutcome::Ignored {
                reason: "invalid_surface_scale",
            };
        }
        active.state = LeaseState::Ready {
            surface_scale: ready.surface_scale,
        };
        ReadyOutcome::Matched {
            request_id: active.request.request_id.clone(),
        }
    }

    /// Releases a ready lease. A lease still waiting for ready is not released early; a queued
    /// (not yet emitted) request with `request_id` is dropped silently.
    pub fn release(&mut self, request_id: &str) -> ReleaseOutcome {
        let matches_active = self
            .active
            .as_ref()
            .is_some_and(|lease| lease.request.request_id == request_id);
        if matches_active {
            let lease = self.active.as_ref().expect("checked above");
            if !matches!(lease.state, LeaseState::Ready { .. }) {
                return ReleaseOutcome::Ignored;
            }
            let payload = SurfaceReleasePayload::from_request(&lease.request);
            let request_id = lease.request.request_id.clone();
            self.active = None;
            return ReleaseOutcome::Release {
                request_id,
                payload,
            };
        }
        if let Some(position) = self
            .next
            .iter()
            .position(|queued| queued.request_id == request_id)
        {
            self.next.remove(position);
        }
        ReleaseOutcome::Ignored
    }

    /// Expires a timed-out prepared lease and promotes the next queued request.
    pub fn tick(&mut self, now_ms: u64) -> Vec<CoordinatorAction> {
        let mut actions = Vec::new();
        if let Some(lease) = &self.active {
            match lease.state {
                LeaseState::Prepared { deadline_ms } if now_ms >= deadline_ms => {
                    let payload = SurfaceReleasePayload::from_request(&lease.request);
                    let request_id = lease.request.request_id.clone();
                    actions.push(CoordinatorAction::Release {
                        request_id,
                        payload,
                    });
                    self.active = None;
                }
                _ => return actions,
            }
        }
        if self.active.is_none() {
            if let Some(request) = self.next.pop_front() {
                let deadline_ms = now_ms.saturating_add(request.timeout_ms());
                actions.push(CoordinatorAction::Emit {
                    request: request.clone(),
                    deadline_ms,
                });
                self.active = Some(Lease {
                    request,
                    state: LeaseState::Prepared { deadline_ms },
                });
            }
        }
        actions
    }

    /// Force-releases any lease/queued request belonging to `tab_id` (tab close / window destroy).
    /// Active leases produce a release action (even if not yet ready); queued requests are dropped
    /// without emitting an event because their prepare was never sent.
    pub fn cancel_for_tab(&mut self, tab_id: &str) -> Vec<CoordinatorAction> {
        self.next.retain(|queued| queued.scope.tab_id != tab_id);
        let matches_active = self
            .active
            .as_ref()
            .is_some_and(|lease| lease.request.scope.tab_id == tab_id);
        if !matches_active {
            return Vec::new();
        }
        let lease = self.active.take().expect("checked above");
        let payload = SurfaceReleasePayload::from_request(&lease.request);
        let request_id = lease.request.request_id.clone();
        vec![CoordinatorAction::Release {
            request_id,
            payload,
        }]
    }
}

fn same_guest(request: &SurfaceRequest, other: &SurfaceRequest) -> bool {
    request.scope == other.scope && request.web_contents_id == other.web_contents_id
}

fn same_logical_tab(a: &SurfaceScope, b: &SurfaceScope) -> bool {
    a.workspace_key == b.workspace_key
        && a.remote_session_id == b.remote_session_id
        && a.session_id == b.session_id
        && a.tab_id == b.tab_id
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(tab: &str, generation: u64) -> SurfaceScope {
        SurfaceScope {
            workspace_key: "ws-1".to_owned(),
            remote_session_id: None,
            session_id: "sess-1".to_owned(),
            tab_id: tab.to_owned(),
            browser_id: "browser-1".to_owned(),
            browser_generation: generation,
        }
    }

    fn request(id: &str, tab: &str, web_contents_id: i64) -> SurfaceRequest {
        SurfaceRequest {
            request_id: id.to_owned(),
            scope: scope(tab, 1),
            web_contents_id,
            viewport: (800, 600),
            viewport_mode: None,
            surface_scale_mode: None,
            timeout_ms: None,
        }
    }

    fn ready_for(request: &SurfaceRequest, scale: f64) -> SurfaceReady {
        SurfaceReady {
            request_id: request.request_id.clone(),
            scope: request.scope.clone(),
            web_contents_id: request.web_contents_id,
            viewport: request.viewport,
            surface_scale: scale,
        }
    }

    #[test]
    fn first_prepare_emits_with_default_or_custom_deadline() {
        let mut coordinator = SurfaceCoordinator::new();
        let req = request("req-1", "tab-a", 9001);
        assert_eq!(
            coordinator.request_prepare(req.clone(), 1_000),
            PrepareOutcome::Emit {
                request: req.clone(),
                deadline_ms: 4_000,
            }
        );
        assert_eq!(coordinator.active_request(), Some(&req));
        assert_eq!(coordinator.queued_len(), 0);

        let mut custom = request("req-2", "tab-b", 9002);
        custom.timeout_ms = Some(500);
        let mut other = SurfaceCoordinator::new();
        assert_eq!(
            other.request_prepare(custom.clone(), 100),
            PrepareOutcome::Emit {
                request: custom,
                deadline_ms: 600,
            }
        );
        assert!(matches!(
            other.request_prepare(request("", "tab-c", 9003), 100),
            PrepareOutcome::Rejected {
                reason: "empty_request_id"
            }
        ));
        let mut zero_viewport = request("req-z", "tab-z", 9004);
        zero_viewport.viewport = (0, 600);
        assert!(matches!(
            other.request_prepare(zero_viewport, 100),
            PrepareOutcome::Rejected {
                reason: "invalid_viewport"
            }
        ));
    }

    #[test]
    fn same_guest_reuses_lease_and_other_guest_queues_up_to_limit() {
        let mut coordinator = SurfaceCoordinator::new();
        let first = request("req-1", "tab-a", 9001);
        assert!(matches!(
            coordinator.request_prepare(first.clone(), 1_000),
            PrepareOutcome::Emit { .. }
        ));
        // Same guest with a different request id reuses the active lease.
        let duplicate = request("req-1b", "tab-a", 9001);
        assert_eq!(
            coordinator.request_prepare(duplicate, 1_100),
            PrepareOutcome::Reuse {
                request_id: "req-1".to_owned()
            }
        );
        assert_eq!(coordinator.queued_len(), 0);

        for index in 0..MAX_QUEUED_REQUESTS {
            let req = request(
                &format!("queued-{index}"),
                &format!("tab-q-{index}"),
                9100 + index as i64,
            );
            assert_eq!(
                coordinator.request_prepare(req, 1_200),
                PrepareOutcome::Queued,
                "queued index {index}"
            );
        }
        assert_eq!(coordinator.queued_len(), MAX_QUEUED_REQUESTS);
        let overflow = request("overflow", "tab-overflow", 9999);
        assert_eq!(
            coordinator.request_prepare(overflow, 1_300),
            PrepareOutcome::Rejected {
                reason: "queue_full"
            }
        );
        // Active lease is undisturbed by the rejected request.
        assert_eq!(coordinator.active_request(), Some(&first));
        assert_eq!(
            coordinator.request_prepare(request("queued-0b", "tab-q-0", 9100), 1_400),
            PrepareOutcome::Reuse {
                request_id: "queued-0".to_owned()
            }
        );
    }

    #[test]
    fn acknowledge_ready_validates_identity_viewport_scale_and_deadline() {
        let mut coordinator = SurfaceCoordinator::new();
        let req = request("req-1", "tab-a", 9001);
        coordinator.request_prepare(req.clone(), 1_000);

        let mut wrong = ready_for(&req, 1.0);
        wrong.request_id = "req-other".to_owned();
        assert_eq!(
            coordinator.acknowledge_ready(&wrong, 1_100),
            ReadyOutcome::Ignored {
                reason: "request_id_mismatch"
            }
        );

        for mutate in [
            |s: &mut SurfaceScope| s.workspace_key = "ws-2".to_owned(),
            |s: &mut SurfaceScope| s.remote_session_id = Some("remote".to_owned()),
            |s: &mut SurfaceScope| s.session_id = "sess-2".to_owned(),
            |s: &mut SurfaceScope| s.tab_id = "tab-b".to_owned(),
            |s: &mut SurfaceScope| s.browser_id = "browser-2".to_owned(),
            |s: &mut SurfaceScope| s.browser_generation = 2,
        ] {
            let mut ready = ready_for(&req, 1.0);
            mutate(&mut ready.scope);
            assert_eq!(
                coordinator.acknowledge_ready(&ready, 1_100),
                ReadyOutcome::Ignored {
                    reason: "scope_mismatch"
                }
            );
        }

        let mut wrong_wc = ready_for(&req, 1.0);
        wrong_wc.web_contents_id = 9002;
        assert_eq!(
            coordinator.acknowledge_ready(&wrong_wc, 1_100),
            ReadyOutcome::Ignored {
                reason: "web_contents_id_mismatch"
            }
        );

        let mut wrong_viewport = ready_for(&req, 1.0);
        wrong_viewport.viewport = (801, 600);
        assert_eq!(
            coordinator.acknowledge_ready(&wrong_viewport, 1_100),
            ReadyOutcome::Ignored {
                reason: "viewport_mismatch"
            }
        );

        for scale in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -1.0,
            0.0009,
            8.0001,
        ] {
            let ready = ready_for(&req, scale);
            assert_eq!(
                coordinator.acknowledge_ready(&ready, 1_100),
                ReadyOutcome::Ignored {
                    reason: "invalid_surface_scale"
                },
                "scale {scale}"
            );
        }

        // Deadline is exclusive; an expired acknowledgement is ignored and state is unchanged.
        assert_eq!(
            coordinator.acknowledge_ready(&ready_for(&req, 1.0), 4_000),
            ReadyOutcome::Ignored {
                reason: "prepare_timed_out"
            }
        );
        assert_eq!(coordinator.active_surface_scale(), None);

        assert_eq!(
            coordinator.acknowledge_ready(&ready_for(&req, 0.001), 1_500),
            ReadyOutcome::Matched {
                request_id: "req-1".to_owned()
            }
        );
        assert_eq!(coordinator.active_surface_scale(), Some(0.001));
        // A second ready is ignored once the lease is already ready.
        assert_eq!(
            coordinator.acknowledge_ready(&ready_for(&req, 2.0), 1_600),
            ReadyOutcome::Ignored {
                reason: "already_ready"
            }
        );
        assert_eq!(coordinator.active_surface_scale(), Some(0.001));

        let mut upper = SurfaceCoordinator::new();
        let req_upper = request("req-u", "tab-u", 9005);
        upper.request_prepare(req_upper.clone(), 0);
        assert_eq!(
            upper.acknowledge_ready(&ready_for(&req_upper, MAX_SURFACE_SCALE), 1),
            ReadyOutcome::Matched {
                request_id: "req-u".to_owned()
            }
        );
        assert_eq!(upper.active_surface_scale(), Some(MAX_SURFACE_SCALE));
    }

    #[test]
    fn release_requires_ready_state_and_payload_omits_viewport_fields() {
        let mut coordinator = SurfaceCoordinator::new();
        let mut req = request("req-1", "tab-a", 9001);
        req.scope.remote_session_id = Some("remote-7".to_owned());
        req.viewport_mode = Some(ViewportMode::Natural);
        req.surface_scale_mode = Some(SurfaceScaleMode::Unscaled);
        req.timeout_ms = Some(1_500);
        coordinator.request_prepare(req.clone(), 1_000);

        assert_eq!(
            coordinator.release("req-1"),
            ReleaseOutcome::Ignored,
            "release during prepare must not emit a release"
        );
        assert_eq!(coordinator.active_request(), Some(&req));
        assert_eq!(coordinator.release("missing"), ReleaseOutcome::Ignored);

        coordinator.acknowledge_ready(&ready_for(&req, 2.0), 1_100);
        let outcome = coordinator.release("req-1");
        let ReleaseOutcome::Release {
            request_id,
            payload,
        } = outcome
        else {
            panic!("expected release, got {outcome:?}");
        };
        assert_eq!(request_id, "req-1");
        assert_eq!(payload.request_id, "req-1");
        assert_eq!(payload.web_contents_id, 9001);
        let json = payload.to_json();
        assert_eq!(json["requestId"], "req-1");
        assert_eq!(json["workspaceKey"], "ws-1");
        assert_eq!(json["remoteSessionId"], "remote-7");
        assert_eq!(json["sessionId"], "sess-1");
        assert_eq!(json["tabId"], "tab-a");
        assert_eq!(json["browserId"], "browser-1");
        assert_eq!(json["browserGeneration"], 1);
        assert_eq!(json["webContentsId"], 9001);
        for forbidden in [
            "viewport",
            "viewportMode",
            "surfaceScaleMode",
            "timeoutMs",
            "surfaceScale",
        ] {
            assert!(json.get(forbidden).is_none(), "unexpected key {forbidden}");
        }
        assert!(coordinator.active_request().is_none());
        assert_eq!(coordinator.release("req-1"), ReleaseOutcome::Ignored);

        let mut no_remote = SurfaceReleasePayload::from_request(&request("r", "t", 1));
        no_remote.scope.remote_session_id = None;
        assert!(no_remote.to_json().get("remoteSessionId").is_none());
    }

    #[test]
    fn tick_expires_prepared_lease_and_promotes_next_queued_request() {
        let mut coordinator = SurfaceCoordinator::new();
        let first = request("req-1", "tab-a", 9001);
        assert!(matches!(
            coordinator.request_prepare(first.clone(), 1_000),
            PrepareOutcome::Emit {
                deadline_ms: 4_000,
                ..
            }
        ));
        let mut second = request("req-2", "tab-b", 9002);
        second.timeout_ms = Some(500);
        assert_eq!(
            coordinator.request_prepare(second.clone(), 1_000),
            PrepareOutcome::Queued
        );
        assert!(coordinator.tick(3_999).is_empty());
        assert_eq!(coordinator.active_request(), Some(&first));

        let actions = coordinator.tick(4_000);
        assert_eq!(actions.len(), 2);
        match &actions[0] {
            CoordinatorAction::Release {
                request_id,
                payload,
            } => {
                assert_eq!(request_id, "req-1");
                assert_eq!(payload.request_id, "req-1");
                assert_eq!(payload.web_contents_id, 9001);
            }
            other => panic!("expected release first, got {other:?}"),
        }
        assert_eq!(
            actions[1],
            CoordinatorAction::Emit {
                request: second.clone(),
                deadline_ms: 4_500,
            }
        );
        assert_eq!(coordinator.active_request(), Some(&second));
        assert_eq!(coordinator.queued_len(), 0);
        // Ready leases have no prepare deadline and are not expired by tick.
        coordinator.acknowledge_ready(&ready_for(&second, 1.0), 4_100);
        assert!(coordinator.tick(99_999).is_empty());
        assert_eq!(coordinator.active_surface_scale(), Some(1.0));
    }

    #[test]
    fn release_of_ready_lease_promotes_queue_on_next_tick_and_drops_released_queue_item() {
        let mut coordinator = SurfaceCoordinator::new();
        let first = request("req-1", "tab-a", 9001);
        coordinator.request_prepare(first.clone(), 0);
        let second = request("req-2", "tab-b", 9002);
        let third = request("req-3", "tab-c", 9003);
        assert_eq!(
            coordinator.request_prepare(second.clone(), 0),
            PrepareOutcome::Queued
        );
        assert_eq!(
            coordinator.request_prepare(third.clone(), 0),
            PrepareOutcome::Queued
        );
        // Releasing a queued request drops it without an event.
        assert_eq!(coordinator.release("req-2"), ReleaseOutcome::Ignored);
        assert_eq!(coordinator.queued_len(), 1);

        coordinator.acknowledge_ready(&ready_for(&first, 1.0), 100);
        assert!(matches!(
            coordinator.release("req-1"),
            ReleaseOutcome::Release { .. }
        ));
        let actions = coordinator.tick(500);
        assert_eq!(
            actions,
            vec![CoordinatorAction::Emit {
                request: third,
                deadline_ms: 3_500,
            }]
        );
    }

    #[test]
    fn cancel_for_tab_releases_only_matching_active_lease_and_drops_its_queue() {
        let mut coordinator = SurfaceCoordinator::new();
        let first = request("req-1", "tab-a", 9001);
        coordinator.request_prepare(first, 0);
        coordinator.request_prepare(request("req-a2", "tab-a", 9002), 0);
        coordinator.request_prepare(request("req-b", "tab-b", 9003), 0);
        assert_eq!(coordinator.queued_len(), 2);

        let actions = coordinator.cancel_for_tab("tab-b");
        assert!(actions.is_empty());
        assert_eq!(coordinator.queued_len(), 1);
        assert_eq!(
            coordinator.active_request().map(|r| r.request_id.as_str()),
            Some("req-1")
        );

        let actions = coordinator.cancel_for_tab("tab-a");
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            CoordinatorAction::Release {
                request_id,
                payload,
            } => {
                assert_eq!(request_id, "req-1");
                assert_eq!(payload.scope.tab_id, "tab-a");
            }
            other => panic!("expected release, got {other:?}"),
        }
        assert!(coordinator.active_request().is_none());
        assert_eq!(coordinator.queued_len(), 0);
        assert!(coordinator.tick(0).is_empty());
    }

    #[test]
    fn generation_rebind_discards_stale_lease_and_rejects_stale_generation() {
        let mut coordinator = SurfaceCoordinator::new();
        let old_request = request("req-old", "tab-a", 9001);
        coordinator.request_prepare(old_request.clone(), 1_000);
        coordinator.acknowledge_ready(&ready_for(&old_request, 1.0), 1_100);

        let mut new_request = request("req-new", "tab-a", 9002);
        new_request.scope.browser_generation = 2;
        assert_eq!(
            coordinator.request_prepare(new_request.clone(), 2_000),
            PrepareOutcome::Emit {
                request: new_request.clone(),
                deadline_ms: 5_000,
            }
        );
        // The stale ready from the old generation is discarded (request id no longer active).
        assert_eq!(
            coordinator.acknowledge_ready(&ready_for(&old_request, 1.0), 2_100),
            ReadyOutcome::Ignored {
                reason: "request_id_mismatch"
            }
        );
        // A late ready for the new request id but with the old generation scope is ignored.
        let mut stale_scope_ready = ready_for(&new_request, 1.0);
        stale_scope_ready.scope.browser_generation = 1;
        assert_eq!(
            coordinator.acknowledge_ready(&stale_scope_ready, 2_100),
            ReadyOutcome::Ignored {
                reason: "scope_mismatch"
            }
        );
        // A stale generation prepare arriving after the rebind is rejected.
        let mut stale = request("req-stale", "tab-a", 9003);
        stale.scope.browser_generation = 1;
        assert_eq!(
            coordinator.request_prepare(stale, 2_200),
            PrepareOutcome::Rejected {
                reason: "stale_generation"
            }
        );
        assert_eq!(
            coordinator.acknowledge_ready(&ready_for(&new_request, 1.5), 2_300),
            ReadyOutcome::Matched {
                request_id: "req-new".to_owned()
            }
        );
        assert_eq!(coordinator.active_surface_scale(), Some(1.5));
    }

    #[test]
    fn generation_rebind_cleans_stale_queued_entries_for_same_tab() {
        let mut coordinator = SurfaceCoordinator::new();
        coordinator.request_prepare(request("active", "tab-active", 9000), 0);
        let mut stale_queued = request("queued-old", "tab-a", 9001);
        stale_queued.scope.browser_generation = 1;
        assert_eq!(
            coordinator.request_prepare(stale_queued, 0),
            PrepareOutcome::Queued
        );
        let mut fresh = request("queued-new", "tab-a", 9002);
        fresh.scope.browser_generation = 2;
        assert_eq!(
            coordinator.request_prepare(fresh.clone(), 0),
            PrepareOutcome::Queued
        );
        assert_eq!(coordinator.queued_len(), 1);
        // Cancel the active guest: the next tick must emit only the fresh generation.
        coordinator.cancel_for_tab("tab-active");
        let actions = coordinator.tick(100);
        assert_eq!(
            actions,
            vec![CoordinatorAction::Emit {
                request: fresh,
                deadline_ms: 3_100,
            }]
        );
    }
}
