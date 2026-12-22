//! Write-through, read-through in-memory object cache for [`super::RdbStorage`].
//!
//! Populated once on `RdbStorage::open` from all persisted `obj/` keys and
//! updated strictly AFTER durable RocksDB `WriteBatch` commits succeed under
//! the backend's write mutex. Serves `get`, `list`, `list_with_revision`,
//! `current_revision`, and `group_revision` directly from memory under a
//! `std::sync::RwLock` with zero RocksDB FFI / JSON decode overhead.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use crate::backend::top_segment;
use crate::entry::{Revision, StoredEntry};

struct CacheInner {
    revision: Revision,
    entries: BTreeMap<String, Arc<StoredEntry>>,
    group_revs: HashMap<String, Revision>,
}

pub(super) struct ObjCache {
    inner: RwLock<CacheInner>,
}

impl ObjCache {
    /// Build the cache from the full `obj/` snapshot restored on `open()`.
    pub(super) fn from_loaded(revision: Revision, loaded: Vec<StoredEntry>) -> Self {
        let mut entries = BTreeMap::new();
        let mut group_revs: HashMap<String, Revision> = HashMap::new();
        for entry in loaded {
            let seg = top_segment(&entry.key).to_string();
            let slot = group_revs.entry(seg).or_insert(0);
            if entry.mod_revision > *slot {
                *slot = entry.mod_revision;
            }
            entries.insert(entry.key.clone(), Arc::new(entry));
        }
        Self {
            inner: RwLock::new(CacheInner {
                revision,
                entries,
                group_revs,
            }),
        }
    }

    #[allow(dead_code)]
    pub(super) fn contains(&self, path: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .contains_key(path)
    }

    pub(super) fn get_shared(&self, path: &str) -> Option<Arc<StoredEntry>> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(path)
            .cloned()
    }

    /// Atomically snapshot shared `Arc<StoredEntry>` handles matching
    /// `prefix_slash` together with the cluster revision under one read guard.
    pub(super) fn list_shared_with_revision(
        &self,
        prefix_slash: &str,
    ) -> (Vec<Arc<StoredEntry>>, Revision) {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let rev = g.revision;
        let mut out: Vec<Arc<StoredEntry>> = g
            .entries
            .range(prefix_slash.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix_slash))
            .map(|(_, v)| Arc::clone(v))
            .collect();
        drop(g);
        out.sort_by_key(|e| e.mod_revision);
        (out, rev)
    }

    /// Snapshot shared `Arc<StoredEntry>` handles in BTree key order with zero
    /// `mod_revision` sorting overhead.
    pub(super) fn list_shared_unordered(&self, prefix_slash: &str) -> Vec<Arc<StoredEntry>> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        g.entries
            .range(prefix_slash.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix_slash))
            .map(|(_, v)| Arc::clone(v))
            .collect()
    }

    pub(super) fn revision(&self) -> Revision {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    pub(super) fn group_revision(&self, group: &str) -> Revision {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .group_revs
            .get(group)
            .copied()
            .unwrap_or(0)
    }

    /// Record a committed create/update. Must only be called AFTER RocksDB
    /// commit succeeds while the write mutex is held.
    #[allow(dead_code)]
    pub(super) fn put(&self, path: String, entry: Arc<StoredEntry>, rev: Revision) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.group_revs.insert(top_segment(&path).to_string(), rev);
        g.entries.insert(path, entry);
        g.revision = rev;
    }

    /// Record a committed delete. Must only be called AFTER RocksDB commit
    /// succeeds while the write mutex is held.
    #[allow(dead_code)]
    pub(super) fn remove(&self, path: &str, rev: Revision) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.group_revs.insert(top_segment(path).to_string(), rev);
        g.entries.remove(path);
        g.revision = rev;
    }

    /// Apply a group-committed sequence of mutations under one write lock.
    pub(super) fn apply_batch<'a>(
        &self,
        ops: impl IntoIterator<Item = (&'a str, Option<Arc<StoredEntry>>, Revision)>,
        final_rev: Revision,
    ) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        for (path, entry, rev) in ops {
            g.group_revs.insert(top_segment(path).to_string(), rev);
            match entry {
                Some(e) => {
                    g.entries.insert(path.to_string(), e);
                }
                None => {
                    g.entries.remove(path);
                }
            }
        }
        g.revision = final_rev;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(key: &str, rev: Revision) -> Arc<StoredEntry> {
        Arc::new(StoredEntry {
            key: key.to_string(),
            value: json!({"k": key}),
            create_revision: rev,
            mod_revision: rev,
            version: 1,
        })
    }

    #[test]
    fn cache_list_is_segment_delimited_rv_ordered_and_tracks_group_revisions() {
        let cache = ObjCache::from_loaded(0, vec![]);
        cache.put(
            "/registry/pods/default/b".into(),
            entry("/registry/pods/default/b", 1),
            1,
        );
        cache.put(
            "/registry/pods/default-x/z".into(),
            entry("/registry/pods/default-x/z", 2),
            2,
        );
        cache.put(
            "/registry/rbac.authorization.k8s.io/roles/default/r1".into(),
            entry("/registry/rbac.authorization.k8s.io/roles/default/r1", 3),
            3,
        );
        cache.put(
            "/registry/pods/default/a".into(),
            entry("/registry/pods/default/a", 4),
            4,
        );

        let (pods, rev) = cache.list_shared_with_revision("/registry/pods/default/");
        assert_eq!(rev, 4);
        assert_eq!(pods.len(), 2);
        assert_eq!(pods[0].mod_revision, 1);
        assert_eq!(pods[1].mod_revision, 4);

        assert_eq!(cache.group_revision("pods"), 4);
        assert_eq!(cache.group_revision("rbac.authorization.k8s.io"), 3);

        cache.remove("/registry/rbac.authorization.k8s.io/roles/default/r1", 5);
        assert_eq!(cache.group_revision("rbac.authorization.k8s.io"), 5);
        assert_eq!(cache.group_revision("pods"), 4);
        assert!(cache
            .get_shared("/registry/rbac.authorization.k8s.io/roles/default/r1")
            .is_none());
    }
}
