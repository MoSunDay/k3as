//! Informer integration tests (T3.1a): LIST seeding, live seam, deletes,
//! and watch-close -> re-list, against `EmbeddedStorage` + `StorageClient`.
//! Handler expectations use mpsc channels inside `tokio::time::timeout`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use controllers::{
    Client, ControllerError, EventHandler, Informer, ObjectStore, PreApplyHook, Stop,
};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend, WatchEvent};

fn pod(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "default", "labels": {"app": "x"}},
        "spec": {"containers": [{"name": "c", "image": "nginx"}]},
    })
}

async fn seed(store: &EmbeddedStorage, name: &str) -> u64 {
    store
        .create(&Key::new("", "pods", "default", name), pod(name))
        .await
        .unwrap()
        .mod_revision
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

async fn expect_put(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WatchEvent>, name: &str) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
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

async fn expect_delete(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WatchEvent>, name: &str) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for delete")
            .expect("handler dropped");
        if let WatchEvent::Delete { prev: Some(p), .. } = ev {
            if p.value.pointer("/metadata/name").and_then(Value::as_str) == Some(name) {
                return;
            }
        }
    }
}

/// A re-LIST synthesized DELETE: `prev: None`, only the storage path.
async fn expect_synthetic_delete(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<WatchEvent>,
    name: &str,
) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for synthetic delete")
            .expect("handler dropped");
        if let WatchEvent::Delete {
            key, prev: None, ..
        } = ev
        {
            if key.ends_with(&format!("/{name}")) {
                return;
            }
        }
    }
}

fn spawn_informer(
    client: Arc<dyn Client>,
    store: Arc<ObjectStore>,
    handler: EventHandler,
    stop: Stop,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let informer = Informer::new(KeyPrefix::new("", "pods", None));
        informer.run(client, store, handler, stop).await;
    })
}

