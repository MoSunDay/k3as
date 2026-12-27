//! Third-round APIServer review (P2): PUT replace and PATCH enforce the
//! request identity, and the FINAL object carries its identity before the
//! CAS write.
//!
//! Pre-fix `do_replace` never stamped or validated the body name (a PUT
//! with `metadata: {}` persisted a NAMELESS object) and overwrote whatever
//! `kind` / `apiVersion` the body carried; `do_patch` did the same retyping
//! and let a merge / JSON-Patch rename the object or replace `metadata`
//! with a non-object. Covered over the counting backend
//! (`delete_fault_support`), every rejected case with zero writes and the
//! stored object byte-identical:
//!  - PUT: no / empty name -> the URL name (defaulted), `metadata: null` is
//!    the zero value; a different name, a foreign kind / apiVersion, a
//!    non-object `metadata` or a foreign namespace -> `400` before any read;
//!  - PATCH: a rename, a retype, a `replace /metadata` with a non-object or
//!    a namespace move -> `400`; a label patch still works and keeps the
//!    stored name / uid.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{app, get, json_body, seed_cm, send, DeleteFault, DeleteFaultBackend};

fn fresh() -> (Arc<DeleteFaultBackend>, Arc<EmbeddedStorage>, axum::Router) {
    let inner = Arc::new(EmbeddedStorage::new());
    let any: Arc<dyn StorageBackend> = inner.clone();
    let backend = Arc::new(DeleteFaultBackend::new(any, 0, DeleteFault::Conflict));
    let router = app(backend.clone());
    (backend, inner, router)
}

async fn put(r: axum::Router, path: &str, body: &Value) -> (StatusCode, Value) {
    send(r, "PUT", path, json_body(body)).await
}

async fn patch_raw(r: axum::Router, path: &str, ct: &str, body: &str) -> (StatusCode, Value) {
    send(r, "PATCH", path, Some((ct, body.as_bytes().to_vec()))).await
}

const MERGE: &str = "application/merge-patch+json";
const JSON_PATCH: &str = "application/json-patch+json";
const STRATEGIC: &str = "application/strategic-merge-patch+json";

fn cm(metadata: Value) -> Value {
    json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": metadata, "data": {"k": "v"}})
}

#[tokio::test]
async fn put_without_a_name_takes_the_url_name_and_keeps_the_uid() {
    let (backend, _inner, r) = fresh();
    let path = seed_cm(&r, "put-noname", json!([])).await;
    let created = get(&r, &path).await;
    let uid = created["metadata"]["uid"].as_str().unwrap().to_string();
    backend.reset(0, DeleteFault::Conflict);
    // `metadata: {}`: name absent -> the URL name; namespace -> the request
    // namespace; uid -> carried from the stored object.
    let (st, body) = put(r.clone(), &path, &cm(json!({}))).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["name"], "put-noname");
    assert_eq!(body["metadata"]["namespace"], "default");
    assert_eq!(body["metadata"]["uid"], uid);
    // `metadata: null` is the JSON zero value: same outcome.
    let (st, body) = put(r.clone(), &path, &cm(Value::Null)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["name"], "put-noname");
    assert_eq!(body["metadata"]["uid"], uid);
    // An empty-string name is "no opinion" too.
    let (st, body) = put(r, &path, &cm(json!({"name": ""}))).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["name"], "put-noname");
}

