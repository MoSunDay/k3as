//! Node status SSA ownership across subresources (read-only review P2).
//!
//! Pre-fix, `api::apply::ManagedFieldEntry` had no `subresource`, so the
//! SAME field manager applying main -> `nodes/status` -> main replaced its
//! main-resource `Apply` entry with `f:status`; the next main apply then
//! pruned the status (and whatever main fields the manager no longer
//! "owned") -- a data-loss sequence for the kubelet, which registers a Node
//! and heartbeats its status under one manager name.
//!
//! Covered over the counting backend (`delete_fault_support`):
//!  - main -> status -> main by one manager keeps BOTH the main fields
//!    (spec / labels, refreshed by the second main apply) and the status,
//!    and records two managed-fields identities for the manager -- the main
//!    entry without `subresource` and the status entry with
//!    `"subresource": "status"` (the upstream wire field);
//!  - conflicts stay inside a subresource: another manager's status apply
//!    conflicts (`409`) with the status owner, its MAIN apply does not, and
//!    a forced status apply steals only the status ownership.

use crate::delete_fault_support;
use crate::node_status_apply_support;

use axum::http::StatusCode;
use serde_json::{json, Value};

use delete_fault_support::{get, json_body, send};
use node_status_apply_support::{apply_body, fresh, seed, status_apply};

/// A main-resource apply body for `node` (no `.status`: a main apply of the
/// kubelet's registration shape).
fn main_apply_body(node: &str, zone: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": node, "labels": {"role": "agent", "zone": zone}},
        "spec": {"providerID": "init-pro://worker-1", "unschedulable": false}
    })
}

/// One main-resource apply: `PATCH /api/v1/nodes/<name>?fieldManager=<mgr>`.
async fn main_apply(
    r: axum::Router,
    node: &str,
    body: &Value,
    manager: &str,
) -> (StatusCode, Value) {
    let (_, bytes) = json_body(body).unwrap();
    send(
        r,
        "PATCH",
        &format!("/api/v1/nodes/{node}?fieldManager={manager}"),
        Some((node_status_apply_support::APPLY_CT, bytes)),
    )
    .await
}

