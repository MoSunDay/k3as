//! Review regression: DELETE options travel in TWO transports upstream -- the
//! query string (`?resourceVersion=` / `?propagationPolicy=` / `?dryRun=`,
//! always served here) and a `v1.DeleteOptions` JSON body (what
//! `kubectl delete --cascade=orphan` and client-go send, previously IGNORED:
//! `preconditions.uid` was not enforced and a body `propagationPolicy` was
//! silently dropped). Contract (`item_delete_options`):
//!
//!  - an EMPTY body / `{}` / `null` is fully compatible;
//!  - `preconditions.uid` must match the object just read (after the RV
//!    check, before the dry-run projection / the delete mode) -> `409
//!    Conflict` with ZERO writes, on the hard- and the soft-delete path;
//!  - `preconditions.resourceVersion` / `propagationPolicy` are merged with
//!    the query; the SAME option in both with DIFFERENT values -> `400`;
//!  - a malformed body (wrong `kind`, non-object `preconditions`, wrong
//!    types, non-object body, non-JSON) is a `400 Invalid` BEFORE any read;
//!  - `dryRun` from the body is merged with the query (projection, no write).

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete_q, get, json_body, seed_cm, seed_node, send, DeleteFault, DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

const MARKER: &str = "init-pro.io/deletion-propagation";

/// `DELETE` with a JSON body (what client-go sends).
async fn delete_body(r: &axum::Router, path: &str, body: &Value) -> (StatusCode, Value) {
    send(
        r.clone(),
        "DELETE",
        path,
        Some(("application/json", serde_json::to_vec(body).unwrap())),
    )
    .await
}

async fn assert_gone(r: &axum::Router, path: &str) {
    assert_eq!(
        send(r.clone(), "GET", path, None).await.0,
        StatusCode::NOT_FOUND,
        "object must be gone"
    );
}

fn uid_of(v: &Value) -> String {
    v["metadata"]["uid"].as_str().expect("uid").to_string()
}

