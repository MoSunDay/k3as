//! Shared-index informer (T3.1a): the LIST -> WATCH reflector loop.
//!
//! Mirrors upstream client-go `sharedIndexInformer`: a full LIST seeds an
//! [`ObjectStore`] cache and fires synthetic initial events (so handlers
//! enqueue every existing object), then a replaying WATCH streams deltas.
//! When the watch closes (`recv() == None`: lag or backend shutdown) the
//! informer re-LISTs from scratch -- the upstream resync path. A6: the
//! re-LIST is paced by [`relist_delay`] (50ms doubling to a 5s cap, reset
//! once a watch proves healthy), so an unreachable apiserver is not
//! hammered by every informer at a fixed 50ms cadence.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::Value;
use storage::{KeyPrefix, StoredEntry, WatchEvent};

use crate::client::{namespace_of_path, set_namespace, Client};
use crate::object::{object_key, resource_version};
use crate::stop::Stop;

/// Consumer of informer events (typically a workqueue enqueue closure).
/// Invoked AFTER [`ObjectStore::apply_event`] (the POST-apply contract:
/// handlers observe the cache already reflecting the event) -- unchanged.
pub type EventHandler = Arc<dyn Fn(&WatchEvent) + Send + Sync>;

/// Synchronous PRE-apply hook for WATCH events (Q20, GC orphan intents):
/// invoked with the normalized event BEFORE [`ObjectStore::apply_event`]
/// touches the cache, so a side effect that must precede a cache removal
/// -- registering the Orphan intent of an owner DELETE -- is in place by
/// the time the owner is absent. Runs inline in the reflector loop, ahead
/// of the POST-apply [`EventHandler`]; workqueue ordering is untouched
/// (only the handler enqueues). Synthesized re-LIST events (initial Puts
/// and the `prev: None` Deletes of keys the LIST no longer returns) do NOT
/// pass through here: they are emitted after the cache swap and carry no
/// deleted object -- the acknowledged process-local boundary.
pub type PreApplyHook = Arc<dyn Fn(&WatchEvent) + Send + Sync>;

/// Thread-safe local cache of one resource's objects, keyed `ns/name`.
///
/// A2 (GC safety): `synced` records whether the reflector completed its
/// initial LIST. A mounted store is fail-closed BY CONSTRUCTION: `new()`
/// starts UNSYNCED and only a reflector's first LIST earns authority. The
/// informer flips the flag off again at every re-list site -- including
/// BEFORE the A6 backoff that follows a closed/lagging watch -- so a
/// disconnected cache is never mistaken for an authoritative one. A plane
/// that is OFF is different again: its store is
/// [`detached`](ObjectStore::detached) (no reflector => unsynced AND
/// unmounted), so it is permanently NON-authoritative (T8.3/Q56).
#[derive(Default)]
struct StoreData {
    items: BTreeMap<String, Arc<Value>>,
    owners: crate::informer_index::OwnerIndex,
}

pub struct ObjectStore {
    data: RwLock<StoreData>,
    synced: AtomicBool,
    /// A2 / T8.3 (Q56): false when NO reflector owns this store. A cache
    /// whose plane is off (`--disable-pipeline` leaves `servicepipelines`
    /// without an informer) never LISTs, so it is unsynced for its whole
    /// lifetime and must not hold the set-wide GC readiness gate closed.
    mounted: AtomicBool,
    /// Monotonic mutation counter bumped on every `replace_all` / `apply_event`
    /// so downstream read caches (e.g. scheduler `SnapshotCache`) can validate
    /// freshness in O(1) without locking or listing the store.
    version: AtomicU64,
}

impl Default for ObjectStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectStore {
    /// A mounted store starts UNSYNCED: authority has to be earned by the
    /// first LIST. Hand-built caches therefore cannot authorize a GC delete
    /// until something deliberately marks them synced.
    pub fn new() -> Self {
        Self {
            data: RwLock::new(StoreData::default()),
            synced: AtomicBool::new(false),
            mounted: AtomicBool::new(true),
            version: AtomicU64::new(0),
        }
    }

