//! Coordination primitives of the GC (TODO **T3.1b**, decision **Q20**):
//! the atomic destructive decision, the per-dependent claim table and the
//! generation-scoped prunes, pinned as pure in-memory unit tests (no storage,
//! no timers). These are the static-review regressions for issues 1-3:
//!
//! * issue 1 -- `authorize_deletion` repeats the intent test AFTER the
//!   caller observed the owner absent, under the registration's own lock, so
//!   a pre-apply registration that landed after the early `pending_for`
//!   test still protects; an authorized delete claim is revoked by a later
//!   registration and its `finish_claim` reports `Revoked`;
//! * issue 2 -- `prune_unmatched` / `prune_stale` judge only the generation
//!   the pass token snapshot: an intent registered or handed to a worker
//!   after the token was taken survives the pass;
//! * issue 3 -- claims are uid-scoped like intents: a same-named successor's
//!   registration never revokes the predecessor's delete claim (and vice
//!   versa), and a new leadership term releases every in-flight marker the
//!   aborted workers left behind;
//! * second-round review (P2) -- claims die with their owner intent: a new
//!   term retires the dead term's claims (the intents keep protecting), and
//!   each prune retires a dead finisher's claim with its intent while a
//!   sibling sweep's delete claim and an in-flight intent's apply claim
//!   survive untouched.

use std::collections::HashSet;
use std::time::Duration;

use tokio::sync::mpsc;

use super::gc_claims::{ClaimKind, ClaimOutcome, DeleteVerdict, DependentKey};
use super::gc_intents::{IntentPhase, OrphanIntents};
use super::gc_orphan::{identity_of, OwnerIdentity, SubmitOutcome};
use super::gc_orphan_test_support::{deleted_owner, live_owner_event};
use super::Caches;

fn owner(uid: &str) -> OwnerIdentity {
    identity_of(&deleted_owner(uid)).unwrap()
}

fn rs(name: &str) -> DependentKey {
    DependentKey::new("apps", "replicasets", "default", name)
}

fn authorized(
    intents: &OrphanIntents,
    owner: &OwnerIdentity,
    dependent: DependentKey,
) -> super::gc_claims::Claim {
    match intents.authorize_deletion(owner, dependent) {
        DeleteVerdict::Authorized(claim) => {
            assert_eq!(claim.kind, ClaimKind::Delete);
            claim
        }
        other => panic!("expected Authorized, got {other:?}"),
    }
}

fn protected(intents: &OrphanIntents, owner: &OwnerIdentity) {
    match intents.authorize_deletion(owner, rs("web-1")) {
        DeleteVerdict::Protected(identity) => assert_eq!(identity, *owner),
        DeleteVerdict::Authorized(_) => panic!("expected Protected"),
    }
}

/// Issue 1 (TOCTOU): the early test missed the intent, the registration
/// landed, the owner then left the cache -- the atomic decision taken after
/// that observation sees the intent and protects. Exactly the sweep's order.
#[test]
fn authorize_deletion_repeats_the_intent_test_after_the_owner_left() {
    let intents = OrphanIntents::default();
    let id = owner("u-old");
    assert!(
        intents
            .pending_for("Deployment", "default", "web", "u-old")
            .is_none(),
        "the early test missed it"
    );
    // ... the pre-apply registration lands here, then the owner leaves the
    // cache: the sweep's next step is the atomic `authorize_deletion` ...
    intents.pre_register(id.clone());
    protected(&intents, &id);
    assert_eq!(intents.claims(), 0, "nothing was authorized");
}

/// Issue 1 (claim detection): an authorized delete claim is revoked by a
/// later registration (pre-apply OR activation) and retires `Revoked`.
#[test]
fn a_later_registration_revokes_an_authorized_delete_claim() {
    let intents = OrphanIntents::default();
    let id = owner("u-old");
    let claim = authorized(&intents, &id, rs("web-1"));
    assert_eq!(intents.claims(), 1);
    intents.pre_register(id.clone());
    assert_eq!(
        intents.finish_claim(&claim),
        ClaimOutcome::Revoked,
        "the sweep must fail its pass"
    );
    assert_eq!(intents.claims(), 0);

    // Activation (post-apply handler, a direct caller without the hook)
    // revokes too.
    let intents = OrphanIntents::default();
    let claim = authorized(&intents, &id, rs("web-1"));
    intents.activate(id);
    assert_eq!(intents.finish_claim(&claim), ClaimOutcome::Revoked);
    assert_eq!(intents.claims(), 0);
}

