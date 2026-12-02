//! Supersede of a committed-but-unapplied canary promotion (TODO **T8.5**,
//! decision **Q58**; Pipeline P2 fix) and abandon of a release whose config
//! the operator removed mid-roll (final review P2 a).
//!
//! `promote_canary` commits `Promoted` + a promotion marker naming the
//! stable patch AND the split reset, then applies them. When the operator
//! flips `spec.image.tag` away from the marker's tag before that happened
//! (observed by `still_current`, or during a crash / a lost-leadership
//! gap), the resume must NOT apply the stale promotion: the stable
//! Deployment would switch to a target nobody asked for, and the canary
//! children would be left behind at the reset split.
//!
//! The release is abandoned either way, so [`supersede_release`] winds it
//! down through the SAME commit point as an abort / rollback:
//!
//! 1. the stable Deployment is re-read to learn where it stands
//!    ([`Stance`]);
//! 2. a rollback marker (the names the promotion marker carries, so a
//!    `spec` that moved on cannot redirect the recycle) is CAS-committed
//!    onto the FRESH object together with the truthful status;
//! 3. `still_current`, then the idempotent effects ([`super::apply_rollback`]:
//!    identity + revision checked deletes, split back to `stable 100`), then
//!    the marker clears (CAS). A crash in between resumes from the marker.
//!
//! [`abandon_release`] is the sibling case with the SAME tag: the operator
//! deleted `spec.release` while the canary was rolling. The build of that
//! tag is still the operator's target, so the tag is promoted DIRECTLY and
//! the canary recycled -- through ONE committed promotion marker flagged
//! `recycle` (the stable patch, the split reset and the child deletes are
//! all resumed from it), so a crash can never leave `Promoted` with the
//! stable unpatched or the children behind.
//!
//! Pure functions + storage side effects, no classes (project convention).

use std::sync::Arc;

use serde_json::{json, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::error::ControllerError;

use super::super::commit;
use super::super::plan::{
    build_ref, container_image, is_terminal, latest_build_for_tag, owned_build, str_at,
};
use super::super::status::{condition, now, status_of};
use super::super::API_GROUP;
use super::{apply, apply_rollback, identity, rollback_marker, ReleaseNames};

/// Where the stable Deployment stands relative to a superseded promotion
/// marker. Pure judgement over the images a fresh GET returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stance {
    /// It already runs the marker image: the promotion HAD landed, so the
    /// committed truth (the stale `observedTag`) stands and the operator's
    /// new target is converged by the normal flow (a flip after a promote
    /// is a regular tag transition, existing semantics).
    Landed,
    /// It never ran the marker image and already runs the operator's
    /// CURRENT target (`spec.image`): the release never touched the stable,
    /// so the status lands `Promoted <spec tag>` and the pipeline is
    /// converged -- nothing is re-rolled.
    OnTarget,
    /// Neither: the committed status is kept and the normal flow builds /
    /// promotes the operator's target.
    Other,
}

/// Wind down a canary promotion the spec moved away from (Pipeline P2).
///
/// `sp` is the FRESH object (the caller re-read it) and `marker` the stale
/// promotion marker. Nothing is patched on the stable Deployment; the
/// children + split are recycled through a committed rollback marker
/// ([`apply_rollback`]: fresh GET + uid / revision / ownership checked,
/// never a blind name delete). See the module docs for the status rules.
#[allow(clippy::too_many_arguments)] // the pipeline identity is the call site's
pub(in crate::controllers::pipeline) async fn supersede_release(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
    ns: &str,
    pipeline: &str,
    uid: &str,
    marker: &Value,
) -> Result<(), ControllerError> {
    let text = |field: &str| marker.get(field).and_then(Value::as_str).unwrap_or("");
    let spec_tag = str_at(sp, "/spec/image/tag").trim().to_string();
    let stale_tag = commit::promotion_tag(marker).to_string();
    let stale_image = text("image").to_string();
    let stable = match apply::get(
        client,
        &Key::new("apps", "deployments", ns, text("deployment")),
    )
    .await?
    {
        Some(dep) => container_image(&dep, text("container")).map(str::to_string),
        None => None,
    };
    let stance = match stable.as_deref() {
        Some(image) if !stale_image.is_empty() && image == stale_image => Stance::Landed,
        Some(image) if !spec_tag.is_empty() && image == commit::spec_reference(sp) => {
            Stance::OnTarget
        }
        _ => Stance::Other,
    };
    tracing::warn!(
        pipeline,
        pending_tag = %stale_tag,
        spec_tag = %spec_tag,
        stance = ?stance,
        "canary: promotion marker superseded by the spec; the release is rolled back"
    );

    // The names the stale marker carries are the children that were actually
    // created: they ride into the rollback marker, so a `spec.release` that
    // moved on cannot redirect the recycle. A legacy marker without names
    // takes the single owned pair still out there (review P2 a); no names
    // at all -> the identity sweep alone.
    let discovered = identity::discover(client, ns, pipeline, uid).await?;
    let names = ReleaseNames::read_from(marker).or_else(|| discovered.single());
    let rollback = rollback_marker(names.as_ref());
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    if stance == Stance::OnTarget {
        state["phase"] = json!(api::pipeline::PHASE_PROMOTED);
        state["observedTag"] = json!(spec_tag);
        if let Some(build) = latest_terminal_build(client, ns, pipeline, uid, &spec_tag).await? {
            state["lastBuild"] = build_ref(&build);
        }
        state["conditions"] = json!([condition(
            "Ready",
            true,
            "Promoted",
            &format!(
                "spec tag moved to {spec_tag} while the {stale_tag} promotion was owed; \
                 the stale promotion was dropped and the canary rolled back"
            ),
            &now(),
        )]);
    }
    let committed = commit::commit_status(client, key, sp, state, Some(rollback.clone())).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the marker resumes later
    }
    apply_rollback(client, ns, pipeline, uid, &rollback).await?;
    commit::clear_pending(client, key, &committed).await
}

