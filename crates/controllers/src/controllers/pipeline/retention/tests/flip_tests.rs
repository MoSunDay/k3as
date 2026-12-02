//! Review blocker R1 (T8.3 retention): a tag flip BACK to a `Build` that
//! has fallen out of the newest-N terminal history. The sweep runs on the
//! fresh LIST while the promote/hold decision below still reads the
//! PRE-sweep list, so the current tag's Build must be protected from the
//! plan for as long as the tag is pending.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]: the pipeline is
//! promoted through its tags with terminal children seeded directly (the
//! Build worker's output) -- no docker, no registry.

use std::sync::Arc;

use serde_json::{json, Value};
use storage::Key;

use crate::client::Client;
use crate::controllers::pipeline::{reconcile, BUILD_HISTORY_RETENTION};
use crate::object::resource_version;

use super::{build_names, cfg, client, create, owned_build};

/// Terminal Builds kept per owner once the history is bounded.
const N: usize = BUILD_HISTORY_RETENTION;

fn sp_key() -> Key {
    Key::new("init-pro.io", "servicepipelines", "default", "web")
}

async fn pipeline(client: &Arc<dyn Client>, tag: &str) -> Value {
    client
        .create(
            &sp_key(),
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "ServicePipeline",
                "metadata": {"name": "web", "namespace": "default"},
                "spec": {
                    "image": {"repository": "team/web", "tag": tag},
                    "source": {"context": "/src/web"},
                },
            }),
        )
        .await
        .unwrap()
}

/// Operator edit: flip `spec.image.tag`; the status is left untouched.
async fn set_tag(client: &Arc<dyn Client>, sp: &Value, tag: &str) -> Value {
    let mut next = sp.clone();
    next["spec"]["image"]["tag"] = json!(tag);
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// Seed one terminal child of `web` for `tag` -- what the Build worker
/// leaves behind (the storage stamps uid + revision in creation order).
async fn seed(client: &Arc<dyn Client>, sp: &Value, name: &str, tag: &str, phase: &str) {
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    let mut b = owned_build(name, phase, "web", uid, true);
    b["spec"]["image"]["tag"] = json!(tag);
    create(client, b).await;
}

/// The backlog: `N + 1` newer terminal `prod` children on top of the one
/// already promoted, i.e. a history the sweep has NOT drained yet (the
/// pipeline controller was paused / down while these Builds finalized).
async fn seed_backlog(client: &Arc<dyn Client>, sp: &Value) {
    for i in 1..=N + 1 {
        seed(
            client,
            sp,
            &format!("web-prod-r{i:02}"),
            "prod",
            "Succeeded",
        )
        .await;
    }
}

async fn stored(client: &Arc<dyn Client>) -> Value {
    client.get(&sp_key()).await.unwrap().unwrap()
}

/// One real reconcile pass from the stored pipeline; returns the stored
/// pipeline afterwards.
async fn pass(client: &Arc<dyn Client>, sp: &Value) -> Value {
    reconcile(client, sp, &cfg()).await.unwrap();
    stored(client).await
}

/// Common shape after the flip-back pass: the two oldest `prod` children
/// went, the current tag's child survived as the ONE extra over N.
fn assert_flip_back_sweep(after: &[String]) {
    assert_eq!(after.len(), N + 1, "{after:?}");
    assert_eq!(after.first().map(String::as_str), Some("web-dev-r00"));
    for gone in ["web-prod-r00", "web-prod-r01"] {
        assert!(
            !after.iter().any(|n| n == gone),
            "{gone} must be reclaimed: {after:?}"
        );
    }
}

/// `dev` (Succeeded) -> `prod` -> back to `dev`: the current tag's child is
/// the OLDEST of 13 terminal Builds. The sweep must spare it, so `promote`
/// records a `lastBuild` that still exists and mints nothing; the promote
/// converges the pipeline and the NEXT pass resumes the plain newest-N.
#[tokio::test]
async fn succeeded_flip_back_promotes_a_build_that_survives_the_sweep() {
    let client = client();
    // dev is promoted for real, then prod on its first child.
    let sp = pipeline(&client, "dev").await;
    seed(&client, &sp, "web-dev-r00", "dev", "Succeeded").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["observedTag"], json!("dev"));
    let sp = set_tag(&client, &sp, "prod").await;
    seed(&client, &sp, "web-prod-r00", "prod", "Succeeded").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["observedTag"], json!("prod"));
    assert_eq!(build_names(&client).await.len(), 2, "both children kept");

    // Backlog while the controller is not running, then the flip back:
    // dev-r00 is outside the newest-N and observedTag (prod) != dev.
    seed_backlog(&client, &sp).await;
    let sp = set_tag(&client, &sp, "dev").await;

    let sp = pass(&client, &sp).await;
    let after = build_names(&client).await;
    assert_flip_back_sweep(&after);
    // Promoted on the SURVIVING child: `lastBuild` names a stored Build and
    // no second dev child was minted.
    assert_eq!(sp["status"]["phase"], json!("Promoted"));
    assert_eq!(sp["status"]["observedTag"], json!("dev"));
    assert_eq!(sp["status"]["lastBuild"]["name"], json!("web-dev-r00"));
    assert!(
        after.iter().any(|n| n == "web-dev-r00"),
        "lastBuild must name a stored Build"
    );
    assert_eq!(
        after.iter().filter(|n| n.starts_with("web-dev-")).count(),
        1,
        "no rebuild: exactly one dev child"
    );

    // Converged now: the next pass protects nothing, the plain newest-N plan
    // reclaims the old dev child, and the converged short-circuit mints
    // nothing.
    let sp = pass(&client, &sp).await;
    let settled = build_names(&client).await;
    assert_eq!(settled.len(), N, "{settled:?}");
    assert!(!settled.iter().any(|n| n == "web-dev-r00"));
    assert_eq!(sp["status"]["observedTag"], json!("dev"));
    assert_eq!(sp["status"]["phase"], json!("Promoted"));
    pass(&client, &sp).await;
    assert_eq!(build_names(&client).await, settled, "stable");
}

