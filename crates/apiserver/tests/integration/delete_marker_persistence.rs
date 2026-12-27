//! Second-round APIServer review (P2 / fail-open / dry-run):
//!
//!  - `DELETE ?propagationPolicy=Orphan` on a finalizer-gated object
//!    persists the Orphan propagation marker WITH the soft-delete stamp (one
//!    CAS write); the terminal delete a finalizer completion performs later
//!    (any writer emptying the finalizers) removes an object that still
//!    carries the marker, so the emitted DELETE event tells the GC to orphan
//!    the dependents. An already-stamped object gets the marker back-filled
//!    safely (idempotent repeat, stamp untouched).
//!  - fail closed: a body whose `metadata.annotations` cannot hold the marker
//!    is a `422 Invalid` with ZERO writes (never a silent no-op success); a
//!    backend that loses the marker/stamp on the write is detected by the
//!    post-write verification, rolled back and answered `500` -- the object
//!    survives unstamped, the tunnel credential too.
//!  - `?dryRun=All` projects the answer (soft-delete stamp / marker, fresh
//!    RV) with ZERO writes and no tunnel-state change; any other dry-run
//!    value is a `400` before any read.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete, delete_q, get, json_body, raw_key, register_token, relay_probe, rv_of, seed_cm,
    seed_node, send, DeleteFault, DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

const MARKER: &str = "init-pro.io/deletion-propagation";

fn marker_of(v: &Value) -> Option<String> {
    v.pointer("/metadata/annotations")
        .and_then(|a| a.get(MARKER))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Empty the finalizers through a PUT of the GET body (the completion flow).
async fn complete(r: &axum::Router, path: &str) -> StatusCode {
    let mut live = get(r, path).await;
    live["metadata"]["finalizers"] = json!([]);
    send(r.clone(), "PUT", path, json_body(&live)).await.0
}

#[tokio::test]
async fn orphan_soft_delete_persists_the_marker_with_the_stamp() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-soft-orphan", json!(["example.com/hold"])).await;
    let token = register_token(&r, "n-soft-orphan").await;
    let rv = rv_of(&r, &path).await;

    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body["metadata"]["deletionTimestamp"].is_string(),
        "soft delete"
    );
    assert_eq!(
        marker_of(&body).as_deref(),
        Some("Orphan"),
        "marker persisted with the stamp"
    );
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv)],
        "ONE CAS write for stamp + marker"
    );
    assert_eq!(
        backend.counts().2,
        0,
        "no hard delete while finalizers remain"
    );
    let blob = raw_key(&backend, "", "nodes", "", "n-soft-orphan").await;
    assert_eq!(marker_of(&blob).as_deref(), Some("Orphan"));
    assert!(blob["metadata"]["deletionTimestamp"].is_string());
    assert_eq!(
        relay_probe(r.clone(), "n-soft-orphan", &token).await,
        StatusCode::NOT_FOUND,
        "the soft delete keeps the credential"
    );

    // A finalizer completion (plain PUT, no Orphan knowledge) removes an
    // object that STILL carries the marker: the event tells the GC to orphan.
    let rv2 = rv_of(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);
    assert_eq!(complete(&r, &path).await, StatusCode::OK);
    assert_eq!(
        backend.delete_revisions(),
        vec![Some(rv2 + 1)],
        "terminal CAS, never None"
    );
    let prev = backend.deleted_prev();
    assert_eq!(prev.len(), 1);
    assert_eq!(
        marker_of(&prev[0]).as_deref(),
        Some("Orphan"),
        "the terminal delete keeps the marker"
    );
    assert!(prev[0]["metadata"]["deletionTimestamp"].is_string());
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        relay_probe(r.clone(), "n-soft-orphan", &token).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn orphan_delete_on_an_already_stamped_object_backfills_the_marker() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-backfill", json!(["example.com/hold"])).await;
    let (st, soft) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{soft}");
    let ts = soft["metadata"]["deletionTimestamp"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(marker_of(&soft), None);
    let rv = rv_of(&r, &path).await;
    // The soft-delete stamp above is itself one recorded update: clear the
    // ledger so only the Orphan DELETE's writes are asserted below.
    backend.reset(0, DeleteFault::Conflict);

    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["metadata"]["deletionTimestamp"],
        json!(ts),
        "stamp untouched"
    );
    assert_eq!(
        marker_of(&body).as_deref(),
        Some("Orphan"),
        "marker back-filled"
    );
    assert_eq!(backend.update_revisions(), vec![Some(rv)], "one CAS write");
    assert_eq!(
        backend.counts().2,
        0,
        "finalizers still gate the hard delete"
    );

    // Idempotent repeat: no further write.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(backend.counts(), (1, 0, 0));
    assert_eq!(marker_of(&body).as_deref(), Some("Orphan"));

    // The completion delete carries the marker.
    backend.reset(0, DeleteFault::Conflict);
    assert_eq!(complete(&r, &path).await, StatusCode::OK);
    assert_eq!(
        marker_of(&backend.deleted_prev()[0]).as_deref(),
        Some("Orphan")
    );
}

