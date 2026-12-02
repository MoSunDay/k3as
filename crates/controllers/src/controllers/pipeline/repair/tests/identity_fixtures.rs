//! Fixtures for the release-identity tests (final controller review P2 a /
//! b; TODO **T8.5**, decision **Q58**): the operator edits that move
//! `spec.release` out from under an in-flight release -- the config
//! removed, the names renamed, or a legacy status that never pinned its
//! names -- plus the leftover pair a rename under the old code left behind.
//! Everything else (stable pair, pipeline, builds, one reconcile pass) is
//! [`super::fixtures`].

use serde_json::{json, Value};
use storage::Key;

use crate::controllers::pipeline::test_support::TestClient;
use crate::object::resource_version;

use super::fixtures::{
    canary_dep_key, canary_svc_key, phase, sp_key, split_key, stable_image, stored, weight,
};

/// The fields `ReleaseNames::write_into` pins on a rollout / marker.
pub(super) const PINNED: [&str; 4] = [
    "canaryDeployment",
    "canaryService",
    "trafficSplit",
    "stableService",
];

// ===================== renamed names =====================

pub(super) fn renamed_dep_key() -> Key {
    Key::new("apps", "deployments", "default", "web-canary-2")
}

pub(super) fn renamed_svc_key() -> Key {
    Key::new("", "services", "default", "web-stable-2-canary")
}

pub(super) fn renamed_split_key() -> Key {
    Key::new("init-pro.io", "trafficsplits", "default", "web-2")
}

// ===================== operator edits =====================

/// The operator renamed every name the release owns (`-2`): the canary
/// Deployment / Service, the split and the stable Service.
pub(super) async fn rename_release(client: &TestClient, sp: &Value) -> Value {
    let mut renamed = sp.clone();
    renamed["spec"]["release"]["trafficSplit"] = json!("web-2");
    renamed["spec"]["release"]["stableService"] = json!("web-stable-2");
    renamed["spec"]["release"]["canaryService"] = json!("web-stable-2-canary");
    renamed["spec"]["release"]["canaryDeployment"] = json!("web-canary-2");
    client
        .update(&sp_key(), renamed, resource_version(sp))
        .await
        .unwrap()
}

/// The operator deleted `spec.release` (optionally moving the tag too).
pub(super) async fn remove_release(client: &TestClient, sp: &Value, tag: Option<&str>) -> Value {
    let mut next = sp.clone();
    next["spec"].as_object_mut().unwrap().remove("release");
    if let Some(tag) = tag {
        next["spec"]["image"]["tag"] = json!(tag);
    }
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// A legacy in-flight rollout: the status a pre-pin controller wrote (a
/// `status.rollout` WITHOUT the names).
pub(super) async fn legacy_rollout(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    strip_names(next.pointer_mut("/status/rollout"));
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// A legacy promotion marker (committed by a pre-pin controller): the
/// `status.pending` object WITHOUT the names.
pub(super) async fn legacy_marker(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    strip_names(next.pointer_mut("/status/pending"));
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

fn strip_names(slot: Option<&mut Value>) {
    if let Some(fields) = slot.and_then(Value::as_object_mut) {
        for field in PINNED {
            fields.remove(field);
        }
    }
}

/// The soak of the current step elapsed long ago: the next pass promotes.
pub(super) async fn soak_elapsed(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    next["status"]["rollout"]["since"] = json!("2020-01-01T00:00:00Z");
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

// ===================== leftovers =====================

/// A SECOND owned canary pair (`web-canary-2` / `web-stable-2-canary`) and
/// its split `web-2` at 50/50: what a rename mid-roll left behind under the
/// old code. Returns the split.
pub(super) async fn leftover_pair(client: &TestClient, sp: &Value) -> Value {
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    let owner = json!([{
        "apiVersion": "init-pro.io/v1",
        "kind": "ServicePipeline",
        "name": "web",
        "uid": uid,
        "controller": true,
    }]);
    let labels = json!({"init-pro.io/pipeline": "web", "init-pro.io/canary": "true"});
    for (key, kind, api) in [
        (renamed_dep_key(), "Deployment", "apps/v1"),
        (renamed_svc_key(), "Service", "v1"),
    ] {
        client
            .create(
                &key,
                json!({
                    "apiVersion": api,
                    "kind": kind,
                    "metadata": {"name": key.name.as_str(), "namespace": "default", "labels": labels, "ownerReferences": owner},
                    "spec": {},
                }),
            )
            .await
            .unwrap();
    }
    client
        .create(
            &renamed_split_key(),
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "TrafficSplit",
                "metadata": {"name": "web-2", "namespace": "default"},
                "spec": {"service": "web-entry-2", "backends": [
                    {"service": "web-stable-2", "weight": 50},
                    {"service": "web-stable-2-canary", "weight": 50},
                ]},
            }),
        )
        .await
        .unwrap()
}

// ===================== assertions =====================

/// Nothing was ever created under the renamed names.
pub(super) async fn assert_renamed_never_created(client: &TestClient) {
    for (key, what) in [
        (renamed_dep_key(), "canary Deployment"),
        (renamed_svc_key(), "canary Service"),
    ] {
        assert!(
            stored(client, &key).await.is_null(),
            "the renamed {what} was never adopted"
        );
    }
}

/// The split `key` is back on `stable` at 100 with `canary` at nothing.
pub(super) async fn assert_split_reset(client: &TestClient, key: &Key, stable: &str, canary: &str) {
    let split = stored(client, key).await;
    assert!(!split.is_null(), "fixture: {} exists", key.as_path());
    assert_eq!(
        weight(&split, stable),
        100,
        "{} back on {stable}",
        key.as_path()
    );
    assert_eq!(weight(&split, canary), 0, "{} off {canary}", key.as_path());
}

/// The released settled: phase `Promoted` / observed `tag`, no marker, no
/// rollout, children recycled, split `web` back on the stable Service, and
/// the stable Deployment runs `image`.
pub(super) async fn assert_settled(client: &TestClient, sp: &Value, tag: &str, image: &str) {
    assert_eq!(phase(sp), "Promoted");
    assert_eq!(sp["status"]["observedTag"], json!(tag));
    assert!(sp["status"].get("pending").is_none(), "marker cleared");
    assert!(sp["status"].get("rollout").is_none(), "no rollout left");
    assert!(
        stored(client, &canary_dep_key()).await.is_null(),
        "canary Deployment recycled"
    );
    assert!(
        stored(client, &canary_svc_key()).await.is_null(),
        "canary Service recycled"
    );
    assert_split_reset(client, &split_key(), "web-stable", "web-stable-canary").await;
    assert_eq!(stable_image(client).await.as_deref(), Some(image));
}

/// The children of the original release are still in place at the canary
/// weight (`w`) on split `web`.
pub(super) async fn assert_old_pair_live(client: &TestClient, w: i64) {
    assert!(
        !stored(client, &canary_dep_key()).await.is_null(),
        "canary Deployment live"
    );
    assert!(
        !stored(client, &canary_svc_key()).await.is_null(),
        "canary Service live"
    );
    let split = stored(client, &split_key()).await;
    assert_eq!(weight(&split, "web-stable"), 100 - w);
    assert_eq!(weight(&split, "web-stable-canary"), w);
}
