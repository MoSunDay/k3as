//! Canary release controller (TODO **T8.5**, decision **Q58**): the
//! pipeline-owned rollout face of a `ServicePipeline`.
//!
//! When `spec.release` is set, a `Succeeded` build no longer patches the
//! stable Deployment directly. [`roll`] instead clones the stable Deployment
//! into `<target>-canary` (revision image), clones the stable Service into
//! `<stableService>-canary` (ClusterIP, no node port), and walks
//! `spec.release.steps`: step `i` publishes its weight on the `TrafficSplit`
//! (stable = `100 - w`, canary = `w`), soaks `pauseSeconds`, then advances.
//! After the last soak the canary image is promoted into the stable
//! Deployment and the split returns to `stable 100 / canary 0`.
//!
//! [`abort`] (`spec.release.abort: true`) drains the split (back on
//! `stable 100`) and then deletes the canary children -- in that order, so
//! no published weight ever sits on draining pods; the stable image is
//! never touched. [`rollback`] does
//! the same when the operator flips the spec tag back to the already
//! observed one mid-roll (the release no longer has a target).
//!
//! Every external side effect is guarded by a commit point
//! ([`super::commit`]): the pipeline status is CAS-committed (with a
//! `status.pending` marker naming the effects still owed, including the
//! child/split names) BEFORE a child is created, a stable image patched or
//! a child deleted, and the object is re-read to prove the snapshot is
//! still current. A Conflict therefore never reaches the stable Deployment
//! or the children, and a crash between the commit and the cleanup resumes
//! from the marker ([`super::repair::resume_pending`]) instead of leaking.
//! The effects themselves ([`apply_rollback`], [`reset_split`]) are pure
//! functions of the marker, so re-running them is always safe.
//!
//! A promotion marker is only owed while the spec still names its tag
//! (Pipeline P2): the resume and the abort check `promotion_matches_spec`
//! on the live object first, and a marker the operator flipped away from is
//! superseded -- never applied -- by [`supersede_release`]: the abandoned
//! release is recycled through a committed rollback marker and the status
//! tells the truth about the stable Deployment. A release whose
//! `spec.release` the operator removed while the tag stayed is wound down
//! the same way by [`abandon_release`]: the tag is promoted directly (one
//! committed marker) and the canary recycled.
//!
//! Release identity (final review P2 a / b, [`identity`]): the names a
//! release owns are PINNED on `status.rollout` before the first child
//! exists and every later pass of that release -- roll, abort, rollback,
//! supersede -- uses the pinned identity, never the live `spec.release`
//! (which may have been renamed). A wind-down whose status carries no names
//! (promote done, legacy object, config deleted) recovers them from the
//! pending marker, then from the ONE owned pair still out there (identity
//! labels + ownerReference) -- which outranks a renamed spec, whose names
//! belong to the next release -- and only then from the spec itself; and
//! every wind-down ends with an identity sweep that recycles whatever owned
//! canary child / referencing split is still out there, so no split weight
//! is left dangling on a deleted Service. Nothing is ever deleted by a
//! bare name; when nothing can be attributed the status says so and the
//! object is left alone (a `roll` over an unattributable legacy rollout
//!//! fails closed with `ReleaseIdentityAmbiguous`).
//!
//! Review fixes (T8.5): a roll that starts a NEW revision commits a
//! `splitReset` marker ([`split_reset_marker`]) in the same status write
//! that precedes the child upsert and applies it ([`apply_split_reset`])
//! BEFORE the canary Deployment is re-imaged, so the previous revision's
//! weight never reaches the new pods; a tag transition under an in-flight
//! release (or over the residue a `Failed` one pinned) is rolled back
//! through the abort's commit point first ([`transition_needed`] /
//! [`rollback_transition`], `teardown`); and [`roll`] holds
//! [`commit::CANARY_FINALIZER`] on the pipeline so its DELETE is settled by
//! [`cleanup_on_delete`] (children recycled, split reset, finalizer
//! dropped) instead of orphaning the weights.
//!
//! Status (full-object CAS, Q10): `Rolling` carries
//! `status.rollout {step, weight, since, revision}`; `observedTag` only
//! advances on promote (abort keeps it) and on a `Failed` release, so the
//! failed tag is HELD instead of retried on every resync. Every failure mode
//! reports `Failed` with a named `Ready=False` reason (`ReleaseInvalid`,
//! `TrafficSplitMissing`, `StableDeploymentMissing`, `StableServiceMissing`,
//! `CanaryConflict`) -- and only on the pass that first observes it: the
//! 2s resync re-enters [`roll`] forever, so [`fail`] writes once per
//! distinct failure instead of minting a fresh timestamp every pass.

