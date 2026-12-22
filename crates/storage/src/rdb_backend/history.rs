//! Bounded write-through watch replay cache for [`super::RdbStorage`].
//!
//! Keeps the most recent [`HISTORY_CAP`] committed [`WatchEvent`]s in memory
//! so hot `watch(prefix, Some(rev))` reconnects serve directly from RAM in
//! `O(log H + K)` without holding the global write lock across a RocksDB
//! blocking-pool scan + JSON decode.
//!
//! Explicitly separates the in-memory ring floor (`covered_from`) from the
//! durable compaction `watermark`: a start revision with
//! `watermark < n < covered_from` returns `None` so the caller transparently
//! falls back to RocksDB `log/` disk scan instead of falsely reporting
//! [`crate::StorageError::Compacted`].

use std::collections::VecDeque;

use crate::backend::event_in_prefix;
use crate::entry::{Revision, WatchEvent};

/// Maximum number of recent events retained in RAM for zero-I/O watch replay.
pub(super) const HISTORY_CAP: usize = 4096;

/// Bounded in-memory tail of the durable `log/` event stream.
pub(super) struct ReplayCache {
    events: VecDeque<(Revision, WatchEvent)>,
    /// Lowest revision `> watermark` for which this cache holds every event
    /// without gaps. `None` only before any revision floor is established.
    covered_from: Option<Revision>,
    capacity: usize,
}

impl ReplayCache {
    /// Construct a replay cache pre-seeded with the durable tail starting at
    /// `covered_from` (inclusive, always `>= watermark + 1`).
    pub(super) fn from_tail(
        covered_from: Revision,
        mut events: Vec<WatchEvent>,
        capacity: usize,
    ) -> Self {
        let mut floor = covered_from;
        if capacity == 0 {
            if let Some(last) = events.last() {
                floor = floor.max(last.revision() + 1);
            }
            return Self {
                events: VecDeque::new(),
                covered_from: Some(floor),
                capacity,
            };
        }
        if events.len() > capacity {
            let drop_n = events.len() - capacity;
            if let Some(last_dropped) = events.get(drop_n - 1) {
                floor = floor.max(last_dropped.revision() + 1);
            }
            events.drain(..drop_n);
        }
        let deque: VecDeque<(Revision, WatchEvent)> =
            events.into_iter().map(|ev| (ev.revision(), ev)).collect();
        Self {
            events: deque,
            covered_from: Some(floor),
            capacity,
        }
    }

    /// Record one newly committed event at `rev` (strictly monotonic).
    pub(super) fn push(&mut self, rev: Revision, ev: WatchEvent) {
        if self.capacity == 0 {
            self.covered_from = Some(self.covered_from.unwrap_or(rev).max(rev + 1));
            return;
        }
        if self.covered_from.is_none() {
            self.covered_from = Some(rev);
        }
        self.events.push_back((rev, ev));
        while self.events.len() > self.capacity {
            if let Some((dropped, _)) = self.events.pop_front() {
                self.covered_from = Some(self.covered_from.unwrap_or(dropped).max(dropped + 1));
            }
        }
    }

    /// Advance the lower bound after durable compaction through `target`.
    pub(super) fn compact(&mut self, target: Revision) {
        self.events.retain(|(rev, _)| *rev > target);
        self.covered_from = Some(self.covered_from.unwrap_or(0).max(target + 1));
    }

    /// Return all cached events at `rev >= start` under `prefix` when `start`
    /// lies inside the gap-free in-memory window; returns `None` when the
    /// caller must fall back to a RocksDB `log/` scan.
    pub(super) fn replay(&self, start: Revision, prefix: &str) -> Option<Vec<WatchEvent>> {
        let floor = self.covered_from?;
        if start < floor {
            return None;
        }
        let idx = self.events.partition_point(|(rev, _)| *rev < start);
        let mut out = Vec::new();
        for (_, ev) in self.events.iter().skip(idx) {
            if event_in_prefix(ev, prefix) {
                out.push(ev.clone());
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::entry::StoredEntry;

    fn put_ev(key: &str, rev: Revision) -> WatchEvent {
        WatchEvent::Put(Arc::new(StoredEntry {
            key: key.to_string(),
            value: json!({ "rev": rev }),
            create_revision: rev,
            mod_revision: rev,
            version: 1,
        }))
    }

    #[test]
    fn hot_hit_cold_miss_and_compaction_advance_floor() {
        let mut cache = ReplayCache::from_tail(1, Vec::new(), 3);
        for rev in 1..=5 {
            let key = if rev % 2 == 0 {
                format!("/registry/pods/default/p{rev}")
            } else {
                format!("/registry/configmaps/default/c{rev}")
            };
            cache.push(rev, put_ev(&key, rev));
        }
        // Revisions 1..=2 evicted from RAM -> cold miss (caller scans disk).
        assert!(cache.replay(1, "/registry/pods/default/").is_none());
        assert!(cache.replay(2, "/registry/pods/default/").is_none());
        // Revision 3..=5 covered in RAM -> hot hit filtered by prefix.
        let hit = cache.replay(3, "/registry/pods/default/").expect("ram hit");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].revision(), 4);
        // Compaction advances floor and trims old entries.
        cache.compact(4);
        assert!(cache.replay(4, "/registry/pods/default/").is_none());
        let after = cache
            .replay(5, "/registry/configmaps/default/")
            .expect("ram hit");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].revision(), 5);
    }
}
