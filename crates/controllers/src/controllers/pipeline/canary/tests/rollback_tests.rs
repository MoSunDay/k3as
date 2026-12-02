//! Rollback effect ORDER (TODO **T8.5**, decision **Q58**; review follow-up
//! P3): the split is drained BEFORE any canary child is deleted, on the
//! named path ([`super::apply_rollback`]) and on the identity sweep
//! ([`super::apply::recycle_discovered`]) alike. A failed or crashed child
//! delete must leave the still-live pods on ZERO weight -- never published
//! weight on draining pods -- and the committed marker resumes the deletes.
//!
//! Real `EmbeddedStorage`; the interleaving client makes every
//! compare-and-delete fail (`fail_deletes`) or kills the worker at a named
//! delete.

use serde_json::{json, Value};
use storage::Key;

use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};
use crate::object::resource_version;

use super::abort;
use super::fixtures::*;

const SPLIT_GROUP: &str = "init-pro.io";
const SPLIT_RESOURCE: &str = "trafficsplits";

fn key(group: &str, resource: &str, name: &str) -> Key {
    Key::new(group, resource, "default", name)
}

/// `spec.release.abort: true` on the stored pipeline; returns the object.
async fn aborting(client: &TestClient) -> Value {
    let rolling = stored(client, &sp_key()).await;
    let mut aborting = rolling.clone();
    aborting["spec"]["release"]["abort"] = json!(true);
    client
        .update(&sp_key(), aborting, resource_version(&rolling))
        .await
        .unwrap()
}

async fn abort_with(client: &TestClient, sp: &Value) -> Result<(), crate::error::ControllerError> {
    let uid = sp
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or("");
    abort(client, &sp_key(), sp, "default", "web", uid).await
}

/// A rolling release (50 %) whose deletes all fail: the split is drained
/// first, both children stay, the rollback marker stays owed; the retry
/// finishes the deletes and clears it.
#[tokio::test]
async fn a_failed_child_delete_leaves_the_split_drained_never_publishing_weight() {
    let client = client();
    let sp = seed(&client, json!([{"weight": 50, "pauseSeconds": 600}])).await;
    roll_once(&client, &sp).await;
    let aborting = aborting(&client).await;
    let stuck = interleave(client.clone(), None);
    let stuck_client: TestClient = stuck.clone();
    stuck
        .fail_deletes
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let err = abort_with(&stuck_client, &aborting)
        .await
        .expect_err("the failed child delete surfaces for the requeue");
    assert!(!err.is_conflict(), "{err}");
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable"),
        100,
        "drained BEFORE the first delete"
    );
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        0
    );
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "the canary Deployment is still live -- on zero weight"
    );
    assert!(!stored(&client, &canary_svc_key()).await.is_null());
    let owed = stored(&client, &sp_key()).await;
    assert_eq!(owed["status"]["pending"]["kind"], json!("rollback"));
    assert_eq!(owed["status"]["phase"], json!("Aborted"));

    stuck
        .fail_deletes
        .store(false, std::sync::atomic::Ordering::SeqCst);
    abort_with(&stuck_client, &owed).await.unwrap();
    assert!(stored(&client, &canary_dep_key()).await.is_null());
    assert!(stored(&client, &canary_svc_key()).await.is_null());
    let done = stored(&client, &sp_key()).await;
    assert!(done["status"].get("pending").is_none(), "marker cleared");
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable"),
        100
    );
}

/// A second owned pair + split (the leftover of a rename under the old
/// code): only the identity sweep can name it. Keys: Deployment, Service,
/// TrafficSplit.
async fn seed_leftover_pair(client: &TestClient, uid: &str) -> (Key, Key, Key) {
    let labels = json!({"init-pro.io/pipeline": "web", "init-pro.io/canary": "true"});
    let owner = json!([{
        "apiVersion": "init-pro.io/v1",
        "kind": "ServicePipeline",
        "name": "web",
        "uid": uid,
        "controller": true,
        "blockOwnerDeletion": true,
    }]);
    let dep = key("apps", "deployments", "web-canary-old");
    let svc = key("", "services", "web-stable-canary-old");
    let split = key(SPLIT_GROUP, SPLIT_RESOURCE, "web-old");
    client
        .create(
            &dep,
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "name": "web-canary-old",
                    "namespace": "default",
                    "labels": labels,
                    "ownerReferences": owner,
                },
                "spec": {"replicas": 1},
            }),
        )
        .await
        .unwrap();
    client
        .create(
            &svc,
            json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {
                    "name": "web-stable-canary-old",
                    "namespace": "default",
                    "labels": labels,
                    "ownerReferences": owner,
                },
                "spec": {"type": "ClusterIP", "ports": [{"port": 80}]},
            }),
        )
        .await
        .unwrap();
    client
        .create(
            &split,
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "TrafficSplit",
                "metadata": {"name": "web-old", "namespace": "default"},
                "spec": {"service": "web-entry-old", "backends": [
                    {"service": "web-stable", "weight": 50},
                    {"service": "web-stable-canary-old", "weight": 50},
                ]},
            }),
        )
        .await
        .unwrap();
    (dep, svc, split)
}

/// The identity sweep follows the same rule: the worker dies on the
/// leftover Deployment's delete -- by then BOTH splits are drained, the
/// named pair is gone, the leftover pair is still live on zero weight, and
/// the marker resumes the sweep.
#[tokio::test]
async fn the_identity_sweep_drains_a_discovered_split_before_deleting_its_children() {
    let client = client();
    let sp = seed(&client, json!([{"weight": 50, "pauseSeconds": 600}])).await;
    roll_once(&client, &sp).await;
    let rolling = stored(&client, &sp_key()).await;
    let uid = rolling
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (old_dep, old_svc, old_split) = seed_leftover_pair(&client, &uid).await;
    let aborting = aborting(&client).await;

    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::DeleteIfRevision,
            key: old_dep.clone(),
            hit: 1,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    abort_with(&dying_client, &aborting)
        .await
        .expect_err("the crash surfaces to the caller");
    for split in [split_key(), old_split.clone()] {
        let drained = stored(&client, &split).await;
        assert_eq!(weight(&drained, "web-stable"), 100, "drained first");
    }
    assert_eq!(
        weight(&stored(&client, &old_split).await, "web-stable-canary-old"),
        0,
        "the discovered split is drained BEFORE its canary child is deleted"
    );
    assert!(
        stored(&client, &canary_dep_key()).await.is_null(),
        "named pair gone"
    );
    assert!(stored(&client, &canary_svc_key()).await.is_null());
    assert!(
        !stored(&client, &old_dep).await.is_null(),
        "the leftover Deployment is still live -- on zero weight"
    );
    assert!(!stored(&client, &old_svc).await.is_null());
    let owed = stored(&client, &sp_key()).await;
    assert_eq!(owed["status"]["pending"]["kind"], json!("rollback"));

    abort_with(&client, &owed).await.unwrap();
    assert!(stored(&client, &old_dep).await.is_null(), "sweep finished");
    assert!(stored(&client, &old_svc).await.is_null());
    let done = stored(&client, &sp_key()).await;
    assert!(done["status"].get("pending").is_none(), "marker cleared");
}
