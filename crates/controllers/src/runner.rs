//! Controller-manager wiring (T3.1a, T3.2): leader election (Q18) + one
//! informer per resource + workqueues + reconciler workers.
//!
//! T3.1b additions (decision **Q20**): a Namespace informer/queue drives the
//! namespace lifecycle controller (drain + terminal delete); owner DELETE
//! events (Deployment/ReplicaSet/Service/StatefulSet/DaemonSet) spawn the
//! garbage collector (`gc::handle_owner_deleted`), with a 2s periodic
//! backstop sweep that also re-enqueues terminating namespaces.
//!
//! Event fan-out: Deployment events enqueue the Deployment; RS events enqueue
//! the RS **and** its owner Deployment; StatefulSet events enqueue the
//! StatefulSet; DaemonSet events enqueue the DaemonSet; Node events (the
//! DaemonSet placement source of truth) enqueue EVERY cached DaemonSet --
//! the node -> DaemonSet fan-out, the same list-and-enqueue shape as pod ->
//! Service below; ControllerRevision events enqueue the owner StatefulSet
//! (the revision is created by the STS reconciler itself -- this closes the
//! loop when a revision is created by another writer); Pod events enqueue
//! the owner RS, the owner StatefulSet (ordered rollout gates), the owner
//! DaemonSet, and every Service in the same namespace whose selector
//! matches the pod (this is the convergence path for Services created after
//! Pods); Service events enqueue the Service. Workflow events (T7.3)
//! enqueue the Workflow and its owning CronWorkflow (child terminal
//! transitions promptly re-evaluate Forbid/Replace); CronWorkflow events
//! (T7.3 Scope C) enqueue the CronWorkflow. Reconcilers read through the
//! [`Client`] (storage consistency) while caches drive the fan-out.
//!
//! T4.3 Scope A (decision **Q34**): a second Nodes informer feeds a
//! single-worker `NodeCidr` queue. Enabled via `--cluster-cidr`
//! ([`ManagerConfig::cluster_cidr`]), it allocates `spec.podCIDR` /
//! `spec.podCIDRs` to Nodes that lack one (first free /24, CAS-written) --
//! the kube-controller-manager `--allocate-node-cidrs` loop. One worker
//! by design: the LIST -> first-free -> CAS decision is serial so a
//! subnet is never double-assigned to two Nodes.
//!
//! A5 split (T7.3, decision **Q35**): the informer fan-out table lives in
//! [`runner_wiring`] and the worker loop + per-kind dispatch in
//! [`runner_worker`]; this module keeps the leadership supervisor, the
//! manager config, the queue/kind tables and namespace bootstrap. Agents
//! (`init-pro.io/v1`, Workflow step children) ride the Workflow queue:
//! their events enqueue the owning Workflow, which re-aggregates phases on
//! the 5s resync.
//!
//! T4.3 Scope B / T5.6 (decision **Q41**): the embedded ServiceLB
//! (klipper-lb equivalent) announce controller. LoadBalancer-typed
//! Service events and Node events fan out into a single-worker
//! `service_lbs` queue whose reconciler writes
//! `status.loadBalancer.ingress` (explicit `spec.loadBalancerIP` or the
//! first node InternalIP). `--disable-servicelb`
//! ([`ManagerConfig::disable_servicelb`]) keeps the worker AND the
//! enqueues fully off.
//!
//! T8.3 / Q56: the M2 CI/CD pipeline plane. [`ManagerConfig::pipeline`]
//! (`Some` = on) adds `servicepipelines` + `builds` informers/queues and
//! one worker each; `None` (the `spawn` default) keeps the pre-T8.3
//! controller set untouched. The pipeline worker resyncs every 2s (its
//! promotion waits on a Deployment rollout); Build children get no resync
//! so a docker build is never double-started.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use storage::{Key, StorageBackend};
use tokio::task::JoinHandle;

use crate::client::{Client, StorageClient};
use crate::controllers::{node_cidr, pipeline, Caches};
use crate::leaderelection::{LeaderElector, LeaseConfig, NowFn};
use crate::stop::Stop;
use crate::workqueue::WorkQueue;

