//! `ServicePipeline` controller (TODO **T8.3** / **T8.5**, decisions **Q56**
//! / **Q58**): the M2 CI/CD pipeline face.
//!
//! One ServicePipeline object = one service = one image, built and published
//! once per tag transition:
//!
//! * [`reconcile`] compares `spec.image.tag` with `status.observedTag`.
//!   A non-terminal child `Build` holds the pipeline in `Building` /
//!   `Publishing`; a terminal one is promoted (target Deployment image
//!   patched, `observedTag` advanced, `Ready=True`) or reported failed
//!   (`Ready=False`, reason `BuildFailed`). A tag with no build history
//!   creates exactly ONE child named
//!   `<pipeline>-<tag>-<random>`; a `Failed` build for the SAME tag is held
//!   (no rebuild loop) -- re-applying a new tag is the retry.
//! * [`build::reconcile`] runs the per-Build phase machine
//!   `Building -> Publishing -> Succeeded|Failed`, driving the docker CLI
//!   through [`executor`] and the embedded registry through [`publish`].
//! * With `spec.release` set (T8.5/Q58) a Succeeded build no longer patches
//!   the stable Deployment: [`canary::roll`] owns a canary Deployment/Service
//!   pair plus the `TrafficSplit` weights and promotes on the last soaked
//!   step; `spec.release.abort` runs [`canary::abort`] before anything else.
//! * Commit point ([`commit`], T8.3/T8.5 blocker): every decision with an
//!   external side effect -- the stable image patch of a promote, the split
//!   reset, the canary children deletes of an abort / rollback -- is
//!   CAS-committed to the pipeline status FIRST (final phase + a
//!   `status.pending` marker naming the effects still owed), the object is
//!   re-read, and only then do the idempotent effects run and the marker
//!   clear. A lost CAS therefore never reaches the stable Deployment, and a
//!   crash between the commit and the effects is resumed from the marker
//!   by [`repair::resume_pending`] instead of being forgotten.
//! * Stale transient phases ([`repair::converge_stale_state`]): a tag flip
//!   BACK to the observed one while `Building`/`Publishing`/`Rolling` makes
//!   the pipeline converged with a status that still claims a transient
//!   phase. The converged short-circuit alone would freeze that lie (and
//!   leak the canary children at their last weight), so the pass repairs
//!   it: `Rolling` -> [`canary::rollback`] (children recycled, split back
//!   to stable, `Promoted`), `Building`/`Publishing` -> re-report the
//!   observed tag as `Promoted` while the in-flight child keeps running
//!   under the Build worker.
//! * [`retention`] bounds the terminal `Build` history per owner to the
//!   newest [`BUILD_HISTORY_RETENTION`] (long-run GC): active children are
//!   never touched, and the sweep rides this same reconcile -- no extra
//!   task, loop or LIST, and a failed DELETE is retried by the requeue.
//!   While a tag is still pending (`status.observedTag != spec.image.tag`)
//!   or a stale transient phase is being repaired, the Build the pass will
//!   promote/hold is protected from the sweep even when it sorts outside
//!   the newest-N (R1): the bound is then `BUILD_HISTORY_RETENTION + 1`,
//!   never more. The worker hands us a CACHED pipeline while the children
//!   are listed FRESH, so a non-empty plan is applied only after a fresh
//!   GET proves the snapshot's identity/spec/status still hold (the
//!   deletion linearization point). The sweep is DEGRADED, never blocking:
//!   its error surfaces only after promote/hold/mint ran ([`repair::combine`]).
//! * A NON-converged pipeline holding a child in a phase outside the Build
//!   phase machine fails closed with a terminal, stable
//!   `Failed`/`InvalidBuildPhase` report ([`hold_invalid_child`]): the Build
//!   worker ignores such a child, so mirroring `Building` would spin forever.
//!   The child is never promoted, never used to mint, never rewritten and
//!   never reclaimed as terminal history; the state holds until the operator
//!   removes/fixes it. A CONVERGED pipeline keeps its `Promoted` status
//!   untouched (DL11).
//!
//! Disabled posture (Q56): with `ManagerConfig::pipeline == None` the runner
//! spawns no worker and enqueues nothing at all; [`reconcile`] is then a
//! no-op, so an install that never sets `--pipeline-*` behaves exactly like
//! the pre-T8.3 controller set.
//!
//! JSON-only wire (Q10): every function works on raw `serde_json::Value`.
//! Status writes are full-object CAS (no `/status` subresource) via
//! [`status::write_status`], which also owns the bounded log tail.

