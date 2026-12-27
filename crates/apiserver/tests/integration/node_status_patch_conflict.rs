//! T1.2c parity regression for the Node status subresource PATCH
//! (`PATCH /api/v1/nodes/<name>/status`, `crates/apiserver/src/node_status.rs`):
//! the status route rides the same replay state machine as the generic item
//! PATCH (`patch_conflict::replay_patch`) -- re-GET every round, the RV
//! projected onto the patch target, a JSON-Patch RV `test` prechecked against
//! the live `mod_revision`, explicit RV preconditions never replayed, and
//! `.status` the only writable subtree.
//!
//! Route discipline: `seed_node` returns the **status** path and every PATCH
//! targets it; reads (RV, status) go through `item_path` because the status
//! subresource serves no GET. The generic item PATCH (`item::do_patch`)
//! accepts the `metadata`/`spec` edits the status route must drop, so a
//! wrong-route PATCH would silently test the wrong contract (the
//! metadata/spec/typeMeta immutability test -- `node_status.rs`,
//! `status_patch_drops_metadata_spec_and_type_meta_edits` -- is the one that
//! fails on it and carries a generic-route control).
//!
//! Every test drives the real axum handlers (in-process `oneshot`, Q10 JSON
//! wire) over the fault-injecting backend in `patch_conflict_support/`, so
//! every conflict is deterministic. Covered: stale/fresh merge RV, live and
//! stale JSON-Patch RV `test` (including projected-vs-stale-raw-blob), a CAS
//! conflict replayed on the new base, delete mid-replay (`404`), budget
//! exhaustion (`409`), a non-string RV (`400` before any read/write), and a
//! missing node (`404`).

use crate::patch_conflict_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

use patch_conflict_support::{app, get, merge_patch, send, FlakyBackend, SideEffect};

/// Mirror of the crate-private `patch_conflict::MAX_PATCH_CONFLICT_RETRIES`
/// (retries AFTER the first attempt), used to drive budget exhaustion.
const MAX_RETRIES: usize = 5;

fn fresh(conflicts: usize, side_effect: SideEffect) -> (Arc<FlakyBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let flaky = FlakyBackend::new(inner, conflicts, side_effect);
    let router = app(flaky.clone());
    (flaky, router)
}

fn key(name: &str) -> Key {
    Key::new("", "nodes", "", name)
}

fn json_patch_body(ops: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some((
        "application/json-patch+json",
        serde_json::to_vec(ops).unwrap(),
    ))
}

/// The generic item route of one Node -- the GET target. The `nodes/status`
/// subresource serves only PUT/PATCH (no GET), so reads of the live object
/// (RV, status) always go through here.
fn item_path(name: &str) -> String {
    format!("/api/v1/nodes/{name}")
}

/// The route under test: `PATCH /api/v1/nodes/<name>/status`.
fn status_path(name: &str) -> String {
    format!("{}/status", item_path(name))
}

