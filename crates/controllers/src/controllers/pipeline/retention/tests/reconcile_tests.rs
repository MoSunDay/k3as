//! Reconcile-level cases for the bounded terminal-Build history (T8.3,
//! Q56), over the real `EmbeddedStorage`: owner isolation, idempotency,
//! retryable delete failures and the per-pass deletion cap.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::controllers::pipeline::{reconcile, BUILD_HISTORY_RETENTION};
use crate::error::ControllerError;

use super::super::{sweep, SweepContext, MAX_DELETIONS_PER_PASS};
use super::{build, build_names, cfg, client, create, owned_build, refs};

// ===================== reconcile-level (real storage) =====================

/// A converged pipeline: `status.observedTag == spec.image.tag`, so a
/// reconcile reaches the retention sweep and then stops without building.
async fn converged_pipeline(client: &Arc<dyn Client>, name: &str) -> Value {
    let key = Key::new("init-pro.io", "servicepipelines", "default", name);
    client
        .create(
            &key,
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "ServicePipeline",
                "metadata": {"name": name, "namespace": "default"},
                "spec": {
                    "image": {"repository": "team/web", "tag": "v1"},
                    "source": {"context": "/src/web"},
                },
                "status": {"observedTag": "v1", "phase": "Promoted"},
            }),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn reconcile_retains_only_this_owners_newest_terminal_builds() {
    let client = client();
    let web = converged_pipeline(&client, "web").await;
    let other = converged_pipeline(&client, "other").await;
    let web_uid = web["metadata"]["uid"].as_str().unwrap();
    let other_uid = other["metadata"]["uid"].as_str().unwrap();

    for i in 0..12 {
        let phase = if i % 2 == 0 { "Succeeded" } else { "Failed" };
        create(
            &client,
            owned_build(&format!("web-{i:02}"), phase, "web", web_uid, true),
        )
        .await;
    }
    // Another owner in the SAME namespace: isolated from web's history.
    for name in ["other-00", "other-01"] {
        create(
            &client,
            owned_build(name, "Succeeded", "other", other_uid, true),
        )
        .await;
    }
    // No owner, a non-controller ownerRef, a foreign controller kind and a
    // uid mismatch are all NOT this controller's children.
    create(&client, owned_build("loose-00", "Succeeded", "", "", false)).await;
    create(
        &client,
        owned_build("observer-00", "Succeeded", "web", web_uid, false),
    )
    .await;
    let mut foreign = build("foreign-00", "Succeeded");
    foreign["metadata"]["ownerReferences"] = json!([{
        "kind": "Deployment", "name": "web", "uid": web_uid, "controller": true,
    }]);
    create(&client, foreign).await;
    create(
        &client,
        owned_build("uid-mismatch-00", "Succeeded", "web", "not-the-uid", true),
    )
    .await;

    reconcile(&client, &web, &cfg()).await.unwrap();
    let after = build_names(&client).await;
    assert_eq!(
        after,
        vec![
            "foreign-00",
            "loose-00",
            "observer-00",
            "other-00",
            "other-01",
            "uid-mismatch-00",
            "web-02",
            "web-03",
            "web-04",
            "web-05",
            "web-06",
            "web-07",
            "web-08",
            "web-09",
            "web-10",
            "web-11",
        ]
    );

    // Idempotent: a second (and third) pass deletes nothing more.
    reconcile(&client, &web, &cfg()).await.unwrap();
    reconcile(&client, &web, &cfg()).await.unwrap();
    assert_eq!(build_names(&client).await, after);

    // The other owner reconciles too: its 2-build history is below N and
    // must stay untouched (owner isolation, not "GC everything").
    reconcile(&client, &other, &cfg()).await.unwrap();
    assert_eq!(build_names(&client).await, after);
}