mod apply;
mod children;
mod identity;
mod plan;
mod supersede;
mod teardown;
#[cfg(test)]
mod tests;

pub(in crate::controllers::pipeline) use apply::reset_discovered_splits;
pub(super) use supersede::{abandon_release, supersede_release};
pub(super) use teardown::{cleanup_on_delete, rollback_transition, transition_needed};

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;
use crate::object::owner_reference;

use super::commit;
use super::plan as controller_plan;
use super::status::{condition, now, status_of, write_status};
use super::PIPELINE_KIND;

use plan::ReleaseNames;

/// Decode the release names a `status.pending` marker carries (the
/// promotion-resume path in [`super::commit`] reads them through here).
pub(super) fn release_names(marker: &Value) -> Option<ReleaseNames> {
    ReleaseNames::read_from(marker)
}

/// True when `spec.release` is a JSON object (canary rollout configured).
pub(super) fn has_release(sp: &Value) -> bool {
    sp.pointer("/spec/release")
        .map(Value::is_object)
        .unwrap_or(false)
}

/// True when the operator asked to abort the in-flight canary.
pub(super) fn abort_requested(sp: &Value) -> bool {
    sp.pointer("/spec/release/abort").and_then(Value::as_bool) == Some(true)
}

/// True when the pipeline status says a canary release is in flight. The
/// PHASE is the signal (every rollout write also writes `Rolling`): a stale
/// `status.rollout` left behind by a `Failed` release must not read as an
/// active release.
pub(super) fn release_in_flight(sp: &Value) -> bool {
    status_of(sp).get("phase").and_then(Value::as_str) == Some(api::pipeline::PHASE_ROLLING)
}