pub mod build;
/// Canary release controller (TODO **T8.5**, decision **Q58**): owns the
/// `<deployment>-canary` / `<service>-canary` children and the per-step
/// `TrafficSplit` weights; promotes into the stable Deployment or aborts.
mod canary;
/// Commit-point plumbing: the `status.pending` marker protocol that puts
/// the status CAS BEFORE every external side effect (T8.3/T8.5).
mod commit;
pub mod executor;
/// Canary-release finalizer on the `ServicePipeline` (`init-pro.io/canary-
/// cleanup`, T8.5): pure helpers + the CAS add; re-exported by `commit`.
mod finalizer;
/// Pure decisions over raw JSON (naming, ownership, phases, image patch).
mod plan;
pub mod publish;
/// Resume of committed-but-unapplied decisions (`status.pending`) and
/// repair of stale transient phases; also the degraded-sweep result merge.
mod repair;
/// Bounded terminal-`Build` history per owning pipeline (T8.3 long-run GC).
mod retention;
/// Scratch sweeper (batch D / B4): reclaims `image.tar` / import staging
/// dirs leaked by a crashed or killed worker.
mod scratch;
mod status;
/// Test support: the deterministic interleaving client shared by the
/// pipeline test modules (compile-time only).
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use serde_json::{json, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::error::ControllerError;
use crate::id::add_label;
use crate::object::{name, namespace, owner_reference, resource_version, semantic_eq};

use plan::{
    active_phase, build_name_with, build_ref, failed_ready_condition, failure_reported,
    invalid_child, invalid_phase, is_terminal, latest_build_for_tag, owned_build, phase_of,
    set_container_image, str_at, string_array, BUILD_FAILED_REASON, INVALID_CHILD_REASON,
};
use status::{condition, now, status_of, write_status};

/// API group shared by `ServicePipeline` + `Build` (same as `api`'s).
const API_GROUP: &str = "init-pro.io";
/// `ServicePipeline` kind (the controller ownerReference kind).
const PIPELINE_KIND: &str = "ServicePipeline";
/// Label stamped on Build children: owning pipeline name.
const PIPELINE_LABEL: &str = "init-pro.io/pipeline";

/// Terminal Builds kept per owning ServicePipeline (newest-N history bound,
/// T8.3 long-run GC; see [`retention`]).
pub use retention::BUILD_HISTORY_RETENTION;

/// Pipeline controller configuration (Q56). `None` in
/// `ManagerConfig::pipeline` keeps the whole pipeline plane off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineConfig {
    /// Registry authority pushes target (`host:port`); a repository that
    /// carries its own host overrides it per image.
    pub registry_addr: String,
    /// Scratch root for `docker save` tarballs (`<data_dir>/pipeline`).
    pub scratch_dir: std::path::PathBuf,
    /// Docker CLI to exec (env `INIT_PRO_DOCKER`, default `docker`).
    pub docker_bin: String,
    /// Build/save timeout when `spec.timeoutSeconds == 0` (default 900).
    pub default_timeout_seconds: u64,
    /// A1 hardening: upper bound on the *decoded* `docker save` archive a
    /// Build pass imports (default 8 GiB). The importer streams layers to
    /// `<scratch>/import` so the bound guards the DISK, never the RSS.
    pub max_image_bytes: u64,
}

