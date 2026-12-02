//! Leaked-claim regressions for the GC (TODO **T3.1b**, decision **Q20**;
//! second-round read-only review, P2): a `DependentKey` must never stay
//! Protected forever because an Orphan apply's finisher never ran.
//!
//! The window: `orphan_pass` registers the apply claim (`begin_apply`),
//! awaits the patch, and leadership is lost right there -- the GC task is
//! aborted with its supervisor, so `finish_claim` never runs. When that
//! dependent was the owner's LAST one, the next complete sweep prunes the
//! intent (`prune_unmatched`) while the claim stays, and from then on
//! `authorize_deletion` answers Protected for ANY object under that name.
//!
//! Deterministic (real `EmbeddedStorage`, no informers, no timers): the
//! [`Client`] double [`ParkedUpdate`] applies the FIRST patch and then
//! parks forever -- the request reached the store, the response never
//! arrives -- and the test aborts the parked worker exactly as the dropped
//! `JoinSet` would (fixtures in `gc_orphan_test_support`).
//!
//! * a new leadership term retires the dead term's claims and keeps the
//!   intent: the untouched dependents stay protected, the new term's worker
//!   finishes the job;
//! * the LAST dependent: after the term change the backstop prunes the
//!   intent and a same-named successor object is collected like any other;
//! * without a term change, a dead finisher's claim is retired by the prune
//!   that retires its intent (`prune_unmatched`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use storage::{Key, KeyPrefix, Watch};
use tokio::sync::{mpsc, Notify};

use super::gc::{register_orphan_delete, sweep};
use super::gc_claims::{ClaimOutcome, DependentKey};
use super::gc_orphan::{identity_of, orphan_pass, OwnerIdentity};
use super::gc_orphan_test_support::{
    alive, deleted_owner, owned_rs, seed_rs, still_controlled, storage_client, synced_caches, NS,
};
use super::Caches;
use crate::client::Client;
use crate::error::ControllerError;

fn pending_web(caches: &Arc<Caches>, uid: &str) -> bool {
    caches
        .orphan_intents
        .pending_for("Deployment", NS, "web", uid)
        .is_some()
}

/// [`Client`] double over a real store whose FIRST `update` applies the
/// patch, signals [`ParkedUpdate::applied`] and then parks forever: the
/// request reached the store but the response never arrives. The worker is
/// aborted right after `begin_apply`, so `finish_claim` never runs. Every
/// later update delegates normally (the new term's worker).
struct ParkedUpdate {
    inner: Arc<dyn Client>,
    park_once: AtomicBool,
    applied: Notify,
}

impl ParkedUpdate {
    fn new(inner: Arc<dyn Client>) -> Self {
        Self {
            inner,
            park_once: AtomicBool::new(true),
            applied: Notify::new(),
        }
    }
}

#[async_trait]
impl Client for ParkedUpdate {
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
        let applied = self.inner.update(k, value, if_revision).await?;
        if self.park_once.swap(false, Ordering::SeqCst) {
            self.applied.notify_one();
            std::future::pending::<Result<Value, ControllerError>>().await
        } else {
            Ok(applied)
        }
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

/// The old term's hand-off: the owner is gone (intent APPLIED) and a worker
/// owns the retry loop, as `handle_owner_deleted` arranges it.
fn old_term_worker(caches: &Arc<Caches>) -> OwnerIdentity {
    let identity = identity_of(&deleted_owner("u-web")).unwrap();
    assert!(register_orphan_delete(caches, &deleted_owner("u-web")));
    caches.orphan_intents.activate(identity.clone());
    assert!(
        caches.orphan_intents.try_begin(&identity),
        "the old term's worker owns the intent"
    );
    identity
}

/// Run `orphan_pass` as the GC task the supervisor would own: the patch
/// reaches the store and the task parks on the response. Aborting the
/// handle is what the dropped `JoinSet` does on leadership loss.
fn spawn_worker(
    client: &Arc<ParkedUpdate>,
    caches: &Arc<Caches>,
    identity: &OwnerIdentity,
) -> tokio::task::JoinHandle<()> {
    let client = client.clone();
    let caches = caches.clone();
    let identity = identity.clone();
    tokio::spawn(async move {
        orphan_pass(client.as_ref(), &caches.orphan_intents, &identity)
            .await
            .ok();
    })
}

/// Leadership lost while the patch awaits its response: the task is aborted
/// before `finish_claim` runs, and the apply claim is orphaned (the P2
/// state the fixes below must not leave behind).
async fn abort_mid_apply(
    client: &Arc<ParkedUpdate>,
    caches: &Arc<Caches>,
    identity: &OwnerIdentity,
) {
    let worker = spawn_worker(client, caches, identity);
    client.applied.notified().await;
    assert_eq!(
        caches.orphan_intents.claims(),
        1,
        "`begin_apply` registered the apply claim before the patch"
    );
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(
        caches.orphan_intents.claims(),
        1,
        "no finisher ran: the claim is orphaned"
    );
}

/// A new leadership term attaches its registry (what `spawn_set` does).
fn new_term(caches: &Arc<Caches>) {
    let (tx, rx) = mpsc::unbounded_channel();
    caches.orphan_intents.attach_task_registry(tx);
    drop(rx);
}

/// Term reset: the aborted apply claim is gone once the new term attaches,
/// the intent stays and keeps protecting the dependents the dead worker
/// never reached, and the new term's worker finishes the job.
#[tokio::test]
async fn a_new_term_retires_the_aborted_apply_claim_and_keeps_protection() {
    let client = Arc::new(ParkedUpdate::new(storage_client()));
    let caches = synced_caches();
    let rs_patched = seed_rs(client.as_ref(), "web-1", "u-web").await;
    let rs_pending = seed_rs(client.as_ref(), "web-2", "u-web").await;
    let identity = old_term_worker(&caches);

    abort_mid_apply(&client, &caches, &identity).await;
    assert!(
        !still_controlled(client.as_ref(), &rs_patched).await,
        "the patch reached the store"
    );

    new_term(&caches);
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "P2: the dead term's claims go with it"
    );
    assert!(
        pending_web(&caches, "u-web"),
        "the intent survives the term"
    );

