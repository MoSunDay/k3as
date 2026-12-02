//! Bounded terminal-`Build` history for the pipeline plane (TODO **T8.3**,
//! decision **Q56**; the long-run GC item registered under T8.3 in
//! `plans/init-pro/plan/08-delivery.md`).
//!
//! Every tag transition mints one immutable `Build`; without a bound the
//! object count grows with the tag history forever (the 10800 s soak
//! recorded 574 Builds for a single pipeline). [`retention_plan`] keeps the
//! newest [`BUILD_HISTORY_RETENTION`] terminal Builds per owning
//! `ServicePipeline` and names the older ones for deletion:
//!
//! * **Active Builds are never candidates** -- a `Pending`/`Building`/
//!   `Publishing` child is owned by the Build worker and must finish.
//! * **Only controller-owned children of THIS pipeline reach the planner**
//!   (`plan::owned_build` filters the caller's list): an object without an
//!   ownerReference, with a non-controller ownerReference, or with another
//!   pipeline as its controller owner is never touched.
//! * **Ordering is chronological and deterministic** ([`history_key`], the
//!   same key `plan::latest_build_for_tag` uses, so the GC's "newest" and
//!   the promote path's "newest for tag" agree on ORDER):
//!   `metadata.creationTimestamp`, then the numeric
//!   `metadata.resourceVersion`, then `metadata.name`. The apiserver stamps
//!   no creationTimestamp, and a Build name (`<pipeline>-<tag>-<rand5>`,
//!   random suffix + tag prefix) is NOT a time order -- sorting by name
//!   would keep the lexically largest names forever and could evict the
//!   CURRENT tag's child on every resync, storming one rebuild per pass
//!   (see `plan::latest_build_for_tag`). The resourceVersion is the storage
//!   revision of the last write -- monotonic cluster-wide (EmbeddedStorage
//!   and RdbStorage alike) -- which for a terminal Build is its
//!   finalization, i.e. its creation order (one active child per pipeline).
//! * **The shared ordering alone does NOT keep the current tag's Build**
//!   (review blocker R1): the GC ranks per OWNER (every tag) and keeps the
//!   newest N, while the promote path picks per TAG, and the reconcile
//!   decides on the PRE-sweep list. After a flip back to a tag whose Build
//!   has fallen out of the newest N (`dev` -> 10+ `prod` -> `dev`) the
//!   plain plan names the very Build the pass is about to promote/hold: a
//!   `Succeeded` child would leave a dangling `status.lastBuild`, a
//!   `Failed` one would be re-minted on the next pass (rebuild loop). So a
//!   non-converged reconcile hands that Build to [`retention_plan`] as
//!   `protected`: the newest N are kept unchanged and at most ONE extra --
//!   the protected -- survives, i.e. the per-owner bound is `retain + 1`,
//!   still strictly bounded. Once the tag is observed (promote) or moved
//!   on, the plain newest-N plan reclaims it again.
//!
//! [`sweep`] rides the ordinary ServicePipeline reconcile: no extra task,
//! no extra loop, no extra LIST (the pass already lists the children), the
//! same 2 s resync and the same requeue-on-error path. A failed DELETE is
//! returned to the worker (rate-limited retry) while the pass still
//! attempts every other deletion first, so one stuck object never blocks
//! the rest of the history. At most [`MAX_DELETIONS_PER_PASS`] objects go
//! per pass (oldest first): a very large backlog drains over a few resyncs
//! instead of pinning the single pipeline worker.
//!
//! The LIST is only a snapshot: every candidate is re-read before its
//! revision-guarded delete and must still be the same object, owned by this
//! pipeline, terminal and not the live reference for the current tag
//! ([`SweepContext`], [`still_reclaimable`]). A delete that keeps racing is
//! deferred to the next pass instead of failing the reconcile, and the
//! reconcile itself treats a retention error as degraded: promote/hold/mint
//! still run, and the error is surfaced afterwards only for the requeue.
//!
//! Deletion linearization point (R1 follow-up): the worker hands `reconcile`
//! a CACHED pipeline while the children are listed FRESH, so an operator tag
//! flip can already be committed while the cached snapshot still says
//! "converged" (`protected = None`) and the plan names the very Build the
//! fresh pipeline needs. Before any non-empty plan is applied, `reconcile`
//! re-GETs the pipeline and requires [`same_deletion_basis`] against the
//! cached snapshot (same uid, delete marker, spec and status). On any
//! difference it deletes nothing and lets the watch/resync reconcile the
//! fresh object; on equality the plan is recomputed from the fresh object
//! and applied. A flip committed after that GET is linearized after the
//! deletion (the next pass re-evaluates it).
//!
//! JSON-only wire (Q10); pure functions + storage side effects, no classes.