/// Reconcile one `ServicePipeline` (`sp`, raw JSON).
pub async fn reconcile(
    client: &Arc<dyn Client>,
    sp: &Value,
    cfg: &Option<PipelineConfig>,
) -> Result<(), ControllerError> {
    let Some(cfg) = cfg else {
        return Ok(()); // pipeline plane disabled (no worker either)
    };
    // B4: reclaim scratch leaked by a crashed/killed worker. Throttled to
    // one pass per SWEEP_INTERVAL process-wide; the first reconcile after
    // boot is the start-up sweep. Best effort: never fails a reconcile.
    scratch::sweep_due(&cfg.scratch_dir).await;
    let (Some(ns), Some(pipeline)) = (namespace(sp), name(sp)) else {
        return Ok(());
    };
    // Deletion (Q58 / T8.5 review defect 3): a pipeline holding the canary
    // finalizer is `Terminating`, not gone -- its release (canary children,
    // split weights, finalizer) is settled BEFORE the spec is read, because
    // a deleting spec may be anything. A plain pipeline (no finalizer) was
    // already hard-deleted and never reaches a reconcile; a namespace drain
    // hard-deletes through storage and races nothing here.
    if sp
        .pointer("/metadata/deletionTimestamp")
        .map(|v| !v.is_null())
        .unwrap_or(false)
    {
        let key = Key::new(API_GROUP, "servicepipelines", ns, pipeline);
        return canary::cleanup_on_delete(client, &key, ns, pipeline).await;
    }
    let repository = str_at(sp, "/spec/image/repository").trim();
    let tag = str_at(sp, "/spec/image/tag").trim();
    if repository.is_empty() || tag.is_empty() {
        return Ok(()); // no image configured yet
    }
    if sp.pointer("/spec/paused").and_then(Value::as_bool) == Some(true) {
        return Ok(()); // paused: hold the observed tag
    }
    let context = str_at(sp, "/spec/source/context").trim();
    let archive = str_at(sp, "/spec/source/archive").trim();
    if context.is_empty() && archive.is_empty() {
        return Ok(()); // no source: nothing to build
    }
    let uid = sp
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key = Key::new(API_GROUP, "servicepipelines", ns, pipeline);

    // Q58 abort: drain the split, then delete the canary children. Runs before
    // the build path so an abort never starts or promotes a build. The
    // abort owns its own commit point (fresh GET + Aborted status + rollback
    // marker BEFORE any delete).
    if canary::abort_requested(sp) {
        return canary::abort(client, &key, sp, ns, pipeline, uid).await;
    }

    // Commit-point resume (T8.3/T8.5 blocker): a `status.pending` marker
    // means an earlier pass CAS-committed a decision and crashed before
    // its effects landed (or lost the clear). Those effects are owed
    // BEFORE anything new is decided: the committed status is the truth
    // the cluster must be brought in line with.
    if commit::pending(sp).is_some() {
        return repair::resume_pending(client, &key, sp, ns, pipeline, uid).await;
    }

    // Children are listed FRESH through the client (the cache lags and this
    // pass owns its CAS base); only controller-owned children of THIS
    // pipeline count.
    let builds = client
        .list(&KeyPrefix::new(API_GROUP, "builds", Some(ns.to_string())))
        .await?;
    let owned: Vec<&Value> = builds
        .iter()
        .filter(|b| owned_build(b, pipeline, uid))
        .collect();

    // R1 (review blocker): the promote/canary/hold decision below reads the
    // PRE-sweep list (`owned`), so while `spec.image.tag` is NOT yet
    // observed -- or a stale transient phase is being repaired -- the one
    // Build it will select for this tag must survive the sweep even when the
    // tag has fallen out of the newest-N history (`dev` -> 10+ `prod` ->
    // `dev`). Without this a Succeeded child is deleted first and then
    // promoted to a dangling `lastBuild`, and a Failed one is re-minted on
    // the next pass (rebuild loop). A Failed hold never advances
    // `observedTag`, so its protection lasts as long as the spec stays on
    // the tag; a Succeeded promote converges the pipeline and the next pass
    // resumes the plain newest-N sweep.
    let converged = status_of(sp).get("observedTag").and_then(Value::as_str) == Some(tag);
    let repair = repair::converged_needs_repair(sp);
    let protected = (!converged || repair)
        .then(|| latest_build_for_tag(&owned, tag))
        .flatten();
    let plan = retention::retention_plan(&owned, BUILD_HISTORY_RETENTION, protected);

    // Common steady state (DL11): a converged pipeline with a terminal
    // status and nothing to reclaim returns without a GET, a status write
    // or a child. Everything below is a mutating pass.
    if converged && plan.is_empty() && !repair {
        return Ok(());
    }

    // Deletion / mutation linearization point (R1 follow-up). `sp` comes
    // from the informer CACHE while the children above were listed FRESH:
    // an operator tag flip (or a pause, delete marker, abort, source or
    // status change) may already be committed server-side. Before deleting
    // anything or acting on a pending tag, re-read the pipeline and require
    // the SAME uid, delete marker, spec and status as the cached snapshot
    // (`retention::same_deletion_basis`). On any difference delete nothing
    // and return: the watch/resync reconciles the fresh object. On equality
    // the plan is recomputed from the fresh object -- the deletions are
    // linearized at this GET, so a flip committed after it is handled by
    // the next pass and one committed before it is never missed.
    let Some(current) = client.get(&key).await? else {
        return Ok(()); // deleted concurrently: nothing to sweep or build
    };
    if !retention::same_deletion_basis(sp, &current) {
        return Ok(()); // stale snapshot: let the watch/resync re-reconcile
    }
    let sp: &Value = &current;
    let tag = str_at(sp, "/spec/image/tag").trim();
    let reference = format!("{}:{}", repository.trim_end_matches(':'), tag);
    let converged = status_of(sp).get("observedTag").and_then(Value::as_str) == Some(tag);
    let repair = repair::converged_needs_repair(sp);
    let protected = (!converged || repair)
        .then(|| latest_build_for_tag(&owned, tag))
        .flatten();

    // Long-run GC (T8.3): bound this owner's TERMINAL Build history to the
    // newest BUILD_HISTORY_RETENTION. The pass already listed the children,
    // so the sweep adds no task and no extra LIST. DEGRADED (blocker): a
    // failed DELETE never blocks promote/hold/mint -- the main flow runs
    // regardless and the sweep error is surfaced afterwards only so the
    // worker requeues and retries it (`repair::combine`).
    let swept = retention::sweep(
        client,
        &owned,
        BUILD_HISTORY_RETENTION,
        protected,
        &retention::SweepContext {
            pipeline,
            uid,
            current_tag: tag,
        },
    )
    .await;

    // Already promoted for this tag: never regress, never rebuild. Checked
    // BEFORE the in-flight mirror (DL11): a converged pipeline may still own
    // a non-terminal child (another tag, or an unknown phase the Build
    // worker ignores) and mirroring it would flip `Promoted` back to
    // `Building` on every resync. The sweep above still bounds the history.
    // A stale TRANSIENT phase (flip-back mid-build / mid-roll) is repaired
    // instead of being frozen by this short-circuit.
    if converged {
        if !repair {
            return repair::combine(swept, Ok(()));
        }
        let main =
            repair::converge_stale_state(client, &key, sp, &owned, ns, pipeline, uid, tag).await;
        return repair::combine(swept, main);
    }

    let main = converge(client, &key, sp, &owned, ns, pipeline, uid, tag, &reference).await;
    repair::combine(swept, main)
}

