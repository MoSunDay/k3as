//! Release identity under an operator RENAME of `spec.release` mid-roll
//! (final controller review P2 b; TODO **T8.5**, decision **Q58**).
//!
//! `roll` used to re-read the names from the live spec on every pass, so a
//! rename of `trafficSplit` / `stableService` / `canaryService` /
//! `canaryDeployment` while the canary was out there adopted the new names
//! (a second pair under the new names, the old one orphaned at its weight)
//! and the abort / rollback recycled the NEW names and reset the NEW split
//! -- leaving the real children and their weights behind forever.
//!
//! The names are now PINNED on `status.rollout` before the first child
//! exists and kept until the release converges; after a promote (pin gone,
//! children retained) the owned pair out there is the identity and a
//! renamed spec is never adopted. A legacy in-flight rollout without the
//! pin adopts nothing when two pairs are out there: the pass fails closed
//! (`Failed`/`ReleaseIdentityAmbiguous`, retryable) and an abort recycles
//! EVERYTHING by identity.

use serde_json::{json, Value};
use storage::Key;

use crate::controllers::pipeline::reconcile;
use crate::object::resource_version;

use super::fixtures::*;
use super::identity_fixtures::*;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};

/// An operator-owned split under the renamed name, wired to the renamed
/// stable Service only (the NEXT release's entry): nothing of THIS release.
async fn operator_split(client: &TestClient) -> Value {
    client
        .create(
            &renamed_split_key(),
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "TrafficSplit",
                "metadata": {"name": "web-2", "namespace": "default"},
                "spec": {"service": "web-entry-2", "backends": [
                    {"service": "web-stable-2", "weight": 100},
                ]},
            }),
        )
        .await
        .unwrap()
}

async fn assert_operator_split_untouched(client: &TestClient, written: &Value) {
    assert_eq!(
        resource_version(&stored(client, &renamed_split_key()).await),
        resource_version(written),
        "the split under the renamed name is not this release's"
    );
}

/// Soaking: the pass keeps the pinned identity -- nothing under the new
/// names, the old split untouched, zero writes. Soak elapsed: the promote
/// patches the stable Deployment and resets the OLD split through the
/// pinned names; the renamed names are never adopted.
#[tokio::test]
async fn rename_mid_roll_keeps_the_pinned_names_until_the_promote() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let renamed = rename_release(&client, &rolling).await;

    let waited = pass(&client, &renamed).await;
    assert_eq!(phase(&waited), "Rolling");
    assert_eq!(
        waited["status"]["rollout"]["canaryDeployment"],
        json!("web-canary"),
        "the pinned identity is kept"
    );
    assert_eq!(
        resource_version(&waited),
        resource_version(&renamed),
        "a soaking pass over a renamed spec writes nothing"
    );
    assert_old_pair_live(&client, 50).await;
    assert_renamed_never_created(&client).await;
    assert!(stored(&client, &renamed_split_key()).await.is_null());

    let ready = soak_elapsed(&client, &waited).await;
    let promoted = pass(&client, &ready).await;
    assert_eq!(phase(&promoted), "Promoted");
    assert_eq!(promoted["status"]["observedTag"], json!("v2"));
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v2"));
    assert_split_reset(&client, &split_key(), "web-stable", "web-stable-canary").await;
    assert_renamed_never_created(&client).await;
    assert!(stored(&client, &renamed_split_key()).await.is_null());
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "the promote retains the children (Q58)"
    );
}

/// Rename mid-roll, then abort: the pinned pair is recycled and the old
/// split reset; the operator's split under the new name is left alone.
#[tokio::test]
async fn rename_mid_roll_then_abort_recycles_the_old_pair_only() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let renamed = rename_release(&client, &rolling).await;
    let waited = pass(&client, &renamed).await;
    let written = operator_split(&client).await;

    let aborting = set_abort(&client, &waited).await;
    let aborted = pass(&client, &aborting).await;
    assert_eq!(phase(&aborted), "Aborted");
    assert_eq!(
        aborted["status"]["observedTag"],
        json!("v1"),
        "an abort never promotes"
    );
    assert!(aborted["status"].get("pending").is_none(), "marker cleared");
    assert!(
        aborted["status"].get("rollout").is_none(),
        "no rollout left"
    );
    assert!(
        stored(&client, &canary_dep_key()).await.is_null(),
        "old pair recycled"
    );
    assert!(
        stored(&client, &canary_svc_key()).await.is_null(),
        "old pair recycled"
    );
    assert_split_reset(&client, &split_key(), "web-stable", "web-stable-canary").await;
    assert_renamed_never_created(&client).await;
    assert_operator_split_untouched(&client, &written).await;
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
}

/// Promote (pin dropped, children retained), THEN rename + abort: no
/// pinned rollout is left, so the owned pair out there is the identity --
/// the retained pair is recycled, the old split stays reset, and the
/// renamed spec (whose children never existed) is not adopted.
#[tokio::test]
async fn rename_after_the_promote_then_abort_recycles_the_retained_pair() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let ready = soak_elapsed(&client, &rolling).await;
    let promoted = pass(&client, &ready).await;
    assert_eq!(phase(&promoted), "Promoted");
    assert!(
        promoted["status"].get("rollout").is_none(),
        "the pin is gone"
    );
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "retained"
    );

    let renamed = rename_release(&client, &promoted).await;
    let written = operator_split(&client).await;
    let aborting = set_abort(&client, &renamed).await;
    let aborted = pass(&client, &aborting).await;
    assert_eq!(phase(&aborted), "Aborted");
    assert_eq!(
        aborted["status"]["observedTag"],
        json!("v2"),
        "the committed promotion stays the truth"
    );
    assert!(aborted["status"].get("pending").is_none(), "marker cleared");
    assert!(
        stored(&client, &canary_dep_key()).await.is_null(),
        "retained pair recycled"
    );
    assert!(
        stored(&client, &canary_svc_key()).await.is_null(),
        "retained pair recycled"
    );
    assert_split_reset(&client, &split_key(), "web-stable", "web-stable-canary").await;
    assert_renamed_never_created(&client).await;
    assert_operator_split_untouched(&client, &written).await;
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v2"));
}

