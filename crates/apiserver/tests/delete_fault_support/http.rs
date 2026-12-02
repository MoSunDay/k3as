//! In-process HTTP helpers for the delete-fault harness (Q10 JSON wire).
#![allow(dead_code)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use storage::StorageBackend;
use tower::ServiceExt;

use super::DeleteFaultBackend;

/// One router over the fault-injecting store (state is Arc-shared, so
/// cloning the router keeps the SAME tunnel registry across requests).
pub fn app(store: Arc<dyn StorageBackend>) -> axum::Router {
    let mut reg = api::SchemaRegistry::with_core_v1();
    api::initpro::register(&mut reg);
    api::agent::register(&mut reg);
    api::networking::register(&mut reg);
    apiserver::api_app(Arc::new(reg), store, "127.0.0.1:6443".to_string())
}

/// One in-process request -> `(status, decoded JSON body)`.
pub async fn send(
    router: axum::Router,
    method: &str,
    uri: &str,
    body: Option<(&str, Vec<u8>)>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    if let Some((ct, _)) = &body {
        b = b.header("content-type", *ct);
    }
    let req = match body {
        Some((_, bytes)) => b.body(Body::from(bytes)),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `application/json` body helper.
pub fn json_body(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some(("application/json", serde_json::to_vec(v).unwrap()))
}

/// GET one object (asserts 200).
pub async fn get(router: &axum::Router, path: &str) -> Value {
    let (st, body) = send(router.clone(), "GET", path, None).await;
    assert_eq!(st, StatusCode::OK);
    body
}

/// POST a ConfigMap; returns its item path.
pub async fn seed_cm(router: &axum::Router, name: &str, finalizers: Value) -> String {
    let cm = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": name, "namespace": "default", "finalizers": finalizers},
        "data": {"base": "1"},
    });
    let (st, body) = send(
        router.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "seed create: {body}");
    format!("/api/v1/namespaces/default/configmaps/{name}")
}

/// POST a Node; returns its item path.
pub async fn seed_node(router: &axum::Router, name: &str, finalizers: Value) -> String {
    let node = json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": name, "finalizers": finalizers},
    });
    let (st, body) = send(router.clone(), "POST", "/api/v1/nodes", json_body(&node)).await;
    assert_eq!(st, StatusCode::CREATED, "node create: {body}");
    format!("/api/v1/nodes/{name}")
}

/// Read the raw stored blob of one object (no RV projection) through the
/// harness backend; panics when absent.
pub async fn raw_key(
    backend: &DeleteFaultBackend,
    group: &str,
    resource: &str,
    namespace: &str,
    name: &str,
) -> Value {
    backend
        .raw(&storage::Key::new(group, resource, namespace, name))
        .await
        .expect("raw blob present")
}

/// `metadata.resourceVersion` of one object.
pub async fn rv_of(router: &axum::Router, path: &str) -> u64 {
    get(router, path).await["metadata"]["resourceVersion"]
        .as_str()
        .expect("projected RV")
        .parse()
        .expect("numeric RV")
}

/// Register a node tunnel and return its `parkToken`.
pub async fn register_token(router: &axum::Router, node: &str) -> String {
    let (st, ack) = send(
        router.clone(),
        "POST",
        &format!("/api/v1/nodes/{node}/tunnel/register"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "register failed: {ack}");
    ack["parkToken"]
        .as_str()
        .expect("ack carries parkToken")
        .to_string()
}

/// Probe a tunnel credential: `404` = still valid (unknown relay id),
/// `401` = the node's tunnel state was forgotten.
pub async fn relay_probe(router: axum::Router, node: &str, token: &str) -> StatusCode {
    let (st, _) = send(
        router,
        "POST",
        &format!("/api/v1/nodes/{node}/tunnel/responses/no-such-id?parkToken={token}"),
        json_body(&json!({"status": 200, "headers": {}})),
    )
    .await;
    st
}

/// A `DELETE` with a raw query string (already percent-encoded).
pub async fn delete_q(router: axum::Router, path: &str, query: &str) -> (StatusCode, Value) {
    send(router, "DELETE", &format!("{path}?{query}"), None).await
}

/// A `DELETE` with an optional `propagationPolicy` and RV precondition.
pub async fn delete(
    router: axum::Router,
    path: &str,
    rv: Option<&str>,
    policy: Option<&str>,
) -> (StatusCode, Value) {
    let mut q = String::new();
    if let Some(rv) = rv {
        q.push_str(&format!("resourceVersion={rv}"));
    }
    if let Some(policy) = policy {
        if !q.is_empty() {
            q.push('&');
        }
        q.push_str(&format!("propagationPolicy={policy}"));
    }
    let uri = if q.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{q}")
    };
    send(router, "DELETE", &uri, None).await
}
