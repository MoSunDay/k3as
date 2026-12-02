//! Resume of committed-but-unapplied decisions and repair of stale
//! transient phases (TODO **T8.3**/**T8.5**, decisions **Q56**/**Q58**).
//!
//! Two residuals of the commit-point protocol ([`super::commit`]) live here:
//!
//! * **Resume.** A `status.pending` marker on the cached snapshot means an
//!   earlier pass CAS-committed a decision and died (or lost the clear)
//!   before its effects landed. [`resume_pending`] FRESH re-reads the object
//!   (the cache may predate an operator edit or a lost-leadership gap; the
//!   live object is also the CAS base of the clear), applies the marker's
//!   idempotent effects and clears it. It runs BEFORE anything else in the
//!   reconcile (after the Q58 abort), so a half-applied promotion or
//!   rollback is finished rather than forgotten -- and no new decision is
//!   layered on top of it. The same holds for a `splitReset` marker (the
//!   reset a NEW canary revision owes before its Deployment is re-imaged):
//!   applied through `canary::apply_split_reset`, then cleared, and the
//!   roll re-decides on the next pass.
//! * **Supersede (Pipeline P2).** A promotion marker is only owed while the
//!   operator still wants its target: before applying it the resume
//!   requires `commit::promotion_matches_spec` on the LIVE object. A marker
//!   whose tag the spec flipped away from is never applied (the stable
//!   Deployment must not switch to the old target): a plain promote just
//!   drops the marker and the next pass re-decides from the spec; a canary
//!   promote is an abandoned release -- [`canary::supersede_release`]
//!   commits a rollback marker, recycles the children + split by identity
//!   and lands the truthful status.
//! * **Stale transient phase.** A tag flip BACK to the observed one while
//!   the pipeline was `Building` / `Publishing` / `Rolling` leaves it
//!   CONVERGED (`observedTag == spec.image.tag`) with a status that still
//!   claims the transient phase. The converged short-circuit alone would
//!   freeze that lie forever (and leak the canary children at their last
//!   weight), so [`converged_needs_repair`] routes such a pass into
//!   [`converge_stale_state`]: `Rolling` -> [`super::canary::rollback`]
//!   (commit `Promoted` + rollback marker, recycle the children, split back
//!   to stable), `Building`/`Publishing` -> re-report the observed tag as
//!   `Promoted` while the in-flight child keeps running under its worker
//!   (never minted again, never promoted through).
//!
//! [`combine`] is the degraded-sweep merge: a retention error is surfaced
//! only after the main flow succeeded, so it never blocks a promote.
//!
//! Pure functions + storage side effects, no classes (project convention).

use std::sync::Arc;

use serde_json::{json, Value};
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;

use super::canary;
use super::commit;
use super::plan::{build_ref, is_terminal, latest_build_for_tag, str_at};
use super::status::{condition, now, status_of, write_status};

/// True when a CONVERGED pipeline (`observedTag == spec.image.tag`) still
/// carries a status that cannot be the converged truth: a `status.pending`
/// marker (effects still owed) or a transient phase (`Building` /
/// `Publishing` / `Rolling`). Pure.
pub(super) fn converged_needs_repair(sp: &Value) -> bool {
    if commit::pending(sp).is_some() {
        return true;
    }
    matches!(
        status_of(sp).get("phase").and_then(Value::as_str),
        Some(api::pipeline::PHASE_BUILDING) | Some(api::pipeline::PHASE_PUBLISHING)
    ) || canary::release_in_flight(sp)
}

/// Finish what an earlier pass committed: apply the marker's effects and
/// clear it. A `splitReset` (a canary revision that never got past its
/// commit) puts the split back on the stable backend; the next pass then
/// re-decides the roll on the cleared status. An unknown / malformed marker
/// is cleared (it names nothing owed).
///
/// The cached `sp` is NOT the decision basis: the object is re-read FRESH
/// and must still be the same incarnation (uid, delete marker) carrying the
/// SAME marker -- a replaced decision (another worker's pass, a newer
/// commit) is left to the resync. The fresh object is the CAS base of every
/// write below, so a write that lands after this read loses the CAS and the
/// worker requeues instead of clobbering it.
pub(super) async fn resume_pending(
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
    let Some(current) = client.get(key).await? else {
        return Ok(()); // deleted concurrently
    };
    if !commit::same_identity(sp, &current) || commit::pending(&current) != Some(&marker) {
        return Ok(()); // recreated / replaced decision: the resync re-decides
    }
    let sp: &Value = &current;
    if commit::pending_kind(sp, commit::PENDING_PROMOTION) {
        return resume_promotion(client, key, sp, ns, pipeline, uid, &marker).await;
    }
    if commit::pending_kind(sp, commit::PENDING_ROLLBACK) {
        canary::apply_rollback(client, ns, pipeline, uid, &marker).await?;
        return commit::clear_pending(client, key, sp).await;
    }
    if commit::pending_kind(sp, commit::PENDING_SPLIT_RESET) {
        canary::apply_split_reset(client, ns, pipeline, uid, &marker).await?;
        return commit::clear_pending(client, key, sp).await;
    }
    tracing::warn!(
        pipeline,
        marker = %marker,
        "pipeline: unknown status.pending marker; clearing it"
    );
    commit::clear_pending(client, key, sp).await
}

