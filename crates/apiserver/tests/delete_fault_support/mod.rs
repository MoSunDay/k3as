//! Shared harness for the DELETE / finalizer / resourceVersion review
//! regressions (`finalizer_completion.rs`, `orphan_marker_rollback.rs`,
//! `delete_tunnel_state.rs`): a fault-injecting `StorageBackend` wrapper
//! that fails `delete` calls AFTER an optional side effect, fails the Nth
//! `update` call (rollback/reconcile CAS races), records every CAS revision
//! passed to `update`/`delete`, and counts reads/writes.
//!
//! `StorageBackend` is declared with `#[async_trait]`; the impl below is the
//! same desugared signature the macro would emit (the apiserver crate does
//! not depend on the macro itself, so Cargo.toml / Cargo.lock stay
//! untouched -- the `patch_conflict_support` precedent).
#![allow(dead_code)]

mod http;
pub use http::*;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use storage::{Key, KeyPrefix, StorageBackend, StoredEntry, Watch};

/// What an injected failing `delete` does BEFORE answering its error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteFault {
    /// Answer `Conflict` without touching the object.
    Conflict,
    /// Answer `Conflict` after a concurrent write re-adds a finalizer
    /// (`metadata.finalizers = ["re-added"]`), bumping the revision.
    Refinalize,
    /// Answer `Conflict` after a concurrent write that only bumps the
    /// revision (the object is still finalized).
    Bump,
    /// Answer a non-conflict backend failure.
    Backend,
    /// Answer `Conflict` after a concurrent write put the Orphan propagation
    /// marker on the live object (a racing Orphan DELETE), bumping the
    /// revision -- the re-decided plain delete must strip it first.
    MarkOrphan,
    /// Remove the object first, then answer `Ok(None)` (a concurrent delete
    /// won the race between the read and the CAS delete).
    Vanish,
}

/// Fault-injecting wrapper around a real backend.
pub struct DeleteFaultBackend {
    inner: Arc<dyn StorageBackend>,
    delete_faults: AtomicUsize,
    fault: Mutex<DeleteFault>,
    /// 1-based ordinal of the `update` call to fail (0 = none). The failing
    /// update bumps the live revision first (preserving the object) and then
    /// answers `Conflict`, so CAS retry loops can be exercised.
    fail_update_at: AtomicUsize,
    updates_seen: AtomicUsize,
    gets: AtomicUsize,
    updates: AtomicUsize,
    deletes: AtomicUsize,
    update_revisions: Mutex<Vec<Option<u64>>>,
    delete_revisions: Mutex<Vec<Option<u64>>>,
    /// The removed object (`prev`) of every successful inner delete, in
    /// call order -- what the emitted DELETE event carries.
    deleted_prev: Mutex<Vec<Value>>,
    /// When set, every `update` drops the Orphan propagation annotation from
    /// the value before storing it (simulates a backend that loses the
    /// marker: the write-side verification must catch it).
    strip_marker_on_update: AtomicBool,
    /// 1-based ordinal of the `update` call that DELETES the object first
    /// and then answers `NotFound` (0 = none): a concurrent delete winning
    /// the race between the read and a stamp / marker write.
    update_deletes_at: AtomicUsize,
}

impl DeleteFaultBackend {
    pub fn new(inner: Arc<dyn StorageBackend>, delete_faults: usize, fault: DeleteFault) -> Self {
        Self {
            inner,
            delete_faults: AtomicUsize::new(delete_faults),
            fault: Mutex::new(fault),
            fail_update_at: AtomicUsize::new(0),
            updates_seen: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
            updates: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            update_revisions: Mutex::new(Vec::new()),
            delete_revisions: Mutex::new(Vec::new()),
            deleted_prev: Mutex::new(Vec::new()),
            strip_marker_on_update: AtomicBool::new(false),
            update_deletes_at: AtomicUsize::new(0),
        }
    }

    /// Clear the counters/records and arm a new delete fault.
    pub fn reset(&self, delete_faults: usize, fault: DeleteFault) {
        self.delete_faults.store(delete_faults, Ordering::SeqCst);
        *self.fault.lock().unwrap() = fault;
        self.fail_update_at.store(0, Ordering::SeqCst);
        self.updates_seen.store(0, Ordering::SeqCst);
        self.gets.store(0, Ordering::SeqCst);
        self.updates.store(0, Ordering::SeqCst);
        self.deletes.store(0, Ordering::SeqCst);
        self.update_revisions.lock().unwrap().clear();
        self.delete_revisions.lock().unwrap().clear();
        self.deleted_prev.lock().unwrap().clear();
        self.strip_marker_on_update.store(false, Ordering::SeqCst);
        self.update_deletes_at.store(0, Ordering::SeqCst);
    }

    /// Make the Nth (1-based) `update` call delete the object and answer
    /// `NotFound` (a concurrent delete wins the race).
    pub fn update_deletes_at(&self, ordinal: usize) {
        self.update_deletes_at.store(ordinal, Ordering::SeqCst);
    }

