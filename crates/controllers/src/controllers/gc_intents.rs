//! Orphan-intent registry + epoch-scoped pruning (TODO **T3.1b**, decision
//! **Q20**). The registry lives here; the destructive-claim half of the
//! shared coordination lives in [`super::gc_claims`] and the leadership task
//! registry in [`super::gc_tasks`].
//!
//! Why this module exists: [`super::gc::handle_owner_deleted`] runs in a
//! task spawned from the informer's DELETE handler. Between "the owner left
//! the cache" (`ObjectStore::apply_event`) and "the last dependent lost its
//! ownerReference" there is a window in which the 2s backstop sweep used to
//! observe the owner as absent and cascade-delete the very dependents an
//! `Orphan` propagation policy promised to keep.
//!
//! The fix has two halves:
//!
//! 1. the intent is registered **synchronously BEFORE the cache changes**:
//!    the informer's pre-apply hook ([`crate::informer::PreApplyHook`]) runs
//!    [`super::gc::register_orphan_delete`] ahead of `apply_event`, so a
//!    backstop sweep that fires after the owner left the cache already sees
//!    it;
//! 2. [`super::gc::sweep`] skips every dependent whose owner matches a
//!    pending intent (uid-strict, see [`super::gc_orphan_identity`]) and the
//!    backstop re-triggers a failed pass ([`super::gc_orphan::poke_due`]).
//!
//! Two-phase lifecycle ([`IntentPhase`]): the pre-apply registration is
//! PENDING while the owner is still cached -- at that instant a live owner
//! says nothing about the intent, so `prune_stale` must NOT retire it --
//! and the post-apply handler ([`super::gc::handle_owner_deleted`])
//! ACTIVATES it (APPLIED) once the cache no longer holds the owner; from
//! then on it is judged like any direct registration.
//!
//! Matching is uid-strict: a pending intent for uid `u1` never covers a
//! dependent whose ownerReference names `u2`, so a deleted-then-recreated
//! owner cannot have its successor's children protected forever. Stale
//! intents are pruned in [`super::gc::sweep`] -- but only against a
//! generation: every intent carries the coordination epoch of its last
//! touch and a pass may prune only intents untouched since its own
//! [`PassToken`] (issue 2). `prune_stale` is additionally uid-STRICT: a
//! same-named successor must never retire its predecessor's intent (issue
//! 3), or the predecessor's child reads as dangling and is reaped.
//!
//! Per-dependent isolation: one dependent's CAS conflict or storage error
//! never stops the pass from processing the others; the pass only reports
//! the first failure so the caller can retry.
//!
//! Boundary (acknowledged, unchanged): the registry is PROCESS-LOCAL MEMORY
//! with no crash safety. A restart loses every pending intent, and the next
//! sweep may cascade dependents an Orphan delete promised to keep (Q20: v1
//! models no uid tombstones). A deletion a relist only discovers (synthetic
//! DELETE with `prev: None`) carries no owner object and can never register
//! an intent. There is no process-global singleton: the registry is an
//! explicit field of [`super::Caches`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::mpsc;

use super::gc_claims::{prune_intents, revoke_matching_claims, PassToken};
use super::gc_orphan_identity::{owner_ref_matches, OwnerIdentity};
use super::gc_tasks::{GcTask, GcTaskRegistry, SubmitOutcome};
use super::Caches;

/// Two-phase lifecycle of one intent (Q20). The pre-apply hook registers
/// PENDING while the owner is STILL in the informer cache; the post-apply
/// handler activates it (APPLIED) once the cache no longer holds the owner.
/// Only an APPLIED intent may be retired by `prune_stale` (a live owner
/// means "stale DELETE / successor" only after the removal was applied) or
/// handed to the backstop by `take_due` (the handler owns the first
/// hand-off).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntentPhase {
    Pending,
    Applied,
}

/// Retry/backoff bookkeeping plus the coordination epoch of the last touch.
#[derive(Debug)]
pub(crate) struct IntentState {
    pub(super) phase: IntentPhase,
    pub(super) epoch: u64,
    /// `None` = a retry may start immediately.
    next_attempt: Option<Instant>,
    /// True while a worker task owns the retry loop for this identity.
    in_flight: bool,
}

impl IntentState {
    fn new(phase: IntentPhase, epoch: u64) -> Self {
        Self {
            phase,
            epoch,
            next_attempt: None,
            in_flight: false,
        }
    }
}

/// Shared coordination state. `pub(super)` so the claim half in
/// [`super::gc_claims`] can maintain the same lock-protected map; no other
/// module may touch it.
#[derive(Debug, Default)]
pub(crate) struct CoordState {
    pub(super) epoch: u64,
    pub(super) claim_seq: u64,
    pub(super) intents: HashMap<OwnerIdentity, IntentState>,
    pub(super) claims: HashMap<super::gc_claims::DependentKey, super::gc_claims::Claim>,
}

pub(super) fn bump(state: &mut CoordState) -> u64 {
    state.epoch = state.epoch.wrapping_add(1);
    state.epoch
}