#[tokio::test]
async fn put_rejects_a_foreign_identity_before_any_read() {
    let (backend, inner, r) = fresh();
    let path = seed_cm(&r, "put-identity", json!([])).await;
    let before = get(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);
    let revision = inner.current_revision().await.unwrap();

    let (st, body) = put(r.clone(), &path, &cm(json!({"name": "put-other"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "BadRequest");
    assert_eq!(
        body["message"],
        "the name of the object (put-other) does not match the name on the URL (put-identity)"
    );

    let mut service = cm(json!({"name": "put-identity"}));
    service["kind"] = json!("Service");
    let (st, body) = put(r.clone(), &path, &service).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("kind: Invalid value: \"Service\""),
        "{body}"
    );

    let mut v2 = cm(json!({"name": "put-identity"}));
    v2["apiVersion"] = json!("v2");
    let (st, body) = put(r.clone(), &path, &v2).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("apiVersion: Invalid value: \"v2\""),
        "{body}"
    );

    for metadata in [json!("x"), json!([]), json!(7)] {
        let (st, body) = put(r.clone(), &path, &cm(metadata)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .starts_with("metadata: Invalid value:"),
            "{body}"
        );
    }

    // Namespace mismatch stays a 400 (the extracted `reconcile_namespace`).
    let (st, body) = put(
        r.clone(),
        &path,
        &cm(json!({"name": "put-identity", "namespace": "other"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "metadata.namespace: Invalid value: other: must match the request namespace default"
    );

    // A non-string name is a client error, never a silent default.
    let (st, body) = put(r.clone(), &path, &cm(json!({"name": 5}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("metadata.name: Invalid value:"),
        "{body}"
    );

    assert_eq!(backend.counts(), (0, 0, 0), "all rejected before any read");
    assert_eq!(inner.current_revision().await.unwrap(), revision);
    assert_eq!(get(&r, &path).await, before, "stored object untouched");
    // Control: the matching name is accepted, and an absent type meta is
    // still defaulted (kubectl bodies omit it).
    backend.reset(0, DeleteFault::Conflict);
    let mut plain = cm(json!({"name": "put-identity"}));
    plain.as_object_mut().unwrap().remove("kind");
    plain.as_object_mut().unwrap().remove("apiVersion");
    let (st, body) = put(r, &path, &plain).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "ConfigMap");
    assert_eq!(backend.counts(), (1, 1, 0));
}

#[tokio::test]
async fn patch_cannot_rename_retype_move_or_mangle_metadata() {
    let (backend, _inner, r) = fresh();
    let path = seed_cm(&r, "patch-identity", json!([])).await;
    let before = get(&r, &path).await;
    let uid = before["metadata"]["uid"].as_str().unwrap().to_string();

    let cases: Vec<(&str, &str, &str)> = vec![
        (MERGE, r#"{"metadata":{"name":"renamed"}}"#, "merge rename"),
        (
            STRATEGIC,
            r#"{"metadata":{"name":"renamed"}}"#,
            "strategic rename",
        ),
        (
            JSON_PATCH,
            r#"[{"op":"replace","path":"/metadata/name","value":"renamed"}]"#,
            "json-patch rename",
        ),
        (
            JSON_PATCH,
            r#"[{"op":"replace","path":"/metadata","value":"x"}]"#,
            "json-patch metadata replace",
        ),
        (
            JSON_PATCH,
            r#"[{"op":"replace","path":"/kind","value":"Service"}]"#,
            "json-patch retype",
        ),
        (MERGE, r#"{"kind":"Service"}"#, "merge retype"),
        (MERGE, r#"{"apiVersion":"v2"}"#, "merge apiVersion"),
        (
            MERGE,
            r#"{"metadata":{"namespace":"other"}}"#,
            "namespace move",
        ),
        (
            JSON_PATCH,
            r#"[{"op":"replace","path":"/metadata/namespace","value":"other"}]"#,
            "json-patch namespace move",
        ),
    ];
    for (ct, body, what) in &cases {
        backend.reset(0, DeleteFault::Conflict);
        let (st, resp) = patch_raw(r.clone(), &path, ct, body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{what}: {resp}");
        assert_eq!(resp["reason"], "BadRequest", "{what}: {resp}");
        assert_eq!(backend.counts(), (1, 0, 0), "{what}: one read, zero writes");
    }
    // The rename wording is upstream's `checkName`.
    let (_, resp) = patch_raw(
        r.clone(),
        &path,
        MERGE,
        r#"{"metadata":{"name":"renamed"}}"#,
    )
    .await;
    assert_eq!(
        resp["message"],
        "the name of the object (renamed) does not match the name on the URL (patch-identity)"
    );
    assert_eq!(get(&r, &path).await, before, "stored object untouched");

    // Control: an ordinary label patch keeps the identity.
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = patch_raw(
        r.clone(),
        &path,
        MERGE,
        r#"{"metadata":{"labels":{"b":"c"}}}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["metadata"]["name"], "patch-identity");
    assert_eq!(resp["metadata"]["uid"], uid);
    // A JSON-Patch `remove /metadata/uid` keeps the stored uid (fence).
    let (st, resp) = patch_raw(
        r,
        &path,
        JSON_PATCH,
        r#"[{"op":"remove","path":"/metadata/uid"}]"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["metadata"]["uid"], uid);
}
