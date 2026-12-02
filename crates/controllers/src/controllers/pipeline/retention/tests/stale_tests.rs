//! R1 follow-up (T8.3 retention): the deletion gate against a STALE cached
//! `ServicePipeline` whose tag flipped back.
//!
//! `runner_worker` hands [`reconcile`] the informer's cached object while the
//! children are listed FRESH, so a committed tag flip can make the cached
//! snapshot name -- as reclaimable -- the very Build the fresh pipeline still
//! needs. A non-empty retention plan re-GETs the pipeline and refuses to
//! delete unless identity (uid), delete marker, spec and status are
//! unchanged; the common converged/no-delete path pays no GET at all.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; no docker, no registry.
//! The identity / deletion-basis / GET-budget cases live in
//! [`super::stale_basis_tests`].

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
/// already promoted, i.e. a history the sweep has NOT drained yet.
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

async fn dev_children(client: &Arc<dyn Client>) -> usize {
    build_names(client)
        .await
        .iter()
        .filter(|n| n.starts_with("web-dev-"))
        .count()
}

/// `dev` (Succeeded) -> `prod` -> back to `dev`: the informer cache still
/// holds the CONVERGED `prod` snapshot while the stored object has already
/// flipped back to `dev`. The stale snapshot would protect nothing and name
/// the oldest three children; the fresh GET must veto the whole plan, and the
/// next pass with the fresh object must promote the surviving `dev` child.
#[tokio::test]
async fn stale_cached_converged_sp_spares_the_flipped_back_succeeded_build() {
    let client = client();
    let sp = create_pipeline(&client, "dev").await;
    seed(&client, &sp, "web-dev-r00", "dev", "Succeeded").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["observedTag"], json!("dev"));

    let sp = set_tag(&client, &sp, "prod").await;
    seed(&client, &sp, "web-prod-r00", "prod", "Succeeded").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["observedTag"], json!("prod"));

    seed_backlog(&client, &sp).await;
    // The cached snapshot stays on the converged `prod` state...
    let cached = sp.clone();
    // ...while the operator has already committed the flip back to `dev`.
    let fresh = set_tag(&client, &sp, "dev").await;

    // The stale plan names `dev-r00` + the two oldest `prod` children; the
    // fresh GET (tag changed) vetoes every deletion and mints nothing.
    reconcile(&client, &cached, &cfg()).await.unwrap();
    let after = build_names(&client).await;
    assert_eq!(
        after.len(),
        N + 3,
        "nothing reclaimed on a stale snapshot: {after:?}"
    );
    assert!(after.iter().any(|n| n == "web-dev-r00"));
    assert_eq!(dev_children(&client).await, 1, "no rebuild / no extra mint");

    // The fresh object protects `dev-r00` (one extra over N), promotes it,
    // and only then does the plain newest-N plan reclaim the old `prod`s.
    let sp = pass(&client, &fresh).await;
    let after = build_names(&client).await;
    assert_eq!(after.len(), N + 1, "{after:?}");
    assert!(after.iter().any(|n| n == "web-dev-r00"));
    for gone in ["web-prod-r00", "web-prod-r01"] {
        assert!(!after.iter().any(|n| n == gone), "{gone} must be reclaimed");
    }
    assert_eq!(sp["status"]["observedTag"], json!("dev"));
    assert_eq!(sp["status"]["phase"], json!("Promoted"));
    assert_eq!(dev_children(&client).await, 1, "promoted, not re-minted");
}

/// `dev` (Failed) -> `prod` -> back to `dev`: same veto, and after the fresh
/// pass the Failed `dev` child is still held (never re-minted) while the two
/// oldest `prod` children go.
#[tokio::test]
async fn stale_cached_converged_sp_spares_the_flipped_back_failed_build() {
    let client = client();
    let sp = create_pipeline(&client, "dev").await;
    seed(&client, &sp, "web-dev-r00", "dev", "Failed").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["phase"], json!("Failed"));
    assert!(sp["status"]["observedTag"].is_null());

    let sp = set_tag(&client, &sp, "prod").await;
    seed(&client, &sp, "web-prod-r00", "prod", "Succeeded").await;
    let sp = pass(&client, &sp).await;
    assert_eq!(sp["status"]["observedTag"], json!("prod"));

    seed_backlog(&client, &sp).await;
    let cached = sp.clone();
    let fresh = set_tag(&client, &sp, "dev").await;

    reconcile(&client, &cached, &cfg()).await.unwrap();
    let after = build_names(&client).await;
    assert_eq!(
        after.len(),
        N + 3,
        "nothing reclaimed on a stale snapshot: {after:?}"
    );
    assert_eq!(
        dev_children(&client).await,
        1,
        "no rebuild of the Failed tag"
    );

    let sp = pass(&client, &fresh).await;
    let after = build_names(&client).await;
    assert_eq!(after.len(), N + 1, "{after:?}");
    assert!(after.iter().any(|n| n == "web-dev-r00"));
    assert_eq!(sp["status"]["phase"], json!("Failed"));
    assert_eq!(sp["status"]["lastBuild"]["name"], json!("web-dev-r00"));
    assert_eq!(
        sp["status"]["observedTag"],
        json!("prod"),
        "hold never advances the tag"
    );
}