    /// A store with NO reflector behind it -- a plane that is off
    /// (T8.3, Q56: `--disable-pipeline`). It never completes a LIST, so
    /// [`has_synced`](Self::has_synced) stays `false` for its lifetime and
    /// [`is_mounted`](Self::is_mounted) reports `false`: readers must treat
    /// its (empty) contents as NON-authoritative rather than as "this owner
    /// kind does not exist". Fail-closed by construction -- a hand-built
    /// cache that nobody LISTs into can never authorize a delete.
    pub fn detached() -> Self {
        Self {
            data: RwLock::new(StoreData::default()),
            synced: AtomicBool::new(false),
            mounted: AtomicBool::new(false),
            version: AtomicU64::new(0),
        }
    }

    /// Attach a reflector (the wiring does this for a plane it runs). The
    /// store still has to earn `synced` through its first LIST.
    pub(crate) fn mount(&self) {
        self.mounted.store(true, Ordering::Release);
    }

    /// True when a reflector owns this store (a disabled plane's cache is
    /// `false` and is excluded from the set-wide readiness conjunction).
    pub fn is_mounted(&self) -> bool {
        self.mounted.load(Ordering::Acquire)
    }

    /// True once the reflector's initial LIST has been applied.
    pub fn has_synced(&self) -> bool {
        self.synced.load(Ordering::Acquire)
    }

    /// Mark the cache as needing a fresh LIST (informer, before re-list).
    pub(crate) fn mark_unsynced(&self) {
        self.synced.store(false, Ordering::Release);
    }

    /// Mark the initial LIST as applied (informer, after `replace_all`).
    pub(crate) fn mark_synced(&self) {
        self.synced.store(true, Ordering::Release);
    }

    pub fn get(&self, namespace: &str, name: &str) -> Option<Arc<Value>> {
        self.data
            .read()
            .unwrap()
            .items
            .get(&format!("{namespace}/{name}"))
            .cloned()
    }

    /// Borrow-key lookup avoiding per-call `format!` allocation in hot loops.
    pub fn get_by_key(&self, key: &str) -> Option<Arc<Value>> {
        self.data.read().unwrap().items.get(key).cloned()
    }

    /// O(1) lookup for cluster-scoped objects (keyed by bare `metadata.name`).
    pub fn get_cluster(&self, name: &str) -> Option<Arc<Value>> {
        self.data.read().unwrap().items.get(name).cloned()
    }

    /// O(owned) zero-clone lookup of children owned by `(namespace, owner_kind, owner_name)`.
    pub fn list_owned(
        &self,
        namespace: &str,
        owner_kind: &str,
        owner_name: &str,
    ) -> Vec<Arc<Value>> {
        let guard = self.data.read().unwrap();
        let Some(keys) = guard.owners.children(namespace, owner_kind, owner_name) else {
            return Vec::new();
        };
        keys.iter()
            .filter_map(|k| guard.items.get(k).cloned())
            .collect()
    }

    /// Populate and mark synced in integration tests/benchmarks.
    pub fn seed_synced_for_test(&self, objs: Vec<(String, Arc<Value>)>) {
        let _ = self.replace_all(objs);
        self.mark_synced();
    }