/// POST a Node with `spec.providerID = init-pro://<name>`, a `role=agent`
/// label and `status.phase = Pending`; returns its **status** path.
///
/// Every PATCH in this file targets the returned path: a PATCH sent to the
/// generic item path instead would be served by `item::do_patch` and
/// silently test the wrong contract (it accepts the `metadata`/`spec` edits
/// the status route must drop), so the seeded path IS the status route and
/// reads must opt into [`item_path`] explicitly.
async fn seed_node(router: &axum::Router, name: &str) -> String {
    let node = json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": name, "labels": {"role": "agent"}},
        "spec": {"providerID": format!("init-pro://{name}")},
        "status": {"phase": "Pending", "capacity": {"cpu": "2"}}
    });
    let (st, body) = send(
        router.clone(),
        "POST",
        "/api/v1/nodes",
        Some(("application/json", serde_json::to_vec(&node).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "seed node: {body}");
    status_path(name)
}

/// The GET-projected live `resourceVersion` of one node (read through the
/// generic item route, never the status subresource).
async fn live_rv(router: &axum::Router, name: &str) -> String {
    get(router, &item_path(name)).await["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn stale_merge_rv_is_409_with_no_replay_and_no_write() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "node-stale-rv";
    let path = seed_node(&r, name).await;
    let rv = live_rv(&r, name).await;
    flaky.reset();

    let patch = json!({
        "metadata": {"resourceVersion": "999999"},
        "status": {"phase": "Running"}
    });
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);
    assert_eq!(
        flaky.counts(),
        (1, 1),
        "one read + one rejected CAS: an explicit RV is never replayed"
    );

    // Zero writes landed: the status and the RV are untouched.
    let after = get(&r, &item_path(name)).await;
    assert_eq!(after["status"]["phase"], "Pending");
    assert_eq!(after["metadata"]["resourceVersion"], rv);
}

#[tokio::test]
async fn fresh_merge_rv_succeeds_in_one_attempt() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "node-fresh-rv";
    let path = seed_node(&r, name).await;
    let rv = live_rv(&r, name).await;
    flaky.reset();

    let patch = json!({
        "metadata": {"resourceVersion": rv},
        "status": {"phase": "Running"}
    });
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"]["phase"], "Running");
    assert_eq!(flaky.counts(), (1, 1), "one read + one CAS write");
    assert!(
        flaky
            .raw(&key(name))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .is_none(),
        "the wire-only RV is stripped before the raw write"
    );
    assert_ne!(
        body["metadata"]["resourceVersion"], rv,
        "the response carries the fresh revision"
    );
}

#[tokio::test]
async fn live_json_patch_rv_test_succeeds_against_the_projected_revision() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "node-live-test";
    let path = seed_node(&r, name).await;
    let rv = live_rv(&r, name).await;
    flaky.reset();

    let ops = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": rv },
        { "op": "replace", "path": "/status/phase", "value": "Running" },
        { "op": "add", "path": "/status/capacity", "value": {"cpu": "8"} }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&ops)).await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"]["phase"], "Running");
    assert_eq!(body["status"]["capacity"]["cpu"], "8");
    assert_eq!(
        flaky.counts(),
        (1, 1),
        "one read + one CAS write, no replay"
    );
    assert!(
        flaky
            .raw(&key(name))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .is_none(),
        "wire-only RV stripped before the raw write"
    );
}

#[tokio::test]
async fn json_patch_rv_test_targets_the_projected_revision_not_the_stale_raw_rv() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "node-raw-stale";
    let path = seed_node(&r, name).await;
    let created = get(&r, &item_path(name)).await;
    let rv1 = created["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();

    // A legacy raw blob (a pre-review binary persisted the caller's RV
    // verbatim on replace; the reviewed PUT strips it) embeds rv1 while
    // mod_revision moves on -- plant it straight in the store, on the
    // generic item blob the status PATCH builds on.
    let mut legacy = flaky.raw(&key(name)).await.unwrap();
    legacy["metadata"]["resourceVersion"] = json!(rv1);
    flaky
        .plant_raw(&key(name), legacy)
        .await
        .expect("plant the legacy blob");
    let rv2 = live_rv(&r, name).await;
    assert_ne!(rv1, rv2, "the planted write bumped the live revision");
    assert_eq!(
        flaky
            .raw(&key(name))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str),
        Some(rv1.as_str()),
        "precondition: the raw blob carries a stale RV"
    );

    // FRESH (projected) RV passes even though the raw blob's RV is stale.
    flaky.reset();
    let ops = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": rv2 },
        { "op": "replace", "path": "/status/phase", "value": "Running" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&ops)).await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"]["phase"], "Running");
    assert_eq!(flaky.counts(), (1, 1), "one read + one CAS write");
    assert!(
        flaky
            .raw(&key(name))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .is_none(),
        "the stale embedded RV is gone after the status write"
    );

    // A STALE RV is not a valid assertion: 409, zero writes.
    flaky.reset();
    let ops = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": rv1 },
        { "op": "replace", "path": "/status/phase", "value": "Failed" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&ops)).await;
    assert_eq!(st, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(flaky.counts(), (1, 0), "zero writes");
    assert_eq!(
        get(&r, &item_path(name)).await["status"]["phase"],
        "Running"
    );
}

