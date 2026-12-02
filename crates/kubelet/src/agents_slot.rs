//! T7.7 (Q63) review: the per-attempt `killers` slot lease of the Agent
//! run loop (`agents.rs`), split out of it to respect the file-size budget.
//!
//! One slot per `namespace/name` key names the object INSTANCE (`uid`) AND
//! the exact ATTEMPT (`token`). The token is the fence for the same-uid
//! unbind -> rebind race: the unbind cancels attempt #1, the rebind spawns
//! attempt #2 under the SAME key and uid, and attempt #1's delayed
//! `SlotGuard::drop` (or the orphan-reset marker's expiry timer) must not
//! remove attempt #2's slot -- the run loop uses slot presence to avoid a
//! duplicate spawn, so losing the slot would start a second process for the
//! same Agent. Every attempt-scoped removal is token-fenced
//! ([`take_attempt_slot`]).
//!
//! Lease invariant (T7.7 no-overlap review): the key stays leased from
//! [`SlotGuard::acquire`] until the guard drops -- which `execute_one`
//! does only AFTER `run_attempt` returned, i.e. after the attempt's own
//! teardown (process kill / broker revoke / dir cleanup) ran.
//! [`cancel_slot`] (DELETED / unbind / vanished from the LIST / another
//! instance) therefore SIGNALS the active attempt -- its receiver turns
//! `false`, the verdict loops and the pre-spawn `attempt_alive` gates exit
//! on it -- and never removes its slot: the attempt releases the lease
//! itself. [`SlotGuard::acquire`] refuses an occupied key structurally, so
//! the replacement -- of the SAME instance (rebind) or a NEW one (delete +
//! re-create) -- cannot start until the old guard dropped: two attempts of
//! one key never overlap. The ONE ownerless occupant is the orphan-reset
//! MARKER ([`install_reset_marker`]): nothing runs behind it, so a cancel
//! removes it at once -- a rebind, a re-create, and (L4) ONLY the SAME
//! instance's `Pending`/`Restarted` echo -- the very write the reset made,
//! the event the marker waits for -- so the next attempt never waits out
//! its TTL; any other same-instance echo leaves it to the token-fenced
//! expiry timer, the backstop.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{watch, Mutex};

/// Bounded spin on `try_lock` for the drop path (H3): every holder of the
/// `killers` lock drops it before any `.await`.
const SLOT_SPINS: usize = 16;

/// Monotonic attempt-token source (process-wide; tokens are never reused).
static NEXT_ATTEMPT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Unique per-ATTEMPT generation of a [`KillSlot`]. `uid` alone cannot
/// distinguish two attempts of one object instance (the same-uid unbind ->
/// rebind race); the token can, and every attempt-scoped removal is fenced
/// on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttemptToken(u64);

fn next_attempt_token() -> AttemptToken {
    AttemptToken(NEXT_ATTEMPT_TOKEN.fetch_add(1, Ordering::Relaxed))
}

/// Who stands behind a [`KillSlot`] (T7.7 no-overlap review): an ATTEMPT
/// owns the key through its [`SlotGuard`] -- a cancel signals it and the
/// guard releases the key after the teardown; a MARKER is ownerless -- a
/// cancel removes it at once, its expiry timer being the backstop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotOwner {
    Attempt,
    Marker,
}

/// One kill-switch slot, keyed by `namespace/name`: `true` = keep going,
/// `false` = die now (also guards an in-flight orphan reset so it patches
/// once, not per beat). `uid` names the object INSTANCE the slot was
/// acquired for (Q37 review); `token` names the exact ATTEMPT within that
/// instance (T7.7 review); `owner` tells a live attempt from the
/// ownerless reset marker (the lease invariant above).
#[derive(Debug)]
pub(crate) struct KillSlot {
    pub(crate) uid: String,
    pub(crate) token: AttemptToken,
    pub(crate) tx: watch::Sender<bool>,
    pub(crate) owner: SlotOwner,
}

/// All live kill slots, keyed by `namespace/name`.
pub(crate) type Killers = Arc<Mutex<BTreeMap<String, KillSlot>>>;

