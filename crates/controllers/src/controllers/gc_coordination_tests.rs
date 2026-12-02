//! Sweep <-> Orphan-pass coordination regressions (TODO **T3.1b**, decision
//! **Q20**; static-review issues 1 and 4), driven through `Client` doubles
//! that fire a SYNCHRONOUS hook at the exact await point under test. Real
//! `EmbeddedStorage` underneath; no informers, no timers.
//!
//! * issue 1, realistic ordering -- the pre-apply registration lands AFTER
//!   the sweep took its LIST snapshot (the hook fires when `list` returns)
//!   and BEFORE the owner leaves the cache, or the other way round: the
//!   sweep keeps the dependents and the intent survives `prune_unmatched`;
//! * issue 1, claim detection -- the registration lands while the CAS
//!   delete is in flight (after `authorize_deletion`): the delete claim is
//!   revoked, the pass FAILS with a Conflict and does not prune, and the
//!   owner's remaining dependents are protected from then on;
//! * issue 4 -- the orphan pass never issues a blind (`if_revision: None`)
//!   full-object overwrite: a listed dependent without a resourceVersion is
//!   kept and the pass reports a Conflict (fail closed).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use storage::{Key, KeyPrefix, Watch, WatchEvent};

use super::gc::{register_orphan_delete, sweep};
use super::gc_claims::{ClaimOutcome, DeleteVerdict, DependentKey};
use super::gc_orphan::{identity_of, orphan_pass};
use super::gc_orphan_test_support::{
    alive, deleted_owner, live_owner_event, seed_rs, still_controlled, storage_client,
    synced_caches, NS,
};
use super::Caches;
use crate::client::Client;
use crate::error::ControllerError;

type ListHook = Box<dyn Fn(&KeyPrefix) + Send + Sync>;
type CasHook = Box<dyn Fn(&Key, u64) + Send + Sync>;

/// [`Client`] double over a real store with synchronous hooks at the two
/// await points of a GC pass (`list`, `delete_if_revision`), an RV stripper
/// for the `list` projection, and a record of every `update`'s
/// `if_revision` so "CAS only, never blind" can be pinned.
struct HookClient {
    inner: Arc<dyn Client>,
    on_list: Option<ListHook>,
    on_cas: Option<CasHook>,
    strip_rv: bool,
    updates: Mutex<Vec<(String, Option<u64>)>>,
}

impl HookClient {
    fn new(inner: Arc<dyn Client>) -> Self {
        Self {
            inner,
            on_list: None,
            on_cas: None,
            strip_rv: false,
            updates: Mutex::new(Vec::new()),
        }
    }
    fn on_list(mut self, hook: impl Fn(&KeyPrefix) + Send + Sync + 'static) -> Self {
        self.on_list = Some(Box::new(hook));
        self
    }
    fn on_cas(mut self, hook: impl Fn(&Key, u64) + Send + Sync + 'static) -> Self {
        self.on_cas = Some(Box::new(hook));
        self
    }
    fn strip_rv(mut self) -> Self {
        self.strip_rv = true;
        self
    }
    fn updates(&self) -> Vec<(String, Option<u64>)> {
        self.updates.lock().unwrap().clone()
    }
}

