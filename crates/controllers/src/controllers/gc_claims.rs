//! Destructive-claim coordination for the GC (TODO **T3.1b**, decision
//! **Q20**): the epoch-stamped `PassToken`, the per-dependent claim table
//! and the ONE atomic decision every destructive GC path goes through.
//!
//! Static-review issue 1: the sweep's "intent check -> owner-absence check
//! -> CAS delete" sequence was not atomic. An Orphan pre-apply registration
//! could land between the intent test and the delete, so a dependent an
//! Orphan delete promised to keep was reaped. The ordering that makes the
//! fix possible: the pre-apply hook registers the intent BEFORE the informer
//! removes the owner from its cache. Therefore a sweep that observes the
//! owner absent knows the registration already happened -- provided the
//! intent test is repeated AFTER that observation. That is exactly what
//! [`OrphanIntents::authorize_deletion`] does, under the same mutex the
//! registration uses.
//!
//! The claim table closes the remaining window: an authorized delete is
//! recorded, and a registration that covers its owner revokes it
//! ([`revoke_matching_claims`]). The sweep's post-CAS `finish_claim` then
//! answers [`ClaimOutcome::Revoked`], the pass fails and no prune follows.
//! Claims are `seq`-stamped, so a stale finisher can never remove a newer
//! claim for the same dependent (issue 2's same-key generation rule), and
//! claims carry the full uid-strict owner identity, so a same-named
//! successor can never inherit or retire a predecessor's claim (issue 3).
//!
//! Claim lifetime (second-round review, P2): a claim dies with its owner
//! intent. `complete` drops the finished intent's claims, both prunes go
//! through [`prune_intents`] (an intent no worker owns is never retired
//! while a live claim could still be finished), and a new leadership term
//! clears the table in `reset_for_new_term` -- every claim of the aborted
//! term has lost its finisher, and a zombie finisher still answering
//! `Revoked` only fails its own (dead) pass.
//!
//! Boundary (acknowledged): the table is process-local memory. It can
//! detect a raced delete but cannot un-delete an object the storage already
//! removed; in the normal pre-apply ordering the revocation branch is
//! unreachable, and the synthetic-DELETE (`prev: None`) boundary remains
//! documented in `gc_orphan`. Nothing here is durable.

use super::gc_intents::{CoordState, IntentState, OrphanIntents};
use super::gc_orphan_identity::{owner_ref_matches, OwnerIdentity};

/// Epoch-stamped snapshot a sweep pass takes before it judges anything.
/// Pruning is scoped to it: an intent touched after this epoch belongs to a
/// newer generation and must survive the older pass (issue 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PassToken {
    pub(super) epoch: u64,
}

/// Stable identity of one dependent in the claim table.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DependentKey {
    pub(crate) group: String,
    pub(crate) resource: String,
    pub(crate) namespace: String,
    pub(crate) name: String,
}

impl DependentKey {
    pub(crate) fn new(group: &str, resource: &str, namespace: &str, name: &str) -> Self {
        Self {
            group: group.to_string(),
            resource: resource.to_string(),
            namespace: namespace.to_string(),
            name: name.to_string(),
        }
    }
}

/// Which GC path owns an in-flight claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimKind {
    /// A sweep decided this dependent is dangling and is CAS-deleting it.
    Delete,
    /// An orphan pass is stripping this dependent's ownerReference.
    Apply,
}

/// One in-flight destructive decision. `seq` makes
/// [`OrphanIntents::finish_claim`] idempotent: a stale finisher can never
/// remove a newer claim for the same dependent.
#[derive(Debug, Clone)]
pub(crate) struct Claim {
    pub(crate) seq: u64,
    pub(crate) dependent: DependentKey,
    pub(crate) owner: OwnerIdentity,
    pub(crate) kind: ClaimKind,
    pub(crate) revoked: bool,
}

/// Result of the atomic destructive decision.
#[derive(Debug, Clone)]
pub(crate) enum DeleteVerdict {
    /// No intent/apply covers the owner; the claim is registered.
    Authorized(Claim),
    /// An Orphan intent (or an in-flight apply) owns the dependent.
    Protected(OwnerIdentity),
}

/// Result of retiring a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimOutcome {
    /// The claim was current and untouched.
    Clean,
    /// A registration/apply superseded or revoked it: the caller must fail
    /// its pass so no prune follows.
    Revoked,
}

/// A registration/activation invalidates every in-flight delete claim whose
/// owner identity it covers: the sweep's post-CAS `finish_claim` then fails
/// its pass, so no prune can follow a raced delete.
pub(super) fn revoke_matching_claims(state: &mut CoordState, identity: &OwnerIdentity) {
    for claim in state.claims.values_mut() {
        if claim.kind == ClaimKind::Delete
            && owner_ref_matches(
                &claim.owner.kind,
                &claim.owner.namespace,
                &claim.owner.name,
                &claim.owner.uid,
                identity,
            )
        {
            claim.revoked = true;
        }
    }
}

