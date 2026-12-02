//! Deletion of the owning `ServicePipeline` (T8.5 review defect 3, Q58).
//!
//! `roll` holds `init-pro.io/canary-cleanup` on the pipeline, so a DELETE
//! is a `Terminating` wait (`metadata.deletionTimestamp`) that the reconcile
//! meets: the pass settles whatever marker an earlier pass committed
//! (never applying a committed PROMOTION to the operator's stable Deployment
//! on the way out), recycles the release through the abort's commit point
//! while anything of it is left, and then drops the finalizer (+ the
//! terminal delete when nothing else holds the object). The operator's
//! `TrafficSplit` is weight-reset, never deleted; an unowned object under a
//! canary name is never touched; a foreign finalizer keeps the object.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; the stamp is written the
//! way the apiserver writes it for a finalizer-held DELETE, the crash is
//! injected at a named call (no timing).

use serde_json::{json, Value};

use crate::controllers::pipeline::reconcile;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};
use crate::object::resource_version;

use super::fixtures::*;

const FINALIZER: &str = "init-pro.io/canary-cleanup";

/// The apiserver's view of a DELETE on a finalizer-held object.
async fn mark_deleting(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    next["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// Children gone, split reset but still there, stable image untouched.
async fn assert_released(client: &TestClient) {
    assert!(
        stored(client, &canary_dep_key()).await.is_null(),
        "canary Deployment recycled"
    );
    assert!(
        stored(client, &canary_svc_key()).await.is_null(),
        "canary Service recycled"
    );
    let split = stored(client, &split_key()).await;
    assert!(
        !split.is_null(),
        "the operator's TrafficSplit is never deleted"
    );
    assert_eq!(weight(&split, "web-stable"), 100);
    assert_eq!(
        weight(&split, "web-stable-canary"),
        0,
        "only the weight is reset"
    );
    assert_eq!(stable_image(client).await.as_deref(), Some("team/web:v1"));
}

/// A rolling pipeline deleted: one pass recycles the release, resets the
/// split and lets the object go (finalizer dropped, terminal delete).
#[tokio::test]
async fn deleting_a_rolling_pipeline_recycles_the_release_and_finalizes() {
    let client = client();
    let rolling = roll_v2(&client).await;
    assert_eq!(
        rolling["metadata"]["finalizers"],
        json!([FINALIZER]),
        "fixture: held by the roll"
    );
    let deleting = mark_deleting(&client, &rolling).await;

    let gone = pass(&client, &deleting).await;
    assert!(gone.is_null(), "the terminal delete landed");
    assert_released(&client).await;
    // A stale cache entry for the now-gone object is a no-op.
    reconcile(&client, &deleting, &cfg()).await.unwrap();
    assert!(stored_sp(&client).await.is_null());
}

/// The worker dies on the recycle's first delete: the cleanup was COMMITTED
/// (`Aborted` / `Deleted` + rollback marker), the split is ALREADY drained
/// (traffic goes first, review follow-up P3) and the object is still held
/// by the finalizer. The resync finishes the marker and finalizes.
#[tokio::test]
async fn deletion_cleanup_resumes_from_its_committed_marker() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let deleting = mark_deleting(&client, &rolling).await;
    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::DeleteIfRevision,
            key: canary_dep_key(),
            hit: 1,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &deleting, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(&client).await;
    assert_eq!(phase(&committed), "Aborted");
    assert_eq!(reason(&committed), "Deleted");
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("rollback"));
    assert_eq!(marker["canaryDeployment"], json!("web-canary"));
    assert_eq!(
        committed["metadata"]["finalizers"],
        json!([FINALIZER]),
        "held while effects are owed"
    );
    assert!(committed["status"].get("rollout").is_none());
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "no child deleted before the crash"
    );
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        0,
        "the split is drained FIRST: a crash before the deletes leaves the live pods on \
         zero weight, never published weight on draining pods"
    );
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable"),
        100
    );

    assert!(
        pass(&client, &committed).await.is_null(),
        "resumed, then finalized"
    );
    assert_released(&client).await;
}

/// A committed canary PROMOTION (crash between the commit and the stable
/// patch) is settled on deletion by recycling the release only: the stable
/// Deployment is the operator's and is never switched on the way out.
#[tokio::test]
async fn deletion_settles_a_committed_promotion_without_patching_the_stable_deployment() {
    let client = client();
    let committed = committed_canary_v2(&client).await;
    assert_eq!(committed["status"]["pending"]["kind"], json!("promotion"));
    let deleting = mark_deleting(&client, &committed).await;

    assert!(pass(&client, &deleting).await.is_null());
    assert_released(&client).await;
}

