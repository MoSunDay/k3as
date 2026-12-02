//! GC per-owner-kind authority regressions (TODO **T8.3**, decision **Q56**;
//! the A2 guard of `gc::sweep`, extended per kind).
//!
//! The confirmed defect: with `--disable-pipeline` the controller manager
//! spawns no `ServicePipeline` informer, so `caches.servicepipelines` stays
//! EMPTY while still reporting `synced` (before the fail-closed-by-
//! construction fix a hand-built `ObjectStore` started synced; now a mounted
//! store starts UNSYNCED and a detached one stays unsynced for good).
//! `gc::sweep` read that as "no pipeline exists" and deleted the Build /
//! canary Deployment / canary Service children of live pipelines stored in
//! the datastore.
//!
//! The fix under test: a dependent is reaped only when the owner cache of
//! ITS kind is authoritative (`Caches::is_authoritative`). The pipeline
//! cache starts detached (no reflector => unsynced), so the kind is skipped
//! while every other owner kind still collects on the very same pass.
//! These tests are in-crate unit tests (no informers, no timing): they pin
//! the decision table of `sweep` itself. Hand-built caches that model
//! "the reflector LISTed" call `Caches::mark_all_synced`; a fresh cache set
//! is non-authoritative by construction. The live-manager version of the
//! regression lives in `tests/gc_pipeline_authority.rs`.

use std::sync::Arc;

use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StoredEntry, WatchEvent};

use super::gc::sweep;
use super::Caches;
use crate::client::{Client, StorageClient};

const NS: &str = "default";
const PIPELINE_UID: &str = "u-sp-web";

fn key(group: &str, resource: &str, name: &str) -> Key {
    Key::new(group, resource, NS, name)
}

/// A controller-owned dependent (`owner_kind`/`owner_name`).
fn owned(api_version: &str, kind: &str, name: &str, owner_kind: &str, owner_name: &str) -> Value {
    json!({
        "apiVersion": api_version,
        "kind": kind,
        "metadata": {
            "name": name,
            "namespace": NS,
            "ownerReferences": [{
                "kind": owner_kind, "name": owner_name, "uid": PIPELINE_UID,
                "controller": true,
            }],
        },
    })
}

fn build() -> Value {
    owned(
        "init-pro.io/v1",
        "Build",
        "web-v1",
        "ServicePipeline",
        "web",
    )
}

fn canary_deployment() -> Value {
    owned(
        "apps/v1",
        "Deployment",
        "web-canary",
        "ServicePipeline",
        "web",
    )
}

fn canary_service() -> Value {
    owned("v1", "Service", "web-canary", "ServicePipeline", "web")
}

/// A dangling dependent of ANOTHER owner kind: `Deployment` is a managed
/// owner kind with a mounted cache, so this one MUST be reaped by the same
/// pass that skips the pipeline children. Positive control for "the pass
/// really ran with authority".
fn control_orphan() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "ghost-child",
            "namespace": NS,
            "ownerReferences": [{
                "kind": "Deployment", "name": "ghost", "uid": "u-ghost", "controller": true,
            }],
        },
    })
}

/// Storage keys of the three pipeline children (T8.3 Build + T8.5 canary
/// Deployment/Service, Q58).
fn child_keys() -> [Key; 3] {
    [
        key("init-pro.io", "builds", "web-v1"),
        key("apps", "deployments", "web-canary"),
        key("", "services", "web-canary"),
    ]
}

fn control_key() -> Key {
    key("apps", "deployments", "ghost-child")
}

/// Seed a live `ServicePipeline web`, its three children and the
/// positive-control orphan.
async fn seed(client: &Arc<dyn Client>) {
    client
        .create(
            &key("init-pro.io", "servicepipelines", "web"),
            json!({"apiVersion": "init-pro.io/v1", "kind": "ServicePipeline",
                   "metadata": {"name": "web", "namespace": NS, "uid": PIPELINE_UID}}),
        )
        .await
        .unwrap();
    client.create(&child_keys()[0], build()).await.unwrap();
    client
        .create(&child_keys()[1], canary_deployment())
        .await
        .unwrap();
    client
        .create(&child_keys()[2], canary_service())
        .await
        .unwrap();
    client
        .create(&control_key(), control_orphan())
        .await
        .unwrap();
}

async fn alive(client: &Arc<dyn Client>, key: &Key) -> bool {
    client.get(key).await.unwrap().is_some()
}

async fn assert_children(client: &Arc<dyn Client>, present: bool, why: &str) {
    for key in child_keys() {
        assert_eq!(
            alive(client, &key).await,
            present,
            "{why}: {} must {}",
            key.as_path(),
            if present { "survive" } else { "be reaped" }
        );
    }
}

fn client() -> Arc<dyn Client> {
    Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())))
}

/// The reported defect, verbatim: plane OFF + children already in storage
/// (`--disable-pipeline` after a pipeline ran, or a restart into rdb) =>
/// nothing of the pipeline's is deleted, while the rest of the GC still runs.
#[tokio::test]
async fn disabled_pipeline_plane_keeps_existing_pipeline_children() {
    let client = client();
    seed(&client).await;
    // `Caches::new()` IS the disabled plane: no reflector, empty cache.
    // `mark_all_synced` models the other reflectors' completed LISTs.
    let caches = Arc::new(Caches::new());
    caches.mark_all_synced();
    assert!(
        !caches.is_authoritative("ServicePipeline"),
        "the defect precondition: no pipeline informer => no authority"
    );
    assert!(
        caches.is_synced(),
        "a disabled plane must not block the set-wide readiness gate"
    );

    sweep(&client, &caches).await.unwrap();

    assert_children(&client, true, "disabled plane").await;
    assert!(
        alive(&client, &key("init-pro.io", "servicepipelines", "web")).await,
        "the pipeline itself is never a dependent"
    );
    assert!(
        !alive(&client, &control_key()).await,
        "other owner kinds must still collect on the same pass"
    );
}

