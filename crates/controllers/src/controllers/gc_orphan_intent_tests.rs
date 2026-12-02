//! uid-strict matching and stale-intent pruning for the GC orphan-intent
//! registry (TODO **T3.1b**, decision **Q20**; fixtures in
//! `gc_orphan_test_support`).
//!
//! * a predecessor's intent (`u-old`) never covers a recreated owner's
//!   children (`u-new`) -- the sweep still reaps the successor's dangling
//!   dependents, so an intent cannot protect a successor's garbage forever
//!   -- and the successor never retires the predecessor's intent either
//!   (static-review issue 3): its children stay protected until the orphan
//!   pass strips them, then `prune_unmatched` retires the intent;
//! * only an AUTHORITATIVE owner cache that re-observes a live owner with
//!   the SAME uid may retire an intent (`prune_stale`), and only a COMPLETE
//!   sweep pass may conclude that an intent protects nothing
//!   (`prune_unmatched`);
//! * the two-phase lifecycle: an intent pre-registered by the informer's
//!   PRE-apply hook is PENDING while the owner is still cached, so neither
//!   `prune_stale` nor a `sweep` in that window may drop it; the post-apply
//!   activation (`activate`) makes it judgeable and due for the backstop;
//! * the registry state machine: idempotent registration, single in-flight
//!   worker, backoff honored by `take_due`, retirement on completion.

use std::sync::Arc;
use std::time::Duration;

use storage::WatchEvent;

use super::gc::{register_orphan_delete, sweep};
use super::gc_intents::{IntentPhase, OrphanIntents};
use super::gc_orphan::{identity_of, orphan_pass};
use super::gc_orphan_identity::owner_ref_matches;
use super::gc_orphan_test_support::{
    alive, deleted_owner, live_owner_event, seed_rs, storage_client, synced_caches, NS,
};
use super::Caches;

fn pending_web(caches: &Arc<Caches>, uid: &str) -> bool {
    caches
        .orphan_intents
        .pending_for("Deployment", NS, "web", uid)
        .is_some()
}

/// Strict matcher table: kind+ns+name always, uids whenever both carry one
/// (empty on either side degrades to the kind+ns+name identity).
#[test]
fn owner_ref_matches_is_uid_strict() {
    let with_uid = identity_of(&deleted_owner("u1")).unwrap();
    assert!(owner_ref_matches("Deployment", NS, "web", "u1", &with_uid));
    // The dependent's reference carries no uid -> degrade to kind+ns+name.
    assert!(owner_ref_matches("Deployment", NS, "web", "", &with_uid));
    assert!(!owner_ref_matches("Deployment", NS, "web", "u2", &with_uid));
    assert!(!owner_ref_matches(
        "Deployment",
        NS,
        "other",
        "u1",
        &with_uid
    ));
    assert!(!owner_ref_matches("ReplicaSet", NS, "web", "u1", &with_uid));
    assert!(!owner_ref_matches(
        "Deployment",
        "other",
        "web",
        "u1",
        &with_uid
    ));
    // The owner was stored without a uid -> the same degradation from the
    // other side (the documented v1 ambiguity).
    let bare = identity_of(&deleted_owner("")).unwrap();
    assert!(owner_ref_matches("Deployment", NS, "web", "u1", &bare));
    assert!(owner_ref_matches("Deployment", NS, "web", "", &bare));
    assert!(!owner_ref_matches("Deployment", NS, "web", "u2", &with_uid));
}

