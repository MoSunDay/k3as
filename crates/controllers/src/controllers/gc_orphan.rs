//! Retrying orphan pass + the leadership-owned GC task supervisor (TODO
//! **T3.1b**, decision **Q20**). The intent registry lives in
//! [`super::gc_intents`], the destructive-claim half of the shared
//! coordination in [`super::gc_claims`] and the leadership task registry in
//! [`super::gc_tasks`]; the registry, the task types and the owner
//! identity are re-exported here, so production consumers keep the
//! `gc_orphan::` path.
//!
//! Why this module exists: [`super::gc::handle_owner_deleted`] runs in a
//! GC task handed off from the informer's DELETE handler. Between "the
//! owner left the cache" (`ObjectStore::apply_event`) and "the last
//! dependent lost its ownerReference" there is a window in which the 2s
//! backstop sweep used to observe the owner as absent and cascade-delete
//! the very dependents an `Orphan` propagation policy promised to keep.
//!
//! The fix has two halves:
//!
//! 1. the intent is registered **synchronously BEFORE the cache changes**:
//!    the informer's pre-apply hook ([`crate::informer::PreApplyHook`]) runs
//!    [`super::gc::register_orphan_delete`] ahead of `apply_event`, so a
//!    backstop sweep that fires after the owner left the cache already sees
//!    it;
//! 2. [`super::gc::sweep`] skips every dependent whose owner matches a
//!    pending intent (uid-strict, see [`owner_ref_matches`]) -- early, and
//!    again atomically at the destructive decision
//!    ([`OrphanIntents::authorize_deletion`], static-review issue 1) -- and
//!    the backstop re-triggers a failed pass ([`poke_due`]).
//!
//! Two-phase lifecycle ([`IntentPhase`]): the pre-apply registration is
//! PENDING while the owner is still cached -- at that instant a live owner
//! says nothing about the intent, so `prune_stale` must NOT retire it --
//! and the post-apply handler ([`super::gc::handle_owner_deleted`])
//! ACTIVATES it (APPLIED) once the cache no longer holds the owner; from
//! then on it is judged like any direct registration.
//!
//! The orphan pass is compare-and-swap all the way (static-review issue 4):
//! a dependent is patched only against the revision THIS pass listed
//! (`Client::update` with `Some(rv)`); a listed object without a
//! `resourceVersion` cannot be guarded, so it is KEPT and the pass reports
//! a Conflict (fail closed -- never a blind full-object overwrite). Every
//! strip additionally runs under an apply claim
//! ([`OrphanIntents::begin_apply`] / [`OrphanIntents::finish_claim`]), so a
//! concurrent sweep's `authorize_deletion` answers Protected and a delete
//! claim the sweep already recorded is revoked.
//!
//! Leadership ownership (static-review issue 5): event handlers are
//! synchronous, so they hand [`GcTask`]s to a registry-backed channel; the
//! controller set runs ONE [`run_task_supervisor`] that owns a `JoinSet`,
//! so `abort_set` on leadership loss aborts every in-flight cascade sweep
//! and orphan retry with it. `SubmitOutcome::Closed` drops the task (no
//! detached fallback once a registry was attached); the detached fallback
//! exists only for hand-built caches with no supervisor at all (unit tests).
//!
//! Per-dependent isolation: one dependent's CAS conflict or storage error
//! never stops the pass from processing the others; the pass only reports
//! failure (and keeps the intent) when at least one dependent was left
//! unpatched.
//!
//! Crash-safety boundary (explicitly NOT claimed): the registry, the claim
//! table and the task channel are PROCESS-LOCAL MEMORY. A crash between the
//! owner DELETE and the last successful dependent patch loses the intent;
//! on restart the dependents are indistinguishable from dangling ones and
//! the backstop sweep may cascade them. A deletion a relist only discovers
//! (synthetic DELETE with `prev: None`) carries no owner object and can
//! never register an intent. Persisting the intent would require a durable
//! tombstone write on the DELETE path, which v1 does not model (Q20: no
//! uid-based tombstones). There is no process-global singleton: the registry
//! is an explicit field of [`Caches`].

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinSet;

