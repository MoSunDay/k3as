//! Storage-backed [`Client`] (T3.1a, decision **Q19**).
//!
//! v1 controllers run in the same process as the apiserver and share its
//! `Arc<dyn StorageBackend>`; this trait is the seam where an HTTP-backed
//! client (T3.4, HA / out-of-process controllers) slots in later. Every
//! returned object carries `metadata.resourceVersion` (projected from the
//! store's `mod_revision`, the k8s resourceVersion) and
//! `metadata.namespace` for namespaced keys, mirroring the apiserver's
//! `state.rs` wire projection.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use storage::{Key, KeyPrefix, StorageBackend, StoredEntry, Watch};

use crate::error::ControllerError;

/// Zero-copy read view returned by [`Client::list_shared_entries`].
///
/// On [`StorageClient`] this borrows `Arc<StoredEntry>` directly from the
/// storage cache with zero `serde_json::Value::clone()` and zero string
/// formatting of `metadata.resourceVersion`; mock `Client` doubles inherit the
/// default `list()` fallback via [`SharedEntry::Owned`].
pub enum SharedEntry {
    Stored {
        entry: Arc<StoredEntry>,
        is_grouped: bool,
    },
    Owned(Value),
}

impl SharedEntry {
    pub fn value(&self) -> &Value {
        match self {
            Self::Stored { entry, .. } => &entry.value,
            Self::Owned(v) => v,
        }
    }

    /// Namespace projected from the storage key path first (matching
    /// `StorageClient::project_ref`), falling back to `metadata.namespace`.
    pub fn namespace(&self) -> Option<&str> {
        match self {
            Self::Stored { entry, is_grouped } => namespace_slice_of_path(&entry.key, *is_grouped)
                .or_else(|| crate::object::namespace(&entry.value)),
            Self::Owned(v) => crate::object::namespace(v),
        }
    }

    /// Authoritative CAS revision (`entry.mod_revision` directly on `Stored`,
    /// or `metadata.resourceVersion` on `Owned` so fail-closed missing-RV
    /// checks stay intact for test doubles).
    pub fn resource_version(&self) -> Option<u64> {
        match self {
            Self::Stored { entry, .. } => Some(entry.mod_revision),
            Self::Owned(v) => crate::object::resource_version(v),
        }
    }
}

/// Zero-allocation namespace slice extraction for `/registry/[g/]r/[ns/]name`.
pub(crate) fn namespace_slice_of_path(path: &str, is_grouped: bool) -> Option<&str> {
    let mut it = path
        .strip_prefix("/registry/")
        .unwrap_or(path)
        .split('/')
        .filter(|s| !s.is_empty());
    if is_grouped {
        it.next()?;
    }
    let _resource = it.next()?;
    let ns = it.next()?;
    let _name = it.next()?;
    if it.next().is_some() {
        return None;
    }
    Some(ns)
}

/// Read/write/watch surface consumed by informers and reconcilers.
#[async_trait]
pub trait Client: Send + Sync {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError>;
    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError>;
    async fn create(&self, key: &Key, value: Value) -> Result<Value, ControllerError>;
    async fn update(
        &self,
        key: &Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Result<Value, ControllerError>;
    async fn delete(&self, key: &Key) -> Result<(), ControllerError>;
    /// Delete `key` only while its live `mod_revision` still equals `rv`
    /// (the `metadata.resourceVersion` a LIST handed out), i.e. the
    /// compare-and-delete the garbage collector builds on (Q20).
    ///
    /// Backed by `StorageBackend::delete(key, Some(rv))`: a revision
    /// mismatch surfaces as [`ControllerError::is_conflict`] (the object
    /// changed since it was listed -- the caller must re-list and decide
    /// again, NEVER retry blind), an absent key is a benign `Ok(())` (the
    /// store answers `Ok(None)`), and a backend failure propagates. Blind
    /// [`delete`](Self::delete) stays reserved for callers that already own
    /// the decision (namespace drain, history retention, reconcilers).
    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError>;
    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<u64>,
    ) -> Result<Watch, ControllerError>;

