//! In-process embedded storage backend (T2.1 spike + T2.2 default impl).
//!
//! Watch semantics (T2.2): `watch(prefix, Some(n))` replays retained history
//! from revision `n` (etcd-inclusive) and then continues with live events
//! from a single lock-ordered seam; `compact(rev)` bounds the retained
//! history (see [`crate::history`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::RwLock;

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::backend::{event_in_prefix, top_segment, StorageBackend, Watch};
use crate::entry::{Revision, StoredEntry, WatchEvent};
use crate::error::StorageError;
use crate::history::EventLog;
use crate::key::{validate, Key, KeyPrefix};

/// Broadcast channel capacity per backend. Generous to avoid `Lagged` under
/// bursty multi-watcher workloads; a lagging consumer has its stream closed
/// so it re-lists and re-watches rather than silently missing events.
const WATCH_CAP: usize = 1024;

/// Retained watch-history length (revisions). Deliberately generous: it is
/// the disconnect window an informer can bridge with a replayed watch
/// instead of a full re-list. Events are cheap (`Arc` payloads); policy-grade
/// retention scheduling remains open work (T2.3 delivered persistence, Q29).
const HISTORY_CAPACITY: usize = 10_000;

struct Inner {
    /// Monotonic cluster-wide revision; bumped once per successful write.
    revision: Revision,
    /// Full `/registry/...` path -> entry.
    entries: BTreeMap<String, Arc<StoredEntry>>,
    /// Highest mutation revision per top `/registry/<seg>/` segment.
    group_revs: HashMap<String, Revision>,
    /// Retained event history for watch replay + compaction (T2.2).
    log: EventLog,
    /// Fan-out for watchers. A dropped backend closes all watches.
    tx: broadcast::Sender<WatchEvent>,
}

/// Zero-dependency, in-process storage backend with etcd-faithful revision and
/// optimistic-concurrency semantics. The default backend; also the test double.
pub struct EmbeddedStorage {
    inner: RwLock<Inner>,
}

impl EmbeddedStorage {
    pub fn new() -> Self {
        Self::with_history_capacity(HISTORY_CAPACITY)
    }

    /// Like [`new`] but with an explicit retained-history capacity (exposed
    /// for tests and retention tuning).
    pub fn with_history_capacity(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel::<WatchEvent>(WATCH_CAP);
        Self {
            inner: RwLock::new(Inner {
                revision: 0,
                entries: BTreeMap::new(),
                group_revs: HashMap::new(),
                log: EventLog::new(capacity),
                tx,
            }),
        }
    }
}

impl Default for EmbeddedStorage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl StorageBackend for EmbeddedStorage {
    async fn create(
        &self,
        key: &Key,
        value: serde_json::Value,
    ) -> Result<StoredEntry, StorageError> {
        validate(key)?;
        let path = key.as_path();
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.entries.contains_key(&path) {
            return Err(StorageError::AlreadyExists { key: path });
        }
        g.revision += 1;
        let rev = g.revision;
        let entry = StoredEntry {
            key: path.clone(),
            value,
            create_revision: rev,
            mod_revision: rev,
            version: 1,
        };
        let arc = Arc::new(entry.clone());
        g.entries.insert(path.clone(), Arc::clone(&arc));
        g.group_revs.insert(top_segment(&path).to_string(), rev);
        let ev = WatchEvent::Put(arc);
        g.log.push(rev, ev.clone());
        let _ = g.tx.send(ev);
        Ok(entry)
    }

    async fn get(&self, key: &Key) -> Result<Option<StoredEntry>, StorageError> {
        Ok(self.get_shared(key).await?.map(|e| (*e).clone()))
    }