/// Drive (or continue) the canary rollout for a freshly published revision.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
pub(super) async fn roll(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    latest: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
    reference: &str,
) -> Result<(), ControllerError> {
    let Some(release) = plan::parse_release(sp) else {
        if !has_release(sp) {
            return Ok(()); // no canary config: nothing to roll
        }
        return fail(
            client,
            key,
            sp,
            "ReleaseInvalid",
            "spec.release is not a PipelineRelease",
            Some(tag),
        )
        .await;
    };
    let spec_plan = match plan::validate(sp, &release, reference, tag) {
        Ok(plan) => plan,
        Err(message) => return fail(client, key, sp, "ReleaseInvalid", &message, Some(tag)).await,
    };
    // Release identity (review P2 b): a release in flight keeps the names
    // it was STARTED with -- pinned on `status.rollout` before the first
    // child existed -- whatever `spec.release` says now, so a rename
    // mid-roll can neither create a second pair nor leave the first one
    // behind. A legacy in-flight rollout without pinned names adopts the
    // ONE owned pair still out there; two pairs cannot be attributed and
    // the pass fails closed (retryable: an abort recycles by identity).
    let spec_names = ReleaseNames::of(&spec_plan);
    let unpinned = release_in_flight(sp) && identity::pinned(sp).is_none();
    let discovered = match unpinned {
        true => identity::discover(client, ns, pipeline, uid).await?,
        false => identity::Discovered::default(),
    };
    let names = match identity::roll_identity(sp, &spec_names, &discovered) {
        Ok(names) => names,
        Err(message) => {
            return fail(
                client,
                key,
                sp,
                "ReleaseIdentityAmbiguous",
                &message,
                Some(tag),
            )
            .await;
        }
    };
    if names != spec_names {
        tracing::warn!(
            pipeline,
            canary_deployment = %names.canary_deployment,
            canary_service = %names.canary_service,
            traffic_split = %names.traffic_split,
            "canary: spec.release names moved mid-roll; the pinned release \
             identity is kept until the release converges"
        );
    }
    let plan = spec_plan.with_names(&names);
    let split_key = apply::split_key(ns, &names.traffic_split);
    // The split must exist AND be wired to this release: patching a split
    // whose backends name neither the stable nor the canary Service would
    // hijack somebody else's traffic.
    match apply::get(client, &split_key).await? {
        Some(split)
            if apply::split_references_release(
                &split,
                &names.stable_service,
                &names.canary_service,
            ) => {}
        _ => {
            return fail(
                client,
                key,
                sp,
                "TrafficSplitMissing",
                &missing("TrafficSplit", ns, &names.traffic_split),
                Some(tag),
            )
            .await
        }
    }
    let stable_key = Key::new("apps", "deployments", ns, &plan.stable_deployment);
    let Some(stable_dep) = apply::get(client, &stable_key).await? else {
        return fail(
            client,
            key,
            sp,
            "StableDeploymentMissing",
            &missing("Deployment", ns, &plan.stable_deployment),
            Some(tag),
        )
        .await;
    };
    let stable_key = Key::new("", "services", ns, &names.stable_service);
    let Some(stable_svc) = apply::get(client, &stable_key).await? else {
        return fail(
            client,
            key,
            sp,
            "StableServiceMissing",
            &missing("Service", ns, &names.stable_service),
            Some(tag),
        )
        .await;
    };

    // Commit point BEFORE any child is created or converged: the status is
    // CAS-written to `Rolling` (keeping a rollout that continues the same
    // revision, so the soak clock is not reset). A stale spec loses the CAS
    // and nothing below runs. The canary finalizer rides in front of the
    // commit: once the children below exist, a DELETE of the pipeline is a
    // `Terminating` wait that `cleanup_on_delete` settles.
    let sp: &Value = &commit::ensure_finalizer(client, key, sp).await?;
    let mut state = status_of(sp);
    let continuing = state
        .pointer("/rollout/revision")
        .and_then(Value::as_str)
        .is_some_and(|r| r == plan.revision);
    if !continuing {
        commit::clear_transient(&mut state);
    }
    // A NEW revision also owes a split reset BEFORE the canary Deployment
    // below is (re-)imaged: the weight the previous revision published must
    // not reach the new pods. The marker rides in the same commit, so a
    // crash resumes it (`repair::resume_pending`) and a lost CAS resets
    // nothing.
    let split_reset = (!continuing).then(|| split_reset_marker(Some(&names)));
    state["phase"] = json!(api::pipeline::PHASE_ROLLING);
    pin_rollout(&mut state, &names);
    let committed = commit::commit_status(client, key, sp, state, split_reset).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the next pass re-decides
    }
    let settled = match commit::pending(&committed)
        .filter(|m| commit::is_kind(m, commit::PENDING_SPLIT_RESET))
    {
        Some(marker) => {
            apply_split_reset(client, ns, pipeline, uid, marker).await?;
            commit::clear_pending_object(client, key, &committed).await?
        }
        None => committed,
    };
    let sp: &Value = &settled;

    // Deployment first: its pods must be selectable before the Service exists.
    let labels = plan::canary_labels(
        pipeline,
        stable_dep
            .pointer("/spec/template/metadata/labels")
            .unwrap_or(&Value::Null),
        stable_dep
            .pointer("/spec/selector/matchLabels")
            .unwrap_or(&Value::Null),
        &plan.revision_label,
    );
    let owner = owner_reference(pipeline, uid, PIPELINE_KIND, api::pipeline::API_VERSION);
    let dep_key = Key::new("apps", "deployments", ns, &names.canary_deployment);
    let desired = plan::clone_deployment(&stable_dep, &plan, &labels, owner.clone());
    if apply::ensure_deployment(client, &dep_key, desired, pipeline, uid).await?
        == apply::Ensured::Foreign
    {
        return fail(
            client,
            key,
            sp,
            "CanaryConflict",
            &conflict("Deployment", ns, &names.canary_deployment),
            Some(tag),
        )
        .await;
    }
    let svc_key = Key::new("", "services", ns, &names.canary_service);
    let desired = plan::clone_service(&stable_svc, &plan, &labels, owner);
    if apply::ensure_service(client, &svc_key, desired, pipeline, uid).await?
        == apply::Ensured::Foreign
    {
        return fail(
            client,
            key,
            sp,
            "CanaryConflict",
            &conflict("Service", ns, &names.canary_service),
            Some(tag),
        )
        .await;
    }
    match plan::step_decision(rollout_of(sp).as_ref(), &plan, now_secs()) {
        plan::StepDecision::Apply { step } => {
            let weight = plan.steps[step].weight.clamp(0, 100);
            apply::patch_split(
                client,
                &split_key,
                plan::desired_backends(&names.stable_service, &names.canary_service, weight),
                &names.stable_service,
                &names.canary_service,
            )
            .await?;
            let ts = now();
            let mut state = status_of(sp);
            state["phase"] = json!(api::pipeline::PHASE_ROLLING);
            let mut rollout = json!({
                "step": step,
                "weight": weight,
                "since": ts,
                "revision": plan.revision,
            });
            names.write_into(&mut rollout);
            state["rollout"] = rollout;
            state["conditions"] = json!([condition(
                "Ready",
                false,
                "Progressing",
                &format!("canary step {}/{} at {weight}%", step + 1, plan.steps.len()),
                &ts
            )]);
            write_status(client, key, sp, state).await.map(|_| ())
        }
        plan::StepDecision::Wait { .. } => {
            if status_of(sp).get("phase").and_then(Value::as_str)
                == Some(api::pipeline::PHASE_ROLLING)
            {
                return Ok(()); // soaking: `write_status` would no-op anyway
            }
            let mut state = status_of(sp);
            state["phase"] = json!(api::pipeline::PHASE_ROLLING);
            write_status(client, key, sp, state).await.map(|_| ())
        }
        plan::StepDecision::Promote => {
            promote_canary(
                client, key, sp, latest, ns, pipeline, uid, &plan, &names, tag, reference,
            )
            .await
        }
    }
}

