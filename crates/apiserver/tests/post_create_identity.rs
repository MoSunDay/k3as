//! POST create identity / metadata guards (read-only review P2).
//!
//! `POST /api/v1/namespaces/<ns>/<resource>` used to skip the request
//! identity guards PUT / PATCH / apply already ran: a foreign `kind` /
//! `apiVersion` was silently retyped by `set_type_meta`, a non-object
//! `metadata` was persisted verbatim, an empty `metadata.name` leaked the
//! storage layer's `400 invalid storage key`, and a body namespace that
//! contradicted the path was silently ignored. Covered here over an
//! `EmbeddedStorage` whose handle proves ZERO writes on every rejection.

use std::sync::Arc;

use api::SchemaRegistry;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, KeyPrefix, StorageBackend};
use tower::ServiceExt;

const CM: &str = "/api/v1/namespaces/default/configmaps";

fn app(store: Arc<EmbeddedStorage>) -> axum::Router {
    let any: Arc<dyn StorageBackend> = store;
    apiserver::api_app(
        Arc::new(SchemaRegistry::with_core_v1()),
        any,
        "127.0.0.1:6443".into(),
    )
}

async fn post(uri: &str, body: Value, store: Arc<EmbeddedStorage>) -> (StatusCode, Value) {
    let resp = app(store.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let code = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Every ConfigMap stored under `namespace` (proves zero writes).
async fn stored(store: &EmbeddedStorage, namespace: &str) -> Vec<String> {
    store
        .list(&KeyPrefix::new(
            "",
            "configmaps",
            Some(namespace.to_string()),
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.value["metadata"]["name"].as_str().unwrap().to_string())
        .collect()
}

fn cm(name: &str) -> Value {
    json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": name, "namespace": "default"},
        "data": {"k": "v"}
    })
}

#[tokio::test]
async fn post_rejects_a_foreign_kind_or_api_version() {
    let store = Arc::new(EmbeddedStorage::new());
    for (what, body) in [
        (
            "kind",
            json!({"kind": "Pod", "metadata": {"name": "x"}, "spec": {}}),
        ),
        (
            "apiVersion",
            json!({"apiVersion": "v2", "kind": "ConfigMap", "metadata": {"name": "x"}}),
        ),
        (
            "group",
            json!({"apiVersion": "apps/v1", "kind": "ConfigMap", "metadata": {"name": "x"}}),
        ),
    ] {
        let (code, resp) = post(CM, body, store.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{what}: {resp}");
        assert_eq!(resp["reason"], "BadRequest", "{what}: {resp}");
        let message = resp["message"].as_str().unwrap();
        assert!(
            match what {
                "kind" => message.starts_with("kind: Invalid value: \"Pod\""),
                _ => message.starts_with("apiVersion: Invalid value:"),
            },
            "{what}: {message}"
        );
    }
    assert!(stored(&store, "default").await.is_empty(), "zero writes");
}

#[tokio::test]
async fn post_normalizes_or_rejects_a_non_object_metadata() {
    let store = Arc::new(EmbeddedStorage::new());
    for bad in [json!("x"), json!(7), json!(["a"])] {
        let mut body = cm("bad");
        body["metadata"] = bad.clone();
        let (code, resp) = post(CM, body, store.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}: {resp}");
        assert!(
            resp["message"]
                .as_str()
                .unwrap()
                .starts_with("metadata: Invalid value:"),
            "{resp}"
        );
    }
    assert!(stored(&store, "default").await.is_empty(), "zero writes");

    // `metadata: null` is the zero value: removed, then name / namespace /
    // uid are stamped from the request (the name comes from generateName).
    let (code, resp) = post(
        CM,
        json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": null}),
        store.clone(),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "no name: {resp}");
    assert!(stored(&store, "default").await.is_empty());
    let (code, resp) = post(
        CM,
        json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "null-meta"}
        }),
        store.clone(),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["metadata"]["name"], "null-meta");
    assert_eq!(resp["metadata"]["namespace"], "default");
    assert!(resp["metadata"]["uid"]
        .as_str()
        .is_some_and(|u| !u.is_empty()));
}

#[tokio::test]
async fn post_empty_name_is_absent_not_an_invalid_storage_key() {
    let store = Arc::new(EmbeddedStorage::new());
    // Empty name + generateName -> the upstream random-suffix create.
    let mut body = cm("");
    body["metadata"]["generateName"] = json!("gen-");
    let (code, resp) = post(CM, body, store.clone()).await;
    assert_eq!(code, StatusCode::CREATED, "{resp}");
    let name = resp["metadata"]["name"].as_str().unwrap();
    assert!(name.starts_with("gen-") && name.len() > 4, "{name}");

    // Empty name without generateName -> the 422 "a name is required"
    // (never the storage layer's `invalid storage key`).
    let (code, resp) = post(CM, cm(""), store.clone()).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["reason"], "Invalid");
    assert!(
        resp["message"]
            .as_str()
            .unwrap()
            .contains("a name is required"),
        "{resp}"
    );
    assert_eq!(
        stored(&store, "default").await.len(),
        1,
        "only the generated create"
    );

    // A non-string name is a 400 (the PUT-side `check_url_name` shape rule).
    let mut body = cm("n");
    body["metadata"]["name"] = json!(123);
    let (code, resp) = post(CM, body, store).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{resp}");
    assert!(
        resp["message"]
            .as_str()
            .unwrap()
            .starts_with("metadata.name: Invalid value:"),
        "{resp}"
    );
}

#[tokio::test]
async fn post_reconciles_the_body_namespace_with_the_path() {
    let store = Arc::new(EmbeddedStorage::new());
    // A contradicting namespace is a 400, zero writes.
    let mut body = cm("ns-mismatch");
    body["metadata"]["namespace"] = json!("other");
    let (code, resp) = post(CM, body, store.clone()).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{resp}");
    assert!(
        resp["message"]
            .as_str()
            .unwrap()
            .contains("must match the request namespace default"),
        "{resp}"
    );
    assert!(stored(&store, "default").await.is_empty());
    assert!(stored(&store, "other").await.is_empty());

    // An absent namespace is defaulted from the URI.
    let mut body = cm("ns-defaulted");
    body["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("namespace");
    let (code, resp) = post(CM, body, store.clone()).await;
    assert_eq!(code, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["metadata"]["namespace"], "default");

    // A matching namespace is accepted.
    let (code, resp) = post(CM, cm("ns-same"), store.clone()).await;
    assert_eq!(code, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["metadata"]["namespace"], "default");
    let mut names = stored(&store, "default").await;
    names.sort();
    assert_eq!(names, vec!["ns-defaulted", "ns-same"]);
}

#[tokio::test]
async fn post_defaults_absent_type_meta_and_rejects_a_non_object_body() {
    let store = Arc::new(EmbeddedStorage::new());
    // Absent kind / apiVersion are stamped from the served resource.
    let (code, resp) = post(
        CM,
        json!({"metadata": {"name": "typed"}, "data": {"k": "v"}}),
        store.clone(),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["apiVersion"], "v1");
    assert_eq!(resp["kind"], "ConfigMap");
    // A scalar / array body is a 400 (never persisted as a non-object blob).
    for bad in [json!("x"), json!([1, 2])] {
        let (code, resp) = post(CM, bad.clone(), store.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}: {resp}");
    }
    assert_eq!(stored(&store, "default").await, vec!["typed"]);
}
