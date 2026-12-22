//! Controller set (T3.1a/T3.1b): ReplicaSet / Deployment / Endpoints /
//! StatefulSet / DaemonSet / Namespace lifecycle / garbage collection /
//! Argo Workflows (T7.3 Scope B + Scope C CronWorkflows, Q30).
//!
//! Each controller is a pure-ish `reconcile(client, object)` function over
//! `serde_json::Value` (JSON-only wire, Q10); desired-state convergence
//! is driven externally by the runner's informers + workqueues (T3.2).
//! GC + namespace termination semantics: decision **Q20**.

pub mod conditions;
/// CronWorkflow controller: schedule-driven child Workflow firing (T7.3
/// Scope C, Q30); next-fire math lives in arust-workflow's `cron_expr`.
pub mod cronworkflow;
pub mod daemonset;
pub mod deployment;
pub mod endpoints;
pub mod gc;
/// T8.3/Q56 defect regression suite for the GC's per-owner-kind authority
/// (`gc::sweep` over a disabled / not-yet-LISTed pipeline plane).
#[cfg(test)]
mod gc_authority_tests;
/// Leaked-claim regressions (second-round review, P2): an Orphan apply whose
/// finisher was aborted must not protect its `DependentKey` forever -- term
/// reset and prune-scoped claim retirement, driven through a parked-update
/// `Client` double.
#[cfg(test)]
mod gc_claim_leak_tests;
/// Destructive-claim coordination for the GC (T3.1b, Q20): the pass token,
/// the per-dependent claim table and the ONE atomic delete decision
/// (`authorize_deletion`).
pub(crate) mod gc_claims;
/// Coordination primitives of the GC (atomic delete decision, claim table,
/// generation-scoped prunes): pure in-memory regressions for the
/// static-review issues 1-3 and 5.
#[cfg(test)]
mod gc_claims_tests;
/// Sweep <-> orphan-pass coordination regressions driven through `Client`
/// doubles with synchronous hooks (issues 1 and 4).
#[cfg(test)]
mod gc_coordination_tests;
pub mod gc_fence;
/// Orphan-intent registry with epoch-scoped pruning (T3.1b, Q20); the
/// shared coordination state both halves (`gc_claims`, `gc_orphan`) use.
pub(crate) mod gc_intents;
/// Retrying orphan pass + the leadership-owned GC task supervisor (T3.1b,
/// Q20): closes the orphan-vs-backstop race and keeps the sweep fail-closed
/// while a patch pass is pending; re-exports the registry, the task types
/// and the owner identity under the `gc_orphan::` path.
pub(crate) mod gc_orphan;
/// uid-strict owner identity for the orphan intents (`OwnerIdentity`,
/// `owner_ref_matches`, `identity_of`); `OwnerIdentity`/`identity_of` are
/// re-exported from `gc_orphan`.
pub(crate) mod gc_orphan_identity;
/// uid-strict matching / stale-intent pruning / registry state-machine
/// regressions for the GC orphan intents.
#[cfg(test)]
mod gc_orphan_intent_tests;
/// Shared fixtures (storage builders, owned ReplicaSets, one-shot conflict
/// client) for the GC orphan-intent regression modules.
#[cfg(test)]
mod gc_orphan_test_support;
/// Orphan-vs-backstop ordering / partial-conflict retry regressions for
/// the GC.
#[cfg(test)]
mod gc_orphan_tests;
/// Stale-LIST / compare-and-delete regressions for `gc::sweep`: the delete
/// is CAS-guarded by the listed revision (Conflict/NotFound benign, no RV
/// => fail closed, never a blind delete).
#[cfg(test)]
mod gc_sweep_tests;
/// Leadership-owned GC task registry (issue 5): the channel the sync event
/// handlers hand `GcTask`s to; `run_task_supervisor` owns the receiving end.
pub(crate) mod gc_tasks;
/// Leadership ownership of GC tasks (issue 5): the supervisor's `JoinSet`
/// is aborted with the controller set; a closed registry drops tasks.
#[cfg(test)]
mod gc_tasks_tests;
pub(crate) mod llm;
/// Pure StatefulSet ordinal/naming/revision math (T3.1b).
pub mod namespace;
/// Node podCIDR allocator (T4.3 Scope A, Q34): first-free /24 per Node,
/// CAS-written onto `spec.podCIDR`/`spec.podCIDRs`.
pub mod node_cidr;
pub mod ordinal;
/// M2 CI/CD pipeline controller (TODO **T8.3**, decision **Q56**):
/// `ServicePipeline` -> `Build` children -> registry push -> Deployment
/// image promotion.
pub mod pipeline;
pub mod replicaset;
pub mod rollout;
/// ServiceLB announce controller (T4.3 Scope B / T5.6, Q41): the embedded
/// klipper-lb equivalent -- `status.loadBalancer.ingress = [{ip}]` for
/// `type=LoadBalancer` Services (explicit IP or first node InternalIP).
pub mod service_lb;
pub mod statefulset;
/// Recreate runtime-teardown hold (INF4, TODO **T7.6**, decision **Q62**):
/// pure predicates + verdict math holding the new RS at 0 until old
/// host-direct/GPU pods' teardown is node-acknowledged; wired in
/// [`deployment`].
pub(crate) mod teardown_hold;
pub mod workflow;
pub mod workflow_bridge;

