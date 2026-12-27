//! T1.2c regression: merge-patch CAS-conflict replay (the "merge-patch 并发
//! 409" defect registered in `plans/init-pro/plan/01-api.md`).
//!
//! `item.rs::do_patch` used to CAS on the revision it had just read and
//! answer the very first conflict with 409. Upstream apiserver semantics: a
//! PATCH that carries NO caller `metadata.resourceVersion` precondition is
//! re-read and replayed on the newest object; an explicit RV precondition
//! keeps the immediate 409. The tests below drive the real axum handlers
//! (in-process `oneshot`, Q10 JSON wire) over the fault-injecting backend in
//! `patch_conflict_support/`, so every conflict is deterministic.
//!
//! Coverage:
//!  1. one conflict -> the second attempt succeeds, the patch is replayed on
//!     the NEW base and the concurrent writer's fields survive;
//!  2. persistent conflict -> bounded retries, then the original 409;
//!  3. explicit RV precondition -> one attempt only (409 when stale, 200 when
//!     fresh) — never replayed;
//!  4. the object disappearing mid-retry is `404 NotFound`, not a conflict.

use crate::patch_conflict_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use patch_conflict_support::{app, get, merge_patch, seed, send, FlakyBackend, SideEffect};

fn fresh(conflicts: usize, side_effect: SideEffect) -> (Arc<FlakyBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let flaky = FlakyBackend::new(inner, conflicts, side_effect);
    let router = app(flaky.clone());
    (flaky, router)
}

#[tokio::test]
async fn one_conflict_then_replay_on_the_new_base_keeps_concurrent_fields() {
    let (flaky, r) = fresh(1, SideEffect::ConcurrentWrite);
    let path = seed(&r, "cm-replay").await;
    flaky.reset();

    let patch = json!({"data": {"patched": "yes"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["base"], "1"); // untouched base field
    assert_eq!(body["data"]["concurrent"], "winner"); // concurrent writer survived
    assert_eq!(body["data"]["patched"], "yes"); // patch replayed on the NEW base

    let (gets, updates) = flaky.counts();
    assert_eq!((gets, updates), (2, 2), "one re-read + one replay");

    let live = get(&r, &path).await;
    assert_eq!(live["data"]["concurrent"], "winner");
    assert_eq!(live["data"]["patched"], "yes");
}

#[tokio::test]
async fn persistent_conflict_is_bounded_and_returns_the_original_409() {
    let (flaky, r) = fresh(usize::MAX, SideEffect::None);
    let path = seed(&r, "cm-bounded").await;
    flaky.reset();

    let patch = json!({"data": {"patched": "yes"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);

    // 1 first attempt + 5 bounded retries = 6 CAS writes / 6 re-reads.
    let (gets, updates) = flaky.counts();
    assert_eq!((gets, updates), (6, 6), "bounded, never unbounded");

    let live = get(&r, &path).await;
    assert_eq!(live["data"]["patched"], Value::Null, "object untouched");
    assert_eq!(live["data"]["base"], "1");
}

#[tokio::test]
async fn stale_explicit_rv_is_not_retried() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-stale-rv").await;
    flaky.reset();

    let patch = json!({"metadata": {"resourceVersion": "999"}, "data": {"patched": "yes"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["reason"], "Conflict");
    let (_, updates) = flaky.counts();
    assert_eq!(updates, 1, "an explicit RV precondition is never replayed");

    let live = get(&r, &path).await;
    assert_eq!(live["data"]["patched"], Value::Null, "object untouched");
}

#[tokio::test]
async fn fresh_explicit_rv_succeeds_in_one_attempt() {
    let (flaky, r) = fresh(0, SideEffect::None);
    let path = seed(&r, "cm-fresh-rv").await;
    flaky.reset();
    let rv = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();

    let patch = json!({"metadata": {"resourceVersion": rv}, "data": {"patched": "yes"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["patched"], "yes");
    let (gets, updates) = flaky.counts();
    assert_eq!((gets, updates), (2, 1), "GET + one CAS write");
}

#[tokio::test]
async fn object_deleted_during_the_retry_is_404_not_a_conflict() {
    let (flaky, r) = fresh(1, SideEffect::Delete);
    let path = seed(&r, "cm-deleted").await;
    flaky.reset();

    let patch = json!({"data": {"patched": "yes"}});
    let (st, body) = send(r.clone(), "PATCH", &path, merge_patch(&patch)).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["reason"], "NotFound");
    let (gets, updates) = flaky.counts();
    assert_eq!((gets, updates), (2, 1), "re-read saw the delete, no retry");
}

#[tokio::test]
async fn json_patch_without_rv_also_replays() {
    let (flaky, r) = fresh(1, SideEffect::ConcurrentWrite);
    let path = seed(&r, "cm-json-patch").await;
    flaky.reset();

    let patch = json!([{ "op": "add", "path": "/data/patched", "value": "yes" }]);
    let (st, body) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/json-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["patched"], "yes");
    assert_eq!(body["data"]["concurrent"], "winner");
    let (gets, updates) = flaky.counts();
    assert_eq!((gets, updates), (2, 2));
}