/// Resume a promotion marker: only then does the stable image patch (+
/// canary split reset) run, once both vetoes between the marker and the
/// stable Deployment are cleared. `sp` is the FRESH object (see
/// [`resume_pending`]), so the operator's CURRENT spec is what is checked:
///
/// * the status no longer names the marker's tag (`Promoted` +
///   `observedTag == tag`): a malformed or replaced marker, cleared;
/// * [`commit::promotion_matches_spec`] fails: the operator's target moved
///   while the effects were owed (Pipeline P2) -- the stale promotion is
///   superseded, never applied ([`supersede_promotion`]).
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
async fn resume_promotion(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    marker: &Value,
) -> Result<(), ControllerError> {
    let state = status_of(sp);
    let tag = commit::promotion_tag(marker);
    let image = marker.get("image").and_then(Value::as_str).unwrap_or("");
    let orphaned = tag.is_empty()
        || image.is_empty()
        || state.get("phase").and_then(Value::as_str) != Some(api::pipeline::PHASE_PROMOTED)
        || state.get("observedTag").and_then(Value::as_str) != Some(tag);
    if orphaned {
        tracing::warn!(
            pipeline = key.name.as_str(),
            "pipeline: promotion marker no longer matches the status; clearing it"
        );
        return commit::clear_pending(client, key, sp).await;
    }
    if !commit::promotion_matches_spec(sp, marker) {
        return supersede_promotion(client, key, sp, ns, pipeline, uid, marker).await;
    }
    commit::apply_promotion(client, ns, pipeline, uid, marker).await?;
    commit::clear_pending(client, key, sp).await
}

/// Wind down a promotion the spec moved away from (Pipeline P2). The stale
/// marker must never reach the stable Deployment, so the committed
/// promotion is NOT applied; only the marker's target is dropped, by CAS
/// on the fresh object:
///
/// * plain promote: the marker is cleared and the committed status left as
///   it is; the next pass re-decides from the spec (promote / build / roll
///   the operator's current tag through the normal flow);
/// * canary promote: the release is abandoned --
///   [`canary::supersede_release`] commits a rollback marker, recycles the
///   children + split by identity and lands the truthful status.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
async fn supersede_promotion(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    marker: &Value,
) -> Result<(), ControllerError> {
    tracing::warn!(
        pipeline,
        pending_tag = commit::promotion_tag(marker),
        spec_tag = str_at(sp, "/spec/image/tag").trim(),
        "pipeline: promotion marker superseded by the spec; the stale promotion is not applied"
    );
    if marker.get("canary").and_then(Value::as_bool) == Some(true) {
        return canary::supersede_release(client, key, sp, ns, pipeline, uid, marker).await;
    }
    commit::clear_pending(client, key, sp).await
}

/// Repair a CONVERGED pipeline whose status still claims a transient phase
/// (the operator flipped `spec.image.tag` back to the observed one while
/// the previous tag was building / publishing / rolling).
///
/// * `Rolling`: the in-flight canary has no target any more --
///   [`canary::rollback`] commits `Promoted` + a rollback marker, recycles
///   the canary children and resets the split (the stable image was never
///   touched by the release). `lastBuild` names the observed tag's terminal
///   child when there is one (the sweep protected it, R1).
/// * `Building` / `Publishing`: the in-flight child of the OTHER tag keeps
///   running under the Build worker (never cancelled, never promoted
///   through); the status simply tells the truth again -- `Promoted` for the
///   observed tag, `lastBuild` pointing at that tag's terminal child when
///   there is one. A later flip onto the in-flight tag promotes from history.
///
/// No child is created: the observed tag is already live.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
pub(super) async fn converge_stale_state(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    owned: &[&Value],
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
) -> Result<(), ControllerError> {
    let phase = sp
        .pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or("");
    if phase == api::pipeline::PHASE_ROLLING {
        return canary::rollback(client, key, sp, owned, ns, pipeline, uid, tag).await;
    }
    let latest = latest_build_for_tag(owned, tag).filter(|b| is_terminal(b));
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_PROMOTED);
    state["observedTag"] = json!(tag);
    if let Some(build) = latest {
        state["lastBuild"] = build_ref(build);
    }
    let ts = now();
    state["conditions"] = json!([condition(
        "Ready",
        true,
        "Promoted",
        &format!("spec tag flipped back to {tag} while {phase}; the observed tag stays promoted"),
        &ts,
    )]);
    write_status(client, key, sp, state).await.map(|_| ())
}

/// Merge the degraded retention sweep with the main flow's result: the main
/// flow wins; a sweep error surfaces only when the main flow succeeded, so
/// the worker requeues and retries the sweep WITHOUT the error having
/// blocked a promote / hold / mint.
pub(super) fn combine(
    swept: Result<(), ControllerError>,
    main: Result<(), ControllerError>,
) -> Result<(), ControllerError> {
    match main {
        Ok(()) => swept,
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