/// Wiring entry point; owns no long-lived mutable state itself.
pub struct ControllerManager;

/// Optional manager configuration (T4.3 Scope A). `cluster_cidr` enables
/// the node podCIDR allocator; `None` (the `spawn` default) keeps the
/// manager byte-identical to the pre-T4.3 controller set.
#[derive(Debug, Clone, Default)]
pub struct ManagerConfig {
    /// `--cluster-cidr`: when set, Nodes without `spec.podCIDR` are
    /// allocated the first free `/24` inside it (decision **Q34**).
    pub cluster_cidr: Option<String>,
    /// The anyhome NFS endpoint (`host:port`, **T-anyhome**, decision
    /// **Q36**): when set, Workflow step pods get the `/workspace` shared
    /// volume auto-mounted from it; `None` (the `spawn` default) leaves
    /// step pods byte-identical to the pre-Q36 builder output.
    pub workspace_nfs: Option<String>,
    /// `--disable-servicelb` (T4.3 Scope B / T5.6, decision **Q41**):
    /// when true the embedded ServiceLB announce controller stays fully
    /// off -- no worker is spawned and nothing is enqueued into its queue
    /// (an external LB manager owns `status.loadBalancer.ingress`).
    /// Default `false` (embedded ServiceLB on, k3s parity).
    pub disable_servicelb: bool,
    /// M2 CI/CD pipeline plane (TODO **T8.3**, decision **Q56**): `Some`
    /// turns the `ServicePipeline` + `Build` controllers on. `None` (the
    /// `spawn` default) spawns no pipeline worker and enqueues nothing, so
    /// an install that never configures a pipeline behaves exactly like
    /// the pre-T8.3 controller set.
    pub pipeline: Option<pipeline::PipelineConfig>,
}

pub(crate) struct Queues {
    pub(crate) cronworkflows: Arc<WorkQueue>,
    pub(crate) deployments: Arc<WorkQueue>,
    pub(crate) replicasets: Arc<WorkQueue>,
    pub(crate) statefulsets: Arc<WorkQueue>,
    pub(crate) daemonsets: Arc<WorkQueue>,
    pub(crate) services: Arc<WorkQueue>,
    pub(crate) namespaces: Arc<WorkQueue>,
    pub(crate) workflows: Arc<WorkQueue>,
    /// Node podCIDR allocator (T4.3 Scope A); single worker by design.
    pub(crate) node_cidrs: Arc<WorkQueue>,
    /// ServiceLB announce (T4.3 Scope B / T5.6, Q41); single worker.
    pub(crate) service_lbs: Arc<WorkQueue>,
    /// `ServicePipeline` reconciliation (T8.3, Q56); 2s resync.
    pub(crate) servicepipelines: Arc<WorkQueue>,
    /// `Build` children (T8.3, Q56): one docker build + push per key.
    pub(crate) builds: Arc<WorkQueue>,
    /// `Llm` recreate teardown-hold reconciliation (TODO 03-4).
    pub(crate) llms: Arc<WorkQueue>,
}

