//! Stale-LIST / compare-and-delete regressions for `gc::sweep` (TODO
//! **T3.1b**, decision **Q20**).
//!
//! The sweep judges a LIST snapshot, but the delete happens later: between
//! the two, the Orphan hand-off may strip a dependent's ownerReference (it
//! is no longer dangling) or a reconciler may rewrite it. A blind delete
//! acted on the stale verdict and destroyed a live dependent; the sweep now
//! compares-and-deletes against the revision IT listed
//! (`Client::delete_if_revision`), so a mismatch is a Conflict and the
//! object is left for the next pass. Pinned here, deterministically (real
//! `EmbeddedStorage`, no informers, no timers):
//!
//! * a stale LIST cannot delete a dependent the orphan pass already
//!   rewrote, while an UNCHANGED truly dangling dependent in the same
//!   snapshot is still collected;
//! * a listed object without a `resourceVersion` is kept (fail closed);
//! * Conflict and NotFound are benign skips; another storage error on one
//!   dependent neither stops the others nor lets the pass prune;
//! * a LIST error on ONE dependent kind skips that kind only -- the other
//!   kinds are still judged, the first error is reported, nothing prunes;
//! * the sweep never issues a blind delete.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{Key, KeyPrefix, StorageError, StoredEntry, Watch, WatchEvent};

use super::gc::{handle_owner_deleted, register_orphan_delete, sweep, DEPENDENT_KINDS};
use super::gc_orphan::identity_of;
use super::gc_orphan_test_support::{
    alive, deleted_owner, still_controlled, storage_client, synced_caches, NS,
};
use crate::client::Client;
use crate::error::ControllerError;

/// How an injected compare-and-delete failure surfaces.
#[derive(Clone, Copy, Debug)]
enum CasFault {
    NotFound,
    Backend,
}

/// [`Client`] double: `list` answers a FIXED snapshot for one prefix (the
/// backstop's stale LIST) while every other call -- including the
/// compare-and-delete -- hits the real storage. Records every delete so the
/// tests can pin "CAS only, never blind".
struct StaleListClient {
    inner: Arc<dyn Client>,
    stale_prefix: KeyPrefix,
    stale: Vec<Value>,
    strip_rv: bool,
    faults: Vec<(Key, CasFault)>,
    blind: AtomicUsize,
    cas: Mutex<Vec<(String, u64)>>,
}

impl StaleListClient {
    fn new(inner: Arc<dyn Client>, stale_prefix: KeyPrefix, stale: Vec<Value>) -> Self {
        Self {
            inner,
            stale_prefix,
            stale,
            strip_rv: false,
            faults: Vec::new(),
            blind: AtomicUsize::new(0),
            cas: Mutex::new(Vec::new()),
        }
    }

    /// Hand the snapshot out WITHOUT `metadata.resourceVersion` (a client
    /// that does not project the store's `mod_revision`).
    fn without_rv(mut self) -> Self {
        self.strip_rv = true;
        self
    }

    fn with_fault(mut self, key: Key, fault: CasFault) -> Self {
        self.faults.push((key, fault));
        self
    }

    fn blind_deletes(&self) -> usize {
        self.blind.load(Ordering::SeqCst)
    }

    fn cas_deletes(&self) -> Vec<(String, u64)> {
        self.cas.lock().expect("cas log poisoned").clone()
    }
}

