//! T7.7 (Q63) review: the no-overlap LEASE of the per-attempt `killers`
//! slot. The regressions are the same-uid unbind -> rebind race and the
//! delete + re-create (new uid) race: a cancel SIGNALS the attempt and its
//! slot stays leased until the attempt's guard drops, [`SlotGuard::acquire`]
//! refuses the occupied key, so the replacement attempt cannot start
//! before the old one is done. The ownerless reset marker alone is removed
//! at once by a cancel. All cases are deterministic (no wall-clock races).
//!
//! The token-fence half (stale guard release / stale reset timer / pending
//! echo / pure `take_attempt_slot` map edit) lives in
//! `agents_slot_fence_tests.rs`; the split is by responsibility only, the
//! case set (names, assertions, coverage) is unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{watch, Mutex};

use super::*;

const KEY: &str = "default/ag-1";
const UID: &str = "uid-1";

async fn slot_token(killers: &Killers, key: &str) -> Option<AttemptToken> {
    killers.lock().await.get(key).map(|s| s.token)
}

async fn slot_uid(killers: &Killers, key: &str) -> Option<String> {
    killers.lock().await.get(key).map(|s| s.uid.clone())
}

async fn acquire(killers: &Killers, key: &str, uid: &str) -> (SlotGuard, watch::Receiver<bool>) {
    SlotGuard::acquire(Arc::clone(killers), key, uid)
        .await
        .expect("a free key is leased")
}

/// THE same-UID regression (unbind -> rebind): the cancel tells attempt #1
/// to die but the key stays leased by it -- the rebind's attempt #2 (same
/// uid) is REFUSED while #1's guard lives -- and only #1's own guard drop
/// releases the key for #2. Nothing ever removed #1's slot behind its back.
#[tokio::test]
async fn same_uid_cancel_keeps_the_key_leased_until_the_old_guard_drops() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old, old_rx) = acquire(&killers, KEY, UID).await;
    let old_token = old.token();

    // The unbind: attempt #1 is told to die ... and keeps the lease.
    cancel_slot(&killers, KEY, None, false).await;
    assert!(!*old_rx.borrow(), "attempt #1 is told to die");
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(old_token),
        "the key stays leased"
    );
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some(UID));

    // The rebind: attempt #2 of the SAME instance cannot start yet.
    assert!(
        SlotGuard::acquire(Arc::clone(&killers), KEY, UID)
            .await
            .is_none(),
        "a replacement must not overlap the attempt it replaces"
    );
    // Neither can the orphan-reset marker overwrite a live attempt.
    assert!(
        install_reset_marker(Arc::clone(&killers), KEY, UID, Duration::from_secs(1))
            .await
            .is_none()
    );

    // Attempt #1 finishes its teardown: its guard drops, the key frees up.
    drop(old);
    assert_eq!(
        slot_token(&killers, KEY).await,
        None,
        "the guard drop released the key"
    );

    let (new, new_rx) = acquire(&killers, KEY, UID).await;
    assert_ne!(new.token(), old_token, "a fresh attempt token");
    assert!(*new_rx.borrow(), "the new attempt keeps going");
    // The new attempt stays cancellable through the map (what the slot is for).
    cancel_slot(&killers, KEY, None, false).await;
    assert!(!*new_rx.borrow(), "the new attempt is told to die");
    drop(new);
    assert!(killers.lock().await.is_empty());
}

/// THE new-UID regression (delete + re-create): the re-create cancels ONLY
/// the old instance's attempt -- it is signalled and keeps the lease until
/// its guard drops -- and the new instance's attempt is refused until then.
/// The new instance's own MODIFIED echo (same uid) never touches it.
#[tokio::test]
async fn new_uid_cancel_keeps_the_key_leased_until_the_old_guard_drops() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old, old_rx) = acquire(&killers, KEY, UID).await;
    let old_token = old.token();

    cancel_slot(&killers, KEY, Some("uid-2"), false).await; // the re-create (MODIFIED)
    assert!(
        !*old_rx.borrow(),
        "the old instance's attempt is told to die"
    );
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(old_token),
        "still leased by uid-1"
    );
    assert!(
        SlotGuard::acquire(Arc::clone(&killers), KEY, "uid-2")
            .await
            .is_none(),
        "the new instance's attempt must not overlap the old one"
    );

    drop(old);
    assert_eq!(slot_token(&killers, KEY).await, None);

    let (new, new_rx) = acquire(&killers, KEY, "uid-2").await;
    assert_ne!(new.token(), old_token);
    // Every status write of the new attempt echoes as a MODIFIED of uid-2:
    // the re-create cancellation keys on ANOTHER uid, so the echo is a no-op.
    cancel_slot(&killers, KEY, Some("uid-2"), false).await;
    assert!(*new_rx.borrow(), "the same-uid echo never cancels");
    assert_eq!(
        slot_uid(&killers, KEY).await.as_deref(),
        Some("uid-2"),
        "the slot stays"
    );
    // A DELETED (uid = None) does reach it.
    cancel_slot(&killers, KEY, None, false).await;
    assert!(
        !*new_rx.borrow(),
        "a delete kills whichever attempt owns the key"
    );
    drop(new);
    assert!(killers.lock().await.is_empty());
}

/// The lease invariant, stated for a free key: acquire -> cancel -> the key
/// is still occupied -> the holder's sender is intact (its receiver is
/// still live: `changed()` waits instead of erroring) -> drop -> free.
#[tokio::test]
async fn a_cancelled_attempt_keeps_its_sender_and_slot_until_it_drops() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (guard, mut rx) = acquire(&killers, KEY, UID).await;
    cancel_slot(&killers, KEY, None, false).await;
    assert!(killers.lock().await.contains_key(KEY));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), rx.changed())
            .await
            .is_ok(),
        "the cancellation is observable (changed() resolves)"
    );
    assert!(!*rx.borrow_and_update());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), rx.changed())
            .await
            .is_err(),
        "no further change: the sender is intact, not dropped"
    );
    drop(guard);
    assert!(
        rx.changed().await.is_err(),
        "the guard drop closed the channel"
    );
    assert!(killers.lock().await.is_empty());
}

