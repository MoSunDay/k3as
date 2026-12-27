//! Second-round APIServer review (P1): `metadata.deletionTimestamp` and
//! `metadata.finalizers` are SERVER-OWNED termination state. A client write
//! (the create side in `deletion_timestamp_create.rs`; PUT / PATCH here) may
//! not add a stamp, clear or alter a terminating object's stamp, add a
//! finalizer to a terminating object, or persist a malformed finalizer list.
//! `deletionTimestamp: null` is the JSON zero value (never a stamp). The RV
//! is wire-only (strictly typed, stripped before the raw write); the
//! `metadata.uid` fence is covered by `uid_fence.rs`.
//!
//! Contract under test:
//!  - illegal ADD -> `400 BadRequest`; illegal CHANGE / finalizer added to a
//!    terminating object / uid rewrite -> `409 Conflict`; ZERO writes;
//!  - omitted / `null` stamp on a terminating object -> the stored stamp is
//!    RESTORED into the persisted body (200, never an error: real clients
//!    round-trip a GET body whose stamp they do not own);
//!  - a same stamp round-trips unchanged.
//!
//! Recorded upstream-subset divergences: a POST carrying a stamp answers
//! `400` here (upstream `BeforeCreate` silently clears it); a finalizer added
//! to a terminating object answers `409` (upstream `422 Invalid`).

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, get, json_body, rv_of, seed_cm, send, DeleteFault, DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

const TS: &str = "2026-01-01T00:00:00Z";

/// A terminating ConfigMap (soft-deleted through the API) and its path.
async fn terminating(r: &axum::Router, name: &str) -> (String, String) {
    let path = seed_cm(r, name, json!(["example.com/hold"])).await;
    let (st, body) = send(r.clone(), "DELETE", &path, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let ts = body["metadata"]["deletionTimestamp"]
        .as_str()
        .unwrap()
        .to_string();
    (path, ts)
}

async fn raw(backend: &DeleteFaultBackend, name: &str) -> Value {
    backend
        .raw(&storage::Key::new("", "configmaps", "default", name))
        .await
        .expect("raw blob")
}

fn merge_patch(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some((
        "application/merge-patch+json",
        serde_json::to_vec(v).unwrap(),
    ))
}

fn json_patch(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some((
        "application/json-patch+json",
        serde_json::to_vec(v).unwrap(),
    ))
}

// ---------------------------------------------------------------------------
// PUT
// ---------------------------------------------------------------------------

#[tokio::test]
async fn put_cannot_add_a_stamp_to_a_live_object() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-put-add", json!([])).await;
    let mut live = get(&r, &path).await;
    live["metadata"]["deletionTimestamp"] = json!(TS);
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(backend.counts().1, 0, "zero writes");
    assert!(get(&r, &path).await["metadata"]
        .get("deletionTimestamp")
        .is_none());
}

#[tokio::test]
async fn put_on_a_terminating_object_restores_an_omitted_or_null_stamp() {
    let (backend, r) = fresh();
    let (path, ts) = terminating(&r, "cm-put-restore").await;

    // Omitted stamp (a client that rebuilt the body from its own spec).
    let mut live = get(&r, &path).await;
    live["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("deletionTimestamp");
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["metadata"]["deletionTimestamp"],
        json!(ts),
        "stamp restored"
    );

    // Explicit null stamp.
    let mut live = get(&r, &path).await;
    live["metadata"]["deletionTimestamp"] = Value::Null;
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["deletionTimestamp"], json!(ts));

    // The raw blob carries the stamp and NO wire-only RV.
    let blob = raw(&backend, "cm-put-restore").await;
    assert_eq!(blob["metadata"]["deletionTimestamp"], json!(ts));
    assert!(
        blob["metadata"].get("resourceVersion").is_none(),
        "RV stripped"
    );
    // The object is still terminating (finalizers untouched).
    assert_eq!(blob["metadata"]["finalizers"], json!(["example.com/hold"]));
}

