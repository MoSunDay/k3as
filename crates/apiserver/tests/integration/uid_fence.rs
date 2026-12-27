//! Second-round APIServer review: the `metadata.uid` fence on the status
//! subresources (`PUT pods/<name>/status`, `PUT nodes/<name>/status`) and on
//! the object `PUT` (`PUT /<item>`).
//!
//! `metadata.uid` is immutable and server-assigned: a write that names a
//! DIFFERENT uid than the stored object belongs to a previous incarnation
//! (same name, recreated object / re-registered node) and must not land on
//! the new one -> `409 Conflict`, zero writes. An absent or empty uid is "no
//! opinion" (the kubelet's status stubs carry none) and a matching uid
//! round-trips -- the kubelet's GET-modify-PUT node heartbeat is unaffected.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{app, get, json_body, seed_cm, send, DeleteFault, DeleteFaultBackend};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

const OTHER_UID: &str = "00000000-dead-beef-0000-000000000000";

async fn status_put(r: &axum::Router, path: &str, metadata: Value) -> (StatusCode, Value) {
    let body = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": metadata,
        "status": {"phase": "Running"}
    });
    send(r.clone(), "PUT", path, json_body(&body)).await
}

#[tokio::test]
async fn pod_status_uid_fence() {
    let (backend, r) = fresh();
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": "p-uid", "namespace": "default"},
        "spec": {"containers": [{"name": "c", "image": "img"}]}
    });
    let (st, created) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/pods",
        json_body(&pod),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let uid = created["metadata"]["uid"].as_str().unwrap().to_string();
    let path = "/api/v1/namespaces/default/pods/p-uid/status";

    // A stale incarnation's uid -> 409, zero writes, status untouched.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = status_put(
        &r,
        path,
        json!({"name": "p-uid", "namespace": "default", "uid": OTHER_UID}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
    assert!(get(&r, "/api/v1/namespaces/default/pods/p-uid")
        .await
        .get("status")
        .is_none());

    // Matching uid -> 200; no uid (the kubelet stub) -> 200.
    let (st, body) = status_put(
        &r,
        path,
        json!({"name": "p-uid", "namespace": "default", "uid": uid}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"]["phase"], "Running");
    assert_eq!(
        body["metadata"]["uid"],
        json!(uid),
        "the stored uid is never rewritten"
    );
    let (st, _) = status_put(&r, path, json!({"name": "p-uid", "namespace": "default"})).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = status_put(&r, path, json!({"name": "p-uid", "uid": ""})).await;
    assert_eq!(st, StatusCode::OK, "an empty uid is no opinion");
}

#[tokio::test]
async fn node_status_uid_fence() {
    let (backend, r) = fresh();
    let node = json!({
        "apiVersion": "v1", "kind": "Node",
        "metadata": {"name": "n-uid"},
        "status": {"phase": "Pending"}
    });
    let (st, created) = send(r.clone(), "POST", "/api/v1/nodes", json_body(&node)).await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let uid = created["metadata"]["uid"].as_str().unwrap().to_string();
    let path = "/api/v1/nodes/n-uid/status";

    let body = json!({
        "apiVersion": "v1", "kind": "Node",
        "metadata": {"name": "n-uid", "uid": OTHER_UID},
        "status": {"phase": "Running"}
    });
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = send(r.clone(), "PUT", path, json_body(&body)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert_eq!(backend.counts(), (1, 0, 0));
    assert_eq!(
        get(&r, "/api/v1/nodes/n-uid").await["status"]["phase"],
        json!("Pending")
    );

    // The kubelet's GET-modify-PUT heartbeat (full object, matching uid).
    let mut live = get(&r, "/api/v1/nodes/n-uid").await;
    live["status"]["phase"] = json!("Running");
    let (st, resp) = send(r.clone(), "PUT", path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "Running");
    assert_eq!(resp["metadata"]["uid"], json!(uid));
}

#[tokio::test]
async fn object_put_uid_fence() {
    // The same fence on the object PUT (`PUT /<item>`): a body naming a
    // DIFFERENT uid than the stored object is a stale incarnation -> 409,
    // zero writes; a matching uid, or no uid at all (a hand-written
    // manifest), round-trips and the stored uid is never rewritten.
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-put-uid", json!([])).await;
    let mut live = get(&r, &path).await;
    let uid = live["metadata"]["uid"].as_str().unwrap().to_string();
    live["metadata"]["uid"] = json!(OTHER_UID);
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts().1, 0);
    // Matching uid, or no uid at all (a hand-written manifest), is fine.
    live["metadata"]["uid"] = json!(uid);
    assert_eq!(
        send(r.clone(), "PUT", &path, json_body(&live)).await.0,
        StatusCode::OK
    );
    // No uid at all (a hand-written manifest) is fine too. The body still
    // preconditions on the RV the previous PUT moved: re-read first.
    let mut fresh = get(&r, &path).await;
    fresh["metadata"].as_object_mut().unwrap().remove("uid");
    assert_eq!(
        send(r.clone(), "PUT", &path, json_body(&fresh)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        get(&r, &path).await["metadata"]["uid"],
        json!(uid),
        "the stored uid is never rewritten"
    );
}

#[tokio::test]
async fn stored_uid_survives_a_patch_and_an_apply_that_omit_it() {
    // `metadata.uid` is server-assigned: a JSON-Patch `remove` or an apply
    // whose config omits it may not blank the stored identity (the fence's
    // "no opinion" side), while a DIFFERENT uid through either path is 409.
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-uid-keep", json!([])).await;
    let uid = get(&r, &path).await["metadata"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        json_body_patch(&json!([{"op": "remove", "path": "/metadata/uid"}])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(get(&r, &path).await["metadata"]["uid"], json!(uid));

    backend.reset(0, DeleteFault::Conflict);
    let applied = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cm-uid-keep", "uid": OTHER_UID}, "data": {"base": "1"}});
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &format!("{path}?fieldManager=uid-mgr"),
        Some((
            "application/apply-patch+yaml",
            serde_json::to_vec(&applied).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(backend.counts().1, 0);

    backend.reset(0, DeleteFault::Conflict);
    let applied = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cm-uid-keep"}, "data": {"base": "1"}});
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &format!("{path}?fieldManager=uid-mgr"),
        Some((
            "application/apply-patch+yaml",
            serde_json::to_vec(&applied).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["uid"], json!(uid), "apply keeps the uid");
}

/// `application/json-patch+json` body helper.
fn json_body_patch(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some((
        "application/json-patch+json",
        serde_json::to_vec(v).unwrap(),
    ))
}
