//! Cooperative cancellation token used by request APIs.

use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

#[derive(Debug)]
struct CancelInner {
    tx: watch::Sender<Option<Option<String>>>,
}

/// Create a new cancellation token in the non-cancelled state.
impl CancelToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(None);
        Self {
            inner: Arc::new(CancelInner { tx }),
        }
    }

    /// Request cancellation with an optional reason sent in `notifications/cancelled`.
    pub fn cancel(&self, reason: Option<String>) {
        self.inner.tx.send_replace(Some(reason));
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.tx.borrow().is_some()
    }

    pub fn reason(&self) -> Option<String> {
        self.inner
            .tx
            .borrow()
            .as_ref()
            .and_then(|reason| reason.clone())
    }

    /// Resolve when cancelled (immediately if already cancelled).
    pub async fn cancelled(&self) {
        let mut receiver = self.inner.tx.subscribe();
        let _ = receiver.wait_for(Option::is_some).await;
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_resolves_waiters_and_keeps_reason() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        let waiter = {
            let token = token.clone();
            tokio::spawn(async move { token.cancelled().await })
        };
        token.cancel(Some("user stop".to_string()));
        waiter.await.unwrap();
        assert!(token.is_cancelled());
        assert_eq!(token.reason().as_deref(), Some("user stop"));
        token.cancelled().await;
    }
}
