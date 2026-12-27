//! Review regression: the generic item DELETE `?resourceVersion=` precondition
//! is parsed strictly (hardening fix for the old `.ok()` swallow, which turned
//! a malformed value into a SILENT unconditional delete).
//!
//! Covered:
//!  1. malformed RV values (`"abc"`, negative, float, exponent, boolean,
//!     overflow, whitespace-padded) are `400 Invalid` and perform NO delete:
//!     the object survives byte-identical and the store is not even read
//!     (precondition parsing runs before the existence lookup);
//!  2. a malformed RV on a missing object is still `400` (not `404`);
//!  3. an omitted or empty `?resourceVersion=` keeps the existing
//!     unconditional delete (`""` = no precondition, upstream
//!     `Preconditions.ResourceVersion == ""`);
//!  4. a valid MATCHING RV deletes the object (200 + subsequent 404);
//!  5. a valid STALE RV is `409 Conflict` with ZERO writes -- both on the
//!     plain hard-delete path and on the finalizer soft-delete path (no
//!     `deletionTimestamp` is stamped);
//!  6. `?resourceVersion=0` keeps the EXISTING contract: a well-formed
//!     precondition that no live object matches, so the DELETE answers
//!     `409 Conflict` and the object survives. It is not reclassified here as
//!     "no precondition" nor rejected as malformed -- the upstream
//!     rv=0-as-unconditional reading is a recorded, deliberately unencoded
//!     divergence (CHANGELOG ledger, noted for PUT), not changed by this fix.

use crate::patch_conflict_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use patch_conflict_support::{app, get, seed, send, FlakyBackend, SideEffect};

fn fresh() -> (Arc<FlakyBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let flaky = FlakyBackend::new(inner, 0, SideEffect::None);
    let router = app(flaky.clone());
    (flaky, router)
}

/// DELETE `<path>?resourceVersion=<rv>` (`rv` already percent-encoded).
async fn delete_rv(router: axum::Router, path: &str, rv: &str) -> (StatusCode, Value) {
    send(
        router,
        "DELETE",
        &format!("{path}?resourceVersion={rv}"),
        None,
    )
    .await
}

/// The live object still exists with its seed data (never deleted / stamped).
async fn assert_survives(router: &axum::Router, path: &str) {
    let live = get(router, path).await;
    assert_eq!(live["data"]["base"], "1", "object untouched");
    assert!(
        live["metadata"]["deletionTimestamp"].is_null(),
        "no soft-delete timestamp stamped"
    );
}

#[tokio::test]
async fn malformed_rv_is_400_and_never_deletes() {
    let (flaky, r) = fresh();
    let path = seed(&r, "cm-malformed").await;
    let malformed = [
        "abc",
        "-1",
        "1.5",
        "1e3",
        "true",
        "%207",                          // leading space
        "7%20",                          // trailing space
        "99999999999999999999999999999", // u64 overflow
    ];
    for rv in malformed {
        flaky.reset();
        let (st, body) = delete_rv(r.clone(), &path, rv).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "rv={rv:?}: {body}");
        assert_eq!(body["kind"], "Status");
        assert_eq!(body["status"], "Failure");
        assert_eq!(body["reason"], "Invalid");
        assert_eq!(body["code"], 400);
        assert_eq!(body["details"]["kind"], "ConfigMap");
        assert_eq!(body["details"]["name"], "cm-malformed");
        assert_eq!(
            flaky.counts(),
            (0, 0),
            "rejected BEFORE any read or write (rv={rv:?})"
        );
        assert_survives(&r, &path).await;
    }
}

#[tokio::test]
async fn malformed_rv_on_a_missing_object_is_still_400() {
    let (flaky, r) = fresh();
    flaky.reset();
    let (st, body) = delete_rv(r, "/api/v1/namespaces/default/configmaps/nope", "abc").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "Invalid");
    assert_eq!(
        flaky.counts(),
        (0, 0),
        "precondition parsing precedes the existence lookup"
    );
}