    /// All objects, optionally filtered to one namespace (key-sorted).
    pub fn list(&self, namespace: Option<&str>) -> Vec<Arc<Value>> {
        let guard = self.data.read().unwrap();
        match namespace {
            Some(ns) => {
                let prefix = format!("{ns}/");
                guard
                    .items
                    .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
                    .take_while(|(k, _)| k.starts_with(prefix.as_str()))
                    .map(|(_, v)| Arc::clone(v))
                    .collect()
            }
            None => guard.items.values().cloned().collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.data.read().unwrap().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Monotonic mutation counter incremented on every store update.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Swap the whole map (re-LIST); returns the keys REMOVED so the caller
    /// can synthesize Delete events for them.
    pub(crate) fn replace_all(&self, objs: Vec<(String, Arc<Value>)>) -> Vec<String> {
        let new: BTreeMap<String, Arc<Value>> = objs.into_iter().collect();
        let mut guard = self.data.write().unwrap();
        let removed: Vec<String> = guard
            .items
            .keys()
            .filter(|k| !new.contains_key(*k))
            .cloned()
            .collect();
        let data = &mut *guard;
        data.items = new;
        data.owners.rebuild(&data.items);
        drop(guard);
        self.version.fetch_add(1, Ordering::Release);
        removed
    }

    /// Apply one watch event to the cache (idempotent). Put events are
    /// re-projected with `metadata.resourceVersion = mod_revision` so cache
    /// readers can CAS against the same revision the writer observed (raw
    /// stored payloads do not carry it).
    pub fn apply_event(&self, ev: &WatchEvent) {
        match ev {
            WatchEvent::Put(e) => {
                let mut value = e.value.clone();
                if let Some(meta) = value.get_mut("metadata").and_then(|m| m.as_object_mut()) {
                    meta.insert(
                        "resourceVersion".to_string(),
                        Value::String(e.mod_revision.to_string()),
                    );
                }
                let k = object_key(&value);
                let arc = Arc::new(value);
                let mut guard = self.data.write().unwrap();
                guard.owners.upsert(&k, &arc);
                guard.items.insert(k, arc);
                drop(guard);
                self.version.fetch_add(1, Ordering::Release);
            }
            WatchEvent::Delete { key, prev, .. } => {
                let k = prev
                    .as_ref()
                    .map(|p| object_key(&p.value))
                    .unwrap_or_else(|| key_from_path(key));
                let mut guard = self.data.write().unwrap();
                if guard.items.remove(&k).is_some() {
                    guard.owners.remove(&k);
                } else if prev.is_none() {
                    if let Some((_, bare)) = k.rsplit_once('/') {
                        if guard.items.remove(bare).is_some() {
                            guard.owners.remove(bare);
                        }
                    }
                }
                drop(guard);
                self.version.fetch_add(1, Ordering::Release);
            }
        }
    }
}

/// Derive `ns/name` from a storage path as a last resort (no prev object on
/// a synthetic delete). Caveat: for cluster-scoped paths this returns
/// `resource/name`; v1 controllers only inform on namespaced resources.
pub fn key_from_path(path: &str) -> String {
    let segs: Vec<&str> = path
        .strip_prefix("/registry/")
        .unwrap_or(path)
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match segs.len() {
        0 => String::new(),
        1 => segs[0].to_string(),
        n => format!("{}/{}", segs[n - 2], segs[n - 1]),
    }
}

/// The `ns/name` key of the object an event refers to.
pub fn event_object_key(ev: &WatchEvent) -> Option<String> {
    match ev {
        WatchEvent::Put(e) => Some(object_key(&e.value)),
        WatchEvent::Delete { prev, key, .. } => Some(match prev {
            Some(p) => object_key(&p.value),
            None => key_from_path(key),
        }),
    }
}

/// Defensive payload normalization: a writer that omits
/// `metadata.namespace` (an apiserver replace path did before the URI
/// defaulting landed) would otherwise upsert the cache under a bare `name`
/// key while the real `ns/name` entry goes stale forever -- the reconcile
/// then no-ops against the zombie object. Keying from the authoritative
/// storage path (group-aware) closes the class for every writer.
fn normalize_event_namespace(ev: WatchEvent, prefix: &KeyPrefix) -> WatchEvent {
    match ev {
        WatchEvent::Put(e) => {
            let has_ns = e
                .value
                .pointer("/metadata/namespace")
                .and_then(Value::as_str)
                .is_some_and(|ns| !ns.is_empty());
            if has_ns {
                return WatchEvent::Put(e);
            }
            let Some(ns) = namespace_of_path(&e.key, &prefix.group) else {
                return WatchEvent::Put(e); // cluster-scoped path shape
            };
            let mut value = e.value.clone();
            set_namespace(&mut value, &ns);
            WatchEvent::Put(Arc::new(StoredEntry {
                key: e.key.clone(),
                value,
                create_revision: e.create_revision,
                mod_revision: e.mod_revision,
                version: e.version,
            }))
        }
        other => other,
    }
}

/// The object an event refers to (the new value, or the deleted one).
pub fn event_object(ev: &WatchEvent) -> Option<Value> {
    match ev {
        WatchEvent::Put(e) => Some(e.value.clone()),
        WatchEvent::Delete { prev, .. } => prev.as_ref().map(|p| p.value.clone()),
    }
}

/// One reflector over a collection prefix.
pub struct Informer {
    prefix: KeyPrefix,
}

impl Informer {
    pub fn new(prefix: KeyPrefix) -> Self {
        Self { prefix }
    }

    /// Run the LIST -> WATCH loop until `stop` fires.
    pub async fn run(
        &self,
        client: Arc<dyn Client>,
        store: Arc<ObjectStore>,
        handler: EventHandler,
        stop: Stop,
    ) {
        self.run_with_pre_apply(client, store, None, handler, stop)
            .await;
    }

    /// [`run`](Self::run) with a synchronous [`PreApplyHook`] for watch
    /// events: `pre_apply(&ev)` -> `store.apply_event(&ev)` -> `handler(&ev)`,
    /// no await in between, so the hook's side effects are visible to every
    /// reader of the cache (and to the handler) once the event is applied.
    pub async fn run_with_pre_apply(
        &self,
        client: Arc<dyn Client>,
        store: Arc<ObjectStore>,
        pre_apply: Option<PreApplyHook>,
        handler: EventHandler,
        stop: Stop,
    ) {
        // A6: consecutive failed attempts drive the re-LIST pacing below.
        let mut failures = 0u32;
        loop {
            // A2: until this LIST lands, an absent owner means "not yet
            // listed", never "deleted" -- the GC reads this flag. (The
            // store already starts unsynced by construction; this covers the
            // very first poll and any store that was marked synced by hand.
            // `relist_backoff` below drops authority again BEFORE every
            // backoff, closing the disconnected window during the pause.)
            store.mark_unsynced();
            // Read the cluster revision BEFORE the LIST (the router's
            // `endpoints_watch.rs` ordering): every write the LIST can
            // observe was assigned at or below it, so the re-WATCH start
            // derived from it cannot skip a write the LIST missed. Without
            // this floor a silent prefix would re-watch from its own stale
            // max RV and spin on `Compacted` once the watermark passed it.
            // Phase 1: atomic LIST + cluster revision seeds the cache and
            // closes the LIST -> WATCH seam in a single storage read (B19).
            let (listed, cluster_rev) = tokio::select! {
                _ = stop.cancelled() => return,
                res = client.list_with_revision(&self.prefix) => match res {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::warn!(prefix = %self.prefix.as_path(), error = %e,
                            "informer list failed; retrying");
                        relist_backoff(&store, &stop, &mut failures).await;
                        continue;
                    }
                },
            };
            let mut max_rev = 0u64;
            let mut items = Vec::with_capacity(listed.len());
            for v in listed {
                max_rev = max_rev.max(resource_version(&v).unwrap_or(0));
                items.push((object_key(&v), Arc::new(v)));
            }
            let removed = store.replace_all(items.clone());
            store.mark_synced();
            for (k, v) in &items {
                let ev = WatchEvent::Put(Arc::new(StoredEntry {
                    key: self.synthetic_path(k),
                    value: v.as_ref().clone(),
                    create_revision: 0, // unknown through the Value projection
                    mod_revision: resource_version(v).unwrap_or(0),
                    version: 0,
                }));
                handler(&ev);
            }
            for k in removed {
                let ev = WatchEvent::Delete {
                    key: self.synthetic_path(&k),
                    mod_revision: max_rev.max(1),
                    prev: None,
                };
                handler(&ev);
            }

            // Phase 2: replaying watch. `watch_start` floors the start at the
            // cluster revision read before the LIST (inclusive replay, +1
            // because a watermark folded to "now" compacts `start ==
            // current`); a silent prefix therefore never re-watches from an
            // RV the compaction watermark has already passed, and the
            // LIST -> watch seam is still bridged without losing writes.
            let start = watch_start(max_rev, cluster_rev);
            let mut w = tokio::select! {
                _ = stop.cancelled() => return,
                res = client.watch(&self.prefix, Some(start)) => match res {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::warn!(prefix = %self.prefix.as_path(), error = %e,
                            "informer watch failed; re-listing");
                        relist_backoff(&store, &stop, &mut failures).await;
                        continue;
                    }
                },
            };
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    ev = w.recv() => match ev {
                        Some(ev) => {
                            // A6: a delivered event proves the stream healthy.
                            failures = 0;
                            let ev = normalize_event_namespace(ev, &self.prefix);
                            let rev = ev.revision();
                            // Q20: the pre-apply hook sees the event while the
                            // cache still holds the PRE-event state.
                            if let Some(hook) = &pre_apply {
                                hook(&ev);
                            }
                            store.apply_event(&ev);
                            handler(&ev);
                            max_rev = max_rev.max(rev);
                        }
                        None => {
                            tracing::debug!(prefix = %self.prefix.as_path(),
                                "watch closed (lag or backend shutdown); re-listing");
                            break;
                        }
                    },
                }
            }
            // Pace the re-list by the observed failure count (A6): avoids a
            // hot loop on fast closes without hammering a down apiserver.
            relist_backoff(&store, &stop, &mut failures).await;
        }
    }

    /// Storage path for a `ns/name` cache key under this prefix.
    fn synthetic_path(&self, obj_key: &str) -> String {
        match &self.prefix.namespace {
            // Namespaced prefix already ends at the namespace segment.
            Some(_) => format!(
                "{}/{}",
                self.prefix.as_path(),
                obj_key.rsplit('/').next().unwrap_or(obj_key)
            ),
            None => format!("{}/{}", self.prefix.as_path(), obj_key),
        }
    }
}