/// Rename mid-roll, then flip-back: the rollback recycles the pinned pair
/// and lands `Promoted <observed>`; the renamed names are never adopted.
#[tokio::test]
async fn rename_mid_roll_then_flip_back_rolls_the_old_pair_back() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let renamed = rename_release(&client, &rolling).await;
    let waited = pass(&client, &renamed).await;

    let flipped = set_tag(&client, &waited, "v1").await;
    let repaired = pass(&client, &flipped).await;
    assert_settled(&client, &repaired, "v1", "team/web:v1").await;
    assert_eq!(reason(&repaired), "Promoted");
    assert_renamed_never_created(&client).await;
    assert!(stored(&client, &renamed_split_key()).await.is_null());
}

/// Rename mid-roll, promote committed, crash before the stable patch: the
/// promotion marker carries the PINNED names. The operator flips back: the
/// supersede recycles through the marker's names -- never the renamed
/// spec's -- and the stale v2 never reaches the stable Deployment.
#[tokio::test]
async fn rename_mid_roll_promote_crash_then_flip_back_supersedes_through_the_marker_names() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let renamed = rename_release(&client, &rolling).await;
    let waited = pass(&client, &renamed).await;
    let ready = soak_elapsed(&client, &waited).await;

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
    assert_eq!(phase(&committed), "Promoted");
    assert_eq!(committed["status"]["observedTag"], json!("v2"));
    let marker = &committed["status"]["pending"];
    assert_eq!(marker["kind"], json!("promotion"));
    assert_eq!(marker["canary"], json!(true));
    assert_eq!(
        marker["canaryDeployment"],
        json!("web-canary"),
        "the marker carries the pinned names"
    );
    assert_eq!(marker["trafficSplit"], json!("web"));
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "the patch never ran"
    );

    let flipped = set_tag(&client, &committed, "v1").await;
    let superseded = pass(&client, &flipped).await;
    assert_settled(&client, &superseded, "v1", "team/web:v1").await;
    assert_renamed_never_created(&client).await;
    assert!(stored(&client, &renamed_split_key()).await.is_null());
}

/// A LEGACY in-flight rollout (no pin) with the leftover of a rename under
/// the old code: two owned pairs. `roll` cannot attribute the release and
/// fails CLOSED -- nothing is created, recycled or re-weighted, the report
/// is retryable (a resync writes nothing) -- until an abort recycles BOTH
/// pairs and BOTH splits by identity.
#[tokio::test]
async fn legacy_rollout_with_a_leftover_pair_fails_closed_until_an_abort_recycles_everything() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let legacy = legacy_rollout(&client, &rolling).await;
    let leftover = leftover_pair(&client, &legacy).await;
    let entry = stored(&client, &split_key()).await;

    let failed = pass(&client, &legacy).await;
    assert_eq!(phase(&failed), "Failed", "fail closed");
    assert_eq!(reason(&failed), "ReleaseIdentityAmbiguous");
    assert_eq!(failed["status"]["observedTag"], json!("v2"));
    assert!(failed["status"].get("pending").is_none());
    assert_old_pair_live(&client, 50).await;
    assert!(
        !stored(&client, &renamed_dep_key()).await.is_null(),
        "nothing is recycled by a failure report"
    );
    assert_eq!(
        resource_version(&stored(&client, &renamed_split_key()).await),
        resource_version(&leftover),
        "the leftover split keeps its weights until the abort"
    );
    assert_eq!(
        resource_version(&stored(&client, &split_key()).await),
        resource_version(&entry)
    );
    let revision = resource_version(&failed);
    pass(&client, &failed).await;
    assert_eq!(
        resource_version(&stored_sp(&client).await),
        revision,
        "the same failure is not re-reported"
    );

    let aborting = set_abort(&client, &failed).await;
    let aborted = pass(&client, &aborting).await;
    assert_eq!(phase(&aborted), "Aborted");
    assert!(aborted["status"].get("pending").is_none(), "marker cleared");
    for (key, what) in [
        (canary_dep_key(), "canary Deployment"),
        (canary_svc_key(), "canary Service"),
        (renamed_dep_key(), "leftover Deployment"),
        (renamed_svc_key(), "leftover Service"),
    ] {
        assert!(
            stored(&client, &key).await.is_null(),
            "{what} recycled by identity"
        );
    }
    assert_split_reset(&client, &split_key(), "web-stable", "web-stable-canary").await;
    assert_split_reset(
        &client,
        &renamed_split_key(),
        "web-stable-2",
        "web-stable-2-canary",
    )
    .await;
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
    assert!(
        stored(&client, &Key::new("", "services", "default", "web-stable"))
            .await
            .is_object(),
        "fixture: the stable Service is never touched"
    );
}