#[tokio::test]
async fn initial_list_populates_store_and_fires_handler() {
    let store = Arc::new(EmbeddedStorage::new());
    seed(&store, "p1").await;
    seed(&store, "p2").await;
    let client: Arc<dyn Client> = Arc::new(controllers::StorageClient::new(store.clone()));
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn_informer(client, cache.clone(), handler, stop.clone());
    expect_put(&mut rx, "p1").await;
    expect_put(&mut rx, "p2").await;
    assert_eq!(cache.len(), 2);
    assert!(cache.get("default", "p1").is_some());
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn live_seam_delivers_post_start_writes() {
    let store = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(controllers::StorageClient::new(store.clone()));
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn_informer(client.clone(), cache.clone(), handler, stop.clone());
    // Write through storage directly (the live seam under test).
    store
        .create(&Key::new("", "pods", "default", "late"), pod("late"))
        .await
        .unwrap();
    expect_put(&mut rx, "late").await;
    assert!(cache.get("default", "late").is_some());
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn delete_event_removes_object_from_store() {
    let store = Arc::new(EmbeddedStorage::new());
    seed(&store, "p1").await;
    let client: Arc<dyn Client> = Arc::new(controllers::StorageClient::new(store.clone()));
    let cache = Arc::new(ObjectStore::new());
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = spawn_informer(client, cache.clone(), handler, stop.clone());
    expect_put(&mut rx, "p1").await;
    store
        .delete(&Key::new("", "pods", "default", "p1"), None)
        .await
        .unwrap();
    expect_delete(&mut rx, "p1").await;
    assert!(cache.get("default", "p1").is_none());
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .unwrap()
        .unwrap();
}

/// What a hook/handler observed for the cached owner: 0 = not yet, 1 =
/// present, 2 = absent.
fn observed(flag: &AtomicUsize, cache: &ObjectStore, name: &str) {
    flag.store(
        if cache.get("default", name).is_some() {
            1
        } else {
            2
        },
        Ordering::SeqCst,
    );
}

/// Q20 hook ordering, deterministic: on a watch DELETE the PRE-apply hook
/// runs BEFORE the cache changes (it still sees the owner -- the instant an
/// Orphan intent must be registered) and the POST-apply handler AFTER (the
/// owner is gone -- the unchanged EventHandler contract), in that order.
#[tokio::test]
async fn pre_apply_hook_precedes_the_cache_change_and_the_handler_follows() {
    let store = Arc::new(EmbeddedStorage::new());
    seed(&store, "p1").await;
    let client: Arc<dyn Client> = Arc::new(controllers::StorageClient::new(store.clone()));
    let cache = Arc::new(ObjectStore::new());
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let pre_saw = Arc::new(AtomicUsize::new(0));
    let post_saw = Arc::new(AtomicUsize::new(0));
    let pre: PreApplyHook = {
        let cache = cache.clone();
        let order = order.clone();
        let pre_saw = pre_saw.clone();
        Arc::new(move |ev: &WatchEvent| {
            if let WatchEvent::Delete { prev: Some(_), .. } = ev {
                order.lock().unwrap().push("pre");
                observed(&pre_saw, &cache, "p1");
            }
        })
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handler: EventHandler = {
        let cache = cache.clone();
        let order = order.clone();
        let post_saw = post_saw.clone();
        Arc::new(move |ev: &WatchEvent| {
            if let WatchEvent::Delete { prev: Some(_), .. } = ev {
                order.lock().unwrap().push("post");
                observed(&post_saw, &cache, "p1");
            }
            tx.send(ev.clone()).ok();
        })
    };
    let stop = Stop::new();
    let h = {
        let stop = stop.clone();
        let informer_cache = cache.clone();
        tokio::spawn(async move {
            Informer::new(KeyPrefix::new("", "pods", None))
                .run_with_pre_apply(client, informer_cache, Some(pre), handler, stop)
                .await;
        })
    };
    expect_put(&mut rx, "p1").await;
    assert_eq!(
        pre_saw.load(Ordering::SeqCst),
        0,
        "Puts do not touch the hook"
    );

    store
        .delete(&Key::new("", "pods", "default", "p1"), None)
        .await
        .unwrap();
    expect_delete(&mut rx, "p1").await;

    assert_eq!(
        *order.lock().unwrap(),
        vec!["pre", "post"],
        "pre-apply hook first, post-apply handler second"
    );
    assert_eq!(
        pre_saw.load(Ordering::SeqCst),
        1,
        "the hook still saw the owner in the cache"
    );
    assert_eq!(
        post_saw.load(Ordering::SeqCst),
        2,
        "the handler saw the owner gone (post-apply contract)"
    );
    assert!(cache.get("default", "p1").is_none());
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .unwrap()
        .unwrap();
}

/// Acknowledged boundary, pinned: a deletion a re-LIST discovers (synthetic
/// DELETE with `prev: None`, no owner object) does NOT pass through the
/// pre-apply hook -- it cannot register an Orphan intent. The handler still
/// sees the event and the cache forgets the key.
#[tokio::test]
async fn relist_synthetic_deletes_bypass_the_pre_apply_hook() {
    let store = Arc::new(EmbeddedStorage::new());
    seed(&store, "p1").await;
    let lists = Arc::new(AtomicUsize::new(0));
    let client: Arc<dyn Client> = Arc::new(ClosedWatchClient {
        store: store.clone(),
        lists: lists.clone(),
    });
    let cache = Arc::new(ObjectStore::new());
    let pre_calls = Arc::new(AtomicUsize::new(0));
    let pre: PreApplyHook = {
        let pre_calls = pre_calls.clone();
        Arc::new(move |_ev: &WatchEvent| {
            pre_calls.fetch_add(1, Ordering::SeqCst);
        })
    };
    let (handler, mut rx) = handlers();
    let stop = Stop::new();
    let h = {
        let stop = stop.clone();
        let informer_cache = cache.clone();
        tokio::spawn(async move {
            Informer::new(KeyPrefix::new("", "pods", None))
                .run_with_pre_apply(client, informer_cache, Some(pre), handler, stop)
                .await;
        })
    };
    expect_put(&mut rx, "p1").await;
    // Missed by the (always-closing) watch: only the next re-LIST sees it.
    store
        .delete(&Key::new("", "pods", "default", "p1"), None)
        .await
        .unwrap();
    expect_synthetic_delete(&mut rx, "p1").await;
    assert!(cache.get("default", "p1").is_none());
    assert_eq!(
        pre_calls.load(Ordering::SeqCst),
        0,
        "a synthetic re-LIST delete carries no object: no hook"
    );
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .unwrap()
        .unwrap();
}

/// Client whose `watch` hands back an immediately-closed stream (borrowed
/// from a dropped backend), forcing the informer down its re-list path.
struct ClosedWatchClient {
    store: Arc<EmbeddedStorage>,
    lists: Arc<AtomicUsize>,
}

#[async_trait]
impl Client for ClosedWatchClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .store
            .list(prefix)
            .await?
            .into_iter()
            .map(|e| e.value)
            .collect())
    }
    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError> {
        Ok(self.store.get(key).await?.map(|e| e.value))
    }
    async fn create(&self, key: &Key, value: Value) -> Result<Value, ControllerError> {
        Ok(self.store.create(key, value).await?.value)
    }
    async fn update(
        &self,
        key: &Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Result<Value, ControllerError> {
        Ok(self.store.update(key, value, if_revision).await?.value)
    }
    async fn delete(&self, key: &Key) -> Result<(), ControllerError> {
        self.store.delete(key, None).await?;
        Ok(())
    }
    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError> {
        self.store.delete(key, Some(rv)).await?;
        Ok(())
    }
    async fn watch(
        &self,
        _prefix: &KeyPrefix,
        _start_revision: Option<u64>,
    ) -> Result<storage::Watch, ControllerError> {
        // Subscribe on a short-lived backend, then drop the sender: recv()
        // resolves Closed -> None -> the informer must re-list.
        let tmp = EmbeddedStorage::new();
        let w = tmp.watch(&KeyPrefix::new("", "pods", None), None).await?;
        drop(tmp);
        Ok(w)
    }
}

#[tokio::test]
async fn watch_close_triggers_relist_without_panicking() {
    let store = Arc::new(EmbeddedStorage::new());
    seed(&store, "p1").await;
    let lists = Arc::new(AtomicUsize::new(0));
    let client: Arc<dyn Client> = Arc::new(ClosedWatchClient {
        store: store.clone(),
        lists: lists.clone(),
    });
    let cache = Arc::new(ObjectStore::new());
    let (handler, _rx) = handlers();
    let stop = Stop::new();
    let h = spawn_informer(client, cache.clone(), handler, stop.clone());
    // The watch closes instantly each round; the informer must keep cycling
    // LIST -> (closed) WATCH without panicking and keep the cache accurate.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while lists.load(Ordering::SeqCst) < 3 {
        assert!(std::time::Instant::now() < deadline, "no re-list happened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(cache.len(), 1, "cache stays consistent across re-lists");
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .unwrap()
        .unwrap();
}