use std::sync::Arc;

use serde_json::Value;

use crate::informer::ObjectStore;
use crate::object::controller_of;

use self::gc_orphan::OrphanIntents;

/// Informer caches shared by the runner's event fan-out and dispatch.
#[derive(Clone)]
pub struct Caches {
    pub deployments: Arc<ObjectStore>,
    pub replicasets: Arc<ObjectStore>,
    pub statefulsets: Arc<ObjectStore>,
    pub daemonsets: Arc<ObjectStore>,
    pub pods: Arc<ObjectStore>,
    pub services: Arc<ObjectStore>,
    /// Cluster-scoped Nodes: the DaemonSet placement universe (T3.1b);
    /// the node informer keeps it fresh, the node -> DaemonSet fan-out
    /// reads it.
    pub nodes: Arc<ObjectStore>,
    /// Cluster-scoped Namespaces (T3.1b, Q20): the namespace lifecycle
    /// controller reconciles terminating namespaces through this cache.
    pub namespaces: Arc<ObjectStore>,
    /// `argoproj.io/workflows` (T7.3 Scope B, Q30): the Workflow
    /// controller compiles steps/DAG entrypoints into pods through this
    /// cache; pod events fan out to their owning Workflow.
    pub workflows: Arc<ObjectStore>,
    /// `argoproj.io/cronworkflows` (T7.3 Scope C, Q30): the CronWorkflow
    /// controller reads schedules through this cache; child Workflow
    /// events fan out to their owning CronWorkflow.
    pub cronworkflows: Arc<ObjectStore>,
    /// `init-pro.io/agents` (A5, Q35): Workflow step Agent children. Their
    /// events fan out to the owning Workflow; there is no Agent queue --
    /// the scheduler owns binding, and the Workflow's 5s resync drives
    /// phase aggregation. The GC sweeps the kind for orphaned children.
    pub agents: Arc<ObjectStore>,
    pub llms: Arc<ObjectStore>,
    /// `init-pro.io/servicepipelines` (T8.3, Q56): the CI/CD pipeline
    /// controller reads its own kind + owned Build children through these
    /// caches; Build events fan out to the owning pipeline.
    ///
    /// Starts **detached** (no reflector, unsynced): the plane is opt-in
    /// (`ManagerConfig::pipeline = Some`), so a default manager has no
    /// pipeline informer and this cache stays empty AND non-authoritative.
    /// `runner_wiring::spawn_set` mounts it when the plane is on. That is
    /// the fix for the T8.3 GC hole: an empty-but-synced cache used to read
    /// as "every ServicePipeline is gone" and the GC deleted the Builds and
    /// canary Deployment/Service children of live pipelines.
    pub servicepipelines: Arc<ObjectStore>,
    /// `init-pro.io/builds` (T8.3, Q56): the build worker drives one
    /// `docker build` + registry push per child. Detached with the plane for
    /// the same reason as `servicepipelines` -- no reflector, no authority.
    pub builds: Arc<ObjectStore>,
    /// Pending Orphan-propagation deletes (T3.1b, Q20): registered
    /// synchronously by the informer's DELETE handler, consulted by
    /// `gc::sweep`. Explicit shared state on the cache set -- never a
    /// process-global singleton. Process-local by design (crash boundary is
    /// documented in `gc_orphan`).
    pub(crate) orphan_intents: Arc<OrphanIntents>,
    pub(crate) gc_fence: Arc<gc_fence::GcSweepFence>,
}

impl Default for Caches {
    fn default() -> Self {
        Self::new()
    }
}

