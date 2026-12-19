//! Cooperative cancellation token compatible with `witcode-remote`'s
//! `TransportContext.signal` (`Option<Arc<AtomicBool>>`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Lightweight cancellation token. Clones share the same cancellation state.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    id: u64,
    flag: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Stable identity used to make pending-connection cleanup race-safe.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Signal handle passed into `witcode_remote::TransportContext`.
    pub fn signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }
}
