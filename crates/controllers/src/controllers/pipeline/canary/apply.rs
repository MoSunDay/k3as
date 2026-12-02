//! Storage effects of the canary release (TODO **T8.5**, decision **Q58**):
//! the get/create-CAS upsert of the canary Deployment/Service, the
//! `TrafficSplit.spec.backends` patch and the abort/rollback-side deletes.
//!
//! Every write is get -> merge -> CAS (`resourceVersion`) so a lost race
//! surfaces as [`ControllerError::Conflict`] and the worker requeues
//! rate-limited instead of clobbering another writer.
//!
//! Deletes are never blind (T8.5 blocker): a child is re-read, its release
//! identity (pipeline ownerReference + canary label) is checked against the
//! live object, and the delete is a compare-and-delete against the revision
//! the re-read returned. A Conflict re-reads and re-checks (bounded); a
//! NotFound is idempotent progress; a foreign object is never touched.

use std::sync::Arc;

use serde_json::Value;
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;
use crate::object::{resource_version, semantic_eq};

use super::plan;

/// `TrafficSplit` API coordinates (T8.2/Q57).
const SPLIT_GROUP: &str = "init-pro.io";
const SPLIT_RESOURCE: &str = "trafficsplits";

/// Bounded re-read/re-try attempts for one child delete or split patch.
const WRITE_RETRIES: usize = 3;

/// Outcome of an [`ensure_deployment`] / [`ensure_service`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ensured {
    /// Created or converged onto the desired shape.
    Ok,
    /// The object exists and is NOT controlled by this pipeline.
    Foreign,
}

/// Outcome of a [`delete_canary_child`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reclaimed {
    /// Deleted at the revision the fresh GET returned.
    Deleted,
    /// Already absent (idempotent).
    Gone,
    /// Present but not this pipeline's canary child: never touched.
    Foreign,
}

/// `TrafficSplit` key inside the pipeline's namespace.
pub(super) fn split_key(ns: &str, name: &str) -> Key {
    Key::new(SPLIT_GROUP, SPLIT_RESOURCE, ns, name)
}

/// `client.get`, kept here so `mod.rs` reads as a sequence of steps.
pub(super) async fn get(
    client: &Arc<dyn Client>,
    key: &Key,
) -> Result<Option<Value>, ControllerError> {
    client.get(key).await
}

/// Create the canary Deployment or converge the owned one (never adopts).
pub(super) async fn ensure_deployment(
    client: &Arc<dyn Client>,
    key: &Key,
    desired: Value,
    pipeline: &str,
    uid: &str,
) -> Result<Ensured, ControllerError> {
    upsert(client, key, desired, plan::merge_deployment, pipeline, uid).await
}

/// Create the canary Service or converge the owned one (never adopts).
pub(super) async fn ensure_service(
    client: &Arc<dyn Client>,
    key: &Key,
    desired: Value,
    pipeline: &str,
    uid: &str,
) -> Result<Ensured, ControllerError> {
    upsert(client, key, desired, plan::merge_service, pipeline, uid).await
}

/// True when `split` is wired to this release: its backends name the stable
/// or the canary Service (or its entry `spec.service` is the stable one).
/// Pure.
pub(super) fn split_references_release(split: &Value, stable: &str, canary: &str) -> bool {
    fn service(backend: &Value) -> &str {
        backend.get("service").and_then(Value::as_str).unwrap_or("")
    }
    let wired = split
        .pointer("/spec/backends")
        .and_then(Value::as_array)
        .is_some_and(|backends| {
            backends
                .iter()
                .any(|b| service(b) == stable || service(b) == canary)
        });
    wired || split.pointer("/spec/service").and_then(Value::as_str) == Some(stable)
}

/// `TrafficSplit.spec.backends` <- `backends`.
///
/// Fresh GET + release-identity check + revision CAS: a split that is not
/// wired to this release is left untouched (there is nothing of this
/// release to reset in it), a Conflict re-reads and re-applies (bounded),
/// and an absent split is fine (the roll path already reported it; abort
/// and rollback tolerate it).
pub(super) async fn patch_split(
    client: &Arc<dyn Client>,
    key: &Key,
    backends: Vec<api::traffic::SplitBackend>,
    stable: &str,
    canary: &str,
) -> Result<(), ControllerError> {
    for _ in 0..WRITE_RETRIES {
        let Some(current) = get(client, key).await? else {
            return Ok(());
        };
        if !split_references_release(&current, stable, canary) {
            tracing::warn!(
                split = %key.as_path(),
                "canary: TrafficSplit is not wired to this release; leaving it untouched"
            );
            return Ok(());
        }
        let mut next = current.clone();
        next["spec"]["backends"] = serde_json::to_value(backends.clone())
            .map_err(|e| ControllerError::Internal(format!("encode split backends: {e}")))?;
        if semantic_eq(&current, &next) {
            return Ok(()); // already on these weights
        }
        match client.update(key, next, resource_version(&current)).await {
            Ok(_) => return Ok(()),
            Err(e) if e.is_conflict() => continue, // re-read and re-check
            Err(e) => return Err(e),
        }
    }
    Err(ControllerError::Conflict(format!(
        "canary split write raced on {}",
        key.as_path()
    )))
}

