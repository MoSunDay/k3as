//! Third-round APIServer review (P1): server-side apply enforces the
//! request identity BEFORE anything is stamped, and the final merged object
//! carries its identity before the write.
//!
//! Pre-fix `do_apply` stamped the URL name over whatever `metadata.name`
//! the body carried, retyped a foreign `kind` / `apiVersion`, and persisted
//! a non-object `metadata` verbatim -- an SSA create with `"metadata":"x"`
//! was stored and broadcast WITHOUT a name or uid (the stamping /
//! `ensure_object_uid` code needs an object to write into). Covered over
//! the counting backend (`delete_fault_support`), each rejected case with
//! zero reads / writes, an unchanged revision and NO watch event:
//!  - non-object `metadata` on create and on update -> `400 BadRequest`;
//!  - `metadata: null` is the zero value -> `201`, name + uid stamped;
//!  - a different `metadata.name` / `kind` / `apiVersion` -> `400` (the
//!    name mismatch in upstream's `checkName` wording);
//!  - an update whose body omits `metadata` keeps the stored name / uid
//!    (the uid fence's other half) and gains ownership only of its fields.

use crate::delete_fault_support;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, KeyPrefix, StorageBackend, Watch};

use delete_fault_support::{app, get, json_body, seed_cm, send, DeleteFault, DeleteFaultBackend};

const APPLY_CT: &str = "application/apply-patch+yaml";

fn fresh() -> (Arc<DeleteFaultBackend>, Arc<EmbeddedStorage>, axum::Router) {
    let inner = Arc::new(EmbeddedStorage::new());
    let any: Arc<dyn StorageBackend> = inner.clone();
    let backend = Arc::new(DeleteFaultBackend::new(any, 0, DeleteFault::Conflict));
    let router = app(backend.clone());
    (backend, inner, router)
}

/// A live watch on the default-namespace ConfigMaps (events from now on).
async fn watch_cms(inner: &EmbeddedStorage) -> Watch {
    inner
        .watch(
            &KeyPrefix::new("", "configmaps", Some("default".to_string())),
            None,
        )
        .await
        .unwrap()
}

/// Assert the watcher saw NOTHING within a short window, i.e. nothing was
/// written / broadcast.
async fn assert_no_event(watch: &mut Watch, what: &str) {
    match tokio::time::timeout(Duration::from_millis(150), watch.recv()).await {
        Err(_) => {}
        Ok(Some(ev)) => panic!("{what}: unexpected watch event {ev:?}"),
        Ok(None) => panic!("{what}: watch stream closed"),
    }
}

async fn apply(r: axum::Router, name: &str, body: &Value, query: &str) -> (StatusCode, Value) {
    let (_, bytes) = json_body(body).unwrap();
    send(
        r,
        "PATCH",
        &format!("/api/v1/namespaces/default/configmaps/{name}{query}"),
        Some((APPLY_CT, bytes)),
    )
    .await
}

fn cm(metadata: Value, data: Value) -> Value {
    json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": metadata, "data": data})
}