use std::sync::Arc;

use serde_json::Value;
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;
use crate::object::{name, namespace, resource_version, semantic_eq};

use super::plan::{history_key, is_terminal, str_at};

/// Terminal Builds kept per owning ServicePipeline (newest-N, matching the
/// embedded registry's tag-retention posture, T6.3/Q40). While a tag is
/// pending the reconcile adds ONE protected current-tag Build on top (R1;
/// see [`retention_plan`]), so the live bound is `BUILD_HISTORY_RETENTION
/// + 1`.
pub const BUILD_HISTORY_RETENTION: usize = 10;
/// Upper bound on DELETEs issued by one reconcile pass. The remainder is
/// picked up by the next 2 s resync; this keeps a huge backlog from
/// monopolizing the single pipeline worker.
pub const MAX_DELETIONS_PER_PASS: usize = 64;

/// Oldest-first terminal Builds beyond `retain`, as delete keys. Active
/// Builds and objects outside `owned` never enter the plan; an empty or
/// short history yields an empty plan. Ordering is [`history_key`] (shared
/// with the promote path's latest-build selection). Pure.
///
/// `protected` (R1) is the ONE Build the caller still needs after this
/// pass -- the current tag's `latest_build_for_tag` while the pipeline is
/// not converged. It is left out of the plan when it sorts into the stale
/// prefix ([`is_protected`]: namespace + name, plus uid when both carry
/// one). When it already sits inside the newest `retain` the plan is
/// unchanged; otherwise the newest `retain` stay untouched and exactly the
/// protected one is spared, so the plan names `stale - 1` Builds and the
/// per-owner bound is `retain + 1`.
pub(super) fn retention_plan(
    owned: &[&Value],
    retain: usize,
    protected: Option<&Value>,
) -> Vec<Key> {
    let mut terminal: Vec<&Value> = owned
        .iter()
        .copied()
        .filter(|b| {
            is_terminal(b)
                && !name(b).unwrap_or_default().is_empty()
                && !namespace(b).unwrap_or_default().is_empty()
        })
        .collect();
    terminal.sort_by_key(|b| history_key(b));
    let stale = terminal.len().saturating_sub(retain);
    terminal
        .iter()
        .take(stale)
        .filter(|b| !is_protected(b, protected))
        .map(|b| {
            Key::new(
                super::API_GROUP,
                "builds",
                namespace(b).unwrap_or_default(),
                name(b).unwrap_or_default(),
            )
        })
        .collect()
}

/// True when `build` IS the `protected` Build: same namespace and same
/// name, and the same `metadata.uid` whenever both carry one (a recreated
/// object under the same name is a different Build, never spared by
/// accident). `None` protects nothing. Pure.
pub(super) fn is_protected(build: &Value, protected: Option<&Value>) -> bool {
    let Some(protected) = protected else {
        return false;
    };
    if namespace(build) != namespace(protected) || name(build) != name(protected) {
        return false;
    }
    let uid = str_at(build, "/metadata/uid");
    let protected_uid = str_at(protected, "/metadata/uid");
    uid.is_empty() || protected_uid.is_empty() || uid == protected_uid
}

