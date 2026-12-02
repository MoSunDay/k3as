//! Release identity recovery for the canary wind-down paths (TODO **T8.5**,
//! decision **Q58**; final controller review P2 a / b).
//!
//! A release owns `<canaryDeployment>` / `<canaryService>` plus the weights
//! it published on `<trafficSplit>`. Those names live in `spec.release`,
//! but the spec is the OPERATOR's and may move on while the release is
//! still out there -- deleted (a rollback then has no names at all) or
//! renamed (a wind-down reading the live spec would recycle children that
//! were never created and leave the real ones, and their split weights,
//! behind forever).
//!
//! The identity is therefore resolved in a fixed order ([`resolve_from`]):
//!
//! 1. the names PINNED on the in-flight rollout (`status.rollout`, written
//!    by `super::roll` BEFORE the first child exists) -- the release's own
//!    record, independent of the spec;
//! 2. the names a `status.pending` marker carries (a promotion / rollback
//!    whose effects are still owed);
//! 3. the spec (`spec.release`, while it still parses) -- except when
//!    discovery names exactly ONE other pair: the spec was renamed after
//!    the promote dropped the pin, so the pair actually out there is the
//!    release and the spec's names belong to the NEXT one;
//! 4. the OWNED children themselves ([`discover`]: canary identity labels +
//!    controller ownerReference of THIS pipeline) when exactly one
//!    Deployment / Service pair is out there, plus the `TrafficSplit`
//!    wired to that canary Service.
//!
//! Discovery is also the catch-all of every wind-down
//! ([`super::apply::recycle_discovered`]): whatever names the operator
//! edited mid-roll, an owned canary child is this pipeline's release
//! garbage and a split referencing it still owes a reset. Everything stays
//! identity-checked (fresh GET + uid / ownership / resourceVersion before a
//! delete). When nothing can be attributed -- a legacy status without names
//! and no owned child -- nothing is deleted by name: the boundary is
//! explicit (the split keeps its weights, the logs say why), never a blind
//! delete.
//!
//! Pure functions + storage reads, no classes (project convention).

use std::sync::Arc;

use serde_json::Value;
use storage::KeyPrefix;

use crate::client::Client;
use crate::error::ControllerError;

use super::super::{commit, status::status_of};
use super::{apply, plan, plan::ReleaseNames};

/// `TrafficSplit` list coordinates (T8.2/Q57).
const SPLIT_GROUP: &str = "init-pro.io";
const SPLIT_RESOURCE: &str = "trafficsplits";

/// Everything of THIS pipeline's canary release still out in `ns`,
/// discovered by identity (never through the spec's names).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Discovered {
    /// Owned canary Deployments (sorted).
    pub(super) deployments: Vec<String>,
    /// Owned canary Services (sorted).
    pub(super) services: Vec<String>,
    /// Every split in `ns` whose backends reference a discovered canary
    /// Service, with the stable Service its traffic must return to.
    pub(super) splits: Vec<SplitWiring>,
}

/// One split still wired to a discovered canary Service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SplitWiring {
    /// `TrafficSplit` name.
    pub(super) split: String,
    /// The canary Service the split references.
    pub(super) canary: String,
    /// Where the weight goes back to: the heaviest backend that is not a
    /// canary (first on ties); empty when the split references nothing else
    /// (such a split is reported, never rewritten).
    pub(super) stable: String,
}

/// List the owned canary children of THIS pipeline in `ns` and the splits
/// wired to them. Three LISTs, no write.
pub(super) async fn discover(
    client: &Arc<dyn Client>,
    ns: &str,
    pipeline: &str,
    uid: &str,
) -> Result<Discovered, ControllerError> {
    let mut found = Discovered {
        deployments: owned_children(
            client,
            &KeyPrefix::new("apps", "deployments", Some(ns.to_string())),
            pipeline,
            uid,
        )
        .await?,
        services: owned_children(
            client,
            &KeyPrefix::new("", "services", Some(ns.to_string())),
            pipeline,
            uid,
        )
        .await?,
        splits: Vec::new(),
    };
    if !found.services.is_empty() {
        let listed = client
            .list(&KeyPrefix::new(
                SPLIT_GROUP,
                SPLIT_RESOURCE,
                Some(ns.to_string()),
            ))
            .await?;
        found.splits = listed
            .iter()
            .filter_map(|split| wiring(split, &found.services))
            .collect();
    }
    Ok(found)
}

