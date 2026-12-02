//! Supersede of a committed-but-unapplied promotion (Pipeline P2, T8.3 /
//! T8.5, decisions Q56 / Q58).
//!
//! The `v2` promote commit lands `status.pending`, and BEFORE its effects
//! ran the operator flips `spec.image.tag` back to `v1` -- observed by the
//! same pass (`still_current`), or landing while the worker was dead /
//! the leader had stood down. The next pass must read the LIVE spec, refuse
//! to apply the stale promotion (the stable Deployment never switches to
//! the old target) and converge on the operator's target:
//!
//! * plain promote: the marker is dropped by CAS and the pass re-decides
//!   from the spec (`Promoted v1` through the normal promote, a no-op
//!   patch since the stable never left `v1`);
//! * canary promote: the release is abandoned -- its children are recycled
//!   and the split returns to the stable backend through a COMMITTED
//!   rollback marker (fresh GET + uid / revision / ownership checked), and
//!   the status lands the truthful `Promoted v1` (the stable never ran
//!   `v2`), so nothing is re-rolled;
//! * abort: a committed promotion is applied only while the spec still
//!   names its tag (the committed truth); a superseded one is rolled back.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; the interleaving client
//! injects the crash / the operator edit at a named call (no timing).

use serde_json::json;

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

/// Plain: the flip-back landed while the worker was dead (or the leader
/// had stood down). The resume drops the stale marker WITHOUT patching the
/// stable Deployment; the next pass converges on the spec through the
/// normal promote (a no-op patch), and the resync over that writes nothing.
#[tokio::test]
async fn a_pending_promotion_the_spec_moved_away_from_is_dropped_never_applied() {
    let client = client();
    let committed = committed_plain_v2(&client).await;
    let flipped = set_tag(&client, &committed, "v1").await;

    let superseded = pass(&client, &flipped).await;
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "the stale promotion never reaches the stable Deployment"
    );
    assert!(
        superseded["status"].get("pending").is_none(),
        "the stale marker is cleared (CAS on the fresh object)"
    );
    assert_eq!(builds(&client).await.len(), 2, "a resume mints nothing");

    let converged = pass(&client, &superseded).await;
    assert_eq!(phase(&converged), "Promoted");
    assert_eq!(converged["status"]["observedTag"], json!("v1"));
    assert_eq!(
        converged["status"]["lastBuild"]["name"],
        json!("web-v1-r00")
    );
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
    assert!(converged["status"].get("pending").is_none());
    assert_eq!(
        builds(&client).await.len(),
        2,
        "nothing minted, nothing rebuilt"
    );

    let revision = resource_version(&converged);
    pass(&client, &converged).await;
    assert_eq!(
        resource_version(&stored_sp(&client).await),
        revision,
        "converged on the operator's target: the resync writes nothing"
    );
}

/// The exact race: the flip-back lands between the commit and the
/// `still_current` re-read and is OBSERVED by that read. The pass touches
/// nothing and leaves the marker; the resume on the live object supersedes
/// it -- the stable Deployment never runs `v2`.
#[tokio::test]
async fn a_flip_observed_by_the_still_current_check_leaves_a_marker_the_resume_supersedes() {
    let client = client();
    seed_stable_pair(&client, "team/web:v1").await;
    let sp = create_pipeline(&client, "v1", false, Some("v1")).await;
    create_build(&client, &sp, "web-v1-r00", "v1", "Succeeded").await;
    let sp = set_tag(&client, &sp, "v2").await;
    create_build(&client, &sp, "web-v2-r00", "v2", "Succeeded").await;
    // GET #1 on the pipeline = the pass's linearization read; GET #2 = the
    // `still_current` re-read after the commit: the flip lands under it.
    let racing = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: sp_key(),
            hit: 2,
            hook: Hook::Edit(json!({"spec": {"image": {"tag": "v1"}}})),
        }),
    );
    let racing_client: TestClient = racing.clone();
    reconcile(&racing_client, &sp, &cfg()).await.unwrap();
    let committed = stored_sp(&client).await;
    assert_eq!(
        committed["spec"]["image"]["tag"],
        json!("v1"),
        "the flip landed"
    );
    assert_eq!(
        committed["status"]["observedTag"],
        json!("v2"),
        "the commit landed"
    );
    assert_eq!(
        committed["status"]["pending"]["kind"],
        json!("promotion"),
        "the marker is left for the resume"
    );
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "no effect once the flip was observed"
    );

    let superseded = pass(&client, &committed).await;
    assert!(
        superseded["status"].get("pending").is_none(),
        "marker dropped"
    );
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
    let converged = pass(&client, &superseded).await;
    assert_eq!(converged["status"]["observedTag"], json!("v1"));
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
}

