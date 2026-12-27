//! Second-round APIServer review (P2): a DELETE without a caller
//! `?resourceVersion=` never issues an unconditional storage delete
//! (`delete(key, None)`). Every attempt is a fresh read whose revision is
//! the CAS revision of the write; a concurrent write that wins the CAS (a
//! finalizer added, an Orphan marker left by a racing delete, a plain
//! revision bump) makes the DELETE re-read and RE-DECIDE the mode on the
//! newest object, bounded. An explicit caller RV keeps the upstream
//! contract (a CAS loss after the matched read is an immediate `409`, zero
//! further writes); an exhausted budget is a `409 Conflict` and the object
//! survives -- never a blind unconditional delete.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete, get, register_token, relay_probe, rv_of, seed_cm, seed_node, send, DeleteFault,
    DeleteFaultBackend,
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

#[tokio::test]
async fn plain_delete_without_rv_cas_on_the_fresh_read_never_none() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-cas-fresh", json!([])).await;
    let rv = rv_of(&r, &path).await;
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        backend.delete_revisions(),
        vec![Some(rv)],
        "CAS on the read revision"
    );
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn concurrent_refinalize_re_decides_into_a_soft_delete() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-refinalize", json!([])).await;
    let token = register_token(&r, "n-refinalize").await;
    let rv = rv_of(&r, &path).await;

    backend.reset(1, DeleteFault::Refinalize);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body["metadata"]["deletionTimestamp"].is_string(),
        "soft delete after re-deciding"
    );
    assert_eq!(body["metadata"]["finalizers"], json!(["re-added"]));
    // First attempt: CAS delete on rv (lost); re-read rv+1 -> finalizers ->
    // stamp write CAS on rv+1.
    assert_eq!(backend.delete_revisions(), vec![Some(rv)]);
    assert_eq!(backend.update_revisions(), vec![Some(rv + 1)]);
    let live = get(&r, &path).await;
    assert_eq!(live["metadata"]["finalizers"], json!(["re-added"]));
    assert_eq!(
        relay_probe(r.clone(), "n-refinalize", &token).await,
        StatusCode::NOT_FOUND,
        "a soft delete keeps the tunnel credential"
    );
}

#[tokio::test]
async fn concurrent_bump_retries_on_the_fresh_revision() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-bump", json!([])).await;
    let token = register_token(&r, "n-bump").await;
    let rv = rv_of(&r, &path).await;

    backend.reset(1, DeleteFault::Bump);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(backend.delete_revisions(), vec![Some(rv), Some(rv + 1)]);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        relay_probe(r.clone(), "n-bump", &token).await,
        StatusCode::UNAUTHORIZED,
        "the confirmed delete forgets the tunnel credential"
    );
}

#[tokio::test]
async fn persistent_conflict_exhausts_the_budget_without_an_unconditional_delete() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-persist", json!([])).await;
    let token = register_token(&r, "n-persist").await;

    backend.reset(usize::MAX, DeleteFault::Bump);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    let deletes = backend.delete_revisions();
    assert_eq!(
        deletes.len(),
        4,
        "one initial attempt + three retries: {deletes:?}"
    );
    assert!(
        deletes.iter().all(|rev| rev.is_some()),
        "every delete was a CAS on a fresh revision: {deletes:?}"
    );
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);
    assert_eq!(
        relay_probe(r.clone(), "n-persist", &token).await,
        StatusCode::NOT_FOUND,
        "a failed delete keeps the tunnel credential"
    );
}

#[tokio::test]
async fn explicit_rv_cas_loss_is_an_immediate_409() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-explicit", json!([])).await;
    let rv = rv_of(&r, &path).await;

    backend.reset(1, DeleteFault::Bump);
    let (st, body) = delete(r.clone(), &path, Some(&rv.to_string()), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        backend.delete_revisions(),
        vec![Some(rv)],
        "no replay on an unseen revision"
    );
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn soft_delete_stamp_cas_loss_replays_only_without_an_rv() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-soft-race", json!(["x/y"])).await;
    let rv = rv_of(&r, &path).await;

    // Explicit RV: the stamp write loses its CAS -> immediate 409, no stamp.
    backend.reset(0, DeleteFault::Conflict);
    backend.fail_update_at(1);
    let (st, body) = delete(r.clone(), &path, Some(&rv.to_string()), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.update_revisions(), vec![Some(rv)]);
    assert!(get(&r, &path).await["metadata"]
        .get("deletionTimestamp")
        .is_none());

    // No RV: re-read, still finalizers -> stamp on the fresh revision.
    let rv2 = rv_of(&r, &path).await;
    assert_ne!(rv, rv2);
    backend.reset(0, DeleteFault::Conflict);
    backend.fail_update_at(1);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(backend.update_revisions(), vec![Some(rv2), Some(rv2 + 1)]);
    assert!(get(&r, &path).await["metadata"]["deletionTimestamp"].is_string());
}