/// Names of the listed objects that are THIS pipeline's canary children.
async fn owned_children(
    client: &Arc<dyn Client>,
    prefix: &KeyPrefix,
    pipeline: &str,
    uid: &str,
) -> Result<Vec<String>, ControllerError> {
    let mut names: Vec<String> = client
        .list(prefix)
        .await?
        .iter()
        .filter(|child| apply::is_canary_child(child, pipeline, uid))
        .filter_map(|child| {
            child
                .pointer("/metadata/name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Pure: how `split` is wired to the canary Services (`None` when it
/// references none of them).
pub(super) fn wiring(split: &Value, canaries: &[String]) -> Option<SplitWiring> {
    let service = |backend: &Value| {
        backend
            .get("service")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let is_canary = |backend: &Value| canaries.contains(&service(backend));
    let backends = split.pointer("/spec/backends").and_then(Value::as_array)?;
    let canary = backends.iter().find(|b| is_canary(b)).map(service)?;
    let mut stable = (String::new(), 0i64);
    for backend in backends {
        if is_canary(backend) {
            continue;
        }
        let weight = backend.get("weight").and_then(Value::as_i64).unwrap_or(0);
        if stable.0.is_empty() || weight > stable.1 {
            stable = (service(backend), weight);
        }
    }
    Some(SplitWiring {
        split: split
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        canary,
        stable: stable.0,
    })
}

impl Discovered {
    /// Nothing of a release is left in `ns` (by identity).
    pub(super) fn is_empty(&self) -> bool {
        self.deployments.is_empty() && self.services.is_empty() && self.splits.is_empty()
    }

    /// More than one Deployment or one Service is out there (the leftover
    /// of a rename mid-roll): no single identity can be named.
    pub(super) fn is_ambiguous(&self) -> bool {
        self.deployments.len() > 1 || self.services.len() > 1
    }

    /// The one identity when exactly one pair (and at most one split) is
    /// out there.
    pub(super) fn single(&self) -> Option<ReleaseNames> {
        if self.deployments.len() != 1 || self.services.len() != 1 || self.splits.len() > 1 {
            return None;
        }
        let split = self.splits.first();
        Some(ReleaseNames {
            stable_service: split.map(|s| s.stable.clone()).unwrap_or_default(),
            canary_service: self.services[0].clone(),
            canary_deployment: self.deployments[0].clone(),
            traffic_split: split.map(|s| s.split.clone()).unwrap_or_default(),
        })
    }

    /// The names of the leftover, for the failure / log messages.
    pub(super) fn describe(&self) -> String {
        format!(
            "canary Deployments {:?}, canary Services {:?}, TrafficSplits {:?}",
            self.deployments,
            self.services,
            self.splits.iter().map(|s| &s.split).collect::<Vec<_>>()
        )
    }
}

/// The names pinned on the in-flight rollout (`status.rollout`), when it
/// carries them. Pure.
pub(super) fn pinned(sp: &Value) -> Option<ReleaseNames> {
    status_of(sp)
        .get("rollout")
        .and_then(ReleaseNames::read_from)
}

/// Resolve the identity of a release being wound DOWN (abort / rollback /
/// supersede): pinned rollout, then the pending marker, then the spec --
/// unless discovery names exactly ONE other pair (the spec was renamed
/// after the promote dropped the pin, or under the old code): the children
/// actually out there are the release, the spec's names are the NEXT one
/// and must not be adopted -- then the single owned pair. `None` = nothing
/// can be named: the identity sweep of `apply_rollback` is then the whole
/// recycle. Pure.
pub(super) fn resolve_from(sp: &Value, discovered: &Discovered) -> Option<ReleaseNames> {
    if let Some(pinned) = pinned(sp) {
        return Some(pinned);
    }
    if let Some(names) = commit::pending(sp).and_then(ReleaseNames::read_from) {
        return Some(names);
    }
    let found = discovered.single();
    match plan::parse_release(sp)
        .and_then(|release| plan::validate_names(sp, &release).ok())
        .map(|plan| ReleaseNames::of(&plan))
    {
        Some(spec) => match found {
            Some(found) if found != spec => Some(found), // renamed: keep what exists
            _ => Some(spec),
        },
        None => found,
    }
}

/// Resolve the identity a `roll` pass must use (review P2 b): a release in
/// flight keeps the names it was STARTED with -- the pinned rollout -- so a
/// `spec.release` rename mid-roll never redirects the children or the
/// split. A legacy in-flight rollout without pinned names adopts the ONE
/// owned pair still out there; two pairs (a rename under the old code)
/// cannot be attributed and the pass must fail closed (`Err` carries the
/// message). A fresh release takes the spec's names. Pure.
pub(super) fn roll_identity(
    sp: &Value,
    spec: &ReleaseNames,
    discovered: &Discovered,
) -> Result<ReleaseNames, String> {
    if let Some(pinned) = pinned(sp) {
        return Ok(pinned);
    }
    if super::release_in_flight(sp) && !discovered.is_empty() {
        return discovered.single().ok_or_else(|| {
            let why = match discovered.is_ambiguous() {
                true => "more than one owned canary child is out there",
                false => "more than one TrafficSplit is wired to the canary",
            };
            format!(
                "spec.release names moved mid-roll and {why} ({}); the release cannot be \
                 attributed -- abort it (spec.release.abort) to recycle by identity",
                discovered.describe()
            )
        });
    }
    Ok(spec.clone())
}

#[cfg(test)]
mod tests;
