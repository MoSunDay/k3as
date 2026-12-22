//! Controller-set informer fan-out wiring (T3.1a/T3.1b + T7.3, decision
//! **Q35**): one informer per resource feeding workqueues + workers.
//!
//! Extracted verbatim from `runner` (A5 split; code motion only). The
//! contract every row of the informer table honors:
//!
//! * an event enqueues the object's own key (`ns/name`, cluster-scoped
//!   bare name) unless its handler implements a wider fan-out;
//! * child objects enqueue their controller OWNER (RS->Deployment,
//!   Pod->RS/StatefulSet/DaemonSet/Workflow, Workflow->CronWorkflow,
//!   ControllerRevision->StatefulSet, Agent->Workflow) so a child
//!   transition drives the parent reconciler;
//! * owner-DELETE events hand off to the garbage collector (Q20) in two
//!   ordered halves around the cache: the informer's PRE-apply hook
//!   ([`gc_pre_apply`]) registers the Orphan intent BEFORE the owner leaves
//!   the cache, the POST-apply handler ([`gc_handoff`] -> [`spawn_gc_on_delete`])
//!   activates it and cascades / spawns the patch pass; the 2s backstop
//!   sweep below covers both.
//!
//! Reconcilers read through the [`Client`] (storage consistency) while
//! caches drive the fan-out. T7.3/A5: Agent events (init-pro.io/v1
//! children of Workflows) enqueue only the owning Workflow -- the
//! scheduler owns Agent binding, so no Agent queue/worker exists.
//! T4.3 Scope B / T5.6 (Q41): LoadBalancer-typed Service events also
//! reach the `service_lbs` queue, and Node events re-enqueue every cached
//! LB Service (a late node InternalIP still gets announced); both enqueues
//! and the worker are skipped under `disable_servicelb`.
//! T8.3/Q56: `servicepipelines` events enqueue their own key, `builds`
//! events enqueue the child key AND its owning ServicePipeline; both
//! informers and workers exist only when the pipeline plane is on
//! (`ManagerConfig::pipeline = Some`). The plane also MOUNTS the
//! `servicepipelines` cache: while it is off the cache stays detached
//! (empty + unsynced), which is what tells `gc::sweep` that its
//! ServicePipeline owner view is non-authoritative and the pipeline's
//! Build/canary children must be left alone.

use std::sync::Arc;
use std::time::Duration;

use storage::{KeyPrefix, WatchEvent};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::client::Client;
use crate::controllers::gc_orphan::GcTask;
use crate::controllers::{gc, gc_fence, gc_orphan, node_cidr, pipeline, service_lb, Caches};
use crate::informer::{event_object, event_object_key, EventHandler, Informer, PreApplyHook};
use crate::leaderelection::NowFn;
use crate::object;
use crate::runner::{Kind, Queues};
use crate::runner_worker::{enqueue_owner, spawn_gc_on_delete, spawn_worker, WorkerConfig};
use crate::stop::Stop;

/// Owner-DELETE GC handoff (Q20). Two ordered halves around the cache:
///
/// 1. [`gc_pre_apply`] is the informer's PRE-apply hook: it runs
///    SYNCHRONOUSLY before `ObjectStore::apply_event` removes the owner, so
///    the orphan intent is registered (PENDING) while the owner is still
///    cached -- there is no instant at which "owner absent from the cache"
///    and "no intent" both hold. A backstop sweep that fires after the
///    removal already sees the intent and skips the dependents (`gc::sweep`
///    consults it before any authority test).
/// 2. [`gc_handoff`] is the POST-apply handler half: the owner is out of the
///    cache, so it spawns `gc::handle_owner_deleted`, which activates the
///    intent (APPLIED) and either runs the patch pass with bounded backoff
///    (the 2s GC tick pokes it again, `gc_orphan::poke_due`) or cascades.
fn gc_pre_apply(caches: &Arc<Caches>, ev: &WatchEvent) {
    if let WatchEvent::Delete {
        prev: Some(prev), ..
    } = ev
    {
        gc::register_orphan_delete(caches, &prev.value);
    }
}

