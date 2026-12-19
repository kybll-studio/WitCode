//! Declaration publish ordering (V13) and push-failure retry (V14):
//!
//! * every declaration snapshot is built and pushed while the runtime's publish lock is held,
//!   so a concurrent `revoke` can never lose to an older in-flight snapshot;
//! * a failed `set_declarations` push marks the declarations dirty, is retried by the next
//!   publish entry or via `retry_publish_declarations`, and the final host snapshot always
//!   reflects the latest state (empty `grantedGrants` after revocation).

mod common;

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use serde_json::Value as Json;
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionOptions, ExtensionRuntime, PluginStore,
};
use witcode_storage::paths::WitcodePaths;

const PLUGIN_ID: &str = "demo-ext@inline";
const DECLARED_GRANTS: [&str; 3] = ["sessions.read", "sessions.write", "notifications"];

struct BlockPlan {
    entered: Sender<()>,
    release: Receiver<()>,
}

struct BackendInner {
    declarations: Vec<Json>,
    attempts: usize,
    fail_next: usize,
    block_next: Option<BlockPlan>,
}

/// Backend whose `set_declarations` can be made to fail a number of times or to block inside a
/// chosen call (after the runtime released its state lock and before the snapshot is recorded),
/// reproducing a slow in-flight delivery racing with a newer publish.
struct ControlledBackend {
    inner: Mutex<BackendInner>,
}

impl ControlledBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(BackendInner {
                declarations: Vec::new(),
                attempts: 0,
                fail_next: 0,
                block_next: None,
            }),
        })
    }

    fn arm_failure(&self, count: usize) {
        self.inner.lock().unwrap().fail_next = count;
    }

    fn arm_block(&self, entered: Sender<()>, release: Receiver<()>) {
        self.inner.lock().unwrap().block_next = Some(BlockPlan { entered, release });
    }

    fn recorded(&self) -> Vec<Json> {
        self.inner.lock().unwrap().declarations.clone()
    }

    fn recorded_len(&self) -> usize {
        self.inner.lock().unwrap().declarations.len()
    }

    fn attempts(&self) -> usize {
        self.inner.lock().unwrap().attempts
    }
}

impl ExtensionHostBackend for ControlledBackend {
    fn set_declarations(&self, declarations: &Json) -> Result<(), ExtensionHostError> {
        let plan = {
            let mut inner = self.inner.lock().unwrap();
            inner.attempts += 1;
            if inner.fail_next > 0 {
                inner.fail_next -= 1;
                return Err(ExtensionHostError::with_code(
                    "host-unavailable",
                    "simulated transient host disconnect",
                ));
            }
            inner.block_next.take()
        };
        if let Some(plan) = plan {
            let _ = plan.entered.send(());
            let _ = plan.release.recv_timeout(Duration::from_secs(10));
        }
        self.inner
            .lock()
            .unwrap()
            .declarations
            .push(declarations.clone());
        Ok(())
    }
}

fn runtime_options(
    paths: &WitcodePaths,
    workspace: &std::path::Path,
    backend: Arc<ControlledBackend>,
    store: Arc<PluginStore>,
) -> ExtensionOptions {
    ExtensionOptions {
        paths: paths.clone(),
        backend: Some(backend as Arc<dyn ExtensionHostBackend>),
        sandbox: None,
        mention_tools: None,
        inventory_workspace_path: Some(workspace.to_path_buf()),
        plugin_store: Some(store),
    }
}

fn setup(
    prefix: &str,
) -> (
    TempDir,
    WitcodePaths,
    Arc<ControlledBackend>,
    Arc<ExtensionRuntime>,
) {
    let temp = TempDir::new(prefix);
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);
    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = ControlledBackend::new();
    let runtime = ExtensionRuntime::new(runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        store,
    ));
    (temp, paths, backend, runtime)
}

