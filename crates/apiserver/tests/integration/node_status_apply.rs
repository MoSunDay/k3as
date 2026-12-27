//! Third-round APIServer review (P1): server-side apply on the Node status
//! subresource -- `PATCH /api/v1/nodes/<name>/status` with an apply
//! Content-Type -- is confined to `.status` of an EXISTING node.
//!
//! Pre-fix the dispatch rode the main-resource `apply::do_apply`, so a
//! `nodes/status` apply could rewrite `spec` / `metadata` (smuggling
//! labels, annotations, even a deletion stamp past the status-writability
//! contract) and CREATE the Node when it was absent. Covered here over the
//! counting backend (`delete_fault_support`): only `.status` lands while
//! spec / metadata survive byte-for-byte; missing node -> `404` with zero
//! writes (never a create); body without `.status` -> `422`; uid fence
//! (`409`); stale RV (`409`) and malformed RV (`400`, zero reads); the
//! request-identity checks (`400` on a foreign kind / apiVersion / name /
//! non-object metadata); field-manager ownership, the ownership prune, the
//! cross-manager conflict (`409`) and `force`; and the `?dryRun=All` refusal.

use crate::delete_fault_support;
use crate::node_status_apply_support;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::StorageBackend;

use delete_fault_support::{get, send, DeleteFault};
use node_status_apply_support::{apply_body, fresh, seed, status_apply, uid_of};

#[tokio::test]
async fn status_apply_writes_only_status_and_never_spec_or_metadata() {
    let (backend, _inner, r) = fresh();
    let path = seed(&r, "n-only-status").await;
    backend.reset(0, DeleteFault::Conflict);
    let mut body = apply_body(
        "n-only-status",
        json!({"phase": "Running", "capacity": {"cpu": "8"}}),
    );
    // Smuggled edits through the status route: labels, the server-owned
    // Orphan marker, a spec change and a name change.
    body["metadata"] = json!({
        "labels": {"smuggled": "true"},
        "annotations": {"init-pro.io/deletion-propagation": "Orphan"},
    });
    body["spec"] = json!({"providerID": "tampered"});
    let (st, resp) = status_apply(r.clone(), "n-only-status", &body, "?fieldManager=kubelet").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(
        resp["status"]["phase"], "Running",
        "the applied status lands"
    );
    assert_eq!(
        resp["spec"]["providerID"], "init-pro://worker-1",
        "spec untouched"
    );
    assert_eq!(
        resp["metadata"]["labels"],
        json!({"role": "agent"}),
        "metadata untouched (no smuggled label)"
    );
    assert!(
        resp["metadata"]["annotations"].is_null(),
        "no smuggled Orphan marker: {}",
        resp["metadata"]
    );
    assert_eq!(resp["metadata"]["name"], "n-only-status");
    let mf = resp["metadata"]["managedFields"]
        .as_array()
        .expect("managedFields");
    let entry = mf
        .iter()
        .find(|e| e["manager"] == "kubelet")
        .expect("kubelet ownership entry");
    assert_eq!(entry["operation"], "Apply");
    assert!(entry["fieldsV1"].get("f:status").is_some(), "{entry}");
    assert!(entry["fieldsV1"].get("f:spec").is_none(), "{entry}");
    assert!(entry["fieldsV1"].get("f:metadata").is_none(), "{entry}");
    assert_eq!(backend.counts(), (1, 1, 0), "one read, one CAS write");
    // The stored object is what the response projected.
    let live = get(&r, &path).await;
    assert_eq!(live["status"]["phase"], "Running");
    assert_eq!(live["spec"]["providerID"], "init-pro://worker-1");
    assert_eq!(live["metadata"]["labels"], json!({"role": "agent"}));

    // Ownership prune confined to `.status`: a second apply by the same
    // manager that omits `capacity` drops it (it owns it), while a field it
    // never owned (`spec.providerID`, set by the seed PUT) survives.
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = status_apply(
        r.clone(),
        "n-only-status",
        &apply_body("n-only-status", json!({"phase": "Ready"})),
        "?fieldManager=kubelet",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "Ready");
    // The owned LEAF is pruned (`api::apply::remove_path` drops leaves; an
    // emptied parent object may remain -- the pre-existing main-resource
    // prune behavior, unchanged here).
    let capacity = resp["status"]["capacity"]
        .as_object()
        .expect("capacity container");
    assert!(capacity.is_empty(), "the owned cpu leaf is pruned: {resp}");
    assert_eq!(resp["spec"]["providerID"], "init-pro://worker-1");
}