impl Caches {
    /// A2 readiness gate: true once every owner cache the GC consults **and
    /// that has a reflector behind it** has completed its first LIST. The
    /// GC backstop waits on this before starting its 2s cadence, so a cold
    /// start (or a leader election that just moved) does not hammer storage
    /// with passes that could only skip.
    ///
    /// Correctness does NOT rest on this gate: [`is_authoritative`](Self::is_authoritative)
    /// denies authority per owner kind inside `gc::sweep`, so a not-yet-LISTed
    /// plane only holds back its own dependents.
    ///
    /// Detached stores (a plane that is off, T8.3/Q56) are skipped here:
    /// they never LIST, so counting them would block the readiness gate --
    /// and with it every other owner kind's GC -- forever.
    pub fn is_synced(&self) -> bool {
        [
            &self.deployments,
            &self.replicasets,
            &self.services,
            &self.statefulsets,
            &self.daemonsets,
            &self.workflows,
            &self.cronworkflows,
            &self.servicepipelines,
        ]
        .iter()
        .filter(|store| store.is_mounted())
        .all(|store| store.has_synced())
    }

    /// Per-owner-kind authority: true only when a reflector for `kind` has
    /// completed its first LIST, i.e. when this cache's view of that owner
    /// universe can be trusted to answer "does this owner still exist?".
    ///
    /// False for every unmanaged kind (no cache to consult) and for a
    /// disabled plane (detached store, never synced). The GC reaps a
    /// dependent only on `true` -- an unsynced view means "unknown", never
    /// "absent" (A2, extended per kind by the T8.3/Q56 fix).
    pub fn is_authoritative(&self, kind: &str) -> bool {
        self.owner_store(kind)
            .is_some_and(|store| store.has_synced())
    }

    /// The cache serving one managed owner kind (GC cache lookups and the
    /// authority test share this single kind -> store mapping).
    pub(crate) fn owner_store(&self, kind: &str) -> Option<&Arc<ObjectStore>> {
        match kind {
            "Deployment" => Some(&self.deployments),
            "ReplicaSet" => Some(&self.replicasets),
            "Service" => Some(&self.services),
            "StatefulSet" => Some(&self.statefulsets),
            "DaemonSet" => Some(&self.daemonsets),
            "Workflow" => Some(&self.workflows),
            "CronWorkflow" => Some(&self.cronworkflows),
            "ServicePipeline" => Some(&self.servicepipelines),
            _ => None,
        }
    }

    pub fn new() -> Self {
        Self {
            deployments: Arc::new(ObjectStore::new()),
            replicasets: Arc::new(ObjectStore::new()),
            statefulsets: Arc::new(ObjectStore::new()),
            daemonsets: Arc::new(ObjectStore::new()),
            pods: Arc::new(ObjectStore::new()),
            services: Arc::new(ObjectStore::new()),
            nodes: Arc::new(ObjectStore::new()),
            namespaces: Arc::new(ObjectStore::new()),
            workflows: Arc::new(ObjectStore::new()),
            cronworkflows: Arc::new(ObjectStore::new()),
            agents: Arc::new(ObjectStore::new()),
            llms: Arc::new(ObjectStore::new()),
            servicepipelines: Arc::new(ObjectStore::detached()),
            builds: Arc::new(ObjectStore::detached()),
            orphan_intents: Arc::new(OrphanIntents::default()),
            gc_fence: Arc::new(gc_fence::GcSweepFence::default()),
        }
    }

    /// Test/hand-built helper: mark every reflector-backed owner cache as
    /// LISTed. Detached planes (`servicepipelines`, `builds` with the
    /// pipeline off) are skipped on purpose -- they must stay
    /// non-authoritative.
    #[cfg(test)]
    pub(crate) fn mark_all_synced(&self) {
        for store in [
            &self.deployments,
            &self.replicasets,
            &self.services,
            &self.statefulsets,
            &self.daemonsets,
            &self.workflows,
            &self.cronworkflows,
        ] {
            store.mark_synced();
        }
    }
}

/// True when `obj`'s controller ownerReference points at `(kind, name)`
/// (or matches `uid` when one is set). Empty uids never match by uid, so
/// objects written without uids (v1 storage has no uid assigner yet) fall
/// back to the precise kind+name test.
pub(crate) fn owned_by(obj: &Value, kind: &str, name: &str, uid: &str) -> bool {
    let Some(owner) = controller_of(obj) else {
        return false;
    };
    let owner_kind = owner.get("kind").and_then(Value::as_str);
    let owner_name = owner.get("name").and_then(Value::as_str);
    let owner_uid = owner.get("uid").and_then(Value::as_str).unwrap_or("");
    (!uid.is_empty() && owner_uid == uid) || (owner_kind == Some(kind) && owner_name == Some(name))
}

