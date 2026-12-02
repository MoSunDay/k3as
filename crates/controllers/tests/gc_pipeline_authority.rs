//! T8.3/Q56 regression (live manager): `--disable-pipeline` must not let the
//! garbage collector delete the children of `ServicePipeline`s that already
//! exist in the datastore.
//!
//! The defect: the plane off means NO `ServicePipeline` informer, so
//! `caches.servicepipelines` stayed empty while still reporting `synced`.
//! `gc::sweep` read that as "no pipeline exists" and reaped the Build +
//! canary Deployment/Service children (Q58) of live pipelines.
//!
//! The contract under test (A2, per owner kind): a dependent is reaped only
//! when the owner cache of ITS kind is authoritative. While the pipeline
//! plane is off the pipeline children are skipped AND the other owner kinds
//! keep collecting on the same pass -- proven here by a positive control (a
//! dangling dependent of a non-pipeline owner kind) that must disappear.
//!
//! Two datastore flavors, because the damage was reported on restart into an
//! existing store: in-memory `EmbeddedStorage`, and a REAL `RdbStorage`
//! (`rdb://`, Q33) reopened with the pipeline children already persisted.
//! Every wait is a poll with a timeout -- NO fixed timing windows.
//!
//! Seeding is owned by exactly one process per flavor: the embedded test
//! seeds then boots the manager; the RDB test seeds in "process 1", drops the
//! store, and "process 2" only reopens and boots the DISABLED manager on the
//! persisted objects (never re-creating them).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use controllers::{Client, ControllerManager, Stop, StorageClient};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, RdbStorage, StorageBackend};

/// Poll `cond` (an async block) until true, panicking after `ms`.
macro_rules! eventually {
    ($ms:expr, $why:expr, $cond:expr) => {{
        let deadline = Instant::now() + Duration::from_millis($ms);
        loop {
            if $cond.await {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {}", $why);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }};
}

const NS: &str = "default";
/// Generous: leader election (500ms retry) + first LISTs + the 2s sweep
/// cadence, with room for a slow CI box.
const GC_BUDGET_MS: u64 = 40_000;

fn key(group: &str, resource: &str, name: &str) -> Key {
    Key::new(group, resource, NS, name)
}

fn build_key() -> Key {
    key("init-pro.io", "builds", "web-v1")
}

fn canary_deployment_key() -> Key {
    key("apps", "deployments", "web-canary")
}

fn canary_service_key() -> Key {
    key("", "services", "web-canary")
}

fn pipeline_key() -> Key {
    key("init-pro.io", "servicepipelines", "web")
}

/// A live pipeline: the children below carry its controller ownerReference.
fn pipeline() -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "ServicePipeline",
        "metadata": {"name": "web", "namespace": NS, "uid": "u-sp-web"},
        "spec": {"repository": "team/web", "service": "web"},
    })
}

fn owner_ref() -> Value {
    json!({"kind": "ServicePipeline", "name": "web", "uid": "u-sp-web",
           "controller": true})
}

/// T8.3 child: one Build per tag transition.
fn build() -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Build",
        "metadata": {"name": "web-v1", "namespace": NS,
                     "ownerReferences": [owner_ref()]},
        "spec": {"tag": "v1"},
    })
}

/// T8.5/Q58 child: the canary Deployment clone. `replicas: 0` + a real
/// selector/template so the (always-on) Deployment controller has nothing
/// disruptive to do with it.
fn canary_deployment() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web-canary", "namespace": NS,
                     "labels": {"app": "web"},
                     "ownerReferences": [owner_ref()]},
        "spec": {
            "replicas": 0,
            "selector": {"matchLabels": {"app": "web"}},
            "template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": [{"name": "app", "image": "team/web:v1"}]},
            },
        },
    })
}

/// T8.5/Q58 child: the canary Service clone (ClusterIP, no nodePort).
fn canary_service() -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "web-canary", "namespace": NS,
                     "ownerReferences": [owner_ref()]},
        "spec": {
            "type": "ClusterIP",
            "selector": {"app": "web"},
            "ports": [{"name": "http", "port": 80, "targetPort": 8080,
                       "protocol": "TCP"}],
        },
    })
}

/// Positive control: a dangling dependent of ANOTHER managed owner kind (its
/// `Deployment` owner never existed). Selector-less on purpose, so the
/// Endpoints controller ignores it and only the GC touches it. It must be
/// reaped -- that is the proof the sweep really runs with authority while
/// the pipeline kind is being skipped.
fn control(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": name, "namespace": NS,
                     "ownerReferences": [{"kind": "Deployment", "name": "ghost",
                                          "uid": "u-ghost", "controller": true}]},
    })
}

/// Seed the pipeline, its three children and the first positive control.
async fn seed(client: &StorageClient) {
    for (key, obj) in [
        (pipeline_key(), pipeline()),
        (build_key(), build()),
        (canary_deployment_key(), canary_deployment()),
        (canary_service_key(), canary_service()),
        (key("", "services", "ghost-a"), control("ghost-a")),
    ] {
        client.create(&key, obj).await.unwrap();
    }
}

