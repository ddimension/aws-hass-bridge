//! Per-key debouncing: the last push wins, a key is due `delay` after its last push.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

pub struct Debouncer<K> {
    delay: Duration,
    due: HashMap<K, Instant>,
}

impl<K: Hash + Eq + Clone> Debouncer<K> {
    pub fn new(delay: Duration) -> Self {
        Debouncer {
            delay,
            due: HashMap::new(),
        }
    }

    pub fn push(&mut self, key: K, now: Instant) {
        self.due.insert(key, now + self.delay);
    }

    /// Removes and returns all keys that are due at `now`.
    pub fn take_due(&mut self, now: Instant) -> Vec<K> {
        let keys: Vec<K> = self
            .due
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &keys {
            self.due.remove(k);
        }
        keys
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.due.values().min().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_push_wins() {
        let t0 = Instant::now();
        let mut d = Debouncer::new(Duration::from_millis(500));
        assert_eq!(d.next_deadline(), None);
        d.push("a", t0);
        d.push("b", t0 + Duration::from_millis(300));
        d.push("a", t0 + Duration::from_millis(400));
        assert_eq!(d.next_deadline(), Some(t0 + Duration::from_millis(800)));
        assert!(d.take_due(t0 + Duration::from_millis(500)).is_empty());
        assert_eq!(d.take_due(t0 + Duration::from_millis(800)), vec!["b"]);
        assert_eq!(d.take_due(t0 + Duration::from_millis(900)), vec!["a"]);
        assert_eq!(d.next_deadline(), None);
    }
}
