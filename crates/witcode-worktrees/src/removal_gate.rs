//! Removal leases and the session-operation gate for managed worktrees.
//!
//! Mirrors `packages/services/src/managed-worktree-tasks/removal-gate.ts`
//! (`docs/git/worktree.md` §8.3). The gate is shared by the worktree service,
//! the agent service (session commands / cold resume) and the terminal service
//! (new terminals); callers inject one [`WorktreeRemovalGate`] into all of them.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;
use witcode_rpc::Error;

use crate::layout::is_path_inside;

pub use crate::types::WORKTREE_REMOVING_ERROR;

struct Lease {
    checking: bool,
    released_session_ids: HashSet<String>,
}

struct GateInner {
    leases: Mutex<HashMap<String, Lease>>,
    active: Mutex<HashMap<u64, String>>,
    active_tx: watch::Sender<Vec<u64>>,
    next_op: AtomicU64,
}

/// Lease state keyed by worktree root. `checking` is true during removal checks;
/// after a check passes the lease is relaxed to reject only cwd-inside paths and
/// session IDs released by the CLI.
pub struct WorktreeRemovalGate {
    inner: Arc<GateInner>,
}

impl Default for WorktreeRemovalGate {
    fn default() -> Self {
        Self::new()
    }
}

impl WorktreeRemovalGate {
    pub fn new() -> Self {
        let (active_tx, _receiver) = watch::channel(Vec::new());
        Self {
            inner: Arc::new(GateInner {
                leases: Mutex::new(HashMap::new()),
                active: Mutex::new(HashMap::new()),
                active_tx,
                next_op: AtomicU64::new(1),
            }),
        }
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    fn leases_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Lease>> {
        self.inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn active_lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, String>> {
        self.inner
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Acquires the removal lease synchronously. Returns false when the worktree
    /// root is already inside another removal lease.
    pub fn acquire(&self, worktree_root: &str) -> bool {
        let mut leases = self.leases_lock();
        let root_path = Path::new(worktree_root);
        if leases
            .keys()
            .any(|root| is_path_inside(Path::new(root), root_path))
        {
            return false;
        }
        leases.insert(
            worktree_root.to_owned(),
            Lease {
                checking: true,
                released_session_ids: HashSet::new(),
            },
        );
        true
    }

    /// Checks completed and background removal started: keep rejecting cwd
    /// inside the worktree and the session IDs released by the CLI during step 7.
    pub fn relax(&self, worktree_root: &str, released_session_ids: &[String]) {
        let mut leases = self.leases_lock();
        if leases.contains_key(worktree_root) {
            leases.insert(
                worktree_root.to_owned(),
                Lease {
                    checking: false,
                    released_session_ids: released_session_ids.iter().cloned().collect(),
                },
            );
        }
    }

    pub fn release(&self, worktree_root: &str) {
        self.leases_lock().remove(worktree_root);
    }

    /// Whether `path` lies inside any worktree with an active removal lease.
    pub fn is_removing(&self, path: &str) -> bool {
        let path = Path::new(path);
        self.leases_lock()
            .keys()
            .any(|root| is_path_inside(Path::new(root), path))
    }

    fn is_checking(&self) -> bool {
        self.leases_lock().values().any(|lease| lease.checking)
    }

    fn was_released(&self, session_id: &str) -> bool {
        self.leases_lock()
            .values()
            .any(|lease| lease.released_session_ids.contains(session_id))
    }

    /// Wraps one session operation: register it as in flight, reject when its cwd
    /// is inside a removing worktree (or unknown during a check), then run it.
    pub async fn run_session_operation<T, CwdFut, OpFut>(
        &self,
        session_id: &str,
        resolve_cwd: impl FnOnce() -> CwdFut,
        operation: impl FnOnce() -> OpFut,
    ) -> Result<T, Error>
    where
        CwdFut: Future<Output = Result<Option<String>, Error>>,
        OpFut: Future<Output = Result<T, Error>>,
    {
        let op_id = self.inner.next_op.fetch_add(1, Ordering::SeqCst);
        {
            let mut active = self.active_lock();
            active.insert(op_id, session_id.to_owned());
            self.inner
                .active_tx
                .send_replace(active.keys().copied().collect());
        }
        let guard = ActiveOperationGuard {
            inner: Arc::clone(&self.inner),
            op_id,
        };
        let has_leases = !self.leases_lock().is_empty();
        if has_leases {
            let cwd = resolve_cwd().await?;
            let reject = self.was_released(session_id)
                || match cwd {
                    Some(cwd) => self.is_removing(&cwd),
                    None => self.is_checking(),
                };
            if reject {
                return Err(Error::new(WORKTREE_REMOVING_ERROR));
            }
        }
        let result = operation().await;
        drop(guard);
        result
    }

    /// Waits for all session operations registered before this call to finish
    /// (success or failure). New operations are not awaited.
    pub async fn settle(&self) {
        let snapshot: Vec<u64> = self.active_lock().keys().copied().collect();
        if snapshot.is_empty() {
            return;
        }
        let mut receiver = self.inner.active_tx.subscribe();
        loop {
            let all_done = {
                let current = receiver.borrow_and_update();
                snapshot.iter().all(|id| !current.contains(id))
            };
            if all_done {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    /// Number of currently registered session operations (diagnostics / tests).
    pub fn active_operation_count(&self) -> usize {
        self.active_lock().len()
    }
}

struct ActiveOperationGuard {
    inner: Arc<GateInner>,
    op_id: u64,
}

impl Drop for ActiveOperationGuard {
    fn drop(&mut self) {
        let mut active = self
            .inner
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if active.remove(&self.op_id).is_some() {
            self.inner
                .active_tx
                .send_replace(active.keys().copied().collect());
        }
    }
}
