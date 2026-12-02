//! Informer re-WATCH anchoring across history compaction (T3.1a regression).
//!
//! Defect: the reflector used the LIST's own max RV -- a per-prefix
//! high-water mark -- as the re-WATCH start. A silent prefix keeps that RV
//! forever, so once compaction advances the watermark past it every
//! `watch` answers `StorageError::Compacted` (etcd `ErrCompacted`, upstream
//! watch 410 Gone); the reflector re-LISTs, recomputes the same start, and
//! spins -- the A6 backoff only slows the spin down. The reflector now reads
//! the cluster revision BEFORE every LIST (the router `endpoints_watch.rs`
//! ordering) and floors the re-WATCH start at it.
//!
//! The scenario is driven through the public storage contract only:
//! `compact(rev)` moves the watermark and `watch(prefix, Some(n))` with
//! `n <= watermark` fails with `Compacted`, exactly like the `rdb://`
//! backend (T2.3/Q33).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use controllers::{
    Client, ControllerError, EventHandler, Informer, ObjectStore, Stop, StorageClient,
};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend, StorageError, WatchEvent};

fn pod(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "default", "labels": {"app": "x"}},
        "spec": {"containers": [{"name": "c", "image": "nginx"}]},
    })
}

fn secret(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": name, "namespace": "default"},
        "data": {},
    })
}

/// A real [`StorageClient`] that records the reflector's observable
/// behaviour (every `watch` start revision, every `list` call) and can
/// inject the two failure modes under test.
struct RecordingClient {
    inner: StorageClient,
    starts: Arc<Mutex<Vec<u64>>>,
    lists: Arc<AtomicUsize>,
    /// Fail the first N `current_revision` calls (bounded-retry proof).
    fail_revision: AtomicUsize,
    /// Hand back an immediately-closed stream (borrowed from a dropped
    /// backend) instead of a real watch: forces the normal re-LIST path.
    close_watches: bool,
}

#[async_trait]
impl Client for RecordingClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.lists.fetch_add(1, Ordering::SeqCst);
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
    ) -> Result<storage::Watch, ControllerError> {
        self.starts
            .lock()
            .expect("starts poisoned")
            .push(start_revision.unwrap_or(0));
        if self.close_watches {
            let tmp = EmbeddedStorage::new();
            let w = tmp.watch(&KeyPrefix::new("", "pods", None), None).await?;
            drop(tmp);
            return Ok(w);
        }
        self.inner.watch(prefix, start_revision).await
    }
    async fn current_revision(&self) -> Result<Option<u64>, ControllerError> {
        if self.fail_revision.load(Ordering::SeqCst) > 0 {
            self.fail_revision.fetch_sub(1, Ordering::SeqCst);
            return Err(ControllerError::Internal(
                "injected revision-read failure".to_string(),
            ));
        }
        self.inner.current_revision().await
    }
}

/// What the test observes about the reflector.
struct Recorded {
    starts: Arc<Mutex<Vec<u64>>>,
    lists: Arc<AtomicUsize>,
}

impl Recorded {
    fn starts(&self) -> Vec<u64> {
        self.starts.lock().expect("starts poisoned").clone()
    }

    fn lists(&self) -> usize {
        self.lists.load(Ordering::SeqCst)
    }

    /// Block until `pred` holds on the recorded starts (bounded, fails loud).
    async fn wait_for_starts(&self, pred: impl Fn(&[u64]) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if pred(&self.starts()) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for a watch start; recorded {:?}",
                self.starts()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn recorder(
    store: Arc<EmbeddedStorage>,
    fail_revision: usize,
    close_watches: bool,
) -> (Arc<dyn Client>, Recorded) {
    let starts = Arc::new(Mutex::new(Vec::new()));
    let lists = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(RecordingClient {
        inner: StorageClient::new(store),
        starts: starts.clone(),
        lists: lists.clone(),
        fail_revision: AtomicUsize::new(fail_revision),
        close_watches,
    });
    (client, Recorded { starts, lists })
}

fn handlers() -> (
    EventHandler,
    tokio::sync::mpsc::UnboundedReceiver<WatchEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (
        Arc::new(move |ev: &WatchEvent| {
            tx.send(ev.clone()).ok();
        }),
        rx,
    )
}

fn spawn(
    client: Arc<dyn Client>,
    store: Arc<ObjectStore>,
    handler: EventHandler,
    stop: Stop,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        Informer::new(KeyPrefix::new("", "pods", None))
            .run(client, store, handler, stop)
            .await
    })
}

async fn expect_put(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WatchEvent>, name: &str) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("handler dropped");
        if let WatchEvent::Put(e) = ev {
            if e.value.pointer("/metadata/name").and_then(Value::as_str) == Some(name) {
                return;
            }
        }
    }
}

async fn stop_informer(h: tokio::task::JoinHandle<()>, stop: Stop) {
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .expect("informer did not stop")
        .expect("informer task panicked");
}

