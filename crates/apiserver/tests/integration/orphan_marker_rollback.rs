//! Review regression: the Orphan DELETE marker update + hard delete are two
//! storage writes. A failed hard delete used to leave the LIVE object
//! carrying `init-pro.io/deletion-propagation=Orphan`, so a later default
//! DELETE emitted an Orphan-marked event and the GC orphaned dependents the
//! caller never asked to orphan (sticky, dangerous semantics).
//!
//! Covered:
//!  1. a Conflict / backend failure after the marker update rolls the marker
//!     back with a CAS write before the error is returned;
//!  2. the rollback itself races: a CAS conflict re-reads and retries on the
//!     fresh revision;
//!  3. a plain (default) DELETE of an object that still carries a stale
//!     marker strips it FIRST (CAS) and only then deletes, so the emitted
//!     DELETE event is never Orphan-marked by accident;
//!  4. an explicit Orphan DELETE honours the caller's `?resourceVersion=`
//!     (stale -> 409 with ZERO writes and no marker; matching -> 200 with
//!     the marker on the deleted object).

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

use delete_fault_support::{
    app, delete, get, rv_of, seed_cm, send, DeleteFault, DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    let router = app(backend.clone());
    (backend, router)
}

const MARKER: &str = "init-pro.io/deletion-propagation";

/// Storage key of one `default`-namespace ConfigMap.
fn key(name: &str) -> Key {
    Key::new("", "configmaps", "default", name)
}

/// True when the live object carries the Orphan marker.
fn marker_of(live: &Value) -> Option<String> {
    live.pointer("/metadata/annotations")
        .and_then(|a| a.get(MARKER))
        .and_then(Value::as_str)
        .map(str::to_string)
}

async fn assert_gone(r: &axum::Router, path: &str) {
    let (st, _) = send(r.clone(), "GET", path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "object must be gone");
}

#[tokio::test]
async fn orphan_hard_delete_conflict_rolls_back_the_marker() {
    let (backend, r) = fresh();
    let name = "cm-orphan-conflict";
    let path = seed_cm(&r, name, json!([])).await;
    let rv = rv_of(&r, &path).await;

    backend.reset(1, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, Some(&rv.to_string()), Some("Orphan")).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");

    // Rollback: the live object no longer claims Orphan propagation.
    let live = get(&r, &path).await;
    assert_eq!(
        marker_of(&live),
        None,
        "the temporary marker must be rolled back"
    );
    // CAS trail: marker update at rv, hard delete at rv+1 (failed),
    // rollback write at rv+1.
    assert_eq!(backend.update_revisions(), vec![Some(rv), Some(rv + 1)]);
    assert_eq!(backend.delete_revisions(), vec![Some(rv + 1)]);

    // Not sticky: a later default DELETE is a plain hard delete and its
    // response (the event payload) carries no marker.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        marker_of(&body),
        None,
        "default DELETE must not emit Orphan"
    );
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn orphan_hard_delete_backend_failure_rolls_back_the_marker() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-orphan-backend", json!([])).await;
    let rv = rv_of(&r, &path).await;

    backend.reset(1, DeleteFault::Backend);
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let live = get(&r, &path).await;
    assert_eq!(marker_of(&live), None, "marker rolled back after 500");
    assert_eq!(backend.update_revisions(), vec![Some(rv), Some(rv + 1)]);

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(marker_of(&body), None);
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn rollback_conflict_retries_on_the_fresh_revision() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-orphan-rollback-race", json!([])).await;
    let rv = rv_of(&r, &path).await;

    // Delete fails once; the FIRST rollback write (update call #2) also
    // conflicts against a revision bump, so the rollback must re-read and
    // retry on the fresh revision.
    backend.reset(1, DeleteFault::Conflict);
    backend.fail_update_at(2);
    let (st, body) = delete(r.clone(), &path, Some(&rv.to_string()), Some("Orphan")).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv), Some(rv + 1), Some(rv + 2)],
        "marker, failed rollback (rv+1), retried rollback (rv+2)"
    );
    let live = get(&r, &path).await;
    assert_eq!(marker_of(&live), None, "rollback retried and succeeded");
}

#[tokio::test]
async fn plain_delete_strips_a_stale_marker_before_deleting() {
    let (backend, r) = fresh();
    let name = "cm-orphan-stale";
    let path = seed_cm(&r, name, json!([])).await;
    // Simulate a leftover marker (e.g. a rollback that never got to run)
    // straight in storage -- the server-owned marker cannot be PUT through
    // the API any more (`orphan_marker_preserve`).
    let rv = backend.plant_marker(&key(name)).await;
    assert_eq!(rv_of(&r, &path).await, rv);
    assert_eq!(marker_of(&get(&r, &path).await).as_deref(), Some("Orphan"));

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        marker_of(&body),
        None,
        "the stale marker must be stripped from the deleted object"
    );
    // Strip write CAS on the read revision, then the delete CAS on the fresh
    // revision produced by the strip -- never an unconditional delete.
    assert_eq!(backend.update_revisions(), vec![Some(rv)]);
    assert_eq!(backend.delete_revisions(), vec![Some(rv + 1)]);
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn plain_delete_stale_marker_still_honours_the_request_rv() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-orphan-stale-rv", json!([])).await;
    let rv = backend.plant_marker(&key("cm-orphan-stale-rv")).await;
    assert_eq!(rv_of(&r, &path).await, rv);

    // Stale request RV: the strip write must conflict, zero deletes.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, Some(&(rv + 1).to_string()), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.delete_revisions(), Vec::<Option<u64>>::new());
    assert_eq!(marker_of(&get(&r, &path).await).as_deref(), Some("Orphan"));
}

#[tokio::test]
async fn orphan_delete_honours_the_request_rv() {
    let (backend, r) = fresh();
    let name = "cm-orphan-rv";
    let path = seed_cm(&r, name, json!([])).await;
    let rv1 = rv_of(&r, &path).await;
    // Bump the revision through a real write.
    let patch = json!({"data": {"bumped": "yes"}});
    let (st, _) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rv2 = rv_of(&r, &path).await;
    assert_ne!(rv1, rv2);

    // Stale RV -> 409, zero writes, no marker, object untouched.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, Some(&rv1.to_string()), Some("Orphan")).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts().1, 0, "zero writes on a stale orphan RV");
    assert_eq!(backend.counts().2, 0, "zero deletes on a stale orphan RV");
    let live = get(&r, &path).await;
    assert_eq!(marker_of(&live), None, "no marker written");
    assert_eq!(live["data"]["bumped"], "yes");

    // Matching RV -> 200, the deleted object carries the marker, and the
    // marker update was CAS'd on the caller's RV.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, Some(&rv2.to_string()), Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(marker_of(&body).as_deref(), Some("Orphan"));
    assert_eq!(backend.update_revisions(), vec![Some(rv2)]);
    assert_eq!(backend.delete_revisions(), vec![Some(rv2 + 1)]);
    assert_gone(&r, &path).await;
}
