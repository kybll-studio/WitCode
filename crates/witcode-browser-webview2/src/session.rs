//! Stateful session layer on top of [`Engine`].
//!
//! Keeps per-guest desired surface state (bounds/zoom/visibility) so redundant engine calls are
//! avoided, serializes captures per guest, and implements the hidden-controller capture lease:
//! when a guest is hidden its controller is shown just long enough for CDP
//! `Page.captureScreenshot` to succeed, then hidden again — with generation checks so a capture
//! that finishes after its guest was destroyed/replaced never touches the new guest.
//!
//! Locking invariants:
//! - `state` is only held for short in-memory reads/writes, never across a blocking engine call.
//! - Per-key operation locks serialize lifecycle/surface mutations for one guest key so a desired
//!   state can be computed, applied to the engine without holding `state`, then committed. Other
//!   guest keys and state readers (`has_guest`, `guest_snapshot`, ...) are never blocked by a slow
//!   engine call on one key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::engine::{
    Bounds, CaptureClip, DataClearKind, DownloadResolve, Engine, EngineCallError, EngineEvent,
    EngineViewState, GuestSpec, ProfilePermissionRecord, ProfilePermissionState,
};
use crate::png::validate_png;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// Delay between temporarily showing a hidden controller and taking the screenshot.
    pub stabilize_delay: Duration,
    /// Default timeout for a screenshot call.
    pub capture_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            stabilize_delay: Duration::from_millis(250),
            capture_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    NotFound,
    Busy,
    Timeout,
    InvalidClip,
    /// The guest was destroyed or replaced while the capture was in flight.
    Stale,
    Failed(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "guest not found"),
            Self::Busy => write!(f, "capture already in progress"),
            Self::Timeout => write!(f, "capture timed out"),
            Self::InvalidClip => write!(f, "invalid capture clip"),
            Self::Stale => write!(f, "guest was replaced during capture"),
            Self::Failed(message) => write!(f, "capture failed: {message}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GuestSnapshot {
    pub generation: u64,
    pub bounds: Bounds,
    pub zoom: f64,
    pub visible: bool,
    pub shown_visible: bool,
}

#[derive(Clone, Debug)]
struct GuestRecord {
    generation: u64,
    bounds: Bounds,
    zoom: f64,
    /// Desired visibility from the platform layer.
    visible: bool,
    /// Visibility last applied to the engine.
    shown_visible: bool,
}

#[derive(Default)]
struct SessionState {
    guests: HashMap<String, GuestRecord>,
    /// Active capture leases keyed by guest key, valued by the captured guest generation.
    capturing: HashMap<String, u64>,
    next_generation: u64,
}

