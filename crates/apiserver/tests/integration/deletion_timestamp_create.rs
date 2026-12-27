//! Second-round APIServer review (P1), create side: `POST` admission for
//! the SERVER-OWNED termination state (`metadata.deletionTimestamp`,
//! `metadata.finalizers`); the update-side (PUT / PATCH) guard lives in
//! `deletion_timestamp_guard.rs`. A create may not carry a stamp and a
//! malformed finalizer list is rejected BEFORE any storage access (`400`,
//! zero reads / writes). `deletionTimestamp: null` is the JSON zero value
//! (never a stamp): dropped, never persisted.
//!
//! Recorded upstream-subset divergence: a POST carrying a stamp answers
//! `400 BadRequest` here (upstream `BeforeCreate` silently clears it).

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{app, json_body, send, DeleteFault, DeleteFaultBackend};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

const CM: &str = "/api/v1/namespaces/default/configmaps";
const TS: &str = "2026-01-01T00:00:00Z";

fn cm(metadata: Value) -> Value {
    json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": metadata, "data": {"k": "v"}})
}

async fn post(r: &axum::Router, body: &Value) -> (StatusCode, Value) {
    send(r.clone(), "POST", CM, json_body(body)).await
}

/// The raw stored blob (what the storage layer really holds).
async fn raw(backend: &DeleteFaultBackend, name: &str) -> Value {
    backend
        .raw(&storage::Key::new("", "configmaps", "default", name))
        .await
        .expect("raw blob")
}

#[tokio::test]
async fn post_with_a_stamp_is_rejected_and_null_is_dropped() {
    let (backend, r) = fresh();
    let (st, body) = post(
        &r,
        &cm(json!({"name": "cm-stamped", "deletionTimestamp": TS})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "BadRequest");
    assert_eq!(
        backend.counts(),
        (0, 0, 0),
        "rejected before any storage access"
    );

    // The JSON zero value is not a stamp: created, and never persisted.
    let (st, body) = post(
        &r,
        &cm(json!({"name": "cm-null", "deletionTimestamp": null})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    assert!(body["metadata"].get("deletionTimestamp").is_none());
    assert!(raw(&backend, "cm-null").await["metadata"]
        .get("deletionTimestamp")
        .is_none());
}

#[tokio::test]
async fn post_with_malformed_finalizers_is_rejected() {
    let (backend, r) = fresh();
    for bad in [json!("example.com/hold"), json!([1]), json!({"a": "b"})] {
        let (st, body) = post(&r, &cm(json!({"name": "cm-bad", "finalizers": bad}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    assert_eq!(backend.counts(), (0, 0, 0));
    // Well-formed finalizers still create (and gate the delete).
    let (st, _) = post(&r, &cm(json!({"name": "cm-ok", "finalizers": ["a/b"]}))).await;
    assert_eq!(st, StatusCode::CREATED);
}
