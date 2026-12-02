//! The deletion gate against a STALE cached `ServicePipeline`: identity and
//! deletion-basis vetoes plus the exact GET budget (T8.3 retention, Q56).
//!
//! The fresh GET that precedes a reclaim compares the pipeline's identity
//! (uid), delete marker, spec and status against the cached snapshot; every
//! one of those fields must be able to veto the whole plan on its own. The
//! same GET is the only extra read a sweep pays: the no-delete steady state
//! pays none, a sweep pays exactly one pipeline GET (the linearization
//! point) plus one fresh GET per reclaimed candidate (the blind-delete
//! guard). The tag flip-back cases live in [`super::stale_tests`].
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; no docker, no registry.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::controllers::pipeline::{reconcile, BUILD_HISTORY_RETENTION};
use crate::error::ControllerError;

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

async fn converged_pipeline(client: &Arc<dyn Client>) -> Value {
    client
        .create(
            &sp_key(),
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "ServicePipeline",
                "metadata": {"name": "web", "namespace": "default"},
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

/// The stored pipeline object (what the operator / a pass left behind).
async fn stored(client: &Arc<dyn Client>) -> Value {
    client.get(&sp_key()).await.unwrap().unwrap()
}

/// The cached snapshot belongs to a PREVIOUS object incarnation: the name is
/// the same but the uid changed (delete + recreate). The plan computed from
/// the old uid's children must not run against the new object.
#[tokio::test]
async fn a_recreated_pipeline_uid_vetoes_the_cached_deletion_plan() {
    let client = client();
    let sp = create_pipeline(&client, "v1").await;
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    for i in 0..N + 2 {
        let phase = if i % 2 == 0 { "Succeeded" } else { "Failed" };
        create(
            &client,
            owned_build(&format!("web-{i:02}"), phase, "web", uid, true),
        )
        .await;
    }
    let cached = sp.clone();

    // Same name / spec / status, but a NEW object identity.
    client.delete(&sp_key()).await.unwrap();
    let mut reborn = cached.clone();
    reborn["metadata"].as_object_mut().unwrap().remove("uid");
    reborn["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("resourceVersion");
    client.create(&sp_key(), reborn).await.unwrap();
    let fresh = stored(&client).await;
    assert_ne!(fresh["metadata"]["uid"], cached["metadata"]["uid"]);

    reconcile(&client, &cached, &cfg()).await.unwrap();
    assert_eq!(
        build_names(&client).await.len(),
        N + 2,
        "no deletion on a changed uid"
    );
}

/// Pause, delete-marker, abort and source edits are all part of the
/// deletion-basis comparison: none may be ignored because the CACHED object
/// passed (or never reached) its early checks. Each case starts from a clean
/// stored object so exactly one field differs.
#[tokio::test]
async fn stale_cached_sp_vetoes_deletes_across_pause_delete_abort_and_source_edits() {
    let client = client();
    let sp = create_pipeline(&client, "v1").await;
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    for i in 0..N + 2 {
        create(
            &client,
            owned_build(&format!("web-{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    let cached = sp.clone();

    // paused: true
    let mut edited = cached.clone();
    edited["spec"]["paused"] = json!(true);
    client.update(&sp_key(), edited, None).await.unwrap();
    reconcile(&client, &cached, &cfg()).await.unwrap();
    assert_eq!(build_names(&client).await.len(), N + 2, "paused edit");

    // deletionTimestamp set (paused removed again)
    let mut edited = cached.clone();
    edited["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
    client.update(&sp_key(), edited, None).await.unwrap();
    reconcile(&client, &cached, &cfg()).await.unwrap();
    assert_eq!(
        build_names(&client).await.len(),
        N + 2,
        "delete-marker edit"
    );

    // release.abort requested
    let mut edited = cached.clone();
    edited["spec"]["release"] = json!({"abort": true});
    client.update(&sp_key(), edited, None).await.unwrap();
    reconcile(&client, &cached, &cfg()).await.unwrap();
    assert_eq!(build_names(&client).await.len(), N + 2, "abort edit");

    // source removed
    let mut edited = cached.clone();
    edited["spec"]["source"] = json!({});
    client.update(&sp_key(), edited, None).await.unwrap();
    reconcile(&client, &cached, &cfg()).await.unwrap();
    assert_eq!(build_names(&client).await.len(), N + 2, "source edit");
}

/// A client counting GETs (all of them, and the pipeline's own), to pin
/// the "no extra GET on the common no-delete path" contract and the exact
/// GET budget of a sweep: ONE pipeline GET (the linearization point) plus
/// ONE fresh GET per reclaimed candidate (the blind-delete guard).
struct CountingClient {
    inner: Arc<dyn Client>,
    gets: AtomicUsize,
    pipeline_gets: AtomicUsize,
}

#[async_trait]
impl Client for CountingClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.inner.list(prefix).await
    }
    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        if key.as_path() == sp_key().as_path() {
            self.pipeline_gets.fetch_add(1, Ordering::SeqCst);
        }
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

/// Converged + nothing to reclaim => zero GETs. Converged + a backlog =>
/// exactly ONE pipeline GET (the linearization point) plus one fresh GET
/// per reclaimed candidate (12 terminal - N = 2), then zero again once the
/// history is bounded.
#[tokio::test]
async fn the_no_delete_steady_state_pays_no_get_and_a_sweep_pays_exactly_one() {
    let inner = client();
    let sp = converged_pipeline(&inner).await;
    let uid = sp["metadata"]["uid"].as_str().unwrap();
    for i in 0..N - 1 {
        create(
            &inner,
            owned_build(&format!("web-{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    let counter = Arc::new(CountingClient {
        inner: inner.clone(),
        gets: AtomicUsize::new(0),
        pipeline_gets: AtomicUsize::new(0),
    });
    let client: Arc<dyn Client> = counter.clone();

    reconcile(&client, &sp, &cfg()).await.unwrap();
    assert_eq!(counter.gets.load(Ordering::SeqCst), 0, "no plan -> no GET");

    for i in N - 1..N + 2 {
        create(
            &inner,
            owned_build(&format!("web-{i:02}"), "Succeeded", "web", uid, true),
        )
        .await;
    }
    reconcile(&client, &sp, &cfg()).await.unwrap();
    assert_eq!(
        counter.pipeline_gets.load(Ordering::SeqCst),
        1,
        "one pipeline GET per sweep (the linearization point)"
    );
    let reclaimed = 2; // 12 terminal children - N
    assert_eq!(
        counter.gets.load(Ordering::SeqCst),
        1 + reclaimed,
        "plus exactly one fresh GET per reclaimed candidate"
    );
    assert_eq!(build_names(&client).await.len(), N);

    reconcile(&client, &sp, &cfg()).await.unwrap();
    assert_eq!(
        counter.gets.load(Ordering::SeqCst),
        1 + reclaimed,
        "bounded again -> no GET"
    );
}
