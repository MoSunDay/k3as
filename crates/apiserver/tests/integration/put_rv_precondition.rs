//! Review regression: the PUT (`do_replace`) `metadata.resourceVersion`
//! precondition is parsed STRICTLY. The old `resource_revision` used
//! `.parse().ok()`, so a malformed value silently degraded to `None` and the
//! replace became an UNCONDITIONAL write (the caller's precondition was
//! dropped). Now:
//!  - `null` / `""` / absent keep the unconditional contract;
//!  - `"0"` stays a valid precondition that no live object matches -> 409;
//!  - a non-string JSON value or a malformed numeric string is `400 Invalid`
//!    BEFORE any read or write.
//!
//! The same review found the PUT body itself was never required to be a
//! JSON object: a scalar/array body skipped `set_type_meta` + admission and
//! replaced the stored object with a non-object blob. Both PUT and the
//! server-side-apply dispatch now reject non-object bodies with 400.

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

fn json_body(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some(("application/json", serde_json::to_vec(v).unwrap()))
}

async fn put(r: axum::Router, path: &str, body: &Value) -> (StatusCode, Value) {
    send(r, "PUT", path, json_body(body)).await
}

/// The live object with `metadata.resourceVersion` set to `rv`.
async fn live_with_rv(r: &axum::Router, path: &str, rv: Value) -> Value {
    let mut live = get(r, path).await;
    live["metadata"]["resourceVersion"] = rv;
    live
}

#[tokio::test]
async fn malformed_rv_is_400_and_never_reads_or_writes() {
    let (flaky, r) = fresh();
    let path = seed(&r, "cm-put-malformed").await;
    let before = get(&r, &path).await;
    for rv in [
        "abc",
        "-1",
        "1.5",
        "1e3",
        "true",
        "%207",
        "7%20",
        "99999999999999999999999999999",
    ] {
        let body = live_with_rv(&r, &path, json!(rv)).await;
        flaky.reset();
        let (st, out) = put(r.clone(), &path, &body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "rv={rv:?}: {out}");
        assert_eq!(out["kind"], "Status");
        assert_eq!(out["reason"], "Invalid");
        assert_eq!(out["code"], 400);
        assert_eq!(out["details"]["kind"], "ConfigMap");
        assert_eq!(out["details"]["name"], "cm-put-malformed");
        assert_eq!(
            flaky.counts(),
            (0, 0),
            "rejected BEFORE any read or write (rv={rv:?})"
        );
        let after = get(&r, &path).await;
        assert_eq!(after["data"], before["data"], "object untouched");
    }
}

#[tokio::test]
async fn non_string_rv_is_400() {
    let (flaky, r) = fresh();
    let path = seed(&r, "cm-put-nonstring").await;
    for rv in [json!(3), json!(true), json!([]), json!({}), json!(3.5)] {
        let body = live_with_rv(&r, &path, rv.clone()).await;
        flaky.reset();
        let (st, out) = put(r.clone(), &path, &body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "rv={rv}: {out}");
        assert_eq!(out["reason"], "Invalid");
        assert_eq!(flaky.counts(), (0, 0), "no read/write for rv={rv}");
    }
}

#[tokio::test]
async fn null_or_empty_rv_keeps_the_unconditional_replace() {
    let (_flaky, r) = fresh();
    let path = seed(&r, "cm-put-none").await;
    for rv in [Value::Null, json!("")] {
        let mut body = live_with_rv(&r, &path, rv).await;
        body["data"] = json!({"replaced": "yes"});
        let (st, out) = put(r.clone(), &path, &body).await;
        assert_eq!(st, StatusCode::OK, "{out}");
    }
    assert_eq!(get(&r, &path).await["data"]["replaced"], "yes");
}

#[tokio::test]
async fn zero_rv_is_a_conflict_not_an_unconditional_write() {
    let (_flaky, r) = fresh();
    let path = seed(&r, "cm-put-zero").await;
    let body = live_with_rv(&r, &path, json!("0")).await;
    let (st, out) = put(r.clone(), &path, &body).await;
    assert_eq!(st, StatusCode::CONFLICT, "{out}");
    assert_eq!(out["reason"], "Conflict");
    assert_eq!(
        get(&r, &path).await["data"]["base"],
        "1",
        "object untouched"
    );
}

#[tokio::test]
async fn malformed_rv_on_a_missing_object_is_still_400() {
    let (flaky, r) = fresh();
    flaky.reset();
    let body = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": "nope", "namespace": "default", "resourceVersion": "abc"},
    });
    let (st, out) = put(r, "/api/v1/namespaces/default/configmaps/nope", &body).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "Invalid");
    assert_eq!(
        flaky.counts(),
        (0, 0),
        "precondition parsing precedes the existence lookup"
    );
}

#[tokio::test]
async fn put_body_must_be_a_json_object() {
    let (flaky, r) = fresh();
    let path = seed(&r, "cm-put-shape").await;
    for raw in ["[]", "\"scalar\"", "42", "true", "null"] {
        flaky.reset();
        let (st, out) = send(
            r.clone(),
            "PUT",
            &path,
            Some(("application/json", raw.as_bytes().to_vec())),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "body={raw}: {out}");
        assert_eq!(out["reason"], "BadRequest");
        assert_eq!(flaky.counts(), (0, 0), "no read/write for body={raw}");
    }
    assert_eq!(get(&r, &path).await["kind"], "ConfigMap", "object intact");
}

#[tokio::test]
async fn server_side_apply_body_must_be_a_json_object() {
    let (flaky, r) = fresh();
    let path = seed(&r, "cm-apply-shape").await;
    flaky.reset();
    let (st, out) = send(
        r.clone(),
        "PUT",
        &path,
        Some(("application/apply-patch+yaml", b"[]".to_vec())),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["reason"], "BadRequest");
    assert_eq!(flaky.counts(), (0, 0), "no read/write");
    assert_eq!(get(&r, &path).await["kind"], "ConfigMap", "object intact");
}
