//! Shared harness for the T1.2c merge-patch CAS-conflict replay tests
//! (`patch_conflict_retry.rs`): a fault-injecting `StorageBackend` wrapper
//! plus the in-process axum helpers (Q10 JSON wire).
//!
//! `StorageBackend` is declared with `#[async_trait]`; the impl below is the
//! same desugared signature the macro would emit. The apiserver crate does
//! not depend on the macro itself, so this keeps Cargo.toml / Cargo.lock
//! untouched (a dev-dependency edge would rewrite the lock's `apiserver`
//! entry).
// Each integration-test binary compiles this shared module separately but
// uses a different subset of its helpers, so unused items must not warn.
#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use storage::{Key, KeyPrefix, StorageBackend, StoredEntry, Watch};
use tower::ServiceExt;

pub const MERGE: &str = "application/merge-patch+json";

/// Side effect performed by a conflicting `update` call before it answers
/// `StorageError::Conflict`.
#[derive(Clone, Copy)]
pub enum SideEffect {
    /// Nothing: the live object keeps its revision.
    None,
    /// A competing writer merges `data.concurrent = "winner"` into the live
    /// object first (its revision is bumped past the caller's CAS).
    ConcurrentWrite,
    /// The live object is deleted first (delete wins the race).
    Delete,
}

/// Fault-injecting wrapper around a real backend: the first `conflicts`
/// `update` calls answer `Conflict` (after the configured side effect);
/// every other call delegates verbatim.
pub struct FlakyBackend {
    inner: Arc<dyn StorageBackend>,
    conflicts_left: AtomicUsize,
    side_effect: SideEffect,
    updates: AtomicUsize,
    gets: AtomicUsize,
}

impl FlakyBackend {
    pub fn new(
        inner: Arc<dyn StorageBackend>,
        conflicts: usize,
        side_effect: SideEffect,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            conflicts_left: AtomicUsize::new(conflicts),
            side_effect,
            updates: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
        })
    }

    /// `(get calls, update calls)` observed since the last [`Self::reset`].
    pub fn counts(&self) -> (usize, usize) {
        (
            self.gets.load(Ordering::SeqCst),
            self.updates.load(Ordering::SeqCst),
        )
    }

    pub fn reset(&self) {
        self.gets.store(0, Ordering::SeqCst);
        self.updates.store(0, Ordering::SeqCst);
    }

    /// Read the RAW stored value (bypassing the GET `resourceVersion`
    /// projection) so a test can assert that the patch path never persisted
    /// a stale wire-only RV in the storage blob.
    pub async fn raw(&self, key: &Key) -> Option<Value> {
        self.inner.get(key).await.ok().flatten().map(|e| e.value)
    }

    /// Write a blob straight into the inner store (CAS on the current
    /// revision, bypassing the fault logic and the counters): plants a
    /// legacy raw blob the reviewed API no longer produces -- e.g. a stale
    /// wire `resourceVersion` a pre-review PUT persisted verbatim (PUT now
    /// strips it before the raw write). Returns the new revision.
    pub async fn plant_raw(&self, key: &Key, value: Value) -> Option<u64> {
        let current = self.inner.get(key).await.ok().flatten()?;
        self.inner
            .update(key, value, Some(current.mod_revision))
            .await
            .ok()
            .map(|e| e.mod_revision)
    }
}

impl StorageBackend for FlakyBackend {
    fn create<'life0, 'life1, 'async_trait>(
        &'life0 self,
        key: &'life1 Key,
        value: Value,
    ) -> Pin<
        Box<dyn Future<Output = Result<StoredEntry, storage::StorageError>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        Box::pin(async move { self.inner.create(key, value).await })
    }

    fn get<'life0, 'life1, 'async_trait>(
        &'life0 self,
        key: &'life1 Key,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<StoredEntry>, storage::StorageError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { self.inner.get(key).await })
    }

    fn list<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prefix: &'life1 KeyPrefix,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<StoredEntry>, storage::StorageError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        Box::pin(async move { self.inner.list(prefix).await })
    }

    fn update<'life0, 'life1, 'async_trait>(
        &'life0 self,
        key: &'life1 Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Pin<
        Box<dyn Future<Output = Result<StoredEntry, storage::StorageError>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.updates.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if self.conflicts_left.load(Ordering::SeqCst) == 0 {
                return self.inner.update(key, value, if_revision).await;
            }
            self.conflicts_left.fetch_sub(1, Ordering::SeqCst);
            match self.side_effect {
                SideEffect::None => {}
                SideEffect::ConcurrentWrite => {
                    if let Ok(Some(entry)) = self.inner.get(key).await {
                        let mut v = entry.value;
                        v["data"]["concurrent"] = json!("winner");
                        let _ = self.inner.update(key, v, Some(entry.mod_revision)).await;
                    }
                }
                SideEffect::Delete => {
                    let _ = self.inner.delete(key, None).await;
                }
            }
            Err(storage::StorageError::Conflict {
                key: key.as_path(),
                expected: if_revision,
                have: None,
            })
        })
    }

    fn delete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        key: &'life1 Key,
        if_revision: Option<u64>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<StoredEntry>, storage::StorageError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        Box::pin(async move { self.inner.delete(key, if_revision).await })
    }

    fn current_revision<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<u64, storage::StorageError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
    {
        Box::pin(async move { self.inner.current_revision().await })
    }

    fn watch<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prefix: &'life1 KeyPrefix,
        start_revision: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<Watch, storage::StorageError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        Box::pin(async move { self.inner.watch(prefix, start_revision).await })
    }

    fn compact<'life0, 'async_trait>(
        &'life0 self,
        revision: u64,
    ) -> Pin<Box<dyn Future<Output = Result<u64, storage::StorageError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
    {
        Box::pin(async move { self.inner.compact(revision).await })
    }
}

/// One router over the fault-injecting store (state is Arc-shared, so
/// cloning the router keeps the same store across requests).
pub fn app(store: Arc<dyn StorageBackend>) -> axum::Router {
    let mut reg = api::SchemaRegistry::with_core_v1();
    api::initpro::register(&mut reg);
    api::agent::register(&mut reg);
    api::networking::register(&mut reg);
    apiserver::api_app(Arc::new(reg), store, "127.0.0.1:6443".to_string())
}

/// One in-process request -> `(status, decoded JSON body)`.
pub async fn send(
    router: axum::Router,
    method: &str,
    uri: &str,
    body: Option<(&str, Vec<u8>)>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    if let Some((ct, _)) = &body {
        b = b.header("content-type", *ct);
    }
    let req = match body {
        Some((_, bytes)) => b.body(Body::from(bytes)),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// RFC 7386 merge-patch body helper.
pub fn merge_patch(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some((MERGE, serde_json::to_vec(v).unwrap()))
}

/// POST a ConfigMap with `data = {"base": "1"}`; returns its item path.
pub async fn seed(router: &axum::Router, name: &str) -> String {
    let cm = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": name, "namespace": "default"},
        "data": {"base": "1"},
    });
    let (st, _) = send(
        router.clone(),
        "POST",
        "/api/v1/namespaces/default/configmaps",
        Some(("application/json", serde_json::to_vec(&cm).unwrap())),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "seed create");
    format!("/api/v1/namespaces/default/configmaps/{name}")
}

/// GET one object (asserts 200).
pub async fn get(router: &axum::Router, path: &str) -> Value {
    let (st, body) = send(router.clone(), "GET", path, None).await;
    assert_eq!(st, StatusCode::OK);
    body
}