impl Queues {
    /// Every workqueue of the controller set, in a stable order.
    ///
    /// A5: the queues outlive every worker set (the supervisor aborts the
    /// set on leadership loss / shutdown and rebuilds it on the next
    /// acquisition), so the teardown must hand each queue's in-flight keys
    /// back -- see [`release_inflight`].
    pub(crate) fn each(&self) -> Vec<&WorkQueue> {
        vec![
            &self.cronworkflows,
            &self.deployments,
            &self.replicasets,
            &self.statefulsets,
            &self.daemonsets,
            &self.services,
            &self.namespaces,
            &self.workflows,
            &self.node_cidrs,
            &self.service_lbs,
            &self.servicepipelines,
            &self.builds,
            &self.llms,
        ]
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    CronWorkflow,
    Deployment,
    ReplicaSet,
    StatefulSet,
    DaemonSet,
    Service,
    /// ServiceLB announce (T4.3 Scope B / T5.6, Q41): shares the Services
    /// cache; keys are the same `ns/name` shape as [`Kind::Service`].
    ServiceLb,
    Namespace,
    Workflow,
    NodeCidr,
    /// `ServicePipeline` (T8.3, Q56): tag comparison + promotion.
    ServicePipeline,
    /// `Build` (T8.3, Q56): the docker/registry phase machine.
    Build,
    /// `Llm` (TODO 03-4): GPU recreate teardown-hold lifecycle.
    Llm,
}

impl ControllerManager {
    /// Spawn the full controller manager against a shared storage backend.
    /// Returns the joinable top-level tasks (leader-election loop +
    /// supervisor). The actual controller set is re-spawned/aborted by the
    /// supervisor on leadership transitions.
    pub fn spawn(store: Arc<dyn StorageBackend>, stop: Stop) -> Vec<JoinHandle<()>> {
        ControllerManager::spawn_with(store, stop, ManagerConfig::default())
    }

    /// [`ControllerManager::spawn`] with explicit configuration
    /// (T4.3 Scope A: `cluster_cidr` turns on the podCIDR allocator).
    pub fn spawn_with(
        store: Arc<dyn StorageBackend>,
        stop: Stop,
        cfg: ManagerConfig,
    ) -> Vec<JoinHandle<()>> {
        let cluster_cidr: Arc<Option<node_cidr::ClusterCidr>> =
            Arc::new(cfg.cluster_cidr.as_deref().and_then(node_cidr::parse_cidr));
        if let (Some(flag), None) = (cfg.cluster_cidr.as_deref(), cluster_cidr.as_ref()) {
            tracing::warn!(
                cluster_cidr = flag,
                "invalid --cluster-cidr; podCIDR allocation disabled"
            );
        }
        // T-anyhome (Q36): the Workflow controller's `/workspace` auto-mount
        // endpoint, threaded to the worker dispatch next to cluster_cidr.
        let workspace_nfs: Arc<Option<String>> = Arc::new(cfg.workspace_nfs.clone());
        // ServiceLB (T4.3 Scope B / T5.6, Q41): the embedded klipper-lb
        // announce controller is default-ON; --disable-servicelb keeps both
        // its worker and its enqueues fully off (Q41).
        let disable_servicelb = cfg.disable_servicelb;
        // M2 CI/CD pipeline plane (T8.3, Q56): `None` keeps it fully off.
        let pipeline: Arc<Option<pipeline::PipelineConfig>> = Arc::new(cfg.pipeline.clone());
        let client: Arc<dyn Client> = Arc::new(StorageClient::new(store));
        let now: NowFn = Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
        let cfg = LeaseConfig {
            namespace: "kube-system".into(),
            name: "init-pro-controller-manager".into(),
            identity: format!("init-pro-{}", crate::id::rand_suffix(5)),
            lease_duration: 30,
            retry_period: 500,
            now: now.clone(),
        };
        let (leader_handle, mut leader_rx) =
            LeaderElector::new(client.clone(), cfg).spawn(stop.clone());

        let caches = Arc::new(Caches::new());
        let queues = Arc::new(Queues {
            cronworkflows: Arc::new(WorkQueue::new()),
            deployments: Arc::new(WorkQueue::new()),
            replicasets: Arc::new(WorkQueue::new()),
            statefulsets: Arc::new(WorkQueue::new()),
            daemonsets: Arc::new(WorkQueue::new()),
            services: Arc::new(WorkQueue::new()),
            namespaces: Arc::new(WorkQueue::new()),
            workflows: Arc::new(WorkQueue::new()),
            node_cidrs: Arc::new(WorkQueue::new()),
            service_lbs: Arc::new(WorkQueue::new()),
            servicepipelines: Arc::new(WorkQueue::new()),
            builds: Arc::new(WorkQueue::new()),
            llms: Arc::new(WorkQueue::new()),
        });

        let supervisor = tokio::spawn(async move {
            loop {
                if !*leader_rx.borrow_and_update() {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        r = leader_rx.changed() => {
                            if r.is_err() {
                                return; // elector task gone
                            }
                        }
                    }
                    continue;
                }
                tracing::info!("acquired leadership; starting controller set");
                bootstrap_namespaces(&client).await;
                let set = crate::runner_wiring::spawn_set(
                    &client,
                    &caches,
                    &queues,
                    stop.clone(),
                    now.clone(),
                    cluster_cidr.clone(),
                    workspace_nfs.clone(),
                    disable_servicelb,
                    pipeline.clone(),
                );
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => {
                            abort_set(&set);
                            release_inflight(&queues);
                            return;
                        }
                        r = leader_rx.changed() => {
                            if r.is_err() {
                                abort_set(&set);
                                release_inflight(&queues);
                                return;
                            }
                            if !*leader_rx.borrow_and_update() {
                                tracing::info!("lost leadership; stopping controller set");
                                // A5: an aborted worker never calls `done`, so
                                // its key stays in `processing` forever (the
                                // queues outlive the set). Hand every
                                // in-flight key back before the rebuild.
                                abort_set(&set);
                                release_inflight(&queues);
                                break;
                            }
                        }
                    }
                }
            }
        });
        vec![leader_handle, supervisor]
    }
}

