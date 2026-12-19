//! Generation- and deadline-tracked pending requests.
//!
//! Used by the Windows adapter to tie each in-process CDP call to the guest generation and
//! deadline that issued it. A completion that arrives after the deadline, after a newer guest
//! generation replaced the target, or after the caller timed out is discarded instead of being
//! delivered to the wrong request.

use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeOutcome {
    /// The completion arrived in time for the matching generation.
    Delivered(u64),
    /// The entry existed but was stale (wrong generation or past its deadline).
    Expired,
    /// The entry was already removed (timed out / expired / unknown id).
    Unknown,
}

#[derive(Debug)]
struct PendingEntry {
    generation: u64,
    /// `None` means the requested timeout overflowed `Instant` and is treated as never expiring.
    deadline: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct PendingRequests {
    next_id: u64,
    entries: HashMap<u64, PendingEntry>,
}

impl PendingRequests {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, generation: u64, now: Instant, timeout: Duration) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.entries.insert(
            id,
            PendingEntry {
                generation,
                deadline: now.checked_add(timeout),
            },
        );
        id
    }

    /// Completes a pending entry. Returns [`TakeOutcome::Delivered`] only when the entry exists,
    /// its generation matches and `now` is still before the deadline.
    pub fn take(&mut self, id: u64, generation: u64, now: Instant) -> TakeOutcome {
        let Some(entry) = self.entries.remove(&id) else {
            return TakeOutcome::Unknown;
        };
        let expired = entry.deadline.is_some_and(|deadline| now >= deadline);
        if entry.generation != generation || expired {
            return TakeOutcome::Expired;
        }
        TakeOutcome::Delivered(generation)
    }

    /// Removes every entry whose deadline has passed and returns their ids.
    pub fn expire(&mut self, now: Instant) -> Vec<u64> {
        let mut expired: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.deadline.is_some_and(|deadline| now >= deadline))
            .map(|(id, _)| *id)
            .collect();
        expired.sort_unstable();
        for id in &expired {
            self.entries.remove(id);
        }
        expired
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivers_matching_generation_before_deadline() {
        let mut pending = PendingRequests::new();
        let start = Instant::now();
        let id = pending.register(3, start, Duration::from_millis(100));
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.take(id, 3, start + Duration::from_millis(50)),
            TakeOutcome::Delivered(3)
        );
        assert!(pending.is_empty());
        assert_eq!(
            pending.take(id, 3, start),
            TakeOutcome::Unknown,
            "a completion can only be consumed once"
        );
    }

    #[test]
    fn rejects_wrong_generation_and_late_completion() {
        let mut pending = PendingRequests::new();
        let start = Instant::now();
        let id = pending.register(1, start, Duration::from_millis(100));
        assert_eq!(
            pending.take(id, 2, start + Duration::from_millis(10)),
            TakeOutcome::Expired
        );
        let id2 = pending.register(1, start, Duration::from_millis(100));
        assert_eq!(
            pending.take(id2, 1, start + Duration::from_millis(100)),
            TakeOutcome::Expired,
            "deadline is exclusive"
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn register_does_not_panic_on_overflowing_timeout() {
        let mut pending = PendingRequests::new();
        let start = Instant::now();
        let id = pending.register(1, start, Duration::MAX);
        assert_eq!(pending.len(), 1);
        assert!(pending.expire(start).is_empty());
        assert_eq!(pending.take(id, 1, start), TakeOutcome::Delivered(1));
    }

    #[test]
    fn expire_removes_only_overdue_entries_in_id_order() {
        let mut pending = PendingRequests::new();
        let start = Instant::now();
        let a = pending.register(1, start, Duration::from_millis(10));
        let b = pending.register(1, start, Duration::from_millis(50));
        let c = pending.register(1, start, Duration::from_millis(100));
        assert_eq!(
            pending.expire(start + Duration::from_millis(60)),
            vec![a, b]
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.take(c, 1, start + Duration::from_millis(70)),
            TakeOutcome::Delivered(1)
        );
        assert!(pending.expire(start + Duration::from_secs(1)).is_empty());
    }
}