#[tokio::test]
async fn ssa_create_with_non_object_metadata_is_400_and_broadcasts_nothing() {
    let (backend, inner, r) = fresh();
    let mut watch = watch_cms(&inner).await;
    let before = inner.current_revision().await.unwrap();
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = apply(
        r.clone(),
        "ssa-bad-meta",
        &cm(json!("x"), json!({"k": "v"})),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "BadRequest");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("metadata: Invalid value:"),
        "{body}"
    );
    assert_eq!(
        backend.counts(),
        (0, 0, 0),
        "rejected before any read/write"
    );
    assert_eq!(inner.current_revision().await.unwrap(), before);
    assert_eq!(
        send(
            r.clone(),
            "GET",
            "/api/v1/namespaces/default/configmaps/ssa-bad-meta",
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_no_event(&mut watch, "create").await;

    // Same on an EXISTING object (update path): nothing is merged or written.
    let path = seed_cm(&r, "ssa-bad-meta-2", json!([])).await;
    // A fresh watcher from here on (the seed above is its own event).
    let mut watch = watch_cms(&inner).await;
    let before = inner.current_revision().await.unwrap();
    backend.reset(0, DeleteFault::Conflict);
    for metadata in [json!([]), json!(5)] {
        let (st, body) = apply(
            r.clone(),
            "ssa-bad-meta-2",
            &cm(metadata, json!({"k": "v"})),
            "",
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .starts_with("metadata: Invalid value:"),
            "{body}"
        );
    }
    assert_eq!(backend.counts(), (0, 0, 0));
    assert_eq!(inner.current_revision().await.unwrap(), before);
    assert_no_event(&mut watch, "update").await;
    assert!(get(&r, &path).await["data"].get("k").is_none());
}

#[tokio::test]
async fn ssa_create_with_null_metadata_stamps_the_identity() {
    let (backend, _inner, r) = fresh();
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = apply(
        r.clone(),
        "ssa-null-meta",
        &cm(Value::Null, json!({"k": "v"})),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["metadata"]["name"], "ssa-null-meta",
        "URL name stamped"
    );
    assert_eq!(body["metadata"]["namespace"], "default");
    let uid = body["metadata"]["uid"]
        .as_str()
        .expect("uid assigned on create");
    assert_eq!(uid.len(), 36, "v4 UUID shape");
    assert_eq!(body["apiVersion"], "v1");
    assert_eq!(body["kind"], "ConfigMap");
    let live = get(&r, "/api/v1/namespaces/default/configmaps/ssa-null-meta").await;
    assert_eq!(live["metadata"]["uid"], uid);
}

#[tokio::test]
async fn ssa_rejects_a_foreign_name_kind_or_api_version_before_any_read() {
    let (backend, inner, r) = fresh();
    let mut watch = watch_cms(&inner).await;
    backend.reset(0, DeleteFault::Conflict);
    // A different name: the pre-fix path overwrote it with the URL name.
    let (st, body) = apply(
        r.clone(),
        "ssa-url-name",
        &cm(json!({"name": "ssa-other-name"}), json!({"k": "v"})),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "BadRequest");
    assert_eq!(
        body["message"],
        "the name of the object (ssa-other-name) does not match the name on the URL (ssa-url-name)"
    );
    // A foreign kind / apiVersion: the pre-fix path retyped the object.
    let (st, body) = apply(
        r.clone(),
        "ssa-url-name",
        &json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "ssa-url-name"}, "spec": {}}),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("kind: Invalid value: \"Service\""),
        "{body}"
    );
    let (st, body) = apply(
        r.clone(),
        "ssa-url-name",
        &json!({"apiVersion": "v2", "kind": "ConfigMap", "metadata": {"name": "ssa-url-name"}}),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("apiVersion: Invalid value: \"v2\""),
        "{body}"
    );
    assert_eq!(backend.counts(), (0, 0, 0), "all rejected before any read");
    assert_no_event(&mut watch, "foreign identity").await;

    // An absent / empty name is "no opinion" and takes the URL name.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = apply(
        r.clone(),
        "ssa-url-name",
        &cm(json!({"name": ""}), json!({"k": "v"})),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    assert_eq!(body["metadata"]["name"], "ssa-url-name");
}

#[tokio::test]
async fn ssa_update_keeps_the_stored_identity_and_gains_only_its_fields() {
    let (backend, _inner, r) = fresh();
    let path = seed_cm(&r, "ssa-keep-id", json!([])).await;
    let created = get(&r, &path).await;
    let uid = created["metadata"]["uid"].as_str().unwrap().to_string();
    backend.reset(0, DeleteFault::Conflict);
    // No `metadata` at all: the stored name / namespace / uid survive.
    let (st, body) = apply(
        r.clone(),
        "ssa-keep-id",
        &json!({"apiVersion": "v1", "kind": "ConfigMap", "data": {"extra": "1"}}),
        "?fieldManager=tools",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["name"], "ssa-keep-id");
    assert_eq!(body["metadata"]["namespace"], "default");
    assert_eq!(
        body["metadata"]["uid"], uid,
        "uid carried from the stored object"
    );
    assert_eq!(body["data"]["base"], "1", "unowned fields survive");
    assert_eq!(body["data"]["extra"], "1");
    let entries = body["metadata"]["managedFields"].as_array().unwrap();
    let mine = entries
        .iter()
        .find(|e| e["manager"] == "tools")
        .expect("tools entry");
    assert_eq!(
        mine["fieldsV1"],
        json!({"f:data": {"f:extra": {}}}),
        "{entries:?}"
    );
    let live = get(&r, &path).await;
    assert_eq!(live["metadata"]["uid"], uid);
}