/// A marker slot of `uid` at `KEY` (no receiver: nothing runs behind it,
/// like production).
fn marker(slots: &mut BTreeMap<String, KillSlot>, uid: &str) {
    let (tx, _rx) = watch::channel(true);
    slots.insert(
        KEY.to_string(),
        KillSlot {
            uid: uid.to_string(),
            token: AttemptToken(7),
            tx,
            owner: SlotOwner::Marker,
        },
    );
}

/// Pure map edits: a live attempt is signalled and kept, the ownerless
/// marker is removed at once -- under the same instance's echo ONLY when it
/// is the reset's own `Pending`/`Restarted` write (L4); any other
/// same-instance echo (a lagging `Running` write, a user's Pending) leaves
/// it to its TTL -- the live attempt's same-uid echo and a missing key are
/// no-ops, for both the object-level (`None`) and the re-create-level
/// (`Some`) cancel.
#[tokio::test]
async fn cancel_signals_an_attempt_and_removes_only_an_ownerless_marker() {
    let mut slots = BTreeMap::new();
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, None, false),
        CancelOutcome::NotApplicable
    );

    marker(&mut slots, UID);
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, Some(UID), true),
        CancelOutcome::MarkerRemoved,
        "the SAME instance's Pending/Restarted echo is the event the marker waits for: removed at once"
    );
    assert!(slots.is_empty(), "removed at once, not merely signalled");

    // L4: the same instance, but NOT the reset's write -- the marker stays
    // (the reset may still be in flight; the TTL is the backstop).
    marker(&mut slots, UID);
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, Some(UID), false),
        CancelOutcome::NotApplicable,
        "a same-uid echo that is not the reset write leaves the marker"
    );
    assert!(
        slots
            .get(KEY)
            .is_some_and(|s| s.owner == SlotOwner::Marker && s.uid == UID),
        "the marker (same uid, ownerless) is intact"
    );

    // Another instance: removed whatever the echo says (a re-create never
    // waits out the old marker).
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, Some("uid-2"), false),
        CancelOutcome::MarkerRemoved,
        "a re-create never waits out the old marker"
    );
    assert!(slots.is_empty(), "removed at once, not merely signalled");

    marker(&mut slots, UID);
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, None, false),
        CancelOutcome::MarkerRemoved,
        "an unbind / delete removes the ownerless marker too"
    );
    assert!(slots.is_empty());

    let (tx, rx) = watch::channel(true);
    slots.insert(
        KEY.to_string(),
        KillSlot {
            uid: UID.to_string(),
            token: AttemptToken(8),
            tx,
            owner: SlotOwner::Attempt,
        },
    );
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, Some("uid-2"), false),
        CancelOutcome::Signalled
    );
    assert!(!*rx.borrow(), "told to die");
    assert!(slots.contains_key(KEY), "and still leased");
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, Some(UID), true),
        CancelOutcome::NotApplicable,
        "the live attempt's own echo -- even a reset-shaped one -- never touches it"
    );
    assert_eq!(
        cancel_slot_in(&mut slots, KEY, None, false),
        CancelOutcome::Signalled
    );
    assert!(
        slots.contains_key(KEY),
        "a delete never removes an attempt's slot"
    );
}

/// `acquire` never overwrites: a second lease of an occupied key is
/// refused and the holder's slot (uid, token, live sender) is untouched.
#[tokio::test]
async fn acquire_structurally_refuses_an_occupied_key() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (first, mut rx) = acquire(&killers, KEY, UID).await;
    let token = first.token();
    for uid in [UID, "uid-2"] {
        assert!(SlotGuard::acquire(Arc::clone(&killers), KEY, uid)
            .await
            .is_none());
    }
    let held = killers.lock().await;
    let slot = held.get(KEY).expect("the holder keeps its slot");
    assert_eq!((slot.uid.as_str(), slot.token), (UID, token));
    assert_eq!(slot.owner, SlotOwner::Attempt);
    drop(held);
    assert!(*rx.borrow(), "the holder was never signalled");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), rx.changed())
            .await
            .is_err(),
        "... and no cancellation is pending for it"
    );
    drop(first);
    assert!(
        rx.changed().await.is_err(),
        "the ORIGINAL sender closes with the guard"
    );
    assert!(killers.lock().await.is_empty());
}

/// `install_reset_marker` refuses an occupied key too (`None`, no timer):
/// a marker overwriting a live attempt would orphan that attempt's sender.
#[tokio::test]
async fn reset_marker_never_overwrites_a_live_attempt() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (attempt, rx) = acquire(&killers, KEY, UID).await;
    assert!(
        install_reset_marker(Arc::clone(&killers), KEY, UID, Duration::from_secs(1))
            .await
            .is_none()
    );
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some(UID));
    assert_eq!(
        killers.lock().await.get(KEY).map(|s| s.owner),
        Some(SlotOwner::Attempt)
    );
    assert!(*rx.borrow());
    drop(attempt);
    // A free key takes the marker.
    assert!(
        install_reset_marker(Arc::clone(&killers), KEY, UID, Duration::from_secs(1))
            .await
            .is_some()
    );
    assert_eq!(
        killers.lock().await.get(KEY).map(|s| s.owner),
        Some(SlotOwner::Marker)
    );
}