#[tokio::test]
async fn stale_json_patch_rv_test_is_409_with_zero_writes() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "node-stale-test";
    let path = seed_node(&r, name).await;
    flaky.reset();

    let ops = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": "999999" },
        { "op": "replace", "path": "/status/phase", "value": "Running" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&ops)).await;
    assert_eq!(st, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);
    assert_eq!(flaky.counts(), (1, 0), "one read, ZERO writes, no replay");

    let after = get(&r, &item_path(name)).await;
    assert_eq!(after["status"]["phase"], "Pending", "object untouched");
}

#[tokio::test]
async fn conflict_without_a_precondition_replays_on_the_new_base() {
    let (flaky, r) = fresh(1, SideEffect::ConcurrentWrite);
    let path = seed_node(&r, "node-replay").await;
    flaky.reset();

    let patch = json!({"status": {"phase": "Running"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"]["phase"], "Running");
    // The replay applied the patch to the NEWEST object: the concurrent
    // writer's field survives the status patch.
    assert_eq!(body["data"]["concurrent"], "winner");
    assert_eq!(flaky.counts(), (2, 2), "re-GET + replay, one rejected CAS");
    // Only `.status` changed; the concurrent metadata write is intact too.
    assert_eq!(body["metadata"]["labels"]["role"], "agent");
}

#[tokio::test]
async fn delete_during_the_replay_is_404_not_a_conflict() {
    let (flaky, r) = fresh(1, SideEffect::Delete);
    let path = seed_node(&r, "node-deleted").await;
    flaky.reset();

    let patch = json!({"status": {"phase": "Running"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["reason"], "NotFound");
    assert_eq!(body["details"]["name"], "node-deleted");
    assert_eq!(flaky.counts(), (2, 1), "the re-read saw the delete");
}

#[tokio::test]
async fn persistent_conflict_exhausts_the_budget_then_returns_the_original_409() {
    let (flaky, r) = fresh(1 + MAX_RETRIES, SideEffect::None);
    let name = "node-exhausted";
    let path = seed_node(&r, name).await;
    flaky.reset();

    let patch = json!({"status": {"phase": "Running"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);
    assert_eq!(
        flaky.counts(),
        (1 + MAX_RETRIES, 1 + MAX_RETRIES),
        "every attempt re-read the live object"
    );

    let after = get(&r, &item_path(name)).await;
    assert_eq!(after["status"]["phase"], "Pending", "no write landed");
}

#[tokio::test]
async fn non_string_rv_is_400_invalid_before_any_read_or_write() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "node-bad-rv";
    let path = seed_node(&r, name).await;

    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "application/merge-patch+json",
            serde_json::to_vec(&json!({
                "metadata": {"resourceVersion": 9},
                "status": {"phase": "Running"}
            }))
            .unwrap(),
        ),
        (
            "application/json-patch+json",
            serde_json::to_vec(&json!([
                { "op": "test", "path": "/metadata/resourceVersion", "value": 9 }
            ]))
            .unwrap(),
        ),
    ];
    for (ct, bytes) in cases {
        flaky.reset();
        let (st, body) = send(r.clone(), "PATCH", &path, Some((ct, bytes))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "case: {ct}");
        assert_eq!(body["reason"], "Invalid", "case: {ct}");
        assert_eq!(body["code"], 400);
        assert_eq!(flaky.counts(), (0, 0), "no read, no write: {ct}");
    }

    let after = get(&r, &item_path(name)).await;
    assert_eq!(after["status"]["phase"], "Pending");
}

#[tokio::test]
async fn missing_node_is_404_without_a_write() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &status_path("ghost"),
        merge_patch(&json!({"status": {"phase": "Running"}})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["reason"], "NotFound");
    assert_eq!(body["details"]["name"], "ghost");
    assert_eq!(flaky.counts(), (1, 0));
}