#[tokio::test]
async fn empty_bodies_are_fully_compatible() {
    let (backend, r) = fresh();
    for body in [
        json!({}),
        json!(null),
        json!({"kind": "DeleteOptions", "apiVersion": "v1"}),
    ] {
        let path = seed_cm(&r, "do-empty", json!([])).await;
        backend.reset(0, DeleteFault::Conflict);
        let (st, out) = delete_body(&r, &path, &body).await;
        assert_eq!(st, StatusCode::OK, "{body}: {out}");
        assert_eq!(
            backend.counts(),
            (1, 0, 1),
            "{body}: one read, one CAS delete"
        );
        assert!(backend.delete_revisions()[0].is_some(), "CAS delete");
        assert_gone(&r, &path).await;
    }
    // The plain no-body form is unchanged.
    let path = seed_cm(&r, "do-empty", json!([])).await;
    let (st, out) = send(r.clone(), "DELETE", &path, None).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn uid_precondition_is_enforced_on_the_hard_delete_path() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "do-uid", json!([])).await;
    let uid = uid_of(&get(&r, &path).await);
    backend.reset(0, DeleteFault::Conflict);

    // Mismatch (the recreated-incarnation fence): 409, ZERO writes.
    let opts = json!({"kind": "DeleteOptions", "apiVersion": "v1",
                      "preconditions": {"uid": "00000000-0000-0000-0000-000000000000"}});
    let (st, out) = delete_body(&r, &path, &opts).await;
    assert_eq!(st, StatusCode::CONFLICT, "{out}");
    assert_eq!(out["reason"], "Conflict", "{out}");
    assert!(
        out["message"]
            .as_str()
            .unwrap()
            .contains("Precondition failed: UID in precondition"),
        "{out}"
    );
    assert_eq!(backend.counts(), (1, 0, 0), "one read, zero writes");
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);

    // Matching uid -> the delete lands.
    let (st, out) = delete_body(&r, &path, &json!({"preconditions": {"uid": uid}})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_gone(&r, &path).await;

    // An empty uid is "no precondition".
    let path = seed_cm(&r, "do-uid", json!([])).await;
    let (st, out) = delete_body(&r, &path, &json!({"preconditions": {"uid": ""}})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn uid_precondition_is_enforced_on_the_soft_delete_path() {
    let (backend, r) = fresh();
    let path = seed_node(&r, "do-uid-soft", json!(["example.com/hold"])).await;
    backend.reset(0, DeleteFault::Conflict);

    let opts = json!({"kind": "DeleteOptions", "preconditions": {"uid": "not-the-uid"}});
    let (st, out) = delete_body(&r, &path, &opts).await;
    assert_eq!(st, StatusCode::CONFLICT, "{out}");
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes: no stamp");
    let live = get(&r, &path).await;
    assert!(
        live["metadata"].get("deletionTimestamp").is_none(),
        "{live}"
    );

    // Matching uid -> the soft-delete stamp lands.
    let uid = uid_of(&live);
    let (st, out) = delete_body(&r, &path, &json!({"preconditions": {"uid": uid}})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert!(out["metadata"]["deletionTimestamp"].is_string(), "{out}");
    // 3 reads = the 409 attempt, the GET for the uid, the matching attempt.
    assert_eq!(backend.counts(), (3, 1, 0), "one stamp write, no delete");
}

#[tokio::test]
async fn rv_precondition_from_the_body_is_the_cas_revision() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "do-rv", json!([])).await;
    let rv = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();
    backend.reset(0, DeleteFault::Conflict);

    // Stale (a revision the object never had) -> 409 from the
    // precondition, no write.
    let stale =
        json!({"preconditions": {"resourceVersion": (rv.parse::<u64>().unwrap() + 1).to_string()}});
    let (st, out) = delete_body(&r, &path, &stale).await;
    assert_eq!(st, StatusCode::CONFLICT, "{out}");
    assert_eq!(backend.counts(), (1, 0, 0));

    // Matching -> the storage CAS carries exactly that revision.
    let (st, out) = delete_body(
        &r,
        &path,
        &json!({"preconditions": {"resourceVersion": rv}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(
        backend.delete_revisions(),
        vec![Some(rv.parse::<u64>().unwrap())]
    );
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn query_and_body_must_agree() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "do-agree", json!([])).await;
    backend.reset(0, DeleteFault::Conflict);

    // Same option in both with DIFFERENT values -> 400 Invalid, no read.
    let (st, out) = send(
        r.clone(),
        "DELETE",
        &format!("{path}?propagationPolicy=Background"),
        Some((
            "application/json",
            br#"{"propagationPolicy":"Orphan"}"#.to_vec(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "Invalid", "{out}");
    assert_eq!(backend.counts(), (0, 0, 0), "rejected before any read");

    let (st, out) = send(
        r.clone(),
        "DELETE",
        &format!("{path}?resourceVersion=7"),
        Some((
            "application/json",
            br#"{"preconditions":{"resourceVersion":"8"}}"#.to_vec(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(backend.counts(), (0, 0, 0), "rejected before any read");

    // Agreeing values (and the body alone) are fine.
    let (st, out) = send(
        r.clone(),
        "DELETE",
        &format!("{path}?resourceVersion=7"),
        Some((
            "application/json",
            br#"{"preconditions":{"resourceVersion":"7"}}"#.to_vec(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "rv 7 is stale: {out}");
    let (st, out) = delete_body(&r, &path, &json!({"propagationPolicy": "Background"})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn malformed_bodies_are_rejected_before_any_read() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "do-malformed", json!([])).await;
    backend.reset(0, DeleteFault::Conflict);
    let cases: Vec<Value> = vec![
        json!({"kind": "Pod", "preconditions": {"uid": "x"}}),
        json!({"preconditions": "x"}),
        json!({"preconditions": {"uid": 5}}),
        json!({"preconditions": {"resourceVersion": "abc"}}),
        json!({"preconditions": {"resourceVersion": 12}}),
        json!({"propagationPolicy": 5}),
        json!({"dryRun": "All"}),
        json!({"dryRun": [1]}),
        json!([1, 2]),
        json!("scalar"),
    ];
    for body in &cases {
        let (st, out) = delete_body(&r, &path, body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {out}");
        assert_eq!(out["reason"], "Invalid", "{body}: {out}");
        assert_eq!(
            backend.counts(),
            (0, 0, 0),
            "{body}: rejected before any read"
        );
    }
    // Non-JSON bytes.
    let (st, out) = send(
        r.clone(),
        "DELETE",
        &path,
        Some(("application/json", b"{not json".to_vec())),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "Invalid", "{out}");
    assert_eq!(backend.counts(), (0, 0, 0));
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn propagation_policy_and_dry_run_from_the_body() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "do-orphan", json!(["example.com/hold"])).await;
    backend.reset(0, DeleteFault::Conflict);

    // Body propagationPolicy=Orphan -> the soft-delete stamp carries the marker.
    let (st, out) = delete_body(&r, &path, &json!({"propagationPolicy": "Orphan"})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(
        out.pointer("/metadata/annotations")
            .and_then(|a| a.get(MARKER)),
        Some(&json!("Orphan")),
        "{out}"
    );

    // Body dryRun (merged with the query): projection only.
    backend.reset(0, DeleteFault::Conflict);
    let (st, out) = delete_body(&r, &path, &json!({"dryRun": ["All"]})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(backend.counts(), (1, 0, 0), "zero writes");
    let (st, out) = send(
        r.clone(),
        "DELETE",
        &format!("{path}?dryRun=All"),
        Some(("application/json", br#"{"dryRun":["All"]}"#.to_vec())),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(backend.counts(), (2, 0, 0), "zero writes");

    // A malformed body dryRun is still a 400 Invalid.
    let (st, out) = delete_body(&r, &path, &json!({"dryRun": ["Bogus"]})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "Invalid", "{out}");
    assert_eq!(backend.counts(), (2, 0, 0));

    // Complete: the DELETE event carries the marker.
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = delete_q(
        r.clone(),
        &path,
        "propagationPolicy=Orphan&resourceVersion=1",
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "a stale explicit RV still 409s");
    let mut live = get(&r, &path).await;
    live["metadata"]["finalizers"] = json!([]);
    let (st, out) = send(r.clone(), "PUT", &path, json_body(&live)).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    let prev = backend.deleted_prev();
    assert_eq!(prev.len(), 1);
    assert_eq!(
        prev[0]
            .pointer("/metadata/annotations")
            .and_then(|a| a.get(MARKER)),
        Some(&json!("Orphan"))
    );
}

/// Review fix: the `propagationPolicy` vocabulary is VALIDATED (an unknown
/// value used to be read as "not Orphan" and took the default cascade) and
/// the deprecated `?orphanDependents=` twin is honoured when no policy is
/// given (`true` used to be never read -- a silent cascade). Malformed
/// values answer `400 Invalid` BEFORE any read, from either transport.
#[tokio::test]
async fn propagation_policy_vocabulary_and_orphan_dependents_twin() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "do-policy", json!(["example.com/hold"])).await;
    backend.reset(0, DeleteFault::Conflict);

    // Unknown policy values (query AND body): 400 Invalid naming the set.
    for query in ["propagationPolicy=orphan", "propagationPolicy=Bogus"] {
        let (st, out) = delete_q(r.clone(), &path, query).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{query}: {out}");
        assert_eq!(out["reason"], "Invalid", "{query}: {out}");
        assert!(
            out["message"]
                .as_str()
                .is_some_and(|m| m.contains("must be one of Background, Foreground, Orphan")),
            "{query}: {out}"
        );
    }
    let (st, out) = delete_body(&r, &path, &json!({"propagationPolicy": "bogus"})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "Invalid", "{out}");
    // A malformed twin is a 400 too (never a silently ignored option).
    let (st, out) = delete_q(r.clone(), &path, "orphanDependents=yes").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "Invalid", "{out}");
    assert_eq!(
        backend.counts(),
        (0, 0, 0),
        "every rejection precedes the read"
    );

    // The twin alone decides: `true` -> the Orphan marker rides the
    // finalizer-gated soft-delete stamp (exactly like ?propagationPolicy=Orphan).
    let (st, out) = delete_q(r.clone(), &path, "orphanDependents=true").await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert!(out["metadata"]["deletionTimestamp"].is_string(), "{out}");
    assert_eq!(
        out.pointer("/metadata/annotations")
            .and_then(|a| a.get(MARKER)),
        Some(&json!("Orphan")),
        "{out}"
    );

    // An explicit policy wins over the twin: Foreground (simplified to
    // Background by the delete loop) -> stamped, NO marker.
    let path = seed_cm(&r, "do-policy-fg", json!(["example.com/hold"])).await;
    let (st, out) = delete_q(
        r.clone(),
        &path,
        "orphanDependents=true&propagationPolicy=Foreground",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert!(out["metadata"]["deletionTimestamp"].is_string(), "{out}");
    assert!(
        out.pointer("/metadata/annotations")
            .and_then(|a| a.get(MARKER))
            .is_none(),
        "the policy wins over the twin: {out}"
    );
}

#[tokio::test]
async fn cluster_scoped_and_grouped_entries_accept_the_body() {
    let (backend, r) = fresh();
    let node = seed_node(&r, "do-node", json!([])).await;
    let np = json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                    "metadata": {"name": "do-np", "namespace": "default"},
                    "spec": {"ingress": [{"ports": [{"protocol": "TCP", "port": 80}]}]}});
    let (st, out) = send(
        r.clone(),
        "POST",
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies",
        json_body(&np),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{out}");
    backend.reset(0, DeleteFault::Conflict);

    let (st, out) = delete_body(&r, &node, &json!({"preconditions": {"uid": "wrong"}})).await;
    assert_eq!(st, StatusCode::CONFLICT, "{out}");
    assert_eq!(backend.counts(), (1, 0, 0));
    let (st, out) = delete_body(&r, &node, &json!({"kind": "DeleteOptions"})).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_gone(&r, &node).await;

    let (st, out) = delete_body(
        &r,
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies/do-np",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_gone(
        &r,
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies/do-np",
    )
    .await;
}