/// True when `cached` and `current` are the SAME pipeline for the purposes
/// of a destructive retention decision (R1 follow-up). Compares:
///
/// * `metadata.uid` -- a recreated object under the same name is a different
///   pipeline (its previous children are not this pass's to sweep);
/// * the delete marker (`metadata.deletionTimestamp`, with null == absent,
///   plus `deletionGracePeriodSeconds`) -- a pipeline being deleted must not
///   be swept on a pre-delete snapshot;
/// * the whole remainder of the object through `semantic_eq` -- `spec` (tag,
///   source, `paused`, `release.abort`) and `status` (`observedTag`, i.e.
///   converged vs pending) drive every decision, while volatile metadata
///   (`resourceVersion`, `creationTimestamp`, `managedFields`) is ignored on
///   purpose: a newer revision of the SAME content is still the same
///   decision.
///
/// Pure.
pub(super) fn same_deletion_basis(cached: &Value, current: &Value) -> bool {
    fn uid(v: &Value) -> &str {
        str_at(v, "/metadata/uid")
    }
    fn deleting(v: &Value) -> bool {
        v.pointer("/metadata/deletionTimestamp")
            .map(|t| !t.is_null())
            .unwrap_or(false)
    }
    /// The object minus the fields compared separately (uid, delete marker)
    /// or ignored as volatile by `semantic_eq`.
    fn comparable(v: &Value) -> Value {
        let mut out = v.clone();
        if let Some(meta) = out.get_mut("metadata").and_then(Value::as_object_mut) {
            meta.remove("uid");
            meta.remove("deletionTimestamp");
            meta.remove("deletionGracePeriodSeconds");
        }
        out
    }
    uid(cached) == uid(current)
        && deleting(cached) == deleting(current)
        && semantic_eq(&comparable(cached), &comparable(current))
}

/// Identity + liveness context for the sweep's fresh-GET guards.
///
/// The plan is computed from the LIST snapshots, but the DELETEs happen
/// later: an object may have been modified (a terminal phase flipped back to
/// an active one), recreated under the same name (a different `uid`), or
/// promoted to the pipeline's active reference in between. Every candidate
/// is therefore re-read and re-checked against this context before its
/// revision-guarded delete.
pub(super) struct SweepContext<'a> {
    /// Owning pipeline name (ownerReference re-check on the fresh object).
    pub pipeline: &'a str,
    /// Owning pipeline uid (ownerReference re-check on the fresh object).
    pub uid: &'a str,
    /// The pipeline's CURRENT `spec.image.tag`: a Build for it may have
    /// become the live reference after the LIST and is never reclaimed.
    pub current_tag: &'a str,
}

/// Bounded re-read/re-delete attempts for one candidate. A candidate that
/// keeps changing under the sweep is left for the next pass (degraded), not
/// treated as a hard failure.
const DELETE_RETRIES: usize = 3;