#[tokio::test]
async fn orphan_delete_without_rv_re_decides_after_rolling_the_marker_back() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-orphan-retry", json!([])).await;
    let token = register_token(&r, "n-orphan-retry").await;
    let rv = rv_of(&r, &path).await;

    backend.reset(1, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        marker_of(&body).as_deref(),
        Some("Orphan"),
        "the event carries the marker"
    );
    // marker (rv) -> delete lost (rv+1) -> rollback (rv+1) -> re-decide:
    // re-mark (rv+2) -> delete (rv+3).
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv), Some(rv + 1), Some(rv + 2)]
    );
    assert_eq!(backend.delete_revisions(), vec![Some(rv + 1), Some(rv + 3)]);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        relay_probe(r.clone(), "n-orphan-retry", &token).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn plain_delete_strips_a_marker_a_racing_orphan_delete_left() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-marked-race", json!([])).await;
    let rv = rv_of(&r, &path).await;

    // The lost delete raced an Orphan DELETE that marked the object: the
    // re-decided plain delete must strip the marker BEFORE deleting, so its
    // event never claims Orphan propagation.
    backend.reset(1, DeleteFault::MarkOrphan);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        marker_of(&body),
        None,
        "the plain delete's event is not Orphan-marked"
    );
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv + 1)],
        "marker strip CAS"
    );
    assert_eq!(backend.delete_revisions(), vec![Some(rv), Some(rv + 2)]);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn orphan_delete_does_not_rewrite_a_marker_already_on_the_object() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-orphan-existing", json!([])).await;
    // A marker already on the live object (e.g. left by a racing Orphan
    // DELETE whose own delete is still in flight) is not rewritten: the
    // delete CASes straight on the revision that carries it.
    // (Planted straight in storage: the marker is server-owned, a PUT that
    // introduces it through the API is a 400 -- `orphan_marker_preserve`.)
    let planted = backend
        .plant_marker(&storage::Key::new(
            "",
            "configmaps",
            "default",
            "cm-orphan-existing",
        ))
        .await;
    let rv = rv_of(&r, &path).await;
    assert_eq!(rv, planted);
    assert_eq!(marker_of(&get(&r, &path).await).as_deref(), Some("Orphan"));
    backend.reset(0, DeleteFault::Conflict);
    assert_eq!(backend.update_revisions(), Vec::<Option<u64>>::new());

    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(marker_of(&body).as_deref(), Some("Orphan"));
    assert_eq!(
        backend.update_revisions(),
        Vec::<Option<u64>>::new(),
        "no marker rewrite"
    );
    assert_eq!(backend.delete_revisions(), vec![Some(rv)]);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn orphan_delete_racing_another_orphan_delete_converges_marked() {
    // A lost delete raced a concurrent write that itself put the Orphan
    // marker on the object: the rollback removes it, the re-decide re-marks
    // (still Orphan) and the delete succeeds carrying the marker.
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-orphan-marked-race", json!([])).await;
    let rv = rv_of(&r, &path).await;
    backend.reset(1, DeleteFault::MarkOrphan);
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(marker_of(&body).as_deref(), Some("Orphan"));
    // mark (rv -> rv+1) -> delete lost while the racing Orphan DELETE
    // re-marks (rv+1 -> rv+2) -> rollback strips (rv+2 -> rv+3) -> re-decide:
    // re-mark (rv+3 -> rv+4) -> delete (rv+4).
    assert_eq!(
        backend.update_revisions(),
        vec![Some(rv), Some(rv + 2), Some(rv + 3)],
        "mark, rollback, re-mark"
    );
    assert_eq!(backend.delete_revisions(), vec![Some(rv + 1), Some(rv + 4)]);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn object_vanishing_mid_delete_is_an_idempotent_404() {
    // Stamp write: the object is deleted between the read and the write ->
    // the update answers NotFound -> 404 (idempotent) and the Node's tunnel
    // state dies with the confirmed-gone object.
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-vanish-write", json!(["x/y"])).await;
    let token = register_token(&r, "n-vanish-write").await;
    backend.reset(0, DeleteFault::Conflict);
    backend.update_deletes_at(1);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["reason"], "NotFound");
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        relay_probe(r.clone(), "n-vanish-write", &token).await,
        StatusCode::UNAUTHORIZED
    );

    // Hard delete: the object is removed between the read and the CAS delete
    // -> `Ok(None)` -> 404 (idempotent).
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-vanish-delete", json!([])).await;
    let token = register_token(&r, "n-vanish-delete").await;
    backend.reset(1, DeleteFault::Vanish);
    let (st, body) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        relay_probe(r.clone(), "n-vanish-delete", &token).await,
        StatusCode::UNAUTHORIZED
    );

    // Already absent at the first read: 404, and no write is attempted.
    let (backend, r) = fresh();
    let (st, body) = delete(r.clone(), "/api/v1/nodes/n-never-there", None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(backend.counts(), (1, 0, 0));
}