/// Non-authoritative pipeline view skips ONLY that owner kind: the plane can
/// be mounted (on) with its LIST still in flight -- a Deployment DELETE
/// cascade arriving in that window must neither touch the pipeline children
/// nor be blocked by them.
#[tokio::test]
async fn unsynced_pipeline_cache_skips_only_that_owner_kind() {
    let client = client();
    seed(&client).await;
    let caches = Arc::new(Caches::new());
    caches.mark_all_synced();
    // Plane ON, first LIST in flight: mounted, still unsynced.
    caches.servicepipelines.mount();
    caches.servicepipelines.mark_unsynced();
    assert!(!caches.is_synced(), "readiness honestly waits for the LIST");
    assert!(!caches.is_authoritative("ServicePipeline"));
    assert!(caches.is_authoritative("Deployment"));

    sweep(&client, &caches).await.unwrap();

    assert_children(&client, true, "LIST in flight").await;
    assert!(
        !alive(&client, &control_key()).await,
        "the pass ran: only the pipeline kind was skipped"
    );
}

/// Normal authoritative GC is untouched: once the pipeline cache has LISTed
/// an EMPTY owner universe, the pipeline is really gone and its children are
/// orphans that must be reaped (the Q58 canary-cascade path).
#[tokio::test]
async fn authoritative_pipeline_cache_still_reaps_orphans() {
    let client = client();
    seed(&client).await;
    // Drop the owner from storage (the canary.rs delete path) and LIST an
    // empty pipeline universe into the cache.
    client
        .delete(&key("init-pro.io", "servicepipelines", "web"))
        .await
        .unwrap();
    // A2: a fresh cache set is NON-authoritative by construction (every
    // mounted store starts unsynced), so model the reflectors' completed
    // LISTs for the other owner kinds, then mount + LIST the pipeline plane.
    let caches = Arc::new(Caches::new());
    caches.mark_all_synced();
    caches.servicepipelines.mount();
    caches.servicepipelines.mark_synced();
    assert!(caches.is_synced());
    assert!(caches.is_authoritative("ServicePipeline"));

    sweep(&client, &caches).await.unwrap();

    assert_children(&client, false, "authoritative empty owner universe").await;
    assert!(
        !alive(&client, &control_key()).await,
        "the other authoritative owner kinds collect on the same pass"
    );
}

/// The live-owner half of the same contract: an authoritative cache that
/// HOLDS the pipeline keeps its children (A4: same name AND same uid).
#[tokio::test]
async fn authoritative_cache_with_a_live_pipeline_keeps_children() {
    let client = client();
    seed(&client).await;
    let caches = Arc::new(Caches::new());
    caches.mark_all_synced();
    caches.servicepipelines.mount();
    caches.servicepipelines.mark_synced();
    caches
        .servicepipelines
        .apply_event(&WatchEvent::Put(Arc::new(StoredEntry {
            key: format!("/registry/init-pro.io/servicepipelines/{NS}/web"),
            value: json!({"apiVersion": "init-pro.io/v1", "kind": "ServicePipeline",
                      "metadata": {"name": "web", "namespace": NS, "uid": PIPELINE_UID}}),
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        })));

    sweep(&client, &caches).await.unwrap();

    assert_children(&client, true, "live cached pipeline").await;
    assert!(
        !alive(&client, &control_key()).await,
        "the dangling non-pipeline dependent is still reaped"
    );
}

/// Fail-closed by construction: a fresh cache set (no `mark_synced`) has no
/// authority over ANY owner kind, so nothing can be reaped before the first
/// LIST lands. This is the default-store half of the A2 contract: an empty
/// cache must never read as "every owner is gone".
#[tokio::test]
async fn fresh_cache_set_is_fail_closed() {
    let client = client();
    seed(&client).await;
    let caches = Arc::new(Caches::new());
    assert!(!caches.is_synced(), "a fresh set has not LISTed yet");
    assert!(!caches.is_authoritative("Deployment"));

    sweep(&client, &caches).await.unwrap();

    assert_children(&client, true, "fresh cache set").await;
    assert!(
        alive(&client, &control_key()).await,
        "no authority => the positive control survives too"
    );
}

/// Fast path: with NO authoritative owner view at all (every reflector cold)
/// the pass lists nothing and deletes nothing -- for any owner kind.
#[tokio::test]
async fn fully_cold_caches_reap_nothing() {
    let client = client();
    seed(&client).await;
    let caches = Arc::new(Caches::new());
    for store in [
        &caches.deployments,
        &caches.replicasets,
        &caches.services,
        &caches.statefulsets,
        &caches.daemonsets,
        &caches.workflows,
        &caches.cronworkflows,
    ] {
        store.mark_unsynced();
    }
    assert!(!caches.is_synced());

    sweep(&client, &caches).await.unwrap();

    assert_children(&client, true, "all reflectors cold").await;
    assert!(
        alive(&client, &control_key()).await,
        "nothing is authoritative, so nothing is reaped"
    );
}