/// Apply [`retention_plan`] through the client. Every deletion is
/// attempted; the first hard error is returned so the worker requeues and
/// retries, while a concurrently-already-gone object counts as progress.
/// `protected` is forwarded to the planner unchanged (R1).
///
/// Fresh-GET guard (T8.3 blocker): the LIST is only a snapshot. Before each
/// revision-guarded delete the candidate is re-read and must still be
///
/// * the SAME object (`metadata.uid` unchanged -- a same-name recreation is
///   somebody else's Build now),
/// * owned by THIS pipeline (`plan::owned_build`),
/// * terminal (a phase flipped back to `Pending`/`Building`/`Publishing`
///   belongs to the Build worker again), and
/// * not rewritten onto the pipeline's current tag since the LIST
///   ([`is_active_reference`]).
///
/// The delete is a compare-and-delete against the revision the fresh GET
/// returned (`Client::delete_if_revision`): a Conflict means the object
/// changed again and the candidate is re-read once more (bounded by
/// [`DELETE_RETRIES`]); NotFound is idempotent progress. An object without a
/// resourceVersion cannot be CAS-guarded at all and is kept (fail closed).
/// A candidate still racing after the retries is deferred to the next pass
/// instead of failing the reconcile.
pub(super) async fn sweep(
    client: &Arc<dyn Client>,
    owned: &[&Value],
    retain: usize,
    protected: Option<&Value>,
    ctx: &SweepContext<'_>,
) -> Result<(), ControllerError> {
    let plan = retention_plan(owned, retain, protected);
    if plan.is_empty() {
        return Ok(());
    }
    let deferred = plan.len().saturating_sub(MAX_DELETIONS_PER_PASS);
    let mut first_err = None;
    let mut deleted = 0usize;
    for key in plan.iter().take(MAX_DELETIONS_PER_PASS) {
        match reclaim(client, key, owned, protected, ctx).await {
            Ok(true) => deleted += 1,
            // Kept on purpose (changed / foreign / active / still racing).
            Ok(false) => {}
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if deleted > 0 || deferred > 0 {
        tracing::info!(
            deleted,
            deferred,
            retention = retain,
            "pipeline: terminal Build history bounded"
        );
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Re-read one candidate and delete it at the revision the re-read returned.
/// `Ok(true)` = reclaimed (or already gone), `Ok(false)` = kept/deferred.
async fn reclaim(
    client: &Arc<dyn Client>,
    key: &Key,
    owned: &[&Value],
    protected: Option<&Value>,
    ctx: &SweepContext<'_>,
) -> Result<bool, ControllerError> {
    for _ in 0..DELETE_RETRIES {
        // NotFound on the fresh GET: a concurrent delete (namespace drain,
        // GC cascade) already won -- idempotent progress.
        let Some(current) = client.get(key).await? else {
            return Ok(true);
        };
        let listed = owned.iter().find(|b| {
            namespace(b) == Some(key.namespace.as_str()) && name(b) == Some(key.name.as_str())
        });
        if !still_reclaimable(listed.copied(), &current, protected, ctx) {
            return Ok(false);
        }
        let Some(rv) = resource_version(&current) else {
            tracing::warn!(
                build = %key.as_path(),
                "pipeline: candidate has no resourceVersion; keeping it (fail closed)"
            );
            return Ok(false);
        };
        match client.delete_if_revision(key, rv).await {
            Ok(()) => {
                tracing::debug!(build = %key.as_path(), "pipeline: stale terminal Build reclaimed");
                return Ok(true);
            }
            Err(e) if e.is_not_found() => return Ok(true),
            // Changed again since the fresh GET: re-read and re-check.
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e),
        }
    }
    tracing::debug!(
        build = %key.as_path(),
        "pipeline: candidate keeps changing; deferring to the next pass"
    );
    Ok(false)
}

/// True when the LIVE `current` object is still the terminal Build the plan
/// named. Pure.
fn still_reclaimable(
    listed: Option<&Value>,
    current: &Value,
    protected: Option<&Value>,
    ctx: &SweepContext<'_>,
) -> bool {
    // Identity: a same-name recreation (different uid) is a different
    // object; never delete the successor.
    if let Some(listed) = listed {
        let listed_uid = str_at(listed, "/metadata/uid");
        let current_uid = str_at(current, "/metadata/uid");
        if !listed_uid.is_empty() && listed_uid != current_uid {
            return false;
        }
    }
    // Ownership: the live object must still be this pipeline's child.
    if !super::plan::owned_build(current, ctx.pipeline, ctx.uid) {
        return false;
    }
    // Reactivated: an active child is the Build worker's again.
    if !is_terminal(current) {
        return false;
    }
    // Rewritten onto the pipeline's current tag after the LIST?
    if is_protected(current, protected) || is_active_reference(current, listed, ctx.current_tag) {
        return false;
    }
    true
}

/// True when the LIVE `current` object may have become the pipeline's live
/// reference for `current_tag` AFTER the plan was computed. The planner
/// already judged the LISTED snapshot against the pipeline's protected
/// Build (R1), so an UNCHANGED object is exactly what the plan named --
/// even when it is the newest Build of the current tag (a converged
/// pipeline reclaims it, see `retention_plan`). Only a change since the
/// LIST can invalidate that judgement: a rewritten `spec.image.tag` now
/// equal to the pipeline's tag (its resourceVersion moved, or the listed
/// tag differed). Pure.
fn is_active_reference(current: &Value, listed: Option<&Value>, current_tag: &str) -> bool {
    if current_tag.is_empty() || str_at(current, "/spec/image/tag").trim() != current_tag {
        return false;
    }
    match listed {
        None => true, // unknown provenance: fail closed
        Some(listed) => {
            resource_version(current) != resource_version(listed)
                || str_at(listed, "/spec/image/tag").trim() != current_tag
        }
    }
}

#[cfg(test)]
mod tests;