    // The new term's backstop: the untouched dependent is still protected.
    let dyn_client: Arc<dyn Client> = client.clone();
    sweep(&dyn_client, &caches).await.unwrap();
    assert!(
        alive(client.as_ref(), &rs_pending).await
            && still_controlled(client.as_ref(), &rs_pending).await,
        "protection is preserved through the intent"
    );
    assert_eq!(caches.orphan_intents.claims(), 0);

    // The new term's worker picks the intent up and finishes it.
    assert_eq!(caches.orphan_intents.take_due(), vec![identity.clone()]);
    orphan_pass(client.as_ref(), &caches.orphan_intents, &identity)
        .await
        .unwrap();
    caches.orphan_intents.complete(&identity);
    assert!(!still_controlled(client.as_ref(), &rs_pending).await);
    assert!(caches.orphan_intents.is_empty());
    assert_eq!(caches.orphan_intents.claims(), 0);
}

/// The LAST dependent: the patch reached the store and the finisher was
/// aborted. After the term change the backstop finds nothing referencing the
/// owner and prunes the intent; the dead claim must not outlive it, or the
/// name would be Protected forever -- shown by a same-named successor
/// object (dangling under another owner) being collected like any other.
#[tokio::test]
async fn the_last_dependents_aborted_apply_never_leaves_a_permanent_claim() {
    let client = Arc::new(ParkedUpdate::new(storage_client()));
    let caches = synced_caches();
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    let identity = old_term_worker(&caches);
    abort_mid_apply(&client, &caches, &identity).await;
    assert!(
        !still_controlled(client.as_ref(), &rs).await,
        "the patch reached the store"
    );

    new_term(&caches);
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "a new term never inherits a dead claim"
    );
    assert!(
        pending_web(&caches, "u-web"),
        "the intent is handed to the new term"
    );

    // Backstop: nothing references the owner anymore -> the intent is
    // pruned, and no claim comes back with it.
    let dyn_client: Arc<dyn Client> = client.clone();
    sweep(&dyn_client, &caches).await.unwrap();
    assert!(
        caches.orphan_intents.is_empty(),
        "prune_unmatched retired the intent"
    );
    assert_eq!(caches.orphan_intents.claims(), 0, "nothing is left behind");

    // A same-named successor object (the orphaned one deleted, a new
    // ReplicaSet `web-1` dangling under another owner) is ordinary garbage.
    client.delete(&rs).await.unwrap();
    client
        .create(&rs, owned_rs("web-1", "u-other"))
        .await
        .unwrap();
    sweep(&dyn_client, &caches).await.unwrap();
    assert!(
        !alive(client.as_ref(), &rs).await,
        "collected: not Protected forever by name"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "the sweep retired its own claim"
    );
}

/// Requirement 2 on its own (no term change): a dead finisher's claim under
/// an intent NO worker owns -- a panic between `begin_apply` and
/// `finish_claim` after the backstop released the marker, or a zombie
/// `begin_apply` that landed after a term reset -- is retired by the very
/// prune that retires its intent, and a same-named successor is collected.
#[tokio::test]
async fn pruning_an_unreferenced_intent_retires_its_dead_apply_claim() {
    let client = storage_client();
    let caches = synced_caches();
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    let identity = identity_of(&deleted_owner("u-web")).unwrap();
    assert!(register_orphan_delete(&caches, &deleted_owner("u-web")));
    caches.orphan_intents.activate(identity.clone());
    // The finisher died; the dependent vanished (patched or deleted).
    let dead = caches.orphan_intents.begin_apply(
        &identity,
        DependentKey::new("apps", "replicasets", NS, "web-1"),
    );
    client.delete(&rs).await.unwrap();
    assert_eq!(caches.orphan_intents.claims(), 1, "the leaked claim");

    sweep(&client, &caches).await.unwrap();
    assert!(
        caches.orphan_intents.is_empty(),
        "prune_unmatched retired the intent"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "the dead claim goes with its intent"
    );
    assert_eq!(
        caches.orphan_intents.finish_claim(&dead),
        ClaimOutcome::Revoked,
        "a zombie finisher fails safe"
    );

    client
        .create(&rs, owned_rs("web-1", "u-other"))
        .await
        .unwrap();
    sweep(&client, &caches).await.unwrap();
    assert!(
        !alive(client.as_ref(), &rs).await,
        "a same-named successor is collected"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        0,
        "the sweep retired its own claim"
    );
}