/// A6: re-LIST backoff -- 50ms doubling per consecutive failure, capped at
/// 5s. Pure so tests can pin it. With ~14 informers x 2 calls each, the old
/// fixed 50ms paced ~560 requests/s against an apiserver that is down.
pub fn relist_delay(failures: u32) -> Duration {
    Duration::from_millis((50u64 << failures.min(7)).min(5_000))
}

/// The re-WATCH start revision after a LIST (T3.1a).
///
/// `max_rev` is the highest object RV the LIST returned under this prefix;
/// `cluster_rev` is the cluster revision read BEFORE the LIST (`None` when
/// the client cannot provide one).
///
/// Why the cluster floor: `max_rev` is a per-prefix high-water mark and says
/// nothing about the rest of the store. A silent prefix therefore keeps
/// re-WATCHing from one fixed old RV; once history compaction advances the
/// watermark past it, every watch answers `StorageError::Compacted` (etcd
/// `ErrCompacted`, upstream 410 Gone), the reflector re-LISTs, recomputes
/// the same `max_rev`, and spins forever -- the A6 backoff only slows the
/// spin down. Flooring at the cluster revision re-anchors every re-LIST to
/// "now", which is always at or above the watermark.
///
/// Why `+ 1`: replay is INCLUSIVE and `since(n)` is compacted whenever
/// `n <= watermark`, so a watermark folded to the current revision
/// (`compaction_plan(current, 0)`) compacts `start == current` by
/// definition. Reading the revision BEFORE the LIST keeps `+ 1` lossless:
/// every write at or below `cluster_rev` happened before the LIST and is
/// already reflected in it, while every later write gets a higher revision
/// and is replayed. `max_rev` still wins when a write landed in this prefix
/// between the revision read and the LIST; that event is replayed once more,
/// which is harmless (handlers are idempotent).
pub(crate) fn watch_start(max_rev: u64, cluster_rev: Option<u64>) -> u64 {
    match cluster_rev {
        Some(rev) => max_rev.max(rev.saturating_add(1)),
        // No cluster revision available (a client without the capability):
        // keep the historical per-prefix start, inclusive.
        None => max_rev,
    }
    .max(1)
}

