//! The sweep's fresh-GET guards against a change BETWEEN the LIST and the
//! reclaim (T8.3 retention, Q56): a candidate that was reactivated, rebuilt
//! under the same name (another uid) or rewritten onto the pipeline's
//! current tag after the plan was computed is KEPT, while the rest of the
//! plan still lands in the same pass. The interleave is the deterministic
//! `pipeline::test_support` client (a concurrent rewrite at the reclaim's
//! fresh GET); storage is the real `EmbeddedStorage`.

use serde_json::{json, Value};
use storage::Key;

use crate::controllers::pipeline::{reconcile, BUILD_HISTORY_RETENTION};

use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};
use crate::object::resource_version;

use super::{build_names, cfg, client, create, owned_build};

/// Terminal Builds kept per owner once the history is bounded.
const N: usize = BUILD_HISTORY_RETENTION;

fn sp_key() -> Key {
    Key::new("init-pro.io", "servicepipelines", "default", "web")
}

fn build_key(name: &str) -> Key {
    Key::new("init-pro.io", "builds", "default", name)
}

/// A pipeline on `tag` (promoted when `observed`) owning `count` terminal
/// `child_tag` children `web-00..`, created in order (the storage stamps
/// their revisions in creation order, so `web-00` is the oldest).
async fn pipeline_with_history(
    client: &TestClient,
    tag: &str,
    observed: bool,
    child_tag: &str,
    count: usize,
) -> Value {
    let mut sp = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "ServicePipeline",
        "metadata": {"name": "web", "namespace": "default"},
        "spec": {
            "image": {"repository": "team/web", "tag": tag},
            "source": {"context": "/src/web"},
        },
    });
    if observed {
        sp["status"] = json!({"observedTag": tag, "phase": "Promoted"});
    }
    let sp = client.create(&sp_key(), sp).await.unwrap();
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    let mut children = Vec::new();
    for i in 0..count {
        let mut child = owned_build(&format!("web-{i:02}"), "Succeeded", "web", uid, true);
        child["spec"]["image"]["tag"] = json!(child_tag);
        children.push(child);
    }
    for child in children {
        create(client, child).await;
    }
    sp
}

async fn stored(client: &TestClient, name: &str) -> Value {
    client
        .get(&build_key(name))
        .await
        .unwrap()
        .unwrap_or(Value::Null)
}

/// The oldest candidate is reactivated (terminal -> `Pending`, the Build
/// worker's again) by the time the sweep's fresh GET reads it: it is kept,
/// the next candidate still goes, and the pass reports success.
#[tokio::test]
async fn a_candidate_reactivated_after_the_list_is_kept() {
    let client = client();
    let sp = pipeline_with_history(&client, "v1", true, "v1", N + 2).await;
    let racing = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: build_key("web-00"),
            hit: 1,
            hook: Hook::Rewrite(json!({"status": {"phase": "Pending"}})),
        }),
    );
    let racing_client: TestClient = racing.clone();

    reconcile(&racing_client, &sp, &cfg()).await.unwrap();
    let kept = stored(&client, "web-00").await;
    assert_eq!(
        kept["status"]["phase"],
        json!("Pending"),
        "an active child is never reclaimed"
    );
    assert!(
        stored(&client, "web-01").await.is_null(),
        "the rest of the plan still lands"
    );
    let after = build_names(&client).await;
    assert_eq!(
        after.len(),
        N + 1,
        "{after:?}: N terminal + the reactivated child"
    );
}

/// The oldest candidate was deleted and re-created under the same name
/// (another uid) after the LIST: the successor is somebody else's Build and
/// is kept; the plan's next candidate still goes.
#[tokio::test]
async fn a_candidate_recreated_under_the_same_name_after_the_list_is_kept() {
    let client = client();
    let sp = pipeline_with_history(&client, "v1", true, "v1", N + 2).await;
    let racing = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: build_key("web-00"),
            hit: 1,
            hook: Hook::Rewrite(json!({"metadata": {"uid": "recreated-uid"}})),
        }),
    );
    let racing_client: TestClient = racing.clone();

    reconcile(&racing_client, &sp, &cfg()).await.unwrap();
    let kept = stored(&client, "web-00").await;
    assert_eq!(
        kept["metadata"]["uid"],
        json!("recreated-uid"),
        "a same-name recreation is never deleted"
    );
    assert!(stored(&client, "web-01").await.is_null());
    assert_eq!(build_names(&client).await.len(), N + 1);
}

/// The oldest candidate's tag was rewritten onto the pipeline's CURRENT tag
/// after the LIST: it may have become the live reference, so it is kept even
/// though the planner judged it reclaimable; the promote of the current tag
/// proceeds undisturbed.
#[tokio::test]
async fn a_candidate_rewritten_onto_the_current_tag_after_the_list_is_kept() {
    let client = client();
    let sp = pipeline_with_history(&client, "v2", false, "v1", N + 2).await;
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    create(
        &client,
        owned_build("web-v2-r00", "Succeeded", "web", uid, true),
    )
    .await;
    let mut current = client.get(&build_key("web-v2-r00")).await.unwrap().unwrap();
    current["spec"]["image"]["tag"] = json!("v2");
    let rv = resource_version(&current);
    client
        .update(&build_key("web-v2-r00"), current, rv)
        .await
        .unwrap();
    let racing = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: build_key("web-00"),
            hit: 1,
            hook: Hook::Rewrite(json!({"spec": {"image": {"tag": "v2"}}})),
        }),
    );
    let racing_client: TestClient = racing.clone();

    reconcile(&racing_client, &sp, &cfg()).await.unwrap();
    let kept = stored(&client, "web-00").await;
    assert_eq!(
        kept["spec"]["image"]["tag"],
        json!("v2"),
        "a child rewritten onto the current tag is kept (fail closed)"
    );
    for gone in ["web-01", "web-02"] {
        assert!(stored(&client, gone).await.is_null(), "{gone} reclaimed");
    }
    let promoted = client.get(&sp_key()).await.unwrap().unwrap();
    assert_eq!(
        promoted["status"]["observedTag"],
        json!("v2"),
        "the promote ran"
    );
    assert_eq!(build_names(&client).await.len(), N + 1);
}
