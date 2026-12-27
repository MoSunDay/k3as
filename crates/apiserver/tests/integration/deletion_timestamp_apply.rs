//! Second-round APIServer review (P1/P2): server-side apply shares the
//! main-resource write guards.
//!
//!  - the server-owned `deletionTimestamp` cannot be added (`400`), changed
//!    (`409`) or cleared (an omitted / `null` stamp restores the stored one)
//!    through apply; `null` on a create is the zero value;
//!  - the stamp never enters the managed-fields model (a legal repeat of the
//!    stored stamp is dropped from the applied config, not owned);
//!  - `metadata.resourceVersion` is strictly typed (`400` before any I/O),
//!    an explicit RV is the CAS precondition (stale -> `409`, zero writes),
//!    a create with an RV is a `400`, and the RV is stripped before the raw
//!    write (wire-only, Q10);
//!  - apply clearing the last finalizer of a terminating object completes the
//!    delete (terminal CAS) and a Node takes its tunnel state with it.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, raw_key, register_token, relay_probe, rv_of, seed_cm, seed_node, send, DeleteFault,
    DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

const TS: &str = "2026-01-01T00:00:00Z";

fn apply_body(metadata: Value) -> Value {
    json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": metadata,
        "data": {"k": "v"}
    })
}

async fn apply(r: &axum::Router, path: &str, body: &Value, manager: &str) -> (StatusCode, Value) {
    send(
        r.clone(),
        "PATCH",
        &format!("{path}?fieldManager={manager}"),
        Some((
            "application/apply-patch+yaml",
            serde_json::to_vec(body).unwrap(),
        )),
    )
    .await
}

#[tokio::test]
async fn apply_cannot_add_change_or_clear_the_stamp() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-ssa", json!(["example.com/hold"])).await;
    let base =
        json!({"name": "cm-ssa", "namespace": "default", "finalizers": ["example.com/hold"]});

    // Add on a live object -> 400, zero writes.
    let mut body = apply_body(base.clone());
    body["metadata"]["deletionTimestamp"] = json!(TS);
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(backend.counts().1, 0);

    // Soft-delete through the API, then try to change the stamp.
    let (st, soft) = send(r.clone(), "DELETE", &path, None).await;
    assert_eq!(st, StatusCode::OK, "{soft}");
    let ts = soft["metadata"]["deletionTimestamp"]
        .as_str()
        .unwrap()
        .to_string();
    let mut body = apply_body(base.clone());
    body["metadata"]["deletionTimestamp"] = json!("2030-01-01T00:00:00Z");
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert_eq!(backend.counts().1, 0);

    // Omitted stamp: the apply owns `f:metadata/f:finalizers` (same list)
    // and the stored stamp survives the merge untouched.
    let (st, resp) = apply(&r, &path, &apply_body(base.clone()), "mgr-a").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["metadata"]["deletionTimestamp"], json!(ts));
    assert_eq!(resp["metadata"]["finalizers"], json!(["example.com/hold"]));
    assert!(
        resp["metadata"]["managedFields"]
            .as_array()
            .unwrap()
            .iter()
            .all(|mf| mf["fieldsV1"]["f:metadata"]
                .get("f:deletionTimestamp")
                .is_none()),
        "the server-owned stamp is never owned by a field manager: {}",
        resp["metadata"]["managedFields"]
    );

    // `null` on a terminating object: restored, not cleared.
    let mut body = apply_body(base.clone());
    body["metadata"]["deletionTimestamp"] = Value::Null;
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["metadata"]["deletionTimestamp"], json!(ts));

    // A legal repeat of the stored stamp is accepted (and not owned). The
    // same manager applies: a DIFFERENT manager re-applying fields another
    // one owns is a genuine SSA ownership conflict (value-independent,
    // upstream parity) regardless of the stamp.
    let mut body = apply_body(base.clone());
    body["metadata"]["deletionTimestamp"] = json!(ts);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["metadata"]["deletionTimestamp"], json!(ts));

    // A malformed finalizer list through apply -> 400.
    let mut body = apply_body(base.clone());
    body["metadata"]["finalizers"] = json!("nope");
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    // Adding a finalizer to a terminating object -> 409.
    let mut body = apply_body(base.clone());
    body["metadata"]["finalizers"] = json!(["example.com/hold", "example.com/late"]);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
}