fn granted_grants(declarations: &Json, plugin_id: &str) -> Vec<String> {
    declarations["plugins"]
        .as_array()
        .expect("plugins array")
        .iter()
        .find(|plugin| plugin["pluginId"] == plugin_id)
        .map(|plugin| {
            plugin["grantedGrants"]
                .as_array()
                .expect("grantedGrants array")
                .iter()
                .map(|grant| grant.as_str().expect("grant string").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// `sessions.read` is covered by the higher `sessions.write` tier, so the declared (and
/// therefore grantable) set normalized by the manifest is these two entries.
fn expected_granted_grants() -> Vec<String> {
    vec!["sessions.write".to_owned(), "notifications".to_owned()]
}

fn grant_all(runtime: &ExtensionRuntime) {
    let grants: Vec<String> = DECLARED_GRANTS
        .iter()
        .map(|grant| (*grant).to_owned())
        .collect();
    runtime
        .grant(PLUGIN_ID, &grants)
        .expect("grant declared tiers");
}

#[test]
fn in_flight_static_refresh_cannot_overwrite_concurrent_revoke() {
    let (_temp, _paths, backend, runtime) = setup("decl-publish-order-refresh");
    grant_all(&runtime);
    let granted_snapshot = backend.recorded().pop().expect("grant declarations pushed");
    assert_eq!(
        granted_grants(&granted_snapshot, PLUGIN_ID),
        expected_granted_grants()
    );

    // Block the next `set_declarations` (the refresh's snapshot was already built with the
    // grant still present) so a concurrent revoke tries to publish while it is in flight.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    backend.arm_block(entered_tx, release_rx);

    let runtime_refresh = Arc::clone(&runtime);
    let refresh = std::thread::spawn(move || runtime_refresh.refresh_for_plugins());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("refresh reached set_declarations");

    let recorded_before_revoke = backend.recorded_len();
    let attempts_before_revoke = backend.attempts();

    let runtime_revoke = Arc::clone(&runtime);
    let (revoke_done_tx, revoke_done_rx) = mpsc::channel();
    let revoke = std::thread::spawn(move || {
        let outcome = runtime_revoke.revoke(PLUGIN_ID);
        let _ = revoke_done_tx.send(outcome.is_ok());
        outcome
    });

    // The revoke must wait for the in-flight publish (publish lock) instead of pushing an empty
    // snapshot concurrently and letting the older refresh snapshot land last.
    assert!(
        revoke_done_rx
            .recv_timeout(Duration::from_millis(250))
            .is_err(),
        "revoke must not complete while an older declaration push is still in flight"
    );
    assert_eq!(backend.recorded_len(), recorded_before_revoke);
    assert_eq!(backend.attempts(), attempts_before_revoke);

    release_tx.send(()).expect("release blocked push");
    refresh.join().expect("refresh thread");
    revoke
        .join()
        .expect("revoke thread")
        .expect("revoke succeeds");

    // Both pushes happened in lock order: the delayed (stale) refresh snapshot first, then the
    // revoke snapshot rebuilt from the latest state with cleared `grantedGrants`.
    let recorded = backend.recorded();
    assert_eq!(recorded.len(), recorded_before_revoke + 2);
    assert_eq!(recorded[recorded.len() - 2], granted_snapshot);
    assert!(granted_grants(&recorded[recorded.len() - 1], PLUGIN_ID).is_empty());
    assert!(!runtime.declarations_dirty());
}

#[test]
fn in_flight_grant_push_cannot_restore_revoked_grants() {
    let (_temp, _paths, backend, runtime) = setup("decl-publish-order-grant");

    // Start the grant from an ungranted state and block its push; the revoke races it.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    backend.arm_block(entered_tx, release_rx);

    let runtime_grant = Arc::clone(&runtime);
    let grant = std::thread::spawn(move || {
        let grants: Vec<String> = DECLARED_GRANTS
            .iter()
            .map(|grant| (*grant).to_owned())
            .collect();
        runtime_grant.grant(PLUGIN_ID, &grants)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("grant reached set_declarations");

    let recorded_before_revoke = backend.recorded_len();
    let runtime_revoke = Arc::clone(&runtime);
    let (revoke_done_tx, revoke_done_rx) = mpsc::channel();
    let revoke = std::thread::spawn(move || {
        let outcome = runtime_revoke.revoke(PLUGIN_ID);
        let _ = revoke_done_tx.send(outcome.is_ok());
        outcome
    });
    assert!(
        revoke_done_rx
            .recv_timeout(Duration::from_millis(250))
            .is_err(),
        "revoke must wait for the in-flight grant push"
    );
    assert_eq!(backend.recorded_len(), recorded_before_revoke);

    release_tx.send(()).expect("release blocked push");
    grant.join().expect("grant thread").expect("grant succeeds");
    revoke
        .join()
        .expect("revoke thread")
        .expect("revoke succeeds");

    let recorded = backend.recorded();
    assert_eq!(backend.attempts(), recorded_before_revoke + 2);
    // The delayed grant snapshot was delivered first; the revoke push rebuilt from the latest
    // state and therefore carries `grantedGrants: []` even though it finished last.
    assert_eq!(
        granted_grants(&recorded[recorded_before_revoke], PLUGIN_ID),
        expected_granted_grants()
    );
    assert!(granted_grants(recorded.last().unwrap(), PLUGIN_ID).is_empty());
    assert!(!runtime.declarations_dirty());
}

#[test]
fn failed_revoke_push_is_dirty_and_retry_delivers_empty_declarations() {
    let (_temp, _paths, backend, runtime) = setup("decl-publish-retry");
    grant_all(&runtime);
    let recorded_after_grant = backend.recorded_len();
    assert!(!runtime.declarations_dirty());

    backend.arm_failure(1);
    runtime.revoke(PLUGIN_ID).expect("revoke persists locally");
    assert!(runtime.declarations_dirty());
    assert_eq!(backend.recorded_len(), recorded_after_grant);

    runtime
        .retry_publish_declarations()
        .expect("retry succeeds after host recovers");
    assert!(!runtime.declarations_dirty());
    let recorded = backend.recorded();
    assert_eq!(recorded.len(), recorded_after_grant + 1);
    assert!(granted_grants(recorded.last().unwrap(), PLUGIN_ID).is_empty());
}

#[test]
fn retry_keeps_dirty_when_push_fails_again_and_recovers_on_next_entry() {
    let (_temp, _paths, backend, runtime) = setup("decl-publish-retry-fail");
    grant_all(&runtime);
    let recorded_after_grant = backend.recorded_len();

    // Fail both the revoke push and the first explicit retry.
    backend.arm_failure(2);
    runtime.revoke(PLUGIN_ID).expect("revoke persists locally");
    assert!(runtime.declarations_dirty());
    let error = runtime
        .retry_publish_declarations()
        .expect_err("retry surfaces the host error");
    assert_eq!(error.code, "host-unavailable");
    assert!(runtime.declarations_dirty());
    assert_eq!(backend.recorded_len(), recorded_after_grant);

    // Any later publish entry retries the latest snapshot: a static refresh re-pushes `[]`.
    runtime.refresh_for_plugins();
    assert!(!runtime.declarations_dirty());
    let recorded = backend.recorded();
    assert_eq!(recorded.len(), recorded_after_grant + 1);
    assert!(granted_grants(recorded.last().unwrap(), PLUGIN_ID).is_empty());
}

#[test]
fn failed_grant_push_recovers_on_next_grant_and_refresh() {
    let (_temp, _paths, backend, runtime) = setup("decl-publish-grant-recovery");
    let recorded_after_initial = backend.recorded_len();
    assert_eq!(recorded_after_initial, 1);

    backend.arm_failure(1);
    grant_all(&runtime);
    assert!(runtime.declarations_dirty());
    assert_eq!(backend.recorded_len(), recorded_after_initial);
    assert!(!runtime.grants_snapshot().is_null());

    // Explicit retry pushes the granted snapshot.
    runtime.retry_publish_declarations().expect("retry grants");
    assert!(!runtime.declarations_dirty());
    assert_eq!(backend.recorded_len(), recorded_after_initial + 1);
    let recorded = backend.recorded();
    assert_eq!(
        granted_grants(recorded.last().unwrap(), PLUGIN_ID),
        expected_granted_grants()
    );

    // A failing revoke followed by a fresh grant re-publishes the latest state automatically.
    backend.arm_failure(1);
    runtime.revoke(PLUGIN_ID).expect("revoke");
    assert!(runtime.declarations_dirty());
    assert_eq!(
        granted_grants(backend.recorded().last().unwrap(), PLUGIN_ID),
        expected_granted_grants()
    );
    grant_all(&runtime);
    assert!(!runtime.declarations_dirty());
    assert_eq!(backend.recorded_len(), recorded_after_initial + 2);
    assert_eq!(
        granted_grants(backend.recorded().last().unwrap(), PLUGIN_ID),
        expected_granted_grants()
    );
}

#[test]
fn initial_refresh_failure_is_dirty_until_retry_succeeds() {
    let temp = TempDir::new("decl-publish-initial-fail");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);
    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = ControlledBackend::new();
    backend.arm_failure(1);

    let runtime = ExtensionRuntime::new(runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        store,
    ));
    assert!(runtime.declarations_dirty());
    assert!(backend.recorded().is_empty());

    // A failed refresh also keeps the dirty flag set (and still emits its static table).
    backend.arm_failure(1);
    runtime.refresh_for_plugins();
    assert!(runtime.declarations_dirty());
    assert!(backend.recorded().is_empty());

    runtime
        .retry_publish_declarations()
        .expect("retry pushes the initial declaration");
    assert!(!runtime.declarations_dirty());
    let recorded = backend.recorded();
    assert_eq!(recorded.len(), 1);
    let plugins = recorded[0]["plugins"].as_array().expect("plugins array");
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0]["pluginId"], PLUGIN_ID);
    assert!(plugins[0]["grantedGrants"]
        .as_array()
        .expect("grantedGrants array")
        .is_empty());
}