pub struct EngineSession<E: Engine> {
    engine: E,
    config: SessionConfig,
    state: Mutex<SessionState>,
    /// Per-key mutation locks (never held across `state`; see module docs). Weak entries let the
    /// table reclaim locks for keys with no in-flight operation so long-lived sessions with many
    /// attached/destroyed tabs do not accumulate one lock per historical key.
    op_locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

const MIN_ZOOM: f64 = 0.25;
const MAX_ZOOM: f64 = 5.0;
const EPSILON: f64 = 0.0005;

fn clamp_zoom(zoom: f64) -> f64 {
    if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

impl<E: Engine> EngineSession<E> {
    pub fn new(engine: E, config: SessionConfig) -> Self {
        Self {
            engine,
            config,
            state: Mutex::new(SessionState::default()),
            op_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> SessionConfig {
        self.config
    }

    pub fn has_guest(&self, key: &str) -> bool {
        self.lock_state().guests.contains_key(key)
    }

    pub fn guest_snapshot(&self, key: &str) -> Option<GuestSnapshot> {
        self.lock_state()
            .guests
            .get(key)
            .map(|record| GuestSnapshot {
                generation: record.generation,
                bounds: record.bounds,
                zoom: record.zoom,
                visible: record.visible,
                shown_visible: record.shown_visible,
            })
    }

    pub fn guest_generation(&self, key: &str) -> Option<u64> {
        self.lock_state()
            .guests
            .get(key)
            .map(|record| record.generation)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_op_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Weak<Mutex<()>>>> {
        self.op_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn op_lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.lock_op_map();
        // Reclaim locks whose last owner finished so the table is bounded by live operations.
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    #[cfg(test)]
    fn op_lock_table_len(&self) -> usize {
        self.lock_op_map().len()
    }

    /// Creates (or replaces) the guest described by `spec`. Returns the new guest generation.
    ///
    /// The guest record is only published **after** the engine reports a successful create, so
    /// `has_guest` never reports a ghost guest during a slow/failing native create and other
    /// readers are not blocked behind this key's operation lock while the engine call is running.
    pub fn create_guest(&self, spec: GuestSpec) -> Result<u64, String> {
        let key = spec.key.clone();
        let op = self.op_lock_for(&key);
        let _op_guard = op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.has_guest(&key) {
            self.destroy_guest_locked(&key, None)?;
        }
        let bounds = spec.bounds.clamped();
        let zoom = clamp_zoom(spec.zoom);
        let visible = spec.visible;
        self.engine.create_guest(spec)?;
        let generation = {
            let mut state = self.lock_state();
            state.next_generation = state.next_generation.saturating_add(1);
            let generation = state.next_generation;
            state.capturing.remove(&key);
            state.guests.insert(
                key,
                GuestRecord {
                    generation,
                    bounds,
                    zoom,
                    visible,
                    shown_visible: visible,
                },
            );
            generation
        };
        Ok(generation)
    }

    /// Destroys the guest with `key` if present. State is only removed after the engine reports a
    /// successful destroy so a failed destroy stays retryable.
    pub fn destroy_guest(&self, key: &str) -> Result<bool, String> {
        let op = self.op_lock_for(key);
        let _op_guard = op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.destroy_guest_locked(key, None)
    }

    /// Destroys the guest with `key` only when its live generation matches `generation`.
    /// Returns `Ok(false)` without touching the guest when it is missing or was replaced.
    pub fn destroy_guest_if_generation(&self, key: &str, generation: u64) -> Result<bool, String> {
        let op = self.op_lock_for(key);
        let _op_guard = op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.destroy_guest_locked(key, Some(generation))
    }

    fn destroy_guest_locked(
        &self,
        key: &str,
        expected_generation: Option<u64>,
    ) -> Result<bool, String> {
        let current_generation = match self.lock_state().guests.get(key) {
            Some(record) => record.generation,
            None => return Ok(false),
        };
        if let Some(expected) = expected_generation {
            if expected != current_generation {
                return Ok(false);
            }
        }
        self.engine.destroy_guest(key)?;
        let mut state = self.lock_state();
        if state.guests.get(key).map(|record| record.generation) == Some(current_generation) {
            state.guests.remove(key);
            if state.capturing.get(key) == Some(&current_generation) {
                state.capturing.remove(key);
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn navigate(&self, key: &str, url: &str) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.navigate(key, url)
    }

    pub fn navigate_preview(
        &self,
        key: &str,
        file_url: &str,
        source_path: &std::path::Path,
        expires_at: u64,
    ) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine
            .navigate_preview(key, file_url, source_path, expires_at)
    }

    pub fn go_back(&self, key: &str) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.go_back(key)
    }

    pub fn go_forward(&self, key: &str) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.go_forward(key)
    }

    pub fn reload(&self, key: &str) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.reload(key)
    }

    pub fn stop(&self, key: &str) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.stop(key)
    }

    pub fn view_state(&self, key: &str) -> Result<EngineViewState, String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.view_state(key)
    }

    /// Engine-level guest instance token (used to reject stale tagged callbacks).
    pub fn engine_guest_generation(&self, key: &str) -> Option<u64> {
        self.engine.guest_generation(key)
    }

    pub fn set_profile_permission_state(
        &self,
        origin: &str,
        permission: &str,
        state: ProfilePermissionState,
    ) -> Result<(), String> {
        self.engine
            .set_profile_permission_state(origin, permission, state)
    }

    pub fn profile_permission_settings(&self) -> Result<Vec<ProfilePermissionRecord>, String> {
        self.engine.profile_permission_settings()
    }

    pub fn focus(&self, key: &str) -> Result<(), String> {
        if !self.has_guest(key) {
            return Err(format!("guest not found: {key}"));
        }
        self.engine.focus(key)
    }

    /// Applies desired surface state to the engine, issuing only the calls whose values changed.
    /// Returns `true` when at least one engine call was made.
    ///
    /// Desired `visible` is recorded immediately; `shown_visible` is only committed after the
    /// engine call succeeds, so a failed hide/show is retried by the next identical sync. While a
    /// capture lease for this exact generation is active, visibility changes are deferred.
    pub fn sync_surface(
        &self,
        key: &str,
        bounds: Bounds,
        zoom: f64,
        visible: bool,
    ) -> Result<bool, String> {
        let bounds = bounds.clamped();
        let zoom = clamp_zoom(zoom);
        let op = self.op_lock_for(key);
        let _op_guard = op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (generation, apply_bounds, apply_zoom, apply_visible) = {
            let mut state = self.lock_state();
            let (generation, old_bounds, old_zoom, lease_active) = match state.guests.get(key) {
                Some(record) => (
                    record.generation,
                    record.bounds,
                    record.zoom,
                    state.capturing.get(key) == Some(&record.generation),
                ),
                None => return Err(format!("guest not found: {key}")),
            };
            let record = state.guests.get_mut(key).expect("guest checked above");
            record.visible = visible;
            let apply_bounds = !old_bounds.approx_eq(&bounds);
            let apply_zoom = (old_zoom - zoom).abs() > EPSILON;
            let apply_visible = !lease_active && record.shown_visible != visible;
            (generation, apply_bounds, apply_zoom, apply_visible)
        };
        let mut applied = false;
        if apply_bounds {
            self.engine.set_bounds(key, bounds)?;
            let mut state = self.lock_state();
            if let Some(record) = state.guests.get_mut(key) {
                if record.generation == generation {
                    record.bounds = bounds;
                }
            }
            applied = true;
        }
        if apply_zoom {
            self.engine.set_zoom(key, zoom)?;
            let mut state = self.lock_state();
            if let Some(record) = state.guests.get_mut(key) {
                if record.generation == generation {
                    record.zoom = zoom;
                }
            }
            applied = true;
        }
        if apply_visible {
            self.engine.set_visible(key, visible)?;
            let mut state = self.lock_state();
            if let Some(record) = state.guests.get_mut(key) {
                if record.generation == generation {
                    record.shown_visible = visible;
                }
            }
            applied = true;
        }
        Ok(applied)
    }

    pub fn cdp_call(
        &self,
        key: &str,
        method: &str,
        params: &str,
        timeout: Duration,
    ) -> Result<String, EngineCallError> {
        if !self.has_guest(key) {
            return Err(EngineCallError::not_found(format!("guest {key}")));
        }
        self.engine.cdp_call(key, method, params, timeout)
    }

    pub fn drain_events(&self) -> Vec<EngineEvent> {
        self.engine.drain_events()
    }

    /// Resolves a deferred `DownloadStarting` request (or cancels an active download) through the
    /// engine. Engine failures are mapped to [`EngineCallError::Failed`].
    pub fn resolve_download(
        &self,
        key: &str,
        download_id: u64,
        resolve: DownloadResolve,
    ) -> Result<(), EngineCallError> {
        self.engine
            .resolve_download(key, download_id, resolve)
            .map_err(|message| EngineCallError::failed("resolve_download", message))
    }

    /// Answers a deferred `PermissionRequested` request through the engine.
    pub fn resolve_permission(
        &self,
        key: &str,
        request_id: u64,
        allow: bool,
    ) -> Result<(), EngineCallError> {
        self.engine
            .resolve_permission(key, request_id, allow)
            .map_err(|message| EngineCallError::failed("resolve_permission", message))
    }

    /// Clears browsing data for the engine's managed WebView2 profiles and context directories.
    pub fn clear_browsing_data(&self, kind: DataClearKind) -> Result<(), EngineCallError> {
        self.engine
            .clear_browsing_data(kind)
            .map_err(|message| EngineCallError::failed("clear_browsing_data", message))
    }

    /// Captures a PNG of the guest's current viewport (or `clip`).
    ///
    /// A hidden guest is shown for the duration of the capture (see module docs); the previous
    /// desired visibility is restored afterwards even when the capture fails or times out.
    pub fn capture_png(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
    ) -> Result<Vec<u8>, CaptureError> {
        self.capture_png_inner(key, clip, None)
    }

    /// Captures a PNG only when the guest is still at `generation`; returns
    /// [`CaptureError::Stale`] when it was destroyed or replaced. Used by the platform bridge to
    /// avoid attributing a capture to a re-bound guest.
    pub fn capture_png_for_generation(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
        generation: u64,
    ) -> Result<Vec<u8>, CaptureError> {
        self.capture_png_inner(key, clip, Some(generation))
    }

    fn capture_png_inner(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
        expected_generation: Option<u64>,
    ) -> Result<Vec<u8>, CaptureError> {
        if let Some(clip) = clip {
            if !clip.is_valid() {
                return Err(CaptureError::InvalidClip);
            }
        }
        let generation = {
            let mut state = self.lock_state();
            let Some(record) = state.guests.get(key) else {
                return Err(CaptureError::NotFound);
            };
            if let Some(expected) = expected_generation {
                if record.generation != expected {
                    return Err(CaptureError::Stale);
                }
            }
            let generation = record.generation;
            if state.capturing.get(key) == Some(&generation) {
                return Err(CaptureError::Busy);
            }
            state.capturing.insert(key.to_owned(), generation);
            generation
        };
        // RAII guard ensures `capturing` is cleared on every exit path without clobbering a newer
        // generation's lease.
        let _capture_guard = CaptureGuard {
            session: self,
            key,
            generation,
        };

        // Visibility lease: show the hidden controller (if needed) under the per-key op lock so
        // the guest cannot be replaced between the generation check and the engine call.
        let shown_was_hidden = {
            let op = self.op_lock_for(key);
            let _op_guard = op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let needs_show = {
                let state = self.lock_state();
                match state.guests.get(key) {
                    Some(record) if record.generation == generation => !record.shown_visible,
                    Some(_) => return Err(CaptureError::Stale),
                    None => return Err(CaptureError::NotFound),
                }
            };
            if needs_show {
                if let Err(error) = self.engine.set_visible(key, true) {
                    // `shown_visible` stays false: the lease never claims a show that failed.
                    return Err(CaptureError::Failed(error));
                }
                let mut state = self.lock_state();
                if let Some(record) = state.guests.get_mut(key) {
                    if record.generation == generation {
                        record.shown_visible = true;
                    }
                }
                true
            } else {
                false
            }
        };
        if shown_was_hidden {
            std::thread::sleep(self.config.stabilize_delay);
        }

        let result = self
            .engine
            .capture_png(key, clip, self.config.capture_timeout);
        let restore_result = self.restore_after_capture(key, generation);

        match result {
            Ok(bytes) => {
                validate_png(&bytes).map_err(CaptureError::Failed)?;
                restore_result?;
                Ok(bytes)
            }
            Err(EngineCallError::NotFound(_)) => Err(CaptureError::NotFound),
            Err(EngineCallError::Timeout(_)) => Err(CaptureError::Timeout),
            Err(EngineCallError::Failed(message)) => Err(CaptureError::Failed(message)),
        }
    }

    /// Restores visibility after a capture if `generation` is still the live guest. Returns
    /// [`CaptureError::Stale`] when the guest was destroyed or replaced mid-capture.
    fn restore_after_capture(&self, key: &str, generation: u64) -> Result<(), CaptureError> {
        let op = self.op_lock_for(key);
        let _op_guard = op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let desired = {
            let state = self.lock_state();
            match state.guests.get(key) {
                Some(record) if record.generation == generation => {
                    if record.visible != record.shown_visible {
                        Some(record.visible)
                    } else {
                        None
                    }
                }
                _ => return Err(CaptureError::Stale),
            }
        };
        let Some(desired) = desired else {
            return Ok(());
        };
        self.engine
            .set_visible(key, desired)
            .map_err(CaptureError::Failed)?;
        let mut state = self.lock_state();
        if let Some(record) = state.guests.get_mut(key) {
            if record.generation == generation {
                record.shown_visible = desired;
            }
        }
        Ok(())
    }
}

struct CaptureGuard<'a, E: Engine> {
    session: &'a EngineSession<E>,
    key: &'a str,
    generation: u64,
}

impl<E: Engine> Drop for CaptureGuard<'_, E> {
    fn drop(&mut self) {
        let mut state = self.session.lock_state();
        if state.capturing.get(self.key) == Some(&self.generation) {
            state.capturing.remove(self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Condvar};

    use super::*;
    use crate::engine::ContextKind;

    fn png_bytes() -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&640u32.to_be_bytes());
        ihdr.extend_from_slice(&400u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&crate::png::png_chunk(b"IHDR", &ihdr));
        bytes.extend_from_slice(&crate::png::png_chunk(
            b"IDAT",
            &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
        ));
        bytes.extend_from_slice(&crate::png::png_chunk(b"IEND", &[]));
        bytes
    }

