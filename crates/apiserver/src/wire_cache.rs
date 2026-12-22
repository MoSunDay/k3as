//! Revision-fenced wire-JSON cache for zero-clone `GET`, `LIST`, and `WATCH`
//! responses (TODO 07-4, Bug/Bottleneck B21).
//!
//! Stores compact JSON bytes with `metadata.resourceVersion = mod_revision`
//! already stamped, keyed by `(storage_key, mod_revision)`:
//! - Stale reads are structurally impossible because every lookup validates
//!   `cached_rev == entry.mod_revision` (monotonic cluster revision).
//! - `Bytes::clone()` is an O(1) refcount bump, eliminating per-request
//!   `serde_json::Value::clone()` and tree re-serialization on `do_get`,
//!   `do_list`, and multi-watcher `do_watch` fan-out.
//! - Strictly bounded at `MAX_ENTRIES` so long-lived clusters never leak memory.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::body::Bytes;
use serde_json::json;
use storage::{Revision, StoredEntry, WatchEvent};

use crate::state::set_resource_version;

const MAX_ENTRIES: usize = 16_384;

/// Shared, thread-safe, revision-fenced serialized JSON cache.
#[derive(Default)]
pub(crate) struct WireJsonCache {
    entries: RwLock<HashMap<String, (Revision, Bytes)>>,
}

impl WireJsonCache {
    pub(crate) fn new_shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn render_entry(entry: &StoredEntry) -> Bytes {
        let mut v = entry.value.clone();
        set_resource_version(&mut v, entry.mod_revision);
        Bytes::from(serde_json::to_vec(&v).unwrap_or_else(|_| b"{}".to_vec()))
    }

    fn insert_entry(&self, key: String, rev: Revision, bytes: Bytes) {
        let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_ENTRIES && !map.contains_key(&key) {
            map.clear();
        }
        map.insert(key, (rev, bytes));
    }

    /// Return cached compact JSON bytes for `entry` (with `resourceVersion`
    /// stamped), rendering once on cache miss or revision advance.
    pub(crate) fn get_or_render(&self, entry: &StoredEntry) -> Bytes {
        {
            let map = self.entries.read().unwrap_or_else(|e| e.into_inner());
            if let Some((rev, bytes)) = map.get(&entry.key) {
                if *rev == entry.mod_revision {
                    return bytes.clone();
                }
            }
        }
        let bytes = Self::render_entry(entry);
        self.insert_entry(entry.key.clone(), entry.mod_revision, bytes.clone());
        bytes
    }

