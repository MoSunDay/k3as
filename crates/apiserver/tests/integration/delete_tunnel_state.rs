//! Review regression (A8 / T4.5 / Q65): Node tunnel state
//! (`parkToken` + generation) is forgotten ONLY after a delete confirmed the
//! Node object is GONE. The old code called `forget_node_tunnel` on the
//! soft-delete and orphan branches unconditionally, so a failed or
//! finalizer-gated delete killed a live Node's reverse-relay credential.
//!
//! Observation channel (no crate-private access needed): a registered
//! `parkToken` answers `404` on `tunnel/responses/{unknown-id}` while the
//! node's tunnel state exists, and `401` once it was forgotten.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete, get, json_body, register_token, relay_probe, rv_of, seed_node, send, DeleteFault,
    DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    let router = app(backend.clone());
    (backend, router)
}

/// PUT the live Node back with empty finalizers (finalizer completion).
async fn empty_finalizers(r: &axum::Router, path: &str) -> StatusCode {
    let mut live = get(r, path).await;
    live["metadata"]["finalizers"] = json!([]);
    let (st, body) = send(r.clone(), "PUT", path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK, "finalizer completion: {body}");
    st
}

#[tokio::test]
async fn soft_delete_keeps_the_node_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-soft", json!(["x/y"])).await;
    let token = register_token(&r, "n-soft").await;

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body["metadata"]["deletionTimestamp"].is_string());
    assert_eq!(
        relay_probe(r.clone(), "n-soft", &token).await,
        StatusCode::NOT_FOUND,
        "soft delete keeps the tunnel credential valid"
    );
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::OK, "the Node object survives");
}

#[tokio::test]
async fn finalizer_completion_forgets_the_node_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-complete", json!(["x/y"])).await;
    let token = register_token(&r, "n-complete").await;
    assert_eq!(delete(r.clone(), &path, None, None).await.0, StatusCode::OK);

    backend.reset(0, DeleteFault::Conflict);
    empty_finalizers(&r, &path).await;
    assert_eq!(
        relay_probe(r.clone(), "n-complete", &token).await,
        StatusCode::UNAUTHORIZED,
        "the completed hard delete forgets the tunnel state"
    );
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn patch_finalizer_completion_forgets_the_node_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-patch-complete", json!(["x/y"])).await;
    let token = register_token(&r, "n-patch-complete").await;
    assert_eq!(delete(r.clone(), &path, None, None).await.0, StatusCode::OK);

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/merge-patch+json",
            br#"{"metadata":{"finalizers":[]}}"#.to_vec(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "patch completion: {body}");
    assert_eq!(
        relay_probe(r.clone(), "n-patch-complete", &token).await,
        StatusCode::UNAUTHORIZED,
        "the PATCH-side completed hard delete forgets the tunnel state"
    );
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn finalizer_completion_delete_failure_keeps_the_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-complete-fail", json!(["x/y"])).await;
    let token = register_token(&r, "n-complete-fail").await;
    assert_eq!(delete(r.clone(), &path, None, None).await.0, StatusCode::OK);

    // The completion write succeeds, its terminal delete fails: the Node
    // object (finalized, but still in the API) keeps its credential.
    backend.reset(1, DeleteFault::Backend);
    empty_finalizers(&r, &path).await;
    assert_eq!(
        relay_probe(r.clone(), "n-complete-fail", &token).await,
        StatusCode::NOT_FOUND,
        "a failed completion delete must NOT forget the tunnel state"
    );
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::OK, "the Node object survives");

    // A later confirmed DELETE (the object is finalized: no finalizers left,
    // so this is the plain hard-delete path) drops the credential.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        relay_probe(r.clone(), "n-complete-fail", &token).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn plain_delete_failure_keeps_the_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-plain-fail", json!([])).await;
    let token = register_token(&r, "n-plain-fail").await;

    backend.reset(1, DeleteFault::Backend);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        relay_probe(r.clone(), "n-plain-fail", &token).await,
        StatusCode::NOT_FOUND,
        "a failed hard delete must NOT forget the tunnel state"
    );
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::OK, "the Node object survives");

    // Retrying succeeds and only now forgets the credential.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        relay_probe(r.clone(), "n-plain-fail", &token).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn orphan_delete_failure_keeps_the_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-orphan-fail", json!([])).await;
    let token = register_token(&r, "n-orphan-fail").await;
    // An EXPLICIT RV keeps the immediate-409 contract on a CAS loss (an
    // unconditional Orphan DELETE re-decides from a fresh read instead, see
    // `delete_cas_retries.rs`); either way the credential must survive.
    let rv = rv_of(&r, &path).await.to_string();

    backend.reset(1, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, Some(&rv), Some("Orphan")).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        relay_probe(r.clone(), "n-orphan-fail", &token).await,
        StatusCode::NOT_FOUND,
        "a failed orphan delete must NOT forget the tunnel state"
    );
    let live = get(&r, &path).await;
    assert!(
        live.pointer("/metadata/annotations/init-pro.io/deletion-propagation")
            .is_none(),
        "the marker was rolled back"
    );

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        relay_probe(r.clone(), "n-orphan-fail", &token).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn successful_orphan_delete_forgets_the_tunnel_credential() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-orphan-ok", json!([])).await;
    let token = register_token(&r, "n-orphan-ok").await;

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["metadata"]["annotations"]["init-pro.io/deletion-propagation"],
        json!("Orphan")
    );
    assert_eq!(
        relay_probe(r.clone(), "n-orphan-ok", &token).await,
        StatusCode::UNAUTHORIZED,
        "a confirmed orphan hard delete forgets the tunnel state"
    );
}