/// The NON-converged main flow: fail closed on an invalid child, mirror an
/// in-flight one, promote / roll / hold the terminal child of THIS tag, or
/// mint exactly one new Build.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
async fn converge(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    owned: &[&Value],
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
    reference: &str,
) -> Result<(), ControllerError> {
    // T8.5 review defect 1: a release still in flight for ANOTHER tag -- or
    // the residue a `Failed` one pinned -- is wound down FIRST, through the
    // abort's commit point. Deciding the new tag straight over it (invalid
    // child, phase mirror, build, promote) used to clear the pinned rollout
    // while the canary children kept their last weight, and a forward flip
    // onto a built tag even patched the stable Deployment under a 50/50
    // split. The next pass builds / promotes the new tag from a clean slate.
    if canary::transition_needed(sp, reference) {
        return canary::rollback_transition(client, key, sp, ns, pipeline, uid, tag).await;
    }

    // Fail closed on a child outside the Build phase machine (the Build
    // worker ignores it, so the in-flight mirror below would hold
    // `Building` forever): report a terminal, stable
    // `Failed`/`InvalidBuildPhase` instead. Never promote or mint through
    // the invalid child; retention never counts it as terminal.
    if let Some(invalid) = invalid_child(owned) {
        return hold_invalid_child(client, key, sp, invalid).await;
    }

    // In-flight child: mirror its phase and let its worker finish (no
    // duplicate build, no promotion before the push lands).
    if let Some(active) = owned.iter().find(|b| !is_terminal(b)) {
        let mut state = status_of(sp);
        commit::clear_transient(&mut state);
        state["phase"] = json!(active_phase(active));
        return write_status(client, key, sp, state).await.map(|_| ());
    }

    // The child for THIS tag (never "newest child of any tag": see
    // `latest_build_for_tag`).
    if let Some(latest) = latest_build_for_tag(owned, tag) {
        if phase_of(latest) == api::build::PHASE_FAILED {
            return hold_failure(client, key, sp, latest, tag).await;
        }
        if phase_of(latest) == api::build::PHASE_SUCCEEDED {
            // Q58: a canary release never patches the stable Deployment
            // directly -- it rolls the canary and promotes on the last
            // soaked step.
            if canary::has_release(sp) {
                return canary::roll(client, key, sp, latest, ns, pipeline, uid, tag, reference)
                    .await;
            }
            // Review P2 a: the release config vanished under a ROLLING
            // release (same tag). A plain promote would drop the pinned
            // identity and leave the children + their split weights
            // behind forever; the release is abandoned through one committed
            // marker instead (promote directly + recycle).
            if canary::release_in_flight(sp) {
                return canary::abandon_release(
                    client, key, sp, latest, ns, pipeline, uid, tag, reference,
                )
                .await;
            }
            return promote(client, key, sp, latest, ns, pipeline, uid, tag, reference).await;
        }
    }

    create_build(client, key, sp, ns, pipeline, uid, tag, reference).await
}