    /// The store's highest assigned cluster revision -- the re-WATCH floor
    /// the informer derives from every LIST (T3.1a).
    ///
    /// Read it BEFORE the LIST, the same ordering the router's
    /// `endpoints_watch.rs` service-plane reflector uses: every write the
    /// LIST can observe was assigned at or below it, so a watch starting at
    /// `rev + 1` cannot skip a write the LIST missed. Without that floor a
    /// silent prefix keeps re-watching from its own stale max RV, and once
    /// history compaction moves the watermark past it every watch answers
    /// `StorageError::Compacted` (etcd `ErrCompacted` / upstream 410 Gone)
    /// while the re-LIST recomputes the same start -- an unbounded spin.
    ///
    /// * `Ok(Some(rev))` -- the cluster revision.
    /// * `Ok(None)` -- this client cannot provide one (a hand-rolled test
    ///   double); the informer falls back to the prefix's own max RV, i.e.
    ///   the historical behaviour.
    /// * `Err` -- a real backend failure; the informer keeps its existing
    ///   bounded A6 backoff and retries.
    async fn current_revision(&self) -> Result<Option<u64>, ControllerError> {
        Ok(None)
    }

    /// Atomic LIST + snapshot cluster revision (closes the LIST -> WATCH gap
    /// without a separate `current_revision()` call when the backend supports it).
    async fn list_with_revision(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<(Vec<Value>, Option<u64>), ControllerError> {
        let rev = self.current_revision().await?;
        let items = self.list(prefix).await?;
        Ok((items, rev))
    }

    /// Zero-copy read-only LIST for scanners such as `gc::sweep` (09-3, B39).
    async fn list_shared_entries(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<Vec<SharedEntry>, ControllerError> {
        Ok(self
            .list(prefix)
            .await?
            .into_iter()
            .map(SharedEntry::Owned)
            .collect())
    }
}

/// In-process client over a shared storage backend (Q19).
#[derive(Clone)]
pub struct StorageClient {
    store: Arc<dyn StorageBackend>,
}

impl StorageClient {
    pub fn new(store: Arc<dyn StorageBackend>) -> Self {
        Self { store }
    }

    /// Project a stored entry onto the k8s wire shape: resourceVersion from
    /// `mod_revision`, namespace from the key path.
    fn project(entry: StoredEntry, namespace: Option<String>) -> Value {
        let mut v = entry.value;
        set_resource_version(&mut v, entry.mod_revision);
        if let Some(ns) = namespace {
            set_namespace(&mut v, &ns);
        }
        v
    }

    fn project_ref(entry: &StoredEntry, namespace: Option<String>) -> Value {
        let mut v = entry.value.clone();
        set_resource_version(&mut v, entry.mod_revision);
        if let Some(ns) = namespace {
            set_namespace(&mut v, &ns);
        }
        v
    }
}

/// Recover the namespace segment of a `/registry/[g/]r/[ns/]name` path.
/// `group` disambiguates the 4-segment cluster-vs-namespaced case.
pub(crate) fn namespace_of_path(path: &str, group: &str) -> Option<String> {
    let mut segs: Vec<&str> = path
        .strip_prefix("/registry/")
        .unwrap_or(path)
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if !group.is_empty() {
        if segs.is_empty() {
            return None;
        }
        segs.remove(0);
    }
    match segs.len() {
        3 => Some(segs[1].to_string()),
        _ => None,
    }
}

/// Set `metadata.resourceVersion` (local copy of the apiserver helper).
fn set_resource_version(value: &mut Value, mod_revision: u64) {
    if let Some(obj) = value.as_object_mut() {
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(m) = meta.as_object_mut() {
            m.insert(
                "resourceVersion".into(),
                Value::String(mod_revision.to_string()),
            );
        }
    }
}

/// Set `metadata.namespace` (local copy of the apiserver helper).
pub(crate) fn set_namespace(value: &mut Value, namespace: &str) {
    if let Some(obj) = value.as_object_mut() {
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(m) = meta.as_object_mut() {
            m.insert("namespace".into(), Value::String(namespace.to_string()));
        }
    }
}

#[async_trait]
impl Client for StorageClient {
    async fn list_shared_entries(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<Vec<SharedEntry>, ControllerError> {
        let entries = self.store.list_shared_unordered(prefix).await?;
        let is_grouped = !prefix.group.is_empty();
        Ok(entries
            .into_iter()
            .map(|entry| SharedEntry::Stored { entry, is_grouped })
            .collect())
    }

    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        let (entries, _) = self.store.list_shared_with_revision(prefix).await?;
        Ok(entries
            .into_iter()
            .map(|e| {
                let ns = namespace_of_path(&e.key, &prefix.group);
                StorageClient::project_ref(&e, ns)
            })
            .collect())
    }

    async fn list_with_revision(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<(Vec<Value>, Option<u64>), ControllerError> {
        let (entries, rev) = self.store.list_shared_with_revision(prefix).await?;
        let items = entries
            .into_iter()
            .map(|e| {
                let ns = namespace_of_path(&e.key, &prefix.group);
                StorageClient::project_ref(&e, ns)
            })
            .collect();
        Ok((items, Some(rev)))
    }

    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError> {
        let ns = (!key.namespace.is_empty()).then(|| key.namespace.clone());
        Ok(self
            .store
            .get(key)
            .await?
            .map(|e| StorageClient::project(e, ns)))
    }

    async fn create(&self, key: &Key, value: Value) -> Result<Value, ControllerError> {
        // Upstream parity (T4.2 Scope C): the apiserver stamps
        // `metadata.uid` on REST creates; controller-side direct storage
        // writes must too, or ownerReferences/log dirs see empty uids.
        let value = ensure_uid(value);
        let entry = self.store.create(key, value).await?;
        let ns = (!key.namespace.is_empty()).then(|| key.namespace.clone());
        Ok(StorageClient::project(entry, ns))
    }

    async fn update(
        &self,
        key: &Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Result<Value, ControllerError> {
        let entry = self.store.update(key, value, if_revision).await?;
        let ns = (!key.namespace.is_empty()).then(|| key.namespace.clone());
        Ok(StorageClient::project(entry, ns))
    }

    async fn delete(&self, key: &Key) -> Result<(), ControllerError> {
        self.store.delete(key, None).await?;
        Ok(())
    }

    /// Compare-and-delete: the revision the sweep listed is the CAS base,
    /// so a dependent that changed since the LIST is left for the next pass
    /// (`StorageError::Conflict`); an absent key is a benign no-op.
    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError> {
        self.store.delete(key, Some(rv)).await?;
        Ok(())
    }

    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<u64>,
    ) -> Result<Watch, ControllerError> {
        Ok(self.store.watch(prefix, start_revision).await?)
    }

    /// Straight passthrough: `StorageBackend::current_revision` already owns
    /// the monotonic cluster revision (T2.2), so no backend semantics move.
    async fn current_revision(&self) -> Result<Option<u64>, ControllerError> {
        Ok(Some(self.store.current_revision().await?))
    }
}

/// Stamp `metadata.uid` when absent/empty (upstream assigns UUIDs on every
/// object creation). Leaves an explicitly provided non-empty uid untouched.
pub(crate) fn ensure_uid(mut v: Value) -> Value {
    if crate::id::uid_is_blank(v.pointer("/metadata/uid"))
        && v.get("metadata")
            .map(serde_json::Value::is_object)
            .unwrap_or(false)
    {
        if let Some(m) = v.get_mut("metadata") {
            m["uid"] = Value::String(crate::id::new_uid());
        }
    }
    v
}

#[tokio::test]
async fn create_stamps_metadata_uid_when_absent() {
    // T4.2 Scope C: controller-side direct storage creates must carry the
    // upstream-assigned metadata.uid too (pod log dirs + ownerReferences
    // key off it). Explicit non-empty uids are left untouched.
    use crate::client::{Client, StorageClient};
    let client = StorageClient::new(std::sync::Arc::new(storage::EmbeddedStorage::new()));
    let key = storage::Key::new("", "pods", "default", "p1");
    client
        .create(
            &key,
            serde_json::json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "p1", "namespace": "default"},
                "spec": {}
            }),
        )
        .await
        .unwrap();
    let got = client.get(&key).await.unwrap().unwrap();
    assert_eq!(
        got.pointer("/metadata/uid")
            .and_then(|u| u.as_str())
            .map(str::len),
        Some(36)
    );

    let key2 = storage::Key::new("", "pods", "default", "p2");
    client
        .create(
            &key2,
            serde_json::json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "p2", "namespace": "default", "uid": "mine"},
                "spec": {}
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        client
            .get(&key2)
            .await
            .unwrap()
            .unwrap()
            .pointer("/metadata/uid")
            .cloned(),
        Some(serde_json::Value::String("mine".into()))
    );
}
