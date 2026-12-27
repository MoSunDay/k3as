//! Review regression: a PUT WITHOUT `metadata.resourceVersion` used to pass
//! `if_revision = None` to storage -- a BLIND write that overwrote whatever
//! landed between the read (which passed every guard: the uid fence, the
//! stamp restoration, the finalizer guard) and the write. The CAS revision
//! is now the revision of that read (never `None`), so a lost race is the
//! exact storage `409 Conflict` with ZERO writes -- a concurrent soft-delete
//! stamp survives, a delete + recreate keeps its new incarnation.
//!
//! Fault injection: `put_cas_support::InterleaveBackend` performs the
//! concurrent side effect on the inner store right before the apiserver's
//! `update` is delegated, and records the CAS revision the apiserver passed.

use crate::delete_fault_support;
use crate::put_cas_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

use delete_fault_support::{app, get, json_body, rv_of, seed_cm, send};
use put_cas_support::{Interleave, InterleaveBackend, RECREATED_UID};

fn fresh() -> (Arc<InterleaveBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(InterleaveBackend::new(inner));
    (backend.clone(), app(backend))
}

fn key(name: &str) -> Key {
    Key::new("", "configmaps", "default", name)
}

/// The live object with new data and NO `metadata.resourceVersion` (an
/// RV-less replace; the uid fence stays in the body).
async fn rv_less_body(r: &axum::Router, path: &str) -> Value {
    let mut body = get(r, path).await;
    body["metadata"]
        .as_object_mut()
        .expect("metadata object")
        .remove("resourceVersion");
    body["data"]["base"] = json!("2");
    body
}

async fn put(r: &axum::Router, path: &str, body: &Value) -> (StatusCode, Value) {
    send(r.clone(), "PUT", path, json_body(body)).await
}

fn assert_conflict(st: StatusCode, body: &Value) {
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict", "{body}");
}

#[tokio::test]
async fn rv_less_put_is_a_cas_on_the_revision_of_the_read() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-cas-plain", json!([])).await;
    let rv = rv_of(&r, &path).await;

    let (st, body) = put(&r, &path, &rv_less_body(&r, &path).await).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["base"], "2");
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv)],
        "an RV-less PUT must CAS on the read revision, never None"
    );
    assert_eq!(rv_of(&r, &path).await, rv + 1, "exactly one write");
}

#[tokio::test]
async fn rv_less_put_loses_to_a_concurrent_soft_delete_stamp() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-cas-stamp", json!([])).await;
    let rv = rv_of(&r, &path).await;
    let body = rv_less_body(&r, &path).await;

    // A concurrent DELETE stamps the object after the apiserver's read.
    backend.arm(Interleave::Stamp);
    let (st, resp) = put(&r, &path, &body).await;
    assert_conflict(st, &resp);
    assert_eq!(backend.interleaves(), 1);
    assert_eq!(backend.update_revisions(), vec![Some(rv)]);

    // The blind write would have cleared the stamp and replaced the data.
    let live = get(&r, &path).await;
    assert!(
        live["metadata"]["deletionTimestamp"].is_string(),
        "the concurrent stamp must survive: {live}"
    );
    assert_eq!(live["data"]["base"], "1", "the body must not be written");
    assert_eq!(
        rv_of(&r, &path).await,
        rv + 1,
        "only the concurrent write landed"
    );
}

#[tokio::test]
async fn rv_less_put_loses_to_a_concurrent_delete_and_recreate() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-cas-recreate", json!([])).await;
    let rv = rv_of(&r, &path).await;
    let body = rv_less_body(&r, &path).await;

    backend.arm(Interleave::Recreate);
    let (st, resp) = put(&r, &path, &body).await;
    assert_conflict(st, &resp);
    assert_eq!(backend.update_revisions(), vec![Some(rv)]);

    // The NEW incarnation (new uid, new data) must be intact -- the stale
    // body must neither clobber its data nor carry the dead uid over it.
    let live = get(&r, &path).await;
    assert_eq!(live["metadata"]["uid"], RECREATED_UID, "{live}");
    assert_eq!(live["data"]["base"], "recreated", "{live}");
    let raw = backend.raw(&key("cm-cas-recreate")).await.expect("present");
    assert_eq!(raw["metadata"]["uid"], RECREATED_UID);
    assert_eq!(raw["data"]["base"], "recreated");
}

#[tokio::test]
async fn rv_less_put_loses_to_a_mere_revision_bump() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-cas-bump", json!([])).await;
    let rv = rv_of(&r, &path).await;
    let body = rv_less_body(&r, &path).await;

    backend.arm(Interleave::Bump);
    let (st, resp) = put(&r, &path, &body).await;
    assert_conflict(st, &resp);
    assert_eq!(backend.update_revisions(), vec![Some(rv)]);
    assert_eq!(get(&r, &path).await["data"]["base"], "1");
}

#[tokio::test]
async fn explicit_rv_put_is_enforced_before_any_write() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-cas-explicit", json!([])).await;
    let stale = rv_of(&r, &path).await;

    let (st, body) = put(&r, &path, &rv_less_body(&r, &path).await).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    backend.reset();

    // The old RV is now stale: 409 from the precondition check, no write.
    let mut body = rv_less_body(&r, &path).await;
    body["metadata"]["resourceVersion"] = json!(stale.to_string());
    let (st, resp) = put(&r, &path, &body).await;
    assert_conflict(st, &resp);
    assert!(
        backend.update_revisions().is_empty(),
        "a stale explicit RV must not reach storage"
    );
    assert_eq!(get(&r, &path).await["data"]["base"], "2");
}