/// Overlapping sweeps (event-driven cascade + 2s backstop) on the same
/// dangling dependent: the sibling's claim supersedes ours, which is NOT a
/// race -- `Clean`. A registration still revokes the live replacement, and
/// both finishers then report `Revoked`.
#[test]
fn a_sibling_sweeps_claim_is_not_a_race_but_a_registration_still_is() {
    let intents = OrphanIntents::default();
    let id = owner("u-web");
    let first = authorized(&intents, &id, rs("web-1"));
    let second = authorized(&intents, &id, rs("web-1"));
    assert_eq!(intents.finish_claim(&first), ClaimOutcome::Clean);
    assert_eq!(intents.finish_claim(&second), ClaimOutcome::Clean);
    assert_eq!(intents.claims(), 0);

    let first = authorized(&intents, &id, rs("web-1"));
    let second = authorized(&intents, &id, rs("web-1"));
    intents.pre_register(id);
    assert_eq!(intents.finish_claim(&first), ClaimOutcome::Revoked);
    assert_eq!(intents.finish_claim(&second), ClaimOutcome::Revoked);
}

/// The orphan pass's apply claim owns the dependent: the sweep's decision
/// answers Protected while it is registered, and a delete claim the sweep
/// recorded first is revoked so its post-CAS check fails that pass.
#[test]
fn an_apply_claim_protects_the_dependent_and_revokes_a_recorded_delete() {
    let intents = OrphanIntents::default();
    let id = owner("u-web");
    let delete = authorized(&intents, &id, rs("web-1"));
    let apply = intents.begin_apply(&id, rs("web-1"));
    assert_eq!(apply.kind, ClaimKind::Apply);
    protected(&intents, &id);
    assert_eq!(intents.finish_claim(&delete), ClaimOutcome::Revoked);
    assert_eq!(intents.finish_claim(&apply), ClaimOutcome::Clean);
    assert_eq!(intents.claims(), 0);
    // Retiring twice is harmless (idempotent per seq).
    assert_eq!(intents.finish_claim(&apply), ClaimOutcome::Revoked);
    assert_eq!(intents.claims(), 0);
}

/// Issue 3 at the claim table: a same-named successor's registration never
/// revokes the predecessor's delete claim -- nor does the predecessor's
/// registration revoke a successor's claim.
#[test]
fn claims_are_uid_scoped_like_intents() {
    let intents = OrphanIntents::default();
    let old = owner("u-old");
    let new = owner("u-new");
    let claim = authorized(&intents, &old, rs("web-1"));
    intents.pre_register(new.clone());
    assert_eq!(intents.finish_claim(&claim), ClaimOutcome::Clean);
    assert_eq!(intents.claims(), 0);

    let intents = OrphanIntents::default();
    let claim = authorized(&intents, &new, rs("web-1"));
    intents.activate(old);
    assert_eq!(intents.finish_claim(&claim), ClaimOutcome::Clean);
    assert_eq!(intents.claims(), 0);
}

/// Issue 2: only the generation the pass token snapshot may be pruned by
/// `prune_unmatched`; an intent registered after the token survives even
/// though this pass never matched it, and so does an intent a worker owns.
#[test]
fn prune_unmatched_judges_only_the_pass_generation() {
    let intents = OrphanIntents::default();
    let stale = owner("u-stale");
    intents.activate(stale.clone()); // old generation, nothing references it
    let pass = intents.begin_pass();
    intents.pre_register(owner("u-fresh")); // registered after the token
    intents.prune_unmatched(pass, &HashSet::new());
    assert!(intents
        .pending_for("Deployment", "default", "web", "u-stale")
        .is_none());
    assert!(
        intents
            .pending_for("Deployment", "default", "web", "u-fresh")
            .is_some(),
        "a newer generation survives an older pass's prune"
    );

    let flown = owner("u-flown");
    intents.activate(flown.clone());
    assert!(intents.try_begin(&flown), "a worker owns it");
    // The token is taken AFTER the hand-off, so the generation rule alone
    // would prune it: only the in-flight marker keeps it.
    let pass = intents.begin_pass();
    intents.prune_unmatched(pass, &HashSet::new());
    assert!(
        intents
            .pending_for("Deployment", "default", "web", "u-flown")
            .is_some(),
        "an in-flight intent is never pruned"
    );
}