#[tokio::test]
async fn unrepresentable_annotations_fail_closed_with_422() {
    let (backend, r) = fresh();
    // Soft delete with Orphan: `annotations` is a string -> the marker
    // cannot be written -> 422, ZERO writes, object untouched.
    let cm = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm-bad-ann", "namespace": "default",
                     "finalizers": ["x/y"], "annotations": "not-an-object"},
        "data": {"k": "v"}
    });
    let (st, body) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let path = "/api/v1/namespaces/default/configmaps/cm-bad-ann";
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "Invalid");
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
    let live = get(&r, path).await;
    assert!(
        live["metadata"].get("deletionTimestamp").is_none(),
        "never a partial stamp"
    );

    // Orphan hard delete on a finalizer-less object with the same malformed
    // annotations: 422 instead of a marker-less hard delete.
    let cm = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm-bad-ann-2", "namespace": "default", "annotations": "not-an-object"},
        "data": {"k": "v"}
    });
    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm),
    )
    .await;
    let path = "/api/v1/namespaces/default/configmaps/cm-bad-ann-2";
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(backend.counts(), (1, 0, 0));
    assert_eq!(send(r.clone(), "GET", path, None).await.0, StatusCode::OK);

    // A default DELETE of the finalizer-gated object still soft-deletes
    // (no marker needed) -- the stamp itself is representable.
    let path = "/api/v1/namespaces/default/configmaps/cm-bad-ann";
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body["metadata"]["deletionTimestamp"].is_string());
}

#[tokio::test]
async fn marker_lost_by_the_backend_rolls_the_soft_delete_back_with_500() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-lost-marker", json!(["x/y"])).await;
    let token = register_token(&r, "n-lost-marker").await;
    let rv = rv_of(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);
    backend.strip_marker_on_update();

    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["reason"], "InternalError");
    // stamp+marker write (rv), rollback on its revision (rv+1): the object is
    // exactly as before -- unstamped, no marker.
    assert_eq!(backend.update_revisions(), vec![Some(rv), Some(rv + 1)]);
    let live = get(&r, &path).await;
    assert!(
        live["metadata"].get("deletionTimestamp").is_none(),
        "rolled back"
    );
    assert_eq!(marker_of(&live), None);
    assert_eq!(live["metadata"]["finalizers"], json!(["x/y"]));
    assert_eq!(
        relay_probe(r.clone(), "n-lost-marker", &token).await,
        StatusCode::NOT_FOUND
    );

    // Once the backend behaves, the same request succeeds.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(marker_of(&body).as_deref(), Some("Orphan"));
}

#[tokio::test]
async fn marker_lost_by_the_backend_aborts_the_orphan_hard_delete_with_500() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-lost-hard", json!([])).await;
    let token = register_token(&r, "n-lost-hard").await;
    let rv = rv_of(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);
    backend.strip_marker_on_update();

    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        backend.counts().2,
        0,
        "a marker-less hard delete is never attempted"
    );
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv), Some(rv + 1)],
        "marker write + rollback"
    );
    let live = get(&r, &path).await;
    assert_eq!(marker_of(&live), None);
    assert_eq!(live["metadata"].get("deletionTimestamp"), None);
    assert_eq!(
        relay_probe(r.clone(), "n-lost-hard", &token).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn dry_run_projects_the_answer_with_zero_writes() {
    let (backend, r) = fresh();
    // Plain object: 200 + the object, nothing deleted.
    let path = seed_cm(&r, "cm-dry", json!([])).await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=All").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "ConfigMap");
    assert!(body["metadata"].get("deletionTimestamp").is_none());
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes/deletes");
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);

    // Finalizer-gated Node: the body shows the soft-delete stamp (and the
    // Orphan marker when asked), the STORED object is untouched and the
    // tunnel credential survives.
    let path = seed_node(&r, "n-dry", json!(["x/y"])).await;
    let token = register_token(&r, "n-dry").await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=All&propagationPolicy=Orphan").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body["metadata"]["deletionTimestamp"].is_string(),
        "projected stamp"
    );
    assert_eq!(
        marker_of(&body).as_deref(),
        Some("Orphan"),
        "projected marker"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes/deletes");
    let live = get(&r, &path).await;
    assert!(
        live["metadata"].get("deletionTimestamp").is_none(),
        "nothing stamped"
    );
    assert_eq!(marker_of(&live), None);
    assert_eq!(
        relay_probe(r.clone(), "n-dry", &token).await,
        StatusCode::NOT_FOUND
    );

    // An unsupported mode is a 400 before any read.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=Foo").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "Invalid");
    assert_eq!(backend.counts(), (0, 0, 0));
    let (st, _) = delete_q(r.clone(), &path, "dryRun=").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // The RV precondition still applies under dry-run: stale -> 409, zero writes.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=All&resourceVersion=1").await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts(), (1, 0, 0));
    // A malformed RV still wins over dry-run (400, zero reads).
    let (st, _) = delete_q(r.clone(), &path, "dryRun=All&resourceVersion=abc").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
