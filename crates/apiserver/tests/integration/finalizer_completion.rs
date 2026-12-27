//! Review regression: the finalizer-completion terminal delete is a CAS on
//! the revision of the write that emptied the finalizers -- NEVER an
//! unconditional `delete(key, None)` -- and a Conflict re-reconciles against
//! the freshly read object (a re-added finalizer keeps the object alive; a
//! mere revision bump retries the delete on the new revision).
//!
//! Fault injection: `delete_fault_support::DeleteFaultBackend` fails the
//! first `delete` after performing a concurrent side effect (re-add a
//! finalizer / bump the revision) and records every CAS revision.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

use delete_fault_support::{
    app, get, json_body, rv_of, seed_cm, send, DeleteFault, DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    let router = app(backend.clone());
    (backend, router)
}

fn key(name: &str) -> Key {
    Key::new("", "configmaps", "default", name)
}

async fn soft_delete(r: &axum::Router, path: &str) {
    let (st, body) = send(r.clone(), "DELETE", path, None).await;
    assert_eq!(st, StatusCode::OK, "soft delete: {body}");
    assert!(body["metadata"]["deletionTimestamp"].is_string());
}

/// PUT the live object back with empty finalizers (the kubectl completion
/// flow); returns the wire response so the write RV can be read.
async fn empty_finalizers(r: &axum::Router, path: &str) -> (StatusCode, Value) {
    let mut live = get(r, path).await;
    live["metadata"]["finalizers"] = json!([]);
    send(r.clone(), "PUT", path, json_body(&live)).await
}

fn rv(body: &Value) -> u64 {
    body["metadata"]["resourceVersion"]
        .as_str()
        .expect("projected RV")
        .parse()
        .expect("numeric RV")
}

#[tokio::test]
async fn terminal_delete_cas_is_the_write_revision_never_none() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-fin-cas", json!(["x/y"])).await;
    soft_delete(&r, &path).await;

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = empty_finalizers(&r, &path).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let write_rv = rv(&body);
    assert_eq!(
        backend.delete_revisions(),
        vec![Some(write_rv)],
        "the terminal delete must CAS on the write revision, not None"
    );
    assert_eq!(backend.counts().2, 1, "exactly one terminal delete");
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "object removed on completion");
}

#[tokio::test]
async fn patch_emptying_finalizers_also_cas_deletes() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-fin-patch", json!(["x/y"])).await;
    soft_delete(&r, &path).await;
    let live_rv = rv_of(&r, &path).await;

    backend.reset(0, DeleteFault::Conflict);
    let patch = json!({"metadata": {"finalizers": [], "resourceVersion": live_rv.to_string()}});
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(backend.delete_revisions(), vec![Some(rv(&body))]);
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn concurrent_refinalize_aborts_the_terminal_delete() {
    let (backend, r) = fresh();
    let name = "cm-fin-readd";
    let path = seed_cm(&r, name, json!(["x/y"])).await;
    soft_delete(&r, &path).await;

    // The first terminal delete loses the CAS to a writer that re-adds a
    // finalizer: the object MUST survive (an unconditional delete would have
    // removed the newer, no-longer-finalized revision).
    backend.reset(1, DeleteFault::Refinalize);
    let (st, body) = empty_finalizers(&r, &path).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(backend.delete_revisions(), vec![Some(rv(&body))]);
    assert_eq!(backend.counts().2, 1, "no blind retry after the re-read");
    let live = get(&r, &path).await;
    assert_eq!(
        live["metadata"]["finalizers"],
        json!(["re-added"]),
        "the re-added finalizer keeps the object alive"
    );
    assert!(live["metadata"]["deletionTimestamp"].is_string());
    assert!(
        backend.raw(&key(name)).await.is_some(),
        "the stored object survived"
    );

    // A later completion (finalizers emptied again) still terminates it.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = empty_finalizers(&r, &path).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(backend.delete_revisions(), vec![Some(rv(&body))]);
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn concurrent_bump_retries_on_the_fresh_revision() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-fin-bump", json!(["x/y"])).await;
    soft_delete(&r, &path).await;

    // The first terminal delete loses the CAS to a writer that only bumped
    // the revision (still finalized): re-read + retry on the fresh RV.
    backend.reset(1, DeleteFault::Bump);
    let (st, body) = empty_finalizers(&r, &path).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let write_rv = rv(&body);
    assert_eq!(
        backend.delete_revisions(),
        vec![Some(write_rv), Some(write_rv + 1)],
        "retry carries the re-read revision"
    );
    assert_eq!(backend.counts().2, 2);
    let (st, _) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "retry completed the delete");
}

#[tokio::test]
async fn retry_budget_is_bounded_and_never_deletes_unconditionally() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-fin-budget", json!(["x/y"])).await;
    soft_delete(&r, &path).await;

    // Every delete attempt conflicts (a writer keeps bumping the revision):
    // the loop is bounded and every attempt carries a revision, never None.
    backend.reset(usize::MAX, DeleteFault::Bump);
    let (st, body) = empty_finalizers(&r, &path).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let revisions = backend.delete_revisions();
    assert!(
        revisions.len() >= 2 && revisions.len() <= 5,
        "{revisions:?}"
    );
    assert!(
        revisions.iter().all(Option::is_some),
        "no unconditional terminal delete: {revisions:?}"
    );
    let (st, live) = send(r.clone(), "GET", &path, None).await;
    assert_eq!(st, StatusCode::OK, "still finalized, still live");
    assert!(live["metadata"]["deletionTimestamp"].is_string());
}
