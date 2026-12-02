//! Release identity when `spec.release` is gone or never pinned its names
//! (final controller review P2 a; TODO **T8.5**, decision **Q58**).
//!
//! The old rollback took its child/split names from `parse_release(sp)`,
//! so an operator deleting (or breaking) `spec.release` together with the
//! tag flip-back got `names = None`: the marker named nothing, the split
//! kept weights pointing at a Service the sweep deleted, and a release
//! removed on the SAME tag fell into the plain promote, which dropped the
//! identity entirely. The identity is now recovered from the pinned
//! `status.rollout`, then the pending marker, then the owned children
//! ([`canary::identity`]), and every wind-down ends in the identity sweep.
//! A legacy status (no pinned names) is the explicit boundary: discovery
//! is the only record left, and nothing is ever deleted by a bare name.

use serde_json::json;

use crate::controllers::pipeline::reconcile;
use crate::object::resource_version;

use super::fixtures::*;
use super::identity_fixtures::*;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};

/// Flip-back + `spec.release` deleted; the worker dies at the first child
/// delete. The rollback marker carries the PINNED names (not the spec's,
/// there are none), so the resume recycles the right children AND resets
/// the right split -- no dangling canary weight on a deleted Service.
#[tokio::test]
async fn flip_back_with_the_release_removed_recovers_the_pinned_names_across_a_crash() {
    let client = client();
    let rolling = roll_v2(&client).await;
    assert_eq!(
        rolling["status"]["rollout"]["canaryDeployment"],
        json!("web-canary"),
        "fixture: the rollout pins the release identity"
    );
    let sp = remove_release(&client, &rolling, Some("v1")).await;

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
    assert_eq!(
        phase(&committed),
        "Promoted",
        "the rollback commit landed first"
    );
    assert_eq!(committed["status"]["observedTag"], json!("v1"));
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("rollback"));
    for (field, value) in [
        ("canaryDeployment", "web-canary"),
        ("canaryService", "web-stable-canary"),
        ("trafficSplit", "web"),
        ("stableService", "web-stable"),
    ] {
        assert_eq!(
            marker[field],
            json!(value),
            "the pinned {field} is recovered"
        );
    }
    // Traffic first (review follow-up P3): the split is already drained,
    // both children are still live -- the resume owes exactly the deletes.
    assert_old_pair_live(&client, 0).await;

    let resumed = pass(&client, &committed).await;
    assert_settled(&client, &resumed, "v1", "team/web:v1").await;
    assert_eq!(resumed["status"]["lastBuild"]["name"], json!("web-v1-r00"));
}

/// The same flip-back over a LEGACY rollout (a pre-pin `status.rollout`
/// without names): discovery is the record. The worker dies at the SECOND
/// delete; the marker carries the discovered names, the resume finishes
/// the recycle and the split reset.
#[tokio::test]
async fn flip_back_over_a_legacy_rollout_recovers_the_identity_by_discovery() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let legacy = legacy_rollout(&client, &rolling).await;
    assert!(legacy["status"]["rollout"]
        .get("canaryDeployment")
        .is_none());
    let sp = remove_release(&client, &legacy, Some("v1")).await;

    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::DeleteIfRevision,
            key: canary_svc_key(),
            hit: 1,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &sp, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(&client).await;
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("rollback"));
    assert_eq!(
        marker["canaryDeployment"],
        json!("web-canary"),
        "the owned pair out there names the release"
    );
    assert_eq!(marker["trafficSplit"], json!("web"));
    assert!(
        stored(&client, &canary_dep_key()).await.is_null(),
        "the first delete landed before the crash"
    );
    assert!(
        !stored(&client, &canary_svc_key()).await.is_null(),
        "the crash landed before the second delete"
    );

    let resumed = pass(&client, &committed).await;
    assert_settled(&client, &resumed, "v1", "team/web:v1").await;
}

/// `spec.release` removed while the canary rolled, tag unchanged: the
/// build of that tag is still the operator's target, so it is promoted
/// DIRECTLY and the canary recycled through one committed marker. A
/// converged resync writes nothing.
#[tokio::test]
async fn release_removed_on_the_same_tag_promotes_directly_and_recycles_the_canary() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let sp = remove_release(&client, &rolling, None).await;

    let promoted = pass(&client, &sp).await;
    assert_settled(&client, &promoted, "v2", "team/web:v2").await;
    assert_eq!(reason(&promoted), "Promoted");
    assert_eq!(promoted["status"]["lastBuild"]["name"], json!("web-v2-r00"));

    let revision = resource_version(&promoted);
    pass(&client, &promoted).await;
    assert_eq!(resource_version(&stored_sp(&client).await), revision);
}

/// The abandon's commit (`Promoted` + recycle marker) lands, the stable
/// patch lands, the worker dies at the first child delete: the resume
/// finishes the recycle from the marker (`recycle: true` + the names).
#[tokio::test]
async fn abandon_crash_before_the_first_delete_resumes_the_recycle_from_the_marker() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let sp = remove_release(&client, &rolling, None).await;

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
    assert_eq!(committed["status"]["observedTag"], json!("v2"));
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("promotion"));
    assert_eq!(marker["canary"], json!(true));
    assert_eq!(marker["recycle"], json!(true));
    assert_eq!(marker["canaryDeployment"], json!("web-canary"));
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v2"),
        "the stable patch landed before the crash"
    );
    // Traffic first (review follow-up P3): drained split, live children.
    assert_old_pair_live(&client, 0).await;

    let resumed = pass(&client, &committed).await;
    assert_settled(&client, &resumed, "v2", "team/web:v2").await;
}

/// A LEGACY canary promotion marker (no names) the operator flipped away
/// from: the supersede recycles the pair discovery names and resets the
/// split wired to it; the stale v2 never reaches the stable Deployment.
#[tokio::test]
async fn legacy_name_less_promotion_marker_is_superseded_through_discovery() {
    let client = client();
    let committed = committed_canary_v2(&client).await;
    let committed = legacy_marker(&client, &committed).await;
    assert!(committed["status"]["pending"]
        .get("canaryDeployment")
        .is_none());

    let flipped = set_tag(&client, &committed, "v1").await;
    let superseded = pass(&client, &flipped).await;
    assert_settled(&client, &superseded, "v1", "team/web:v1").await;
    assert_eq!(
        superseded["status"]["lastBuild"]["name"],
        json!("web-v1-r00")
    );
}
