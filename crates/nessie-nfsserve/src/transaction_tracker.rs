use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A request: its number, and the client that chose it.
type Transaction = Arc<(u32, String)>;

/// `TransactionTracker` tracks the state of transactions to detect retransmissions.
pub struct TransactionTracker {
    retention_period: Duration,
    transactions: Mutex<Transactions>,
}

#[derive(Default)]
struct Transactions {
    /// All that are in progress or were completed within the retention period.
    known: HashSet<Transaction>,
    /// The completed ones, oldest first. Every request drops what is too old
    /// from the front, so its cost does not grow with the number that came
    /// before it.
    completed: VecDeque<(Instant, Transaction)>,
}

impl TransactionTracker {
    pub fn new(retention_period: Duration) -> Self {
        Self {
            retention_period,
            transactions: Mutex::default(),
        }
    }

    /// Checks if the transaction is a retransmission.
    /// If it's a new transaction, it is remembered as in progress.
    ///
    /// Returns `true` if the transaction is a retransmission, `false` otherwise.
    pub fn is_retransmission(&self, xid: u32, client_addr: &str) -> bool {
        self.is_retransmission_at(xid, client_addr, Instant::now())
    }

    fn is_retransmission_at(&self, xid: u32, client_addr: &str, now: Instant) -> bool {
        let mut transactions = self
            .transactions
            .lock()
            .expect("unable to unlock transactions mutex");
        let Transactions { known, completed } = &mut *transactions;
        let old = |at: &Instant| now.saturating_duration_since(*at) > self.retention_period;
        while let Some((_, key)) = completed.pop_front_if(|(at, _)| old(at)) {
            known.remove(&key);
        }
        !known.insert(Arc::new((xid, client_addr.to_string())))
    }

    /// Marks the transaction as processed.
    pub fn mark_processed(&self, xid: u32, client_addr: &str) {
        self.mark_processed_at(xid, client_addr, Instant::now());
    }

    fn mark_processed_at(&self, xid: u32, client_addr: &str, now: Instant) {
        let mut transactions = self
            .transactions
            .lock()
            .expect("unable to unlock transactions mutex");
        let Transactions { known, completed } = &mut *transactions;
        if let Some(key) = known.get(&(xid, client_addr.to_string())) {
            completed.push_back((now, key.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_request_is_remembered_until_it_is_old() {
        let tracker = TransactionTracker::new(MINUTE);
        let start = Instant::now();
        assert!(!tracker.is_retransmission_at(1, "a", start));
        assert!(
            !tracker.is_retransmission_at(1, "b", start),
            "another client"
        );
        // Still in progress, however long it takes.
        assert!(tracker.is_retransmission_at(1, "a", start + 9 * MINUTE));
        tracker.mark_processed_at(1, "a", start + 9 * MINUTE);
        assert!(tracker.is_retransmission_at(1, "a", start + 10 * MINUTE));
        let later = start + 10 * MINUTE + Duration::from_secs(1);
        assert!(!tracker.is_retransmission_at(1, "a", later), "forgotten");
        assert!(tracker.is_retransmission_at(1, "b", later), "not completed");
    }

    /// Regression: each request looked at every other one of the last minute, so
    /// a listing of 62,000 files with their details took three minutes of CPU.
    /// This test took the old code about two minutes.
    #[test]
    fn a_request_does_not_cost_more_after_many_others() {
        let tracker = TransactionTracker::new(MINUTE);
        let now = Instant::now();
        for xid in 0..300_000 {
            assert!(!tracker.is_retransmission_at(xid, "client", now));
            tracker.mark_processed_at(xid, "client", now);
        }
        assert!(tracker.is_retransmission_at(7, "client", now));
        let later = now + 2 * MINUTE;
        assert!(!tracker.is_retransmission_at(7, "client", later));
        let left = tracker.transactions.lock().expect("no panic");
        assert_eq!((left.known.len(), left.completed.len()), (1, 0));
    }
}