/// `dev` (Failed) -> `prod` -> back to `dev`: the sweep must spare the
/// Failed dev child for as long as the spec stays on `dev` -- the hold never
/// advances `observedTag`, so a reclaimed child would be re-minted on the
/// very next pass (the rebuild loop R1 closes). Moving the spec on
/// releases the protection.
#[tokio::test]
async fn failed_flip_back_holds_without_rebuilding_while_the_tag_stays() {
    let client = client();
    // dev fails: reported once, observedTag never advances.
    let sp = pipeline(&client, "dev").await;
    seed(&client, &sp, "web-dev-r00", "dev", "Failed").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["phase"], json!("Failed"));
    assert_eq!(sp["status"]["lastBuild"]["name"], json!("web-dev-r00"));
    assert!(sp["status"]["observedTag"].is_null());

    // dev -> prod promotes; backlog; flip back to dev.
    let sp = set_tag(&client, &sp, "prod").await;
    seed(&client, &sp, "web-prod-r00", "prod", "Succeeded").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["observedTag"], json!("prod"));
    seed_backlog(&client, &sp).await;
    let sp = set_tag(&client, &sp, "dev").await;

    // Pass 1: the sweep spares the Failed dev child and the hold reports it
    // (lastBuild names a stored Build); observedTag is NOT advanced.
    let mut sp = pass(&client, &sp).await;
    let after = build_names(&client).await;
    assert_flip_back_sweep(&after);
    assert_eq!(sp["status"]["phase"], json!("Failed"));
    assert_eq!(sp["status"]["lastBuild"]["name"], json!("web-dev-r00"));
    assert_eq!(sp["status"]["observedTag"], json!("prod"));

    // Passes 2..3: still not converged, so the child stays protected and
    // the hold keeps reporting it -- no new Build for dev, no status churn.
    for _ in 0..2 {
        let next = pass(&client, &sp).await;
        assert_eq!(build_names(&client).await, after, "no rebuild, no reclaim");
        assert_eq!(next["status"], sp["status"], "hold: no status churn");
        assert_eq!(
            next["metadata"]["resourceVersion"], sp["metadata"]["resourceVersion"],
            "a held pipeline must not be rewritten"
        );
        sp = next;
    }

    // Moving the spec on releases the protection: prod is already the
    // observed tag, so the pass is converged, protects nothing, and the
    // plain newest-N plan reclaims the old Failed dev child.
    let sp = set_tag(&client, &sp, "prod").await;
    pass(&client, &sp).await;
    let settled = build_names(&client).await;
    assert_eq!(settled.len(), N, "{settled:?}");
    assert!(!settled.iter().any(|n| n == "web-dev-r00"));
}
