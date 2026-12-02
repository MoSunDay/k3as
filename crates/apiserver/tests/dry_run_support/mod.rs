//! Shared helpers for the fail-closed `?dryRun=` regressions
//! (`dry_run_writes.rs`, `dry_run_subresources.rs`): one router over the
//! fault-injecting store, minimal resource bodies, the canonical
//! `400 <reason>` Status assertion and the zero-write assertion.
#![allow(dead_code, unused_imports)]

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

pub use crate::delete_fault_support::{
    app, delete_q, get, json_body, register_token, rv_of, seed_cm, seed_node, send, DeleteFault,
    DeleteFaultBackend,
};

/// Collection paths: core namespaced / grouped namespaced / grouped cluster.
pub const CM: &str = "/api/v1/namespaces/default/configmaps";
pub const NP: &str = "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies";
pub const IC: &str = "/apis/networking.k8s.io/v1/ingressclasses";

pub fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

pub fn cm(name: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "ConfigMap",
           "metadata": {"name": name, "namespace": "default"},
           "data": {"base": "1"}})
}

pub fn np(name: &str) -> Value {
    json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
           "metadata": {"name": name, "namespace": "default"},
           "spec": {"ingress": [{"ports": [{"protocol": "TCP", "port": 80}]}]}})
}

pub fn ic(name: &str) -> Value {
    json!({"apiVersion": "networking.k8s.io/v1", "kind": "IngressClass",
           "metadata": {"name": name}, "spec": {"controller": "example.com/ctl"}})
}

pub fn pod(name: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "Pod",
           "metadata": {"name": name, "namespace": "default"},
           "spec": {"containers": [{"name": "c", "image": "img"}]}})
}

/// Send a request and assert the canonical `400 <reason>` Status answer.
pub async fn reject(
    r: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<(&str, Vec<u8>)>,
    reason: &str,
) -> Value {
    let (st, resp) = send(r.clone(), method, uri, body).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{method} {uri}: {resp}");
    assert_eq!(resp["kind"], "Status", "{method} {uri}: {resp}");
    assert_eq!(resp["reason"], reason, "{method} {uri}: {resp}");
    resp
}

/// POST a resource; returns its item path.
pub async fn seed(r: &axum::Router, collection: &str, body: &Value) -> String {
    let (st, out) = send(r.clone(), "POST", collection, json_body(body)).await;
    assert_eq!(st, StatusCode::CREATED, "seed: {out}");
    let name = out["metadata"]["name"].as_str().unwrap().to_string();
    format!("{collection}/{name}")
}

/// Zero storage writes/deletes since the last reset and an unchanged RV.
pub async fn assert_no_write(backend: &DeleteFaultBackend, r: &axum::Router, path: &str, rv: u64) {
    let (_, updates, deletes) = backend.counts();
    assert_eq!((updates, deletes), (0, 0), "a dry-run must not write");
    assert_eq!(rv_of(r, path).await, rv, "resourceVersion unchanged");
}