/// Reconcile-level storm guard over the real storage: the NEWEST child
/// carries the lexically smallest name (tag `dev` created after ten tag
/// `prod` children). The storage stamps revisions in creation order, so the
/// sweep must reclaim the oldest `prod` child and keep the `dev` one; a
/// name order would delete the current tag's child every pass.
#[tokio::test]
async fn reconcile_keeps_the_newest_child_however_its_name_sorts() {
    let client = client();
    let web = converged_pipeline(&client, "web").await;
    let uid = web["metadata"]["uid"].as_str().unwrap();
    for i in 0..10 {
        create(
            &client,
            owned_build(&format!("web-prod-r{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    create(
        &client,
        owned_build("web-dev-r00", "Succeeded", "web", uid, true),
    )
    .await;

    reconcile(&client, &web, &cfg()).await.unwrap();
    let after = build_names(&client).await;
    assert_eq!(after.len(), BUILD_HISTORY_RETENTION);
    assert_eq!(after.first().map(String::as_str), Some("web-dev-r00"));
    assert_eq!(after.last().map(String::as_str), Some("web-prod-r09"));
    assert!(
        !after.iter().any(|n| n == "web-prod-r00"),
        "the OLDEST child (not the newest) must be reclaimed: {after:?}"
    );
    // Converged: the pipeline stays Promoted on its tag (no child minted,
    // nothing else reclaimed) across further passes.
    let sp = client
        .get(&Key::new(
            "init-pro.io",
            "servicepipelines",
            "default",
            "web",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sp["status"]["observedTag"], json!("v1"));
    assert_eq!(sp["status"]["phase"], json!("Promoted"));
    reconcile(&client, &web, &cfg()).await.unwrap();
    assert_eq!(build_names(&client).await, after);
}

/// DL11 regression: a converged pipeline (`observedTag == spec.image.tag`,
/// `phase: Promoted`) that still owns a NON-terminal child of ANOTHER tag
/// (unknown phase, left alone by the Build worker). Retention keeps the
/// active child, and the converged short-circuit must run BEFORE the
/// in-flight mirror -- otherwise every resync flips `Promoted` back to
/// `Building` (status + resourceVersion churn on a settled pipeline).
#[tokio::test]
async fn a_converged_pipeline_is_not_regressed_by_a_stray_active_child() {
    let client = client();
    let web = converged_pipeline(&client, "web").await;
    let sp_key = Key::new("init-pro.io", "servicepipelines", "default", "web");
    let uid = web["metadata"]["uid"].as_str().unwrap();
    for i in 0..BUILD_HISTORY_RETENTION {
        create(
            &client,
            owned_build(&format!("web-hist-{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    // A foreign-tag child in an unknown, non-terminal phase: never a
    // retention candidate and never touched by the Build worker.
    let mut stray = owned_build("web-hist-active", "Holding", "web", uid, true);
    stray["spec"]["image"]["tag"] = json!("v2");
    create(&client, stray).await;

    for _ in 0..3 {
        reconcile(&client, &web, &cfg()).await.unwrap();
    }
    let after = client.get(&sp_key).await.unwrap().unwrap();
    assert_eq!(after["status"], web["status"], "status churn");
    assert_eq!(
        after["metadata"]["resourceVersion"], web["metadata"]["resourceVersion"],
        "a converged pipeline must not be rewritten"
    );

    let builds = client
        .list(&KeyPrefix::new(
            "init-pro.io",
            "builds",
            Some("default".to_string()),
        ))
        .await
        .unwrap();
    let terminal = builds
        .iter()
        .filter(|b| {
            matches!(
                b["status"]["phase"].as_str(),
                Some("Succeeded") | Some("Failed")
            )
        })
        .count();
    assert_eq!(terminal, BUILD_HISTORY_RETENTION, "terminal history");
    assert_eq!(
        builds.len(),
        BUILD_HISTORY_RETENTION + 1,
        "active child kept"
    );
    assert!(
        builds.iter().any(|b| {
            b["metadata"]["name"] == "web-hist-active" && b["status"]["phase"] == "Holding"
        }),
        "the stray active child must survive verbatim"
    );
}

/// A client whose compare-and-delete can be blocked, to prove a failed
/// deletion is retried instead of silently dropping the rest of the history
/// (the sweep deletes through `delete_if_revision`, never blindly).
struct BlockedDelete {
    inner: Arc<dyn Client>,
    blocked: AtomicBool,
}

#[async_trait]
impl Client for BlockedDelete {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.inner.list(prefix).await
    }
    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError> {
        self.inner.get(key).await
    }
    async fn create(&self, key: &Key, value: Value) -> Result<Value, ControllerError> {
        self.inner.create(key, value).await
    }
    async fn update(
        &self,
        key: &Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Result<Value, ControllerError> {
        self.inner.update(key, value, if_revision).await
    }
    async fn delete(&self, key: &Key) -> Result<(), ControllerError> {
        self.inner.delete(key).await
    }
    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError> {
        if self.blocked.load(Ordering::SeqCst) {
            return Err(ControllerError::Internal(format!(
                "delete blocked for {}",
                key.as_path()
            )));
        }
        self.inner.delete_if_revision(key, rv).await
    }
    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<u64>,
    ) -> Result<storage::Watch, ControllerError> {
        self.inner.watch(prefix, start_revision).await
    }
}

#[tokio::test]
async fn a_failed_delete_is_returned_for_retry_and_the_next_pass_completes() {
    let inner = client();
    let web = converged_pipeline(&inner, "web").await;
    let uid = web["metadata"]["uid"].as_str().unwrap();
    for i in 0..12 {
        create(
            &inner,
            owned_build(&format!("web-{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    let blocked = Arc::new(BlockedDelete {
        inner: inner.clone(),
        blocked: AtomicBool::new(true),
    });
    let client: Arc<dyn Client> = blocked.clone();

    let err = reconcile(&client, &web, &cfg())
        .await
        .expect_err("a failed DELETE must surface to the worker's requeue path");
    assert!(!err.is_conflict(), "unexpected error class: {err}");
    assert_eq!(build_names(&client).await.len(), 12, "nothing was deleted");

    blocked.blocked.store(false, Ordering::SeqCst);
    reconcile(&client, &web, &cfg()).await.unwrap();
    let after = build_names(&client).await;
    assert_eq!(after.len(), BUILD_HISTORY_RETENTION);
    assert_eq!(after.first().map(String::as_str), Some("web-02"));
    assert_eq!(after.last().map(String::as_str), Some("web-11"));
}

#[tokio::test]
async fn a_huge_backlog_drains_over_bounded_passes() {
    let client = client();
    // Controller-owned children (the fresh-GET guard refuses anything else).
    let uid = "uid-web";
    for i in 0..80 {
        create(
            &client,
            owned_build(&format!("web-{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    // Each pass lists FRESH (as the reconcile does): the plan shrinks with
    // the history, and one pass deletes at most MAX_DELETIONS_PER_PASS.
    async fn drain(client: &Arc<dyn Client>, uid: &str) -> usize {
        let listed = client
            .list(&KeyPrefix::new(
                "init-pro.io",
                "builds",
                Some("default".to_string()),
            ))
            .await
            .unwrap();
        sweep(
            client,
            &refs(&listed),
            BUILD_HISTORY_RETENTION,
            None,
            &SweepContext {
                pipeline: "web",
                uid,
                current_tag: "v1",
            },
        )
        .await
        .unwrap();
        build_names(client).await.len()
    }
    assert_eq!(drain(&client, uid).await, 80 - MAX_DELETIONS_PER_PASS);
    assert_eq!(drain(&client, uid).await, BUILD_HISTORY_RETENTION);
    // Converged: the plan is empty and the pass is a no-op.
    assert_eq!(drain(&client, uid).await, BUILD_HISTORY_RETENTION);
}
