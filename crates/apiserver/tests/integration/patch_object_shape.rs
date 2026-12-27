//! Review regression: a PATCH whose result is NOT a JSON object used to
//! bypass every admission rule. `strategic_merge` replaces the whole target
//! for a top-level scalar/array patch (`other => *target = patch`) and
//! `{"$patch":"delete"}` nulls it, while `api::validate::admit` reads the
//! object by JSON pointer and sees nothing to check -- so a non-object
//! result was persisted verbatim (and, for `nodes/status`, silently
//! no-op'd). `item::apply_patch` now requires the patched value to stay a
//! JSON object (400 BadRequest, zero writes) for EVERY patch content type,
//! and the server-side-apply dispatch rejects non-object bodies the same
//! way (`put_rv_precondition.rs` covers the PUT/apply side).
//!
//! The NetworkPolicy case demonstrates the closed hole: SCTP ports are out
//! of the supported subset (Q59/Q64) and rejected on create, but a
//! whole-object non-object patch would have skipped that gate entirely.

use crate::patch_conflict_support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

use patch_conflict_support::{app, get, send, FlakyBackend, SideEffect};

fn fresh() -> (Arc<FlakyBackend>, axum::Router) {
    let inner: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let flaky = FlakyBackend::new(inner, 0, SideEffect::None);
    let router = app(flaky.clone());
    (flaky, router)
}

fn key(name: &str) -> Key {
    Key::new("", "configmaps", "default", name)
}

async fn patch_raw(r: axum::Router, path: &str, ct: &str, body: &str) -> (StatusCode, Value) {
    send(r, "PATCH", path, Some((ct, body.as_bytes().to_vec()))).await
}

async fn assert_survives(r: &axum::Router, path: &str, flaky: &FlakyBackend, name: &str) {
    let live = get(r, path).await;
    assert_eq!(live["kind"], "ConfigMap", "object intact: {live}");
    assert_eq!(live["data"]["base"], "1");
    assert!(
        flaky.raw(&key(name)).await.is_some(),
        "stored blob survives"
    );
}

#[tokio::test]
async fn non_object_merge_patch_is_400_and_writes_nothing() {
    let (flaky, r) = fresh();
    let path = patch_conflict_support::seed(&r, "cm-shape-merge").await;
    for body in ["[]", "\"scalar\"", "42", "true"] {
        flaky.reset();
        let (st, out) = patch_raw(r.clone(), &path, "application/merge-patch+json", body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}: {out}");
        assert_eq!(out["reason"], "BadRequest");
        assert_eq!(flaky.counts().1, 0, "ZERO writes for body={body}");
        assert_survives(&r, &path, &flaky, "cm-shape-merge").await;
    }
}

#[tokio::test]
async fn non_object_strategic_merge_patch_is_400() {
    let (flaky, r) = fresh();
    let path = patch_conflict_support::seed(&r, "cm-shape-smp").await;
    for body in ["[]", "\"scalar\""] {
        flaky.reset();
        let (st, out) = patch_raw(
            r.clone(),
            &path,
            "application/strategic-merge-patch+json",
            body,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}: {out}");
        assert_eq!(flaky.counts().1, 0, "ZERO writes for body={body}");
        assert_survives(&r, &path, &flaky, "cm-shape-smp").await;
    }
}

#[tokio::test]
async fn root_delete_directive_is_400() {
    let (flaky, r) = fresh();
    let path = patch_conflict_support::seed(&r, "cm-shape-delete").await;
    flaky.reset();
    let (st, out) = patch_raw(
        r.clone(),
        &path,
        "application/merge-patch+json",
        r#"{"$patch":"delete"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(flaky.counts().1, 0, "the object must not be nulled");
    assert_survives(&r, &path, &flaky, "cm-shape-delete").await;
}

#[tokio::test]
async fn json_patch_replacing_the_root_is_400() {
    let (flaky, r) = fresh();
    let path = patch_conflict_support::seed(&r, "cm-shape-jsonpatch").await;
    let ops = json!([{"op": "replace", "path": "", "value": []}]);
    flaky.reset();
    let (st, out) = patch_raw(
        r.clone(),
        &path,
        "application/json-patch+json",
        &serde_json::to_string(&ops).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(flaky.counts().1, 0, "ZERO writes");
    assert_survives(&r, &path, &flaky, "cm-shape-jsonpatch").await;
}

#[tokio::test]
async fn node_status_non_object_patch_is_400() {
    let (flaky, r) = fresh();
    let node = json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": "n-shape"},
        "status": {"phase": "Running"},
    });
    let (st, body) = send(
        r.clone(),
        "POST",
        "/api/v1/nodes",
        Some(("application/json", serde_json::to_vec(&node).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");

    flaky.reset();
    let (st, out) = patch_raw(
        r.clone(),
        "/api/v1/nodes/n-shape/status",
        "application/merge-patch+json",
        "[]",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(flaky.counts().1, 0, "ZERO writes");
    let live = get(&r, "/api/v1/nodes/n-shape").await;
    assert_eq!(live["status"]["phase"], "Running", "status untouched");
}

#[tokio::test]
async fn non_object_patch_cannot_bypass_networkpolicy_admission() {
    let (flaky, r) = fresh();
    // SCTP is out of the supported subset: create is rejected ...
    let sctp = json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": "np-sctp", "namespace": "default"},
        "spec": {"ingress": [{"ports": [{"protocol": "SCTP", "port": 80}]}]},
    });
    let (st, out) = send(
        r.clone(),
        "POST",
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies",
        Some(("application/json", serde_json::to_vec(&sctp).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{out}");

    // ... and a valid object patched with a non-object body is rejected
    // before the write instead of replacing it (admission bypass closed).
    let valid = json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": "np-ok", "namespace": "default"},
        "spec": {"ingress": [{"ports": [{"protocol": "TCP", "port": 80}]}]},
    });
    let (st, body) = send(
        r.clone(),
        "POST",
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies",
        Some(("application/json", serde_json::to_vec(&valid).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");

    flaky.reset();
    let (st, out) = patch_raw(
        r.clone(),
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies/np-ok",
        "application/merge-patch+json",
        "[]",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(flaky.counts().1, 0, "ZERO writes");
    let live = get(
        &r,
        "/apis/networking.k8s.io/v1/namespaces/default/networkpolicies/np-ok",
    )
    .await;
    assert_eq!(live["kind"], "NetworkPolicy");
    assert_eq!(live["spec"]["ingress"][0]["ports"][0]["protocol"], "TCP");
}

#[tokio::test]
async fn normal_patches_still_work() {
    let (_flaky, r) = fresh();
    let path = patch_conflict_support::seed(&r, "cm-shape-ok").await;
    let (st, out) = patch_raw(
        r.clone(),
        &path,
        "application/merge-patch+json",
        r#"{"data":{"patched":"yes"}}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["patched"], "yes");
}