/// Latest build for this tag already Failed: report once, never rebuild.
///
/// The idempotency guard is [`plan::failure_reported`]: same child AND
/// phase `Failed` AND the `Ready=False` / `BuildFailed` condition. Phase +
/// `lastBuild` alone would also match the [`hold_invalid_child`] report of
/// the SAME child, so a child the operator fixes from an unknown phase to a
/// valid `Failed` is re-reported here instead of keeping the stale
/// `InvalidBuildPhase` text; a genuine repeat still writes nothing.
async fn hold_failure(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    latest: &Value,
    tag: &str,
) -> Result<(), ControllerError> {
    let latest_name = name(latest).unwrap_or_default();
    let mut state = status_of(sp);
    // Already reported = same child AND phase Failed AND Ready=False /
    // `BuildFailed`. The name alone is not enough: `create_build` stamps
    // lastBuild while the phase is still Building, so a child that failed
    // after creation must be reported once (scripts/delivery-e2e.sh, batch
    // E) instead of holding Building forever. Phase + name alone is not
    // enough either: `hold_invalid_child` leaves the SAME Failed +
    // lastBuild pair behind, so the pass that finds the child validly
    // `Failed` must replace that stale `InvalidBuildPhase` text.
    if failure_reported(&state, latest_name) {
        return Ok(()); // hold Failed (no rebuild loop, no status churn)
    }
    let ts = now();
    // A rollout carrying pinned release names survives (an abort must still
    // be able to name the children of a release left mid-roll).
    commit::clear_transient_keep_identity(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_FAILED);
    state["lastBuild"] = build_ref(latest);
    state["conditions"] = json!([condition(
        "Ready",
        false,
        BUILD_FAILED_REASON,
        &format!("build {latest_name} failed for tag {tag}"),
        &ts
    )]);
    write_status(client, key, sp, state).await.map(|_| ())
}