    #[derive(Default)]
    struct Gate {
        block_capture: bool,
        entered: usize,
        released: bool,
        block_create: bool,
        create_entered: usize,
        create_released: bool,
    }

    #[derive(Default)]
    struct MockShared {
        calls: Mutex<Vec<String>>,
        specs: Mutex<HashMap<String, GuestSpec>>,
        gate: Mutex<Gate>,
        gate_cv: Condvar,
        capture_result: Mutex<Option<Result<Vec<u8>, EngineCallError>>>,
        visible_results: Mutex<VecDeque<Result<(), String>>>,
        fail_create: AtomicBool,
        fail_destroy: AtomicBool,
        fail_download_resolve: AtomicBool,
        fail_permission_resolve: AtomicBool,
        fail_clear_browsing_data: AtomicBool,
        fail_history_action: AtomicBool,
        view_state_result: Mutex<Option<Result<EngineViewState, String>>>,
    }

    #[derive(Clone, Default)]
    struct MockEngine {
        shared: Arc<MockShared>,
    }

    impl MockEngine {
        fn record(&self, line: impl Into<String>) {
            self.shared.calls.lock().unwrap().push(line.into());
        }

        fn calls(&self) -> Vec<String> {
            self.shared.calls.lock().unwrap().clone()
        }

        fn block_capture(&self) {
            self.shared.gate.lock().unwrap().block_capture = true;
        }

        fn wait_capture_entered(&self) {
            let mut gate = self.shared.gate.lock().unwrap();
            while gate.entered == 0 {
                gate = self.shared.gate_cv.wait(gate).unwrap();
            }
        }

        fn release_capture(&self) {
            let mut gate = self.shared.gate.lock().unwrap();
            gate.released = true;
            self.shared.gate_cv.notify_all();
        }

        fn block_create(&self) {
            self.shared.gate.lock().unwrap().block_create = true;
        }

        fn wait_create_entered(&self) {
            let mut gate = self.shared.gate.lock().unwrap();
            while gate.create_entered == 0 {
                gate = self.shared.gate_cv.wait(gate).unwrap();
            }
        }

