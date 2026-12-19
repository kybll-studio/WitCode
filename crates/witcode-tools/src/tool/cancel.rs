//! Lightweight cancellation token shared by the executor, tools and broker.

use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct CancelToken {
    sender: Arc<watch::Sender<bool>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self {
            sender: Arc::new(sender),
        }
    }

    pub fn cancel(&self) {
        // `send` does not update the value when there are no receivers yet;
        // `send_replace` always records the cancellation state.
        self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut receiver = self.sender.subscribe();
        loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

/// A child cancellation token that is cancelled when either parent cancels.
/// Callers must keep the returned unlink guard if they want to detach.
pub struct LinkedCancel {
    token: CancelToken,
    task: tokio::task::JoinHandle<()>,
}

impl LinkedCancel {
    pub fn link(parent: Option<&CancelToken>) -> Self {
        let token = CancelToken::new();
        let Some(parent) = parent.cloned() else {
            return Self {
                token,
                task: tokio::spawn(async {}),
            };
        };
        let child = token.clone();
        let task = tokio::spawn(async move {
            parent.cancelled().await;
            child.cancel();
        });
        Self { token, task }
    }

    pub fn token(&self) -> CancelToken {
        self.token.clone()
    }
}

impl Drop for LinkedCancel {
    fn drop(&mut self) {
        self.task.abort();
        // The child token is owned by this link and only used by the linked
        // operation; cancelling it on drop wakes any detached waiter (for
        // example a permission broker task) so pending state can be cleaned up
        // when the caller drops its future mid-flight.
        self.token.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn cancellation_wakes_waiters() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        let clone = token.clone();
        let waiter = tokio::spawn(async move { clone.cancelled().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        token.cancel();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn linked_cancel_propagates_parent() {
        let parent = CancelToken::new();
        let linked = LinkedCancel::link(Some(&parent));
        let child = linked.token();
        parent.cancel();
        tokio::time::timeout(Duration::from_secs(1), child.cancelled())
            .await
            .unwrap();
        assert!(child.is_cancelled());
    }
}
