//! Third-round APIServer review (P3): `v1.DeleteOptions.gracePeriodSeconds`
//! used to be silently ignored on both transports. It is now STRICTLY TYPED
//! and BOUNDED on the query (`?gracePeriodSeconds=`) and in the body, merged
//! like the other options, and then ACCEPTED BUT NOT ACTED ON: this server
//! has no graceful-termination timing (Q59 supported-subset narrowing), so
//! a hard delete is immediate and a soft delete waits on finalizers --
//! the value only reaches the log.
//!
//!  - a malformed value (`x` / `-1` / `1.5` / `true` / a list) or one over
//!    [`MAX_DELETE_GRACE_SECONDS`] (`3600`) is a `400 Invalid` BEFORE any
//!    read -- on the hard- and the soft-delete path, and under `?dryRun=All`
//!    (strictness wins over the projection, like a malformed RV);
//!  - `0` and `3600` are valid; an empty / absent / `null` value is "none";
//!  - query and body are merged: a disagreement is a `400`, agreement OK;
//!  - a valid value changes NOTHING about the delete outcome: hard delete
//!    `(1 read, 0 updates, 1 delete)`, soft delete still stamps.

use crate::delete_fault_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};

use delete_fault_support::{
    app, delete_q, get, json_body, seed_cm, send, DeleteFault, DeleteFaultBackend,
};

fn fresh() -> (Arc<DeleteFaultBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let backend = Arc::new(DeleteFaultBackend::new(inner, 0, DeleteFault::Conflict));
    (backend.clone(), app(backend))
}

/// `DELETE <path>?<query>` with a JSON body.
async fn delete_with(
    r: &axum::Router,
    path: &str,
    query: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let uri = if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    };
    let body = body.and_then(json_body);
    send(r.clone(), "DELETE", &uri, body).await
}

async fn assert_gone(r: &axum::Router, path: &str) {
    assert_eq!(
        send(r.clone(), "GET", path, None).await.0,
        StatusCode::NOT_FOUND,
        "object must be gone"
    );
}

/// The shared `400 Invalid` wording: `<kind> "<name>" is invalid:
/// gracePeriodSeconds: Invalid value: ...`.
async fn assert_invalid(
    r: &axum::Router,
    backend: &DeleteFaultBackend,
    path: &str,
    query: &str,
    body: Option<&Value>,
    fragment: &str,
) {
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = delete_with(r, path, query, body).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{query} {body:?}: {resp}");
    assert_eq!(resp["reason"], "Invalid", "{query} {body:?}: {resp}");
    let message = resp["message"].as_str().expect("message");
    assert!(
        message
            .starts_with("ConfigMap \"cm-grace\" is invalid: gracePeriodSeconds: Invalid value: "),
        "{message}"
    );
    assert!(message.contains(fragment), "{message} lacks {fragment:?}");
    assert_eq!(
        backend.counts(),
        (0, 0, 0),
        "{query} {body:?}: rejected BEFORE any read"
    );
}

#[tokio::test]
async fn query_grace_period_is_typed_and_bounded() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-grace", json!([])).await;
    for (query, fragment) in [
        (
            "gracePeriodSeconds=x",
            "\"x\": must be a non-negative integer",
        ),
        (
            "gracePeriodSeconds=-1",
            "\"-1\": must be a non-negative integer",
        ),
        (
            "gracePeriodSeconds=1.5",
            "\"1.5\": must be a non-negative integer",
        ),
        (
            "gracePeriodSeconds=3601",
            "3601: must be no greater than 3600",
        ),
        (
            "gracePeriodSeconds=true",
            "\"true\": must be a non-negative integer",
        ),
        (
            "gracePeriodSeconds=99999999999999999999",
            "must be a non-negative integer",
        ),
    ] {
        assert_invalid(&r, &backend, &path, query, None, fragment).await;
    }
    // Strictness wins over the dry-run projection too (400 before any read).
    assert_invalid(
        &r,
        &backend,
        &path,
        "dryRun=All&gracePeriodSeconds=x",
        None,
        "non-negative",
    )
    .await;

    // Valid values on the hard-delete path: accepted, acted on exactly like
    // a plain delete (one read, one delete, no write), the object is gone.
    for (i, query) in [
        "gracePeriodSeconds=30",
        "gracePeriodSeconds=0",
        "gracePeriodSeconds=3600",
    ]
    .into_iter()
    .enumerate()
    {
        let path = seed_cm(&r, &format!("cm-grace-ok-{i}"), json!([])).await;
        backend.reset(0, DeleteFault::Conflict);
        let (st, body) = delete_q(r.clone(), &path, query).await;
        assert_eq!(st, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["kind"], "ConfigMap", "{query}");
        assert_eq!(
            backend.counts(),
            (1, 0, 1),
            "{query}: one read, one delete, no write"
        );
        assert_gone(&r, &path).await;
    }
    // Empty = none (fully compatible with a bare DELETE).
    let path = seed_cm(&r, "cm-grace-empty", json!([])).await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = delete_q(r.clone(), &path, "gracePeriodSeconds=").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(backend.counts(), (1, 0, 1));
    assert_gone(&r, &path).await;
}

