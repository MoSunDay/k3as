//! Revision-fenced per-collection snapshot, inverted selector index, and
//! per-snapshot list-body cache (09-1).
//!
//! Caches key-sorted `Arc<StoredEntry>` slices and lightweight inverted posting
//! lists keyed by `(prefix_path, group_rev)`. Linearizability is preserved by
//! reading `current_revision` before `group_revision(top_segment)`: if
//! `group_revision` still equals a cached snapshot's `group_rev` after reading
//! `current_revision`, no write occurred in that storage group up through
//! `current_revision`, so serving the cached snapshot stamped with
//! `current_revision.max(snap.list_rev)` cannot introduce any LIST->WATCH gap.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::body::Bytes;
use serde_json::Value;
use storage::{KeyPrefix, Revision, StorageBackend, StorageError, StoredEntry};

use crate::selector::{IndexHint, ObjectFilter};

const MAX_COLLECTIONS: usize = 64;
const MAX_CACHED_QUERIES_PER_SNAPSHOT: usize = 32;
const MAX_CACHED_BODY_BYTES: usize = 2 * 1024 * 1024;

fn top_segment(path: &str) -> &str {
    path.strip_prefix("/registry/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("")
}

fn push_non_empty(map: &mut HashMap<String, Vec<usize>>, val: Option<&str>, idx: usize) {
    if let Some(s) = val.filter(|s| !s.is_empty()) {
        map.entry(s.to_string()).or_default().push(idx);
    }
}

/// Cache key for a rendered `*List` wire response bound to one immutable
/// `(prefix_path, group_rev)` snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ListQueryKey {
    pub(crate) api_version: String,
    pub(crate) list_kind: String,
    pub(crate) label_selector: String,
    pub(crate) field_selector: String,
    pub(crate) limit: i64,
    pub(crate) continue_token: String,
}

#[derive(Clone)]
struct CachedReply {
    rev: Revision,
    body: Bytes,
}

/// Immutable, key-sorted collection snapshot with optional inverted indexes
/// and a bounded per-snapshot rendered response cache (dropped atomically on
/// any write to the storage group).
pub(crate) struct CollectionSnapshot {
    group_rev: Revision,
    list_rev: Revision,
    indexed: bool,
    entries: Vec<Arc<StoredEntry>>,
    by_label_kv: HashMap<String, HashMap<String, Vec<usize>>>,
    by_label_key: HashMap<String, Vec<usize>>,
    by_name: HashMap<String, Vec<usize>>,
    by_namespace: HashMap<String, Vec<usize>>,
    by_node: HashMap<String, Vec<usize>>,
    by_phase: HashMap<String, Vec<usize>>,
    replies: RwLock<HashMap<ListQueryKey, CachedReply>>,
}

enum Candidates<'a> {
    Borrowed(&'a [usize]),
    Owned(Vec<usize>),
}

impl Candidates<'_> {
    fn as_slice(&self) -> &[usize] {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(v) => v.as_slice(),
        }
    }
}

impl CollectionSnapshot {
    fn unindexed(group_rev: Revision, list_rev: Revision, entries: Vec<Arc<StoredEntry>>) -> Self {
        Self {
            group_rev,
            list_rev,
            indexed: false,
            entries,
            by_label_kv: HashMap::new(),
            by_label_key: HashMap::new(),
            by_name: HashMap::new(),
            by_namespace: HashMap::new(),
            by_node: HashMap::new(),
            by_phase: HashMap::new(),
            replies: RwLock::new(HashMap::new()),
        }
    }