/// The manager's `(subresource)` identities in `metadata.managedFields`.
fn identities(body: &Value, manager: &str) -> Vec<Option<String>> {
    body["metadata"]["managedFields"]
        .as_array()
        .expect("managedFields array")
        .iter()
        .filter(|e| e["manager"] == manager)
        .map(|e| {
            e.get("subresource")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

#[tokio::test]
async fn same_manager_main_status_main_keeps_main_fields_and_status() {
    let (backend, _inner, r) = fresh();
    let path = seed(&r, "n-seq").await;

    // 1. main apply: the manager takes ownership of spec / labels.
    let (st, resp) = main_apply(
        r.clone(),
        "n-seq",
        &main_apply_body("n-seq", "a"),
        "kubelet",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["spec"]["unschedulable"], false);
    assert_eq!(resp["metadata"]["labels"]["zone"], "a");
    assert_eq!(identities(&resp, "kubelet"), vec![None], "{resp}");

    // 2. the SAME manager applies the status subresource.
    let (st, resp) = status_apply(
        r.clone(),
        "n-seq",
        &apply_body(
            "n-seq",
            json!({"phase": "Running", "capacity": {"cpu": "8"}}),
        ),
        "?fieldManager=kubelet",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "Running");
    assert_eq!(resp["spec"]["providerID"], "init-pro://worker-1");
    assert_eq!(resp["metadata"]["labels"]["zone"], "a");
    let mut ids = identities(&resp, "kubelet");
    ids.sort();
    assert_eq!(
        ids,
        vec![None, Some("status".to_string())],
        "main + status identities: {resp}"
    );

    // 3. the same manager re-applies the MAIN resource. Pre-fix this
    //    replaced / pruned against the single `f:status` entry: the status
    //    and the manager's main ownership were lost.
    backend.reset(0, delete_fault_support::DeleteFault::Conflict);
    let (st, resp) = main_apply(
        r.clone(),
        "n-seq",
        &main_apply_body("n-seq", "b"),
        "kubelet",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(backend.counts(), (1, 1, 0), "one read, one CAS write");
    assert_eq!(
        resp["metadata"]["labels"]["zone"], "b",
        "main apply refreshes labels"
    );
    assert_eq!(resp["metadata"]["labels"]["role"], "agent");
    assert_eq!(
        resp["spec"]["providerID"], "init-pro://worker-1",
        "main fields kept"
    );
    assert_eq!(resp["spec"]["unschedulable"], false);
    assert_eq!(
        resp["status"]["phase"], "Running",
        "status kept across the main re-apply"
    );
    assert_eq!(
        resp["status"]["capacity"]["cpu"], "8",
        "status kept across the main re-apply"
    );
    let mut ids = identities(&resp, "kubelet");
    ids.sort();
    assert_eq!(ids, vec![None, Some("status".to_string())], "{resp}");
    let main_entry = resp["metadata"]["managedFields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["manager"] == "kubelet" && e.get("subresource").is_none())
        .expect("main entry");
    assert!(
        main_entry["fieldsV1"].get("f:spec").is_some(),
        "{main_entry}"
    );
    assert!(
        main_entry["fieldsV1"].get("f:status").is_none(),
        "{main_entry}"
    );
    let status_entry = resp["metadata"]["managedFields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["manager"] == "kubelet" && e["subresource"] == "status")
        .expect("status entry");
    assert!(
        status_entry["fieldsV1"].get("f:status").is_some(),
        "{status_entry}"
    );
    assert!(
        status_entry["fieldsV1"].get("f:spec").is_none(),
        "{status_entry}"
    );
    // The stored object is what the response projected.
    let live = get(&r, &path).await;
    assert_eq!(live["status"]["phase"], "Running");
    assert_eq!(live["metadata"]["labels"]["zone"], "b");
}

#[tokio::test]
async fn status_conflicts_and_force_are_confined_to_the_status_subresource() {
    let (backend, _inner, r) = fresh();
    seed(&r, "n-x").await;
    let (st, resp) = main_apply(r.clone(), "n-x", &main_apply_body("n-x", "a"), "kubelet").await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    let (st, resp) = status_apply(
        r.clone(),
        "n-x",
        &apply_body("n-x", json!({"phase": "Running"})),
        "?fieldManager=kubelet",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");

    // Another manager's MAIN apply over its own disjoint fields: no
    // conflict with the status entry (a different subresource), and the
    // status value survives its merge + ownership prune.
    backend.reset(0, delete_fault_support::DeleteFault::Conflict);
    let (st, resp) = main_apply(
        r.clone(),
        "n-x",
        &json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n-x", "labels": {"other": "x"}}
        }),
        "other",
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "main apply does not conflict with status: {resp}"
    );
    assert_eq!(resp["status"]["phase"], "Running", "{resp}");
    assert_eq!(
        identities(&resp, "kubelet"),
        vec![None, Some("status".to_string())],
        "{resp}"
    );

    // Another manager on the status subresource conflicts with the status
    // owner (`409`, zero writes), unless it forces -- and force takes only
    // the status ownership: the kubelet's main entry stays.
    backend.reset(0, delete_fault_support::DeleteFault::Conflict);
    let (st, resp) = status_apply(
        r.clone(),
        "n-x",
        &apply_body("n-x", json!({"phase": "Ready"})),
        "?fieldManager=other",
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");
    assert!(
        resp["message"]
            .as_str()
            .unwrap()
            .contains("\"kubelet\" owns \"status.phase\""),
        "{resp}"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes on conflict");
    let (st, resp) = status_apply(
        r.clone(),
        "n-x",
        &apply_body("n-x", json!({"phase": "Ready"})),
        "?fieldManager=other&force=true",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["status"]["phase"], "Ready");
    assert_eq!(
        identities(&resp, "kubelet"),
        vec![None],
        "main entry kept: {resp}"
    );
    let mut ids = identities(&resp, "other");
    ids.sort();
    assert_eq!(
        ids,
        vec![None, Some("status".to_string())],
        "force added only the status identity: {resp}"
    );
    assert_eq!(
        resp["spec"]["providerID"], "init-pro://worker-1",
        "main bytes kept"
    );
}
