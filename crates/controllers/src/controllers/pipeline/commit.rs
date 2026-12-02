//! Commit-point plumbing for the pipeline's externally visible side effects
//! (TODO **T8.3**/**T8.5**, decisions **Q56**/**Q58**).
//!
//! A promotion patches the stable Deployment; a canary promote also resets
//! the `TrafficSplit`; an abort / rollback resets the split FIRST and then
//! deletes the canary children (traffic drained before any delete). None of
//! those effects can be undone by a failed status
//! CAS, so the pipeline object is committed BEFORE any of them:
//!
//! 1. [`commit_status`] CAS-writes the final status (plus a `status.pending`
//!    marker naming the effects still owed) onto the snapshot. A Conflict
//!    means a spec/status update landed first: the caller returns and
//!    touches NOTHING -- a stale spec never reaches the stable Deployment.
//! 2. [`still_current`] re-reads the object and requires the same uid,
//!    delete marker, spec and status (`retention::same_deletion_basis`).
//!    A difference means another write landed after the commit: the caller
//!    returns and the marker resumes the work on a later pass.
//! 3. The side effects run (all idempotent).
//! 4. [`clear_pending`] removes the marker; a Conflict leaves the marker in
//!    place, so the next pass re-runs step 3 before reporting convergence.
//!
//! The marker is the crash/resume record: a worker killed between (1) and
//! (4) leaves `status.pending`, and the reconcile resumes instead of
//! forgetting a half-applied promotion or rollback.
//!
//! Besides the promotion / rollback markers, a canary roll that starts a
//! NEW revision commits a `splitReset` marker ([`PENDING_SPLIT_RESET`]) in
//! the very status write that precedes the child upsert: the split is back
//! on the stable backend BEFORE the canary Deployment is re-imaged, so the
//! weight the previous revision published never reaches the new pods.
//!
//! The finalizer half of the protocol lives in [`super::finalizer`] and is
//! re-exported here: [`ensure_finalizer`] / [`remove_finalizer`] hold the
//! pipeline's `init-pro.io/canary-cleanup` finalizer ([`CANARY_FINALIZER`]):
//! a DELETE is then a `Terminating` wait the canary reconcile settles
//! (`canary::cleanup_on_delete`) instead of a hard delete that would take
//! the release's record of the split with it.
//!
//! A promotion marker is only owed while the operator still wants it: the
//! resume (and the abort, which applies a committed promotion before
//! recycling the canary) re-reads the LIVE object and requires
//! [`promotion_matches_spec`] -- same image tag, image reference, target
//! Deployment and container -- BEFORE applying anything. A marker whose
//! target the spec moved away from (a flip-back landing after the commit,
//! during a crash or a lost-leadership gap) is SUPERSEDED, never applied:
//! the stable Deployment must not switch to a target nobody asked for
//! (Pipeline P2; `repair::supersede_promotion` owns the wind-down).
//!
//! Pure functions + storage side effects, no classes (project convention).

use std::sync::Arc;

use serde_json::Value;
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;

use super::plan::str_at;
use super::retention;
use super::status::{status_of, write_status};

/// Status field carrying the not-yet-applied side effects.
pub(super) const PENDING_FIELD: &str = "pending";

/// Marker kind: patch the stable Deployment image (and reset the split for
/// a canary promotion).
pub(super) const PENDING_PROMOTION: &str = "promotion";
/// Marker kind: reset the split (traffic drained), then delete the canary
/// children ([`super::canary::apply_rollback`], in that order).
pub(super) const PENDING_ROLLBACK: &str = "rollback";
/// Marker kind: zero the split (`stable 100 / canary 0`) BEFORE the canary
/// children of a release are created or re-imaged (T8.5 review defect: the
/// canary Deployment update used to land first, so a new revision inherited
/// the weight the previous one had published). Resumed by
/// [`super::repair::resume_pending`] through [`super::canary::apply_split_reset].
pub(super) const PENDING_SPLIT_RESET: &str = "splitReset";
/// Promotion-marker flag: the canary promotion ALSO recycles the children
/// (the release was abandoned -- `spec.release` removed mid-roll; the
/// split reset and the deletes of [`super::canary::apply_rollback`] run
/// right after the stable patch, through the names the marker carries).
pub(super) const MARKER_RECYCLE: &str = "recycle";

/// `status.pending` when it is an object.
pub(super) fn pending(sp: &Value) -> Option<&Value> {
    sp.get("status")
        .and_then(|status| status.get(PENDING_FIELD))
        .filter(|p| p.is_object())
}

/// True when `status.pending` marks effects of `kind` (promotion/rollback).
pub(super) fn pending_kind(sp: &Value, kind: &str) -> bool {
    pending(sp).is_some_and(|p| is_kind(p, kind))
}

/// True when a marker object names `kind`.
pub(super) fn is_kind(marker: &Value, kind: &str) -> bool {
    marker.get("kind").and_then(Value::as_str) == Some(kind)
}

