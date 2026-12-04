//! Review regression (fail-closed `?dryRun=`, Q59 supported subset), the
//! subresource / relay half of `dry_run_writes.rs`: the status subresources
//! (`pods/status`, `nodes/status`), pod binding, the node tunnel surface
//! (register / next / respond) and `pods/exec` have NO dry-run projection,
//! so `?dryRun=All` is a `400 Unsupported` with ZERO side effects -- the
//! guard runs before the body is parsed / the relay is dialled / a
//! credential is looked up; `tunnel/next` authenticates FIRST (a bad
//! credential is 401 even with dryRun, a valid one gets the 400 and never
//! parks) -- and WITHOUT taking the seat first (a dry-run long-poll used to
//! replace the agent's live park with a dead seat, so the next relayed
//! kubelet request failed until the agent re-polled). Before the fix every
//! one of them silently performed the write.

mod delete_fault_support;
mod dry_run_support;

use std::time::Duration;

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

/// Review fix: the `?dryRun=All` guard on `tunnel/next` runs BEFORE the
/// park seat is taken. Before, the handler parked first and answered 400
/// afterwards -- REPLACING the agent's live long-poll with a dead seat (its
/// receiver dropped with the rejected request), so the next relayed kubelet
/// request answered "tunnel not live" until the agent noticed and re-polled.
#[tokio::test]
async fn dry_run_next_leaves_the_agents_live_park_intact() {
    const NODE: &str = "dry-node";
    let (_backend, r) = fresh();
    // A node whose kubelet is unreachable directly (port 1) and a pod bound
    // to it: every pod-log request falls back to the reverse tunnel.
    let node = json!({
        "apiVersion": "v1", "kind": "Node",
        "metadata": {"name": NODE, "annotations": {"init-pro.io/kubelet-port": "1"}},
        "status": {"addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]}
    });
    seed(&r, "/api/v1/nodes", &node).await;
    let mut bound = pod("dry-pod");
    bound["spec"]["nodeName"] = json!(NODE);
    let pod_path = seed(&r, "/api/v1/namespaces/default/pods", &bound).await;
    let token = register_token(&r, NODE).await;

    // The agent's live long-poll: answers whatever request it is handed.
    let agent = {
        let (r, token) = (r.clone(), token.clone());
        tokio::spawn(async move {
            let (st, req) = send(
                r.clone(),
                "GET",
                &format!("/api/v1/nodes/{NODE}/tunnel/next?parkToken={token}"),
                None,
            )
            .await;
            assert_eq!(st, StatusCode::OK, "long-poll handed a request: {req}");
            assert_eq!(req["method"], "GET", "{req}");
            let id = req["id"].as_str().expect("relay id").to_string();
            // A JSON-shaped kubelet answer so the shared (JSON) sender can
            // read the relayed body back: the bytes pass through verbatim
            // (Q31).
            let (st, out) = send(
                r,
                "POST",
                &format!("/api/v1/nodes/{NODE}/tunnel/responses/{id}?parkToken={token}"),
                json_body(&json!({"status": 200,
                                  "headers": {"content-type": "application/json"},
                                  "bodyB64": "eyJyZWxheSI6Im9rIn0="})),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{out}");
        })
    };
    // Let the park seat (rest_watch.rs precedent: a bounded settle sleep).
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The dry-run long-poll with the VALID credential: 400 Unsupported ...
    reject(
        &r,
        "GET",
        &format!("/api/v1/nodes/{NODE}/tunnel/next?parkToken={token}&dryRun=All"),
        None,
        "Unsupported",
    )
    .await;
    // ... and the agent's park survived it: a relayed kubelet request still
    // round-trips through the SAME seat (no "tunnel not live").
    let (st, body) = send(r.clone(), "GET", &format!("{pod_path}/log"), None).await;
    assert_eq!(st, StatusCode::OK, "relayed through the live park: {body}");
    assert_eq!(body, json!({"relay": "ok"}), "the agent's answer, verbatim");
    agent.await.unwrap();
}