/// The canary promote step (Q58): commit the promoted status (with a
/// pending marker naming the stable patch AND the split reset), THEN apply
/// the marker's effects, THEN clear the marker. A CAS failure before the
/// commit never touches the stable Deployment; a crash after it resumes
/// from the marker.
#[allow(clippy::too_many_arguments)] // the release plan + names are the call site's
async fn promote_canary(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    latest: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    plan: &plan::ReleasePlan,
    names: &ReleaseNames,
    tag: &str,
    reference: &str,
) -> Result<(), ControllerError> {
    let steps = plan.steps.len();
    let ts = now();
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_PROMOTED);
    state["observedTag"] = json!(tag);
    state["lastBuild"] = controller_plan::build_ref(latest);
    state["conditions"] = json!([condition(
        "Ready",
        true,
        "Promoted",
        &format!("promoted {reference} (canary {steps} steps)"),
        &ts
    )]);
    let mut marker =
        commit::promotion_marker(tag, reference, &plan.stable_deployment, &plan.container);
    marker["canary"] = json!(true);
    names.write_into(&mut marker);
    let committed = commit::commit_status(client, key, sp, state, Some(marker.clone())).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the marker resumes later
    }
    commit::apply_promotion(client, ns, pipeline, uid, &marker).await?;
    commit::clear_pending(client, key, &committed).await
}

