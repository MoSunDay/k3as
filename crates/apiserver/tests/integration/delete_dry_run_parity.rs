//! Third-round APIServer review (P2 / dry-run parity): `DELETE ?dryRun=All`
//! answers EXACTLY what the real delete with the same options would --
//! including the fail-closed `422 Invalid` for a body that cannot hold the
//! soft-delete stamp / the Orphan propagation marker. The pre-fix projection
//! discarded the error and answered a `200` the real delete can never
//! produce; `item_delete::dry_run_response` now shares
//! `soft_delete_projection` with the stamp write.
//!
//!  - finalizer-gated + `propagationPolicy=Orphan` + unrepresentable
//!    `annotations` -> dry-run `422 Invalid`, ZERO writes, nothing stamped;
//!    the real delete answers the identical `422`;
//!  - finalizer-less + Orphan + unrepresentable `annotations` -> the same
//!    `422` on both paths (never a marker-less hard delete projected);
//!  - an already-stamped object: the projection returns the STORED stamp
//!    unchanged (equal to the GET body and to the real idempotent repeat);
//!    with Orphan requested it adds the marker WITHOUT persisting it and the
//!    real soft delete then lands that very body;
//!  - a default dry-run on a finalizer-gated object projects the stamp and
//!    the real soft delete lands the same annotations / finalizers (only the
//!    wall-clock stamp and the bumped RV differ); the store revision is
//!    untouched by the projection;
//!  - a Node's tunnel credential survives a projected `422` (dry-run has no
//!    side effect at all -- and so does the real failing delete).

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete, delete_q, get, json_body, raw_key, register_token, relay_probe, seed_cm, send,
    DeleteFault, DeleteFaultBackend,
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

/// POST a ConfigMap whose `metadata` carries `extra` verbatim (finalizers /
/// annotations / labels); returns its item path.
async fn seed_cm_meta(r: &axum::Router, name: &str, extra: Value) -> String {
    let mut metadata = json!({"name": name, "namespace": "default"});
    for (k, v) in extra.as_object().expect("object") {
        metadata[k] = v.clone();
    }
    let cm = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": metadata,
        "data": {"k": "v"},
    });
    let (st, body) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "seed create: {body}");
    format!("/api/v1/namespaces/default/configmaps/{name}")
}

/// The body minus the two fields a dry-run projection legitimately differs
/// in from the real write: the wall-clock stamp and the bumped RV.
fn stable(v: &Value) -> Value {
    let mut v = v.clone();
    let meta = v["metadata"].as_object_mut().expect("metadata object");
    meta.remove("deletionTimestamp");
    meta.remove("resourceVersion");
    v
}

/// `common::time::now_rfc3339` shape (`YYYY-MM-DDTHH:MM:SSZ`).
fn assert_rfc3339_stamp(v: &Value, what: &str) {
    let s = v
        .as_str()
        .unwrap_or_else(|| panic!("{what}: stamp not a string: {v}"));
    assert_eq!(s.len(), 20, "{what}: {s}");
    assert!(s.ends_with('Z') && s.as_bytes()[10] == b'T', "{what}: {s}");
}

#[tokio::test]
async fn unrepresentable_marker_projects_the_real_422() {
    let (backend, r) = fresh();
    // Finalizer-gated + Orphan + `annotations: "not-an-object"`: the marker
    // cannot be represented, so the real delete is a 422. The projection
    // must answer the same 422 instead of a 200 that can never happen.
    let path = seed_cm_meta(
        &r,
        "dry-bad-ann",
        json!({"finalizers": ["x/y"], "annotations": "not-an-object"}),
    )
    .await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=All&propagationPolicy=Orphan").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "Invalid", "{body}");
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
    let live = get(&r, &path).await;
    assert!(
        live["metadata"].get("deletionTimestamp").is_none(),
        "the projection stamped nothing"
    );
    // Parity: the real delete with the same options answers the SAME 422.
    backend.reset(0, DeleteFault::Conflict);
    let (st, real) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{real}");
    assert_eq!(real["message"], body["message"], "identical wording");
    assert_eq!(real["details"], body["details"]);
    assert_eq!(backend.counts(), (1, 0, 0));
    // The stored blob is exactly what the POST wrote: no stamp, no marker.
    let raw = raw_key(&backend, "", "configmaps", "default", "dry-bad-ann").await;
    assert_eq!(raw["metadata"]["annotations"], json!("not-an-object"));
    assert!(raw["metadata"].get("deletionTimestamp").is_none());
    assert_eq!(raw["metadata"]["finalizers"], json!(["x/y"]));
}

