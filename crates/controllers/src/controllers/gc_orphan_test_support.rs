//! Shared fixtures for the GC orphan-intent regression modules
//! (`gc_orphan_tests`, `gc_orphan_intent_tests`, `gc_claims_tests`,
//! `gc_claim_leak_tests`; T3.1b, Q20): real `EmbeddedStorage` +
//! `StorageClient` builders, a Deployment-owned ReplicaSet factory, a
//! [`Client`] double that injects ONE CAS conflict, and the test-only
//! accessors of [`OrphanIntents`]. Test-only; no production code may depend
//! on it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StoredEntry, Watch, WatchEvent};

use super::gc::ORPHAN_ANNOTATION;
use super::gc_intents::OrphanIntents;
use super::Caches;
use crate::client::{Client, StorageClient};
use crate::error::ControllerError;
use crate::object::controller_of;

pub(crate) const NS: &str = "default";

/// Poll `cond` until true, panicking after `ms` (no fixed windows). Fully
/// qualified paths: `macro_rules!` resolves item paths at the expansion
/// site, so the macro must not depend on the caller's imports.
macro_rules! eventually {
    ($ms:expr, $cond:expr) => {{
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis($ms);
        loop {
            if $cond.await {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for condition"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }};
}
pub(crate) use eventually;

pub(crate) fn key(resource: &str, name: &str) -> Key {
    Key::new("apps", resource, NS, name)
}

/// The object an Orphan-propagation DELETE hands to the GC: the stored
/// owner carrying the apiserver's propagation marker (Q20).
pub(crate) fn deleted_owner(uid: &str) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "web",
            "namespace": NS,
            "uid": uid,
            "annotations": {ORPHAN_ANNOTATION: "Orphan"},
        },
    })
}

/// A ReplicaSet controlled by Deployment `web` (`owner_uid`).
pub(crate) fn owned_rs(name: &str, owner_uid: &str) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "ReplicaSet",
        "metadata": {
            "name": name,
            "namespace": NS,
            "ownerReferences": [{
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": "web",
                "uid": owner_uid,
                "controller": true,
            }],
        },
    })
}

/// A cached Deployment `web` with `uid` (what an owner informer would have
/// applied after a LIST).
pub(crate) fn live_owner_event(uid: &str) -> WatchEvent {
    WatchEvent::Put(Arc::new(StoredEntry {
        key: "/registry/apps/deployments/default/web".into(),
        value: json!({
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": NS, "uid": uid},
        }),
        create_revision: 1,
        mod_revision: 1,
        version: 1,
    }))
}

pub(crate) fn storage_client() -> Arc<dyn Client> {
    Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())))
}

/// A cache set whose reflector-backed owner stores have LISTed.
pub(crate) fn synced_caches() -> Arc<Caches> {
    let caches = Arc::new(Caches::new());
    caches.mark_all_synced();
    caches
}

pub(crate) async fn seed_rs(client: &dyn Client, name: &str, owner_uid: &str) -> Key {
    let k = key("replicasets", name);
    client.create(&k, owned_rs(name, owner_uid)).await.unwrap();
    k
}

pub(crate) async fn alive(client: &dyn Client, k: &Key) -> bool {
    client.get(k).await.unwrap().is_some()
}

/// Still carries a controller ownerReference?
pub(crate) async fn still_controlled(client: &dyn Client, k: &Key) -> bool {
    client
        .get(k)
        .await
        .unwrap()
        .is_some_and(|o| controller_of(&o).is_some())
}

/// [`Client`] double that fails the FIRST `update` with an injected CAS
/// conflict (one shot: `compare_exchange(1, 0)`), then delegates everything
/// to a real `StorageClient` -- the "someone else patched this dependent
/// first" shape the orphan pass has to isolate per dependent.
pub(crate) struct ConflictOnce {
    inner: StorageClient,
    conflicts_left: AtomicUsize,
}

impl ConflictOnce {
    pub(crate) fn new() -> Self {
        Self {
            inner: StorageClient::new(Arc::new(EmbeddedStorage::new())),
            conflicts_left: AtomicUsize::new(1),
        }
    }

    fn take_conflict(&self) -> bool {
        self.conflicts_left
            .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

#[async_trait]
impl Client for ConflictOnce {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.inner.list(prefix).await
    }

    async fn get(&self, k: &Key) -> Result<Option<Value>, ControllerError> {
        self.inner.get(k).await
    }

    async fn create(&self, k: &Key, value: Value) -> Result<Value, ControllerError> {
        self.inner.create(k, value).await
    }

    async fn update(
        &self,
        k: &Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Result<Value, ControllerError> {
        if self.take_conflict() {
            return Err(ControllerError::Conflict(format!(
                "injected CAS conflict on {}",
                k.as_path()
            )));
        }
        self.inner.update(k, value, if_revision).await
    }

    async fn delete(&self, k: &Key) -> Result<(), ControllerError> {
        self.inner.delete(k).await
    }
    async fn delete_if_revision(&self, k: &Key, rv: u64) -> Result<(), ControllerError> {
        self.inner.delete_if_revision(k, rv).await
    }

    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<u64>,
    ) -> Result<Watch, ControllerError> {
        self.inner.watch(prefix, start_revision).await
    }
}

/// Test-only accessors of the registry (kept out of `gc_intents` so the
/// production module stays within its line budget): no intent pending, live
/// claim count (no claim may leak), and `prune_stale` with a fresh token
/// (production passes the token it took BEFORE judging).
#[cfg(test)]
impl OrphanIntents {
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().intents.is_empty()
    }

    pub(crate) fn claims(&self) -> usize {
        self.lock().claims.len()
    }

    pub(crate) fn prune_stale_now(&self, caches: &Caches) {
        let pass = self.begin_pass();
        self.prune_stale(pass, caches);
    }
}