/// A predecessor's intent (`u-old`) never covers a recreated owner's
/// children (`u-new`): the sweep reaps the successor's dangling dependent
/// while keeping the predecessor's. Static-review issue 3: the successor
/// showing up in the authoritative cache must NOT retire the predecessor's
/// intent -- otherwise its child reads as dangling on the next pass and the
/// Orphan delete's promise is broken. The intent is retired only once the
/// orphan pass stripped the child (`prune_unmatched` sees nothing left).
#[tokio::test]
async fn intent_is_uid_strict_and_a_successor_never_retires_it() {
    let client = storage_client();
    let caches = synced_caches();
    assert!(register_orphan_delete(&caches, &deleted_owner("u-old")));
    let old = identity_of(&deleted_owner("u-old")).unwrap();
    // The post-apply handler ran (the owner is out of the cache); its patch
    // pass has not completed yet, so the intent is APPLIED and protecting.
    caches.orphan_intents.activate(old.clone());
    let old_rs = seed_rs(client.as_ref(), "web-1", "u-old").await;
    let new_rs = seed_rs(client.as_ref(), "web-2", "u-new").await;

    assert!(
        !pending_web(&caches, "u-new"),
        "the intent must not cover the successor's children"
    );
    sweep(&client, &caches).await.unwrap();
    assert!(
        alive(client.as_ref(), &old_rs).await,
        "predecessor's child kept"
    );
    assert!(
        !alive(client.as_ref(), &new_rs).await,
        "successor's orphan reaped"
    );
    assert!(
        pending_web(&caches, "u-old"),
        "still protecting its own child"
    );

    // The successor shows up in the authoritative owner cache (recreated
    // Deployment `web` with a new uid) while the patch pass is still due.
    caches.deployments.apply_event(&live_owner_event("u-new"));
    caches.orphan_intents.finish_attempts(&old, Duration::ZERO);
    sweep(&client, &caches).await.unwrap();
    assert!(
        pending_web(&caches, "u-old"),
        "a same-named successor must not retire the predecessor's intent"
    );
    assert!(
        alive(client.as_ref(), &old_rs).await,
        "the predecessor's child is still protected, not reaped as dangling"
    );

    // The orphan pass strips the predecessor's reference; the intent now
    // protects nothing and a complete pass retires it.
    orphan_pass(client.as_ref(), &caches.orphan_intents, &old)
        .await
        .unwrap();
    caches.orphan_intents.complete(&old);
    assert!(caches.orphan_intents.is_empty(), "retired on completion");
    sweep(&client, &caches).await.unwrap();
    assert!(
        alive(client.as_ref(), &old_rs).await,
        "un-owned after the strip: the GC leaves it alone"
    );
}

/// Same predecessor/successor pair, but the predecessor's child is gone
/// (patched or deleted elsewhere) and the intent was NOT completed: a
/// COMPLETE sweep pass finds nothing that references `u-old` and retires
/// the intent through `prune_unmatched` -- the successor cannot block that
/// retirement either (`prune_stale` only spared it). The successor's own
/// child is a live owner's child: left alone.
#[tokio::test]
async fn an_unmatched_predecessor_intent_is_retired_by_a_complete_pass() {
    let client = storage_client();
    let caches = synced_caches();
    assert!(register_orphan_delete(&caches, &deleted_owner("u-old")));
    caches
        .orphan_intents
        .activate(identity_of(&deleted_owner("u-old")).unwrap());
    caches.deployments.apply_event(&live_owner_event("u-new"));
    let new_rs = seed_rs(client.as_ref(), "web-2", "u-new").await;

    sweep(&client, &caches).await.unwrap();
    assert!(
        alive(client.as_ref(), &new_rs).await,
        "the successor's child is owned"
    );
    assert!(
        caches.orphan_intents.is_empty(),
        "nothing references the predecessor anymore"
    );
}

