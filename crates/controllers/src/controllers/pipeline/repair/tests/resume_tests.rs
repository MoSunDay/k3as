//! Crash / resume of the commit point (T8.3/T8.5 blockers): a worker dying
//! between the status CAS and its effects leaves `status.pending`; the next
//! reconcile resumes those effects from the marker BEFORE deciding anything
//! new. The crash is injected at a named call (no timing), storage is the
//! real `EmbeddedStorage`, and the status CAS is the real CAS.

use serde_json::json;
use storage::Key;

use crate::controllers::pipeline::reconcile;
use crate::object::resource_version;

use super::fixtures::*;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};

/// The canary children are gone and the split is back on the stable
/// backend (`stable 100 / canary 0`).
async fn assert_recycled(client: &TestClient) {
    assert!(
        stored(client, &canary_dep_key()).await.is_null(),
        "canary Deployment recycled"
    );
    assert!(
        stored(client, &canary_svc_key()).await.is_null(),
        "canary Service recycled"
    );
    let split = stored(client, &split_key()).await;
    assert_eq!(weight(&split, "web-stable"), 100);
    assert_eq!(weight(&split, "web-stable-canary"), 0);
}

/// Non-canary promote: the status CAS (`Promoted` + promotion marker)
/// lands, the worker dies on the Deployment GET of the image patch. The
/// next pass resumes the patch from the marker and clears it -- the stable
/// Deployment is never left behind the committed `observedTag`.
#[tokio::test]
async fn crash_after_the_promote_commit_resumes_the_stable_patch_from_the_marker() {
    let client = client();
    seed_stable_pair(&client, "team/web:v0").await;
    let sp = create_pipeline(&client, "v1", false, None).await;
    create_build(&client, &sp, "web-v1-r00", "v1", "Succeeded").await;

    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: dep_key(),
            hit: 1,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    let err = reconcile(&dying_client, &sp, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    assert!(!err.is_conflict(), "{err}");
    let committed = stored_sp(&client).await;
    assert_eq!(phase(&committed), "Promoted", "the commit landed first");
    assert_eq!(committed["status"]["observedTag"], json!("v1"));
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("promotion"));
    assert_eq!(marker["tag"], json!("v1"));
    assert_eq!(marker["image"], json!("team/web:v1"));
    assert_eq!(marker["deployment"], json!("web"));
    assert_eq!(marker["container"], json!("app"));
    assert!(
        marker.get("canary").is_none(),
        "a plain promote owes no split reset"
    );
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v0"),
        "the effect never ran"
    );

    // Resync: the marker is resumed before any new decision.
    let resumed = pass(&client, &committed).await;
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v1"),
        "the resumed patch lands"
    );
    assert_eq!(phase(&resumed), "Promoted");
    assert_eq!(resumed["status"]["observedTag"], json!("v1"));
    assert!(resumed["status"].get("pending").is_none(), "marker cleared");
    assert_eq!(builds(&client).await.len(), 1, "a resume mints nothing");

    // Converged and terminal: the resync writes nothing.
    let revision = resource_version(&resumed);
    pass(&client, &resumed).await;
    assert_eq!(resource_version(&stored_sp(&client).await), revision);
}

/// Flip-back mid-roll: the rollback status (`Promoted` + rollback marker
/// naming the children) is committed, the worker dies at the first child
/// delete. Nothing was recycled before the crash; the next pass finishes
/// the cleanup from the marker.
#[tokio::test]
async fn crash_after_the_flip_back_rollback_commit_resumes_the_cleanup_from_the_marker() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let sp = set_tag(&client, &rolling, "v1").await;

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
    reconcile(&dying_client, &sp, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(&client).await;
    assert_eq!(phase(&committed), "Promoted", "the commit landed first");
    assert_eq!(committed["status"]["observedTag"], json!("v1"));
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("rollback"));
    assert_eq!(marker["canaryDeployment"], json!("web-canary"));
    assert_eq!(marker["canaryService"], json!("web-stable-canary"));
    assert_eq!(marker["trafficSplit"], json!("web"));
    assert_eq!(marker["stableService"], json!("web-stable"));
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "no delete before the commit"
    );

    let resumed = pass(&client, &committed).await;
    assert_recycled(&client).await;
    assert_eq!(phase(&resumed), "Promoted");
    assert!(resumed["status"].get("pending").is_none(), "marker cleared");
    assert!(resumed["status"].get("rollout").is_none());
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v1"),
        "the stable image was never touched by the release"
    );
}

