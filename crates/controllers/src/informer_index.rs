//! Secondary owner-reference index for [`crate::informer::ObjectStore`] (`11-1`).
//!
//! Indexes cached child objects by `(namespace, owner_kind, owner_name)` so
//! ReplicaSet, Deployment, and DaemonSet reconcilers fetch only their own
//! children in `O(owned)` with zero `serde_json::Value` cloning instead of
//! scanning and deep-cloning every object in the namespace (`O(R * P)`).
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::Value;

use crate::object;

/// `(namespace, owner_kind, owner_name)` edge stored per child object.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct OwnerEdge {
    pub(crate) ns: String,
    pub(crate) kind: String,
    pub(crate) name: String,
}

/// Nested `ns -> owner_kind -> owner_name -> BTreeSet<child_key>` index
/// supporting zero-allocation borrowed lookups on the hot reconcile path.
#[derive(Default)]
pub(crate) struct OwnerIndex {
    by_owner: HashMap<String, HashMap<String, HashMap<String, BTreeSet<String>>>>,
    by_child: HashMap<String, Vec<OwnerEdge>>,
}

/// Extract all `(namespace, kind, name)` owner edges from `obj`.
pub(crate) fn owner_edges_of(obj: &Value) -> Vec<OwnerEdge> {
    let Some(refs) = obj
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let ns = object::namespace(obj).unwrap_or("").to_string();
    let mut edges = Vec::with_capacity(refs.len());
    for r in refs {
        let Some(kind) = r
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(name) = r
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        edges.push(OwnerEdge {
            ns: ns.clone(),
            kind: kind.to_string(),
            name: name.to_string(),
        });
    }
    edges
}

impl OwnerIndex {
    /// Rebuild the entire index from a fresh `replace_all` map.
    pub(crate) fn rebuild(&mut self, items: &BTreeMap<String, Arc<Value>>) {
        self.by_owner.clear();
        self.by_child.clear();
        for (child_key, obj) in items {
            self.insert_edges(child_key, owner_edges_of(obj));
        }
    }

    /// Incrementally upsert `child_key` with its current owner references.
    pub(crate) fn upsert(&mut self, child_key: &str, obj: &Value) {
        self.remove(child_key);
        let edges = owner_edges_of(obj);
        if !edges.is_empty() {
            self.insert_edges(child_key, edges);
        }
    }

    /// Incrementally remove all owner edges belonging to `child_key`.
    pub(crate) fn remove(&mut self, child_key: &str) {
        let Some(prev_edges) = self.by_child.remove(child_key) else {
            return;
        };
        for edge in prev_edges {
            if let Some(by_kind) = self.by_owner.get_mut(&edge.ns) {
                if let Some(by_name) = by_kind.get_mut(&edge.kind) {
                    if let Some(children) = by_name.get_mut(&edge.name) {
                        children.remove(child_key);
                        if children.is_empty() {
                            by_name.remove(&edge.name);
                        }
                    }
                    if by_name.is_empty() {
                        by_kind.remove(&edge.kind);
                    }
                }
                if by_kind.is_empty() {
                    self.by_owner.remove(&edge.ns);
                }
            }
        }
    }

    /// Zero-allocation lookup of child keys owned by `(ns, kind, name)`.
    pub(crate) fn children(&self, ns: &str, kind: &str, name: &str) -> Option<&BTreeSet<String>> {
        self.by_owner.get(ns)?.get(kind)?.get(name)
    }

    fn insert_edges(&mut self, child_key: &str, edges: Vec<OwnerEdge>) {
        if edges.is_empty() {
            return;
        }
        for edge in &edges {
            self.by_owner
                .entry(edge.ns.clone())
                .or_default()
                .entry(edge.kind.clone())
                .or_default()
                .entry(edge.name.clone())
                .or_default()
                .insert(child_key.to_string());
        }
        self.by_child.insert(child_key.to_string(), edges);
    }
}