/// True when `child` is THIS pipeline's canary child: controlled by the
/// pipeline (`plan::owned_by`) and carrying the canary marker label. Pure.
pub(super) fn is_canary_child(child: &Value, pipeline: &str, uid: &str) -> bool {
    let canary = child
        .pointer("/metadata/labels")
        .and_then(|labels| labels.get(plan::CANARY_LABEL))
        .and_then(Value::as_str);
    plan::owned_by(child, pipeline, uid) && canary == Some("true")
}

/// True when no child named by `names` is still THIS pipeline's canary
/// child: absent, or present but no longer owned + canary-labelled (a
/// foreign successor under the same name is never touched, so it is not
/// something this release still owes). `None` (nothing could be named --
/// review P2 a) and an empty name are vacuously gone. Fresh GETs, pure
/// judgement.
pub(super) async fn canary_children_gone(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
    names: Option<&plan::ReleaseNames>,
) -> Result<bool, ControllerError> {
    let Some(names) = names else {
        return Ok(true);
    };
    let deployment = match names.canary_deployment.is_empty() {
        true => None,
        false => {
            get(
                client,
                &Key::new("apps", "deployments", ns, &names.canary_deployment),
            )
            .await?
        }
    };
    let service = match names.canary_service.is_empty() {
        true => None,
        false => get(client, &Key::new("", "services", ns, &names.canary_service)).await?,
    };
    Ok(child_gone(deployment.as_ref(), pipeline, uid)
        && child_gone(service.as_ref(), pipeline, uid))
}

/// One child's share of [`canary_children_gone`]. Pure.
fn child_gone(child: Option<&Value>, pipeline: &str, uid: &str) -> bool {
    child.is_none_or(|current| !is_canary_child(current, pipeline, uid))
}

/// True when the split named by `names` has nothing of this release left to
/// reset: no names / no split name, an absent split, a split not wired to
/// this release (never touched by the reset anyway), or one already at
/// `stable 100 / canary 0`.
pub(super) async fn split_at_stable(
    client: &Arc<dyn Client>,
    ns: &str,
    names: Option<&plan::ReleaseNames>,
) -> Result<bool, ControllerError> {
    let Some(names) = names.filter(|names| !names.traffic_split.is_empty()) else {
        return Ok(true);
    };
    let Some(split) = get(client, &split_key(ns, &names.traffic_split)).await? else {
        return Ok(true);
    };
    Ok(
        !split_references_release(&split, &names.stable_service, &names.canary_service)
            || split_is_stable(&split, &names.stable_service, &names.canary_service),
    )
}

/// True when `split` already weights the stable Service at 100 and the
/// canary Service at nothing (zero or absent). Pure.
pub(super) fn split_is_stable(split: &Value, stable: &str, canary: &str) -> bool {
    fn weight(split: &Value, service: &str) -> Option<i64> {
        split
            .pointer("/spec/backends")
            .and_then(Value::as_array)
            .and_then(|backends| {
                backends
                    .iter()
                    .find(|b| b.get("service").and_then(Value::as_str) == Some(service))
            })
            .and_then(|b| b.get("weight"))
            .and_then(Value::as_i64)
    }
    weight(split, stable) == Some(100) && weight(split, canary).unwrap_or(0) == 0
}

/// Delete a canary child, never blindly:
///
/// * fresh GET; absent = idempotent [`Reclaimed::Gone`];
/// * [`is_canary_child`] (ownerReference + canary label) -- a foreign object
///   is [`Reclaimed::Foreign`] and is never deleted;
/// * `Client::delete_if_revision` against the revision the GET returned; a
///   Conflict re-reads and re-checks (bounded), a NotFound is idempotent.
pub(super) async fn delete_canary_child(
    client: &Arc<dyn Client>,
    key: &Key,
    pipeline: &str,
    uid: &str,
) -> Result<Reclaimed, ControllerError> {
    for _ in 0..WRITE_RETRIES {
        let Some(current) = get(client, key).await? else {
            return Ok(Reclaimed::Gone);
        };
        if !is_canary_child(&current, pipeline, uid) {
            tracing::warn!(
                child = %key.as_path(),
                "canary: child exists but is not owned by this pipeline; refusing to delete"
            );
            return Ok(Reclaimed::Foreign);
        }
        let Some(rv) = resource_version(&current) else {
            // Fail closed: a child without a resourceVersion cannot be
            // CAS-guarded; the next pass (after a resync) retries.
            return Err(ControllerError::Conflict(format!(
                "canary child {} has no resourceVersion; delete deferred",
                key.as_path()
            )));
        };
        match client.delete_if_revision(key, rv).await {
            Ok(()) => return Ok(Reclaimed::Deleted),
            Err(e) if e.is_not_found() => return Ok(Reclaimed::Gone),
            Err(e) if e.is_conflict() => continue, // changed: re-read + re-check
            Err(e) => return Err(e),
        }
    }
    Err(ControllerError::Conflict(format!(
        "canary child {} keeps changing; delete deferred",
        key.as_path()
    )))
}

