//! Review regression: PATCH `metadata.resourceVersion` preconditions are
//! evaluated against the **GET-projected live revision** (`mod_revision`),
//! never against the raw storage blob's missing/stale embedded RV.
//!
//! Covered:
//!  1. a JSON-Patch `test /metadata/resourceVersion` with a FRESH RV
//!     succeeds (even when the raw blob has no RV at all), in one write;
//!  2. a JSON-Patch `test` with a STALE RV is `409 Conflict` with ZERO
//!     writes -- never the `400 TestFailed` the raw blob would produce;
//!  3. after a PUT the raw blob embeds a stale RV: the projected RV is the
//!     test target, and the stale embedded RV is NOT;
//!  4. the wire-only RV is stripped before the raw write (no stale RV left
//!     in storage), including on the no-RV replay path;
//!  5. non-string / malformed RV values (negative, float, bool, array,
//!     object, number, `"abc"`) are `400 Invalid` BEFORE any read/write --
//!     never classified as "no precondition" (which would retry/dirty-write);
//!  6. a JSON-Patch `test` with `"0"` / `""` is a failing assertion (409),
//!     not a type error and not "no precondition".

use crate::patch_conflict_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

use patch_conflict_support::{app, get, merge_patch, seed, send, FlakyBackend, SideEffect};

fn fresh(conflicts: usize, side_effect: SideEffect) -> (Arc<FlakyBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let flaky = FlakyBackend::new(inner, conflicts, side_effect);
    let router = app(flaky.clone());
    (flaky, router)
}

fn json_patch_body(ops: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some((
        "application/json-patch+json",
        serde_json::to_vec(ops).unwrap(),
    ))
}

fn key(name: &str) -> Key {
    Key::new("", "configmaps", "default", name)
}

#[tokio::test]
async fn json_patch_test_fresh_rv_succeeds_against_projected_mod_revision() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-fresh-test").await;
    // The raw blob created by POST has NO metadata.resourceVersion at all.
    assert!(flaky
        .raw(&key("cm-fresh-test"))
        .await
        .unwrap()
        .pointer("/metadata/resourceVersion")
        .is_none());
    let rv = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();
    flaky.reset();

    let patch = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": rv },
        { "op": "add", "path": "/data/patched", "value": "yes" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&patch)).await;
    assert_eq!(st, StatusCode::OK, "fresh RV test must succeed");
    assert_eq!(body["data"]["patched"], "yes");
    assert_ne!(
        body["metadata"]["resourceVersion"].as_str(),
        Some(rv.as_str()),
        "the write bumps the projected revision"
    );
    assert_eq!(
        flaky.counts(),
        (1, 1),
        "one read + one CAS write, no replay"
    );
    assert!(
        flaky
            .raw(&key("cm-fresh-test"))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .is_none(),
        "wire-only RV stripped before the raw write"
    );
}

#[tokio::test]
async fn json_patch_test_stale_rv_is_409_with_zero_writes() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-stale-test").await;
    flaky.reset();

    let patch = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": "999" },
        { "op": "add", "path": "/data/patched", "value": "yes" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&patch)).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);
    assert_eq!(flaky.counts(), (1, 0), "one read, ZERO writes, no replay");

    let live = get(&r, &path).await;
    assert_eq!(live["data"]["patched"], Value::Null, "object untouched");
    assert_eq!(live["data"]["base"], "1");
}

