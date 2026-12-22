//! T1.2b wire-level CRUD round-trip against the embedded store (no network,
//! no real etcd — ADR Q17). Mirrors `discovery_http.rs`: the real axum handlers
//! via axum's in-process `oneshot` transport.
//!
//! Covers: create/get/list/update(CAS)/delete/patch + scope rules + grouped
//! (init-pro.io) CRUD. Server-side apply field-manager is deferred to T1.2c.

use std::sync::Arc;

use api::SchemaRegistry;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};
use tower::ServiceExt;

fn served() -> SchemaRegistry {
    let mut reg = SchemaRegistry::with_core_v1();
    api::initpro::register(&mut reg);
    // A3: the generic routes serve `agents` as-is — no apiserver-src changes.
    api::agent::register(&mut reg);
    // S53 (Q64 review P1-①): NetworkPolicy subset-admission regression
    // coverage needs the networking.k8s.io/v1 group served (as the real
    // server does).
    api::networking::register(&mut reg);
    reg
}

/// One router over a fresh embedded store (state is Arc-shared, so cloning the
/// router keeps the same store across requests).
fn app() -> axum::Router {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    apiserver::api_app(Arc::new(served()), store, "127.0.0.1:6443".to_string())
}

async fn send(
    router: axum::Router,
    method: &str,
    uri: &str,
    body: Option<(&str, Vec<u8>)>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    if let Some((ct, _)) = body {
        b = b.header("content-type", ct);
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
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

fn json_body(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some(("application/json", serde_json::to_vec(v).unwrap()))
}

fn cm(name: &str, data: Value, rv: Option<&str>) -> Value {
    let mut meta = json!({ "name": name, "namespace": "default" });
    if let Some(r) = rv {
        meta["resourceVersion"] = json!(r);
    }
    json!({ "apiVersion": "v1", "kind": "ConfigMap", "metadata": meta, "data": data })
}

#[tokio::test]
async fn create_get_roundtrip() {
    let r = app();
    let (st, body) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("cm1", json!({"k": "v"}), None)),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body["kind"], "ConfigMap");
    assert_eq!(body["metadata"]["namespace"], "default");
    let rv = body["metadata"]["resourceVersion"]
        .as_str()
        .expect("resourceVersion set");
    assert!(!rv.is_empty());
    assert_eq!(body["data"]["k"], "v");

    let (st, body) = send(r, "GET", "/api/v1/namespaces/default/configmaps/cm1", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["metadata"]["resourceVersion"], rv);
    assert_eq!(body["data"]["k"], "v");
}

#[tokio::test]
async fn create_already_exists_is_409() {
    let r = app();
    let (st, _) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("dup", json!({}), None)),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, body) = send(
        r,
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("dup", json!({}), None)),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["reason"], "AlreadyExists");
}

#[tokio::test]
async fn get_not_found_is_404() {
    let r = app();
    let (st, body) = send(r, "GET", "/api/v1/namespaces/default/configmaps/nope", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["reason"], "NotFound");
}

#[tokio::test]
async fn list_empty_then_populated() {
    let r = app();
    let (st, body) = send(
        r.clone(),
        "GET",
        "/api/v1/namespaces/default/configmaps",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["kind"], "ConfigMapList");
    assert_eq!(body["items"].as_array().unwrap().len(), 0);
    assert!(body["metadata"]["resourceVersion"].as_str().is_some());

    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("a", json!({}), None)),
    )
    .await;
    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("b", json!({}), None)),
    )
    .await;
    let (st, body) = send(r, "GET", "/api/v1/namespaces/default/configmaps", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn update_cas_conflict_on_stale_resourceversion() {
    let r = app();
    let (_, body) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("c", json!({"a": "1"}), None)),
    )
    .await;
    let rv = body["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();

    // correct rv -> 200, new rv assigned
    let (st, body) = send(
        r.clone(),
        "PUT",
        "/api/v1/namespaces/default/configmaps/c",
        json_body(&cm("c", json!({"a": "2"}), Some(&rv))),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rv2 = body["metadata"]["resourceVersion"].as_str().unwrap();
    assert_ne!(rv2, rv);

    // stale rv (the old one) -> 409 Conflict
    let (st, body) = send(
        r.clone(),
        "PUT",
        "/api/v1/namespaces/default/configmaps/c",
        json_body(&cm("c", json!({"a": "3"}), Some(&rv))),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["reason"], "Conflict");
}

#[tokio::test]
async fn delete_then_get_404() {
    let r = app();
    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("d", json!({}), None)),
    )
    .await;
    let (st, body) = send(
        r.clone(),
        "DELETE",
        "/api/v1/namespaces/default/configmaps/d",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["kind"], "ConfigMap");
    let (st, _) = send(r, "GET", "/api/v1/namespaces/default/configmaps/d", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn patch_strategic_merge_deep_merges_data() {
    let r = app();
    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("p", json!({"a": "1"}), None)),
    )
    .await;

    let patch = json!({ "data": { "b": "2" } });
    let (st, body) = send(
        r.clone(),
        "PATCH",
        "/api/v1/namespaces/default/configmaps/p",
        Some((
            "application/strategic-merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["a"], "1"); // preserved
    assert_eq!(body["data"]["b"], "2"); // merged in
}

#[tokio::test]
async fn patch_merge_patch_replaces_data() {
    let r = app();
    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("m", json!({"a": "1"}), None)),
    )
    .await;

    // RFC 7386 merge-patch on a scalar map merges too (data is a map of scalars).
    let patch = json!({ "data": { "b": "2" } });
    let (st, body) = send(
        r,
        "PATCH",
        "/api/v1/namespaces/default/configmaps/m",
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["a"], "1");
    assert_eq!(body["data"]["b"], "2");
}