#[tokio::test]
async fn put_cannot_change_a_terminating_objects_stamp() {
    let (backend, r) = fresh();
    let (path, ts) = terminating(&r, "cm-put-change").await;
    let mut live = get(&r, &path).await;
    live["metadata"]["deletionTimestamp"] = json!("2030-06-06T06:06:06Z");
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(backend.counts().1, 0, "zero writes");
    assert_eq!(
        get(&r, &path).await["metadata"]["deletionTimestamp"],
        json!(ts)
    );

    // The SAME stamp round-trips (the real-client flow).
    let mut live = get(&r, &path).await;
    live["data"] = json!({"k": "edited"});
    let (st, _) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn put_cannot_add_a_finalizer_to_a_terminating_object() {
    let (backend, r) = fresh();
    let (path, _) = terminating(&r, "cm-put-fin").await;
    let mut live = get(&r, &path).await;
    live["metadata"]["finalizers"] = json!(["example.com/hold", "example.com/late"]);
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts().1, 0, "zero writes");
    // Removing one (the completion direction) is allowed.
    let mut live = get(&r, &path).await;
    live["metadata"]["finalizers"] = json!([]);
    let (st, _) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn put_with_malformed_finalizers_is_400() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-put-bad-fin", json!([])).await;
    let mut live = get(&r, &path).await;
    live["metadata"]["finalizers"] = json!({"not": "a list"});
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        backend.counts().1,
        0,
        "zero writes (never persisted as 'no finalizers')"
    );
}

#[tokio::test]
async fn put_rv_is_strictly_typed_and_wire_only() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-put-rv", json!([])).await;
    let rv = rv_of(&r, &path).await;
    let mut live = get(&r, &path).await;
    live["metadata"]["resourceVersion"] = json!(12);
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "Invalid");
    assert_eq!(
        backend.counts(),
        (0, 0, 0),
        "rejected before any read or write"
    );

    // A matching RV is honoured and then stripped from the raw blob.
    let mut live = get(&r, &path).await;
    live["metadata"]["resourceVersion"] = json!(rv.to_string());
    let (st, _) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(raw(&backend, "cm-put-rv").await["metadata"]
        .get("resourceVersion")
        .is_none());
    assert_eq!(rv_of(&r, &path).await, rv + 1);

    // Stale RV -> the storage-shaped 409 with zero writes.
    let mut live = get(&r, &path).await;
    live["metadata"]["resourceVersion"] = json!(rv.to_string());
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
}

// ---------------------------------------------------------------------------
// PATCH
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patch_cannot_add_change_or_clear_the_stamp() {
    let (backend, r) = fresh();
    // Finalizer-gated from the start so the SAME object can be soft-deleted
    // below (the stamp guard is independent of the finalizer list).
    let path = seed_cm(&r, "cm-patch", json!(["example.com/hold"])).await;

    // Add on a live object -> 400, zero writes.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        merge_patch(&json!({"metadata": {"deletionTimestamp": TS}})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(backend.counts().1, 0);
    // Also through a JSON-Patch add.
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = send(
        r.clone(),
        "PATCH",
        &path,
        json_patch(&json!([{"op": "add", "path": "/metadata/deletionTimestamp", "value": TS}])),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Soft-delete, then try to change / remove the stamp.
    let (st, soft) = send(r.clone(), "DELETE", &path, None).await;
    assert_eq!(st, StatusCode::OK, "{soft}");
    let ts = soft["metadata"]["deletionTimestamp"]
        .as_str()
        .unwrap()
        .to_string();
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        merge_patch(&json!({"metadata": {"deletionTimestamp": "2030-01-01T00:00:00Z"}})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts().1, 0);

    // A JSON-Patch `remove` writes a body WITHOUT the stamp: the server
    // restores the stored one (200) -- resurrection is impossible.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        json_patch(&json!([{"op": "remove", "path": "/metadata/deletionTimestamp"}])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["deletionTimestamp"], json!(ts));
    assert_eq!(
        raw(&backend, "cm-patch").await["metadata"]["deletionTimestamp"],
        json!(ts)
    );

    // `null` through a merge patch is the zero value: restored as well.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        merge_patch(&json!({"metadata": {"deletionTimestamp": null, "labels": {"x": "1"}}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["deletionTimestamp"], json!(ts));
    assert_eq!(body["metadata"]["labels"]["x"], json!("1"));
}

#[tokio::test]
async fn patch_cannot_add_a_finalizer_to_a_terminating_object() {
    let (backend, r) = fresh();
    let (path, _) = terminating(&r, "cm-patch-fin").await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        json_patch(
            &json!([{"op": "add", "path": "/metadata/finalizers/-", "value": "example.com/late"}]),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts().1, 0);
    // Malformed -> 400.
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = send(
        r.clone(),
        "PATCH",
        &path,
        merge_patch(&json!({"metadata": {"finalizers": "nope"}})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(backend.counts().1, 0);
    // Removing it completes the delete (the existing finalizer flow).
    let (st, _) = send(
        r.clone(),
        "PATCH",
        &path,
        merge_patch(&json!({"metadata": {"finalizers": []}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND
    );
}
