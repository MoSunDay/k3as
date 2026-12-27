//! Review regression: the Orphan propagation marker
//! (`init-pro.io/deletion-propagation=Orphan`, Q20) is SERVER-OWNED, and
//! the terminal delete a finalizer completion performs removes whatever the
//! LAST writer persisted. PUT / JSON-Patch / server-side apply used to be
//! able to drop the marker from a terminating object (a full-body replace
//! without `annotations`, a patch removing the key, an apply whose config
//! did not carry it), so the emitted DELETE event lost its Orphan
//! propagation and the GC cascaded dependents the caller asked to orphan.
//! Now a stored marker is RESTORED into every persisted body, and a client
//! INTRODUCING the marker (create / replace / patch / apply on an object
//! that does not carry it) is a `400` with ZERO writes.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete, get, json_body, seed_cm, send, DeleteFault, DeleteFaultBackend,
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

/// Orphan soft-delete a finalizer-gated ConfigMap: the live object is
/// terminating and carries the marker. Returns the item path.
async fn orphan_soft_delete(r: &axum::Router, backend: &DeleteFaultBackend, name: &str) -> String {
    let path = seed_cm(r, name, json!(["example.com/hold"])).await;
    let (st, body) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(marker_of(&body).as_deref(), Some("Orphan"), "{body}");
    backend.reset(0, DeleteFault::Conflict);
    path
}

/// The completion deleted exactly one object, its event carries the marker
/// (and the writer's data landed), and the object is gone. Returns the
/// removed object the DELETE event was derived from.
async fn assert_orphan_completion(
    backend: &DeleteFaultBackend,
    r: &axum::Router,
    path: &str,
    expected: &str,
) -> Value {
    let prev = backend.deleted_prev();
    assert_eq!(prev.len(), 1, "exactly one terminal delete: {prev:?}");
    assert_eq!(
        marker_of(&prev[0]).as_deref(),
        Some("Orphan"),
        "the DELETE event must carry the Orphan marker: {}",
        prev[0]
    );
    assert_eq!(
        prev[0]["data"]["base"], expected,
        "the writer's data landed"
    );
    assert_eq!(
        send(r.clone(), "GET", path, None).await.0,
        StatusCode::NOT_FOUND,
        "object removed on completion"
    );
    prev.into_iter().next().unwrap()
}

#[tokio::test]
async fn put_without_annotations_keeps_the_marker_on_the_delete_event() {
    let (backend, r) = fresh();
    let path = orphan_soft_delete(&r, &backend, "cm-orphan-put").await;

    // A full-body replace that drops the whole annotations map.
    let mut body = get(&r, &path).await;
    let meta = body["metadata"].as_object_mut().unwrap();
    meta.remove("annotations");
    meta.insert("finalizers".into(), json!([]));
    body["data"]["base"] = json!("put");
    let (st, resp) = send(r.clone(), "PUT", &path, json_body(&body)).await;
    assert_eq!(st, StatusCode::OK, "{resp}");

    assert_orphan_completion(&backend, &r, &path, "put").await;
    // The replace itself was ONE CAS write, then the terminal CAS delete.
    let writes = backend.update_revisions();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(writes[0].is_some(), "the replace must CAS: {writes:?}");
}

#[tokio::test]
async fn json_patch_removing_the_marker_keeps_it_on_the_delete_event() {
    let (backend, r) = fresh();
    let path = orphan_soft_delete(&r, &backend, "cm-orphan-jp").await;

    // Remove the annotation key and empty the finalizers in ONE patch.
    let patch = json!([
        {"op": "remove", "path": "/metadata/annotations/init-pro.io~1deletion-propagation"},
        {"op": "replace", "path": "/metadata/finalizers", "value": []},
    ]);
    let (st, resp) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/json-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_orphan_completion(&backend, &r, &path, "1").await;
}

#[tokio::test]
async fn apply_without_the_marker_keeps_it_on_the_delete_event() {
    let (backend, r) = fresh();
    let path = orphan_soft_delete(&r, &backend, "cm-orphan-ssa").await;

    // The manager adopts the finalizer list (no marker in its config), then
    // drops the finalizer with a changed value -- the completion path.
    let with_fin = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm-orphan-ssa", "namespace": "default",
                     "finalizers": ["example.com/hold"]},
        "data": {"base": "ssa"}
    });
    let without_fin = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm-orphan-ssa", "namespace": "default"},
        "data": {"base": "ssa"}
    });
    let ct = "application/apply-patch+yaml";
    let uri = format!("{path}?fieldManager=mgr");
    let (st, resp) = send(
        r.clone(),
        "PATCH",
        &uri,
        Some((ct, serde_json::to_vec(&with_fin).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "adopt: {resp}");
    assert_eq!(marker_of(&resp).as_deref(), Some("Orphan"), "kept on adopt");

    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = send(
        r.clone(),
        "PATCH",
        &uri,
        Some((ct, serde_json::to_vec(&without_fin).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "complete: {resp}");
    assert_orphan_completion(&backend, &r, &path, "ssa").await;
}

#[tokio::test]
async fn client_introduced_marker_is_rejected_on_every_write_route() {
    let (backend, r) = fresh();

    // Create: the marker may not be pre-seeded.
    let cm = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm-introduced", "namespace": "default",
                     "annotations": {MARKER: "Orphan"}},
        "data": {"base": "1"},
    });
    let (st, resp) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "create: {resp}");
    assert_eq!(resp["reason"], "BadRequest", "{resp}");
    assert_eq!(
        send(
            r.clone(),
            "GET",
            "/api/v1/namespaces/default/configmaps/cm-introduced",
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND,
        "nothing was written"
    );

    // Replace / JSON-Patch / apply on a clean object.
    let path = seed_cm(&r, "cm-clean", json!([])).await;
    backend.reset(0, DeleteFault::Conflict);

    let mut body = get(&r, &path).await;
    body["metadata"]["annotations"] = json!({MARKER: "Orphan"});
    body["data"]["base"] = json!("x");
    let (st, resp) = send(r.clone(), "PUT", &path, json_body(&body)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "replace: {resp}");
    assert!(backend.update_revisions().is_empty(), "zero writes");

    let patch = json!([
        {"op": "add", "path": "/metadata/annotations", "value": {MARKER: "Orphan"}},
        {"op": "replace", "path": "/metadata/data/base", "value": "x"},
    ]);
    let (st, resp) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/json-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "json-patch: {resp}");
    assert!(backend.update_revisions().is_empty(), "zero writes");

    let apply = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm-clean", "namespace": "default",
                     "annotations": {MARKER: "Orphan"}},
        "data": {"base": "x"}
    });
    let (st, resp) = send(
        r.clone(),
        "PATCH",
        &format!("{path}?fieldManager=mgr"),
        Some((
            "application/apply-patch+yaml",
            serde_json::to_vec(&apply).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "apply: {resp}");
    assert!(backend.update_revisions().is_empty(), "zero writes");

    let live = get(&r, &path).await;
    assert_eq!(marker_of(&live), None, "no marker: {live}");
    assert_eq!(live["data"]["base"], "1", "unchanged: {live}");
}