/// A promoted release RETAINS its children (Q58); deleting the pipeline
/// afterwards recycles exactly those and leaves the promoted stable image
/// (now the operator's) alone.
#[tokio::test]
async fn deleting_a_promoted_pipeline_recycles_the_retained_children() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let mut soaked = rolling.clone();
    soaked["status"]["rollout"]["since"] = json!("2020-01-01T00:00:00Z");
    let soaked = client
        .update(&sp_key(), soaked, resource_version(&rolling))
        .await
        .unwrap();
    let promoted = pass(&client, &soaked).await;
    assert_eq!(phase(&promoted), "Promoted");
    assert_eq!(promoted["status"]["observedTag"], json!("v2"));
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v2"));
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "fixture: retained"
    );
    assert_eq!(
        promoted["metadata"]["finalizers"],
        json!([FINALIZER]),
        "still held"
    );

    let deleting = mark_deleting(&client, &promoted).await;
    assert!(pass(&client, &deleting).await.is_null());
    assert!(
        stored(&client, &canary_dep_key()).await.is_null(),
        "the retained children go"
    );
    assert!(stored(&client, &canary_svc_key()).await.is_null());
    let split = stored(&client, &split_key()).await;
    assert!(
        !split.is_null(),
        "the operator's TrafficSplit is never deleted"
    );
    assert_eq!(weight(&split, "web-stable-canary"), 0);
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v2"),
        "the promoted image is not rolled back by the deletion"
    );
}

/// Another controller's finalizer on the same object: our cleanup runs, our
/// finalizer goes, the object stays `Terminating` for its holder -- and the
/// next pass (nothing left, nothing held) writes nothing.
#[tokio::test]
async fn a_foreign_finalizer_keeps_the_object_terminating_after_ours_is_dropped() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let mut held = rolling.clone();
    held["metadata"]["finalizers"] = json!(["other.example/hold", FINALIZER]);
    let held = client
        .update(&sp_key(), held, resource_version(&rolling))
        .await
        .unwrap();
    let deleting = mark_deleting(&client, &held).await;

    let settled = pass(&client, &deleting).await;
    assert!(!settled.is_null(), "the foreign finalizer still holds it");
    assert_eq!(
        settled["metadata"]["finalizers"],
        json!(["other.example/hold"])
    );
    assert_eq!(phase(&settled), "Aborted");
    assert!(settled["status"].get("pending").is_none());
    assert!(stored(&client, &canary_dep_key()).await.is_null());
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        0
    );

    let again = pass(&client, &settled).await;
    assert_eq!(
        resource_version(&again),
        resource_version(&settled),
        "idempotent: nothing owed, nothing held, nothing written"
    );
}

/// Legacy residue: a Deployment under the canary name that is NOT the
/// pipeline's (no ownerReference, no canary label) and a split still
/// weighting it. The cleanup weight-resets the split, leaves the unowned
/// object exactly as it is, and finalizes.
#[tokio::test]
async fn a_legacy_unowned_canary_child_is_left_alone_while_the_split_is_reset() {
    let client = client();
    seed_stable_pair(&client, "team/web:v1").await;
    let foreign = client
        .create(
            &canary_dep_key(),
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {"name": "web-canary", "namespace": "default"},
                "spec": {
                    "replicas": 1,
                    "selector": {"matchLabels": {"app": "web-canary"}},
                    "template": {
                        "metadata": {"labels": {"app": "web-canary"}},
                        "spec": {"containers": [{"name": "app", "image": "team/web:v9"}]},
                    },
                },
            }),
        )
        .await
        .unwrap();
    let mut split = stored(&client, &split_key()).await;
    split["spec"]["backends"] = json!([
        {"service": "web-stable", "weight": 50},
        {"service": "web-stable-canary", "weight": 50},
    ]);
    let split_rv = resource_version(&split);
    client.update(&split_key(), split, split_rv).await.unwrap();
    // A legacy pipeline that never rolled under the finalizer but carries it.
    let sp = create_pipeline(&client, "v1", true, Some("v1")).await;
    let mut legacy = sp.clone();
    legacy["metadata"]["finalizers"] = json!([FINALIZER]);
    let deleting = mark_deleting(&client, &legacy).await;

    assert!(pass(&client, &deleting).await.is_null(), "finalized");
    let untouched = stored(&client, &canary_dep_key()).await;
    assert!(!untouched.is_null(), "an unowned object is never deleted");
    assert_eq!(
        resource_version(&untouched),
        resource_version(&foreign),
        "nor rewritten"
    );
    assert_eq!(image(&untouched), Some("team/web:v9"));
    let split = stored(&client, &split_key()).await;
    assert!(!split.is_null(), "the split is never deleted");
    assert_eq!(
        weight(&split, "web-stable-canary"),
        0,
        "its weight is reset"
    );
    assert!(
        builds(&client).await.is_empty(),
        "no child is minted on the way out"
    );
}

/// Nothing owned, nothing held but ours: the pass only finalizes.
#[tokio::test]
async fn a_deleting_pipeline_with_nothing_owned_only_finalizes() {
    let client = client();
    seed_stable_pair(&client, "team/web:v1").await;
    let stable = stored(&client, &dep_key()).await;
    let split = stored(&client, &split_key()).await;
    let sp = create_pipeline(&client, "v1", false, Some("v1")).await;
    let mut held = sp.clone();
    held["metadata"]["finalizers"] = json!([FINALIZER]);
    let deleting = mark_deleting(&client, &held).await;

    assert!(pass(&client, &deleting).await.is_null());
    assert_eq!(
        resource_version(&stored(&client, &dep_key()).await),
        resource_version(&stable)
    );
    assert_eq!(
        resource_version(&stored(&client, &split_key()).await),
        resource_version(&split)
    );
    assert!(builds(&client).await.is_empty());
}