use storage::{Key, KeyPrefix};

use super::gc::{handle_owner_deleted, strip_controller_owner_ref, DEPENDENT_KINDS};
use super::gc_claims::{ClaimOutcome, DependentKey};
use super::gc_orphan_identity::owned_by_identity;
use super::Caches;
use crate::client::Client;
use crate::error::ControllerError;
use crate::object::{name, resource_version};

// Registry halves (split by responsibility; same `gc_orphan::` paths so
// consumers never depend on the split). Only the items production code
// reaches through this path are re-exported; the test modules import the
// claim/intent primitives from their defining modules.
pub(crate) use super::gc_intents::OrphanIntents;
pub(crate) use super::gc_orphan_identity::{identity_of, OwnerIdentity};
pub(crate) use super::gc_tasks::{GcTask, SubmitOutcome};

/// In-task attempts before the orphan pass hands the retry to the backstop.
const MAX_ATTEMPTS: u32 = 6;
/// Backoff between in-task attempts: 50ms doubling, capped at 2s (A6 curve).
fn retry_delay(failures: u32) -> Duration {
    Duration::from_millis((50u64 << failures.min(6)).min(2_000))
}
/// Hand-off delay once the in-task attempts are spent: the backstop pokes
/// the intent again after this (its 2s cadence makes it ~6s in practice).
const RESCHEDULE_DELAY: Duration = Duration::from_secs(5);