#[tokio::test]
async fn unrepresentable_marker_on_a_finalizer_less_orphan_delete_projects_422() {
    let (backend, r) = fresh();
    // Finalizer-less + Orphan: the real delete writes the marker then hard
    // deletes; unrepresentable -> 422. The projection agrees.
    let path = seed_cm_meta(&r, "dry-bad-ann-2", json!({"annotations": "not-an-object"})).await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=All&propagationPolicy=Orphan").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "Invalid", "{body}");
    assert_eq!(backend.counts(), (1, 0, 0));
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);
    backend.reset(0, DeleteFault::Conflict);
    let (st, real) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{real}");
    assert_eq!(real["message"], body["message"]);
    assert_eq!(
        backend.counts(),
        (1, 0, 0),
        "no marker-less hard delete either"
    );
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);

    // Control: a DEFAULT dry-run on the same object projects the plain hard
    // delete (200, the stored body, zero writes) -- nothing to represent.
    let before = get(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, projected) = delete_q(r.clone(), &path, "dryRun=All").await;
    assert_eq!(st, StatusCode::OK, "{projected}");
    assert_eq!(projected, before, "the stored body, RV/type-meta projected");
    assert_eq!(backend.counts(), (1, 0, 0));
}

#[tokio::test]
async fn already_stamped_object_projects_the_stored_stamp_unchanged() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "dry-stamped", json!(["x/y"])).await;
    // Real default soft delete: stamps.
    backend.reset(0, DeleteFault::Conflict);
    let (st, stamped) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{stamped}");
    assert_rfc3339_stamp(&stamped["metadata"]["deletionTimestamp"], "real stamp");
    let stamp = stamped["metadata"]["deletionTimestamp"].clone();
    assert_eq!(backend.counts(), (1, 1, 0));

    // Dry-run on the stamped object: 200 with the STORED stamp, equal to the
    // GET body and to the real idempotent repeat.
    backend.reset(0, DeleteFault::Conflict);
    let (st, projected) = delete_q(r.clone(), &path, "dryRun=All").await;
    assert_eq!(st, StatusCode::OK, "{projected}");
    assert_eq!(projected["metadata"]["deletionTimestamp"], stamp);
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes");
    assert_eq!(projected, get(&r, &path).await, "projection == stored");
    backend.reset(0, DeleteFault::Conflict);
    let (st, repeat) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{repeat}");
    assert_eq!(
        repeat, projected,
        "idempotent repeat answers the projection"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "idempotent: zero writes");

    // Orphan requested on the stamped (unmarked) object: the projection adds
    // the marker WITHOUT persisting it; the real soft delete then lands it
    // and answers the same body (only the RV differs).
    backend.reset(0, DeleteFault::Conflict);
    let (st, projected) = delete_q(r.clone(), &path, "dryRun=All&propagationPolicy=Orphan").await;
    assert_eq!(st, StatusCode::OK, "{projected}");
    assert_eq!(
        marker_of(&projected).as_deref(),
        Some("Orphan"),
        "projected marker"
    );
    assert_eq!(
        projected["metadata"]["deletionTimestamp"], stamp,
        "stamp untouched"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
    assert_eq!(
        marker_of(&get(&r, &path).await),
        None,
        "projection persisted nothing"
    );
    backend.reset(0, DeleteFault::Conflict);
    let (st, real) = delete(r.clone(), &path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::OK, "{real}");
    assert_eq!(backend.counts(), (1, 1, 0), "one marker write");
    assert_eq!(
        stable(&real),
        stable(&projected),
        "the projection was the answer"
    );
    assert_eq!(marker_of(&get(&r, &path).await).as_deref(), Some("Orphan"));
}