/// Abort the in-flight canary: delete its children, weight the split back to
/// the stable backend; the stable image is never touched.
///
/// Commit point first: the cached snapshot is re-read and its `spec` must
/// still match (`commit::same_spec_basis` -- status is deliberately not
/// compared, an earlier abort attempt's status must not veto the retry),
/// then the `Aborted` status plus a `pending` rollback marker is
/// CAS-committed BEFORE any delete. The deletes are revision-guarded and
/// ownership-checked ([`apply::delete_canary_child`]).
///
/// A promotion that was committed but not yet applied when the abort
/// landed is applied first: its status (`observedTag`) is already the
/// committed truth, so the stable Deployment must be brought in line
/// before the canary is recycled (otherwise `observedTag` would name an
/// image the stable Deployment never ran). That holds only while the spec
/// still names the marker's tag (`promotion_matches_spec`, Pipeline P2): a
/// promotion the operator already flipped away from is NOT applied -- it is
/// superseded ([`supersede_release`]: committed rollback + truthful
/// status) and the abort continues on the resulting live object.
///
/// Anti-churn: the rollback marker (and the delete pass it gates) is owed
/// only while something of the release is still out there -- a canary
/// child of this pipeline, or a split not yet back on the stable backend.
/// A repeated abort over an already-recycled release commits the terminal
/// `Aborted` status WITHOUT a marker, which `write_status` finds
/// semantically equal: zero writes on the 2 s resync.
pub(super) async fn abort(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
) -> Result<(), ControllerError> {
    tracing::debug!(pipeline, uid, namespace = ns, "canary: abort requested");
    // Re-read: the abort decision runs on the CACHED snapshot, so prove the
    // spec (not the status) is still the same before committing to it.
    let Some(current) = apply::get(client, key).await? else {
        return Ok(()); // deleted concurrently
    };
    if !commit::same_spec_basis(sp, &current) {
        return Ok(()); // stale snapshot: the watch/resync re-reconciles
    }
    let mut live = current;
    if let Some(marker) =
        commit::pending(&live).filter(|m| commit::is_kind(m, commit::PENDING_PROMOTION))
    {
        if commit::promotion_matches_spec(&live, marker) {
            commit::apply_promotion(client, ns, pipeline, uid, marker).await?;
        } else {
            supersede_release(client, key, &live, ns, pipeline, uid, marker).await?;
            // The supersede committed a new status: continue on the live
            // object (a spec edit in between re-decides on the resync).
            let Some(current) = apply::get(client, key).await? else {
                return Ok(());
            };
            if !commit::same_spec_basis(&live, &current) {
                return Ok(());
            }
            live = current;
        }
    }
    let sp: &Value = &live;
    // Release identity (review P2 a / b): the pinned rollout / marker /
    // owned pair are the release's own record -- `spec.release` may be
    // gone, invalid or renamed by now, so it is never the only source.
    // Discovery then catches everything else this pipeline still owns
    // (a rename under the old code, a name-less legacy marker), so the
    // release is settled only when no owned canary child and no split
    // wired to one is left.
    let discovered = identity::discover(client, ns, pipeline, uid).await?;
    let names = identity::resolve_from(sp, &discovered);
    let gone = discovered.is_empty()
        && apply::canary_children_gone(client, ns, pipeline, uid, names.as_ref()).await?;
    let settled = gone && apply::split_at_stable(client, ns, names.as_ref()).await?;
    let marker = (!settled).then(|| rollback_marker(names.as_ref()));
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_ABORTED);
    state["conditions"] = json!([condition(
        "Ready",
        false,
        "Aborted",
        "aborted canary release; the stable image was not touched",
        &now(),
    )]);
    let committed = commit::commit_status(client, key, sp, state, marker.clone()).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: abort retries on the resync
    }
    let Some(marker) = marker else {
        return Ok(()); // nothing owed: the status IS the whole abort
    };
    apply_rollback(client, ns, pipeline, uid, &marker).await?;
    commit::clear_pending(client, key, &committed).await
}

/// Roll back an in-flight canary whose target the spec no longer wants (the
/// operator flipped `spec.image.tag` back to the observed tag mid-roll).
/// Same commit-point + safe-delete protocol as [`abort`]; the status lands
/// on `Promoted` because the stable Deployment still carries the observed
/// tag and was never patched by the release.
///
/// Release identity (review P2 a / b): the names come from the PINNED
/// rollout, then the pending marker, then the one owned pair still out
/// there, then the spec ([`identity::resolve_from`]) -- so a `spec.release`
/// that was deleted, made invalid or renamed together with the flip-back
/// still recycles the right children AND resets the right split (the split
/// weights must not be left dangling on a deleted Service). The marker is
/// written even when nothing can be named: the resume then recycles by
/// identity.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
pub(super) async fn rollback(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    owned: &[&Value],
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
) -> Result<(), ControllerError> {
    let discovered = identity::discover(client, ns, pipeline, uid).await?;
    let names = identity::resolve_from(sp, &discovered);
    let marker = rollback_marker(names.as_ref());
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_PROMOTED);
    state["observedTag"] = json!(tag);
    if let Some(build) = controller_plan::latest_build_for_tag(owned, tag)
        .filter(|build| controller_plan::is_terminal(build))
    {
        state["lastBuild"] = controller_plan::build_ref(build);
    }
    state["conditions"] = json!([condition(
        "Ready",
        true,
        "Promoted",
        &format!("spec tag flipped back to {tag}; the in-flight canary was rolled back"),
        &now(),
    )]);
    state[commit::PENDING_FIELD] = marker.clone();
    let committed = commit::commit_status(client, key, sp, state, None).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the marker resumes later
    }
    apply_rollback(client, ns, pipeline, uid, &marker).await?;
    commit::clear_pending(client, key, &committed).await
}

