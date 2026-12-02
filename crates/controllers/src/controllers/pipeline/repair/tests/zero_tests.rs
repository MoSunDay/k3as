//! Split reset before the canary Deployment mutation (T8.5 review defect 2,
//! Q58) and the finalizer the roll commits (`init-pro.io/canary-cleanup`).
//!
//! A `roll` that starts a NEW revision used to re-image the canary
//! Deployment first and publish step 0 later, so the weight the previous
//! revision had left on the `TrafficSplit` reached the new pods in between.
//! The reset is now COMMITTED in the very status write that precedes the
//! child upsert (`status.pending.kind == "splitReset"`) and applied BEFORE
//! `ensure_deployment`; a crash resumes it from the marker, and a roll that
//! CONTINUES the same revision (soaking) never touches the split.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; the crash is injected
//! at a named call (no timing).

use serde_json::json;

use crate::controllers::pipeline::reconcile;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};
use crate::object::resource_version;

use super::fixtures::*;

/// Soaking (same revision): the split keeps its published weight, no
/// marker is minted, nothing is rewritten.
#[tokio::test]
async fn a_continuing_roll_keeps_the_published_weight_and_mints_no_marker() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let split = stored(&client, &split_key()).await;
    let canary = stored(&client, &canary_dep_key()).await;

    let again = pass(&client, &rolling).await;
    assert_eq!(phase(&again), "Rolling");
    assert_eq!(again["status"]["rollout"]["step"], json!(0));
    assert!(again["status"].get("pending").is_none(), "no reset owed");
    assert_eq!(
        resource_version(&again),
        resource_version(&rolling),
        "the pipeline itself is not rewritten while soaking"
    );
    assert_eq!(
        resource_version(&stored(&client, &split_key()).await),
        resource_version(&split),
        "the split is not rewritten while soaking"
    );
    assert_eq!(
        resource_version(&stored(&client, &canary_dep_key()).await),
        resource_version(&canary),
        "nor is the converged Deployment"
    );
    assert_eq!(weight(&split, "web-stable-canary"), 50);
}

/// Legacy residue: a release that ENDED (`Promoted v1`) while its children
/// stayed out there at their step weight -- the leak the review describes
/// (the canary Deployment used to be re-imaged first, so the next revision
/// inherited that weight). The roll of the next tag does not continue that
/// rollout: it COMMITS the split reset and applies it BEFORE the canary
/// Deployment is re-imaged. The worker dies on the reset's read: the marker
/// is committed, nothing is applied -- the Deployment still ships v2. The
/// resync applies the reset and clears the marker without touching the
/// child; the pass after that re-images the Deployment and publishes step 0
/// from the reset split.
#[tokio::test]
async fn a_new_revision_zeroes_the_split_before_the_canary_deployment_is_re_imaged() {
    let client = client();
    let rolling = roll_v2(&client).await;
    let mut ended = rolling.clone();
    ended["status"] = json!({"phase": "Promoted", "observedTag": "v1"});
    let ended = client
        .update(&sp_key(), ended, resource_version(&rolling))
        .await
        .unwrap();
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        50,
        "fixture: the previous revision's weight is still published"
    );
    assert_eq!(
        image(&stored(&client, &canary_dep_key()).await),
        Some("team/web:v2")
    );
    let sp = set_tag(&client, &ended, "v3").await;
    create_build(&client, &sp, "web-v3-r00", "v3", "Succeeded").await;

    // `roll` reads the split once for the wiring check (hit 1); hit 2 is
    // the reset's own read -- i.e. after the commit.
    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: split_key(),
            hit: 2,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &sp, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(&client).await;
    assert_eq!(phase(&committed), "Rolling");
    let marker = &committed["status"]["pending"];
    assert_eq!(
        marker["kind"],
        json!("splitReset"),
        "the reset is committed first"
    );
    assert_eq!(marker["trafficSplit"], json!("web"));
    assert_eq!(marker["canaryService"], json!("web-stable-canary"));
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        50,
        "not applied yet"
    );
    assert_eq!(
        image(&stored(&client, &canary_dep_key()).await),
        Some("team/web:v2"),
        "the Deployment is not re-imaged before the reset"
    );

    // Resync: the marker's reset lands and the marker clears -- children untouched.
    let resumed = pass(&client, &committed).await;
    assert_eq!(phase(&resumed), "Rolling");
    assert!(resumed["status"].get("pending").is_none());
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        0,
        "stable 100 / canary 0"
    );
    assert_eq!(
        image(&stored(&client, &canary_dep_key()).await),
        Some("team/web:v2"),
        "the resume decides nothing about the children"
    );

    // Next pass: the roll re-images the Deployment, then publishes step 0.
    let rolled = pass(&client, &resumed).await;
    assert_eq!(phase(&rolled), "Rolling");
    assert_eq!(
        rolled["status"]["rollout"]["revision"],
        json!("team/web:v3")
    );
    assert_eq!(rolled["status"]["rollout"]["step"], json!(0));
    assert!(rolled["status"].get("pending").is_none());
    assert_eq!(
        image(&stored(&client, &canary_dep_key()).await),
        Some("team/web:v3"),
        "re-imaged after the reset"
    );
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        50,
        "step 0 of the new revision"
    );
}

/// The finalizer is part of the roll's commit: a worker dying on the
/// canary Deployment's first read leaves the pipeline `Rolling` + held by
/// `init-pro.io/canary-cleanup` with NO child; the roll over the committed
/// object creates the children and adds nothing twice.
#[tokio::test]
async fn roll_holds_the_canary_finalizer_before_the_first_child_exists() {
    let client = client();
    seed_stable_pair(&client, "team/web:v1").await;
    let sp = create_pipeline(&client, "v1", true, Some("v1")).await;
    create_build(&client, &sp, "web-v1-r00", "v1", "Succeeded").await;
    let sp = set_tag(&client, &sp, "v2").await;
    create_build(&client, &sp, "web-v2-r00", "v2", "Succeeded").await;
    assert!(
        sp.pointer("/metadata/finalizers").is_none(),
        "fixture: nothing held yet"
    );

    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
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
        committed["metadata"]["finalizers"],
        json!(["init-pro.io/canary-cleanup"]),
        "held before the first child"
    );
    assert_eq!(phase(&committed), "Rolling");
    assert!(stored(&client, &canary_dep_key()).await.is_null());
    assert!(stored(&client, &canary_svc_key()).await.is_null());

    let rolling = pass(&client, &committed).await;
    assert_eq!(
        rolling["metadata"]["finalizers"],
        json!(["init-pro.io/canary-cleanup"]),
        "never added twice"
    );
    assert!(!stored(&client, &canary_dep_key()).await.is_null());
    assert!(!stored(&client, &canary_svc_key()).await.is_null());
}