/// Issue 2 for `prune_stale`: a same-uid live owner retires only an intent
/// of the pass's own generation; one touched after the token is left alone.
#[test]
fn prune_stale_judges_only_the_pass_generation() {
    let caches = Caches::new();
    caches.mark_all_synced();
    let intents = &caches.orphan_intents;
    let id = owner("u1");
    intents.activate(id.clone());
    let pass = intents.begin_pass();
    caches.deployments.apply_event(&live_owner_event("u1"));
    intents.pre_register(id.clone()); // a replayed hook: newer generation
    intents.prune_stale(pass, &caches);
    assert!(
        intents.phase_of(&id).is_some(),
        "touched after the token: kept"
    );
    intents.prune_stale_now(&caches);
    assert!(
        intents.is_empty(),
        "old generation + same-uid live owner: retired"
    );
}

/// Issue 5 / new term: attaching a fresh registry releases every in-flight
/// marker the aborted workers left and promotes the PENDING hand-offs whose
/// post-apply handler died with the old term, so the backstop can pick them
/// up again.
#[tokio::test]
async fn attaching_a_new_term_releases_in_flight_and_promotes_pending() {
    let intents = OrphanIntents::default();
    let applied = owner("u-applied");
    let pending = owner("u-pending");
    intents.activate(applied.clone());
    assert!(intents.try_begin(&applied));
    intents.record_failure(&applied, Duration::from_secs(60));
    intents.pre_register(pending.clone());
    assert_eq!(intents.phase_of(&pending), Some(IntentPhase::Pending));
    assert!(
        intents.take_due().is_empty(),
        "nothing due under the old term"
    );

    let (tx, rx) = mpsc::unbounded_channel();
    intents.attach_task_registry(tx);
    drop(rx);
    assert_eq!(intents.phase_of(&pending), Some(IntentPhase::Applied));
    let due: HashSet<OwnerIdentity> = intents.take_due().into_iter().collect();
    assert_eq!(
        due,
        HashSet::from([applied, pending]),
        "both handed to the new term"
    );
    assert!(intents.take_due().is_empty(), "handed off exactly once");
}

/// Second-round review (P2), term reset: every claim of the term that just
/// died is retired with it -- an apply claim whose finisher the abort
/// dropped between `begin_apply` and `finish_claim`, and a sweep's delete
/// claim whose CAS the same abort dropped. The intents stay (APPLIED, due),
/// so the dependents keep their protection through them; a zombie finisher
/// still running answers `Revoked`, never `Clean`.
#[tokio::test]
async fn a_new_term_retires_the_dead_terms_claims_but_keeps_the_intents() {
    let intents = OrphanIntents::default();
    let orphaned = owner("u-web");
    intents.activate(orphaned.clone());
    assert!(intents.try_begin(&orphaned));
    let apply = intents.begin_apply(&orphaned, rs("web-1")); // finisher aborted mid-patch
    let delete = authorized(&intents, &owner("u-gone"), rs("web-2")); // sweep CAS in flight
    assert_eq!(intents.claims(), 2);

    let (tx, rx) = mpsc::unbounded_channel();
    intents.attach_task_registry(tx);
    drop(rx);

    assert_eq!(
        intents.claims(),
        0,
        "P2: the dead term's claims are retired"
    );
    assert_eq!(
        intents.finish_claim(&apply),
        ClaimOutcome::Revoked,
        "a zombie finisher fails safe"
    );
    assert_eq!(intents.finish_claim(&delete), ClaimOutcome::Revoked);
    assert_eq!(intents.take_due(), vec![orphaned.clone()], "handed over");
    protected(&intents, &orphaned); // by the intent, not by a leaked claim
    intents.complete(&orphaned);
    match intents.authorize_deletion(&orphaned, rs("web-1")) {
        DeleteVerdict::Authorized(_) => {}
        other => panic!("no leaked claim may protect the key forever: {other:?}"),
    }
}