#[async_trait]
impl Client for HookClient {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        let mut listed = self.inner.list(prefix).await?;
        // The hook fires AFTER the snapshot was taken and BEFORE the sweep
        // judges it: whatever it registers is invisible to the early
        // `pending_for` test only if the sweep already passed it -- here it
        // is visible to that test, which is the realistic pre-apply window.
        if let Some(hook) = &self.on_list {
            hook(prefix);
        }
        if self.strip_rv {
            for obj in &mut listed {
                if let Some(meta) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
                    meta.remove("resourceVersion");
                }
            }
        }
        Ok(listed)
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
        self.updates
            .lock()
            .unwrap()
            .push((key.as_path(), if_revision));
        self.inner.update(key, value, if_revision).await
    }
    async fn delete(&self, key: &Key) -> Result<(), ControllerError> {
        self.inner.delete(key).await
    }
    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError> {
        if let Some(hook) = &self.on_cas {
            hook(key, rv);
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

/// What `ObjectStore::apply_event` does with the owner DELETE after the
/// pre-apply hook ran: the owner leaves the cache.
fn remove_owner_from_cache(caches: &Arc<Caches>) {
    caches.deployments.apply_event(&WatchEvent::Delete {
        key: "/registry/apps/deployments/default/web".into(),
        mod_revision: 2,
        prev: None,
    });
}

/// The owner informer's pre-apply instant: the Orphan intent is registered
/// BEFORE `apply_event` removes the owner from the cache.
fn pre_apply_registration(caches: &Arc<Caches>, owner: &Value) {
    assert!(register_orphan_delete(caches, owner));
}

/// Issue 1, realistic ordering: the owner is cached when the sweep LISTS,
/// the registration lands when `list` returns (before the cache removal),
/// and the removal lands before the sweep judges the dependents. The
/// dependents survive, the intent is matched (so `prune_unmatched` spares
/// it), and no delete claim is ever recorded.
#[tokio::test]
async fn a_registration_after_the_list_snapshot_still_protects_the_dependents() {
    let caches = synced_caches();
    caches.deployments.apply_event(&live_owner_event("u-web"));
    let owner = deleted_owner("u-web");
    let hooked = Arc::new({
        let caches = caches.clone();
        let owner = owner.clone();
        HookClient::new(storage_client()).on_list(move |prefix| {
            if prefix.resource == "replicasets" {
                assert!(
                    caches.deployments.get(NS, "web").is_some(),
                    "the owner is still cached at the pre-apply instant"
                );
                pre_apply_registration(&caches, &owner);
                remove_owner_from_cache(&caches);
            }
        })
    });
    let client: Arc<dyn Client> = hooked.clone();
    let rs_a = seed_rs(hooked.as_ref(), "web-1", "u-web").await;
    let rs_b = seed_rs(hooked.as_ref(), "web-2", "u-web").await;

    sweep(&client, &caches).await.unwrap();
    assert!(alive(hooked.as_ref(), &rs_a).await && alive(hooked.as_ref(), &rs_b).await);
    assert!(
        still_controlled(hooked.as_ref(), &rs_a).await,
        "kept, not patched: the orphan pass has not run"
    );
    assert!(
        caches
            .orphan_intents
            .pending_for("Deployment", NS, "web", "u-web")
            .is_some(),
        "a complete pass that matched the intent must not prune it"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "no delete was authorized"
    );
}

/// Issue 1, claim detection: the sweep authorized the delete (no intent,
/// owner absent) and the pre-apply registration lands WHILE the CAS is in
/// flight. The registration revokes the claim, the pass reports a Conflict
/// and must not prune, and the owner's remaining dependents are protected
/// from the next judgment on. The raced dependent itself is gone -- the
/// table detects, it cannot resurrect (documented boundary).
#[tokio::test]
async fn a_registration_during_the_cas_fails_the_pass_and_keeps_the_intent() {
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let hooked = Arc::new({
        let caches = caches.clone();
        let owner = owner.clone();
        let fired = AtomicBool::new(false);
        HookClient::new(storage_client()).on_cas(move |key, _| {
            if key.as_path().ends_with("/web-1") && !fired.swap(true, Ordering::SeqCst) {
                pre_apply_registration(&caches, &owner);
                remove_owner_from_cache(&caches);
            }
        })
    });
    let client: Arc<dyn Client> = hooked.clone();
    let rs_a = seed_rs(hooked.as_ref(), "web-1", "u-web").await;
    let rs_b = seed_rs(hooked.as_ref(), "web-2", "u-web").await;

    let err = sweep(&client, &caches).await.unwrap_err();
    assert!(err.is_conflict(), "the raced delete fails the pass: {err}");
    assert!(
        !alive(hooked.as_ref(), &rs_a).await,
        "detected, not prevented"
    );
    assert!(
        alive(hooked.as_ref(), &rs_b).await,
        "later dependents are protected"
    );
    assert!(
        caches
            .orphan_intents
            .pending_for("Deployment", NS, "web", "u-web")
            .is_some(),
        "a failed pass never prunes"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "the revoked claim was retired"
    );
    // The next pass judges with the intent in place: nothing else is reaped.
    sweep(&client, &caches).await.unwrap();
    assert!(alive(hooked.as_ref(), &rs_b).await);
}

/// Issue 4: a listed dependent without a `resourceVersion` is never
/// overwritten -- the pass keeps it, records no blind update, reports a
/// Conflict (fail closed) and the intent stays registered.
#[tokio::test]
async fn orphan_pass_never_blind_overwrites_an_unguardable_dependent() {
    let hooked = Arc::new(HookClient::new(storage_client()).strip_rv());
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let rs = seed_rs(hooked.as_ref(), "web-1", "u-web").await;
    assert!(register_orphan_delete(&caches, &owner));
    let identity = identity_of(&owner).unwrap();

    let err = orphan_pass(hooked.as_ref(), &caches.orphan_intents, &identity)
        .await
        .unwrap_err();
    assert!(err.is_conflict(), "fail closed: {err}");
    assert!(
        hooked.updates().iter().all(|(_, rv)| rv.is_some()),
        "every update is a compare-and-swap: {:?}",
        hooked.updates()
    );
    assert!(
        hooked.updates().is_empty(),
        "an unguardable dependent is not even submitted"
    );
    assert!(still_controlled(hooked.as_ref(), &rs).await);
    assert!(
        !caches.orphan_intents.is_empty(),
        "the intent keeps protecting"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "no claim leaks on the fail-closed path"
    );

    // Control: the same pass over a guardable dependent is a CAS update.
    let control = Arc::new(HookClient::new(storage_client()));
    let rs2 = seed_rs(control.as_ref(), "web-2", "u-web").await;
    let rv2 = snapshot_rv(control.as_ref(), &rs2).await;
    orphan_pass(control.as_ref(), &caches.orphan_intents, &identity)
        .await
        .unwrap();
    assert_eq!(control.updates(), vec![(rs2.as_path(), Some(rv2))]);
    assert!(!still_controlled(control.as_ref(), &rs2).await);
    assert_eq!(caches.orphan_intents.claims(), 0);
}

/// `metadata.resourceVersion` of the stored object (the CAS base the pass
/// must hand to `update`).
async fn snapshot_rv(client: &dyn Client, k: &Key) -> u64 {
    client
        .get(k)
        .await
        .unwrap()
        .unwrap()
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap()
        .parse()
        .unwrap()
}

/// Pure claim-table sanity for the hook tests above: an authorized delete
/// claim whose owner gets registered afterwards retires `Revoked`, and the
/// table is empty again afterwards.
#[tokio::test]
async fn an_authorized_delete_claim_is_revoked_by_a_later_registration() {
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let identity = identity_of(&owner).unwrap();
    let claim = match caches.orphan_intents.authorize_deletion(
        &identity,
        DependentKey::new("apps", "replicasets", NS, "web-1"),
    ) {
        DeleteVerdict::Authorized(claim) => claim,
        other => panic!("no intent yet, expected Authorized: {other:?}"),
    };
    assert!(register_orphan_delete(&caches, &owner));
    assert_eq!(
        caches.orphan_intents.finish_claim(&claim),
        ClaimOutcome::Revoked
    );
    assert_eq!(caches.orphan_intents.claims(), 0);
}
