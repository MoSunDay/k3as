//! Tag transition under an in-flight release (T8.5 review defect 1, Q58).
//!
//! `converge` used to decide the operator's NEW tag straight over a
//! `Rolling` status: the phase mirror / `create_build` / `promote` cleared
//! the pinned rollout while the canary children kept their last weight, and
//! a forward flip onto a tag with a `Succeeded` build even patched the
//! stable Deployment under a 50/50 split. Now the recorded release is
//! rolled back FIRST, through the abort's commit point (`Promoted <observed>`
//! / `Aborted` + `RolledBack`, rollback marker, identity-checked recycle),
//! and the new tag is built / released by the NEXT pass from a clean slate.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; terminal children are
//! seeded directly (the Build worker's output) -- no docker, no registry.

use serde_json::json;

use crate::controllers::pipeline::reconcile;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};
use crate::object::resource_version;

use super::fixtures::*;

/// Both canary children gone, the split back on the stable backend.
async fn assert_recycled(client: &TestClient) {
    assert!(stored(client, &canary_dep_key()).await.is_null());
    assert!(stored(client, &canary_svc_key()).await.is_null());
    let split = stored(client, &split_key()).await;
    assert_eq!(weight(&split, "web-stable"), 100);
    assert_eq!(weight(&split, "web-stable-canary"), 0);
}

/// Forward flip onto a tag that already has a `Succeeded` build: the pass
/// rolls the v2 release back (v1 stays promoted, children recycled, split
/// reset, stable image untouched) and does NOT promote v3 over it; the next
/// pass releases v3 from step 0.
#[tokio::test]
async fn forward_flip_under_a_rolling_release_rolls_back_before_the_new_tag_is_decided() {
    let client = client();
    let rolling = roll_v2(&client).await;
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        50,
        "fixture: the canary takes traffic"
    );
    let sp = set_tag(&client, &rolling, "v3").await;
    create_build(&client, &sp, "web-v3-r00", "v3", "Succeeded").await;

    let rolled_back = pass(&client, &sp).await;
    assert_eq!(
        phase(&rolled_back),
        "Promoted",
        "the truth about the stable Deployment"
    );
    assert_eq!(
        rolled_back["status"]["observedTag"],
        json!("v1"),
        "v3 is not recorded as observed"
    );
    assert_eq!(reason(&rolled_back), "RolledBack");
    assert_eq!(
        rolled_back["status"]["conditions"][0]["status"],
        json!("True")
    );
    assert!(
        rolled_back["status"].get("rollout").is_none(),
        "the pinned rollout is settled"
    );
    assert!(
        rolled_back["status"].get("pending").is_none(),
        "the effects landed"
    );
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "the stable Deployment is never patched under the split"
    );
    assert_recycled(&client).await;

    // Next pass: v3 is released from a clean slate -- not promoted over the
    // rollback, not resumed at v2's weight.
    let next = pass(&client, &rolled_back).await;
    assert_eq!(phase(&next), "Rolling");
    assert_eq!(next["status"]["rollout"]["revision"], json!("team/web:v3"));
    assert_eq!(next["status"]["rollout"]["step"], json!(0));
    let canary = stored(&client, &canary_dep_key()).await;
    assert_eq!(image(&canary), Some("team/web:v3"));
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        50,
        "step 0 of the NEW release"
    );
}

/// A first release (nothing promoted yet) rolled back by a flip lands
/// `Aborted`: there is no observed tag to stay promoted.
#[tokio::test]
async fn a_first_release_rolled_back_by_a_tag_flip_lands_aborted() {
    let client = client();
    seed_stable_pair(&client, "team/web:v1").await;
    let sp = create_pipeline(&client, "v1", true, None).await;
    create_build(&client, &sp, "web-v1-r00", "v1", "Succeeded").await;
    let rolling = pass(&client, &sp).await;
    assert_eq!(phase(&rolling), "Rolling");

    let sp = set_tag(&client, &rolling, "v2").await;
    create_build(&client, &sp, "web-v2-r00", "v2", "Succeeded").await;
    let rolled_back = pass(&client, &sp).await;
    assert_eq!(phase(&rolled_back), "Aborted");
    assert!(rolled_back["status"].get("observedTag").is_none());
    assert_eq!(reason(&rolled_back), "RolledBack");
    assert_eq!(
        rolled_back["status"]["conditions"][0]["status"],
        json!("False")
    );
    assert!(rolled_back["status"].get("pending").is_none());
    assert_recycled(&client).await;
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
}