/// Second-round review (P2), prune scoping: an intent no worker owns is
/// retired by `prune_unmatched` / `prune_stale` TOGETHER with the dead
/// finisher's claim under its identity (the key stops being Protected
/// forever); a sibling sweep's delete claim (an owner without any intent)
/// and an in-flight intent's apply claim belong to other passes and are
/// never touched.
#[test]
fn prunes_retire_a_dead_finishers_claim_with_its_intent_and_nothing_else() {
    let caches = Caches::new();
    caches.mark_all_synced();
    let intents = &caches.orphan_intents;
    let unmatched = owner("u-unmatched");
    let stale = owner("u-stale");
    let flown = owner("u-flown");
    intents.activate(unmatched.clone());
    intents.activate(stale.clone());
    intents.activate(flown.clone());
    assert!(intents.try_begin(&flown), "a worker owns this one");
    let leaked_unmatched = intents.begin_apply(&unmatched, rs("web-1"));
    let leaked_stale = intents.begin_apply(&stale, rs("web-2"));
    let live_apply = intents.begin_apply(&flown, rs("web-3"));
    let sibling = authorized(intents, &owner("u-gone"), rs("web-4"));
    assert_eq!(intents.claims(), 4);

    // `prune_unmatched`: only `unmatched` is judged idle AND unmatched --
    // `stale` is kept by matching it, so the stale-prune act below is real.
    let pass = intents.begin_pass();
    intents.prune_unmatched(pass, &HashSet::from([stale.clone()]));
    assert!(intents.phase_of(&unmatched).is_none());
    assert_eq!(
        intents.claims(),
        3,
        "one dead claim retired with its intent"
    );
    assert_eq!(
        intents.finish_claim(&leaked_unmatched),
        ClaimOutcome::Revoked
    );
    let collected = match intents.authorize_deletion(&unmatched, rs("web-1")) {
        DeleteVerdict::Authorized(claim) => claim,
        other => panic!("the key must not stay Protected forever: {other:?}"),
    };

    // `prune_stale`: a live same-uid owner re-observed retires `stale`.
    caches.deployments.apply_event(&live_owner_event("u-stale"));
    intents.prune_stale_now(&caches);
    assert!(intents.phase_of(&stale).is_none());
    assert!(intents.phase_of(&flown).is_some(), "in flight: kept");
    assert_eq!(
        intents.finish_claim(&leaked_stale),
        ClaimOutcome::Revoked,
        "its finisher is gone: fail safe"
    );
    assert_eq!(
        intents.finish_claim(&live_apply),
        ClaimOutcome::Clean,
        "an in-flight intent's claim is never cleared"
    );
    assert_eq!(
        intents.finish_claim(&sibling),
        ClaimOutcome::Clean,
        "another pass's delete claim is never cleared"
    );
    assert_eq!(
        intents.finish_claim(&collected),
        ClaimOutcome::Clean,
        "prune_stale never touches a claim outside its own retired set"
    );
    intents.complete(&flown);
    assert_eq!(intents.claims(), 0);
}

/// The registry side of issue 5: `Closed` (a registry WAS attached, its
/// receiver is gone) must answer `Closed`, never `NoRegistry`, so no caller
/// can fall back to a detached spawn after leadership was lost.
#[tokio::test]
async fn a_closed_registry_never_answers_no_registry() {
    let intents = OrphanIntents::default();
    assert!(matches!(
        intents.submit_task(task()),
        SubmitOutcome::NoRegistry
    ));
    let (tx, rx) = mpsc::unbounded_channel();
    intents.attach_task_registry(tx);
    assert!(matches!(
        intents.submit_task(task()),
        SubmitOutcome::Submitted
    ));
    drop(rx);
    assert!(matches!(intents.submit_task(task()), SubmitOutcome::Closed));
}

fn task() -> super::gc_tasks::GcTask {
    super::gc_tasks::GcTask::Retry {
        client: super::gc_orphan_test_support::storage_client(),
        caches: std::sync::Arc::new(Caches::new()),
        identity: owner("u-web"),
    }
}