/// Non-converged pipeline holding a child in an unknown phase: fail closed
/// (R1 follow-up, invalid-child residual).
///
/// The Build worker deliberately ignores such a child (it only warns), so it
/// can never finish and never becomes terminal; mirroring it as `Building`
/// would hold the pipeline in-flight forever. Report ONE terminal, stable
/// `Failed` / `InvalidBuildPhase` condition naming the child instead, and
/// never promote, mint or rewrite the child itself (it is not terminal, so
/// retention never counts it). `lastBuild` names the offending child so a
/// later valid `Failed` child is not mistaken for an already-reported hold
/// (and [`hold_failure`] tells the two reports apart by condition reason).
/// The report is idempotent: while the same child stays invalid the status
/// is not touched again (no resync rewrite loop); removing or fixing the
/// child lets the next pass proceed normally.
async fn hold_invalid_child(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    child: &Value,
) -> Result<(), ControllerError> {
    let child_name = name(child).unwrap_or_default();
    let phase = invalid_phase(child).unwrap_or_default();
    let message =
        format!("build {child_name} has unknown phase {phase:?}; remove or fix the invalid child");
    let mut state = status_of(sp);
    // Already reported = phase Failed AND lastBuild is this child AND the
    // Ready=False / `InvalidBuildPhase` condition with this exact message
    // (the message names child + phase, so another invalid child, or the
    // `BuildFailed` text, is never taken for a repeat).
    let reported = state.get("phase").and_then(Value::as_str) == Some(api::pipeline::PHASE_FAILED)
        && state.pointer("/lastBuild/name").and_then(Value::as_str) == Some(child_name)
        && failed_ready_condition(&state, INVALID_CHILD_REASON)
            .is_some_and(|c| c.get("message").and_then(Value::as_str) == Some(message.as_str()));
    if reported {
        return Ok(()); // stable hold: no status churn on resync
    }
    let ts = now();
    commit::clear_transient_keep_identity(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_FAILED);
    state["lastBuild"] = build_ref(child);
    state["conditions"] = json!([condition(
        "Ready",
        false,
        INVALID_CHILD_REASON,
        &message,
        &ts
    )]);
    write_status(client, key, sp, state).await.map(|_| ())
}

/// Latest build for this tag Succeeded: patch the target Deployment (Q56)
/// and record the promotion -- in THAT order of linearization, but with the
/// status CAS as the COMMIT POINT (T8.3 blocker):
///
/// 1. the `Promoted` status plus a `pending` promotion marker (tag, image,
///    target Deployment + container) is CAS-written onto the snapshot. A
///    Conflict means a newer spec/status landed: nothing is patched and
///    the worker requeues on the fresh object;
/// 2. the object is re-read and must still match (`commit::still_current`);
/// 3. the idempotent effects run (`commit::apply_promotion`: the image
///    patch; a missing Deployment/container is skipped, never fatal);
/// 4. the marker is cleared; a Conflict here keeps it, and the next pass
///    resumes step 3 through `repair::resume_pending` before anything else.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
async fn promote(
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
    let ts = now();
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_PROMOTED);
    state["observedTag"] = json!(tag);
    state["lastBuild"] = build_ref(latest);
    state["conditions"] = json!([condition(
        "Ready",
        true,
        "Promoted",
        &format!("promoted {reference}"),
        &ts
    )]);
    let marker = commit::promotion_marker(
        tag,
        reference,
        str_at(sp, "/spec/target/deployment").trim(),
        str_at(sp, "/spec/target/container").trim(),
    );
    let committed = commit::commit_status(client, key, sp, state, Some(marker.clone())).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the marker resumes later
    }
    commit::apply_promotion(client, ns, pipeline, uid, &marker).await?;
    commit::clear_pending(client, key, &committed).await
}