        fn release_create(&self) {
            let mut gate = self.shared.gate.lock().unwrap();
            gate.create_released = true;
            self.shared.gate_cv.notify_all();
        }

        fn set_capture_result(&self, result: Result<Vec<u8>, EngineCallError>) {
            *self.shared.capture_result.lock().unwrap() = Some(result);
        }

        fn push_visible_result(&self, result: Result<(), String>) {
            self.shared
                .visible_results
                .lock()
                .unwrap()
                .push_back(result);
        }

        fn fail_destroy(&self, fail: bool) {
            self.shared.fail_destroy.store(fail, Ordering::SeqCst);
        }

        fn fail_download_resolve(&self, fail: bool) {
            self.shared
                .fail_download_resolve
                .store(fail, Ordering::SeqCst);
        }

        fn fail_permission_resolve(&self, fail: bool) {
            self.shared
                .fail_permission_resolve
                .store(fail, Ordering::SeqCst);
        }

        fn fail_clear_browsing_data(&self, fail: bool) {
            self.shared
                .fail_clear_browsing_data
                .store(fail, Ordering::SeqCst);
        }

        fn fail_next_history_action(&self) {
            self.shared
                .fail_history_action
                .store(true, Ordering::SeqCst);
        }

        fn set_view_state(&self, result: Result<EngineViewState, String>) {
            *self.shared.view_state_result.lock().unwrap() = Some(result);
        }

        fn history_outcome(&self) -> Result<(), String> {
            if self
                .shared
                .fail_history_action
                .swap(false, Ordering::SeqCst)
            {
                Err("mock history action failure".to_owned())
            } else {
                Ok(())
            }
        }
    }

    impl Engine for MockEngine {
        fn create_guest(&self, spec: GuestSpec) -> Result<(), String> {
            self.record(format!(
                "create:{}:{}:{}:{}:{}",
                spec.key,
                spec.data_directory.display(),
                spec.initial_url,
                spec.bounds.clamped().width,
                spec.visible
            ));
            let should_block = self.shared.gate.lock().unwrap().block_create;
            if should_block {
                let mut gate = self.shared.gate.lock().unwrap();
                gate.create_entered += 1;
                self.shared.gate_cv.notify_all();
                while !gate.create_released {
                    gate = self.shared.gate_cv.wait(gate).unwrap();
                }
            }
            if self.shared.fail_create.load(Ordering::SeqCst) {
                return Err("mock create failure".to_owned());
            }
            self.shared
                .specs
                .lock()
                .unwrap()
                .insert(spec.key.clone(), spec);
            Ok(())
        }
        fn destroy_guest(&self, key: &str) -> Result<bool, String> {
            self.record(format!("destroy:{key}"));
            if self.shared.fail_destroy.load(Ordering::SeqCst) {
                return Err("mock destroy failure".to_owned());
            }
            Ok(self.shared.specs.lock().unwrap().remove(key).is_some())
        }
        fn navigate(&self, key: &str, url: &str) -> Result<(), String> {
            self.record(format!("navigate:{key}:{url}"));
            Ok(())
        }
        fn set_bounds(&self, key: &str, bounds: Bounds) -> Result<(), String> {
            self.record(format!(
                "bounds:{key}:{:.1},{:.1},{:.1},{:.1}",
                bounds.x, bounds.y, bounds.width, bounds.height
            ));
            Ok(())
        }
        fn set_visible(&self, key: &str, visible: bool) -> Result<(), String> {
            self.record(format!("visible:{key}:{visible}"));
            if let Some(result) = self.shared.visible_results.lock().unwrap().pop_front() {
                result?;
            }
            Ok(())
        }
        fn set_zoom(&self, key: &str, zoom: f64) -> Result<(), String> {
            self.record(format!("zoom:{key}:{zoom:.2}"));
            Ok(())
        }
        fn focus(&self, key: &str) -> Result<(), String> {
            self.record(format!("focus:{key}"));
            Ok(())
        }
        fn go_back(&self, key: &str) -> Result<(), String> {
            self.record(format!("go_back:{key}"));
            self.history_outcome()
        }
        fn go_forward(&self, key: &str) -> Result<(), String> {
            self.record(format!("go_forward:{key}"));
            self.history_outcome()
        }
        fn reload(&self, key: &str) -> Result<(), String> {
            self.record(format!("reload:{key}"));
            self.history_outcome()
        }
        fn stop(&self, key: &str) -> Result<(), String> {
            self.record(format!("stop:{key}"));
            self.history_outcome()
        }
        fn view_state(&self, key: &str) -> Result<EngineViewState, String> {
            self.record(format!("view_state:{key}"));
            if let Some(result) = self.shared.view_state_result.lock().unwrap().take() {
                return result;
            }
            Ok(EngineViewState::default())
        }
        fn cdp_call(
            &self,
            key: &str,
            method: &str,
            params: &str,
            _timeout: Duration,
        ) -> Result<String, EngineCallError> {
            self.record(format!("cdp:{key}:{method}:{params}"));
            Ok("{\"ok\":true}".to_owned())
        }
        fn capture_png(
            &self,
            key: &str,
            clip: Option<CaptureClip>,
            _timeout: Duration,
        ) -> Result<Vec<u8>, EngineCallError> {
            self.record(match clip {
                Some(c) => format!(
                    "capture:{key}:clip:{:.0},{:.0},{:.0},{:.0}",
                    c.x, c.y, c.width, c.height
                ),
                None => format!("capture:{key}"),
            });
            let should_block = self.shared.gate.lock().unwrap().block_capture;
            if should_block {
                let mut gate = self.shared.gate.lock().unwrap();
                gate.entered += 1;
                self.shared.gate_cv.notify_all();
                while !gate.released {
                    gate = self.shared.gate_cv.wait(gate).unwrap();
                }
            }
            let injected = self.shared.capture_result.lock().unwrap().take();
            injected.unwrap_or_else(|| Ok(png_bytes()))
        }
        fn drain_events(&self) -> Vec<EngineEvent> {
            Vec::new()
        }
        fn has_guest(&self, key: &str) -> bool {
            self.shared.specs.lock().unwrap().contains_key(key)
        }
        fn resolve_download(
            &self,
            key: &str,
            download_id: u64,
            resolve: DownloadResolve,
        ) -> Result<(), String> {
            self.record(format!(
                "resolve_download:{key}:{download_id}:{}",
                match resolve {
                    DownloadResolve::AllowToPath(path) => {
                        format!("allow:{}", path.display())
                    }
                    DownloadResolve::Cancel => "cancel".to_owned(),
                }
            ));
            if self.shared.fail_download_resolve.load(Ordering::SeqCst) {
                return Err("mock download resolve failure".to_owned());
            }
            Ok(())
        }
        fn resolve_permission(
            &self,
            key: &str,
            request_id: u64,
            allow: bool,
        ) -> Result<(), String> {
            self.record(format!("resolve_permission:{key}:{request_id}:{allow}"));
            if self.shared.fail_permission_resolve.load(Ordering::SeqCst) {
                return Err("mock permission resolve failure".to_owned());
            }
            Ok(())
        }
        fn clear_browsing_data(&self, kind: DataClearKind) -> Result<(), String> {
            self.record(format!(
                "clear_browsing_data:{}",
                match kind {
                    DataClearKind::Cache => "cache",
                    DataClearKind::All => "all",
                }
            ));
            if self.shared.fail_clear_browsing_data.load(Ordering::SeqCst) {
                return Err("mock clear browsing data failure".to_owned());
            }
            Ok(())
        }
    }