/// Sleep `d` unless `stop` fires first (shutdown stays responsive).
async fn pause(stop: &Stop, d: Duration) {
    tokio::select! {
        _ = stop.cancelled() => {}
        _ = tokio::time::sleep(d) => {}
    }
}

/// Wait out the current backoff, then count the attempt. The first retry is
/// paced at `relist_delay(0)` and the delay grows only while attempts keep
/// failing.
async fn retry_pause(stop: &Stop, failures: &mut u32) {
    let d = relist_delay(*failures);
    *failures = failures.saturating_add(1);
    pause(stop, d).await;
}

/// Fail-closed ordering (GC authority, A2): a reflector that is about to
/// back off has a disconnected cache -- its contents are stale from the
/// close/lag/failed-write instant. It MUST lose authority BEFORE the backoff
/// starts, not at the top of the next iteration: the A6 pause can last up to
/// 5s, and the GC backstop runs every 2s, so a stale cache would otherwise
/// be read as authoritative while the informer is sleeping. The initial
/// LIST/watch replay path is unchanged (the loop still marks the store
/// unsynced before its first LIST) and the pause itself is untouched.
async fn relist_backoff(store: &ObjectStore, stop: &Stop, failures: &mut u32) {
    store.mark_unsynced();
    retry_pause(stop, failures).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T8.3/Q56 defect regression: a cache with no reflector behind it must
    /// be non-authoritative (unsynced) and must not hold readiness shut.
    #[test]
    fn detached_store_is_never_authoritative() {
        let store = ObjectStore::detached();
        assert!(!store.has_synced(), "a detached cache never LISTs");
        assert!(!store.is_mounted(), "no reflector owns it");
        store.mount();
        assert!(store.is_mounted(), "mounting attaches a plane");
        assert!(
            !store.has_synced(),
            "mounting alone is not authority -- the LIST still has to land"
        );
        store.mark_synced();
        assert!(store.has_synced());
    }

    /// Fail-closed by construction: a mounted store is NOT authoritative
    /// until a reflector's LIST lands. A hand-built cache (tests,
    /// single-purpose stores) must opt in with `mark_synced` to authorize a
    /// GC delete -- an empty cache can no longer read as "every owner is
    /// gone" by default.
    #[test]
    fn new_store_starts_mounted_but_unsynced() {
        let store = ObjectStore::new();
        assert!(
            !store.has_synced(),
            "authority must be earned by the first LIST"
        );
        assert!(store.is_mounted(), "a mounted plane has a reflector");
        store.mark_synced();
        assert!(store.has_synced());
        store.mark_unsynced();
        assert!(!store.has_synced());
        assert!(
            store.is_mounted(),
            "an in-flight LIST is still a mounted plane"
        );
    }

    /// The disconnected-cache ordering: a re-list backoff must drop GC
    /// authority BEFORE it starts sleeping (the pause can last up to 5s and
    /// the backstop sweeps every 2s). `relist_backoff` marks the store
    /// unsynced on its first poll, so a 20ms timeout leaves the store
    /// non-authoritative while the backoff is still pending.
    #[tokio::test]
    async fn relist_backoff_drops_authority_before_the_pause() {
        let store = ObjectStore::new();
        store.mark_synced();
        let stop = Stop::new();
        let mut failures = 0u32;
        let pending = tokio::time::timeout(
            Duration::from_millis(20),
            relist_backoff(&store, &stop, &mut failures),
        )
        .await;
        assert!(pending.is_err(), "the backoff must still be running");
        assert!(
            !store.has_synced(),
            "a disconnected cache must not stay authoritative during backoff"
        );
    }

    /// A6: 50ms base, doubling, capped at 5s (never the old fixed 50ms).
    #[test]
    fn relist_backoff_doubles_to_a_cap() {
        assert_eq!(relist_delay(0), Duration::from_millis(50));
        assert_eq!(relist_delay(1), Duration::from_millis(100));
        assert_eq!(relist_delay(3), Duration::from_millis(400));
        assert_eq!(relist_delay(7), Duration::from_secs(5));
        assert_eq!(relist_delay(10), Duration::from_secs(5));
        assert_eq!(relist_delay(u32::MAX), Duration::from_secs(5));
        // Monotonic across the whole range.
        let mut prev = Duration::ZERO;
        for n in 0..12u32 {
            let d = relist_delay(n);
            assert!(d >= prev, "relist delay must not shrink at {n}");
            prev = d;
        }
    }

    /// Regression (rdb compaction): a silent prefix whose max RV sits below
    /// the compaction watermark must re-WATCH from the cluster revision read
    /// at LIST time, never from its own stale RV.
    #[test]
    fn watch_start_floors_at_the_cluster_revision() {
        // old prefix max RV 1 < watermark 5 < cluster current 10 -> start 11.
        assert_eq!(watch_start(1, Some(10)), 11);
        // Watermark folded to "now" (retain 0): `since(current)` is
        // Compacted by definition, so the start must be current + 1.
        assert_eq!(watch_start(10, Some(10)), 11);
        assert_eq!(watch_start(0, Some(0)), 1);
        // A write that landed in this prefix between the revision read and
        // the LIST keeps the higher per-prefix RV (replayed once more).
        assert_eq!(watch_start(12, Some(10)), 12);
        // Clients without a cluster revision keep the historical start.
        assert_eq!(watch_start(7, None), 7);
        assert_eq!(watch_start(0, None), 1);
        // Saturating: never wraps into a compacted 0.
        assert_eq!(watch_start(5, Some(u64::MAX)), u64::MAX);
        assert_eq!(watch_start(u64::MAX, Some(u64::MAX)), u64::MAX);
    }

    /// A6: the counter is counted AFTER the wait, so the first retry is the
    /// base delay and growth only accumulates while attempts keep failing.
    #[tokio::test]
    async fn retry_pause_counts_after_the_wait() {
        let mut failures = 0u32;
        retry_pause(&Stop::new(), &mut failures).await;
        assert_eq!(failures, 1);
        retry_pause(&Stop::new(), &mut failures).await;
        assert_eq!(failures, 2);
        assert_eq!(relist_delay(failures - 1), Duration::from_millis(100));
    }

    /// A6: shutdown awareness is preserved -- a triggered `Stop` ends the
    /// pace immediately instead of sleeping the whole backoff.
    #[tokio::test]
    async fn pause_returns_as_soon_as_stop_fires() {
        let stop = Stop::new();
        let started = std::time::Instant::now();
        let trigger = {
            let stop = stop.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                stop.trigger();
            })
        };
        pause(&stop, Duration::from_secs(5)).await;
        trigger.await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a triggered Stop must cut the pause short"
        );
    }

    #[test]
    fn synthetic_delete_without_prev_evicts_cluster_scoped_object() {
        let store = ObjectStore::new();
        let ns_entry = storage::StoredEntry {
            key: "/registry/namespaces/ephemeral-ns".into(),
            value: serde_json::json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": "ephemeral-ns" } }),
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        };
        store.apply_event(&WatchEvent::Put(Arc::new(ns_entry)));
        assert!(store.get_cluster("ephemeral-ns").is_some());
        store.apply_event(&WatchEvent::Delete {
            key: "/registry/namespaces/ephemeral-ns".into(),
            prev: None,
            mod_revision: 2,
        });
        assert!(store.get_cluster("ephemeral-ns").is_none());
    }
}