#[tokio::test]
async fn json_patch_test_targets_the_projected_revision_not_the_stale_raw_rv() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let name = "cm-raw-stale";
    let path = seed(&r, name).await;
    let created = get(&r, &path).await;
    let rv1 = created["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();

    // A legacy raw blob (a pre-review binary persisted the caller's RV
    // verbatim on replace; the reviewed PUT strips it) embeds rv1 while
    // mod_revision moves on -- plant it straight in the store.
    let mut legacy = flaky.raw(&key(name)).await.unwrap();
    legacy["metadata"]["resourceVersion"] = json!(rv1);
    flaky
        .plant_raw(&key(name), legacy)
        .await
        .expect("plant the legacy blob");
    let rv2 = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();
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

    // FRESH (projected) RV succeeds even though the raw blob's RV is stale.
    flaky.reset();
    let patch = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": rv2 },
        { "op": "add", "path": "/data/patched", "value": "yes" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&patch)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["patched"], "yes");
    assert_eq!(flaky.counts(), (1, 1));
    assert!(
        flaky
            .raw(&key(name))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .is_none(),
        "the stale embedded RV must be gone after the patch write"
    );

    // The stale embedded RV is NOT a valid test target: 409, zero writes.
    flaky.reset();
    let patch = json!([
        { "op": "test", "path": "/metadata/resourceVersion", "value": rv1 },
        { "op": "add", "path": "/data/other", "value": "nope" }
    ]);
    let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&patch)).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(flaky.counts(), (1, 0));
}

#[tokio::test]
async fn no_rv_merge_patch_still_replays_and_never_persists_the_wire_rv() {
    let (flaky, r) = fresh(1, SideEffect::ConcurrentWrite);
    let path = seed(&r, "cm-strip").await;
    flaky.reset();

    let patch = json!({"data": {"patched": "yes"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["patched"], "yes");
    assert_eq!(body["data"]["concurrent"], "winner");
    assert_eq!(flaky.counts(), (2, 2), "one conflict + one replay");
    assert!(
        flaky
            .raw(&key("cm-strip"))
            .await
            .unwrap()
            .pointer("/metadata/resourceVersion")
            .is_none(),
        "the GET projection must not be written back into the raw blob"
    );
}

#[tokio::test]
async fn invalid_rv_values_are_400_invalid_and_never_read_or_write() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-invalid-rv").await;
    let before = get(&r, &path).await;
    let cases = [
        json!({"metadata": {"resourceVersion": -1}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": 1.5}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": true}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": [1]}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": {"x": 1}}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": 9}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": "abc"}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": "-1"}, "data": {"x": "1"}}),
        json!({"metadata": {"resourceVersion": "1.5"}, "data": {"x": "1"}}),
    ];
    for patch in &cases {
        flaky.reset();
        let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(patch)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "case: {patch}");
        assert_eq!(body["reason"], "Invalid", "case: {patch}");
        assert_eq!(body["code"], 400, "case: {patch}");
        assert_eq!(
            flaky.counts(),
            (0, 0),
            "no read, no write, no retry: {patch}"
        );
    }
    let after = get(&r, &path).await;
    assert_eq!(after["data"], before["data"], "object untouched");
}

#[tokio::test]
async fn json_patch_invalid_rv_values_are_400_invalid() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-json-invalid").await;
    let cases = [
        json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": 9 }]),
        json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": true }]),
        json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": [1] }]),
        json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": {"x": 1} }]),
        json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": null }]),
        json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": "abc" }]),
        json!([{ "op": "add", "path": "/metadata/resourceVersion", "value": 9 }]),
        json!([{ "op": "replace", "path": "/metadata/resourceVersion", "value": -1 }]),
        json!([{ "op": "replace", "path": "/metadata", "value": {
            "name": "cm-json-invalid", "resourceVersion": 9
        } }]),
    ];
    for patch in &cases {
        flaky.reset();
        let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(patch)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "case: {patch}");
        assert_eq!(body["reason"], "Invalid", "case: {patch}");
        assert_eq!(
            flaky.counts(),
            (0, 0),
            "no read, no write, no retry: {patch}"
        );
    }
}

#[tokio::test]
async fn json_patch_test_zero_or_empty_rv_is_a_failing_assertion_not_a_type_error() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-zero-test").await;
    for value in [json!("0"), json!("")] {
        flaky.reset();
        let patch = json!([{ "op": "test", "path": "/metadata/resourceVersion", "value": value }]);
        let (st, body) = send(r.clone(), "PATCH", &path, json_patch_body(&patch)).await;
        assert_eq!(st, StatusCode::CONFLICT, "value: {value}");
        assert_eq!(body["reason"], "Conflict", "value: {value}");
        assert_eq!(flaky.counts(), (1, 0), "value: {value}");
    }
}
