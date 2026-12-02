//! T7.7 (Q63) review: the token fence of the per-attempt `killers` slot.
//! A stale release (delayed guard drop / reset-marker expiry timer) can
//! only take its OWN token; the same-uid `Pending` echo clears the
//! ownerless reset marker at once (the rebind never waits out the TTL) and
//! the marker's delayed timer body stays token-fenced afterwards. All
//! cases are deterministic (no wall-clock races; the timer body is driven
//! directly).
//!
//! The no-overlap LEASE half lives in `agents_slot_lease_tests.rs`; the
//! split is by responsibility only, the case set (names, assertions,
//! coverage) is unchanged.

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

async fn acquire(killers: &Killers, key: &str, uid: &str) -> (SlotGuard, watch::Receiver<bool>) {
    SlotGuard::acquire(Arc::clone(killers), key, uid)
        .await
        .expect("a free key is leased")
}

/// The stale guard drop: attempt #1's raw `release_slot` (the deferred
/// runtime path of a contended drop, H3/C14) runs with the OLD token after
/// attempt #2 took the key -- the token fence leaves #2 alone.
#[tokio::test]
async fn same_uid_stale_guard_release_cannot_remove_the_new_attempt_slot() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old, _old_rx) = acquire(&killers, KEY, UID).await;
    let old_token = old.token();
    cancel_slot(&killers, KEY, None, false).await; // the unbind
    drop(old); // attempt #1 is done; the key is free
    assert_eq!(slot_token(&killers, KEY).await, None);

    let (new, new_rx) = acquire(&killers, KEY, UID).await; // rebind
    assert_ne!(new.token(), old_token);

    // A stale release of attempt #1 (same uid, old token) is a no-op.
    assert!(release_slot(&killers, KEY, UID, old_token));
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(new.token()),
        "the stale release removed the new attempt's slot"
    );
    assert!(*new_rx.borrow(), "the new attempt keeps going");
    drop(new);
}

/// The other same-uid path: the orphan-reset marker's expiry timer. The
/// marker is ownerless: the unbind removes it AT ONCE (the rebind never
/// waits out the TTL), a new attempt of the same instance takes the key,
/// and the marker's delayed timer fires afterwards -- token-fenced, it
/// must only take its own (already gone) marker.
#[tokio::test]
async fn same_uid_stale_reset_timer_cannot_remove_the_new_attempt_slot() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    // Arm the marker's expiry with a real delay; the timer BODY is driven
    // directly below (deterministic), then the real timer runs too and is
    // equally token-fenced.
    let expiry = install_reset_marker(Arc::clone(&killers), KEY, UID, Duration::from_millis(40))
        .await
        .expect("a free key takes the marker");
    let marker_token = slot_token(&killers, KEY).await.expect("marker installed");

    cancel_slot(&killers, KEY, None, false).await; // the unbind
    assert_eq!(
        slot_token(&killers, KEY).await,
        None,
        "the ownerless marker goes at once"
    );
    let (new, new_rx) = acquire(&killers, KEY, UID).await; // the rebind, immediately

    // The timer body with the OLD token, after the new attempt took the key.
    expire_marker(&killers, KEY, UID, marker_token).await;
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(new.token()),
        "the stale timer removed the new attempt's slot"
    );
    assert!(*new_rx.borrow(), "the new attempt keeps going");

    // The real timer runs as well (40 ms) and is fenced the same way.
    expiry.await.expect("timer task");
    assert_eq!(slot_token(&killers, KEY).await, Some(new.token()));
    drop(new);
}

/// THE long-run regression (same-uid echo): the orphan reset writes
/// `Pending`, and the watch echoes that very write back under the SAME
/// uid. The echo IS the "the loop saw Pending" event the marker waits for,
/// so it must clear the marker at once -- before, a same-uid cancel was a
/// no-op and the next attempt waited out the whole marker TTL for nothing.
/// L4: ONLY the reset's own write does -- a same-uid echo that is not
/// `Pending`/`Restarted` (the lagging `Running` write of the dead attempt)
/// leaves the marker to its TTL, so the key never opens on a write that
/// was not the reset. Deterministic: no sleep before the re-acquire; the
/// stale timer body is driven directly and must still be token-fenced.
#[tokio::test]
async fn same_uid_pending_echo_clears_the_marker_without_waiting_for_the_ttl() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let expiry = install_reset_marker(Arc::clone(&killers), KEY, UID, Duration::from_millis(40))
        .await
        .expect("a free key takes the marker");
    let marker_token = slot_token(&killers, KEY).await.expect("marker installed");

    // L4: a same-uid echo that is NOT the reset's write (agents.rs passes
    // `is_reset_echo`, false for a lagging Running write) is a no-op.
    cancel_slot(&killers, KEY, Some(UID), false).await;
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(marker_token),
        "a same-uid echo that is not the reset write leaves the marker"
    );
    assert!(
        SlotGuard::acquire(Arc::clone(&killers), KEY, UID)
            .await
            .is_none(),
        "the key stays leased"
    );

    // The watch path's echo of the marker's own `Pending`/`Restarted`
    // write (agents.rs calls cancel_slot with Some(view.uid) and
    // `is_reset_echo` for every MODIFIED event).
    cancel_slot(&killers, KEY, Some(UID), true).await;
    assert_eq!(
        slot_token(&killers, KEY).await,
        None,
        "the same-uid reset echo clears the ownerless marker at once"
    );
    let (new, new_rx) = acquire(&killers, KEY, UID).await; // the next attempt, immediately
    assert!(*new_rx.borrow());

    // The marker's timer body with the OLD token, after the new attempt
    // took the key: fenced -- and so is the real timer task.
    expire_marker(&killers, KEY, UID, marker_token).await;
    assert_eq!(slot_token(&killers, KEY).await, Some(new.token()));
    expiry.await.expect("timer task");
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(new.token()),
        "the stale timer removed the new attempt's slot"
    );
    assert!(*new_rx.borrow(), "the new attempt keeps going");
    drop(new);
    assert!(killers.lock().await.is_empty());
}

/// Pure map-edit fence: only the exact `(uid, token)` may take the slot --
/// an older token of the same uid and a wrong uid are both left alone.
#[test]
fn take_attempt_slot_requires_the_exact_attempt() {
    let mut slots = BTreeMap::new();
    let (tx, _rx) = watch::channel(true);
    slots.insert(
        KEY.to_string(),
        KillSlot {
            uid: UID.to_string(),
            token: AttemptToken(2),
            tx,
            owner: SlotOwner::Attempt,
        },
    );
    assert!(take_attempt_slot(&mut slots, KEY, UID, AttemptToken(1)).is_none());
    assert!(
        slots.contains_key(KEY),
        "an older attempt's token must not take the slot"
    );
    assert!(take_attempt_slot(&mut slots, KEY, "other-uid", AttemptToken(2)).is_none());
    assert!(
        slots.contains_key(KEY),
        "another instance's release must not take the slot"
    );
    assert!(take_attempt_slot(&mut slots, KEY, UID, AttemptToken(2)).is_some());
    assert!(
        !slots.contains_key(KEY),
        "the exact attempt takes its own slot"
    );
}