async fn exists(client: &StorageClient, key: &Key) -> bool {
    client.get(key).await.unwrap().is_some()
}

/// Every pipeline child is still there (and so is the pipeline itself).
async fn assert_pipeline_children_alive(client: &StorageClient, why: &str) {
    for key in [
        pipeline_key(),
        build_key(),
        canary_deployment_key(),
        canary_service_key(),
    ] {
        assert!(
            exists(client, &key).await,
            "{why}: {} must not be garbage-collected",
            key.as_path()
        );
    }
}

/// Boot the manager with the pipeline plane OFF (`ManagerConfig::default()`
/// is exactly the `--disable-pipeline` wiring) and run the regression. The
/// seed objects MUST already be in `store` (freshly seeded, or persisted by
/// an earlier process): this never creates them.
async fn run_disabled_plane_regression(store: Arc<dyn StorageBackend>) {
    let client = StorageClient::new(store.clone());
    assert!(
        exists(&client, &key("", "services", "ghost-a")).await,
        "precondition: the dangling control must be present before the sweep"
    );

    let stop = Stop::new();
    let handles = ControllerManager::spawn(store, stop.clone());
    assert!(
        !handles.is_empty(),
        "the manager must come up (leader election + supervisor)"
    );

    // Pass 1 ran with authority for the non-pipeline kinds.
    eventually!(
        GC_BUDGET_MS,
        "the dangling control Service to be reaped",
        async { !exists(&client, &key("", "services", "ghost-a")).await }
    );
    assert_pipeline_children_alive(&client, "after the first sweep").await;

    // Pass 2: a control created AFTER pass 1 finished can only be reaped by a
    // LATER complete pass -- one that listed builds/deployments/services with
    // the pipeline children present. Surviving that pass is the regression.
    client
        .create(&key("", "services", "ghost-b"), control("ghost-b"))
        .await
        .unwrap();
    eventually!(GC_BUDGET_MS, "a second complete sweep to run", async {
        !exists(&client, &key("", "services", "ghost-b")).await
    });
    assert_pipeline_children_alive(&client, "after a second complete sweep").await;

    // Shut the manager down and drop the tasks (the runtime aborts the rest).
    stop.trigger();
    drop(handles);
}

/// Fresh (empty) datastore: seed everything, then run the regression against
/// it. The RDB restart test deliberately does NOT go through here -- its
/// objects are created by a first process and must never be re-created.
async fn disabled_plane_keeps_pipeline_children(store: Arc<dyn StorageBackend>) {
    seed(&StorageClient::new(store.clone())).await;
    run_disabled_plane_regression(store).await;
}

/// In-memory datastore: the default server wiring with the plane off.
#[tokio::test]
async fn disabled_plane_never_reaps_pipeline_children() {
    disabled_plane_keeps_pipeline_children(Arc::new(EmbeddedStorage::new())).await;
}

/// The reported shape: a restart into an EXISTING durable datastore
/// (`--datastore-endpoint rdb://<path>`, Q33) with the pipeline children
/// already persisted and `--disable-pipeline` on the new server process.
///
/// Process 1 OWNS the seeding exclusively (a pipeline ran, its children and
/// the positive control were written, the process exited). Process 2 only
/// reopens the same directory, checks that every seeded object really
/// survived, and boots the disabled manager on top of them -- it must NOT
/// seed again (that would be a second, different `AlreadyExists` failure).
#[tokio::test]
async fn disabled_plane_keeps_pipeline_children_across_an_rdb_restart() {
    let dir = unique_data_dir();
    // Process 1: a pipeline ran and left its children behind.
    {
        let store: Arc<dyn StorageBackend> =
            Arc::new(RdbStorage::open(&dir).await.expect("open rdb datastore"));
        seed(&StorageClient::new(store)).await;
    } // handle dropped: the RocksDB directory lock is released
      // Process 2: same directory, pipeline plane disabled.
    let store: Arc<dyn StorageBackend> =
        Arc::new(RdbStorage::open(&dir).await.expect("reopen rdb datastore"));
    let client = StorageClient::new(store.clone());
    assert_pipeline_children_alive(&client, "durability precondition: restart").await;
    assert!(
        exists(&client, &key("", "services", "ghost-a")).await,
        "durability precondition: the positive control survived the restart"
    );
    run_disabled_plane_regression(store).await;
    cleanup_dir(&dir);
}

/// Unique RocksDB data directory (pid + process-local counter); a leftover
/// from a crashed earlier run is removed first (best effort).
fn unique_data_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "init-pro-controllers-gc-authority-{}-{n}",
        std::process::id()
    ));
    cleanup_dir(&path);
    path
}

/// Best-effort recursive removal (a still-locked RocksDB dir is left alone).
fn cleanup_dir(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}