/// Wind down a release whose `spec.release` the operator removed while the
/// tag stayed (review P2 a): the build of that tag is the operator's
/// target, so the tag is promoted DIRECTLY (stable image patch, the normal
/// `promote` contract) and the abandoned canary recycled -- children +
/// split -- through ONE committed marker, in that order of linearization:
///
/// 1. `Promoted <tag>` + a promotion marker (`canary: true`, `recycle:
///    true`, the release names) is CAS-committed; a Conflict touches
///    nothing and the pass re-decides;
/// 2. `still_current`, then [`commit::apply_promotion`]: the stable patch,
///    then [`apply_rollback`] through the marker's names + the identity
///    sweep; a crash in between resumes from the marker
///    (`repair::resume_pending`, `promotion_matches_spec` holds: the spec
///    still names the tag);
/// 3. the marker clears.
///
/// The identity is the pinned rollout / marker / owned children
/// ([`identity::resolve_from`]) -- never the spec, which no longer has a
/// release.
#[allow(clippy::too_many_arguments)] // the release identity is the call site's
pub(in crate::controllers::pipeline) async fn abandon_release(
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
    let discovered = identity::discover(client, ns, pipeline, uid).await?;
    let names = identity::resolve_from(sp, &discovered);
    tracing::warn!(
        pipeline,
        tag,
        "canary: spec.release was removed mid-roll; the tag is promoted directly \
         and the canary recycled"
    );
    let mut state = status_of(sp);
    commit::clear_transient(&mut state);
    state["phase"] = json!(api::pipeline::PHASE_PROMOTED);
    state["observedTag"] = json!(tag);
    state["lastBuild"] = build_ref(latest);
    state["conditions"] = json!([condition(
        "Ready",
        true,
        "Promoted",
        &format!(
            "promoted {reference} directly: spec.release was removed while the canary \
             rolled; the canary was recycled"
        ),
        &now(),
    )]);
    let mut marker = commit::promotion_marker(
        tag,
        reference,
        str_at(sp, "/spec/target/deployment").trim(),
        str_at(sp, "/spec/target/container").trim(),
    );
    marker["canary"] = json!(true);
    marker[commit::MARKER_RECYCLE] = json!(true);
    if let Some(names) = &names {
        names.write_into(&mut marker);
    }
    let committed = commit::commit_status(client, key, sp, state, Some(marker.clone())).await?;
    if !commit::still_current(client, key, &committed).await? {
        return Ok(()); // a newer write landed: the marker resumes later
    }
    commit::apply_promotion(client, ns, pipeline, uid, &marker).await?;
    commit::clear_pending(client, key, &committed).await
}

/// The newest terminal `Build` of THIS pipeline for `tag` (fresh LIST), for
/// the `lastBuild` of the truthful `Promoted <spec tag>` status.
async fn latest_terminal_build(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
    tag: &str,
) -> Result<Option<Value>, ControllerError> {
    let listed = client
        .list(&KeyPrefix::new(API_GROUP, "builds", Some(ns.to_string())))
        .await?;
    let owned: Vec<&Value> = listed
        .iter()
        .filter(|build| owned_build(build, pipeline, uid))
        .collect();
    Ok(latest_build_for_tag(&owned, tag)
        .filter(|build| is_terminal(build))
        .cloned())
}
