//! Worker-supervision regressions (`runner_worker::spawn_worker`).
//!
//! * A3: a panicking reconciler must not kill its worker. Before A3 the
//!   worker loop called `reconcile_key` inline, so one panic left the queue
//!   forever undrained (fatal for the single-worker kinds: NodeCidr,
//!   ServiceLb, Build). The loop now supervises the reconcile as a task: the
//!   panic is caught, logged, the key requeued with backoff, and the worker
//!   keeps draining.
//! * Hand-off/shutdown (`runner::abort_set`): the supervised reconcile's
//!   handle is abort-on-drop. A bare `JoinHandle` DETACHED the task when the
//!   aborted worker dropped it, so the reconcile outlived the term while
//!   `release_inflight` requeued its key -- and the next term's worker ran a
//!   SECOND reconcile for the same key (double `docker build`, duplicate
//!   podCIDR allocation). Deterministic: a [`Client`] double parks the first
//!   reconcile on storage behind a drop probe, so "cancelled with the
//!   worker" and "redelivered, reconciled exactly once more, never twice
//!   concurrently" are observable facts.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StoredEntry, Watch, WatchEvent};
use tokio::sync::Notify;

use crate::client::{Client, StorageClient};
use crate::controllers::Caches;
use crate::error::ControllerError;
use crate::runner::Kind;
use crate::runner_worker::spawn_worker;
use crate::stop::Stop;
use crate::workqueue::WorkQueue;

/// Delegates to a real [`StorageClient`], but the FIRST `list` call panics
/// (a reconciler bug) -- every later call behaves normally.
struct PanicOnceClient {
    inner: StorageClient,
    armed: AtomicBool,
    panics: Arc<AtomicUsize>,
}

#[async_trait]
impl Client for PanicOnceClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.panics.fetch_add(1, Ordering::SeqCst);
            panic!("injected reconciler panic (A3 regression)");
        }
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
        self.inner.delete_if_revision(key, rv).await
    }
    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<u64>,
    ) -> Result<Watch, ControllerError> {
        self.inner.watch(prefix, start_revision).await
    }
}

/// A selector-bearing Service: `reconcile_key` reads its Endpoints object
/// through the client FIRST, then writes the Endpoints -- so one `get` per
/// reconcile, the read [`ParkOnceClient`] parks on.
fn seed_service(caches: &Caches, name: &str) {
    let obj = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {"selector": {"app": name}, "ports": [{"port": 80}]},
    });
    caches
        .services
        .apply_event(&WatchEvent::Put(Arc::new(StoredEntry {
            key: format!("/registry/services/default/{name}"),
            value: obj,
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        })));
}

fn seed(caches: &Caches, name: &str) {
    let obj = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": name, "namespace": "default", "uid": format!("uid-{name}")},
        "spec": {"replicas": 1, "template": {"metadata": {"labels": {"app": name}},
                 "spec": {"containers": [{"name": "c", "image": "busybox"}]}}}
    });
    caches
        .deployments
        .apply_event(&WatchEvent::Put(Arc::new(StoredEntry {
            key: format!("/registry/apps/deployments/default/{name}"),
            value: obj,
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        })));
}

#[tokio::test]
async fn a_reconcile_panic_does_not_kill_the_worker() {
    let store = Arc::new(EmbeddedStorage::new());
    let panics = Arc::new(AtomicUsize::new(0));
    let client: Arc<dyn Client> = Arc::new(PanicOnceClient {
        inner: StorageClient::new(store),
        armed: AtomicBool::new(true),
        panics: panics.clone(),
    });
    let caches = Arc::new(Caches::new());
    seed(&caches, "a");
    seed(&caches, "b");

    let queue = Arc::new(WorkQueue::new());
    queue.add("default/a".to_string());
    queue.add("default/b".to_string());

    let stop = Stop::new();
    let worker = spawn_worker(
        &client,
        &caches,
        &queue,
        Kind::Deployment,
        Default::default(),
        &stop,
        Arc::new(|| 0),
    );

    // Both keys must drain: `a` panics once, is requeued with backoff, and
    // its retry (and `b`) then succeed. A dead worker would leave the
    // queue non-empty forever.
    let mut ticks = 0;
    while !queue.is_empty() {
        assert!(
            ticks < 2_000,
            "worker stalled: queue not drained after a panic"
        );
        ticks += 1;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        panics.load(Ordering::SeqCst),
        1,
        "exactly one injected panic"
    );

    // The worker is still alive: a new key drains too.
    seed(&caches, "c");
    queue.add("default/c".to_string());
    let mut ticks = 0;
    while !queue.is_empty() {
        assert!(ticks < 2_000, "worker died after the panic");
        ticks += 1;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    stop.trigger();
    let _ = worker.await;
}

/// Held across a parked `list`: leaving it (the future dropped = the task
/// cancelled) hands the slot back and records the drop.
struct ParkProbe(Arc<AtomicUsize>, Arc<AtomicBool>);

impl Drop for ParkProbe {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        self.1.store(true, Ordering::SeqCst);
    }
}