/// One shared pre-apply hook for every owner informer (it depends on the
/// cache set only); the non-owner informers get `None`.
fn gc_pre_apply_hook(caches: &Arc<Caches>) -> PreApplyHook {
    let caches = caches.clone();
    Arc::new(move |ev: &WatchEvent| gc_pre_apply(&caches, ev))
}

fn gc_handoff(client: &Arc<dyn Client>, caches: &Arc<Caches>, ev: &WatchEvent) {
    spawn_gc_on_delete(client, caches, ev);
}

#[allow(clippy::too_many_arguments)] // 9 = over the lint's ceiling; all live config
pub(crate) fn spawn_set(
    client: &Arc<dyn Client>,
    caches: &Arc<Caches>,
    queues: &Arc<Queues>,
    stop: Stop,
    now: NowFn,
    cluster_cidr: Arc<Option<node_cidr::ClusterCidr>>,
    workspace_nfs: Arc<Option<String>>,
    disable_servicelb: bool,
    pipeline_cfg: Arc<Option<pipeline::PipelineConfig>>,
) -> Vec<JoinHandle<()>> {
    let mut handles = Vec::new();
    // GC task registry (static-review issue 5): ONE supervisor per
    // leadership term owns every cascade hand-off and orphan retry in a
    // `JoinSet`. Attaching drops the previous term's sender (its supervisor
    // is already aborted; were it not, the closed channel would end it) and
    // releases in-flight markers the aborted workers left behind. The
    // supervisor handle is a member of THIS set, so `abort_set` on
    // leadership loss tears every GC task down with the controllers.
    let (gc_tx, gc_rx) = mpsc::unbounded_channel::<GcTask>();
    caches.orphan_intents.attach_task_registry(gc_tx);
    handles.push(tokio::spawn(gc_orphan::run_task_supervisor(gc_rx)));
    // T8.3/Q56: the pipeline plane is fully off (no informers, no workers,
    // no enqueues) unless `ManagerConfig::pipeline` is Some.
    let pipeline_enabled = pipeline_cfg.is_some();
    let worker_cfg = WorkerConfig {
        cluster_cidr: cluster_cidr.clone(),
        workspace_nfs: workspace_nfs.clone(),
        pipeline: pipeline_cfg.clone(),
    };

    // Deployment events -> deployment queue (+ GC handoff on DELETE, Q20).
    let q = queues.deployments.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let dep_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q.add(k);
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // RS events -> RS queue + owner Deployment queue (+ GC handoff).
    let q_rs = queues.replicasets.clone();
    let q_dep = queues.deployments.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let rs_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        let Some(k) = event_object_key(ev) else {
            return;
        };
        q_rs.add(k.clone());
        enqueue_owner(&q_dep, ev, "Deployment");
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // Pod events -> owner RS queue, owner StatefulSet queue (ordered rollout
    // gates: each created/deleted pod unblocks the next ordinal), owner
    // DaemonSet queue (placement/status counts), owner Workflow queue
    // (T7.3 Scope B: step phase transitions drive the node status) + every
    // same-namespace Service whose selector matches the pod.
    let q_rs = queues.replicasets.clone();
    let q_sts = queues.statefulsets.clone();
    let q_ds = queues.daemonsets.clone();
    let q_wf = queues.workflows.clone();
    let q_svc = queues.services.clone();
    let pod_caches = caches.clone();
    let pod_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        let Some(obj) = event_object(ev) else { return };
        enqueue_owner(&q_rs, ev, "ReplicaSet");
        enqueue_owner(&q_sts, ev, "StatefulSet");
        enqueue_owner(&q_ds, ev, "DaemonSet");
        enqueue_owner(&q_wf, ev, "Workflow");
        let ns = object::namespace(&obj).unwrap_or("default");
        for svc in pod_caches.services.list(Some(ns)) {
            if let Some(sel) = svc.pointer("/spec/selector") {
                if object::selector_matches(&obj, sel) {
                    if let Some(name) = object::name(&svc) {
                        q_svc.add(format!("{ns}/{name}"));
                    }
                }
            }
        }
    });

    // Service events -> service queue (+ GC handoff: Services own nothing
    // in the sweep universe, but the hook keeps the owner set uniform).
    // ServiceLB (T4.3 Scope B / T5.6, Q41): LoadBalancer-typed Services
    // ALSO enqueue the service_lb queue so the announce controller runs;
    // everything else skips it (the queue stays quiet). When ServiceLB is
    // disabled (--disable-servicelb, Q41) nothing is enqueued at all.
    let q = queues.services.clone();
    let q_slb = queues.service_lbs.clone();
    let slb_enabled = !disable_servicelb;
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let svc_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q.add(k.clone());
            if slb_enabled && event_object(ev).is_some_and(|svc| service_lb::is_load_balancer(&svc))
            {
                q_slb.add(k);
            }
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // StatefulSet events (T3.1b) -> statefulset queue (+ GC handoff).
    let q = queues.statefulsets.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let sts_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q.add(k);
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // DaemonSet events (T3.1b) -> daemonset queue (deployment pattern, +
    // GC handoff).
    let q = queues.daemonsets.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let ds_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q.add(k);
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // Namespace events (T3.1b, Q20) -> namespace queue. Cluster-scoped: the
    // queue key is the bare object name (see the Kind::Namespace arm in
    // reconcile_key).
    let q = queues.namespaces.clone();
    let ns_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q.add(k);
        }
    });

    // Agent events (A5, Q35) -> owner Workflow queue + GC handoff
    // (deleting a Workflow cascades to its Agent children). The
    // pod_handler slice relevant to Workflows, minus the Service matching:
    // NO Agent queue/worker exists -- the scheduler owns Agent binding, and
    // the owning Workflow's 5s resync (WORKFLOW_RESYNC) re-aggregates
    // child phases.
    let q_wf = queues.workflows.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let agent_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        enqueue_owner(&q_wf, ev, "Workflow");
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // Llm events (TODO 03-4) -> llm recreate-hold queue + GC handoff.
    let q_llm = queues.llms.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let llm_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q_llm.add(k);
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // Workflow events (T7.3 Scope B, Q30) -> workflow queue (+ GC handoff:
    // deleting a Workflow cascades to its step pods). Child events also
    // re-enqueue the owning CronWorkflow (T7.3 Scope C): a terminal child
    // promptly releases a Forbid policy on the parent's next tick.
    let q_wf = queues.workflows.clone();
    let q_cwf = queues.cronworkflows.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let wf_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q_wf.add(k);
        }
        enqueue_owner(&q_cwf, ev, "CronWorkflow");
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // CronWorkflow events (T7.3 Scope C, Q30) -> cronworkflow queue (+
    // GC handoff: deleting a CronWorkflow cascades to its child
    // Workflows).
    let q = queues.cronworkflows.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let cwf_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q.add(k);
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // ServicePipeline events (T8.3, Q56) -> pipeline queue (+ GC handoff:
    // deleting a pipeline cascades to its Build children).
    let q_sp = queues.servicepipelines.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let sp_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q_sp.add(k);
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // Build events (T8.3, Q56) -> build queue + owner ServicePipeline queue
    // (a terminal child is what drives promotion / the failure report) +
    // GC handoff.
    let q_build = queues.builds.clone();
    let q_sp_owner = queues.servicepipelines.clone();
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let build_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q_build.add(k);
            enqueue_owner(&q_sp_owner, ev, "ServicePipeline");
        }
        gc_handoff(&gc_client, &gc_caches, ev);
    });

    // Node events (T3.1b) -> EVERY cached DaemonSet. Nodes are the
    // DaemonSet placement source of truth, so any node create/delete or
    // label change must re-evaluate each DaemonSet (node -> DS fan-out;
    // the same list-and-enqueue shape as pod -> matching Services).
    // ServiceLB (T4.3 Scope B / T5.6, Q41) rides the same fan-out: a late
    // Node (or a late InternalIP report) is often the FIRST time an
    // announce IP exists, so every cached LoadBalancer Service is
    // re-enqueued into the service_lb queue (skipped entirely when
    // ServiceLB is disabled, Q41).
    let q_ds = queues.daemonsets.clone();
    let q_slb = queues.service_lbs.clone();
    let q_llm_node = queues.llms.clone();
    let slb_enabled = !disable_servicelb;
    let ds_caches = caches.clone();
    let node_handler: EventHandler = Arc::new(move |_ev: &WatchEvent| {
        for ds in ds_caches.daemonsets.list(None) {
            if let Some(name) = object::name(&ds) {
                let ns = object::namespace(&ds).unwrap_or("default");
                q_ds.add(format!("{ns}/{name}"));
            }
        }
        if slb_enabled {
            for svc in ds_caches.services.list(None) {
                if service_lb::is_load_balancer(&svc) {
                    if let (Some(ns), Some(name)) = (object::namespace(&svc), object::name(&svc)) {
                        q_slb.add(format!("{ns}/{name}"));
                    }
                }
            }
        }
        // Wake any Llm currently waiting on a GPU recreate teardown hold.
        for llm in ds_caches.llms.list(None) {
            if llm
                .pointer("/metadata/annotations/init-pro.io~1teardown-pending")
                .is_some()
            {
                if let Some(name) = object::name(&llm) {
                    let ns = object::namespace(&llm).unwrap_or("default");
                    q_llm_node.add(format!("{ns}/{name}"));
                }
            }
        }
    });

    // Node events (T4.3 Scope A, Q34) -> podCIDR allocator queue. Bare
    // node name (cluster-scoped); a SECOND informer on the same Nodes
    // prefix drives this queue with its own handler, so DS fan-out and
    // CIDR allocation stay independent. Disabled when `cluster_cidr` is
    // None: the handler still enqueues (a WorkQueue add is ~free) and the
    // worker short-circuits, keeping the wiring unconditional.
    let q_nc = queues.node_cidrs.clone();
    let node_cidr_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        if let Some(k) = event_object_key(ev) {
            q_nc.add(k);
        }
    });

    // ControllerRevision events -> owner StatefulSet queue. No cache is
    // needed (the STS reconciler lists revisions through the client), but
    // `Informer::run` requires an ObjectStore: a dummy one, never read.
    let q_sts = queues.statefulsets.clone();
    let rev_handler: EventHandler = Arc::new(move |ev: &WatchEvent| {
        enqueue_owner(&q_sts, ev, "StatefulSet");
    });

    // The GC pre-apply hook (Q20) rides exactly the informers whose handler
    // hands off to the GC (`gc_handoff`): owner kinds register their Orphan
    // intent BEFORE the cache loses the owner. Every other informer gets
    // `None`.
    let gc_pre: Option<PreApplyHook> = Some(gc_pre_apply_hook(caches));
    let mut sets: Vec<(
        KeyPrefix,
        Arc<crate::informer::ObjectStore>,
        Option<PreApplyHook>,
        EventHandler,
    )> = vec![
        (
            KeyPrefix::new("apps", "deployments", None),
            caches.deployments.clone(),
            gc_pre.clone(),
            dep_handler,
        ),
        (
            KeyPrefix::new("apps", "replicasets", None),
            caches.replicasets.clone(),
            gc_pre.clone(),
            rs_handler,
        ),
        (
            KeyPrefix::new("apps", "statefulsets", None),
            caches.statefulsets.clone(),
            gc_pre.clone(),
            sts_handler,
        ),
        (
            KeyPrefix::new("apps", "daemonsets", None),
            caches.daemonsets.clone(),
            gc_pre.clone(),
            ds_handler,
        ),
        (
            KeyPrefix::new("", "nodes", None),
            caches.nodes.clone(),
            None,
            node_handler,
        ),
        (
            // Second Nodes informer (T4.3 Scope A): podCIDR allocator
            // events. Dummy store, never read -- `allocate` reads the
            // Node fresh through the client so its CAS base is the
            // current revision, not a cached one.
            KeyPrefix::new("", "nodes", None),
            Arc::new(crate::informer::ObjectStore::new()),
            None,
            node_cidr_handler,
        ),
        (
            KeyPrefix::new("apps", "controllerrevisions", None),
            // Dummy store (see the rev_handler note): filled, never read.
            Arc::new(crate::informer::ObjectStore::new()),
            None,
            rev_handler,
        ),
        (
            KeyPrefix::new("", "pods", None),
            caches.pods.clone(),
            None,
            pod_handler,
        ),
        (
            KeyPrefix::new("init-pro.io", "agents", None),
            caches.agents.clone(),
            gc_pre.clone(),
            agent_handler,
        ),
        (
            KeyPrefix::new("init-pro.io", "llms", None),
            caches.llms.clone(),
            gc_pre.clone(),
            llm_handler,
        ),
        (
            KeyPrefix::new("", "services", None),
            caches.services.clone(),
            gc_pre.clone(),
            svc_handler,
        ),
        (
            KeyPrefix::new("", "namespaces", None),
            caches.namespaces.clone(),
            None,
            ns_handler,
        ),
        (
            KeyPrefix::new("argoproj.io", "workflows", None),
            caches.workflows.clone(),
            gc_pre.clone(),
            wf_handler,
        ),
        (
            KeyPrefix::new("argoproj.io", "cronworkflows", None),
            caches.cronworkflows.clone(),
            gc_pre.clone(),
            cwf_handler,
        ),
    ];
    // T8.3/Q56: pipeline informers exist ONLY when the plane is on. With
    // `ManagerConfig::pipeline == None` neither cache is filled and no key
    // is ever enqueued, so the pre-T8.3 controller set is untouched.
    if pipeline_enabled {
        // T8.3/Q56: the plane is on, so its owner cache gets a reflector and
        // re-enters the GC readiness conjunction (it left it in `Caches::new`
        // as a detached store). Authority still has to be earned by the LIST.
        caches.servicepipelines.mount();
        caches.builds.mount();
        sets.push((
            KeyPrefix::new("init-pro.io", "servicepipelines", None),
            caches.servicepipelines.clone(),
            gc_pre.clone(),
            sp_handler,
        ));
        sets.push((
            KeyPrefix::new("init-pro.io", "builds", None),
            caches.builds.clone(),
            gc_pre.clone(),
            build_handler,
        ));
    }
    // A2 cold-start window: `ObjectStore::new()` starts UNSYNCED (fail
    // closed by construction), so an empty cache can never read as "every
    // owner is gone" between `Caches::new()` and the reflectors' first
    // LIST. The explicit `mark_unsynced` here is belt-and-braces for a
    // hand-built store that was marked synced before being handed to the
    // wiring; the informers raise the flag again once their LIST lands.
    for (_, store, _, _) in &sets {
        store.mark_unsynced();
    }
    for (prefix, store, pre_apply, handler) in sets {
        let informer = Informer::new(prefix);
        let client = client.clone();
        let stop = stop.clone();
        handles.push(tokio::spawn(async move {
            informer
                .run_with_pre_apply(client, store, pre_apply, handler, stop)
                .await;
        }));
    }

    for (queue, kind) in [
        (queues.cronworkflows.clone(), Kind::CronWorkflow),
        (queues.deployments.clone(), Kind::Deployment),
        (queues.replicasets.clone(), Kind::ReplicaSet),
        (queues.statefulsets.clone(), Kind::StatefulSet),
        (queues.daemonsets.clone(), Kind::DaemonSet),
        (queues.services.clone(), Kind::Service),
        (queues.namespaces.clone(), Kind::Namespace),
        (queues.workflows.clone(), Kind::Workflow),
        (queues.llms.clone(), Kind::Llm),
    ] {
        for _ in 0..2 {
            handles.push(spawn_worker(
                client,
                caches,
                &queue,
                kind,
                worker_cfg.clone(),
                &stop,
                now.clone(),
            ));
        }
    }

    // CI/CD pipeline (T8.3, Q56): one worker each -- a Build pass can block
    // for the whole docker budget, and pipeline passes are cheap; both
    // exist only when the plane is on.
    if pipeline_enabled {
        for (queue, kind) in [
            (queues.servicepipelines.clone(), Kind::ServicePipeline),
            (queues.builds.clone(), Kind::Build),
        ] {
            handles.push(spawn_worker(
                client,
                caches,
                &queue,
                kind,
                worker_cfg.clone(),
                &stop,
                now.clone(),
            ));
        }
    }

    // Node podCIDR allocator (T4.3 Scope A, Q34): ONE worker on purpose.
    // Serial processing is the concurrency-correctness mechanism: LIST ->
    // pick first free -> CAS across two workers could double-assign the
    // same free /24 to two Nodes (the CAS only guards per-object writes,
    // not the inter-node allocation decision).
    {
        let queue = queues.node_cidrs.clone();
        handles.push(spawn_worker(
            client,
            caches,
            &queue,
            Kind::NodeCidr,
            worker_cfg.clone(),
            &stop,
            now.clone(),
        ));
    }

    // ServiceLB announce (T4.3 Scope B / T5.6, Q41): ONE worker, spawned
    // ONLY when enabled -- with --disable-servicelb neither the worker nor
    // any enqueue exists (the queue would never drain otherwise), so an
    // external LB manager owns status.loadBalancer.ingress exclusively.
    if !disable_servicelb {
        let queue = queues.service_lbs.clone();
        handles.push(spawn_worker(
            client,
            caches,
            &queue,
            Kind::ServiceLb,
            worker_cfg.clone(),
            &stop,
            now.clone(),
        ));
    }

    // GC backstop (T3.1b, Q20): owner-DELETE hooks drive the common path;
    // this 2s interval sweeps anything they missed (dangling ownerRefs
    // written outside the manager, missed events) and re-enqueues
    // terminating namespaces so the drain always progresses.
    let gc_client = client.clone();
    let gc_caches = caches.clone();
    let gc_ns_queue = queues.namespaces.clone();
    let gc_stop = stop.clone();
    handles.push(tokio::spawn(async move {
        // A2: don't start the 2s cadence before every owner cache that has
        // a reflector finished its first LIST. A cold-started manager (fresh
        // process, or a leader election that just moved) would otherwise read
        // an empty cache as "all owners gone" and mass-delete live
        // dependents. `is_synced` skips DETACHED stores (a plane that is off,
        // e.g. `--disable-pipeline`), so a disabled plane can never hold
        // this gate -- and with it every other owner kind's GC -- closed;
        // its dependents are protected per kind inside `gc::sweep`.
        let wait_start = std::time::Instant::now();
        while !gc_caches.is_synced() {
            tokio::select! {
                _ = gc_stop.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        tracing::debug!(
            waited_ms = wait_start.elapsed().as_millis() as u64,
            "gc: caches synced"
        );
        gc_caches.gc_fence.invalidate();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = gc_stop.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(e) = gc_fence::sweep_if_changed(&gc_client, &gc_caches).await {
                        tracing::warn!(error = %e, "gc backstop sweep failed");
                    }
                    // Orphan-vs-backstop ordering (Q20): a patch pass that
                    // ran out of its in-task attempts stays registered (the
                    // sweep above kept its dependents); re-arm it here so a
                    // transient storage failure cannot park an orphan
                    // forever.
                    gc_orphan::poke_due(&gc_client, &gc_caches);
                    for ns in gc_caches.namespaces.list(None) {
                        if ns.pointer("/metadata/deletionTimestamp").is_some() {
                            if let Some(name) = object::name(&ns) {
                                gc_ns_queue.add(name.to_string());
                            }
                        }
                    }
                }
            }
        }
    }));
    handles
}