#[async_trait]
impl Client for StaleListClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        if *prefix != self.stale_prefix {
            return self.inner.list(prefix).await;
        }
        let mut out = self.stale.clone();
        if self.strip_rv {
            for v in &mut out {
                if let Some(m) = v.get_mut("metadata").and_then(Value::as_object_mut) {
                    m.remove("resourceVersion");
                }
            }
        }
        Ok(out)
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
        self.blind.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(key).await
    }
    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError> {
        self.cas
            .lock()
            .expect("cas log poisoned")
            .push((key.as_path(), rv));
        if let Some((_, fault)) = self.faults.iter().find(|(k, _)| k == key) {
            return Err(match fault {
                CasFault::NotFound => {
                    ControllerError::Storage(StorageError::NotFound { key: key.as_path() })
                }
                CasFault::Backend => ControllerError::Internal(format!(
                    "injected delete failure on {}",
                    key.as_path()
                )),
            });
        }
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

/// [`Client`] double: `list` FAILS for exactly one prefix (one dependent
/// kind's storage error) and records every prefix it was asked for, so the
/// test can pin "the pass went on listing the later kinds". Every other call
/// hits the real storage.
struct ListFaultClient {
    inner: Arc<dyn Client>,
    fault: KeyPrefix,
    listed: Mutex<Vec<KeyPrefix>>,
}

impl ListFaultClient {
    fn new(inner: Arc<dyn Client>, fault: KeyPrefix) -> Self {
        Self {
            inner,
            fault,
            listed: Mutex::new(Vec::new()),
        }
    }

    fn listed_kinds(&self) -> usize {
        self.listed.lock().expect("list log poisoned").len()
    }
}

#[async_trait]
impl Client for ListFaultClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.listed
            .lock()
            .expect("list log poisoned")
            .push(prefix.clone());
        if *prefix == self.fault {
            return Err(ControllerError::Storage(StorageError::Backend(format!(
                "injected LIST failure on {}/{}",
                prefix.group, prefix.resource
            ))));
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

fn replicasets() -> KeyPrefix {
    KeyPrefix::new("apps", "replicasets", None)
}

/// A ReplicaSet controlled by Deployment `owner_name` (`owner_uid`).
fn owned_rs(name: &str, owner_name: &str, owner_uid: &str) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "ReplicaSet",
        "metadata": {
            "name": name,
            "namespace": NS,
            "ownerReferences": [{
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": owner_name,
                "uid": owner_uid,
                "controller": true,
            }],
        },
    })
}

async fn seed(client: &dyn Client, name: &str, owner_name: &str, owner_uid: &str) -> Key {
    let k = Key::new("apps", "replicasets", NS, name);
    client
        .create(&k, owned_rs(name, owner_name, owner_uid))
        .await
        .unwrap();
    k
}

/// `metadata.resourceVersion` of `name` inside a LIST snapshot.
fn snapshot_rv<'a>(snapshot: &'a [Value], name: &str) -> (&'a str, u64) {
    let v = snapshot
        .iter()
        .find(|o| o.pointer("/metadata/name").and_then(Value::as_str) == Some(name))
        .expect("object in snapshot");
    let s = v
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .expect("snapshot carries a resourceVersion");
    (s, s.parse().expect("numeric resourceVersion"))
}

/// The reported race, deterministically: the backstop LISTS (both
/// dependents dangling), the Orphan hand-off then strips `web-1`'s
/// ownerReference (bumping its revision) and retires its intent, and the
/// sweep judges the STALE snapshot. The rewritten dependent must survive
/// (CAS Conflict, benign); the unchanged truly dangling one is still
/// collected -- and no blind delete is ever issued.
#[tokio::test]
async fn stale_list_spares_a_rewritten_dependent_and_still_collects_an_unchanged_orphan() {
    let inner = storage_client();
    let caches = synced_caches();
    let orphaned = seed(inner.as_ref(), "web-1", "web", "u-web").await;
    let dangling = seed(inner.as_ref(), "ghost-1", "ghost", "u-ghost").await;

    // The backstop's LIST snapshot: both dangling right now.
    let stale = inner.list(&replicasets()).await.unwrap();
    assert_eq!(stale.len(), 2);
    let (web_rv, web_rv_n) = snapshot_rv(&stale, "web-1");
    let (_, ghost_rv) = snapshot_rv(&stale, "ghost-1");

    // Meanwhile the Orphan hand-off completes for Deployment `web`.
    let owner = deleted_owner("u-web");
    assert!(register_orphan_delete(&caches, &owner));
    handle_owner_deleted(&inner, &caches, &owner).await;
    assert!(caches.orphan_intents.is_empty(), "intent retired");
    assert!(!still_controlled(inner.as_ref(), &orphaned).await);
    let fresh = inner.get(&orphaned).await.unwrap().unwrap();
    assert_ne!(
        fresh
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str),
        Some(web_rv),
        "the orphan patch must have bumped the dependent's revision"
    );

    // The sweep judges the stale snapshot.
    let spy = Arc::new(StaleListClient::new(inner.clone(), replicasets(), stale));
    let client: Arc<dyn Client> = spy.clone();
    sweep(&client, &caches).await.unwrap();

    assert!(
        alive(inner.as_ref(), &orphaned).await,
        "a stale LIST must not delete a dependent the orphan pass rewrote"
    );
    assert!(
        !alive(inner.as_ref(), &dangling).await,
        "an unchanged truly dangling dependent is still collected"
    );
    assert_eq!(spy.blind_deletes(), 0, "never a blind delete");
    assert_eq!(
        spy.cas_deletes(),
        vec![
            (orphaned.as_path(), web_rv_n),
            (dangling.as_path(), ghost_rv)
        ],
        "exactly the listed revisions were used as the CAS base"
    );
}

