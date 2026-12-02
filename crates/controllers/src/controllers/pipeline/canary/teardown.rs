//! Wind-downs of a release that are NOT an operator abort (TODO **T8.5**,
//! decision **Q58**; reviewed defects 1 + 3): the tag transition under an
//! in-flight release and the deletion of the owning `ServicePipeline`.
//!
//! **Tag transition** ([`rollback_transition`]). `converge` used to decide
//! the operator's NEW tag straight over a `Rolling` status: `create_build`
//! / `promote` / the in-flight mirror cleared the pinned `rollout` while
//! the canary children stayed at their last weight (a forward flip to a
//! tag with a `Succeeded` build even patched the stable Deployment under a
//! 50/50 split). Now a `Rolling` release whose recorded reference names
//! another tag -- and a pinned rollout left by a `Failed` release -- is
//! rolled back FIRST, through the same commit point as an abort
//! ([`rollback`]): the pinned / marker / discovered identity names the
//! children and the split in a `pending` rollback marker, the truthful
//! status is CAS-committed with it, the idempotent effects run, the marker
//! clears.
//! A crash in between resumes from the marker ([`repair::resume_pending`]);
//! the new tag is then built / promoted by the next pass from a clean
//! slate. The status keeps the truth about the stable Deployment:
//! `Promoted <observedTag>` when a tag was promoted before (it still runs),
//! `Aborted` for a first release that never touched the stable image.
//!
//! **Deletion** ([`cleanup_on_delete`]). `roll` puts
//! [`commit::CANARY_FINALIZER`] on the pipeline before the first child
//! exists, so a DELETE is a `Terminating` wait and the reconcile meets the
//! stamped object. The pass first finishes whatever marker an earlier
//! pass committed, then -- only while something of the release is still
//! out there (an owned child, a split not back on the stable backend) --
//! commits an `Aborted` status with a rollback marker, applies it and
//! clears it, and finally drops the finalizer (+ the terminal delete when
//! nothing else holds the object). Every step is idempotent and
//! identity-checked: an owned child is recycled by ownerReference + canary
//! label, the operator's `TrafficSplit` is never adopted or deleted -- only
//! weight-reset while wired to the release -- and a legacy object that
//! carries no ownership is left alone.
//!
//! Letting the object go ([`finalize`]) is itself resumable (review
//! follow-up P2): the finalizer drop and the terminal delete are two
//! writes, so a pass that meets a `Terminating` object whose finalizers
//! are already empty -- ours was dropped, the delete did not land (backend
//! failure, crash) -- CONTINUES to the terminal delete instead of stranding
//! it; only FOREIGN finalizers hand the object to their holder. The delete
//! is a compare-and-delete on the revision the drop (or the live read)
//! returned, the apiserver's own finalization rule: a newer revision (a
//! re-added finalizer) is never deleted.
//!
//! Operational notes on the finalizer (no code path, a doc contract):
//!
//! * **Plane disabled** (`--disable-pipeline`, Q56): no worker runs, so a
//!   pipeline holding [`commit::CANARY_FINALIZER`] that is deleted stays
//!   `Terminating` until the plane is re-enabled (the reconcile then
//!   settles it) or the operator removes the finalizer by hand -- the
//!   apiserver's completion sweep hard-deletes the object; the canary
//!   children then go through the ownerReference GC cascade, but NOBODY
//!   resets the `TrafficSplit` weight: the operator restores `stable 100`
//!   before / after removing the finalizer.
//! * **Legacy upgrade window**: a pipeline released before the finalizer
//!   existed holds none until its next `roll` pass adds it
//!   ([`commit::ensure_finalizer`]). A DELETE in that window is a plain
//!   hard delete that never reaches a reconcile: same operator remedy
//!   (reset the split), or let one roll pass land first.
//!
//! Pure functions + storage side effects, no classes (project convention).

use std::sync::Arc;

use serde_json::{json, Value};
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;

use super::super::{commit, repair, status::condition, status::status_of};
use super::{apply, apply_rollback, identity, release_in_flight, rollback_marker};