#[tokio::test]
async fn status_apply_on_missing_node_is_404_and_never_creates() {
    let (backend, inner, r) = fresh();
    backend.reset(0, DeleteFault::Conflict);
    let before = inner.current_revision().await.unwrap();
    let (st, body) = status_apply(
        r.clone(),
        "n-absent",
        &apply_body("n-absent", json!({"phase": "Running"})),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["reason"], "NotFound");
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
    assert_eq!(
        inner.current_revision().await.unwrap(),
        before,
        "no write happened"
    );
    assert_eq!(
        send(r, "GET", "/api/v1/nodes/n-absent", None).await.0,
        StatusCode::NOT_FOUND,
        "the status route never creates"
    );
}

#[tokio::test]
async fn status_apply_without_status_is_422_with_zero_writes() {
    let (backend, _inner, r) = fresh();
    let path = seed(&r, "n-no-status").await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = status_apply(
        r.clone(),
        "n-no-status",
        &json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n-no-status"}, "spec": {"x": 1}}),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "Invalid");
    assert!(
        body["message"].as_str().unwrap().contains(".status"),
        "{body}"
    );
    assert_eq!(backend.counts(), (0, 0, 0), "rejected before any read");
    let live = get(&r, &path).await;
    assert!(live["spec"].get("x").is_none(), "nothing persisted: {live}");
}

#[tokio::test]
async fn status_apply_honours_the_uid_fence_and_the_rv_precondition() {
    let (backend, inner, r) = fresh();
    let path = seed(&r, "n-fence").await;
    let uid = uid_of(&inner, "n-fence").await;
    let rv = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();

    // A status apply for a previous incarnation must not land on this one.
    backend.reset(0, DeleteFault::Conflict);
    let mut body = apply_body("n-fence", json!({"phase": "Running"}));
    body["metadata"]["uid"] = json!("stale-incarnation");
    let (st, resp) = status_apply(r.clone(), "n-fence", &body, "").await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes");

    // Matching uid + fresh RV: accepted.
    backend.reset(0, DeleteFault::Conflict);
    let mut body = apply_body("n-fence", json!({"phase": "Running"}));
    body["metadata"]["uid"] = json!(uid);
    body["metadata"]["resourceVersion"] = json!(rv);
    let (st, resp) = status_apply(r.clone(), "n-fence", &body, "").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "Running");

    // Stale RV (the object moved on): the exact storage 409, zero writes.
    backend.reset(0, DeleteFault::Conflict);
    let mut body = apply_body("n-fence", json!({"phase": "Ready"}));
    body["metadata"]["resourceVersion"] = json!(rv);
    let (st, resp) = status_apply(r.clone(), "n-fence", &body, "").await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes");
    assert_eq!(get(&r, &path).await["status"]["phase"], "Running");

    // Malformed RV: 400 before any read/write.
    backend.reset(0, DeleteFault::Conflict);
    let mut body = apply_body("n-fence", json!({"phase": "Ready"}));
    body["metadata"]["resourceVersion"] = json!("not-a-number");
    let (st, resp) = status_apply(r.clone(), "n-fence", &body, "").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["reason"], "Invalid");
    assert_eq!(backend.counts(), (0, 0, 0), "zero reads/writes");
    backend.reset(0, DeleteFault::Conflict);
    let mut body = apply_body("n-fence", json!({"phase": "Ready"}));
    body["metadata"]["resourceVersion"] = json!(5);
    let (st, _) = status_apply(r, "n-fence", &body, "").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(backend.counts(), (0, 0, 0));
}