/// `prune_stale` decision table over the owner cache: only an authoritative
/// view of a LIVE owner with the SAME non-empty uid retires an intent. A
/// same-named successor (different uid) does not (issue 3), an absent owner
/// does not (the normal in-flight case), and a uid-less pair is ambiguous.
#[test]
fn prune_stale_needs_an_authoritative_same_uid_live_owner() {
    let owner = |uid: &str| identity_of(&deleted_owner(uid)).unwrap();
    let caches = Caches::new();
    let intents = &caches.orphan_intents;

    // Unknown view: keep protecting (fail-closed), even with a successor live.
    caches.deployments.apply_event(&live_owner_event("u2"));
    intents.activate(owner("u1"));
    intents.prune_stale_now(&caches);
    assert!(!intents.is_empty(), "cold cache keeps the intent");

    // Authoritative + a live SUCCESSOR (different uid): keep (issue 3).
    caches.mark_all_synced();
    intents.prune_stale_now(&caches);
    assert!(
        !intents.is_empty(),
        "a same-named successor must not retire the predecessor's intent"
    );

    // Authoritative + absent: keep (the normal in-flight case).
    caches.deployments.apply_event(&WatchEvent::Delete {
        key: "/registry/apps/deployments/default/web".into(),
        mod_revision: 2,
        prev: None,
    });
    intents.prune_stale_now(&caches);
    assert!(!intents.is_empty(), "absent owner keeps the intent");

    // Authoritative + live, SAME uid (a stale DELETE): retire.
    caches.deployments.apply_event(&live_owner_event("u1"));
    intents.prune_stale_now(&caches);
    assert!(intents.is_empty(), "live same-uid owner retires it");

    // Both sides uid-less: indistinguishable -> keep.
    caches.deployments.apply_event(&live_owner_event(""));
    intents.activate(owner(""));
    intents.prune_stale_now(&caches);
    assert!(!intents.is_empty(), "uid-less ambiguity keeps it");
}

/// Owner leaving the cache (what `ObjectStore::apply_event` does with the
/// DELETE after the pre-apply hook ran).
fn owner_delete_event() -> WatchEvent {
    WatchEvent::Delete {
        key: "/registry/apps/deployments/default/web".into(),
        mod_revision: 2,
        prev: None,
    }
}

/// Two-phase guard: an intent pre-registered by the informer's PRE-apply
/// hook is PENDING while the owner is STILL cached. `prune_stale` must not
/// read that live owner as "stale DELETE" and drop the fresh intent -- that
/// would reopen exactly the hole the hook closes. Only the post-apply
/// activation makes the intent judgeable again; the replayed hook never
/// regresses an APPLIED entry.
#[test]
fn pre_registered_intent_survives_prune_stale_while_the_owner_is_cached() {
    let caches = synced_caches();
    let id = identity_of(&deleted_owner("u1")).unwrap();
    // The reflector still holds the owner (the pre-apply instant).
    caches.deployments.apply_event(&live_owner_event("u1"));
    assert!(register_orphan_delete(&caches, &deleted_owner("u1")));
    assert_eq!(
        caches.orphan_intents.phase_of(&id),
        Some(IntentPhase::Pending)
    );

    // A concurrent sweep prunes in the window: the intent must stay.
    caches.orphan_intents.prune_stale_now(&caches);
    assert!(
        pending_web(&caches, "u1"),
        "a PENDING intent is not judgeable while the owner is still cached"
    );

    // The DELETE is applied (owner gone) and the handler activates.
    caches.deployments.apply_event(&owner_delete_event());
    caches.orphan_intents.activate(id.clone());
    assert_eq!(
        caches.orphan_intents.phase_of(&id),
        Some(IntentPhase::Applied)
    );
    // A replayed pre-apply hook must not regress the phase.
    caches.orphan_intents.pre_register(id.clone());
    assert_eq!(
        caches.orphan_intents.phase_of(&id),
        Some(IntentPhase::Applied)
    );
    caches.orphan_intents.prune_stale_now(&caches);
    assert!(
        pending_web(&caches, "u1"),
        "absent owner keeps the APPLIED intent"
    );

    // Only now does a re-observed live owner (stale DELETE) retire it.
    caches.deployments.apply_event(&live_owner_event("u1"));
    caches.orphan_intents.prune_stale_now(&caches);
    assert!(caches.orphan_intents.is_empty(), "live owner retires it");
}

