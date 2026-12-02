//! Shared harness for the Node status-apply regression
//! (`node_status_apply.rs`, third-round review P1): the counting backend of
//! `delete_fault_support` (declared by the test binary alongside this
//! module) over an `EmbeddedStorage` whose handle is kept for raw reads, a
//! Node seeder that gives the node a spec / labels worth protecting, and
//! the apply-shaped `PATCH /api/v1/nodes/<name>/status` sender.
#![allow(dead_code)]

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use super::delete_fault_support::{
    app, get, json_body, seed_node, send, DeleteFault, DeleteFaultBackend,
};

/// The server-side apply Content-Type (Q10: JSON body, the kubectl shape).
pub const APPLY_CT: &str = "application/apply-patch+yaml";

/// `(counting backend, inner store handle, router)`.
pub fn fresh() -> (Arc<DeleteFaultBackend>, Arc<EmbeddedStorage>, axum::Router) {
    let inner = Arc::new(EmbeddedStorage::new());
    let any: Arc<dyn StorageBackend> = inner.clone();
    let backend = Arc::new(DeleteFaultBackend::new(any, 0, DeleteFault::Conflict));
    let router = app(backend.clone());
    (backend, inner, router)
}

/// `metadata.uid` of a stored node (raw blob, through the inner handle).
pub async fn uid_of(inner: &EmbeddedStorage, name: &str) -> String {
    let key = storage::Key::new("", "nodes", "", name);
    let entry = inner.get(&key).await.unwrap().expect("node present");
    entry.value["metadata"]["uid"].as_str().unwrap().to_string()
}

/// POST a node, then give it a spec / labels a status apply must leave
/// alone (the seed helper only sets a name); returns its item path.
pub async fn seed(r: &axum::Router, name: &str) -> String {
    seed_node(r, name, json!([])).await;
    let mut node = get(r, &format!("/api/v1/nodes/{name}")).await;
    node["spec"] = json!({"providerID": "init-pro://worker-1", "unschedulable": false});
    node["metadata"]["labels"] = json!({"role": "agent"});
    let (st, body) = send(
        r.clone(),
        "PUT",
        &format!("/api/v1/nodes/{name}"),
        json_body(&node),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "node seed PUT: {body}");
    format!("/api/v1/nodes/{name}")
}

/// One apply-shaped status PATCH (`query` starts with `?` or is empty).
pub async fn status_apply(
    r: axum::Router,
    node: &str,
    body: &Value,
    query: &str,
) -> (StatusCode, Value) {
    let (_, bytes) = json_body(body).unwrap();
    send(
        r,
        "PATCH",
        &format!("/api/v1/nodes/{node}/status{query}"),
        Some((APPLY_CT, bytes)),
    )
    .await
}

/// An apply body carrying `status` for `node`.
pub fn apply_body(node: &str, status: Value) -> Value {
    json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": node}, "status": status})
}