/// Marker field: the `spec.image.tag` the promotion observed.
const MARKER_TAG: &str = "tag";
/// Marker field: the image the stable Deployment must run.
const MARKER_IMAGE: &str = "image";
/// Marker field: the stable Deployment (`spec.target.deployment`).
const MARKER_DEPLOYMENT: &str = "deployment";
/// Marker field: the container to patch (`spec.target.container`).
const MARKER_CONTAINER: &str = "container";
/// Marker field: `true` when a `TrafficSplit` reset is owed too (the
/// release names ride along in the canary's marker fields).
const MARKER_CANARY: &str = "canary";

/// Build the promotion marker for a non-canary promote (the canary promote
/// adds `canary: true` plus the release names). Pure.
pub(super) fn promotion_marker(tag: &str, image: &str, deployment: &str, container: &str) -> Value {
    serde_json::json!({
        "kind": PENDING_PROMOTION,
        MARKER_TAG: tag,
        MARKER_IMAGE: image,
        MARKER_DEPLOYMENT: deployment,
        MARKER_CONTAINER: container,
    })
}

/// The promotion `tag` recorded by a marker (empty when malformed).
pub(super) fn promotion_tag(marker: &Value) -> &str {
    marker.get(MARKER_TAG).and_then(Value::as_str).unwrap_or("")
}

/// The `spec.image` reference of `sp` (`repository:tag`), exactly as the
/// reconcile builds the image it promotes. Pure.
pub(super) fn spec_reference(sp: &Value) -> String {
    let repository = str_at(sp, "/spec/image/repository").trim();
    format!(
        "{}:{}",
        repository.trim_end_matches(':'),
        str_at(sp, "/spec/image/tag").trim()
    )
}

/// True when the operator's CURRENT target (`sp.spec`) is still the one the
/// promotion marker was committed for: same image tag, same image reference
/// (`repository:tag`), same target Deployment and container.
///
/// False means the spec moved on while the effects were owed (the tag was
/// flipped back, the repository / target was edited) or the marker is
/// malformed: the stale promotion must NOT be applied -- it would switch
/// the stable Deployment to a target nobody asked for. Pure.
pub(super) fn promotion_matches_spec(sp: &Value, marker: &Value) -> bool {
    let text = |field: &str| marker.get(field).and_then(Value::as_str).unwrap_or("");
    let tag = str_at(sp, "/spec/image/tag").trim();
    !tag.is_empty()
        && promotion_tag(marker) == tag
        && text(MARKER_IMAGE) == spec_reference(sp)
        && text(MARKER_DEPLOYMENT) == str_at(sp, "/spec/target/deployment").trim()
        && text(MARKER_CONTAINER) == str_at(sp, "/spec/target/container").trim()
}

/// Apply the effects a promotion marker still owes: patch the stable
/// Deployment's container image, then -- for a canary promotion -- reset
/// the split through the names the marker carries (a legacy marker without
/// names resets the splits wired to this pipeline's owned canary
/// children), or, when the marker is flagged [`MARKER_RECYCLE`], recycle
/// the whole abandoned release ([`super::canary::apply_rollback`]).
/// Idempotent: an absent Deployment/container is skipped, an
/// already-current image is a no-op, a missing child is a no-op.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
pub(super) async fn apply_promotion(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
    marker: &Value,
) -> Result<(), ControllerError> {
    let text = |field: &str| marker.get(field).and_then(Value::as_str).unwrap_or("");
    let image = text(MARKER_IMAGE);
    if image.is_empty() {
        return Ok(()); // malformed marker: nothing owed (cleared by the caller)
    }
    super::patch_deployment_image(
        client,
        ns,
        text(MARKER_DEPLOYMENT),
        text(MARKER_CONTAINER),
        image,
    )
    .await?;
    if marker.get(MARKER_CANARY).and_then(Value::as_bool) != Some(true) {
        return Ok(());
    }
    if marker.get(MARKER_RECYCLE).and_then(Value::as_bool) == Some(true) {
        return super::canary::apply_rollback(client, ns, pipeline, uid, marker).await;
    }
    match super::canary::release_names(marker) {
        Some(names) => super::canary::reset_split(client, ns, &names).await,
        None => super::canary::reset_discovered_splits(client, ns, pipeline, uid).await,
    }
}

/// Remove the transient status fields (`pending`, `rollout`) from `state`.
///
/// Called by every path that starts a NEW decision (mint, hold, phase
/// mirror, promote, rollback) so a stale marker can never survive into an
/// unrelated status write.
pub(super) fn clear_transient(state: &mut Value) {
    if let Some(fields) = state.as_object_mut() {
        fields.remove(PENDING_FIELD);
        fields.remove("rollout");
    }
}