#[tokio::test]
async fn default_dry_run_projects_what_the_soft_delete_lands() {
    let (backend, r) = fresh();
    let path = seed_cm_meta(
        &r,
        "dry-proj",
        json!({
            "finalizers": ["x/y"],
            "labels": {"app": "p"},
            "annotations": {"keep": "me"},
        }),
    )
    .await;
    let before = get(&r, &path).await;
    let rev_before = backend.current_revision().await.unwrap();

    backend.reset(0, DeleteFault::Conflict);
    let (st, projected) = delete_q(r.clone(), &path, "dryRun=All").await;
    assert_eq!(st, StatusCode::OK, "{projected}");
    assert_rfc3339_stamp(
        &projected["metadata"]["deletionTimestamp"],
        "projected stamp",
    );
    assert_eq!(
        projected["metadata"]["finalizers"],
        json!(["x/y"]),
        "a soft delete keeps the finalizers"
    );
    assert_eq!(
        projected["metadata"]["annotations"],
        before["metadata"]["annotations"]
    );
    assert_eq!(
        projected["metadata"]["labels"],
        before["metadata"]["labels"]
    );
    assert_eq!(projected["data"], before["data"]);
    assert_eq!(
        projected["metadata"]["resourceVersion"], before["metadata"]["resourceVersion"],
        "the RV of the read, not a bumped one"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes");
    assert_eq!(
        backend.current_revision().await.unwrap(),
        rev_before,
        "store revision untouched"
    );
    assert_eq!(get(&r, &path).await, before, "stored object untouched");

    // The real soft delete lands exactly the projected body (stamp + RV aside).
    backend.reset(0, DeleteFault::Conflict);
    let (st, real) = delete(r.clone(), &path, None, None).await;
    assert_eq!(st, StatusCode::OK, "{real}");
    assert_eq!(backend.counts(), (1, 1, 0));
    assert_eq!(stable(&real), stable(&projected));
    assert!(
        real["metadata"]["deletionTimestamp"].as_str().unwrap()
            >= projected["metadata"]["deletionTimestamp"].as_str().unwrap(),
        "RFC3339 stamps are monotonic"
    );
    assert_eq!(stable(&get(&r, &path).await), stable(&real));
    assert_ne!(
        real["metadata"]["resourceVersion"], projected["metadata"]["resourceVersion"],
        "the real write bumped the RV"
    );
}

#[tokio::test]
async fn a_projected_422_keeps_node_tunnel_state() {
    let (backend, r) = fresh();
    let node = json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {
            "name": "n-dry-422",
            "finalizers": ["x/y"],
            "annotations": "not-an-object",
        },
    });
    let (st, body) = send(r.clone(), "POST", "/api/v1/nodes", json_body(&node)).await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let path = "/api/v1/nodes/n-dry-422";
    let token = register_token(&r, "n-dry-422").await;

    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), path, "dryRun=All&propagationPolicy=Orphan").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "Invalid");
    assert_eq!(backend.counts(), (1, 0, 0));
    assert_eq!(
        relay_probe(r.clone(), "n-dry-422", &token).await,
        StatusCode::NOT_FOUND,
        "the credential survives the projection"
    );
    // ...and the real failing delete keeps it too (the Node stays).
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete(r.clone(), path, None, Some("Orphan")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(backend.counts(), (1, 0, 0));
    assert_eq!(
        relay_probe(r.clone(), "n-dry-422", &token).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(send(r.clone(), "GET", path, None).await.0, StatusCode::OK);
}