    async fn get_shared(&self, key: &Key) -> Result<Option<Arc<StoredEntry>>, StorageError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        Ok(g.entries.get(&key.as_path()).cloned())
    }

    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<StoredEntry>, StorageError> {
        Ok(self.list_with_revision(prefix).await?.0)
    }

    async fn list_with_revision(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<(Vec<StoredEntry>, Revision), StorageError> {
        let (shared, rev) = self.list_shared_with_revision(prefix).await?;
        Ok((shared.into_iter().map(|e| (*e).clone()).collect(), rev))
    }

    async fn list_shared_with_revision(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<(Vec<Arc<StoredEntry>>, Revision), StorageError> {
        let p = format!("{}/", prefix.as_path());
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let rev = g.revision;
        let mut out: Vec<Arc<StoredEntry>> = g
            .entries
            .range(p.clone()..)
            .take_while(|(k, _)| k.starts_with(&p))
            .map(|(_, v)| Arc::clone(v))
            .collect();
        drop(g);
        out.sort_by_key(|e| e.mod_revision);
        Ok((out, rev))
    }

    async fn list_shared_unordered(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<Vec<Arc<StoredEntry>>, StorageError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let p = format!("{}/", prefix.as_path());
        Ok(g.entries
            .range(p.clone()..)
            .take_while(|(k, _)| k.starts_with(&p))
            .map(|(_, v)| Arc::clone(v))
            .collect())
    }

    async fn update(
        &self,
        key: &Key,
        value: serde_json::Value,
        if_revision: Option<Revision>,
    ) -> Result<StoredEntry, StorageError> {
        let path = key.as_path();
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let cur = match g.entries.get(&path) {
            Some(e) => e.clone(),
            None => return Err(StorageError::NotFound { key: path }),
        };
        if let Some(want) = if_revision {
            if cur.mod_revision != want {
                return Err(StorageError::Conflict {
                    key: path,
                    expected: if_revision,
                    have: Some(cur.mod_revision),
                });
            }
        }
        g.revision += 1;
        let rev = g.revision;
        let updated = StoredEntry {
            key: path.clone(),
            value,
            create_revision: cur.create_revision,
            mod_revision: rev,
            version: cur.version + 1,
        };
        let arc = Arc::new(updated.clone());
        g.entries.insert(path.clone(), Arc::clone(&arc));
        g.group_revs.insert(top_segment(&path).to_string(), rev);
        let ev = WatchEvent::Put(arc);
        g.log.push(rev, ev.clone());
        let _ = g.tx.send(ev);
        Ok(updated)
    }

    async fn delete(
        &self,
        key: &Key,
        if_revision: Option<Revision>,
    ) -> Result<Option<StoredEntry>, StorageError> {
        validate(key)?;
        let path = key.as_path();
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let cur = match g.entries.get(&path) {
            Some(e) => Arc::clone(e),
            None => return Ok(None),
        };
        if let Some(want) = if_revision {
            if cur.mod_revision != want {
                return Err(StorageError::Conflict {
                    key: path,
                    expected: if_revision,
                    have: Some(cur.mod_revision),
                });
            }
        }
        g.revision += 1;
        let rev = g.revision;
        g.entries.remove(&path);
        g.group_revs.insert(top_segment(&path).to_string(), rev);
        let ev = WatchEvent::Delete {
            key: path,
            mod_revision: rev,
            prev: Some(Arc::clone(&cur)),
        };
        g.log.push(rev, ev.clone());
        let _ = g.tx.send(ev);
        Ok(Some((*cur).clone()))
    }

    async fn current_revision(&self) -> Result<Revision, StorageError> {
        Ok(self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision)
    }

    async fn group_revision(&self, group: &str) -> Result<Revision, StorageError> {
        Ok(self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .group_revs
            .get(group)
            .copied()
            .unwrap_or(0))
    }

    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<Revision>,
    ) -> Result<Watch, StorageError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let p = format!("{}/", prefix.as_path());
        match start_revision {
            None | Some(0) => Ok(Watch::live(g.tx.subscribe(), p)),
            Some(n) => {
                // Snapshot history AND subscribe under one lock: events
                // pushed after this point flow via the broadcast only, so the
                // replay -> live seam is lossless and duplicate-free.
                let mut replay = g.log.since(n)?;
                replay.retain(|ev| event_in_prefix(ev, &p));
                Ok(Watch::with_replay(g.tx.subscribe(), p, replay, n))
            }
        }
    }

    async fn compact(&self, revision: Revision) -> Result<Revision, StorageError> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        // Fold future requests to the current revision (documented on the
        // trait): a periodic policy would reach this watermark anyway.
        let target = revision.min(g.revision);
        Ok(g.log.compact(target))
    }
}

#[cfg(test)]
mod list_rev_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn list_with_revision_closes_watch_gap_under_concurrent_writes() {
        let store = Arc::new(EmbeddedStorage::new());
        let prefix = KeyPrefix::new("", "pods", Some("default".into()));
        let writer = Arc::clone(&store);
        let handle = tokio::spawn(async move {
            for i in 0..80 {
                let k = Key::new("", "pods", "default", format!("p-{i}"));
                let _ = writer.create(&k, json!({"i": i})).await;
            }
        });
        for _ in 0..40 {
            let (entries, rev) = store.list_with_revision(&prefix).await.unwrap();
            assert!(
                entries.iter().all(|e| e.mod_revision <= rev),
                "list snapshot contained entry newer than returned rev {rev}"
            );
        }
        handle.await.unwrap();
        let (final_entries, final_rev) = store.list_with_revision(&prefix).await.unwrap();
        assert_eq!(final_entries.len(), 80);
        assert_eq!(final_rev, 80);
    }
}