#[tokio::test]
async fn body_grace_period_is_typed_and_bounded() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-grace", json!([])).await;
    let options = |seconds: Value| json!({"kind": "DeleteOptions", "apiVersion": "v1", "gracePeriodSeconds": seconds});
    for (seconds, fragment) in [
        (json!("30"), "\"30\": must be a non-negative integer"),
        (json!(-1), "-1: must be a non-negative integer"),
        (json!(1.5), "1.5: must be a non-negative integer"),
        (json!(3601), "3601: must be no greater than 3600"),
        (json!(true), "true: must be a non-negative integer"),
        (json!([30]), "[30]: must be a non-negative integer"),
    ] {
        assert_invalid(&r, &backend, &path, "", Some(&options(seconds)), fragment).await;
    }
    // `null` is the JSON zero value: no option.
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = delete_with(&r, &path, "", Some(&options(Value::Null))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(backend.counts(), (1, 0, 1));
    assert_gone(&r, &path).await;

    // Valid integers: accepted and not acted on beyond the plain delete.
    for seconds in [json!(30), json!(0), json!(3600)] {
        let path = seed_cm(&r, "cm-grace", json!([])).await;
        backend.reset(0, DeleteFault::Conflict);
        let (st, body) = delete_with(&r, &path, "", Some(&options(seconds.clone()))).await;
        assert_eq!(st, StatusCode::OK, "{seconds}: {body}");
        assert_eq!(
            backend.counts(),
            (1, 0, 1),
            "{seconds}: one read, one delete, no write"
        );
        assert_gone(&r, &path).await;
    }
    // Without the type meta (kubectl sends a bare `{"gracePeriodSeconds":n}`).
    let path = seed_cm(&r, "cm-grace", json!([])).await;
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = delete_with(&r, &path, "", Some(&json!({"gracePeriodSeconds": 30}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(backend.counts(), (1, 0, 1));
}

#[tokio::test]
async fn query_and_body_grace_periods_are_merged() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-grace", json!([])).await;
    let body = json!({"gracePeriodSeconds": 30});
    // Disagreement: 400 before any read, the object survives.
    backend.reset(0, DeleteFault::Conflict);
    let (st, resp) = delete_with(&r, &path, "gracePeriodSeconds=31", Some(&body)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["reason"], "Invalid");
    assert!(
        resp["message"]
            .as_str()
            .unwrap()
            .contains("the query parameter (31) and the DeleteOptions body (30) disagree"),
        "{}",
        resp["message"]
    );
    assert_eq!(backend.counts(), (0, 0, 0));
    assert_eq!(send(r.clone(), "GET", &path, None).await.0, StatusCode::OK);
    // Agreement: merged into one value, the delete proceeds.
    backend.reset(0, DeleteFault::Conflict);
    let (st, _) = delete_with(&r, &path, "gracePeriodSeconds=30", Some(&body)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(backend.counts(), (1, 0, 1));
    assert_gone(&r, &path).await;
    // Over-bound in the body with a valid query: still a 400 (each side is
    // typed on its own before the merge).
    let path = seed_cm(&r, "cm-grace", json!([])).await;
    assert_invalid(
        &r,
        &backend,
        &path,
        "gracePeriodSeconds=30",
        Some(&json!({"gracePeriodSeconds": 3601})),
        "no greater than 3600",
    )
    .await;
}

#[tokio::test]
async fn soft_delete_with_a_grace_period_still_stamps_and_malformed_is_fail_closed() {
    let (backend, r) = fresh();
    let path = seed_cm(&r, "cm-grace", json!(["x/y"])).await;
    // Malformed on the soft-delete path: 400 before any read, nothing stamped.
    assert_invalid(
        &r,
        &backend,
        &path,
        "gracePeriodSeconds=x",
        None,
        "non-negative",
    )
    .await;
    let live = get(&r, &path).await;
    assert!(live["metadata"].get("deletionTimestamp").is_none());
    assert_eq!(live["metadata"]["finalizers"], json!(["x/y"]));

    // Valid: the soft delete stamps (one read, one update, NO delete) --
    // the grace period neither defers nor skips the stamp.
    backend.reset(0, DeleteFault::Conflict);
    let (st, body) = delete_with(
        &r,
        &path,
        "gracePeriodSeconds=30",
        Some(&json!({"gracePeriodSeconds": 30})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body["metadata"]["deletionTimestamp"].is_string(), "stamped");
    assert_eq!(
        backend.counts(),
        (1, 1, 0),
        "one read, one stamp write, no delete"
    );
    let live = get(&r, &path).await;
    assert!(live["metadata"]["deletionTimestamp"].is_string());
    assert_eq!(
        live["metadata"]["finalizers"],
        json!(["x/y"]),
        "still gated"
    );

    // Under dry-run the projection is the stamped body, zero writes.
    backend.reset(0, DeleteFault::Conflict);
    let (st, projected) = delete_q(r.clone(), &path, "dryRun=All&gracePeriodSeconds=30").await;
    assert_eq!(st, StatusCode::OK, "{projected}");
    assert_eq!(projected, live);
    assert_eq!(backend.counts(), (1, 0, 0));
}