/// `Ready` reason of a release rolled back by a tag transition.
pub(super) const ROLLED_BACK_REASON: &str = "RolledBack";
/// `Ready` reason of a release recycled by the pipeline's deletion.
pub(super) const DELETED_REASON: &str = "Deleted";

/// True when a tag transition must wind down the recorded release BEFORE
/// the spec's tag is decided ([`rollback_transition`]): a `Rolling` status
/// whose recorded reference ([`rolling_reference`]) is a DIFFERENT tag, or
/// a pinned rollout left on a non-rolling status by a `Failed` release
/// whose children may still be out there. A `Rolling` status that records
/// no reference at all (the commit landed, the step that writes
/// `rollout.revision` did not) is a half-started release of the CURRENT
/// tag, not a transition: `roll` continues it, and its own committed split
/// reset covers whatever weight is out there. Pure.
pub(in crate::controllers::pipeline) fn transition_needed(sp: &Value, reference: &str) -> bool {
    if release_in_flight(sp) {
        return rolling_reference(sp).is_some_and(|r| r != reference);
    }
    identity::pinned(sp).is_some()
}

/// The reference the in-flight release rolls: `status.rollout.revision`,
/// else the `lastBuild` image `create_build` stamped for that tag (`None`
/// when the status records neither: a release that has not published a
/// step yet, which no tag can be distinguished from). Pure.
fn rolling_reference(sp: &Value) -> Option<String> {
    let state = status_of(sp);
    first_non_empty(
        state.pointer("/rollout/revision"),
        state.pointer("/lastBuild/image"),
    )
}

/// The first non-empty string among `a` then `b`, owned (`None` when
/// neither candidate is a non-empty string). Pure.
fn first_non_empty(a: Option<&Value>, b: Option<&Value>) -> Option<String> {
    [a, b]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// Roll back the release before a tag transition is decided (reviewed
/// defect 1). Same commit-point + identity protocol as [`super::rollback`]:
/// the names come from the pinned rollout / pending marker / the owned
/// pair / the spec ([`identity::resolve_from`]), ride in the marker, and
/// the effects ([`apply_rollback`]) are idempotent. The spec's tag is NOT
/// recorded as observed: the next pass builds / promotes it from a clean
/// slate. The status then tells the truth about the stable Deployment,
/// which the release never touched:
///
/// * in flight (`Rolling`): `Promoted` + the unchanged `observedTag` when an
///   earlier tag was promoted (it still runs), `Aborted` for a first
///   release; one `RolledBack` condition explains the wind-down;
/// * residue on a non-rolling status (a `Failed` report that kept the
///   pinned rollout so an abort could name the children): the report IS
///   the truth and stays -- only the residue (pinned rollout + marker)
///   and the children / weights it named go.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
pub(in crate::controllers::pipeline) async fn rollback_transition(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
) -> Result<(), ControllerError> {
    let discovered = identity::discover(client, ns, pipeline, uid).await?;
    let names = identity::resolve_from(sp, &discovered);
    let marker = rollback_marker(names.as_ref());
    let mut state = status_of(sp);
    if release_in_flight(sp) {
        let rolling = rolling_reference(sp).unwrap_or_default();
        let observed = state
            .get("observedTag")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (phase, ok, outcome) = match observed.is_empty() {
            true => (
                api::pipeline::PHASE_ABORTED,
                false,
                "the stable image was not touched".to_string(),
            ),
            false => (
                api::pipeline::PHASE_PROMOTED,
                true,
                format!("{observed} stays promoted"),
            ),
        };
        state["phase"] = json!(phase);
        state["conditions"] = json!([condition(
            "Ready",
            ok,
            ROLLED_BACK_REASON,
            &format!(
                "spec tag moved to {tag} while the {rolling} canary was rolling; \
                 the canary was rolled back and {outcome}"
            ),
            &crate::controllers::pipeline::status::now(),
        )]);
    }
    commit::clear_transient(&mut state);
    let committed = commit::commit_status(client, key, sp, state, Some(marker.clone())).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the marker resumes later
    }
    apply_rollback(client, ns, pipeline, uid, &marker).await?;
    commit::clear_pending(client, key, &committed).await
}