    fn build(group_rev: Revision, list_rev: Revision, entries: Vec<Arc<StoredEntry>>) -> Self {
        let mut by_label_kv: HashMap<String, HashMap<String, Vec<usize>>> = HashMap::new();
        let mut by_label_key: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_namespace: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_node: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_phase: HashMap<String, Vec<usize>> = HashMap::new();

        for (idx, entry) in entries.iter().enumerate() {
            let v = &entry.value;
            if let Some(meta) = v.get("metadata").and_then(Value::as_object) {
                push_non_empty(&mut by_name, meta.get("name").and_then(Value::as_str), idx);
                push_non_empty(
                    &mut by_namespace,
                    meta.get("namespace").and_then(Value::as_str),
                    idx,
                );
                if let Some(labels) = meta.get("labels").and_then(Value::as_object) {
                    for (k, val) in labels {
                        if let Some(s) = val.as_str() {
                            by_label_key.entry(k.clone()).or_default().push(idx);
                            by_label_kv
                                .entry(k.clone())
                                .or_default()
                                .entry(s.to_string())
                                .or_default()
                                .push(idx);
                        }
                    }
                }
            }
            let node = v
                .get("spec")
                .and_then(|s| s.get("nodeName"))
                .and_then(Value::as_str);
            push_non_empty(&mut by_node, node, idx);
            let phase = v
                .get("status")
                .and_then(|s| s.get("phase"))
                .and_then(Value::as_str);
            push_non_empty(&mut by_phase, phase, idx);
        }

        Self {
            group_rev,
            list_rev,
            indexed: true,
            entries,
            by_label_kv,
            by_label_key,
            by_name,
            by_namespace,
            by_node,
            by_phase,
            replies: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn entries(&self) -> &[Arc<StoredEntry>] {
        &self.entries
    }

    /// Look up an exact cached wire body for `(key, rev)` in O(1).
    pub(crate) fn get_cached_reply(&self, key: &ListQueryKey, rev: Revision) -> Option<Bytes> {
        if !self.indexed {
            return None;
        }
        let guard = self.replies.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(key)
            .filter(|r| r.rev == rev)
            .map(|r| r.body.clone())
    }

    /// Store a rendered wire body on this snapshot if within size/count caps.
    pub(crate) fn put_cached_reply(&self, key: ListQueryKey, rev: Revision, body: Bytes) {
        if !self.indexed || body.len() > MAX_CACHED_BODY_BYTES {
            return;
        }
        let mut guard = self.replies.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_CACHED_QUERIES_PER_SNAPSHOT && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, CachedReply { rev, body });
    }

    pub(crate) fn filter_entries(&self, filter: &ObjectFilter) -> Vec<Arc<StoredEntry>> {
        if !self.indexed {
            return self.linear_filter(filter);
        }
        let hints = filter.index_hints();
        if hints.is_empty() {
            return self.linear_filter(filter);
        }

        let mut lists: Vec<Candidates<'_>> = Vec::with_capacity(hints.len());
        for hint in &hints {
            let Some(cand) = self.lookup_hint(hint) else {
                return Vec::new();
            };
            if cand.as_slice().is_empty() {
                return Vec::new();
            }
            lists.push(cand);
        }
        lists.sort_unstable_by_key(|c| c.as_slice().len());

        let mut intersected: Option<Vec<usize>> = None;
        if lists.len() > 1 {
            let mut acc: Vec<usize> = lists[0].as_slice().to_vec();
            for other in &lists[1..] {
                let hay = other.as_slice();
                acc.retain(|id| hay.binary_search(id).is_ok());
                if acc.is_empty() {
                    return Vec::new();
                }
            }
            intersected = Some(acc);
        }
        let chosen: &[usize] = match &intersected {
            Some(v) => v.as_slice(),
            None => lists[0].as_slice(),
        };

        if filter.all_clauses_indexed(hints.len()) {
            return chosen
                .iter()
                .map(|&i| Arc::clone(&self.entries[i]))
                .collect();
        }
        chosen
            .iter()
            .filter_map(|&i| {
                let e = &self.entries[i];
                filter.matches_entry(e).then(|| Arc::clone(e))
            })
            .collect()
    }

    fn linear_filter(&self, filter: &ObjectFilter) -> Vec<Arc<StoredEntry>> {
        self.entries
            .iter()
            .filter(|e| filter.matches_entry(e))
            .cloned()
            .collect()
    }

    fn lookup_hint(&self, hint: &IndexHint<'_>) -> Option<Candidates<'_>> {
        match hint {
            IndexHint::LabelEq(k, v) => self
                .by_label_kv
                .get(*k)
                .and_then(|vals| vals.get(*v))
                .map(|ids| Candidates::Borrowed(ids.as_slice())),
            IndexHint::LabelExists(k) => self
                .by_label_key
                .get(*k)
                .map(|ids| Candidates::Borrowed(ids.as_slice())),
            IndexHint::LabelIn(k, values) => {
                let vals_map = self.by_label_kv.get(*k)?;
                let mut slices: Vec<&[usize]> = Vec::new();
                for v in *values {
                    if let Some(ids) = vals_map.get(v.as_str()).filter(|s| !s.is_empty()) {
                        slices.push(ids.as_slice());
                    }
                }
                match slices.len() {
                    0 => None,
                    1 => Some(Candidates::Borrowed(slices[0])),
                    _ => {
                        let cap: usize = slices.iter().map(|s| s.len()).sum();
                        let mut merged = Vec::with_capacity(cap);
                        for s in slices {
                            merged.extend_from_slice(s);
                        }
                        merged.sort_unstable();
                        merged.dedup();
                        Some(Candidates::Owned(merged))
                    }
                }
            }
            IndexHint::FieldName(v) => self
                .by_name
                .get(*v)
                .map(|ids| Candidates::Borrowed(ids.as_slice())),
            IndexHint::FieldNamespace(v) => self
                .by_namespace
                .get(*v)
                .map(|ids| Candidates::Borrowed(ids.as_slice())),
            IndexHint::FieldNode(v) => self
                .by_node
                .get(*v)
                .map(|ids| Candidates::Borrowed(ids.as_slice())),
            IndexHint::FieldPhase(v) => self
                .by_phase
                .get(*v)
                .map(|ids| Candidates::Borrowed(ids.as_slice())),
        }
    }
}

/// Bounded revision-fenced cache of [`CollectionSnapshot`]s shared on `AppState`.
pub(crate) struct CollectionIndex {
    inner: RwLock<HashMap<String, Arc<CollectionSnapshot>>>,
}

impl CollectionIndex {
    pub(crate) fn new_shared() -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(HashMap::new()),
        })
    }

    pub(crate) async fn snapshot(
        &self,
        store: &dyn StorageBackend,
        prefix: &KeyPrefix,
    ) -> Result<(Arc<CollectionSnapshot>, Revision), StorageError> {
        let path = prefix.as_path();
        let top_seg = top_segment(&path);
        let cur_rev = store.current_revision().await?;
        let g_rev = store.group_revision(top_seg).await?;

        if g_rev > 0 {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if let Some(snap) = guard.get(&path) {
                if snap.group_rev == g_rev {
                    return Ok((Arc::clone(snap), cur_rev.max(snap.list_rev)));
                }
            }
        }

        let (mut raw, list_rev) = store.list_shared_with_revision(prefix).await?;
        let g_after = store.group_revision(top_seg).await?;
        raw.sort_by(|a, b| a.key.cmp(&b.key));

        if g_rev > 0 && g_rev == g_after {
            let snap = Arc::new(CollectionSnapshot::build(g_after, list_rev, raw));
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= MAX_COLLECTIONS && !guard.contains_key(&path) {
                if let Some(evict) = guard
                    .iter()
                    .min_by_key(|(_, s)| s.list_rev)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&evict);
                }
            }
            guard.insert(path, Arc::clone(&snap));
            Ok((snap, list_rev))
        } else {
            Ok((
                Arc::new(CollectionSnapshot::unindexed(g_after, list_rev, raw)),
                list_rev,
            ))
        }
    }
}