    /// Assemble a complete K8s `*List` JSON response body by splicing cached
    /// per-item wire JSON slices directly into a single pre-sized buffer.
    pub(crate) fn render_list_body(
        &self,
        kind: &str,
        api_version: &str,
        rev: Revision,
        continue_token: &str,
        page: &[Arc<StoredEntry>],
    ) -> Bytes {
        let mut items: Vec<Option<Bytes>> = Vec::with_capacity(page.len());
        let mut misses: Vec<usize> = Vec::new();
        {
            let map = self.entries.read().unwrap_or_else(|e| e.into_inner());
            for (idx, e) in page.iter().enumerate() {
                if let Some((cached_rev, bytes)) = map.get(&e.key) {
                    if *cached_rev == e.mod_revision {
                        items.push(Some(bytes.clone()));
                        continue;
                    }
                }
                items.push(None);
                misses.push(idx);
            }
        }

        if !misses.is_empty() {
            let mut rendered: Vec<(usize, Bytes)> = Vec::with_capacity(misses.len());
            for idx in misses {
                let b = Self::render_entry(&page[idx]);
                rendered.push((idx, b));
            }
            {
                let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
                if map.len().saturating_add(rendered.len()) >= MAX_ENTRIES {
                    map.clear();
                }
                for (idx, b) in &rendered {
                    let e = &page[*idx];
                    map.insert(e.key.clone(), (e.mod_revision, b.clone()));
                }
            }
            for (idx, b) in rendered {
                items[idx] = Some(b);
            }
        }

        let items_bytes: usize = items
            .iter()
            .filter_map(|o| o.as_ref())
            .map(|b| b.len() + 1)
            .sum();
        let mut out = Vec::with_capacity(
            128 + kind.len() + api_version.len() + continue_token.len() + items_bytes,
        );
        out.extend_from_slice(br#"{"apiVersion":"#);
        let _ = serde_json::to_writer(&mut out, api_version);
        out.extend_from_slice(br#","items":["#);
        for (i, item) in items.into_iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            if let Some(b) = item {
                out.extend_from_slice(&b);
            }
        }
        out.extend_from_slice(br#"],"kind":"#);
        let _ = serde_json::to_writer(&mut out, kind);
        out.extend_from_slice(br#","metadata":{"continue":"#);
        let _ = serde_json::to_writer(&mut out, continue_token);
        out.extend_from_slice(br#","resourceVersion":""#);
        out.extend_from_slice(rev.to_string().as_bytes());
        out.extend_from_slice(br#""}}"#);
        Bytes::from(out)
    }

    /// Render one NDJSON watch event line (`{"type":"...","object":...}\n`)
    /// reusing cached object JSON bytes across concurrent watchers.
    pub(crate) fn render_watch_event(
        &self,
        ev: &WatchEvent,
        api_version: &str,
        kind: &str,
    ) -> Option<Bytes> {
        match ev {
            WatchEvent::Put(e) => {
                let typ = if e.create_revision == e.mod_revision {
                    "ADDED"
                } else {
                    "MODIFIED"
                };
                let obj = self.get_or_render(e);
                let mut out = Vec::with_capacity(28 + obj.len());
                out.extend_from_slice(br#"{"type":""#);
                out.extend_from_slice(typ.as_bytes());
                out.extend_from_slice(br#"","object":"#);
                out.extend_from_slice(&obj);
                out.extend_from_slice(b"}\n");
                Some(Bytes::from(out))
            }
            WatchEvent::Delete {
                key,
                mod_revision,
                prev,
            } => {
                let mut obj = match prev {
                    Some(e) => e.value.clone(),
                    None => json!({
                        "apiVersion": api_version,
                        "kind": kind,
                        "metadata": { "name": key.rsplit('/').next().unwrap_or("") },
                    }),
                };
                set_resource_version(&mut obj, *mod_revision);
                let mut out = serde_json::to_vec(&json!({ "type": "DELETED", "object": obj }))
                    .unwrap_or_default();
                out.push(b'\n');
                Some(Bytes::from(out))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn entry(key: &str, name: &str, rev: u64, data: &str) -> Arc<StoredEntry> {
        Arc::new(StoredEntry {
            key: key.into(),
            value: json!({
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": { "name": name, "namespace": "default" },
                "data": { "v": data }
            }),
            create_revision: 1,
            mod_revision: rev,
            version: rev,
        })
    }

    #[test]
    fn get_or_render_reuses_same_revision_and_refreshes_on_update() {
        let cache = WireJsonCache::new_shared();
        let e1 = entry("/registry/configmaps/default/c1", "c1", 5, "old");
        let b1 = cache.get_or_render(&e1);
        let b2 = cache.get_or_render(&e1);
        assert_eq!(b1, b2);
        let v1: Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(v1["metadata"]["resourceVersion"], "5");
        assert_eq!(v1["data"]["v"], "old");

        // Same key with newer mod_revision must never serve stale bytes.
        let e2 = entry("/registry/configmaps/default/c1", "c1", 6, "new");
        let b3 = cache.get_or_render(&e2);
        let v3: Value = serde_json::from_slice(&b3).unwrap();
        assert_eq!(v3["metadata"]["resourceVersion"], "6");
        assert_eq!(v3["data"]["v"], "new");
    }

    #[test]
    fn render_list_body_produces_valid_k8s_list_json_with_escaped_continue() {
        let cache = WireJsonCache::new_shared();
        let page = vec![
            entry("/registry/configmaps/default/a", "a", 2, "x"),
            entry("/registry/configmaps/default/b", "b", 3, "y"),
        ];
        let body = cache.render_list_body("ConfigMapList", "v1", 9, "tok\"quote", &page);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["kind"], "ConfigMapList");
        assert_eq!(v["apiVersion"], "v1");
        assert_eq!(v["metadata"]["resourceVersion"], "9");
        assert_eq!(v["metadata"]["continue"], "tok\"quote");
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["metadata"]["resourceVersion"], "2");
        assert_eq!(items[1]["metadata"]["resourceVersion"], "3");
    }

    #[test]
    fn render_watch_event_frames_added_modified_and_deleted_ndjson() {
        let cache = WireJsonCache::new_shared();
        let added = Arc::new(StoredEntry {
            key: "/registry/pods/default/p1".into(),
            value: json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"p1"}}),
            create_revision: 4,
            mod_revision: 4,
            version: 1,
        });
        let line = cache
            .render_watch_event(&WatchEvent::Put(added.clone()), "v1", "Pod")
            .unwrap();
        assert!(line.ends_with(b"\n"));
        let parsed: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(parsed["type"], "ADDED");
        assert_eq!(parsed["object"]["metadata"]["resourceVersion"], "4");

        let del = cache
            .render_watch_event(
                &WatchEvent::Delete {
                    key: "/registry/pods/default/p1".into(),
                    mod_revision: 7,
                    prev: Some(added),
                },
                "v1",
                "Pod",
            )
            .unwrap();
        let dparsed: Value = serde_json::from_slice(&del).unwrap();
        assert_eq!(dparsed["type"], "DELETED");
        assert_eq!(dparsed["object"]["metadata"]["resourceVersion"], "7");
    }
}