/// True when `sp` carries a non-null `metadata.deletionTimestamp`.
fn deleting(sp: &Value) -> bool {
    sp.pointer("/metadata/deletionTimestamp")
        .map(|t| !t.is_null())
        .unwrap_or(false)
}

/// Clean up the release of a pipeline being deleted (reviewed defect 3).
///
/// The FRESH object is the decision basis, the source of its own identity
/// (uid) and the CAS base of every write: the informer snapshot that
/// triggered the pass may predate the stamp, a same-name recreation, or
/// another worker's commit. In order:
///
/// 1. finish what an earlier pass committed (`status.pending`, any kind)
///    through [`settle_pending`] -- the deletion never layers its own
///    cleanup over owed effects;
/// 2. discover what the pipeline still owns ([`identity::discover`]) and,
///    only while something is left (an owned child, a split not back on the
///    stable backend), commit `Aborted` + a rollback marker, apply it,
///    clear it -- a crash resumes from the marker, a lost CAS touches
///    nothing;
/// 3. let the object go ([`finalize`]): drop our finalizer, then the
///    terminal delete when no other finalizer holds it -- a pass that
///    meets the finalizer already dropped (crash between the two writes)
///    finishes the delete instead of stranding the object.
///
/// Idempotent: a second pass over a recycled release writes no status and
/// only finalizes; a foreign / legacy object is never touched.
pub(in crate::controllers::pipeline) async fn cleanup_on_delete(
    client: &Arc<dyn Client>,
    key: &Key,
    ns: &str,
    pipeline: &str,
) -> Result<(), ControllerError> {
    let Some((current, uid)) = terminating(client, key).await? else {
        return Ok(()); // gone, or not terminating (a stale cache entry)
    };
    if commit::pending(&current).is_some() {
        settle_pending(client, key, &current, ns, pipeline, &uid).await?;
    }
    let Some((current, uid)) = terminating(client, key).await? else {
        return Ok(());
    };
    let discovered = identity::discover(client, ns, pipeline, &uid).await?;
    let names = identity::resolve_from(&current, &discovered);
    let gone = discovered.is_empty()
        && apply::canary_children_gone(client, ns, pipeline, &uid, names.as_ref()).await?;
    let settled = gone && apply::split_at_stable(client, ns, names.as_ref()).await?;
    if !settled {
        let marker = rollback_marker(names.as_ref());
        let mut state = status_of(&current);
        commit::clear_transient(&mut state);
        state["phase"] = json!(api::pipeline::PHASE_ABORTED);
        state["conditions"] = json!([condition(
            "Ready",
            false,
            DELETED_REASON,
            "ServicePipeline deleted; the canary children were recycled and the split reset",
            &crate::controllers::pipeline::status::now(),
        )]);
        let committed =
            commit::commit_status(client, key, &current, state, Some(marker.clone())).await?;
        if !commit::still_current(client, key, &committed).await? {
            return Ok(()); // a newer write landed: the marker resumes later
        }
        apply_rollback(client, ns, pipeline, &uid, &marker).await?;
        commit::clear_pending(client, key, &committed).await?;
    }
    finalize(client, key).await
}

/// Fresh GET of `key`: `Some((object, uid))` only while it is terminating.
async fn terminating(
    client: &Arc<dyn Client>,
    key: &Key,
) -> Result<Option<(Value, String)>, ControllerError> {
    let Some(current) = apply::get(client, key).await? else {
        return Ok(None);
    };
    if !deleting(&current) {
        return Ok(None);
    }
    let uid = current
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(Some((current, uid)))
}

