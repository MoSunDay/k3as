//! Orphan-vs-backstop regressions (TODO **T3.1b**, decision **Q20**) for the
//! intent registry in `gc_orphan` and its two hooks in `gc` (fixtures live
//! in `gc_orphan_test_support`).
//!
//! Every test is deterministic (real `EmbeddedStorage` + `StorageClient`,
//! no informers, no timers except one bounded retry and one bounded poll):
//!
//! * **ordering** -- the intent is registered synchronously, so a backstop
//!   `sweep` that runs BEFORE the detached patch pass keeps the dependents;
//!   the pass then strips the ownerReferences and retires the intent;
//! * **partial conflict** -- one dependent's CAS conflict neither stops the
//!   other dependents from being patched nor lets the sweep reap the one
//!   still carrying its reference; the retry completes the pass;
//! * **backstop poke** -- a due intent is retried by the 2s GC tick.
//!
//! uid-strictness and stale-intent pruning: `gc_orphan_intent_tests`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::gc::{handle_owner_deleted, register_orphan_delete, sweep};
use super::gc_claims::{ClaimOutcome, DependentKey};
use super::gc_orphan::{identity_of, orphan_pass, poke_due, run_worker};
use super::gc_orphan_test_support::{
    alive, deleted_owner, eventually, seed_rs, still_controlled, storage_client, synced_caches,
    ConflictOnce, NS,
};
use super::Caches;
use crate::client::Client;

fn pending_web(caches: &Arc<Caches>, uid: &str) -> bool {
    caches
        .orphan_intents
        .pending_for("Deployment", NS, "web", uid)
        .is_some()
}

// --- Fix 1: orphan-vs-backstop ordering ------------------------------------

/// Control: with NO intent a synced backstop sweep reaps a dependent whose
/// owner left the cache -- exactly what used to race the Orphan branch
/// (owner absent at handler time, patch pass still queued).
#[tokio::test]
async fn backstop_reaps_a_dangling_dependent_without_an_intent() {
    let client = storage_client();
    let caches = synced_caches();
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    sweep(&client, &caches).await.unwrap();
    assert!(!alive(client.as_ref(), &rs).await);
}

/// The informer handler registers the intent synchronously; a sweep that
/// runs before the detached patch pass must keep every dependent. The pass
/// then strips the references (dependents stay alive, un-owned) and the
/// intent is retired.
#[tokio::test]
async fn registered_intent_holds_the_backstop_until_the_pass_completes() {
    let client = storage_client();
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;

    assert!(
        register_orphan_delete(&caches, &owner),
        "Orphan delete registers"
    );
    assert!(pending_web(&caches, "u-web"));
    // The backstop fires between the handler and the spawned task.
    sweep(&client, &caches).await.unwrap();
    assert!(alive(client.as_ref(), &rs).await, "intent pending: keep");
    assert!(
        still_controlled(client.as_ref(), &rs).await,
        "not patched yet"
    );
    assert!(
        pending_web(&caches, "u-web"),
        "a sweep that matched the intent must not prune it"
    );

    handle_owner_deleted(&client, &caches, &owner).await;
    assert!(alive(client.as_ref(), &rs).await, "orphaned, not deleted");
    assert!(
        !still_controlled(client.as_ref(), &rs).await,
        "the controller ownerReference is stripped"
    );
    assert!(
        caches.orphan_intents.is_empty(),
        "pass complete: intent retired"
    );
    // Afterwards the dependent is un-owned: the GC leaves it alone.
    sweep(&client, &caches).await.unwrap();
    assert!(alive(client.as_ref(), &rs).await);
}

/// Registration is a no-op for a Background (cascade) delete and for owner
/// kinds the GC does not manage -- neither may pin an intent.
#[tokio::test]
async fn registration_covers_only_orphan_deletes_of_managed_owners() {
    let caches = Arc::new(Caches::new());
    let cascade = json!({"kind": "Deployment", "metadata": {"name": "web", "uid": "u"}});
    assert!(!register_orphan_delete(&caches, &cascade));
    let unmanaged = json!({"kind": "Pod", "metadata": {"name": "p", "uid": "u",
        "annotations": {"init-pro.io/deletion-propagation": "Orphan"}}});
    assert!(!register_orphan_delete(&caches, &unmanaged));
    assert!(caches.orphan_intents.is_empty());

    // Cascade still sweeps: a Background delete reaps the dangling child.
    let client = storage_client();
    caches.mark_all_synced();
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    let owner: Value = json!({"kind": "Deployment", "metadata": {"name": "web", "uid": "u-web"}});
    handle_owner_deleted(&client, &caches, &owner).await;
    assert!(!alive(client.as_ref(), &rs).await);
    assert!(caches.orphan_intents.is_empty());
}

// --- Fix 2: per-dependent isolation + retry --------------------------------