/// One pass over the sweep universe: strip `identity`'s controller
/// ownerReference from every dependent. Failures are isolated per dependent
/// (a CAS conflict on one object never stops the others); the pass reports
/// the first failure so the caller can retry. Every patch is a
/// compare-and-swap against the listed revision under an apply claim.
pub(crate) async fn orphan_pass(
    client: &dyn Client,
    intents: &OrphanIntents,
    identity: &OwnerIdentity,
) -> Result<(), ControllerError> {
    let mut first_err: Option<ControllerError> = None;
    for (group, resource) in DEPENDENT_KINDS {
        let listed = match client.list(&KeyPrefix::new(group, resource, None)).await {
            Ok(listed) => listed,
            Err(e) => {
                // A failed LIST cannot prove the kind is empty; report the
                // failure but let the other kinds still make progress.
                first_err.get_or_insert(e);
                continue;
            }
        };
        for obj in listed {
            if !owned_by_identity(&obj, identity) {
                continue;
            }
            let Some(obj_name) = name(&obj) else { continue };
            let mut next = obj.clone();
            if !strip_controller_owner_ref(&mut next, &identity.kind, &identity.name, &identity.uid)
            {
                continue; // already free of the reference
            }
            // Issue 4: `update(key, value, None)` would be a blind full-
            // object overwrite that clobbers whatever landed since the
            // LIST. An unguardable object is kept and the pass fails.
            let Some(rv) = resource_version(&obj) else {
                tracing::warn!(
                    dependent = %format!("{group}/{resource}/{}/{obj_name}", identity.namespace),
                    owner_kind = %identity.kind,
                    owner = %identity.name,
                    "gc: listed dependent has no resourceVersion; keeping it (fail closed)"
                );
                first_err.get_or_insert(ControllerError::Conflict(format!(
                    "orphan pass: {group}/{resource}/{}/{obj_name} has no resourceVersion; kept",
                    identity.namespace
                )));
                continue;
            };
            let key = Key::new(group, resource, &identity.namespace, obj_name);
            let dependent = DependentKey::new(group, resource, &identity.namespace, obj_name);
            // Apply claim: a sweep judging this dependent concurrently now
            // answers Protected; a delete claim it already recorded is
            // revoked so its post-CAS check fails that pass.
            let claim = intents.begin_apply(identity, dependent);
            let result = client.update(&key, next, Some(rv)).await;
            if intents.finish_claim(&claim) == ClaimOutcome::Revoked {
                tracing::debug!(
                    dependent = %key.as_path(),
                    "gc: orphan apply claim superseded; the patch result stands"
                );
            }
            match result {
                Ok(_) => tracing::debug!(dependent = %key.as_path(), "gc: orphaned dependent"),
                // The dependent vanished concurrently: nothing left to patch.
                Err(e) if e.is_not_found() => {}
                Err(e) => {
                    tracing::debug!(
                        dependent = %key.as_path(),
                        error = %e,
                        "gc: orphan patch failed"
                    );
                    first_err.get_or_insert(e);
                }
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Bounded retry loop for one orphan intent: runs inline when called from
/// [`super::gc::handle_owner_deleted`] and as its own GC task when poked by
/// the backstop ([`poke_due`]) -- always inside the leadership task set.
pub(crate) async fn run_worker(
    client: Arc<dyn Client>,
    caches: Arc<Caches>,
    identity: OwnerIdentity,
) {
    let intents: &OrphanIntents = &caches.orphan_intents;
    for attempt in 1..=MAX_ATTEMPTS {
        match orphan_pass(client.as_ref(), intents, &identity).await {
            Ok(()) => {
                intents.complete(&identity);
                tracing::debug!(
                    owner_kind = %identity.kind,
                    owner = %identity.name,
                    "gc: orphan pass complete"
                );
                return;
            }
            Err(e) => {
                let delay = retry_delay(attempt);
                tracing::warn!(error = %e, attempt, "gc: orphan pass failed; intent kept");
                intents.record_failure(&identity, delay);
                if attempt == MAX_ATTEMPTS {
                    break;
                }
                tokio::time::sleep(delay).await;
            }
        }
    }
    // Out of in-task attempts: the intent STAYS registered, so the backstop
    // keeps protecting the dependents and pokes the next attempt later.
    intents.finish_attempts(&identity, RESCHEDULE_DELAY);
}

/// Backstop hook: hand a retry worker for every due pending intent to the
/// leadership task registry. Called from the runner's 2s GC tick, so a
/// failed orphan pass is retried even when no further owner event arrives.
/// `take_due` already marked each intent in-flight; a dropped task
/// (`Closed`, leadership lost) leaves it so until the next term's
/// `attach_task_registry` releases it.
pub(crate) fn poke_due(client: &Arc<dyn Client>, caches: &Arc<Caches>) {
    for identity in caches.orphan_intents.take_due() {
        let task = GcTask::Retry {
            client: client.clone(),
            caches: caches.clone(),
            identity: identity.clone(),
        };
        // `Submitted`: the supervisor owns it. `Closed`: dropped by design
        // (leadership lost) -- never a detached spawn. The detached fallback
        // is for hand-built caches with no supervisor (unit tests) only.
        if let SubmitOutcome::NoRegistry = caches.orphan_intents.submit_task(task) {
            let client = client.clone();
            let caches = caches.clone();
            tokio::spawn(async move {
                run_worker(client, caches, identity).await;
            });
        }
    }
}

/// Run one GC task (the supervisor's per-task body).
async fn run_task(task: GcTask) {
    match task {
        GcTask::OwnerDeleted {
            client,
            caches,
            owner,
        } => handle_owner_deleted(&client, &caches, &owner).await,
        GcTask::Retry {
            client,
            caches,
            identity,
        } => run_worker(client, caches, identity).await,
    }
}

/// The ONE leadership-owned GC task runner: drains the registry channel
/// into a `JoinSet` it owns. Membership in the controller set is the whole
/// point (issue 5): `abort_set` aborts this task, dropping the `JoinSet`,
/// which aborts every GC task it holds -- no cascade sweep or orphan retry
/// can outlive the leadership term that queued it. When every sender is
/// gone (a newer term attached its own channel) the supervisor exits and
/// the drop aborts the remainder the same way.
pub(crate) async fn run_task_supervisor(mut rx: mpsc::UnboundedReceiver<GcTask>) {
    let mut tasks: JoinSet<()> = JoinSet::new();
    loop {
        tokio::select! {
            task = rx.recv() => {
                let Some(task) = task else { break };
                tasks.spawn(run_task(task));
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(e)) = joined {
                    tracing::warn!(error = %e, "gc: task panicked");
                }
            }
        }
    }
}