/// The same window seen from the backstop: a `sweep` running between the
/// pre-apply registration and the cache removal must keep BOTH the intent
/// (through `prune_stale`) and the dependents (through the intent skip) --
/// and so must a sweep that lands after the removal but before the handler
/// activated the intent.
#[tokio::test]
async fn sweep_in_the_pre_apply_window_keeps_the_intent_and_the_dependents() {
    let client = storage_client();
    let caches = synced_caches();
    caches.deployments.apply_event(&live_owner_event("u-web"));
    let rs = seed_rs(client.as_ref(), "web-1", "u-web").await;
    assert!(register_orphan_delete(&caches, &deleted_owner("u-web")));

    // Window 1: owner still cached, intent PENDING.
    sweep(&client, &caches).await.unwrap();
    assert!(
        pending_web(&caches, "u-web"),
        "prune_stale spared the PENDING intent"
    );
    assert!(alive(client.as_ref(), &rs).await);

    // Window 2: the owner left the cache, the handler has not activated yet.
    caches.deployments.apply_event(&owner_delete_event());
    sweep(&client, &caches).await.unwrap();
    assert!(
        pending_web(&caches, "u-web"),
        "the dependents stay protected until the handler takes over"
    );
    assert!(
        alive(client.as_ref(), &rs).await,
        "no cascade while the orphan hand-off is in flight"
    );
}

/// Only a COMPLETE sweep pass may conclude that an intent protects nothing.
#[tokio::test]
async fn unmatched_intents_are_pruned_after_a_complete_pass_only() {
    let client = storage_client();
    // All reflectors cold: the fast path lists nothing, so the intent must
    // survive (it was never given the chance to match a dependent).
    let cold = Arc::new(Caches::new());
    assert!(register_orphan_delete(&cold, &deleted_owner("u-web")));
    sweep(&client, &cold).await.unwrap();
    assert!(!cold.orphan_intents.is_empty(), "no pass ran: keep");

    // A complete pass over an empty universe: nothing left to protect.
    let synced = synced_caches();
    assert!(register_orphan_delete(&synced, &deleted_owner("u-web")));
    sweep(&client, &synced).await.unwrap();
    assert!(
        synced.orphan_intents.is_empty(),
        "complete pass, no dependents"
    );
}

/// Registry state machine: idempotent registration, single in-flight worker,
/// backoff respected by `take_due`, retirement on completion.
#[test]
fn intent_registry_tracks_in_flight_and_backoff() {
    let intents = OrphanIntents::default();
    let id = identity_of(&deleted_owner("u1")).unwrap();
    intents.activate(id.clone());
    intents.activate(id.clone()); // replayed DELETE: no state reset
    assert!(intents.try_begin(&id), "first worker claims the intent");
    assert!(!intents.try_begin(&id), "a replay must not double-spawn");
    assert!(intents.take_due().is_empty(), "in flight: not due");

    intents.record_failure(&id, Duration::from_secs(60));
    intents.finish_attempts(&id, Duration::from_secs(60));
    assert!(intents.take_due().is_empty(), "backoff still running");

    intents.finish_attempts(&id, Duration::ZERO);
    assert_eq!(
        intents.take_due(),
        vec![id.clone()],
        "due: handed to the backstop"
    );
    assert!(intents.take_due().is_empty(), "handed off exactly once");

    intents.complete(&id);
    assert!(intents.is_empty());
    // Completing an unknown identity is a no-op.
    intents.complete(&id);
}

/// The backstop hands out APPLIED intents only: a PENDING one (pre-apply
/// hook ran, handler not yet) is the handler's to hand off, so `take_due`
/// must leave it alone even though it has no backoff armed.
#[test]
fn take_due_leaves_pending_intents_to_the_handler() {
    let intents = OrphanIntents::default();
    let id = identity_of(&deleted_owner("u1")).unwrap();
    intents.pre_register(id.clone());
    assert!(intents.take_due().is_empty(), "PENDING is never due");
    intents.activate(id.clone());
    assert_eq!(intents.take_due(), vec![id.clone()], "APPLIED and due");
    intents.complete(&id);
    assert!(intents.is_empty());
}