/// Objects with `metadata.deletionTimestamp` are terminating: controllers
/// stop counting them (upstream parity).
pub(crate) fn is_terminating(obj: &Value) -> bool {
    obj.get("metadata")
        .and_then(|m| m.get("deletionTimestamp"))
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// T8.3/Q56 defect regression (the authority model): a fresh cache set
    /// has no pipeline reflector, so the `ServicePipeline` owner view is
    /// NON-authoritative -- while the rest of the set still reports
    /// readiness, i.e. a disabled plane cannot block anyone else's GC.
    #[test]
    fn disabled_pipeline_plane_denies_only_its_own_authority() {
        let caches = Caches::new();
        caches.mark_all_synced();
        assert!(
            caches.is_synced(),
            "a detached (disabled) plane must not hold the readiness gate shut"
        );
        assert!(
            !caches.is_authoritative("ServicePipeline"),
            "no reflector => no authority over ServicePipeline owners"
        );
        for kind in ["Deployment", "ReplicaSet", "Service", "Workflow"] {
            assert!(caches.is_authoritative(kind), "{kind} is unaffected");
        }
        assert!(!caches.is_authoritative("Node"), "unmanaged owner kind");
    }

    /// Turning the plane on mounts the cache: readiness then honestly waits
    /// for its first LIST, and authority arrives only with that LIST.
    #[test]
    fn mounting_the_pipeline_plane_restores_the_gate_then_authority() {
        let caches = Caches::new();
        caches.mark_all_synced();
        caches.servicepipelines.mount();
        assert!(
            !caches.is_synced(),
            "a mounted plane must LIST before the set is sweepable"
        );
        assert!(!caches.is_authoritative("ServicePipeline"));
        caches.servicepipelines.mark_synced();
        assert!(caches.is_synced());
        assert!(caches.is_authoritative("ServicePipeline"));
    }

    /// Fail-closed by construction: a fresh cache set has NO authority at
    /// all. Every mounted store starts unsynced (`ObjectStore::new`), so a
    /// cache nobody LISTed into can never authorize a delete; authority is
    /// earned only by a reflector's first LIST.
    #[test]
    fn fresh_cache_set_has_no_authority() {
        let caches = Caches::new();
        assert!(
            !caches.is_synced(),
            "readiness must wait for the LISTs, not assume them"
        );
        for kind in [
            "Deployment",
            "ReplicaSet",
            "Service",
            "StatefulSet",
            "DaemonSet",
            "Workflow",
            "CronWorkflow",
        ] {
            assert!(
                !caches.is_authoritative(kind),
                "{kind} must be non-authoritative before its first LIST"
            );
        }
    }

    /// The kind -> store mapping is the single source for both the GC cache
    /// lookup and the authority test.
    #[test]
    fn owner_store_covers_every_managed_owner_kind() {
        let caches = Caches::new();
        for kind in [
            "Deployment",
            "ReplicaSet",
            "Service",
            "StatefulSet",
            "DaemonSet",
            "Workflow",
            "CronWorkflow",
            "ServicePipeline",
        ] {
            assert!(caches.owner_store(kind).is_some(), "{kind} needs a cache");
        }
        assert!(caches.owner_store("Build").is_none());
        assert!(caches.owner_store("").is_none());
    }

    fn with_owner(kind: &str, name: &str, uid: &str) -> Value {
        json!({"metadata": {"ownerReferences": [
            {"kind": kind, "name": name, "uid": uid, "controller": true},
        ]}})
    }

    #[test]
    fn owned_by_matches_uid_then_kind_name() {
        let pod = with_owner("ReplicaSet", "web-1", "u1");
        assert!(owned_by(&pod, "ReplicaSet", "web-1", "u1"));
        assert!(owned_by(&pod, "ReplicaSet", "web-1", "")); // fallback: kind+name
        assert!(!owned_by(&pod, "ReplicaSet", "web-2", ""));
        assert!(!owned_by(&pod, "Deployment", "web-1", ""));
        assert!(!owned_by(&pod, "ReplicaSet", "other", "u2"));
    }

    #[test]
    fn empty_uid_never_matches_other_owners_by_uid() {
        // A bare RS owner (uid "") must NOT be claimed by a deployment that
        // also has no uid.
        let rs_pod = with_owner("ReplicaSet", "bare", "");
        assert!(!owned_by(&rs_pod, "Deployment", "dep", ""));
    }

    #[test]
    fn terminating_detection() {
        assert!(!is_terminating(&json!({"metadata": {}})));
        assert!(is_terminating(
            &json!({"metadata": {"deletionTimestamp": "now"}})
        ));
    }
}