/// The effects owed by a rollback marker (pure in the marker): reset the
/// split FIRST -- back on `stable 100 / canary 0` through the names the
/// marker records -- then delete the canary Deployment (stop its pods
/// before the Service disappears), then the Service, and then the identity
/// sweep ([`apply::recycle_discovered`]): every OTHER owned canary child
/// of this pipeline and every split wired to one, which is the only record
/// left when the marker carries no names (`spec.release` gone, review P2
/// a) or the operator renamed the release mid-roll (review P2 b). Traffic
/// is drained before anything is deleted (review follow-up P3): a failed
/// or crashed child delete then leaves live pods on ZERO weight, never
/// published weight on draining pods, and the marker resumes the deletes.
/// Every step is identity-checked and revision-guarded; a missing child is
/// idempotent, a foreign object is never touched, and nothing is ever
/// deleted by a bare name.
pub(super) async fn apply_rollback(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
    marker: &Value,
) -> Result<(), ControllerError> {
    let names = ReleaseNames::read_from(marker);
    if let Some(names) = &names {
        reset_split(client, ns, names).await?;
        if !names.canary_deployment.is_empty() {
            apply::delete_canary_child(
                client,
                &Key::new("apps", "deployments", ns, &names.canary_deployment),
                pipeline,
                uid,
            )
            .await?;
        }
        if !names.canary_service.is_empty() {
            apply::delete_canary_child(
                client,
                &Key::new("", "services", ns, &names.canary_service),
                pipeline,
                uid,
            )
            .await?;
        }
    }
    apply::recycle_discovered(client, ns, pipeline, uid, names.as_ref()).await
}

/// The effects owed by a `splitReset` marker (pure in the marker): the
/// split back on `stable 100 / canary 0` through the names the marker
/// records, or -- a marker without names -- every split wired to one of
/// this pipeline's owned canary Services. Children are untouched: the
/// marker only ever precedes their (re-)image.
pub(in crate::controllers::pipeline) async fn apply_split_reset(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
    marker: &Value,
) -> Result<(), ControllerError> {
    match ReleaseNames::read_from(marker) {
        Some(names) => reset_split(client, ns, &names).await,
        None => apply::reset_discovered_splits(client, ns, pipeline, uid).await,
    }
}

/// Reset the split named by a marker to `stable 100 / canary 0` (the
/// promotion-resume path and the rollback). The marker carries the names,
/// so a `spec` that moved on cannot redirect the reset.
pub(super) async fn reset_split(
    client: &Arc<dyn Client>,
    ns: &str,
    names: &ReleaseNames,
) -> Result<(), ControllerError> {
    if names.traffic_split.is_empty() {
        return Ok(());
    }
    apply::patch_split(
        client,
        &apply::split_key(ns, &names.traffic_split),
        plan::desired_backends(&names.stable_service, &names.canary_service, 0),
        &names.stable_service,
        &names.canary_service,
    )
    .await
}

/// `status.pending` marker for a rollback whose effects are still owed:
/// the child/split names when the release identity is known, the kind alone
/// otherwise (identity-label discovery on resume).
fn rollback_marker(names: Option<&ReleaseNames>) -> Value {
    let mut marker = json!({"kind": commit::PENDING_ROLLBACK});
    if let Some(names) = names {
        names.write_into(&mut marker);
    }
    marker
}

/// `status.pending` marker for the split reset a NEW canary revision owes
/// before its Deployment is (re-)imaged ([`apply_split_reset`]); same
/// name fields as the rollback marker.
fn split_reset_marker(names: Option<&ReleaseNames>) -> Value {
    let mut marker = json!({"kind": commit::PENDING_SPLIT_RESET});
    if let Some(names) = names {
        names.write_into(&mut marker);
    }
    marker
}