/// [`clear_transient`] for a status whose release may still have children
/// out there (a `Failed` report, a failed build mid-roll): the pending
/// marker goes, but a `rollout` carrying PINNED release names stays -- it
/// is the only record of which children / split an abort must recycle.
/// `canary::release_in_flight` is phase-based, so the stale object never
/// reads as an active release. Pure.
pub(super) fn clear_transient_keep_identity(state: &mut Value) {
    if let Some(fields) = state.as_object_mut() {
        fields.remove(PENDING_FIELD);
        let unpinned = fields
            .get("rollout")
            .is_none_or(|rollout| super::canary::release_names(rollout).is_none());
        if unpinned {
            fields.remove("rollout");
        }
    }
}

/// Strip `status.pending` from a clone of `sp`'s status.
pub(super) fn without_pending(sp: &Value) -> Value {
    let mut state = status_of(sp);
    if let Some(fields) = state.as_object_mut() {
        fields.remove(PENDING_FIELD);
    }
    state
}

/// CAS-write `status` (plus an optional pending marker) onto `sp`.
///
/// The write IS the commit point: a Conflict is returned before the caller
/// has produced any external side effect. The returned object carries the
/// committed revision and must be the base of the follow-up status write.
pub(super) async fn commit_status(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    mut status: Value,
    marker: Option<Value>,
) -> Result<Value, ControllerError> {
    if let Some(marker) = marker {
        status[PENDING_FIELD] = marker;
    }
    write_status(client, key, sp, status).await.map_err(|e| {
        if e.is_conflict() {
            ControllerError::Conflict(format!("pipeline commit raced on {}", key.as_path()))
        } else {
            e
        }
    })
}

/// Clear the pending marker (the effects have landed) and return the object
/// the caller keeps working with: the stored result on a real write, `sp`
/// itself when nothing was owed. A Conflict keeps the marker for the next
/// pass; the caller requeues.
pub(super) async fn clear_pending_object(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
) -> Result<Value, ControllerError> {
    if pending(sp).is_none() {
        return Ok(sp.clone());
    }
    write_status(client, key, sp, without_pending(sp)).await
}

/// [`clear_pending_object`] for callers that are done with the object.
pub(super) async fn clear_pending(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
) -> Result<(), ControllerError> {
    clear_pending_object(client, key, sp).await.map(|_| ())
}

/// Re-read `key` and prove the committed object is still the live one.
///
/// `retention::same_deletion_basis` compares the uid, the delete marker and
/// the whole remainder (spec + status) while ignoring volatile metadata
/// (`resourceVersion`, `creationTimestamp`, `managedFields`): a newer
/// revision of the SAME content is still the same decision, but any spec or
/// status change vetoes the side effects. `Ok(false)` = step back and let
/// the marker resume on a later pass.
pub(super) async fn still_current(
    client: &Arc<dyn Client>,
    key: &Key,
    committed: &Value,
) -> Result<bool, ControllerError> {
    match client.get(key).await? {
        None => Ok(false), // deleted concurrently
        Some(current) => Ok(retention::same_deletion_basis(committed, &current)),
    }
}

/// Identity check between a cached snapshot and a fresh read: same uid and
/// the same delete marker (an object recreated under the name, or one now
/// being drained, is not the one the cached decision was made for). Pure.
pub(super) fn same_identity(cached: &Value, current: &Value) -> bool {
    fn uid(v: &Value) -> &str {
        v.pointer("/metadata/uid")
            .and_then(Value::as_str)
            .unwrap_or("")
    }
    fn deleting(v: &Value) -> bool {
        v.pointer("/metadata/deletionTimestamp")
            .map(|t| !t.is_null())
            .unwrap_or(false)
    }
    uid(cached) == uid(current) && deleting(cached) == deleting(current)
}

/// Spec-only identity check for the abort entry (which runs on the CACHED
/// snapshot): [`same_identity`] plus the same `spec`. `status` is
/// deliberately NOT compared -- the abort decision is `spec.release.abort`,
/// and a status written by an earlier abort attempt must not veto a retry.
pub(super) fn same_spec_basis(cached: &Value, current: &Value) -> bool {
    static NONE: Value = Value::Null;
    fn spec(v: &Value) -> &Value {
        v.pointer("/spec").unwrap_or(&NONE)
    }
    same_identity(cached, current) && crate::object::semantic_eq(spec(cached), spec(current))
}

/// Finalizer half of the protocol ([`CANARY_FINALIZER`], [`has_finalizer`],
/// [`remove_finalizer`], [`finalizers_empty`], [`ensure_finalizer`]):
/// implemented in [`super::finalizer`] (which also owns the pure
/// `add_finalizer`), re-exported here so the canary modules keep one
/// commit-facing import (`commit::...`).
pub(super) use super::finalizer::{
    ensure_finalizer, finalizers_empty, has_finalizer, remove_finalizer, CANARY_FINALIZER,
};