/// H3 (C14): the `killers` slot lease of one attempt. `run_task` takes the
/// slot and hands the guard to the attempt task; `Drop` removes the key on
/// EVERY exit -- return, panic unwind, task cancellation -- so a panicking
/// `run_attempt` can no longer pin the Agent out of the scan (the slot is
/// exactly what keeps the loop from re-spawning it). The release is
/// token-fenced: it only removes THIS attempt's slot, never a newer
/// attempt of the same instance. `execute_one` holds it until the attempt
/// AND its teardown are over, which is what makes the lease invariant
/// above hold.
pub(crate) struct SlotGuard {
    killers: Killers,
    key: String,
    uid: String,
    token: AttemptToken,
}

impl SlotGuard {
    /// Lease `key` for `uid` under a fresh attempt token; returns the
    /// guard plus its kill-switch receiver. `None` when the key is ALREADY
    /// leased -- by a live attempt (the cancelled previous attempt still
    /// tearing down, of the same or of another instance) or by an
    /// orphan-reset marker. The slot is never overwritten: an overwrite
    /// would drop the holder's sender (its attempt could no longer be
    /// cancelled) while a second attempt started behind its back. The
    /// caller skips this scan and retries once the holder released it.
    pub(crate) async fn acquire(
        killers: Killers,
        key: &str,
        uid: &str,
    ) -> Option<(Self, watch::Receiver<bool>)> {
        let token = next_attempt_token();
        let (tx, rx) = watch::channel(true);
        {
            let mut slots = killers.lock().await;
            if slots.contains_key(key) {
                return None;
            }
            slots.insert(
                key.to_string(),
                KillSlot {
                    uid: uid.to_string(),
                    token,
                    tx,
                    owner: SlotOwner::Attempt,
                },
            );
        }
        Some((
            Self {
                killers,
                key: key.to_string(),
                uid: uid.to_string(),
                token,
            },
            rx,
        ))
    }

    /// This attempt's token (the identity its release is fenced on).
    #[cfg(test)]
    pub(crate) fn token(&self) -> AttemptToken {
        self.token
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if !release_slot(&self.killers, &self.key, &self.uid, self.token) {
            tracing::debug!(target: "init-pro", agent = %self.key,
                "killers slot release deferred to the runtime (C14)");
        }
    }
}

/// The orphan-reset marker (H3/C14): a slot that keeps the run loop from
/// re-spawning until the watch delivers `Pending`; the timer is the
/// backstop when it never does. The marker and its expiry carry a fresh
/// attempt token, so a delayed timer can only remove THIS marker -- never a
/// newer attempt of the same instance that took the key after the marker
/// was cancelled (the same-uid unbind -> rebind race). Like
/// [`SlotGuard::acquire`] it refuses an occupied key (`None`, no timer):
/// a marker overwriting a live attempt would orphan that attempt's
/// sender. Returns the timer's join handle so a test can await it;
/// production drops (detaches) it.
pub(crate) async fn install_reset_marker(
    killers: Killers,
    key: &str,
    uid: &str,
    ttl: Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let token = next_attempt_token();
    let (tx, _rx) = watch::channel(true);
    {
        let mut slots = killers.lock().await;
        if slots.contains_key(key) {
            tracing::debug!(target: "init-pro", agent = %key,
                "orphan reset marker not installed: the key is leased");
            return None;
        }
        slots.insert(
            key.to_string(),
            KillSlot {
                uid: uid.to_string(),
                token,
                tx,
                owner: SlotOwner::Marker,
            },
        );
    }
    let (key, uid) = (key.to_string(), uid.to_string());
    Some(tokio::spawn(async move {
        tokio::time::sleep(ttl).await;
        expire_marker(&killers, &key, &uid, token).await;
    }))
}

/// The reset marker's expiry: the token-fenced removal the timer performs.
async fn expire_marker(killers: &Killers, key: &str, uid: &str, token: AttemptToken) {
    let mut slots = killers.lock().await;
    take_attempt_slot(&mut slots, key, uid, token);
}

/// Pure map edit: take `key`'s slot iff it is exactly the attempt
/// (`uid`, `token`) -- an attempt's OWN release (guard drop, reset timer).
/// A slot of any other attempt -- including a NEWER attempt of the SAME
/// instance (same uid, different token) -- is left alone.
pub(crate) fn take_attempt_slot(
    slots: &mut BTreeMap<String, KillSlot>,
    key: &str,
    uid: &str,
    token: AttemptToken,
) -> Option<KillSlot> {
    let ours = slots
        .get(key)
        .is_some_and(|s| s.uid == uid && s.token == token);
    ours.then(|| slots.remove(key)).flatten()
}