#[tokio::test]
async fn status_apply_rejects_a_foreign_identity_before_any_read() {
    let (backend, _inner, r) = fresh();
    seed(&r, "n-identity").await;
    backend.reset(0, DeleteFault::Conflict);
    let cases: Vec<(Value, &str)> = vec![
        (json!({"kind": "Pod", "status": {"phase": "x"}}), "kind"),
        (
            json!({"apiVersion": "v2", "status": {"phase": "x"}}),
            "apiVersion",
        ),
        (
            json!({"metadata": {"name": "some-other-node"}, "status": {"phase": "x"}}),
            "name",
        ),
        (
            json!({"metadata": "x", "status": {"phase": "x"}}),
            "metadata",
        ),
    ];
    for (body, what) in cases {
        let (st, resp) = status_apply(r.clone(), "n-identity", &body, "").await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{what}: {resp}");
        assert_eq!(resp["reason"], "BadRequest", "{what}: {resp}");
        let message = resp["message"].as_str().unwrap();
        assert!(
            match what {
                "kind" => message.starts_with("kind: Invalid value: \"Pod\""),
                "apiVersion" => message.starts_with("apiVersion: Invalid value: \"v2\""),
                "name" => message.contains("does not match the name on the URL"),
                _ => message.starts_with("metadata: Invalid value:"),
            },
            "{what}: {message}"
        );
    }
    assert_eq!(backend.counts(), (0, 0, 0), "all rejected before any read");
    // The name mismatch is the upstream `checkName` wording verbatim.
    let (st, resp) = status_apply(
        r.clone(),
        "n-identity",
        &json!({"metadata": {"name": "other"}, "status": {"phase": "x"}}),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        resp["message"],
        "the name of the object (other) does not match the name on the URL (n-identity)"
    );
    // `metadata: null` is the zero value (no opinion): the apply proceeds.
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = status_apply(
        r,
        "n-identity",
        &json!({"metadata": null, "status": {"phase": "ok"}}),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "ok");
    assert_eq!(resp["metadata"]["name"], "n-identity", "identity preserved");
}

#[tokio::test]
async fn status_apply_conflicts_with_another_manager_unless_forced() {
    let (backend, _inner, r) = fresh();
    seed(&r, "n-conflict").await;
    let (st, resp) = status_apply(
        r.clone(),
        "n-conflict",
        &apply_body("n-conflict", json!({"phase": "Running"})),
        "?fieldManager=a",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = status_apply(
        r.clone(),
        "n-conflict",
        &apply_body("n-conflict", json!({"phase": "Ready"})),
        "?fieldManager=b",
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert!(
        resp["message"]
            .as_str()
            .unwrap()
            .contains("\"a\" owns \"status.phase\""),
        "{resp}"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes on conflict");
    assert_eq!(
        get(&r, "/api/v1/nodes/n-conflict").await["status"]["phase"],
        "Running"
    );
    let (st, resp) = status_apply(
        r.clone(),
        "n-conflict",
        &apply_body("n-conflict", json!({"phase": "Ready"})),
        "?fieldManager=b&force=true",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "Ready", "force takes ownership");
    let mf = &resp["metadata"]["managedFields"];
    let entries = mf.as_array().unwrap();
    assert!(entries.iter().any(|e| e["manager"] == "b"), "{mf}");
    assert!(
        entries.iter().all(|e| e["manager"] != "a"),
        "the disowned manager's entry is gone: {mf}"
    );
}

#[tokio::test]
async fn status_apply_clears_status_with_null_and_refuses_dry_run() {
    let (backend, _inner, r) = fresh();
    let path = seed(&r, "n-clear").await;
    let (st, _) = status_apply(
        r.clone(),
        "n-clear",
        &apply_body("n-clear", json!({"phase": "Running"})),
        "?fieldManager=a",
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = status_apply(
        r.clone(),
        "n-clear",
        &apply_body("n-clear", json!(null)),
        "?fieldManager=a",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert!(resp.get("status").is_none(), "status cleared: {resp}");
    assert_eq!(backend.counts(), (1, 1, 0));
    assert!(get(&r, &path).await.get("status").is_none());

    // `?dryRun=All` has no projection on this route: refused, zero writes.
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = status_apply(
        r,
        "n-clear",
        &apply_body("n-clear", json!({"phase": "x"})),
        "?fieldManager=a&dryRun=All",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["reason"], "Unsupported");
    assert_eq!(backend.counts(), (0, 0, 0));
}