/// Fail closed: a listed object without a `resourceVersion` has no CAS
/// base, so the sweep keeps it -- it never falls back to a blind delete.
#[tokio::test]
async fn a_listed_dependent_without_a_resource_version_is_kept() {
    let inner = storage_client();
    let caches = synced_caches();
    let rs = seed(inner.as_ref(), "web-1", "web", "u-web").await;
    let stale = inner.list(&replicasets()).await.unwrap();
    let spy = Arc::new(StaleListClient::new(inner.clone(), replicasets(), stale).without_rv());
    let client: Arc<dyn Client> = spy.clone();

    sweep(&client, &caches).await.unwrap();

    assert!(alive(inner.as_ref(), &rs).await, "fail closed: kept");
    assert!(spy.cas_deletes().is_empty(), "no CAS base => no delete");
    assert_eq!(spy.blind_deletes(), 0, "never a blind delete");
    // Control: the same object through an RV-projecting client is reaped.
    sweep(&inner, &caches).await.unwrap();
    assert!(!alive(inner.as_ref(), &rs).await);
}

/// NotFound is a benign skip (the dependent vanished concurrently) and a
/// real storage error on ONE dependent neither stops the others nor lets
/// the pass prune an intent: an incomplete pass reports the first error and
/// leaves the pruning to a complete one.
#[tokio::test]
async fn not_found_is_benign_and_one_storage_error_neither_stops_the_others_nor_lets_the_pass_prune(
) {
    let inner = storage_client();
    let caches = synced_caches();
    let vanished = seed(inner.as_ref(), "web-1", "web", "u-web").await;
    let broken = seed(inner.as_ref(), "web-2", "web", "u-web").await;
    let other = seed(inner.as_ref(), "web-3", "web", "u-web").await;
    let stale = inner.list(&replicasets()).await.unwrap();
    let spy = Arc::new(
        StaleListClient::new(inner.clone(), replicasets(), stale.clone())
            .with_fault(vanished.clone(), CasFault::NotFound)
            .with_fault(broken.clone(), CasFault::Backend),
    );
    let client: Arc<dyn Client> = spy.clone();
    // An intent that protects nothing: only a COMPLETE pass may prune it.
    let unmatched = identity_of(&deleted_owner("u-none")).unwrap();
    caches.orphan_intents.activate(unmatched.clone());

    let err = sweep(&client, &caches)
        .await
        .expect_err("the storage error is reported");
    assert!(!err.is_conflict() && !err.is_not_found(), "class: {err}");
    assert!(
        alive(inner.as_ref(), &vanished).await,
        "NotFound: untouched"
    );
    assert!(alive(inner.as_ref(), &broken).await, "failed delete: kept");
    assert!(
        !alive(inner.as_ref(), &other).await,
        "per-dependent isolation: the others were still judged"
    );
    assert!(
        !caches.orphan_intents.is_empty(),
        "an incomplete pass must not prune"
    );
    assert_eq!(spy.blind_deletes(), 0, "never a blind delete");

    // The next pass (fault-free; the two survivors are unchanged, so their
    // listed revisions are still valid) completes the job and prunes.
    let client: Arc<dyn Client> =
        Arc::new(StaleListClient::new(inner.clone(), replicasets(), stale));
    sweep(&client, &caches).await.unwrap();
    assert!(!alive(inner.as_ref(), &vanished).await);
    assert!(!alive(inner.as_ref(), &broken).await);
    assert!(caches.orphan_intents.is_empty(), "complete pass prunes");
}