/// Process-local registry of pending Orphan deletions + the shared
/// destructive-claim table (Q20). Explicitly shared through [`Caches`],
/// never a process-global singleton. The mutex is only ever held for map
/// operations -- never across an await.
#[derive(Default)]
pub(crate) struct OrphanIntents {
    pub(super) state: Mutex<CoordState>,
    pub(super) tasks: GcTaskRegistry,
}

impl fmt::Debug for OrphanIntents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("OrphanIntents")
            .field("epoch", &state.epoch)
            .field("intents", &state.intents.keys().collect::<Vec<_>>())
            .field("claims", &state.claims.len())
            .finish()
    }
}

impl OrphanIntents {
    pub(super) fn lock(&self) -> MutexGuard<'_, CoordState> {
        self.state.lock().expect("orphan intents poisoned")
    }

    /// Snapshot the coordination epoch before a pass judges anything.
    pub(crate) fn begin_pass(&self) -> PassToken {
        PassToken {
            epoch: self.lock().epoch,
        }
    }

    /// Snapshot `(intents_empty, epoch)` for the steady-state GC fence (09-3).
    pub(crate) fn fence_state(&self) -> (bool, u64) {
        let state = self.lock();
        (
            state.intents.is_empty() && state.claims.is_empty(),
            state.epoch,
        )
    }

    /// PRE-apply registration (informer hook): insert PENDING. Idempotent;
    /// an entry that is already APPLIED keeps its phase and retry state.
    /// Any touch advances the intent's generation so an older pass cannot
    /// prune it, and revokes matching in-flight delete claims.
    pub(crate) fn pre_register(&self, identity: OwnerIdentity) {
        let mut state = self.lock();
        let epoch = bump(&mut state);
        match state.intents.get_mut(&identity) {
            Some(intent) => intent.epoch = epoch,
            None => {
                state.intents.insert(
                    identity.clone(),
                    IntentState::new(IntentPhase::Pending, epoch),
                );
            }
        }
        revoke_matching_claims(&mut state, &identity);
    }

    /// Activation (post-apply handler): promote an existing entry to APPLIED
    /// -- keeping its retry state, so a replayed DELETE never resets the
    /// backoff -- or insert it APPLIED (direct callers without a hook).
    pub(crate) fn activate(&self, identity: OwnerIdentity) {
        let mut state = self.lock();
        let epoch = bump(&mut state);
        match state.intents.get_mut(&identity) {
            Some(intent) => {
                intent.phase = IntentPhase::Applied;
                intent.epoch = epoch;
            }
            None => {
                state.intents.insert(
                    identity.clone(),
                    IntentState::new(IntentPhase::Applied, epoch),
                );
            }
        }
        revoke_matching_claims(&mut state, &identity);
    }

    /// Phase test for diagnostics/tests (`None` when not registered).
    #[cfg(test)]
    pub(crate) fn phase_of(&self, identity: &OwnerIdentity) -> Option<IntentPhase> {
        self.lock().intents.get(identity).map(|s| s.phase)
    }

    /// The pending intent covering `(kind, ns, name, uid)`, if any.
    pub(crate) fn pending_for(
        &self,
        kind: &str,
        ns: &str,
        owner_name: &str,
        uid: &str,
    ) -> Option<OwnerIdentity> {
        self.lock()
            .intents
            .keys()
            .find(|identity| owner_ref_matches(kind, ns, owner_name, uid, identity))
            .cloned()
    }

    /// Claim the retry loop for `identity`; false when another worker owns
    /// it (a replayed event must not double-spawn).
    pub(crate) fn try_begin(&self, identity: &OwnerIdentity) -> bool {
        let mut state = self.lock();
        if state.intents.get(identity).is_some_and(|i| i.in_flight) {
            return false;
        }
        let epoch = bump(&mut state);
        let Some(intent) = state.intents.get_mut(identity) else {
            return false;
        };
        intent.in_flight = true;
        intent.next_attempt = None;
        intent.epoch = epoch;
        true
    }

    /// A pass failed: keep the intent and arm the next retry.
    pub(crate) fn record_failure(&self, identity: &OwnerIdentity, delay: Duration) {
        let mut state = self.lock();
        let epoch = bump(&mut state);
        if let Some(intent) = state.intents.get_mut(identity) {
            intent.next_attempt = Some(Instant::now() + delay);
            intent.epoch = epoch;
        }
    }

    /// The in-task attempts are spent: release the worker and let the
    /// backstop poke the intent later. The intent STAYS registered.
    pub(crate) fn finish_attempts(&self, identity: &OwnerIdentity, delay: Duration) {
        let mut state = self.lock();
        let epoch = bump(&mut state);
        if let Some(intent) = state.intents.get_mut(identity) {
            intent.in_flight = false;
            intent.next_attempt = Some(Instant::now() + delay);
            intent.epoch = epoch;
        }
    }

    /// Every dependent was processed: the intent has nothing left to protect.
    pub(crate) fn complete(&self, identity: &OwnerIdentity) {
        let mut state = self.lock();
        bump(&mut state);
        state.intents.remove(identity);
        state.claims.retain(|_, claim| claim.owner != *identity);
    }

    /// Take every APPLIED intent whose retry is due and not already running;
    /// each taken intent is marked in-flight so the backstop cannot
    /// double-spawn. PENDING intents are left to the post-apply handler,
    /// which owns their first hand-off.
    pub(crate) fn take_due(&self) -> Vec<OwnerIdentity> {
        let now = Instant::now();
        let mut state = self.lock();
        let mut due = Vec::new();
        let mut epoch = state.epoch;
        for (identity, intent) in state.intents.iter_mut() {
            if intent.phase != IntentPhase::Applied || intent.in_flight {
                continue;
            }
            if intent.next_attempt.is_some_and(|t| t > now) {
                continue;
            }
            intent.in_flight = true;
            intent.next_attempt = None;
            epoch = epoch.wrapping_add(1);
            intent.epoch = epoch;
            due.push(identity.clone());
        }
        state.epoch = epoch;
        due
    }

    /// Drop intents an authoritative owner cache can no longer support.
    ///
    /// uid-STRICT (issue 3): only a live owner with the SAME non-empty uid
    /// is a stale/replayed DELETE. A same-named owner with a different uid
    /// is a successor; its existence says nothing about the predecessor's
    /// children, so the intent survives until `prune_unmatched` observes
    /// that nothing references the old owner anymore.
    ///
    /// Generation-scoped (issue 2): intents touched after `pass` was taken
    /// and intents with a worker in flight are never judged here.
    ///
    /// PENDING intents are exempt: they were registered by the pre-apply hook
    /// while the owner is STILL cached, so "live owner" is the normal state
    /// of that window, not evidence of a stale DELETE. A retired intent takes
    /// its dead claims with it ([`prune_intents`], P2): no worker owns it.
    pub(crate) fn prune_stale(&self, pass: PassToken, caches: &Caches) {
        let mut state = self.lock();
        prune_intents(&mut state, |identity, intent| {
            if intent.epoch > pass.epoch || intent.in_flight {
                return true; // newer generation / a worker owns it
            }
            if intent.phase == IntentPhase::Pending {
                return true; // owner still cached by construction
            }
            if !caches.is_authoritative(&identity.kind) {
                return true; // unknown view: keep protecting
            }
            match caches
                .owner_store(&identity.kind)
                .and_then(|store| store.get(&identity.namespace, &identity.name))
            {
                None => true,
                Some(owner) => {
                    let live_uid = owner
                        .pointer("/metadata/uid")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let same_owner = !identity.uid.is_empty()
                        && !live_uid.is_empty()
                        && identity.uid == live_uid;
                    if same_owner {
                        tracing::debug!(
                            owner_kind = %identity.kind,
                            owner = %identity.name,
                            "gc: pruning stale orphan intent (same-uid owner re-observed)"
                        );
                    }
                    !same_owner
                }
            }
        });
    }

    /// After a COMPLETE sweep pass, an intent no dependent referenced
    /// protects nothing (its dependents were all patched or deleted).
    /// Generation-scoped: an intent born/touched after `pass` was taken, or
    /// one a worker owns, belongs to another pass and must survive. A
    /// retired intent takes its claims with it ([`prune_intents`], P2).
    pub(crate) fn prune_unmatched(&self, pass: PassToken, matched: &HashSet<OwnerIdentity>) {
        let mut state = self.lock();
        prune_intents(&mut state, |identity, intent| {
            intent.epoch > pass.epoch || intent.in_flight || matched.contains(identity)
        });
    }

    // --- leadership task registry -------------------------------------

    /// A new leadership term attached its task registry. Every GC task of
    /// the previous term was aborted with its supervisor (issue 5), so no
    /// in-flight marker or PENDING hand-off can still be running: release
    /// the markers and promote PENDING intents -- their post-apply handler
    /// died with the old term, and the pre-apply hook always runs in the
    /// same synchronous handler as the cache removal, so the owner IS out
    /// of the cache. Every touch advances the generation so a pass that
    /// began before the term change cannot prune them.
    ///
    /// The claim table is cleared with the term (P2): every claim belongs
    /// to a task of the term that just died, and an apply aborted between
    /// `begin_apply` and `finish_claim` would protect its `DependentKey`
    /// from every later sweep forever once its intent was pruned. Nothing
    /// loses protection (the intents stay and become due); a zombie finisher
    /// still answers `Revoked` (its dead pass fails, no prune follows).
    pub(crate) fn reset_for_new_term(&self) {
        let mut state = self.lock();
        let epoch = bump(&mut state);
        for intent in state.intents.values_mut() {
            intent.in_flight = false;
            intent.next_attempt = None;
            intent.phase = IntentPhase::Applied;
            intent.epoch = epoch;
        }
        state.claims.clear();
    }

    pub(crate) fn attach_task_registry(&self, sender: mpsc::UnboundedSender<GcTask>) {
        self.tasks.attach(sender);
        self.reset_for_new_term();
    }

    pub(crate) fn submit_task(&self, task: GcTask) -> SubmitOutcome {
        self.tasks.submit(task)
    }
}
