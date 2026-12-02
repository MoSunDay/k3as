//! Shared harness for the RV-less PUT CAS regression (`put_cas_interleave.rs`):
//! a `StorageBackend` wrapper that records every CAS revision passed to
//! `update` and can arm a ONE-SHOT interleave performed on the inner store
//! right BEFORE the next `update` is delegated -- a concurrent writer moving
//! the object between the apiserver's read and its write. The interleave
//! goes straight to the inner store, so the recorded `update_revisions()`
//! trail contains ONLY the apiserver's own writes.
//!
//! `StorageBackend` is declared with `#[async_trait]`; the impl below is the
//! desugared signature the macro would emit (the apiserver crate does not
//! depend on the macro itself, so Cargo.toml / Cargo.lock stay untouched --
//! the `delete_fault_support` precedent).
#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use storage::{Key, KeyPrefix, StorageBackend, StoredEntry, Watch};

/// The concurrent side effect performed on the inner store before the armed
/// `update` is delegated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interleave {
    /// A concurrent DELETE soft-stamps the object (`deletionTimestamp`),
    /// bumping the revision; the data is untouched.
    Stamp,
    /// A concurrent delete + recreate: the key now holds a NEW incarnation
    /// (uid [`RECREATED_UID`], `data.base = "recreated"`).
    Recreate,
    /// A concurrent write that only bumps the revision (value unchanged).
    Bump,
}

/// The uid the `Recreate` interleave stamps on the new incarnation.
pub const RECREATED_UID: &str = "11111111-2222-3333-4444-555555555555";

/// Interleaving wrapper around a real backend.
pub struct InterleaveBackend {
    inner: Arc<dyn StorageBackend>,
    update_revisions: Mutex<Vec<Option<u64>>>,
    armed: Mutex<Option<Interleave>>,
    interleaves: AtomicUsize,
}

impl InterleaveBackend {
    pub fn new(inner: Arc<dyn StorageBackend>) -> Self {
        Self {
            inner,
            update_revisions: Mutex::new(Vec::new()),
            armed: Mutex::new(None),
            interleaves: AtomicUsize::new(0),
        }
    }

    /// Arm a one-shot interleave for the NEXT `update` call.
    pub fn arm(&self, which: Interleave) {
        *self.armed.lock().unwrap() = Some(which);
    }

    /// CAS revisions passed to `update`, in call order (apiserver writes
    /// only -- the interleave itself bypasses the wrapper).
    pub fn update_revisions(&self) -> Vec<Option<u64>> {
        self.update_revisions.lock().unwrap().clone()
    }

    /// How many interleaves were performed.
    pub fn interleaves(&self) -> usize {
        self.interleaves.load(Ordering::SeqCst)
    }

    /// Forget the recorded trail (the armed interleave is kept).
    pub fn reset(&self) {
        self.update_revisions.lock().unwrap().clear();
    }

    /// Read the raw stored blob (no RV projection).
    pub async fn raw(&self, key: &Key) -> Option<Value> {
        self.inner.get(key).await.ok().flatten().map(|e| e.value)
    }

    /// Perform the armed interleave on the inner store (best effort; a
    /// missing object is a no-op).
    async fn interleave(&self, key: &Key, which: Interleave) {
        let Ok(Some(entry)) = self.inner.get(key).await else {
            return;
        };
        match which {
            Interleave::Bump => {
                let _ = self
                    .inner
                    .update(key, entry.value.clone(), Some(entry.mod_revision))
                    .await;
            }
            Interleave::Stamp => {
                let mut v = entry.value;
                v["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:01Z");
                v["metadata"]["deletionGracePeriodSeconds"] = json!(0);
                let _ = self.inner.update(key, v, Some(entry.mod_revision)).await;
            }
            Interleave::Recreate => {
                let _ = self.inner.delete(key, Some(entry.mod_revision)).await;
                let mut v = entry.value;
                v["metadata"]["uid"] = json!(RECREATED_UID);
                v["data"]["base"] = json!("recreated");
                let _ = self.inner.create(key, v).await;
            }
        }
        self.interleaves.fetch_add(1, Ordering::SeqCst);
    }
}

impl StorageBackend for InterleaveBackend {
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
        self.update_revisions.lock().unwrap().push(if_revision);
        let armed = self.armed.lock().unwrap().take();
        Box::pin(async move {
            if let Some(which) = armed {
                self.interleave(key, which).await;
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