#[tokio::test]
async fn patch_json_patch_adds_field() {
    let r = app();
    send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        json_body(&cm("j", json!({"a": "1"}), None)),
    )
    .await;

    let patch = json!([ { "op": "add", "path": "/data/b", "value": "2" } ]);
    let (st, body) = send(
        r,
        "PATCH",
        "/api/v1/namespaces/default/configmaps/j",
        Some((
            "application/json-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["a"], "1");
    assert_eq!(body["data"]["b"], "2");
}

#[tokio::test]
async fn cluster_scoped_namespace_crud() {
    let r = app();
    let ns = json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": "ns1" } });
    let (st, body) = send(r.clone(), "POST", "/api/v1/namespaces", json_body(&ns)).await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body["kind"], "Namespace");

    let (st, body) = send(r, "GET", "/api/v1/namespaces/ns1", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["metadata"]["name"], "ns1");
}

#[tokio::test]
async fn scope_mismatch_yields_404() {
    let r = app();
    // namespaced resource via the cluster (no-namespace) create path -> 404
    let (st, _) = send(
        r.clone(),
        "POST",
        "/api/v1/configmaps",
        json_body(&cm("x", json!({}), None)),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // cluster-scoped resource via the namespaced list path -> 404
    let (st, _) = send(r, "GET", "/api/v1/namespaces/default/nodes", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unknown_resource_is_404() {
    let r = app();
    let (st, body) = send(r, "GET", "/api/v1/fabricated", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["reason"], "NotFound");
}

#[tokio::test]
async fn grouped_crd_crud() {
    let r = app();
    let lr = json!({ "apiVersion": "init-pro.io/v1", "kind": "LuaRouter", "metadata": { "name": "lr1", "namespace": "default" }, "spec": { "routes": [] } });
    let (st, body) = send(
        r.clone(),
        "POST",
        "/apis/init-pro.io/v1/namespaces/default/luarouters",
        json_body(&lr),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body["kind"], "LuaRouter");

    let (st, body) = send(
        r.clone(),
        "GET",
        "/apis/init-pro.io/v1/namespaces/default/luarouters",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["kind"], "LuaRouterList");
    assert_eq!(body["items"].as_array().unwrap().len(), 1);

    let (st, _) = send(
        r,
        "GET",
        "/apis/init-pro.io/v1/namespaces/default/luarouters/lr1",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

/// A3: the `Agent` resource rides the same generic CRUD routes — full
/// lifecycle: POST -> GET one -> GET list -> merge-patch status -> DELETE ->
/// 404. Mirrors [`grouped_crd_crud`].
#[tokio::test]
async fn agents_crud() {
    let r = app();
    let agent = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Agent",
        "metadata": { "name": "ag1", "namespace": "default" },
        "spec": { "prompt": "hi", "nodeSelector": { "disk": "ssd" } },
        "status": { "phase": "Pending" }
    });

    // CREATE -> 201 with the Agent kind echoed back.
    let (st, body) = send(
        r.clone(),
        "POST",
        "/apis/init-pro.io/v1/namespaces/default/agents",
        json_body(&agent),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body["kind"], "Agent");
    assert_eq!(body["status"]["phase"], "Pending");

    // GET one -> OK.
    let (st, _) = send(
        r.clone(),
        "GET",
        "/apis/init-pro.io/v1/namespaces/default/agents/ag1",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // GET list -> AgentList with exactly one item.
    let (st, body) = send(
        r.clone(),
        "GET",
        "/apis/init-pro.io/v1/namespaces/default/agents",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["kind"], "AgentList");
    assert_eq!(body["items"].as_array().unwrap().len(), 1);

    // PATCH (RFC 7386 merge) flips the status phase.
    let patch = json!({ "status": { "phase": "Running" } });
    let (st, body) = send(
        r.clone(),
        "PATCH",
        "/apis/init-pro.io/v1/namespaces/default/agents/ag1",
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["status"]["phase"], "Running");
    assert_eq!(body["spec"]["prompt"], "hi"); // untouched by the merge

    // DELETE -> OK, then GET one again -> 404.
    let (st, body) = send(
        r.clone(),
        "DELETE",
        "/apis/init-pro.io/v1/namespaces/default/agents/ag1",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["kind"], "Agent");
    let (st, _) = send(
        r,
        "GET",
        "/apis/init-pro.io/v1/namespaces/default/agents/ag1",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_pagination_key_cursor() {
    let r = app();
    for i in 0..5 {
        send(
            r.clone(),
            "POST",
            "/api/v1/namespaces/default/configmaps",
            json_body(&cm(&format!("c{i}"), json!({}), None)),
        )
        .await;
    }
    // page size 2 -> 2 items + a continue token
    let (st, body) = send(
        r.clone(),
        "GET",
        "/api/v1/namespaces/default/configmaps?limit=2",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    let cont = body["metadata"]["continue"].as_str().unwrap();
    assert!(
        !cont.is_empty(),
        "continue token must be set when more pages remain"
    );

    // follow the cursor -> next page
    let next = format!("/api/v1/namespaces/default/configmaps?limit=2&continue={cont}");
    let (st, body) = send(r, "GET", &next, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
}

/// S53 (Q64 review P1-①): the PATCH write path runs the same subset
/// admission as create/replace — a VALID NetworkPolicy (TCP port) is
/// created, then a merge-patch smuggling an out-of-subset SCTP port must
/// be rejected 422 (a patch previously bypassed the create-path gate),
/// leaving the stored object untouched.
#[tokio::test]
async fn patch_runs_subset_admission_netpol() {
    let r = app();
    let np = json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": "np-patch-admit", "namespace": "default"},
        "spec": {
            "podSelector": {},
            "policyTypes": ["Ingress"],
            "ingress": [{"ports": [{"protocol": "TCP", "port": 80}]}],
        },
    });
    let (st, _) = send(
        r.clone(),
        "POST",
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies",
        json_body(&np),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // merge-patch smuggling SCTP ports past the create-path gate -> 422
    let patch = json!({"spec": {"ingress": [{"ports": [{"protocol": "SCTP", "port": 81}]}]}});
    let (st, body) = send(
        r.clone(),
        "PATCH",
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies/np-patch-admit",
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["reason"], "Invalid");
    assert!(
        body["message"].as_str().is_some_and(|m| m.contains("SCTP")),
        "rejection must name the out-of-subset protocol: {body}"
    );

    // the stored object is untouched (the rejected write never landed)
    let (st, body) = send(
        r,
        "GET",
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies/np-patch-admit",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["spec"]["ingress"][0]["ports"][0]["protocol"], "TCP");
    assert_eq!(body["spec"]["ingress"][0]["ports"][0]["port"], 80);
}

#[tokio::test]
async fn list_rejects_negative_limit_empty_in_set_and_supports_rv_field_selector() {
    let r = app();
    for (name, app_label) in [("cm-a", "alpha"), ("cm-b", "beta")] {
        let obj = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": name, "labels": {"app": app_label}},
            "data": {"k": name}
        });
        let (st, _) = send(
            r.clone(),
            "POST",
            "/api/v1/namespaces/default/configmaps",
            Some(("application/json", serde_json::to_vec(&obj).unwrap())),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
    }

    // Bug B36: negative limit must fail closed with 400 Bad Request.
    let (st, _) = send(
        r.clone(),
        "GET",
        "/api/v1/namespaces/default/configmaps?limit=-5",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Bug B35: empty `in ()` / `notin ()` must fail closed with 400 Bad Request.
    let (st, _) = send(
        r.clone(),
        "GET",
        "/api/v1/namespaces/default/configmaps?labelSelector=app%20in%20()",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Bug B35: fieldSelector on projected metadata.resourceVersion matches accurately.
    let (st, list_all) = send(
        r.clone(),
        "GET",
        "/api/v1/namespaces/default/configmaps",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rv_b = list_all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["metadata"]["name"] == "cm-b")
        .unwrap()["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, by_rv) = send(
        r.clone(),
        "GET",
        &format!(
            "/api/v1/namespaces/default/configmaps?fieldSelector=metadata.resourceVersion%3D{rv_b}"
        ),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let items = by_rv["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["metadata"]["name"], "cm-b");

    // Verify indexed selector reflects subsequent create without stale reads.
    let obj_c = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": "cm-c", "labels": {"app": "alpha"}},
        "data": {"k": "cm-c"}
    });
    let (st, _) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        Some(("application/json", serde_json::to_vec(&obj_c).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, alphas) = send(
        r,
        "GET",
        "/api/v1/namespaces/default/configmaps?labelSelector=app%3Dalpha",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let names: Vec<&str> = alphas["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["metadata"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["cm-a", "cm-c"]);
}