    fn spec(key: &str, visible: bool) -> GuestSpec {
        GuestSpec {
            key: key.to_owned(),
            window_label: "main".to_owned(),
            data_directory: std::path::PathBuf::from("C:/tmp/wv2/default"),
            initial_url: "about:blank".to_owned(),
            bounds: Bounds::new(0.0, 0.0, 640.0, 480.0),
            zoom: 1.0,
            visible,
            url_policy: witcode_browser::url_policy::UrlPolicy::default(),
        }
    }

    fn session(mock: &MockEngine) -> EngineSession<MockEngine> {
        EngineSession::new(
            mock.clone(),
            SessionConfig {
                stabilize_delay: Duration::from_millis(1),
                capture_timeout: Duration::from_millis(500),
            },
        )
    }

    fn default_bounds() -> Bounds {
        Bounds::new(0.0, 0.0, 640.0, 480.0)
    }

    #[test]
    fn sync_surface_applies_only_changed_values_in_order() {
        let mock = MockEngine::default();
        let session = session(&mock);
        let generation = session.create_guest(spec("tab-a", true)).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(session.guest_generation("tab-a"), Some(1));
        assert!(session.has_guest("tab-a"));

        let changed = session
            .sync_surface("tab-a", Bounds::new(10.0, 20.0, 300.0, 200.0), 0.5, false)
            .unwrap();
        assert!(changed);
        assert_eq!(
            mock.calls(),
            vec![
                "create:tab-a:C:/tmp/wv2/default:about:blank:640:true".to_owned(),
                "bounds:tab-a:10.0,20.0,300.0,200.0".to_owned(),
                "zoom:tab-a:0.50".to_owned(),
                "visible:tab-a:false".to_owned(),
            ]
        );

        // Identical inputs produce no engine calls.
        mock.shared.calls.lock().unwrap().clear();
        let changed = session
            .sync_surface("tab-a", Bounds::new(10.0, 20.0, 300.0, 200.0), 0.5, false)
            .unwrap();
        assert!(!changed);
        assert!(mock.calls().is_empty());

        // Clamping/out-of-range zoom is normalized.
        session
            .sync_surface("tab-a", Bounds::new(0.0, 0.0, 0.0, 0.0), 99.0, true)
            .unwrap();
        assert_eq!(
            mock.calls(),
            vec![
                "bounds:tab-a:0.0,0.0,1.0,1.0".to_owned(),
                "zoom:tab-a:5.00".to_owned(),
                "visible:tab-a:true".to_owned(),
            ]
        );

        assert!(session
            .sync_surface("missing", Bounds::new(0.0, 0.0, 1.0, 1.0), 1.0, true)
            .is_err());
    }

    #[test]
    fn create_replaces_existing_guest_and_failure_rolls_back() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", true)).unwrap();
        let second = session.create_guest(spec("tab-a", false)).unwrap();
        assert_eq!(second, 2);
        assert_eq!(
            mock.calls(),
            vec![
                "create:tab-a:C:/tmp/wv2/default:about:blank:640:true".to_owned(),
                "destroy:tab-a".to_owned(),
                "create:tab-a:C:/tmp/wv2/default:about:blank:640:false".to_owned(),
            ]
        );