/// Create the ONE `Build` child for `(pipeline, tag)`, then mark Building.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
async fn create_build(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
    reference: &str,
) -> Result<(), ControllerError> {
    let build_name = build_name_with(pipeline, tag, &crate::id::rand_suffix(5));
    let spec = api::build::BuildSpec {
        pipeline: pipeline.to_string(),
        image: api::pipeline::PipelineImage {
            repository: str_at(sp, "/spec/image/repository").trim().to_string(),
            tag: tag.to_string(),
        },
        source: api::pipeline::PipelineSource {
            context: str_at(sp, "/spec/source/context").trim().to_string(),
            dockerfile: str_at(sp, "/spec/source/dockerfile").trim().to_string(),
            archive: str_at(sp, "/spec/source/archive").trim().to_string(),
        },
        args: string_array(sp.pointer("/spec/build/args")),
        timeout_seconds: sp
            .pointer("/spec/build/timeoutSeconds")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32,
    };
    let mut value = serde_json::to_value(api::build::new_build(&build_name, ns, spec))
        .map_err(|e| ControllerError::Internal(format!("encode Build {ns}/{build_name}: {e}")))?;
    value["metadata"]["ownerReferences"] = json!([owner_reference(
        pipeline,
        uid,
        PIPELINE_KIND,
        api::pipeline::API_VERSION
    )]);
    add_label(&mut value, PIPELINE_LABEL, pipeline);
    let build_key = Key::new(API_GROUP, "builds", ns, &build_name);
    match client.create(&build_key, value).await {
        Ok(_) => tracing::debug!(build = %build_name, namespace = ns, "pipeline created Build"),
        Err(e) if e.is_already_exists() => {} // benign: next pass observes it
        Err(e) => return Err(e),
    }
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_BUILDING);
    state["lastBuild"] = json!({"name": build_name, "image": reference});
    write_status(client, key, sp, state).await.map(|_| ())
}

/// Patch `ns/deployment`'s `container` image to `reference` (Q56/Q58
/// promotion effect; the target comes from the pipeline's `spec.target` at
/// commit time and rides in the promotion marker, so the resume path never
/// re-reads a spec that may have moved on).
///
/// Best effort on shape, strict on concurrency: a missing Deployment or
/// container never fails the pass (the image is published either way, and
/// the status already says `Promoted`), an already-current image is a
/// no-op, and a CAS race is a Conflict so the worker requeues.
pub(super) async fn patch_deployment_image(
    client: &Arc<dyn Client>,
    ns: &str,
    deployment: &str,
    container: &str,
    reference: &str,
) -> Result<(), ControllerError> {
    if deployment.is_empty() {
        return Ok(()); // no target: publish only
    }
    let key = Key::new("apps", "deployments", ns, deployment);
    let Some(dep) = client.get(&key).await? else {
        tracing::warn!(
            deployment,
            namespace = ns,
            "pipeline target Deployment is missing; image patch skipped"
        );
        return Ok(());
    };
    let mut next = dep.clone();
    if !set_container_image(&mut next, container, reference) {
        tracing::warn!(
            deployment,
            namespace = ns,
            "pipeline target container not found; image patch skipped"
        );
        return Ok(());
    }
    if semantic_eq(&dep, &next) {
        return Ok(()); // already on this image
    }
    client
        .update(&key, next, resource_version(&dep))
        .await
        .map(|_| ())
        .map_err(|e| {
            if e.is_conflict() {
                ControllerError::Conflict(format!(
                    "pipeline image patch raced on Deployment {ns}/{deployment}"
                ))
            } else {
                e
            }
        })
}