/// What one cancel found at the key (the pure map edit below returns it so
/// the lease semantics are unit-testable without a runtime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    /// Nothing to cancel: no slot, or the slot IS the named instance's own
    /// live ATTEMPT (the MODIFIED echo of a running attempt's status
    /// write -- it keeps running and releases the key itself).
    NotApplicable,
    /// A live attempt was told to die; its slot STAYS leased until the
    /// attempt's guard drops (the lease invariant: no overlap).
    Signalled,
    /// An ownerless reset marker was removed at once.
    MarkerRemoved,
}

/// Pure map edit of [`cancel_slot`]: signal the slot of `key` -- `None`:
/// every instance (DELETED / MODIFIED unbind / a key that vanished from
/// the LIST); `Some(uid)`: ONLY a slot of ANOTHER instance, so a re-created
/// Agent stops the OLD instance's attempt (it tears down and releases the
/// key) while the new instance's own attempt (same uid) keeps running
/// through its status-write echoes. An attempt keeps its slot (it releases
/// it after its teardown); the ownerless marker is removed here:
///   * by every instance-agnostic cancel (`None`) -- a rebind, a re-create,
///     a relist that saw the key vanish;
///   * by the SAME instance only through `reset_echo` (L4): the echo IS the
///     reset's own `Pending`/`Restarted` write (`objs::is_reset_echo`), the
///     very "the loop saw Pending" event the marker waits for, so the key
///     is freed at once instead of after the TTL. Any OTHER same-instance
///     echo (a lagging `Running` write, a Pending the user wrote) leaves
///     the marker to its token-fenced TTL: a write that was not the reset
///     must never open the key while the reset itself may still land.
pub(crate) fn cancel_slot_in(
    slots: &mut BTreeMap<String, KillSlot>,
    key: &str,
    uid: Option<&str>,
    reset_echo: bool,
) -> CancelOutcome {
    let Some(slot) = slots.get(key) else {
        return CancelOutcome::NotApplicable;
    };
    let same_instance = uid.is_some_and(|uid| slot.uid == uid);
    match slot.owner {
        // The live attempt's own echo: it keeps running and releases the
        // key itself.
        SlotOwner::Attempt if same_instance => return CancelOutcome::NotApplicable,
        // L4: not the reset's own write -- the marker stays.
        SlotOwner::Marker if same_instance && !reset_echo => return CancelOutcome::NotApplicable,
        _ => {}
    }
    let _ = slot.tx.send(false);
    if slot.owner == SlotOwner::Marker {
        slots.remove(key);
        CancelOutcome::MarkerRemoved
    } else {
        CancelOutcome::Signalled
    }
}

/// Synchronous best-effort removal for the drop path: a short `try_lock`
/// spin, then a detached async removal when a runtime is live (a `Drop`
/// cannot await). `true` = resolved inline (removed, or not ours).
pub(crate) fn release_slot(killers: &Killers, key: &str, uid: &str, token: AttemptToken) -> bool {
    for _ in 0..SLOT_SPINS {
        if let Ok(mut slots) = killers.try_lock() {
            take_attempt_slot(&mut slots, key, uid, token);
            return true;
        }
        std::thread::yield_now();
    }
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let (killers, key, uid) = (Arc::clone(killers), key.to_string(), uid.to_string());
        runtime.spawn(async move {
            let mut slots = killers.lock().await;
            take_attempt_slot(&mut slots, &key, &uid, token);
        });
    }
    false
}

/// Cancel the in-flight attempt of `key` (see [`cancel_slot_in`]): the
/// matching attempt's receiver turns `false` while its slot stays leased
/// until the attempt's guard drops; the ownerless reset marker is removed
/// at once -- whatever `uid` the echo carries, except the SAME instance's
/// echo, which clears it only as the reset's own write (`reset_echo`, L4);
/// the named instance's own live attempt (a status echo) is untouched.
pub(crate) async fn cancel_slot(killers: &Killers, key: &str, uid: Option<&str>, reset_echo: bool) {
    let mut slots = killers.lock().await;
    cancel_slot_in(&mut slots, key, uid, reset_echo);
}

#[cfg(test)] // T7.7 review: the no-overlap LEASE cases (split for the file-size cap)
#[path = "agents_slot_lease_tests.rs"]
mod lease_tests;

#[cfg(test)] // T7.7 review: the token-fence cases (same split, same case set)
#[path = "agents_slot_fence_tests.rs"]
mod fence_tests;