/// An Agent child of Workflow `wf` (`uid`) -- the `init-pro.io/agents` kind
/// sits AFTER `argoproj.io/workflows` in the sweep universe.
fn owned_agent(name: &str, wf: &str, uid: &str) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Agent",
        "metadata": {
            "name": name,
            "namespace": NS,
            "ownerReferences": [{
                "kind": "Workflow", "name": wf, "uid": uid, "controller": true,
            }],
        },
        "spec": {"prompt": "p"},
    })
}

/// Per-KIND isolation: a storage LIST error for ONE dependent kind used to
/// abort the WHOLE pass through `?`, so the kinds listed after it went
/// unjudged and the backstop logged the failure at debug. Now the failed
/// kind is skipped (nothing of it judged, nothing deleted), the kinds before
/// AND after it are still judged (collected / kept), the first error is
/// reported, and an incomplete pass still never prunes.
#[tokio::test]
async fn a_list_failure_on_one_kind_skips_it_and_still_judges_the_other_kinds() {
    let inner = storage_client();
    let caches = synced_caches();
    // Judged BEFORE the failed kind: a dangling ReplicaSet is collected.
    let before = seed(inner.as_ref(), "web-1", "web", "u-web").await;
    // The failed kind (`argoproj.io/workflows`): a dangling CronWorkflow
    // child the pass must neither judge nor touch.
    let workflows = KeyPrefix::new("argoproj.io", "workflows", None);
    let unseen = Key::new("argoproj.io", "workflows", NS, "tick-1");
    inner
        .create(
            &unseen,
            json!({
                "apiVersion": "argoproj.io/v1alpha1", "kind": "Workflow",
                "metadata": {"name": "tick-1", "namespace": NS,
                    "ownerReferences": [{"kind": "CronWorkflow", "name": "cron",
                                         "uid": "u-cron", "controller": true}]},
            }),
        )
        .await
        .unwrap();
    // Judged AFTER the failed kind: a dangling Agent is collected, one whose
    // Workflow owner is cached is kept.
    let dangling_agent = Key::new("init-pro.io", "agents", NS, "ask-0");
    inner
        .create(&dangling_agent, owned_agent("ask-0", "ask-wf", "u-wf"))
        .await
        .unwrap();
    let kept_agent = Key::new("init-pro.io", "agents", NS, "live-0");
    inner
        .create(&kept_agent, owned_agent("live-0", "live-wf", "u-live"))
        .await
        .unwrap();
    caches
        .workflows
        .apply_event(&WatchEvent::Put(Arc::new(StoredEntry {
            key: "/registry/argoproj.io/workflows/default/live-wf".into(),
            value: json!({"kind": "Workflow",
                      "metadata": {"name": "live-wf", "namespace": NS, "uid": "u-live"}}),
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        })));
    // An intent that protects nothing: only a COMPLETE pass may prune it.
    caches
        .orphan_intents
        .activate(identity_of(&deleted_owner("u-none")).unwrap());

    let spy = Arc::new(ListFaultClient::new(inner.clone(), workflows));
    let client: Arc<dyn Client> = spy.clone();
    let err = sweep(&client, &caches)
        .await
        .expect_err("the LIST error is reported");
    assert!(
        err.to_string().contains("injected LIST failure"),
        "the first error wins: {err}"
    );
    assert_eq!(
        spy.listed_kinds(),
        DEPENDENT_KINDS.len(),
        "the pass went on listing every kind after the failure"
    );
    assert!(
        !alive(inner.as_ref(), &before).await,
        "a kind listed before the failure was still judged (collected)"
    );
    assert!(
        !alive(inner.as_ref(), &dangling_agent).await,
        "a kind listed after the failure was still judged (collected)"
    );
    assert!(
        alive(inner.as_ref(), &kept_agent).await,
        "a kind listed after the failure was still judged (kept)"
    );
    assert!(
        alive(inner.as_ref(), &unseen).await,
        "the failed kind: nothing judged, nothing deleted"
    );
    assert!(
        !caches.orphan_intents.is_empty(),
        "an incomplete pass must not prune"
    );

    // The next, healthy pass judges the previously failed kind too, and
    // completes -- so it prunes.
    sweep(&inner, &caches).await.unwrap();
    assert!(!alive(inner.as_ref(), &unseen).await, "collected next pass");
    assert!(caches.orphan_intents.is_empty(), "complete pass prunes");
}