#[tokio::test]
async fn omitted_or_empty_rv_keeps_the_unconditional_delete() {
    // Omitted parameter.
    let (_flaky, r) = fresh();
    let path = seed(&r, "cm-omitted").await;
    let (st, body) = send(r.clone(), "DELETE", &path, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "ConfigMap");
    let (st, _) = send(r, "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Empty value (`?resourceVersion=`) = no precondition, as before.
    let (_flaky, r) = fresh();
    let path = seed(&r, "cm-empty").await;
    let (st, body) = delete_rv(r.clone(), &path, "").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "ConfigMap");
    let (st, _) = send(r, "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn matching_rv_deletes_and_stale_rv_is_409() {
    let (flaky, r) = fresh();
    let path = seed(&r, "cm-cas").await;
    let rv1 = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .expect("seed RV")
        .to_string();

    // Bump the revision through a real write.
    let patch = json!({"data": {"bumped": "yes"}});
    let (st, _) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rv2 = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .expect("bumped RV")
        .to_string();
    assert_ne!(rv1, rv2);

    // Stale RV -> 409, one read, ZERO writes, object untouched.
    flaky.reset();
    let (st, body) = delete_rv(r.clone(), &path, &rv1).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);
    assert_eq!(flaky.counts(), (1, 0), "one read, ZERO writes");
    assert_survives(&r, &path).await;

    // Matching RV -> deletes.
    let (st, body) = delete_rv(r.clone(), &path, &rv2).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "ConfigMap");
    let (st, _) = send(r, "GET", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stale_rv_on_finalizer_object_conflicts_without_stamping() {
    let (_flaky, r) = fresh();
    let name = "cm-fin-cas";
    let cm = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": name, "namespace": "default", "finalizers": ["x/y"]},
        "data": {"base": "1"},
    });
    let (st, _) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        Some(("application/json", serde_json::to_vec(&cm).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let path = format!("/api/v1/namespaces/default/configmaps/{name}");
    let live = get(&r, &path).await;
    let rv = live["metadata"]["resourceVersion"]
        .as_str()
        .expect("seed RV")
        .to_string();
    let stale = rv.parse::<u64>().expect("numeric RV") + 1;

    // A stale RV must not soft-delete: 409, no deletionTimestamp.
    let (st, body) = delete_rv(r.clone(), &path, &stale.to_string()).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    let live = get(&r, &path).await;
    assert_eq!(live["metadata"]["finalizers"], json!(["x/y"]));
    assert!(
        live["metadata"]["deletionTimestamp"].is_null(),
        "no deletionTimestamp stamped"
    );

    // A matching RV keeps the existing soft-delete behavior (200 + stamp).
    let (st, body) = delete_rv(r, &path, &rv).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body["metadata"]["deletionTimestamp"].is_string());
}

#[tokio::test]
async fn zero_rv_keeps_the_existing_conflict_semantics() {
    let (_flaky, r) = fresh();
    let path = seed(&r, "cm-zero").await;
    let (st, body) = delete_rv(r.clone(), &path, "0").await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    assert_eq!(body["code"], 409);
    assert_survives(&r, &path).await;
}

#[tokio::test]
async fn already_stamped_repeat_delete_still_enforces_the_request_rv() {
    // Review fix: the idempotent already-stamped branch used to return the
    // stored body WITHOUT checking `?resourceVersion=`, so a caller could
    // "successfully" repeat a delete against a revision it never saw.
    let (_flaky, r) = fresh();
    let name = "cm-fin-stamped-cas";
    let cm = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": name, "namespace": "default", "finalizers": ["x/y"]},
        "data": {"base": "1"},
    });
    let (st, _) = send(
        r.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        Some(("application/json", serde_json::to_vec(&cm).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let path = format!("/api/v1/namespaces/default/configmaps/{name}");

    // First DELETE stamps the timestamp.
    let (st, body) = delete_rv(r.clone(), &path, "").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let stamped = body["metadata"]["deletionTimestamp"]
        .as_str()
        .expect("stamped")
        .to_string();
    let rv1 = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .expect("RV")
        .to_string();

    // A concurrent writer bumps the revision.
    let patch = json!({"data": {"bumped": "yes"}});
    let (st, _) = send(
        r.clone(),
        "PATCH",
        &path,
        Some((
            "application/merge-patch+json",
            serde_json::to_vec(&patch).unwrap(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rv2 = get(&r, &path).await["metadata"]["resourceVersion"]
        .as_str()
        .expect("bumped RV")
        .to_string();
    assert_ne!(rv1, rv2);

    // Repeat DELETE with the STALE RV -> 409 (not an idempotent 200).
    let (st, body) = delete_rv(r.clone(), &path, &rv1).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "Conflict");
    let live = get(&r, &path).await;
    assert_eq!(live["metadata"]["deletionTimestamp"], json!(stamped));

    // Repeat DELETE with the MATCHING RV -> idempotent 200, same timestamp.
    let (st, body) = delete_rv(r.clone(), &path, &rv2).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["deletionTimestamp"], json!(stamped));
}