    /// Make every subsequent `update` drop the Orphan marker annotation.
    pub fn strip_marker_on_update(&self) {
        self.strip_marker_on_update.store(true, Ordering::SeqCst);
    }

    /// The removed object of every successful `delete`, in call order.
    pub fn deleted_prev(&self) -> Vec<Value> {
        self.deleted_prev.lock().unwrap().clone()
    }

    /// Fail the Nth (1-based) `update` call with a revision-bumping
    /// `Conflict` (rollbacks/reconciles must re-read and retry).
    pub fn fail_update_at(&self, ordinal: usize) {
        self.fail_update_at.store(ordinal, Ordering::SeqCst);
    }

    /// `(gets, updates, deletes)` since the last reset.
    pub fn counts(&self) -> (usize, usize, usize) {
        (
            self.gets.load(Ordering::SeqCst),
            self.updates.load(Ordering::SeqCst),
            self.deletes.load(Ordering::SeqCst),
        )
    }

    /// CAS revisions passed to `update`, in call order.
    pub fn update_revisions(&self) -> Vec<Option<u64>> {
        self.update_revisions.lock().unwrap().clone()
    }

    /// CAS revisions passed to `delete`, in call order.
    pub fn delete_revisions(&self) -> Vec<Option<u64>> {
        self.delete_revisions.lock().unwrap().clone()
    }

    /// Read the raw stored blob (no RV projection).
    pub async fn raw(&self, key: &Key) -> Option<Value> {
        self.inner.get(key).await.ok().flatten().map(|e| e.value)
    }

    /// Simulate a LEFTOVER Orphan propagation marker (a rollback that never
    /// got to run, a racing Orphan DELETE still in flight) by writing it
    /// straight into the inner store with a CAS on the live revision. The
    /// marker is server-owned: a client cannot set it through the API (a
    /// PUT/PATCH/apply introducing it is a 400), so the API is bypassed here.
    /// Returns the revision the marker write produced.
    pub async fn plant_marker(&self, key: &Key) -> u64 {
        let entry = self
            .inner
            .get(key)
            .await
            .expect("backend read")
            .expect("object present");
        let mut value = entry.value;
        value["metadata"]["annotations"]["init-pro.io/deletion-propagation"] = json!("Orphan");
        self.inner
            .update(key, value, Some(entry.mod_revision))
            .await
            .expect("marker write")
            .mod_revision
    }
}

impl StorageBackend for DeleteFaultBackend {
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
        self.update_revisions.lock().unwrap().push(if_revision);
        let ordinal = self.updates_seen.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            if ordinal == self.update_deletes_at.load(Ordering::SeqCst) {
                let _ = self.inner.delete(key, None).await;
                return Err(storage::StorageError::NotFound { key: key.as_path() });
            }
            if ordinal == self.fail_update_at.load(Ordering::SeqCst) {
                // Concurrent writer bumps the revision, preserving the value.
                if let Ok(Some(entry)) = self.inner.get(key).await {
                    let _ = self
                        .inner
                        .update(key, entry.value.clone(), Some(entry.mod_revision))
                        .await;
                }
                return Err(storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: if_revision,
                    have: None,
                });
            }
            let mut value = value;
            if self.strip_marker_on_update.load(Ordering::SeqCst) {
                if let Some(annotations) = value
                    .pointer_mut("/metadata/annotations")
                    .and_then(Value::as_object_mut)
                {
                    annotations.remove("init-pro.io/deletion-propagation");
                }
            }
            self.inner.update(key, value, if_revision).await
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
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.delete_revisions.lock().unwrap().push(if_revision);
        Box::pin(async move {
            if self.delete_faults.load(Ordering::SeqCst) == 0 {
                let removed = self.inner.delete(key, if_revision).await;
                if let Ok(Some(entry)) = &removed {
                    self.deleted_prev.lock().unwrap().push(entry.value.clone());
                }
                return removed;
            }
            self.delete_faults.fetch_sub(1, Ordering::SeqCst);
            let fault = *self.fault.lock().unwrap();
            if matches!(
                fault,
                DeleteFault::Refinalize | DeleteFault::Bump | DeleteFault::MarkOrphan
            ) {
                if let Ok(Some(entry)) = self.inner.get(key).await {
                    let mut v = entry.value;
                    if fault == DeleteFault::Refinalize {
                        v["metadata"]["finalizers"] = json!(["re-added"]);
                    }
                    if fault == DeleteFault::MarkOrphan {
                        v["metadata"]["annotations"]["init-pro.io/deletion-propagation"] =
                            json!("Orphan");
                    }
                    let _ = self.inner.update(key, v, Some(entry.mod_revision)).await;
                }
            }
            if fault == DeleteFault::Vanish {
                let _ = self.inner.delete(key, None).await;
                return Ok(None);
            }
            if fault == DeleteFault::Backend {
                return Err(storage::StorageError::Backend(
                    "injected delete failure".to_string(),
                ));
            }
            Err(storage::StorageError::Conflict {
                key: key.as_path(),
                expected: if_revision,
                have: None,
            })
        })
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