/// Delegates to a real [`StorageClient`], but the FIRST `get` -- the Service
/// reconcile's first (and only) read before the Endpoints write -- signals
/// `entered` and then parks forever (a reconcile stuck on storage), holding a
/// [`ParkProbe`] so "the parked reconcile was cancelled" is an observable
/// fact. Every later call behaves normally (the next term's reconcile).
struct ParkOnceClient {
    inner: StorageClient,
    armed: AtomicBool,
    entered: Arc<Notify>,
    /// `get` calls currently parked (0 or 1).
    parked: Arc<AtomicUsize>,
    /// `get` calls that began while another was still parked: two
    /// concurrent reconciles for the same key.
    overlaps: Arc<AtomicUsize>,
    /// Service reconciles that reached storage: one `get` = one reconcile.
    reconciles: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl ParkOnceClient {
    fn new(inner: StorageClient) -> Self {
        Self {
            inner,
            armed: AtomicBool::new(true),
            entered: Arc::new(Notify::new()),
            parked: Arc::new(AtomicUsize::new(0)),
            overlaps: Arc::new(AtomicUsize::new(0)),
            reconciles: Arc::new(AtomicUsize::new(0)),
            dropped: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl Client for ParkOnceClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.inner.list(prefix).await
    }
    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError> {
        self.reconciles.fetch_add(1, Ordering::SeqCst);
        if self.armed.swap(false, Ordering::SeqCst) {
            self.parked.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            let _probe = ParkProbe(self.parked.clone(), self.dropped.clone());
            return std::future::pending().await;
        }
        if self.parked.load(Ordering::SeqCst) > 0 {
            self.overlaps.fetch_add(1, Ordering::SeqCst);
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
    ) -> Result<Watch, ControllerError> {
        self.inner.watch(prefix, start_revision).await
    }
}

/// Poll `cond` until true, panicking after `ms` (no fixed windows).
async fn wait_for(ms: u64, what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `runner::abort_set` (leadership hand-off / shutdown) aborts the WORKER
/// while it is parked at `task.await` on its inner reconcile. A bare
/// `JoinHandle` detached the task on drop, so the reconcile kept running
/// past the term while `release_inflight` handed its key back -- and the next
/// term's worker started a SECOND reconcile for it (double `docker build`,
/// duplicate podCIDR allocation). The handle is abort-on-drop: the inner
/// reconcile is cancelled with its worker, BEFORE the key is handed back.
#[tokio::test]
async fn an_aborted_worker_cancels_its_reconcile_instead_of_detaching_it() {
    let client = Arc::new(ParkOnceClient::new(StorageClient::new(Arc::new(
        EmbeddedStorage::new(),
    ))));
    let entered = client.entered.clone();
    let parked = client.parked.clone();
    let overlaps = client.overlaps.clone();
    let reconciles = client.reconciles.clone();
    let dropped = client.dropped.clone();
    let client: Arc<dyn Client> = client.clone();
    let caches = Arc::new(Caches::new());
    seed_service(&caches, "a");
    let queue = Arc::new(WorkQueue::new());
    queue.add("default/a".to_string());
    let stop = Stop::new();
    let worker = spawn_worker(
        &client,
        &caches,
        &queue,
        Kind::Service,
        Default::default(),
        &stop,
        Arc::new(|| 0),
    );

    // The old term's worker handed `a` to its reconcile, which parked on
    // storage (the worker is parked at `task.await`).
    entered.notified().await;
    assert_eq!(parked.load(Ordering::SeqCst), 1, "one reconcile parked");

    // `abort_set`: the worker is aborted while parked at `task.await`.
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    // (1) The inner reconcile went with it: cancelled, not detached. The
    // runtime drops the aborted future on its next tick, hence the bounded
    // poll; with a detached handle this would never hold.
    wait_for(
        5000,
        "the aborted worker's reconcile to be cancelled",
        || dropped.load(Ordering::SeqCst) && parked.load(Ordering::SeqCst) == 0,
    )
    .await;

    // `release_inflight` hands the key back, and the new term's worker
    // redelivers and reconciles it -- exactly once more, and never while the
    // old reconcile is still inside storage.
    queue.reset_processing();
    let worker = spawn_worker(
        &client,
        &caches,
        &queue,
        Kind::Service,
        Default::default(),
        &stop,
        Arc::new(|| 0),
    );
    wait_for(5000, "the redelivered key to be reconciled", || {
        reconciles.load(Ordering::SeqCst) >= 2
    })
    .await;
    // The worker only observes `stop` at the loop head: a clean exit proves
    // the reconcile ran to completion and the key was `done`d.
    stop.trigger();
    worker
        .await
        .expect("the new worker exits cleanly after the reconcile");

    assert_eq!(
        reconciles.load(Ordering::SeqCst),
        2,
        "redelivered and reconciled exactly once more"
    );
    assert_eq!(
        overlaps.load(Ordering::SeqCst),
        0,
        "never two concurrent reconciles for the key"
    );
    assert_eq!(parked.load(Ordering::SeqCst), 0, "nothing left running");
}