/// One dependent's CAS conflict: the other dependent IS patched, the pass
/// reports the failure (intent kept), the sweep reaps neither, and the
/// retry completes the job.
#[tokio::test]
async fn one_conflict_neither_blocks_the_others_nor_exposes_them_to_the_sweep() {
    let client: Arc<dyn Client> = Arc::new(ConflictOnce::new());
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let rs_a = seed_rs(client.as_ref(), "web-1", "u-web").await;
    let rs_b = seed_rs(client.as_ref(), "web-2", "u-web").await;
    assert!(register_orphan_delete(&caches, &owner));
    let identity = identity_of(&owner).unwrap();

    let err = orphan_pass(client.as_ref(), &caches.orphan_intents, &identity)
        .await
        .unwrap_err();
    assert!(err.is_conflict(), "the pass reports the first failure");
    let a_free = !still_controlled(client.as_ref(), &rs_a).await;
    let b_free = !still_controlled(client.as_ref(), &rs_b).await;
    assert_ne!(
        a_free, b_free,
        "exactly the conflicting dependent keeps its reference"
    );
    assert!(
        pending_web(&caches, "u-web"),
        "a failed pass keeps the intent registered"
    );

    // The backstop must not reap the dependent that is still owned.
    sweep(&client, &caches).await.unwrap();
    assert!(alive(client.as_ref(), &rs_a).await);
    assert!(alive(client.as_ref(), &rs_b).await);

    // The retry (handler or backstop poke) finishes the pass.
    handle_owner_deleted(&client, &caches, &owner).await;
    assert!(!still_controlled(client.as_ref(), &rs_a).await);
    assert!(!still_controlled(client.as_ref(), &rs_b).await);
    assert!(alive(client.as_ref(), &rs_a).await && alive(client.as_ref(), &rs_b).await);
    assert!(caches.orphan_intents.is_empty());
}

/// `run_worker` retries a failed pass with backoff and retires the intent on
/// the first success (one injected conflict => exactly one retry).
#[tokio::test]
async fn worker_retries_once_then_retires_the_intent() {
    let client: Arc<dyn Client> = Arc::new(ConflictOnce::new());
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    assert!(register_orphan_delete(&caches, &owner));
    let identity = identity_of(&owner).unwrap();
    assert!(caches.orphan_intents.try_begin(&identity));

    run_worker(client.clone(), caches.clone(), identity).await;

    assert!(!still_controlled(client.as_ref(), &rs).await);
    assert!(caches.orphan_intents.is_empty());
}

/// The backstop hook: a due intent gets a worker and is retired even when
/// no further owner event arrives.
#[tokio::test]
async fn poke_due_retries_a_due_intent() {
    let client = storage_client();
    let caches = synced_caches();
    assert!(register_orphan_delete(&caches, &deleted_owner("u-web")));
    let identity = caches
        .orphan_intents
        .pending_for("Deployment", NS, "web", "u-web")
        .unwrap();
    // The post-apply handler ran: the intent is APPLIED and its worker
    // spent the in-task attempts -- released and due immediately.
    caches.orphan_intents.activate(identity.clone());
    caches
        .orphan_intents
        .finish_attempts(&identity, Duration::ZERO);
    assert!(!caches.orphan_intents.is_empty());

    poke_due(&client, &caches);

    eventually!(5000, async { caches.orphan_intents.is_empty() });
}

// --- Fix 3: sweep vs. in-flight orphan apply --------------------------------

/// An in-flight orphan apply owns its dependent: while the apply claim is
/// registered, a sweep that judges the very same dependent (owner absent,
/// no intent needed for this isolated check) answers Protected through the
/// atomic `authorize_deletion`; once the claim is retired the dependent is
/// judged dangling again. No claim leaks either way.
#[tokio::test]
async fn an_in_flight_apply_claim_protects_the_dependent_from_the_sweep() {
    let client = storage_client();
    let caches = synced_caches();
    let owner = deleted_owner("u-web");
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    let identity = identity_of(&owner).unwrap();
    let dependent = DependentKey::new("apps", "replicasets", NS, "web-1");

    let claim = caches.orphan_intents.begin_apply(&identity, dependent);
    assert_eq!(caches.orphan_intents.claims(), 1);
    sweep(&client, &caches).await.unwrap();
    assert!(
        alive(client.as_ref(), &rs).await,
        "an in-flight apply claim keeps the dependent"
    );
    assert_eq!(
        caches.orphan_intents.claims(),
        1,
        "the apply claim survives the sweep"
    );

    assert_eq!(
        caches.orphan_intents.finish_claim(&claim),
        ClaimOutcome::Clean,
        "an untouched apply claim retires clean"
    );
    sweep(&client, &caches).await.unwrap();
    assert!(
        !alive(client.as_ref(), &rs).await,
        "no intent, no apply: dangling again"
    );
    assert_eq!(caches.orphan_intents.claims(), 0, "no claim leaks");
}
