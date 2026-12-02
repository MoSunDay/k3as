//! Review regression (fail-closed `?dryRun=`, Q59 supported subset): a
//! `dryRun` query used to be read ONLY by the DELETE route -- every other
//! write route silently ignored it and PERFORMED the real write (a client
//! asking "preview, do not change" got a mutation). Contract now:
//!
//!  - DELETE keeps its real projection (`item_delete::dry_run_response`);
//!  - every OTHER write route (create / replace / the three patch flavours
//!    incl. server-side apply -- and the subresource / tunnel / exec routes
//!    in `dry_run_subresources.rs`) answers `400 Unsupported` for a valid
//!    `All` with ZERO writes -- the request was understood, the projection
//!    is simply not offered;
//!  - a malformed value (`Bogus`) is `400 Invalid`, a REPEATED key is
//!    rejected by the extractor as a plain-text `400` (axum `Query` over
//!    `serde_urlencoded`: duplicate field) -- neither reaches a handler.

mod delete_fault_support;
mod dry_run_support;

use axum::http::StatusCode;
use serde_json::{json, Value};

use dry_run_support::{
    assert_no_write, cm, delete_q, fresh, get, ic, json_body, np, pod, reject, rv_of, seed,
    seed_cm, seed_node, send, DeleteFault, CM, IC, NP,
};

#[tokio::test]
async fn create_routes_answer_unsupported_with_zero_writes() {
    let (backend, r) = fresh();
    for (collection, body, path) in [
        (CM, cm("dry-cm"), format!("{CM}/dry-cm")),
        (
            "/api/v1/nodes",
            json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "dry-node"}}),
            "/api/v1/nodes/dry-node".to_string(),
        ),
        (NP, np("dry-np"), format!("{NP}/dry-np")),
        (IC, ic("dry-ic"), format!("{IC}/dry-ic")),
    ] {
        let resp = reject(
            &r,
            "POST",
            &format!("{collection}?dryRun=All"),
            json_body(&body),
            "Unsupported",
        )
        .await;
        assert!(
            resp["message"].as_str().unwrap().contains("dryRun"),
            "{resp}"
        );
        assert_eq!(
            send(r.clone(), "GET", &path, None).await.0,
            StatusCode::NOT_FOUND,
            "nothing created at {path}"
        );
    }
    // The four reads are this test's own 404 probes; nothing was written.
    assert_eq!(backend.counts(), (4, 0, 0), "no write");
}

#[tokio::test]
async fn replace_and_patch_routes_answer_unsupported_with_zero_writes() {
    let (backend, r) = fresh();
    let cm_path = seed(&r, CM, &cm("dry-replace")).await;
    let np_path = seed(&r, NP, &np("dry-replace")).await;
    let ic_path = seed(&r, IC, &ic("dry-replace")).await;
    let node_path = seed_node(&r, "dry-replace", json!([])).await;
    let rvs = [
        rv_of(&r, &cm_path).await,
        rv_of(&r, &np_path).await,
        rv_of(&r, &ic_path).await,
        rv_of(&r, &node_path).await,
    ];
    backend.reset(0, DeleteFault::Conflict);

    // Replace: core namespaced / core cluster / grouped namespaced / grouped cluster.
    for path in [&cm_path, &node_path, &np_path, &ic_path] {
        let mut body = get(&r, path).await;
        body["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("resourceVersion");
        reject(
            &r,
            "PUT",
            &format!("{path}?dryRun=All"),
            json_body(&body),
            "Unsupported",
        )
        .await;
    }

    // The three patch flavours on the core item (grouped items share the dispatch).
    let patch = json!({"data": {"base": "patched"}});
    for (ct, uri, body) in [
        (
            "application/json-patch+json",
            format!("{cm_path}?dryRun=All"),
            json!([{"op": "replace", "path": "/data/base", "value": "patched"}]),
        ),
        (
            "application/merge-patch+json",
            format!("{cm_path}?dryRun=All"),
            patch.clone(),
        ),
        (
            "application/apply-patch+yaml",
            format!("{cm_path}?fieldManager=mgr&dryRun=All"),
            cm("dry-replace"),
        ),
        (
            "application/strategic-merge-patch+json",
            format!("{cm_path}?dryRun=All"),
            patch.clone(),
        ),
    ] {
        reject(
            &r,
            "PATCH",
            &uri,
            Some((ct, serde_json::to_vec(&body).unwrap())),
            "Unsupported",
        )
        .await;
    }

    for (path, rv) in [
        cm_path.as_str(),
        np_path.as_str(),
        ic_path.as_str(),
        node_path.as_str(),
    ]
    .into_iter()
    .zip(rvs)
    {
        assert_no_write(&backend, &r, path, rv).await;
    }
    assert_eq!(get(&r, &cm_path).await["data"]["base"], "1", "untouched");
}

#[tokio::test]
async fn malformed_and_repeated_values_fail_closed() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "dry-malformed", json!([])).await;
    let rv = rv_of(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);

    // Malformed value -> 400 Invalid on every route family.
    reject(
        &r,
        "POST",
        &format!("{CM}?dryRun=Bogus"),
        json_body(&cm("dry-bogus")),
        "Invalid",
    )
    .await;
    let mut body = get(&r, &path).await;
    body["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("resourceVersion");
    reject(
        &r,
        "PUT",
        &format!("{path}?dryRun=all"),
        json_body(&body),
        "Invalid",
    )
    .await;
    reject(
        &r,
        "PATCH",
        &format!("{path}?dryRun="),
        json_body(&json!({"data": {"base": "x"}})),
        "Invalid",
    )
    .await;
    let pod_path = seed(&r, "/api/v1/namespaces/default/pods", &pod("dry-pod")).await;
    reject(
        &r,
        "POST",
        &format!("{pod_path}/exec?dryRun=Bogus"),
        None,
        "Invalid",
    )
    .await;
    assert_eq!(
        send(r.clone(), "GET", &format!("{CM}/dry-bogus"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Repeated key -> the typed extractors reject it (plain text, not a
    // Status): create / replace / patch / apply / delete.
    for (method, uri, body) in [
        (
            "POST",
            format!("{CM}?dryRun=All&dryRun=All"),
            json_body(&cm("dry-dup")),
        ),
        (
            "PUT",
            format!("{path}?dryRun=All&dryRun=All"),
            json_body(&body),
        ),
        (
            "PATCH",
            format!("{path}?fieldManager=m&dryRun=All&dryRun=All"),
            Some((
                "application/merge-patch+json",
                br#"{"data":{"base":"x"}}"#.to_vec(),
            )),
        ),
        ("DELETE", format!("{path}?dryRun=All&dryRun=All"), None),
    ] {
        let (st, resp) = send(r.clone(), method, &uri, body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{method} {uri}");
        assert_eq!(
            resp,
            Value::Null,
            "a plain-text extractor rejection, not JSON: {resp}"
        );
    }
    // `exec` reads a flat `HashMap` query (a repeated key folds to the last
    // value, no extractor error): the route guard still fails closed.
    reject(
        &r,
        "POST",
        &format!("{pod_path}/exec?dryRun=All&dryRun=All"),
        None,
        "Unsupported",
    )
    .await;
    assert_eq!(
        send(r.clone(), "GET", &format!("{CM}/dry-dup"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_no_write(&backend, &r, &path, rv).await;
}

#[tokio::test]
async fn delete_keeps_its_dry_run_projection() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "dry-delete", json!([])).await;
    let rv = rv_of(&r, &path).await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_q(r.clone(), &path, "dryRun=All").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "ConfigMap", "{body}");
    assert_no_write(&backend, &r, &path, rv).await;
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);
}