/// Plain, the OTHER interleaving: the image patch HAD landed before the
/// worker died (the stable runs `v2`), then the operator flipped back. The
/// committed promotion is the truth and stands; the resume only drops the
/// marker, and the normal promote converges the stable Deployment on the
/// spec's `v1` again.
#[tokio::test]
async fn a_promotion_that_had_landed_keeps_its_committed_truth_and_the_flip_converges() {
    let client = client();
    let committed = committed_plain_v2(&client).await;
    // The crash happened AFTER the patch: the stable already runs `v2`.
    let stable = stored(&client, &dep_key()).await;
    let mut patched = stable.clone();
    patched["spec"]["template"]["spec"]["containers"][0]["image"] = json!("team/web:v2");
    client
        .update(&dep_key(), patched, resource_version(&stable))
        .await
        .unwrap();
    let flipped = set_tag(&client, &committed, "v1").await;

    let superseded = pass(&client, &flipped).await;
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v2"),
        "the resume neither applies nor reverts: the landed promotion is the truth"
    );
    assert_eq!(
        superseded["status"]["observedTag"],
        json!("v2"),
        "the committed truth is kept"
    );
    assert!(
        superseded["status"].get("pending").is_none(),
        "marker dropped"
    );

    let converged = pass(&client, &superseded).await;
    assert_eq!(converged["status"]["observedTag"], json!("v1"));
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "the normal promote converges the flip"
    );
    assert_eq!(
        converged["status"]["lastBuild"]["name"],
        json!("web-v1-r00")
    );
}

/// Canary: the flip-back lands while the canary promotion was owed. The
/// resume commits a rollback marker on the fresh object, recycles the
/// abandoned release (children + split, identity-checked) and lands the
/// truthful `Promoted v1`: the stable never ran `v2`, nothing is re-rolled,
/// the resync over the result writes nothing.
#[tokio::test]
async fn a_pending_canary_promotion_the_spec_moved_away_from_is_rolled_back_and_converges() {
    let client = client();
    let committed = committed_canary_v2(&client).await;
    let flipped = set_tag(&client, &committed, "v1").await;

    let superseded = pass(&client, &flipped).await;
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "the stale promotion never reaches the stable Deployment"
    );
    assert_recycled(&client).await;
    assert_eq!(phase(&superseded), "Promoted");
    assert_eq!(
        superseded["status"]["observedTag"],
        json!("v1"),
        "the stable never ran v2: the status tells the truth"
    );
    assert_eq!(
        superseded["status"]["lastBuild"]["name"],
        json!("web-v1-r00")
    );
    assert_eq!(reason(&superseded), "Promoted");
    assert!(
        superseded["status"].get("pending").is_none(),
        "marker cleared"
    );
    assert!(
        superseded["status"].get("rollout").is_none(),
        "no rollout in flight"
    );
    assert_eq!(
        builds(&client).await.len(),
        2,
        "nothing minted, nothing rebuilt"
    );

    let revision = resource_version(&superseded);
    pass(&client, &superseded).await;
    assert_eq!(
        resource_version(&stored_sp(&client).await),
        revision,
        "converged on the operator's target: the canary is not re-rolled"
    );
    assert_recycled(&client).await;
}