#[tokio::test]
async fn apply_create_treats_a_null_stamp_as_the_zero_value() {
    let (backend, r) = fresh();
    let path = "/api/v1/namespaces/default/configmaps/cm-ssa-null";
    let body = apply_body(json!({"name": "cm-ssa-null", "deletionTimestamp": null}));
    let (st, resp) = apply(&r, path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::CREATED, "{resp}");
    assert!(resp["metadata"].get("deletionTimestamp").is_none());
    assert!(
        raw_key(&backend, "", "configmaps", "default", "cm-ssa-null").await["metadata"]
            .get("deletionTimestamp")
            .is_none()
    );
    // A real stamp on a create -> 400 (upstream silently clears it; recorded
    // subset divergence), zero writes.
    let path = "/api/v1/namespaces/default/configmaps/cm-ssa-stamped";
    let mut body = apply_body(json!({"name": "cm-ssa-stamped"}));
    body["metadata"]["deletionTimestamp"] = json!(TS);
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    // The guard compares the body against the LIVE object, so the single
    // existence read happens first; ZERO writes.
    assert_eq!(backend.counts(), (1, 0, 0), "only the existence read");
}

#[tokio::test]
async fn apply_resource_version_is_strict_preconditioned_and_wire_only() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-ssa-rv", json!([])).await;
    let rv = rv_of(&r, &path).await;

    // Malformed -> 400 Invalid before any read or write.
    let mut body = apply_body(json!({"name": "cm-ssa-rv"}));
    body["metadata"]["resourceVersion"] = json!("not-a-number");
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["reason"], "Invalid");
    assert_eq!(backend.counts(), (0, 0, 0));

    // Matching RV -> 200, CAS'd on it, stripped from the raw blob.
    let mut body = apply_body(json!({"name": "cm-ssa-rv"}));
    body["metadata"]["resourceVersion"] = json!(rv.to_string());
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(backend.update_revisions(), vec![Some(rv)]);
    assert!(
        raw_key(&backend, "", "configmaps", "default", "cm-ssa-rv").await["metadata"]
            .get("resourceVersion")
            .is_none()
    );
    assert_eq!(rv_of(&r, &path).await, rv + 1);

    // Stale RV -> the storage-shaped 409, zero writes.
    let mut body = apply_body(json!({"name": "cm-ssa-rv"}));
    body["metadata"]["resourceVersion"] = json!(rv.to_string());
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, &path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert_eq!(backend.counts(), (1, 0, 0));

    // Create with an RV -> 400 (upstream: "must be empty on create").
    let path = "/api/v1/namespaces/default/configmaps/cm-ssa-create-rv";
    let mut body = apply_body(json!({"name": "cm-ssa-create-rv"}));
    body["metadata"]["resourceVersion"] = json!("7");
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, path, &body, "mgr-a").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(backend.counts(), (1, 0, 0), "only the existence read");
}

#[tokio::test]
async fn apply_clearing_the_last_finalizer_completes_the_delete() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "n-ssa-complete", json!(["example.com/hold"])).await;
    let token = register_token(&r, "n-ssa-complete").await;
    let (st, soft) = send(r.clone(), "DELETE", &path, None).await;
    assert_eq!(st, StatusCode::OK, "{soft}");
    assert!(
        relay_probe(r.clone(), "n-ssa-complete", &token).await == StatusCode::NOT_FOUND,
        "soft delete keeps the credential"
    );

    // The manager that owns the finalizer applies WITHOUT it.
    let with_fin = json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n-ssa-complete", "finalizers": ["example.com/hold"]}});
    assert_eq!(
        apply(&r, &path, &with_fin, "fin-mgr").await.0,
        StatusCode::OK
    );
    let rv = rv_of(&r, &path).await;
    let without_fin =
        json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n-ssa-complete"}});
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = apply(&r, &path, &without_fin, "fin-mgr").await;
    assert_eq!(st, StatusCode::OK, "the apply itself succeeds: {resp}");
    assert_eq!(
        send(r.clone(), "GET", &path, None).await.0,
        StatusCode::NOT_FOUND,
        "object removed on completion"
    );
    // The terminal delete is a CAS on the apply write's revision, never None.
    assert_eq!(backend.delete_revisions(), vec![Some(rv + 1)]);
    assert_eq!(
        relay_probe(r.clone(), "n-ssa-complete", &token).await,
        StatusCode::UNAUTHORIZED,
        "the Node took its tunnel state with it"
    );
}