/// Keep every intent `keep` approves of, retire the rest -- and retire WITH
/// them every claim carrying a retired intent's full owner identity
/// (second-round review, P2).
///
/// A claim is retired only by the task that took it. When that task dies
/// between `begin_apply` and `finish_claim` -- aborted with its leadership
/// term while the patch was in flight, or a panic -- the claim outlives its
/// intent and `authorize_deletion` (b) protects its `DependentKey` from
/// every later sweep FOREVER, even for a same-named successor object. Both
/// prunes retire an intent only when NO worker owns it (`in_flight` is a
/// keep condition), so nothing can still finish a claim under a retired
/// identity: those are exactly the dead ones.
///
/// Scoped on purpose. Matching is by FULL identity (`OwnerIdentity`
/// equality), never `owner_ref_matches`: retiring a uid-less intent must
/// not remove the claim of its uid-bearing namesake, which the loose
/// matcher would treat as the same owner. Everything whose owner is not a
/// retired intent is untouched: a sweep's delete claim names an owner
/// WITHOUT any intent (the precondition of `authorize_deletion`) and an
/// apply claim of an in-flight intent belongs to another pass -- neither
/// may ever be cleared here.
pub(super) fn prune_intents(
    state: &mut CoordState,
    mut keep: impl FnMut(&OwnerIdentity, &IntentState) -> bool,
) {
    let mut retired: Vec<OwnerIdentity> = Vec::new();
    state.intents.retain(|identity, intent| {
        if keep(identity, intent) {
            true
        } else {
            retired.push(identity.clone());
            false
        }
    });
    if !retired.is_empty() {
        state
            .claims
            .retain(|_, claim| !retired.contains(&claim.owner));
    }
}

impl OrphanIntents {
    /// The atomic destructive decision (issue 1). Called by the sweep AFTER
    /// it observed the owner absent from an authoritative cache: the
    /// pre-apply registration happens BEFORE the owner leaves the cache, so
    /// a matching intent is visible here even when it landed after the
    /// pass's early `pending_for` test. Generation-independent by
    /// construction -- every intent in the table protects, whatever pass
    /// registered it.
    pub(crate) fn authorize_deletion(
        &self,
        owner: &OwnerIdentity,
        dependent: DependentKey,
    ) -> DeleteVerdict {
        let mut state = self.lock();
        // (a) An Orphan intent covering this owner: not dangling.
        if let Some(identity) = state
            .intents
            .keys()
            .find(|id| {
                owner_ref_matches(&owner.kind, &owner.namespace, &owner.name, &owner.uid, id)
            })
            .cloned()
        {
            return DeleteVerdict::Protected(identity);
        }
        // (b) An in-flight Orphan apply owns this dependent.
        if let Some(claim) = state.claims.get(&dependent) {
            if claim.kind == ClaimKind::Apply {
                return DeleteVerdict::Protected(claim.owner.clone());
            }
        }
        // (c) Record the delete claim so a later registration can revoke it.
        state.claim_seq = state.claim_seq.wrapping_add(1);
        let claim = Claim {
            seq: state.claim_seq,
            dependent: dependent.clone(),
            owner: owner.clone(),
            kind: ClaimKind::Delete,
            revoked: false,
        };
        state.claims.insert(dependent, claim.clone());
        DeleteVerdict::Authorized(claim)
    }

    /// An orphan pass starts stripping `dependent`: register the apply claim
    /// (a concurrent sweep's `authorize_deletion` now answers Protected) and
    /// revoke any delete claim the sweep already recorded, so its post-CAS
    /// check fails the pass.
    pub(crate) fn begin_apply(&self, identity: &OwnerIdentity, dependent: DependentKey) -> Claim {
        let mut state = self.lock();
        if let Some(existing) = state.claims.get_mut(&dependent) {
            if existing.kind == ClaimKind::Delete {
                existing.revoked = true;
            }
        }
        state.claim_seq = state.claim_seq.wrapping_add(1);
        let claim = Claim {
            seq: state.claim_seq,
            dependent: dependent.clone(),
            owner: identity.clone(),
            kind: ClaimKind::Apply,
            revoked: false,
        };
        state.claims.insert(dependent, claim.clone());
        claim
    }

    /// Retire a claim. Idempotent per `seq`: a superseded claim can never
    /// remove its replacement, and any mismatch reports `Revoked` so the
    /// caller fails safe (no prune) -- with one benign exception: a delete
    /// claim superseded by a sibling sweep's delete claim for the SAME owner
    /// (event-driven cascade + 2s backstop overlap) reports `Clean`; the
    /// sibling owns the verdict and its own finish answers for both, and a
    /// registration still revokes the live replacement.
    pub(crate) fn finish_claim(&self, claim: &Claim) -> ClaimOutcome {
        let mut state = self.lock();
        match state.claims.get(&claim.dependent) {
            Some(current) if current.seq == claim.seq => {
                let outcome = if current.revoked {
                    ClaimOutcome::Revoked
                } else {
                    ClaimOutcome::Clean
                };
                state.claims.remove(&claim.dependent);
                outcome
            }
            Some(current) if superseded_by_sibling_delete(current, claim) => ClaimOutcome::Clean,
            _ => ClaimOutcome::Revoked,
        }
    }
}

/// `claim` was replaced in the table by `current`, both delete claims of the
/// same owner, and nothing revoked the replacement.
fn superseded_by_sibling_delete(current: &Claim, claim: &Claim) -> bool {
    claim.kind == ClaimKind::Delete
        && current.kind == ClaimKind::Delete
        && !current.revoked
        && current.owner == claim.owner
}
