//! Invalid-child residual (T8.3): a NON-converged pipeline holding a `Build`
//! in a phase outside the Build phase machine.
//!
//! `build::reconcile` deliberately ignores such an object, so it can never
//! finish; mirroring it as `Building` used to hold the pipeline in-flight
//! forever. The pipeline now fails closed with ONE terminal, stable
//! `Failed` / `InvalidBuildPhase` report: no promotion, no mint, no child
//! rewrite, and the invalid child is never terminal retention history. The
//! state holds until the operator removes/fixes the child.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; no docker, no registry.

use std::sync::Arc;

use serde_json::{json, Value};
use storage::Key;

use crate::client::Client;
use crate::controllers::pipeline::plan::{invalid_child, invalid_phase, is_terminal};
use crate::controllers::pipeline::{reconcile, BUILD_HISTORY_RETENTION};
use crate::object::resource_version;

use super::super::retention_plan;
use super::{build, build_names, cfg, client, owned_build};

fn sp_key() -> Key {
    Key::new("init-pro.io", "servicepipelines", "default", "web")
}

fn build_key(name: &str) -> Key {
    Key::new("init-pro.io", "builds", "default", name)
}

async fn create_pipeline(client: &Arc<dyn Client>, tag: &str) -> Value {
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

async fn seed(client: &Arc<dyn Client>, sp: &Value, name: &str, tag: &str, phase: &str) -> Value {
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    let mut b = owned_build(name, phase, "web", uid, true);
    b["spec"]["image"]["tag"] = json!(tag);
    client.create(&build_key(name), b).await.unwrap()
}

async fn stored(client: &Arc<dyn Client>) -> Value {
    client.get(&sp_key()).await.unwrap().unwrap()
}

/// The pipeline's current-tag child is in an unknown phase: the pipeline
/// reports a terminal `Failed`/`InvalidBuildPhase`, the child is left exactly
/// as it was, no second child is minted, and the status is stable on resync.
#[tokio::test]
async fn unknown_phase_child_fails_closed_without_minting_or_rewriting() {
    let client = client();
    let sp = create_pipeline(&client, "v1").await;
    seed(&client, &sp, "web-v1-oops", "v1", "Holding").await;

    reconcile(&client, &sp, &cfg()).await.unwrap();
    let held = stored(&client).await;
    assert_eq!(held["status"]["phase"], json!("Failed"));
    assert_eq!(
        held["status"]["conditions"][0]["reason"],
        json!("InvalidBuildPhase")
    );
    let message = held["status"]["conditions"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("web-v1-oops") && message.contains("Holding"),
        "message must name the child and its phase: {message}"
    );
    assert_eq!(
        held["status"]["lastBuild"]["name"],
        json!("web-v1-oops"),
        "lastBuild names the offending child"
    );
    assert!(held["status"]["observedTag"].is_null(), "never converges");

    let builds = build_names(&client).await;
    assert_eq!(
        builds,
        vec!["web-v1-oops"],
        "no mint through the invalid child"
    );
    let child = client
        .get(&build_key("web-v1-oops"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        child["status"]["phase"],
        json!("Holding"),
        "the child itself is never rewritten"
    );

    // Stable: repeated resyncs do not rewrite the status (no hot loop).
    let revision = resource_version(&held);
    for _ in 0..3 {
        reconcile(&client, &held, &cfg()).await.unwrap();
        let next = stored(&client).await;
        assert_eq!(
            resource_version(&next),
            revision,
            "an invalid-child hold must not be rewritten on resync"
        );
        assert_eq!(build_names(&client).await, builds, "still no mint");
    }
}

/// Reporting idempotency (regression): the operator fixes the SAME child
/// from an unknown phase to a valid `Failed`. `hold_invalid_child` left
/// behind `phase=Failed` + `lastBuild=<child>`, which is exactly what the
/// old `hold_failure` "already reported" guard compared, so the pipeline
/// kept the stale `InvalidBuildPhase` text forever. The guard now also
/// requires the `Ready=False` / `BuildFailed` condition: the pass that finds
/// the child validly `Failed` rewrites to `BuildFailed` once, and genuine
/// repeats of that report stay idempotent (no rebuild, no status churn).
#[tokio::test]
async fn invalid_phase_hold_then_valid_failed_same_child_is_rereported_as_build_failed() {
    let client = client();
    let sp = create_pipeline(&client, "v1").await;
    let child = seed(&client, &sp, "web-v1-oops", "v1", "Holding").await;

    // 1. Unknown phase: the invalid-child hold.
    reconcile(&client, &sp, &cfg()).await.unwrap();
    let held = stored(&client).await;
    assert_eq!(held["status"]["phase"], json!("Failed"));
    assert_eq!(
        held["status"]["conditions"][0]["reason"],
        json!("InvalidBuildPhase")
    );
    assert_eq!(held["status"]["lastBuild"]["name"], json!("web-v1-oops"));

    // 2. Operator fixes the SAME child to a valid terminal Failed (same
    //    name, hence the same lastBuild the hold left behind).
    let mut fixed = child.clone();
    fixed["status"]["phase"] = json!("Failed");
    client
        .update(&build_key("web-v1-oops"), fixed, resource_version(&child))
        .await
        .unwrap();

    reconcile(&client, &held, &cfg()).await.unwrap();
    let reported = stored(&client).await;
    assert_eq!(reported["status"]["phase"], json!("Failed"));
    assert_eq!(
        reported["status"]["lastBuild"]["name"],
        json!("web-v1-oops"),
        "still the same child"
    );
    let cond = &reported["status"]["conditions"][0];
    assert_eq!(cond["type"], json!("Ready"));
    assert_eq!(cond["status"], json!("False"));
    assert_eq!(
        cond["reason"],
        json!("BuildFailed"),
        "the stale InvalidBuildPhase text must be replaced"
    );
    let message = cond["message"].as_str().unwrap();
    assert!(
        message.contains("web-v1-oops") && message.contains("v1"),
        "message must name the failed build and tag: {message}"
    );
    assert!(
        !message.contains("unknown phase"),
        "no invalid-phase wording may survive: {message}"
    );
    assert!(
        reported["status"]["observedTag"].is_null(),
        "still not converged"
    );
    assert_eq!(
        build_names(&client).await,
        vec!["web-v1-oops"],
        "a valid Failed child is held, never rebuilt"
    );

    // 3. Genuine repeat: same child + Failed + BuildFailed writes nothing.
    let revision = resource_version(&reported);
    for _ in 0..3 {
        reconcile(&client, &reported, &cfg()).await.unwrap();
        let next = stored(&client).await;
        assert_eq!(
            resource_version(&next),
            revision,
            "a genuine BuildFailed repeat must not be rewritten on resync"
        );
        assert_eq!(
            next["status"]["conditions"][0]["reason"],
            json!("BuildFailed")
        );
    }
    assert_eq!(build_names(&client).await.len(), 1, "still no mint");

    // 4. And back: the same child turning invalid again re-enters the
    //    invalid-child hold (the two reports never mask each other).
    let current = client
        .get(&build_key("web-v1-oops"))
        .await
        .unwrap()
        .unwrap();
    let mut broken = current.clone();
    broken["status"]["phase"] = json!("Holding");
    client
        .update(
            &build_key("web-v1-oops"),
            broken,
            resource_version(&current),
        )
        .await
        .unwrap();
    reconcile(&client, &reported, &cfg()).await.unwrap();
    let reheld = stored(&client).await;
    assert_eq!(
        reheld["status"]["conditions"][0]["reason"],
        json!("InvalidBuildPhase")
    );
    assert_eq!(build_names(&client).await.len(), 1, "still no mint");
}

/// A stray invalid child of ANOTHER tag also fails the pipeline closed: the
/// valid Succeeded child of the current tag is NOT promoted while the invalid
/// one exists. Removing it lets the very next pass promote normally.
#[tokio::test]
async fn an_invalid_child_of_another_tag_blocks_promotion_until_removed() {
    let client = client();
    let sp = create_pipeline(&client, "v1").await;
    seed(&client, &sp, "web-v1-ok", "v1", "Succeeded").await;
    seed(&client, &sp, "web-v2-oops", "v2", "Holding").await;

    reconcile(&client, &sp, &cfg()).await.unwrap();
    let held = stored(&client).await;
    assert_eq!(held["status"]["phase"], json!("Failed"));
    assert_eq!(
        held["status"]["conditions"][0]["reason"],
        json!("InvalidBuildPhase")
    );
    assert!(held["status"]["observedTag"].is_null(), "no promotion");
    assert_eq!(build_names(&client).await.len(), 2, "no mint");

    // Operator removes the invalid child: the next pass promotes v1.
    client.delete(&build_key("web-v2-oops")).await.unwrap();
    reconcile(&client, &held, &cfg()).await.unwrap();
    let promoted = stored(&client).await;
    assert_eq!(promoted["status"]["phase"], json!("Promoted"));
    assert_eq!(promoted["status"]["observedTag"], json!("v1"));
    assert_eq!(build_names(&client).await, vec!["web-v1-ok"]);
}

/// Valid in-flight phases keep the existing mirror behavior: an empty phase
/// (fresh child) and `Pending` map to `Building`, `Publishing` to
/// `Publishing`; none of them trips the invalid-child path.
#[tokio::test]
async fn valid_in_flight_phases_still_mirror() {
    let client = client();
    let sp = create_pipeline(&client, "v1").await;
    let child = seed(&client, &sp, "web-v1-p", "v1", "Pending").await;

    reconcile(&client, &sp, &cfg()).await.unwrap();
    let mirrored = stored(&client).await;
    assert_eq!(mirrored["status"]["phase"], json!("Building"));
    assert!(mirrored["status"]["conditions"].is_null(), "not a failure");

    let mut next = child.clone();
    next["status"]["phase"] = json!("Publishing");
    client
        .update(&build_key("web-v1-p"), next, resource_version(&child))
        .await
        .unwrap();
    reconcile(&client, &mirrored, &cfg()).await.unwrap();
    assert_eq!(
        stored(&client).await["status"]["phase"],
        json!("Publishing")
    );
    assert_eq!(build_names(&client).await.len(), 1, "no duplicate build");
}

/// Pure classification: every phase the Build worker drives is valid; an
/// unknown phase is invalid, never terminal, and never a retention candidate.
#[test]
fn invalid_phase_classification_and_retention_safety() {
    for phase in [
        "",
        "Pending",
        "Building",
        "Publishing",
        "Succeeded",
        "Failed",
    ] {
        assert_eq!(invalid_phase(&build("b", phase)), None, "phase {phase:?}");
    }
    let bad = build("b", "Holding");
    assert_eq!(invalid_phase(&bad), Some("Holding"));
    assert!(
        !is_terminal(&bad),
        "an invalid child must never count as terminal history"
    );

    let only_bad = vec![&bad];
    assert!(
        retention_plan(&only_bad, 0, None).is_empty(),
        "an invalid child is never a deletion candidate"
    );

    let builds = [build("old", "Holding"), build("new", "Succeeded")];
    let refs: Vec<&Value> = builds.iter().collect();
    assert_eq!(
        invalid_child(&refs).map(|b| b["metadata"]["name"].as_str().unwrap()),
        Some("old"),
        "the newest invalid child is selected deterministically"
    );
    assert_eq!(BUILD_HISTORY_RETENTION, 10, "newest-N bound is unchanged");
}