async fn bootstrap_namespaces(client: &Arc<dyn Client>) {
    for ns in ["default", "kube-system", "kube-public", "kube-node-lease"] {
        let key = Key::new("", "namespaces", "", ns);
        let obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": ns},
        });
        match client.create(&key, obj).await {
            Ok(_) => tracing::debug!(namespace = ns, "bootstrapped namespace"),
            Err(e) if e.is_already_exists() => {}
            Err(e) => tracing::warn!(namespace = ns, error = %e, "namespace bootstrap failed"),
        }
    }
}

fn abort_set(set: &[JoinHandle<()>]) {
    for h in set {
        h.abort();
    }
}

/// A5 (T3.1a): companion to [`abort_set`] -- requeue every in-flight key of
/// every queue. `WorkQueue::add` defers a key that is still in `processing`
/// without sending it, so an aborted worker's key would never be redelivered
/// until process restart.
fn release_inflight(queues: &Queues) {
    for q in queues.each() {
        q.reset_processing();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// A5: the teardown must reach EVERY queue of the set -- a queue missing
    /// from `each()` would strand its in-flight keys across a set rebuild.
    #[test]
    fn each_enumerates_every_queue_exactly_once() {
        let queues = Queues {
            cronworkflows: Arc::new(WorkQueue::new()),
            deployments: Arc::new(WorkQueue::new()),
            replicasets: Arc::new(WorkQueue::new()),
            statefulsets: Arc::new(WorkQueue::new()),
            daemonsets: Arc::new(WorkQueue::new()),
            services: Arc::new(WorkQueue::new()),
            namespaces: Arc::new(WorkQueue::new()),
            workflows: Arc::new(WorkQueue::new()),
            node_cidrs: Arc::new(WorkQueue::new()),
            service_lbs: Arc::new(WorkQueue::new()),
            servicepipelines: Arc::new(WorkQueue::new()),
            builds: Arc::new(WorkQueue::new()),
            llms: Arc::new(WorkQueue::new()),
        };
        let all = queues.each();
        assert_eq!(all.len(), 13, "one entry per workqueue of the set");
        // Identity, not equality: `WorkQueue` has no `PartialEq`, so the
        // queues are told apart by address.
        let addrs: HashSet<usize> = all
            .iter()
            .map(|q| *q as *const WorkQueue as usize)
            .collect();
        assert_eq!(addrs.len(), all.len(), "no queue may be listed twice");
        // Every enumerated queue really is one of the set's queues.
        assert!(all
            .iter()
            .any(|q| std::ptr::eq(*q, queues.node_cidrs.as_ref())));
        assert!(all.iter().any(|q| std::ptr::eq(*q, queues.builds.as_ref())));
        release_inflight(&queues); // no in-flight keys: a no-op
        assert!(queues.deployments.is_empty());
    }
}
