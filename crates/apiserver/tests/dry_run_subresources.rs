//! Review regression (fail-closed `?dryRun=`, Q59 supported subset), the
//! subresource / relay half of `dry_run_writes.rs`: the status subresources
//! (`pods/status`, `nodes/status`), pod binding, the node tunnel surface
//! (register / next / respond) and `pods/exec` have NO dry-run projection,
//! so `?dryRun=All` is a `400 Unsupported` with ZERO side effects -- the
//! guard runs before the body is parsed / the relay is dialled / a
//! credential is looked up; `tunnel/next` authenticates FIRST (a bad
//! credential is 401 even with dryRun, a valid one gets the 400 and never
//! parks). Before the fix every one of them silently performed the write.

mod delete_fault_support;
mod dry_run_support;

use axum::http::StatusCode;
use serde_json::json;

use dry_run_support::{
    assert_no_write, fresh, get, json_body, pod, register_token, reject, rv_of, seed, seed_node,
    send, DeleteFault,
};

#[tokio::test]
async fn status_binding_and_relay_routes_answer_unsupported() {
    let (backend, r) = fresh();
    let pod_path = seed(&r, "/api/v1/namespaces/default/pods", &pod("dry-pod")).await;
    let node_path = seed_node(&r, "dry-node", json!([])).await;
    let (pod_rv, node_rv) = (rv_of(&r, &pod_path).await, rv_of(&r, &node_path).await);
    backend.reset(0, DeleteFault::Conflict);

    // Status subresources (PUT pods/status, PUT + PATCH nodes/status).
    reject(
        &r,
        "PUT",
        &format!("{pod_path}/status?dryRun=All"),
        json_body(&json!({"status": {"phase": "Running"}})),
        "Unsupported",
    )
    .await;
    reject(
        &r,
        "PUT",
        &format!("{node_path}/status?dryRun=All"),
        json_body(&json!({"status": {"phase": "Ready"}})),
        "Unsupported",
    )
    .await;
    reject(
        &r,
        "PATCH",
        &format!("{node_path}/status?dryRun=All"),
        Some((
            "application/merge-patch+json",
            br#"{"status":{"phase":"Ready"}}"#.to_vec(),
        )),
        "Unsupported",
    )
    .await;

    // Binding: the guard runs before the body is even parsed (an empty body
    // would otherwise be a different 400 -- and a valid one a real write).
    reject(
        &r,
        "POST",
        &format!("{pod_path}/binding?dryRun=All"),
        None,
        "Unsupported",
    )
    .await;

    // Tunnel register: no parkToken handed out, nothing registered.
    let resp = reject(
        &r,
        "POST",
        &format!("{node_path}/tunnel/register?dryRun=All"),
        None,
        "Unsupported",
    )
    .await;
    assert!(resp.get("parkToken").is_none(), "{resp}");

    // Tunnel respond: the guard runs BEFORE the credential lookup.
    reject(
        &r,
        "POST",
        &format!("{node_path}/tunnel/responses/no-such-id?parkToken=bogus&dryRun=All"),
        json_body(&json!({"status": 200, "headers": {}})),
        "Unsupported",
    )
    .await;

    // Exec: the guard runs before the command validation / relay.
    reject(
        &r,
        "POST",
        &format!("{pod_path}/exec?dryRun=All"),
        None,
        "Unsupported",
    )
    .await;

    assert_no_write(&backend, &r, &pod_path, pod_rv).await;
    assert_no_write(&backend, &r, &node_path, node_rv).await;
    let live = get(&r, &pod_path).await;
    assert!(
        live["status"]["phase"].is_null(),
        "no status written: {live}"
    );
    assert!(live["spec"]["nodeName"].is_null(), "not bound: {live}");

    // `tunnel/next` authenticates FIRST (a bad credential is 401 even with
    // dryRun); a valid credential gets the 400 and never parks.
    let (st, _) = send(
        r.clone(),
        "GET",
        &format!("{node_path}/tunnel/next?parkToken=bogus&dryRun=All"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let token = register_token(&r, "dry-node").await;
    reject(
        &r,
        "GET",
        &format!("{node_path}/tunnel/next?parkToken={token}&dryRun=All"),
        None,
        "Unsupported",
    )
    .await;
}