/// Abort: the `Aborted` status + rollback marker is committed, the worker
/// dies at the first child delete. The resync resumes the cleanup; a
/// further resync over the recycled release writes nothing (anti-churn).
#[tokio::test]
async fn crash_after_the_abort_commit_resumes_the_cleanup_and_a_repeat_writes_nothing() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let aborting = set_abort(&client, &rolling).await;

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
    reconcile(&dying_client, &aborting, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(&client).await;
    assert_eq!(phase(&committed), "Aborted", "the commit landed first");
    assert_eq!(committed["status"]["pending"]["kind"], json!("rollback"));
    assert!(!stored(&client, &canary_dep_key()).await.is_null());

    let resumed = pass(&client, &committed).await;
    assert_recycled(&client).await;
    assert_eq!(phase(&resumed), "Aborted");
    assert!(resumed["status"].get("pending").is_none(), "marker cleared");
    assert_eq!(
        resumed["status"]["observedTag"],
        json!("v1"),
        "an abort keeps the observed tag (it never promotes v2)"
    );
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v1")
    );

    let revision = resource_version(&resumed);
    pass(&client, &resumed).await;
    assert_eq!(
        resource_version(&stored_sp(&client).await),
        revision,
        "a recycled release is not rewritten on the resync"
    );
}

/// A canary promote whose status CAS landed but whose stable patch did not
/// (crash), then aborted: the committed promotion is applied FIRST -- the
/// status already says `observedTag: v2`, so the stable Deployment must run
/// v2 -- and only then is the canary recycled.
#[tokio::test]
async fn abort_applies_a_committed_promotion_before_recycling_the_canary() {
    let client = client();
    let mut rolling = roll_v2(&client).await;
    // Step 0's soak elapsed long ago: the next pass is the promote.
    rolling["status"]["rollout"]["since"] = json!("2020-01-01T00:00:00Z");
    let revision = resource_version(&rolling);
    let ready = client.update(&sp_key(), rolling, revision).await.unwrap();

    // `roll` reads the stable Deployment once to clone it (hit 1); the
    // crash lands on the image patch's read (hit 2), i.e. after the commit.
    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: dep_key(),
            hit: 2,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &ready, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(&client).await;
    assert_eq!(committed["status"]["phase"], json!("Promoted"));
    assert_eq!(committed["status"]["observedTag"], json!("v2"));
    assert_eq!(committed["status"]["pending"]["kind"], json!("promotion"));
    assert_eq!(committed["status"]["pending"]["canary"], json!(true));
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v1"),
        "the patch never ran"
    );

    let aborting = set_abort(&client, &committed).await;
    let aborted = pass(&client, &aborting).await;
    assert_eq!(phase(&aborted), "Aborted");
    assert_eq!(
        aborted["status"]["observedTag"],
        json!("v2"),
        "the committed promotion stays the truth"
    );
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v2"),
        "the stable Deployment is brought in line with the status"
    );
    assert_recycled(&client).await;
    assert!(aborted["status"].get("pending").is_none(), "marker cleared");
}

/// A rollback marker WITHOUT names (the `spec.release` config was removed
/// mid-roll): the resume discovers the children by identity labels and
/// deletes only THIS pipeline's; a same-labelled object under another
/// owner uid is never touched.
#[tokio::test]
async fn rollback_marker_without_names_discovers_only_this_pipelines_children() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let foreign_key = Key::new("apps", "deployments", "default", "other-canary");
    let foreign = client
        .create(
            &foreign_key,
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "name": "other-canary",
                    "namespace": "default",
                    "labels": {"init-pro.io/pipeline": "web", "init-pro.io/canary": "true"},
                    "ownerReferences": [{
                        "apiVersion": "init-pro.io/v1",
                        "kind": "ServicePipeline",
                        "name": "web",
                        "uid": "someone-else",
                        "controller": true,
                    }],
                },
                "spec": {},
            }),
        )
        .await
        .unwrap();

    // The release config is gone and the status carries the name-less
    // marker a rollback commits in that case.
    let mut marker_only = rolling.clone();
    marker_only["spec"]
        .as_object_mut()
        .unwrap()
        .remove("release");
    marker_only["status"] = json!({
        "phase": "Promoted",
        "observedTag": "v1",
        "pending": {"kind": "rollback"},
    });
    let marker_only = client
        .update(&sp_key(), marker_only, resource_version(&rolling))
        .await
        .unwrap();

    let resumed = pass(&client, &marker_only).await;
    assert!(
        stored(&client, &canary_dep_key()).await.is_null(),
        "the owned canary Deployment is discovered and deleted"
    );
    assert!(
        stored(&client, &canary_svc_key()).await.is_null(),
        "the owned canary Service is discovered and deleted"
    );
    // Review P2 a: the split wired to the deleted canary Service is reset
    // too -- no weight left dangling on a Service that no longer exists.
    assert_recycled(&client).await;
    assert_eq!(
        resource_version(&stored(&client, &foreign_key).await),
        resource_version(&foreign),
        "a foreign object is never touched"
    );
    assert_eq!(phase(&resumed), "Promoted");
    assert!(resumed["status"].get("pending").is_none(), "marker cleared");
}