/// Canary, crash INSIDE the supersede: the `Promoted v1` + rollback marker
/// is committed, the worker dies at the first child delete. Nothing was
/// recycled before the crash; the next pass resumes the rollback marker,
/// finishes the recycle and clears it. The stable never moved.
#[tokio::test]
async fn a_crash_inside_the_canary_supersede_resumes_the_recycle_from_the_marker() {
    let client = client();
    let committed = committed_canary_v2(&client).await;
    let flipped = set_tag(&client, &committed, "v1").await;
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
    reconcile(&dying_client, &flipped, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let mid = stored_sp(&client).await;
    assert_eq!(phase(&mid), "Promoted", "the supersede committed first");
    assert_eq!(mid["status"]["observedTag"], json!("v1"));
    assert_eq!(
        mid["status"]["pending"]["kind"],
        json!("rollback"),
        "the recycle is owed through a committed marker"
    );
    assert_eq!(
        mid["status"]["pending"]["canaryDeployment"],
        json!("web-canary")
    );
    assert!(
        !stored(&client, &canary_dep_key()).await.is_null(),
        "no delete before the commit"
    );
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));

    let resumed = pass(&client, &mid).await;
    assert_recycled(&client).await;
    assert_eq!(phase(&resumed), "Promoted");
    assert_eq!(resumed["status"]["observedTag"], json!("v1"));
    assert!(resumed["status"].get("pending").is_none(), "marker cleared");
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v1"));
    let revision = resource_version(&resumed);
    pass(&client, &resumed).await;
    assert_eq!(resource_version(&stored_sp(&client).await), revision);
}

/// Canary, the patch HAD landed before the flip: the committed promotion
/// is the truth (`observedTag v2`, the stable runs `v2`), so the resume
/// recycles the abandoned release but keeps the status; the operator's
/// flip is then converged by the normal flow (a canary roll of `v1`, the
/// existing post-promote semantics) -- never by re-applying `v2`.
#[tokio::test]
async fn a_landed_canary_promotion_is_recycled_with_its_truth_and_the_flip_rolls_normally() {
    let client = client();
    let committed = committed_canary_v2(&client).await;
    let stable = stored(&client, &dep_key()).await;
    let mut patched = stable.clone();
    patched["spec"]["template"]["spec"]["containers"][0]["image"] = json!("team/web:v2");
    client
        .update(&dep_key(), patched, resource_version(&stable))
        .await
        .unwrap();
    let flipped = set_tag(&client, &committed, "v1").await;

    let superseded = pass(&client, &flipped).await;
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v2"));
    assert_eq!(
        superseded["status"]["observedTag"],
        json!("v2"),
        "the committed truth stands"
    );
    assert!(
        superseded["status"].get("pending").is_none(),
        "marker cleared"
    );
    assert_recycled(&client).await;

    // The normal flow now rolls `v1` as a canary (spec tag != observed).
    let rolling = pass(&client, &superseded).await;
    assert_eq!(phase(&rolling), "Rolling");
    let canary = stored(&client, &canary_dep_key()).await;
    assert!(!canary.is_null(), "the v1 release re-creates its children");
    assert_eq!(image(&canary), Some("team/web:v1"));
    assert_eq!(stable_image(&client).await.as_deref(), Some("team/web:v2"));
}

/// Abort with the spec ALREADY flipped back: the committed `v2` promotion
/// is NOT applied (the operator no longer wants it); the release is
/// recycled and the status lands `Aborted` on the truthful `v1`. Once the
/// operator clears the abort the pipeline is converged on `v1` -- nothing
/// is re-rolled.
#[tokio::test]
async fn an_abort_after_the_flip_does_not_apply_the_committed_promotion() {
    let client = client();
    let committed = committed_canary_v2(&client).await;
    let flipped = set_tag(&client, &committed, "v1").await;
    let aborting = set_abort(&client, &flipped).await;

    let aborted = pass(&client, &aborting).await;
    assert_eq!(phase(&aborted), "Aborted");
    assert_eq!(
        aborted["status"]["observedTag"],
        json!("v1"),
        "the stable never ran v2"
    );
    assert_eq!(
        stable_image(&client).await.as_deref(),
        Some("team/web:v1"),
        "the superseded promotion is not applied"
    );
    assert_recycled(&client).await;
    assert!(aborted["status"].get("pending").is_none(), "marker cleared");

    let revision = resource_version(&aborted);
    pass(&client, &aborted).await;
    assert_eq!(
        resource_version(&stored_sp(&client).await),
        revision,
        "a repeated abort over the recycled release writes nothing"
    );

    let cleared = clear_abort(&client, &aborted).await;
    let converged = pass(&client, &cleared).await;
    assert_eq!(
        resource_version(&converged),
        resource_version(&cleared),
        "converged on the operator's target once the abort is cleared"
    );
    assert_recycled(&client).await;
    assert_eq!(
        builds(&client).await.len(),
        2,
        "nothing minted, nothing rebuilt"
    );
}