/// The identity sweep of every wind-down (review P2 a / b): reset every
/// split wired to a discovered canary Service except the one `keep` names,
/// THEN delete every canary child of THIS pipeline in `ns` discovered by
/// its identity labels, except the ones `keep` already names (the caller's
/// exact recycle ran on them). Traffic before deletes (review follow-up
/// P3, the same rule as [`super::apply_rollback`]): a failed child delete
/// leaves the leftover pods on zero weight. Never adopts or touches a
/// foreign object; a split with no non-canary backend (nothing to return
/// the weight to) is reported and left alone.
pub(super) async fn recycle_discovered(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
    keep: Option<&plan::ReleaseNames>,
) -> Result<(), ControllerError> {
    let found = super::identity::discover(client, ns, pipeline, uid).await?;
    let covered = |recorded: &str, name: &str| !recorded.is_empty() && recorded == name;
    for wiring in &found.splits {
        if keep.is_some_and(|names| covered(&names.traffic_split, &wiring.split)) {
            continue; // already reset through the recorded names
        }
        if wiring.stable.is_empty() {
            tracing::warn!(
                split = %wiring.split,
                canary = %wiring.canary,
                "canary: TrafficSplit references only the canary Service; nothing to \
                 return the weight to, leaving it untouched"
            );
            continue;
        }
        patch_split(
            client,
            &split_key(ns, &wiring.split),
            plan::desired_backends(&wiring.stable, &wiring.canary, 0),
            &wiring.stable,
            &wiring.canary,
        )
        .await?;
    }
    for name in &found.deployments {
        if keep.is_some_and(|names| covered(&names.canary_deployment, name)) {
            continue; // the caller's exact recycle owns this child
        }
        delete_canary_child(
            client,
            &Key::new("apps", "deployments", ns, name),
            pipeline,
            uid,
        )
        .await?;
    }
    for name in &found.services {
        if keep.is_some_and(|names| covered(&names.canary_service, name)) {
            continue;
        }
        delete_canary_child(client, &Key::new("", "services", ns, name), pipeline, uid).await?;
    }
    Ok(())
}

/// Reset every split wired to an owned canary Service of THIS pipeline
/// (the legacy promotion marker that carries no names: the children it
/// retained are the only record of which split is owed a reset). Deletes
/// nothing.
pub(in crate::controllers::pipeline) async fn reset_discovered_splits(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
) -> Result<(), ControllerError> {
    let found = super::identity::discover(client, ns, pipeline, uid).await?;
    for wiring in &found.splits {
        if wiring.stable.is_empty() {
            continue;
        }
        patch_split(
            client,
            &split_key(ns, &wiring.split),
            plan::desired_backends(&wiring.stable, &wiring.canary, 0),
            &wiring.stable,
            &wiring.canary,
        )
        .await?;
    }
    Ok(())
}

/// Shared upsert: create when absent, otherwise merge-or-noop with CAS.
async fn upsert(
    client: &Arc<dyn Client>,
    key: &Key,
    desired: Value,
    merge: fn(&Value, &Value) -> Option<Value>,
    pipeline: &str,
    uid: &str,
) -> Result<Ensured, ControllerError> {
    let current = match get(client, key).await? {
        Some(current) => Some(current),
        None => match client.create(key, desired.clone()).await {
            Ok(_) => return Ok(Ensured::Ok),
            Err(e) if e.is_already_exists() => get(client, key).await?,
            Err(e) => return Err(e),
        },
    };
    let Some(current) = current else {
        return Ok(Ensured::Ok); // deleted under us: the next pass decides
    };
    if !plan::owned_by(&current, pipeline, uid) {
        return Ok(Ensured::Foreign);
    }
    let Some(next) = merge(&current, &desired) else {
        return Ok(Ensured::Ok); // already converged
    };
    client
        .update(key, next, resource_version(&current))
        .await
        .map(|_| Ensured::Ok)
        .map_err(|e| conflict(e, key))
}

/// Map a storage CAS race onto the controller's retry signal.
fn conflict(error: ControllerError, key: &Key) -> ControllerError {
    match error.is_conflict() {
        true => ControllerError::Conflict(format!("canary write raced on {}", key.as_path())),
        false => error,
    }
}