/// What `roll`'s `fail` leaves behind (e.g. `CanaryConflict`): `Failed`,
/// the tag HELD as observed, the pinned rollout kept so an abort could
/// still name the children. The converged steady state holds that residue
/// while the tag stays; the tag transition recycles it and KEEPS the report
/// (the failure is still the truth about that tag).
#[tokio::test]
async fn failed_residue_is_recycled_on_the_tag_transition_and_the_report_is_kept() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let mut failed = rolling.clone();
    failed["status"]["phase"] = json!("Failed");
    failed["status"]["observedTag"] = json!("v2");
    failed["status"]["conditions"] = json!([{
        "type": "Ready", "status": "False", "reason": "CanaryConflict", "message": "held",
    }]);
    let failed = client
        .update(&sp_key(), failed, resource_version(&rolling))
        .await
        .unwrap();
    let held = pass(&client, &failed).await;
    assert_eq!(
        resource_version(&held),
        resource_version(&failed),
        "converged Failed: the residue is held while the tag stays"
    );
    assert!(!stored(&client, &canary_dep_key()).await.is_null());

    let sp = set_tag(&client, &held, "v3").await;
    create_build(&client, &sp, "web-v3-r00", "v3", "Succeeded").await;
    let rolled_back = pass(&client, &sp).await;
    assert_eq!(
        phase(&rolled_back),
        "Failed",
        "the report is the truth and stays"
    );
    assert_eq!(reason(&rolled_back), "CanaryConflict");
    assert_eq!(
        rolled_back["status"]["observedTag"],
        json!("v2"),
        "not advanced to v3"
    );
    assert!(
        rolled_back["status"].get("rollout").is_none(),
        "only the residue goes"
    );
    assert!(rolled_back["status"].get("pending").is_none());
    assert_recycled(&client).await;
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));

    let next = pass(&client, &rolled_back).await;
    assert_eq!(phase(&next), "Rolling", "v3 is released from a clean slate");
    assert_eq!(next["status"]["rollout"]["revision"], json!("team/web:v3"));
}

/// The worker dies on the rollback's first delete: the status + rollback
/// marker are committed, the split is already drained, no child is
/// recycled. The next pass resumes the
/// marker BEFORE deciding the new tag (no build minted, no second commit);
/// the pass after that builds the new tag.
#[tokio::test]
async fn a_crash_after_the_transition_commit_resumes_the_rollback_from_the_marker() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let sp = set_tag(&client, &rolling, "v3").await;
    let before = builds(&client).await.len();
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
    assert_eq!(phase(&committed), "Promoted");
    assert_eq!(committed["status"]["observedTag"], json!("v1"));
    assert_eq!(reason(&committed), "RolledBack");
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("rollback"));
    assert_eq!(marker["canaryDeployment"], json!("web-canary"));
    assert_eq!(marker["trafficSplit"], json!("web"));
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "no delete ran before the crash"
    );
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        0,
        "traffic first (review follow-up P3): the split is drained before any delete"
    );

    let resumed = pass(&client, &committed).await;
    assert_eq!(phase(&resumed), "Promoted", "the committed status is kept");
    assert!(resumed["status"].get("pending").is_none());
    assert_recycled(&client).await;
    assert_eq!(
        builds(&client).await.len(),
        before,
        "the resume pass decides nothing new"
    );

    let built = pass(&client, &resumed).await;
    assert_eq!(phase(&built), "Building", "v3 is minted on the clean slate");
    assert_eq!(builds(&client).await.len(), before + 1);
}