        mock.shared.fail_create.store(true, Ordering::SeqCst);
        let error = session.create_guest(spec("tab-b", true)).unwrap_err();
        assert!(error.contains("mock create failure"));
        assert!(!session.has_guest("tab-b"));
        assert!(!mock.has_guest("tab-b"));
    }

    #[test]
    fn destroy_failure_keeps_guest_retryable() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", true)).unwrap();
        mock.fail_destroy(true);
        let error = session.destroy_guest("tab-a").unwrap_err();
        assert!(error.contains("mock destroy failure"));
        assert!(session.has_guest("tab-a"));
        assert!(mock.has_guest("tab-a"));
        assert_eq!(
            session.destroy_guest_if_generation("tab-a", 1).unwrap_err(),
            "mock destroy failure"
        );
        assert!(session.has_guest("tab-a"));

        mock.fail_destroy(false);
        assert_eq!(session.destroy_guest("tab-a"), Ok(true));
        assert!(!session.has_guest("tab-a"));
        assert!(!mock.has_guest("tab-a"));
        assert_eq!(session.destroy_guest("tab-a"), Ok(false));
    }

    #[test]
    fn destroy_guest_if_generation_ignores_replaced_guest() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", true)).unwrap();
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();
        assert_eq!(session.destroy_guest_if_generation("tab-a", 1), Ok(false));
        assert_eq!(mock.calls(), Vec::<String>::new());
        assert!(session.has_guest("tab-a"));
        assert_eq!(session.destroy_guest_if_generation("tab-a", 2), Ok(true));
        assert!(!session.has_guest("tab-a"));
    }

    #[test]
    fn hidden_capture_uses_visibility_lease_and_restores() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();

        let bytes = session.capture_png("tab-a", None).unwrap();
        assert_eq!(bytes, png_bytes());
        assert_eq!(
            mock.calls(),
            vec![
                "visible:tab-a:true".to_owned(),
                "capture:tab-a".to_owned(),
                "visible:tab-a:false".to_owned(),
            ]
        );
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(!snapshot.shown_visible);
    }

    #[test]
    fn visible_capture_does_not_toggle_visibility() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", true)).unwrap();
        mock.shared.calls.lock().unwrap().clear();
        let clip = CaptureClip::new(1.0, 2.0, 100.0, 50.0);
        session.capture_png("tab-a", Some(clip)).unwrap();
        assert_eq!(
            mock.calls(),
            vec!["capture:tab-a:clip:1,2,100,50".to_owned()]
        );
    }

    #[test]
    fn capture_failure_and_timeout_still_restore_visibility() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();

        mock.set_capture_result(Err(EngineCallError::timeout("cdp")));
        assert_eq!(
            session.capture_png("tab-a", None),
            Err(CaptureError::Timeout)
        );
        assert_eq!(
            mock.calls(),
            vec![
                "visible:tab-a:true".to_owned(),
                "capture:tab-a".to_owned(),
                "visible:tab-a:false".to_owned(),
            ]
        );
        assert!(!session.guest_snapshot("tab-a").unwrap().shown_visible);

        mock.shared.calls.lock().unwrap().clear();
        mock.set_capture_result(Err(EngineCallError::failed("cdp", "boom")));
        assert_eq!(
            session.capture_png("tab-a", None),
            Err(CaptureError::Failed("cdp: boom".to_owned()))
        );
        assert_eq!(
            mock.calls(),
            vec![
                "visible:tab-a:true".to_owned(),
                "capture:tab-a".to_owned(),
                "visible:tab-a:false".to_owned(),
            ]
        );
    }

    #[test]
    fn capture_validates_png_and_clip_and_missing_guest() {
        let mock = MockEngine::default();
        let session = session(&mock);
        assert_eq!(
            session.capture_png("tab-a", None),
            Err(CaptureError::NotFound)
        );
        session.create_guest(spec("tab-a", true)).unwrap();

        let bad = CaptureClip::new(0.0, 0.0, 0.0, 10.0);
        assert_eq!(
            session.capture_png("tab-a", Some(bad)),
            Err(CaptureError::InvalidClip)
        );

        mock.set_capture_result(Ok(vec![1, 2, 3]));
        assert!(matches!(
            session.capture_png("tab-a", None),
            Err(CaptureError::Failed(_))
        ));

        // A header-only truncated PNG is rejected by structural validation.
        let mut header_only = png_bytes();
        header_only.truncate(24);
        mock.set_capture_result(Ok(header_only));
        assert!(matches!(
            session.capture_png("tab-a", None),
            Err(CaptureError::Failed(_))
        ));

        mock.set_capture_result(Err(EngineCallError::not_found("gone")));
        assert_eq!(
            session.capture_png("tab-a", None),
            Err(CaptureError::NotFound)
        );
    }

    #[test]
    fn concurrent_capture_returns_busy() {
        let mock = MockEngine::default();
        mock.block_capture();
        let session = Arc::new(session(&mock));
        session.create_guest(spec("tab-a", true)).unwrap();

        let thread_session = Arc::clone(&session);
        let handle = std::thread::spawn(move || thread_session.capture_png("tab-a", None));
        mock.wait_capture_entered();
        assert_eq!(session.capture_png("tab-a", None), Err(CaptureError::Busy));
        mock.release_capture();
        assert!(handle.join().unwrap().is_ok());
        // Once released the capture slot is free again.
        assert!(session.capture_png("tab-a", None).is_ok());
    }

    #[test]
    fn capture_lease_defers_visibility_sync_until_done() {
        let mock = MockEngine::default();
        mock.block_capture();
        let session = Arc::new(session(&mock));
        session.create_guest(spec("tab-a", true)).unwrap();
        mock.shared.calls.lock().unwrap().clear();

        let thread_session = Arc::clone(&session);
        let handle = std::thread::spawn(move || thread_session.capture_png("tab-a", None));
        mock.wait_capture_entered();
        // Desired visibility changes to hidden mid-capture: applied after the lease ends.
        session
            .sync_surface("tab-a", Bounds::new(0.0, 0.0, 640.0, 480.0), 1.0, false)
            .unwrap();
        assert_eq!(mock.calls(), vec!["capture:tab-a".to_owned()]);
        mock.release_capture();
        handle.join().unwrap().unwrap();
        assert_eq!(
            mock.calls(),
            vec!["capture:tab-a".to_owned(), "visible:tab-a:false".to_owned()]
        );
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(!snapshot.shown_visible);
    }

    #[test]
    fn replacing_guest_mid_capture_returns_stale_without_touching_new_guest() {
        let mock = MockEngine::default();
        mock.block_capture();
        let session = Arc::new(session(&mock));
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();

        let thread_session = Arc::clone(&session);
        let handle = std::thread::spawn(move || thread_session.capture_png("tab-a", None));
        mock.wait_capture_entered();

        session.destroy_guest("tab-a").unwrap();
        let new_generation = session.create_guest(spec("tab-a", false)).unwrap();
        assert_eq!(new_generation, 2);
        mock.release_capture();
        assert_eq!(handle.join().unwrap(), Err(CaptureError::Stale));

        // Only the new guest's own create call follows; no stale set_visible hits it.
        let calls = mock.calls();
        let create_index = calls
            .iter()
            .position(|line| line.starts_with("create:tab-a"))
            .unwrap();
        assert!(calls[create_index..]
            .iter()
            .all(|line| line.starts_with("create:") || line.starts_with("destroy:")));
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert_eq!(snapshot.generation, 2);
        assert!(!snapshot.shown_visible);
    }

    #[test]
    fn cross_generation_capture_lease_does_not_defer_visibility_on_new_guest() {
        let mock = MockEngine::default();
        mock.block_capture();
        let session = Arc::new(session(&mock));
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();

        let thread_session = Arc::clone(&session);
        let handle = std::thread::spawn(move || thread_session.capture_png("tab-a", None));
        mock.wait_capture_entered();

        session.destroy_guest("tab-a").unwrap();
        session.create_guest(spec("tab-a", false)).unwrap();
        let changed = session
            .sync_surface("tab-a", default_bounds(), 1.0, true)
            .unwrap();
        assert!(changed);
        let calls = mock.calls();
        let last_create = calls
            .iter()
            .rposition(|line| line.starts_with("create:tab-a"))
            .unwrap();
        assert!(
            calls[last_create..]
                .iter()
                .any(|line| line == "visible:tab-a:true"),
            "new guest must receive visibility updates while a stale capture lease exists: {calls:?}"
        );

        mock.release_capture();
        assert_eq!(handle.join().unwrap(), Err(CaptureError::Stale));
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert_eq!(snapshot.generation, 2);
        assert!(snapshot.visible);
        assert!(snapshot.shown_visible);
    }

    #[test]
    fn sync_surface_retries_visibility_after_engine_failure() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", true)).unwrap();
        mock.shared.calls.lock().unwrap().clear();
        mock.push_visible_result(Err("hide failed".to_owned()));

        let error = session
            .sync_surface("tab-a", default_bounds(), 1.0, false)
            .unwrap_err();
        assert!(error.contains("hide failed"));
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(snapshot.shown_visible);

        // Same desired visibility must be retried because the engine call failed.
        let changed = session
            .sync_surface("tab-a", default_bounds(), 1.0, false)
            .unwrap();
        assert!(changed);
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(!snapshot.shown_visible);
        assert_eq!(
            mock.calls(),
            vec![
                "visible:tab-a:false".to_owned(),
                "visible:tab-a:false".to_owned(),
            ]
        );
    }

    #[test]
    fn capture_show_failure_does_not_claim_shown_visible() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();
        mock.push_visible_result(Err("show failed".to_owned()));

        assert_eq!(
            session.capture_png("tab-a", None),
            Err(CaptureError::Failed("show failed".to_owned()))
        );
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(!snapshot.shown_visible);
        assert_eq!(mock.calls(), vec!["visible:tab-a:true".to_owned()]);

        // Lease was released; a later capture succeeds.
        mock.shared.calls.lock().unwrap().clear();
        let bytes = session.capture_png("tab-a", None).unwrap();
        assert_eq!(bytes, png_bytes());
        assert_eq!(
            mock.calls(),
            vec![
                "visible:tab-a:true".to_owned(),
                "capture:tab-a".to_owned(),
                "visible:tab-a:false".to_owned(),
            ]
        );
    }

    #[test]
    fn capture_restore_failure_keeps_retryable_visibility_diff() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", false)).unwrap();
        mock.shared.calls.lock().unwrap().clear();
        mock.push_visible_result(Ok(()));
        mock.push_visible_result(Err("restore failed".to_owned()));

        assert_eq!(
            session.capture_png("tab-a", None),
            Err(CaptureError::Failed("restore failed".to_owned()))
        );
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(
            snapshot.shown_visible,
            "failed restore must not be committed"
        );

        // A later identical sync retries the hide that failed.
        let changed = session
            .sync_surface("tab-a", default_bounds(), 1.0, false)
            .unwrap();
        assert!(changed);
        let snapshot = session.guest_snapshot("tab-a").unwrap();
        assert!(!snapshot.visible);
        assert!(!snapshot.shown_visible);
        assert_eq!(
            mock.calls().last().map(String::as_str),
            Some("visible:tab-a:false")
        );
    }

    #[test]
    fn capture_for_generation_rejects_replaced_guest() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session.create_guest(spec("tab-a", true)).unwrap();
        session.create_guest(spec("tab-a", true)).unwrap();
        assert_eq!(
            session.capture_png_for_generation("tab-a", None, 1),
            Err(CaptureError::Stale)
        );
        mock.shared.calls.lock().unwrap().clear();
        assert!(session.capture_png_for_generation("tab-a", None, 2).is_ok());
        assert_eq!(mock.calls(), vec!["capture:tab-a".to_owned()]);
    }

    #[test]
    fn guest_state_queries_do_not_block_while_create_is_in_flight() {
        let mock = MockEngine::default();
        mock.block_create();
        let session = Arc::new(session(&mock));
        let thread_session = Arc::clone(&session);
        let handle = std::thread::spawn(move || thread_session.create_guest(spec("tab-a", true)));
        mock.wait_create_entered();

        let (tx, rx) = mpsc::channel();
        let query_session = Arc::clone(&session);
        let query_thread = std::thread::spawn(move || {
            let has = query_session.has_guest("tab-a");
            let _ = query_session.guest_snapshot("tab-a");
            let _ = tx.send(has);
        });
        let has = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("state queries must not wait for a blocking engine create");
        assert!(
            !has,
            "a guest must not be published before engine create succeeds"
        );
        mock.release_create();
        assert!(handle.join().unwrap().is_ok());
        query_thread.join().unwrap();
        assert!(session.has_guest("tab-a"));
    }

    #[test]
    fn op_lock_table_reclaims_locks_across_long_attach_destroy_cycles() {
        let mock = MockEngine::default();
        let session = session(&mock);
        for index in 0..200 {
            let key = format!("tab-{index}");
            session.create_guest(spec(&key, true)).unwrap();
            assert!(
                session.op_lock_table_len() <= 1,
                "op lock table must not grow during create cycle {index}: {}",
                session.op_lock_table_len()
            );
            session.destroy_guest(&key).unwrap();
            assert!(
                session.op_lock_table_len() <= 1,
                "op lock table must not grow during destroy cycle {index}: {}",
                session.op_lock_table_len()
            );
        }
        assert!(session.op_lock_table_len() <= 1);
    }

    #[test]
    fn op_lock_for_reuses_live_locks_and_prunes_dead_entries() {
        let session = session(&MockEngine::default());
        let first = session.op_lock_for("tab-a");
        let second = session.op_lock_for("tab-a");
        assert!(Arc::ptr_eq(&first, &second));
        let other = session.op_lock_for("tab-b");
        assert_eq!(session.op_lock_table_len(), 2);
        drop((first, second, other));
        let third = session.op_lock_for("tab-c");
        assert_eq!(session.op_lock_table_len(), 1);
        drop(third);
    }

    #[test]
    fn op_lock_for_is_mutually_exclusive_across_threads() {
        let session = Arc::new(session(&MockEngine::default()));
        let (locked_tx, locked_rx) = mpsc::channel::<usize>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = Arc::clone(&session);
        let thread_a = std::thread::spawn(move || {
            let lock = holder.op_lock_for("tab-shared");
            let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            locked_tx
                .send(Arc::as_ptr(&lock) as usize)
                .expect("report held lock");
            release_rx.recv().expect("wait for release");
            drop(guard);
            // Keep the Arc alive until after the guard is dropped, mirroring EngineSession
            // operations that hold `op` for the whole critical section.
            Arc::strong_count(&lock)
        });
        let held_ptr = locked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("thread A must acquire the lock");

        let (checked_tx, checked_rx) = mpsc::channel::<(bool, bool)>();
        let contender = Arc::clone(&session);
        let thread_b = std::thread::spawn(move || {
            let lock = contender.op_lock_for("tab-shared");
            let same_lock = Arc::as_ptr(&lock) as usize == held_ptr;
            // The per-key lock must already be held by thread A, so try_lock fails and a
            // blocking lock() waits until A releases it.
            let blocked_while_held = lock.try_lock().is_err();
            checked_tx
                .send((same_lock, blocked_while_held))
                .expect("report contender observations");
            let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(guard);
        });
        let (same_lock, blocked_while_held) = checked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("thread B must observe the shared lock");
        assert!(same_lock, "same key must share one op lock across threads");
        assert!(
            blocked_while_held,
            "held op lock must exclude other holders"
        );
        // Reclaiming dead weak entries must not have replaced the live lock; the table still
        // maps the shared key to the held Arc.
        assert_eq!(session.op_lock_table_len(), 1);

        release_tx.send(()).expect("release thread A");
        assert!(thread_a.join().expect("thread A joins") >= 1);
        thread_b.join().expect("thread B joins");

        // Both Arcs are gone: the weak entry is reclaimed on the next acquisition.
        let other = session.op_lock_for("tab-other");
        assert_eq!(session.op_lock_table_len(), 1);
        drop(other);
    }

    #[test]
    fn navigate_focus_and_cdp_require_existing_guest() {
        let mock = MockEngine::default();
        let session = session(&mock);
        assert!(session.navigate("missing", "https://example.com").is_err());
        assert!(session.focus("missing").is_err());
        assert_eq!(
            session.cdp_call(
                "missing",
                "Page.captureScreenshot",
                "{}",
                Duration::from_secs(1)
            ),
            Err(EngineCallError::not_found("guest missing"))
        );

        session.create_guest(spec("tab-a", true)).unwrap();
        session.navigate("tab-a", "https://example.com/").unwrap();
        session.focus("tab-a").unwrap();
        let response = session
            .cdp_call(
                "tab-a",
                "Page.captureScreenshot",
                "{\"format\":\"png\"}",
                Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(response, "{\"ok\":true}");
        assert_eq!(
            mock.calls(),
            vec![
                "create:tab-a:C:/tmp/wv2/default:about:blank:640:true".to_owned(),
                "navigate:tab-a:https://example.com/".to_owned(),
                "focus:tab-a".to_owned(),
                "cdp:tab-a:Page.captureScreenshot:{\"format\":\"png\"}".to_owned(),
            ]
        );
    }

    #[test]
    fn history_navigation_and_view_state_forward_and_require_guest() {
        let mock = MockEngine::default();
        let session = session(&mock);
        assert!(session.go_back("missing").is_err());
        assert!(session.go_forward("missing").is_err());
        assert!(session.reload("missing").is_err());
        assert!(session.stop("missing").is_err());
        assert!(session.view_state("missing").is_err());

        session.create_guest(spec("tab-a", true)).unwrap();
        session.go_back("tab-a").unwrap();
        session.go_forward("tab-a").unwrap();
        session.reload("tab-a").unwrap();
        session.stop("tab-a").unwrap();
        let calls = mock.calls();
        for expected in [
            "go_back:tab-a",
            "go_forward:tab-a",
            "reload:tab-a",
            "stop:tab-a",
        ] {
            assert!(
                calls.contains(&expected.to_owned()),
                "{expected}: {calls:?}"
            );
        }

        mock.fail_next_history_action();
        assert_eq!(
            session.reload("tab-a").unwrap_err(),
            "mock history action failure"
        );

        mock.set_view_state(Ok(EngineViewState {
            url: Some("https://example.test/page".to_owned()),
            title: Some("Example".to_owned()),
            can_go_back: true,
            can_go_forward: false,
            loading: true,
        }));
        let state = session.view_state("tab-a").unwrap();
        assert!(mock.calls().contains(&"view_state:tab-a".to_owned()));
        assert_eq!(state.url.as_deref(), Some("https://example.test/page"));
        assert_eq!(state.title.as_deref(), Some("Example"));
        assert!(state.can_go_back);
        assert!(!state.can_go_forward);
        assert!(state.loading);

        mock.set_view_state(Err("view state failure".to_owned()));
        assert_eq!(
            session.view_state("tab-a").unwrap_err(),
            "view state failure"
        );
    }

    #[test]
    fn context_kind_is_used_for_guest_spec_debug() {
        let mut s = spec("tab-a", true);
        s.data_directory = crate::context::context_data_directory(
            std::path::Path::new("C:/root"),
            ContextKind::Private,
            "tab-a",
        );
        let debug = format!("{s:?}");
        assert!(debug.contains("tab-a"));
        assert!(!debug.contains("url_policy"));
        assert!(s.data_directory.starts_with("C:/root/private"));
    }

    #[test]
    fn session_passthrough_resolves_downloads_permissions_and_clear_and_maps_errors() {
        let mock = MockEngine::default();
        let session = session(&mock);
        session
            .resolve_download(
                "tab-a",
                7,
                DownloadResolve::AllowToPath(std::path::PathBuf::from("C:/tmp/out.txt")),
            )
            .unwrap();
        session
            .resolve_download("tab-a", 7, DownloadResolve::Cancel)
            .unwrap();
        session.resolve_permission("tab-a", 3, true).unwrap();
        session.resolve_permission("tab-a", 4, false).unwrap();
        session.clear_browsing_data(DataClearKind::Cache).unwrap();
        session.clear_browsing_data(DataClearKind::All).unwrap();
        assert_eq!(
            mock.calls(),
            vec![
                "resolve_download:tab-a:7:allow:C:/tmp/out.txt".to_owned(),
                "resolve_download:tab-a:7:cancel".to_owned(),
                "resolve_permission:tab-a:3:true".to_owned(),
                "resolve_permission:tab-a:4:false".to_owned(),
                "clear_browsing_data:cache".to_owned(),
                "clear_browsing_data:all".to_owned(),
            ]
        );

        mock.fail_download_resolve(true);
        assert_eq!(
            session.resolve_download("tab-a", 8, DownloadResolve::Cancel),
            Err(EngineCallError::failed(
                "resolve_download",
                "mock download resolve failure"
            ))
        );
        mock.fail_permission_resolve(true);
        assert_eq!(
            session.resolve_permission("tab-a", 5, false),
            Err(EngineCallError::failed(
                "resolve_permission",
                "mock permission resolve failure"
            ))
        );
        mock.fail_clear_browsing_data(true);
        assert_eq!(
            session.clear_browsing_data(DataClearKind::All),
            Err(EngineCallError::failed(
                "clear_browsing_data",
                "mock clear browsing data failure"
            ))
        );
    }
}