/// Finish the marker an earlier pass committed on a pipeline that is now
/// being deleted. The effects are the marker's own, except that a
/// committed PROMOTION is never applied to the stable Deployment: the
/// pipeline (and the `observedTag` that made it the committed truth) is
/// going away, the stable Deployment is operator-owned, and only the
/// pipeline's own children and the weights it published are cleaned -- the
/// marker's release names ([`apply_rollback`]) or the identity sweep.
async fn settle_pending(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
) -> Result<(), ControllerError> {
    let Some(marker) = commit::pending(sp).cloned() else {
        return Ok(());
    };
    if commit::is_kind(&marker, commit::PENDING_SPLIT_RESET) {
        super::apply_split_reset(client, ns, pipeline, uid, &marker).await?;
    } else if commit::pending_kind(sp, commit::PENDING_PROMOTION) {
        apply_rollback(client, ns, pipeline, uid, &marker).await?;
    } else {
        repair::resume_pending(client, key, sp, ns, pipeline, uid).await?;
        return Ok(());
    }
    commit::clear_pending(client, key, sp).await
}

/// Let a `Terminating` pipeline go: drop [`commit::CANARY_FINALIZER`] from
/// the live object (fresh GET + revision CAS) and, when nothing else holds
/// it, finish with the terminal delete. Idempotent across a crash between
/// the two writes (review follow-up P2):
///
/// * ours present: CAS-remove it; the stored result is the delete's CAS
///   base. A Conflict propagates so the worker requeues;
/// * ours absent, FOREIGN finalizers remaining: only their holder may
///   complete the delete -- left alone, nothing written;
/// * ours absent, finalizers empty: an earlier pass already dropped ours
///   and the terminal delete did not land (or a legacy object never held
///   it). The pass CONTINUES to the terminal delete on the live revision
///   instead of returning and stranding the object;
/// * the terminal delete is [`Client::delete_if_revision`] against the
///   revision the drop (or the live read) returned -- never an
///   unconditional delete, which could remove a NEWER revision a concurrent
///   writer just produced (a re-added finalizer must keep the object
///   alive; the apiserver's own rule, `item::finalize_if_complete`). A
///   Conflict requeues and the next pass re-decides on the fresh object; a
///   NotFound is idempotent progress; a missing revision fails closed.
async fn finalize(client: &Arc<dyn Client>, key: &Key) -> Result<(), ControllerError> {
    let Some(live) = apply::get(client, key).await? else {
        return Ok(()); // gone: nothing to finalize
    };
    if !deleting(&live) {
        return Ok(());
    }
    let released = if commit::has_finalizer(&live, commit::CANARY_FINALIZER) {
        let mut next = live.clone();
        commit::remove_finalizer(&mut next, commit::CANARY_FINALIZER);
        client
            .update(key, next, crate::object::resource_version(&live))
            .await
            .map_err(|e| {
                if e.is_conflict() {
                    ControllerError::Conflict(format!(
                        "pipeline finalizer removal raced on {}",
                        key.as_path()
                    ))
                } else {
                    e
                }
            })?
    } else if commit::finalizers_empty(&live) {
        tracing::debug!(
            pipeline = key.name.as_str(),
            "canary: deleting pipeline holds no finalizer of ours; finishing the delete"
        );
        live
    } else {
        tracing::debug!(
            pipeline = key.name.as_str(),
            "canary: deleting pipeline holds no finalizer of ours; left to its holder"
        );
        return Ok(());
    };
    if !commit::finalizers_empty(&released) {
        tracing::debug!(
            pipeline = key.name.as_str(),
            "canary: deletion cleanup done; finalizer dropped, another holder keeps the object"
        );
        return Ok(());
    }
    let Some(rv) = crate::object::resource_version(&released) else {
        // Fail closed: an unguarded delete could remove a newer revision.
        return Err(ControllerError::Conflict(format!(
            "pipeline {} carries no resourceVersion; terminal delete deferred",
            key.as_path()
        )));
    };
    match client.delete_if_revision(key, rv).await {
        Ok(()) => {}
        Err(e) if e.is_not_found() => {}
        Err(e) if e.is_conflict() => {
            return Err(ControllerError::Conflict(format!(
                "pipeline terminal delete raced on {}",
                key.as_path()
            )))
        }
        Err(e) => return Err(e),
    }
    tracing::debug!(
        pipeline = key.name.as_str(),
        "canary: deletion cleanup done; finalizer dropped, object released"
    );
    Ok(())
}