/// The defect, precisely: old prefix max RV `1` < compaction watermark `5` <
/// cluster current revision `10`. The re-WATCH must start from the cluster
/// revision (read at LIST time), never from the stale per-prefix RV.
#[tokio::test]
async fn silent_prefix_rewatches_from_the_cluster_revision_not_its_stale_rv() {
    let store = Arc::new(EmbeddedStorage::new());
    let prefix = KeyPrefix::new("", "pods", None);
    let p1 = store
        .create(&Key::new("", "pods", "default", "p1"), pod("p1"))
        .await
        .unwrap();
    assert_eq!(p1.mod_revision, 1, "the watched prefix's max RV");

    // Writes OUTSIDE the prefix advance the cluster revision to 10 while the
    // watched prefix stays silent.
    for i in 0..9 {
        let name = format!("s{i}");
        store
            .create(&Key::new("", "secrets", "default", &name), secret(&name))
            .await
            .unwrap();
    }
    assert_eq!(store.current_revision().await.unwrap(), 10);
    assert_eq!(store.compact(5).await.unwrap(), 5, "the watermark");

    // Precondition straight from the backend contract (T2.2): the old start
    // (the prefix's own max RV) is compacted, the anchored one is not.
    assert!(
        matches!(
            store.watch(&prefix, Some(1)).await,
            Err(StorageError::Compacted {
                requested: 1,
                watermark: 5
            })
        ),
        "1 <= 5 must be compacted"
    );
    assert!(
        store.watch(&prefix, Some(11)).await.is_ok(),
        "11 > 5 replays"
    );

    let (client, rec) = recorder(store.clone(), 0, false);
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn(client, cache.clone(), handler, stop.clone());
    expect_put(&mut rx, "p1").await;

    rec.wait_for_starts(|s| !s.is_empty()).await;
    assert_eq!(
        rec.starts(),
        vec![11],
        "re-WATCH must anchor at cluster revision 10 + 1, not the stale prefix RV 1"
    );
    assert_eq!(rec.lists(), 1);

    // The old reflector spun here (re-LIST -> same start -> Compacted); the
    // fix keeps the single watch open instead.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rec.lists(), 1, "no re-LIST spin on Compacted");
    assert_eq!(rec.starts(), vec![11]);

    // The LIST -> watch seam stays gap-free: a later write is delivered live.
    store
        .create(&Key::new("", "pods", "default", "p2"), pod("p2"))
        .await
        .unwrap();
    expect_put(&mut rx, "p2").await;
    assert!(cache.get("default", "p2").is_some());

    stop_informer(h, stop).await;
}

/// The normal, compaction-free path must not regress: the LIST seeds the
/// cache, the re-WATCH is anchored at the cluster revision, and post-LIST
/// writes still arrive live.
#[tokio::test]
async fn normal_path_without_compaction_keeps_the_live_seam() {
    let store = Arc::new(EmbeddedStorage::new());
    store
        .create(&Key::new("", "pods", "default", "p1"), pod("p1"))
        .await
        .unwrap(); // rev 1
    let (client, rec) = recorder(store.clone(), 0, false);
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn(client, cache.clone(), handler, stop.clone());

    expect_put(&mut rx, "p1").await;
    rec.wait_for_starts(|s| !s.is_empty()).await;
    assert_eq!(
        rec.starts(),
        vec![2],
        "cluster revision 1 -> start 2 (rev 1 is already in the LIST)"
    );
    assert_eq!(rec.lists(), 1);

    store
        .create(&Key::new("", "pods", "default", "p2"), pod("p2"))
        .await
        .unwrap(); // rev 2
    expect_put(&mut rx, "p2").await;
    assert!(cache.get("default", "p2").is_some());

    stop_informer(h, stop).await;
}

/// A normal disconnect (stream closed, no compaction) still re-LISTs and
/// picks up objects written while the stream was down; every re-WATCH is
/// anchored at the then-current cluster revision, never at a stale RV.
#[tokio::test]
async fn relist_after_a_normal_close_reanchors_and_loses_nothing() {
    let store = Arc::new(EmbeddedStorage::new());
    store
        .create(&Key::new("", "pods", "default", "p1"), pod("p1"))
        .await
        .unwrap(); // rev 1
    let (client, rec) = recorder(store.clone(), 0, true);
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn(client, cache.clone(), handler, stop.clone());
    expect_put(&mut rx, "p1").await;

    // p2 lands while every watch closes immediately; the next re-LIST must
    // pick it up and the following re-WATCH must move to cluster rev 2 + 1.
    store
        .create(&Key::new("", "pods", "default", "p2"), pod("p2"))
        .await
        .unwrap(); // rev 2
    expect_put(&mut rx, "p2").await;
    rec.wait_for_starts(|s| s.contains(&3)).await;
    assert!(
        rec.starts().iter().all(|s| *s >= 2),
        "no re-WATCH may regress to the stale prefix RV 1: {:?}",
        rec.starts()
    );
    assert!(cache.get("default", "p2").is_some());
    assert!(
        rec.lists() >= 2,
        "the closed watch must have forced a re-LIST"
    );

    stop_informer(h, stop).await;
}

/// A failed cluster-revision read takes the existing bounded retry (the A6
/// backoff) -- no LIST against a stale floor, no panic -- and the reflector
/// recovers as soon as the read succeeds.
#[tokio::test]
async fn a_failed_revision_read_takes_the_bounded_retry() {
    let store = Arc::new(EmbeddedStorage::new());
    store
        .create(&Key::new("", "pods", "default", "p1"), pod("p1"))
        .await
        .unwrap(); // rev 1
    let (client, rec) = recorder(store.clone(), 2, false);
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn(client, cache.clone(), handler, stop.clone());

    expect_put(&mut rx, "p1").await;
    rec.wait_for_starts(|s| !s.is_empty()).await;
    assert_eq!(rec.starts(), vec![2]);
    assert_eq!(rec.lists(), 1, "the two failed reads must not have LISTed");

    stop_informer(h, stop).await;
}