/// `status.rollout` as a typed object (`None` when absent or malformed;
/// the pinned release names ride as extra fields and are ignored here).
fn rollout_of(sp: &Value) -> Option<api::pipeline::RolloutStatus> {
    sp.pointer("/status/rollout")
        .and_then(|raw| serde_json::from_value(raw.clone()).ok())
}

/// Pin the release names on `status.rollout` (review P2 b): the identity
/// of the release this pipeline is running, written BEFORE the first child
/// exists and kept -- through step writes, a revision change, a `Failed`
/// report -- until the release converges. Pure.
fn pin_rollout(state: &mut Value, names: &ReleaseNames) {
    if !state.get("rollout").is_some_and(Value::is_object) {
        state["rollout"] = json!({});
    }
    names.write_into(&mut state["rollout"]);
}

/// Wall clock in Unix seconds (the soak clock of `step_decision`).
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One-shot `Failed` status write (`Ready=False` with `reason`).
///
/// Anti-churn (T8.5 bug fix): the pipeline worker resyncs every 2s and
/// `now()` is a fresh timestamp on every pass, so an unconditional write
/// minted ~43k revisions/day/pipeline. The write is therefore conditional --
/// [`failure_recorded`] says the object already carries this exact failure
/// (phase, reason, message and, for a `roll`, the observed tag) and the
/// pass returns `Ok` without touching storage. A stale `status.pending`
/// marker is cleared by the write (the failure supersedes the pending
/// effects); when the failure is already recorded and no marker is left,
/// nothing is written.
///
/// `tag` (`Some` from [`roll`], `None` from [`abort`]) advances
/// `status.observedTag` so a failed release is HELD: the reconciler's
/// `observedTag == spec.image.tag` short-circuit stops re-entering the
/// release. An abort never touches it (Q58).
async fn fail(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    reason: &str,
    message: &str,
    tag: Option<&str>,
) -> Result<(), ControllerError> {
    if failure_recorded(sp, reason, message, tag) && commit::pending(sp).is_none() {
        return Ok(()); // already reported: no status churn on the resync
    }
    let mut state = status_of(sp);
    // The pinned release names survive the failure: the children may be
    // out there (CanaryConflict after the Deployment landed) and an abort
    // must still be able to name them (review P2 a / b).
    commit::clear_transient_keep_identity(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_FAILED);
    if let Some(tag) = tag {
        state["observedTag"] = json!(tag);
    }
    state["conditions"] = json!([condition("Ready", false, reason, message, &now())]);
    write_status(client, key, sp, state).await.map(|_| ())
}

/// True when `sp` already reports exactly this failure, i.e. the pass has
/// nothing new to write. The condition timestamp is deliberately ignored
/// (it is the only field that would differ on a plain resync).
fn failure_recorded(sp: &Value, reason: &str, message: &str, tag: Option<&str>) -> bool {
    let state = status_of(sp);
    if state.get("phase").and_then(Value::as_str) != Some(api::pipeline::PHASE_FAILED) {
        return false;
    }
    if let Some(tag) = tag {
        if state.get("observedTag").and_then(Value::as_str) != Some(tag) {
            return false; // a different tag failed since: re-report
        }
    }
    let Some(ready) = state
        .pointer("/conditions")
        .and_then(Value::as_array)
        .and_then(|conditions| conditions.first())
    else {
        return false;
    };
    let field = |key: &str| ready.get(key).and_then(Value::as_str);
    field("type") == Some("Ready")
        && field("status") == Some("False")
        && field("reason") == Some(reason)
        && field("message") == Some(message)
}

/// `"<kind> <ns>/<name> is missing"` for the failure messages.
fn missing(kind: &str, ns: &str, name: &str) -> String {
    format!("{kind} {ns}/{name} does not exist")
}

/// `"<kind> <ns>/<name> is not owned by this pipeline"` (adoption refusal).
fn conflict(kind: &str, ns: &str, name: &str) -> String {
    format!("{kind} {ns}/{name} exists and is not owned by this pipeline")
}
