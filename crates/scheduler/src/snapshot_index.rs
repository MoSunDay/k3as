//! Precomputed `O(N + P)` scheduler snapshot indices and versioned
//! [`SnapshotCache`] (TODO 07-3).
//!
//! Eliminates:
//! - `O(N * P)` nested pod-to-node grouping on every `Snapshot::build*`,
//! - repeated `format!("/resources/requests/...")` + `parse_quantity` scans
//!   across every container of every placed pod on every filter & score call,
//! - `O(N * P)` full-cluster pod scans inside `anti_affinity_violated` and
//!   `anti_affinity_penalty_in_snap` via a `(label_key, label_val) -> pod_idx`
//!   inverted index over bound pods, and
//! - redundant cluster snapshot rebuilds in `runner.rs` when none of the 5
//!   `ObjectStore::version()` counters have changed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use controllers::informer::ObjectStore;
use serde_json::Value;

use crate::plugin::{is_terminal, NodeInfo, Snapshot};
use crate::resources::{
    fast_node_quantity_opt, fast_pod_request, log_logical_node, node_allocatable,
};

/// Precomputed per-node resource accounting for O(1) `ResourceFit`,
/// `LeastRequested`, and GPU filter/score evaluation.
#[derive(Debug, Clone)]
pub(crate) struct NodeStats {
    pub(crate) cpu_alloc: f64,
    pub(crate) mem_alloc: f64,
    pub(crate) cpu_req: f64,
    pub(crate) mem_req: f64,
    /// `(resource_name, total_capacity, effective_used)` for every GPU resource
    /// published or requested on this node.
    pub(crate) gpus: Vec<(&'static str, f64, f64)>,
}

impl NodeStats {
    pub(crate) fn compute(node: &Value, pods: &[Arc<Value>], llms: &[Arc<Value>]) -> Self {
        let cpu_alloc = node_allocatable(node, "cpu");
        let mem_alloc = node_allocatable(node, "memory");
        let mut cpu_req = 0.0f64;
        let mut mem_req = 0.0f64;
        let mut gpu_obj_used = [0.0f64; 4];

        let mut accum_requests = |req_map: &serde_json::Map<String, Value>| {
            if let Some(q) = req_map
                .get("cpu")
                .and_then(Value::as_str)
                .and_then(crate::resources::parse_quantity)
            {
                cpu_req += q;
            }
            if let Some(q) = req_map
                .get("memory")
                .and_then(Value::as_str)
                .and_then(crate::resources::parse_quantity)
            {
                mem_req += q;
            }
            if req_map.len() > 2
                || (!req_map.contains_key("cpu") && !req_map.contains_key("memory"))
            {
                for (gi, &res) in common::gpu::GPU_RESOURCES.iter().enumerate() {
                    if let Some(q) = req_map
                        .get(res)
                        .and_then(Value::as_str)
                        .and_then(crate::resources::parse_quantity)
                    {
                        if let Some(slot) = gpu_obj_used.get_mut(gi) {
                            *slot += q;
                        }
                    }
                }
            }
        };

        for p in pods {
            if let Some(spec) = p.get("spec") {
                let mut had_container_req = false;
                for field in ["containers", "initContainers"] {
                    if let Some(list) = spec.get(field).and_then(Value::as_array) {
                        for c in list {
                            if let Some(rm) = c
                                .get("resources")
                                .and_then(|r| r.get("requests"))
                                .and_then(Value::as_object)
                            {
                                had_container_req = true;
                                accum_requests(rm);
                            }
                        }
                    }
                }
                if !had_container_req {
                    if let Some(rm) = spec
                        .get("resources")
                        .and_then(|r| r.get("requests"))
                        .and_then(Value::as_object)
                    {
                        accum_requests(rm);
                    }
                }
            }
        }
        for l in llms {
            cpu_req += fast_pod_request(l, "cpu");
            mem_req += fast_pod_request(l, "memory");
            for (gi, &res) in common::gpu::GPU_RESOURCES.iter().enumerate() {
                if let Some(slot) = gpu_obj_used.get_mut(gi) {
                    *slot += crate::gpu_policy::workload_gpu_request(l, res);
                }
            }
        }

        let mut gpus = Vec::new();
        for (gi, &res) in common::gpu::GPU_RESOURCES.iter().enumerate() {
            let cap = fast_node_quantity_opt(node, "capacity", res);
            let alloc = fast_node_quantity_opt(node, "allocatable", res);
            let total = match (cap, alloc) {
                (Some(c), _) => c,
                (None, Some(a)) => a,
                (None, None) => 0.0,
            };
            let obj_used = gpu_obj_used.get(gi).copied().unwrap_or(0.0);
            if total > 0.0 || obj_used > 0.0 {
                let ledger_used = match (cap, alloc) {
                    (Some(c), Some(a)) => (c - a).max(0.0),
                    _ => 0.0,
                };
                gpus.push((res, total, obj_used.max(ledger_used)));
            }
        }
        let _ = log_logical_node;
        Self {
            cpu_alloc,
            mem_alloc,
            cpu_req,
            mem_req,
            gpus,
        }
    }

    pub(crate) fn gpu_cap_and_used(&self, resource: &str) -> (f64, f64) {
        for &(res, cap, used) in &self.gpus {
            if res == resource {
                return (cap, used);
            }
        }
        (0.0, 0.0)
    }
}

/// Secondary O(1) lookup indices attached to [`Snapshot`].
#[derive(Debug, Clone)]
pub(crate) struct SnapshotIndex {
    pub(crate) node_by_name: HashMap<String, usize>,
    pub(crate) node_by_ptr: HashMap<usize, usize>,
    pub(crate) node_stats: Vec<NodeStats>,
    /// Index into `Snapshot::nodes` for each pod in `Snapshot::pods` (`None` if pending/unknown).
    pub(crate) pod_node_idx: Vec<Option<usize>>,
    /// Bound pod indices keyed by `(label_key, label_value)` for O(1) anti-affinity lookup.
    pub(crate) label_kv_pods: HashMap<String, HashMap<String, Vec<usize>>>,
    /// All indices in `Snapshot::pods` that are bound to a known node.
    pub(crate) bound_pods: Vec<usize>,
}

impl SnapshotIndex {
    pub(crate) fn stats_for(&self, info: &NodeInfo) -> Option<&NodeStats> {
        let ptr = Arc::as_ptr(&info.node) as usize;
        if let Some(&idx) = self.node_by_ptr.get(&ptr) {
            return self.node_stats.get(idx);
        }
        let name = info
            .node
            .pointer("/metadata/name")
            .and_then(Value::as_str)?;
        let &idx = self.node_by_name.get(name)?;
        self.node_stats.get(idx)
    }
}

/// Assemble an indexed [`Snapshot`] in a single `O(N + P + L)` pass.
pub(crate) fn build_indexed_snapshot(
    pods: &[Arc<Value>],
    nodes: &[Arc<Value>],
    pvcs: &[Arc<Value>],
    agents: &[Arc<Value>],
    llms: &[Arc<Value>],
) -> Snapshot {
    let live: Vec<Arc<Value>> = pods.iter().filter(|p| !is_terminal(p)).cloned().collect();
    let live_agents: Vec<Arc<Value>> = agents.iter().filter(|a| !is_terminal(a)).cloned().collect();
    let live_llms: Vec<Arc<Value>> = llms.iter().filter(|l| !is_terminal(l)).cloned().collect();

    let n_count = nodes.len();
    let mut node_by_name: HashMap<String, usize> = HashMap::with_capacity(n_count);
    let mut node_by_ptr: HashMap<usize, usize> = HashMap::with_capacity(n_count);
    for (idx, n) in nodes.iter().enumerate() {
        node_by_ptr.insert(Arc::as_ptr(n) as usize, idx);
        if let Some(name) = n
            .get("metadata")
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
        {
            node_by_name.insert(name.to_string(), idx);
        }
    }

    let mut per_node_pods: Vec<Vec<Arc<Value>>> = (0..n_count).map(|_| Vec::new()).collect();
    let mut per_node_llms: Vec<Vec<Arc<Value>>> = (0..n_count).map(|_| Vec::new()).collect();
    let mut pod_node_idx: Vec<Option<usize>> = Vec::with_capacity(live.len());
    let mut bound_pods: Vec<usize> = Vec::with_capacity(live.len());
    let mut label_kv_pods: HashMap<String, HashMap<String, Vec<usize>>> = HashMap::new();

    for (p_idx, p) in live.iter().enumerate() {
        let bound_idx = p
            .get("spec")
            .and_then(|s| s.get("nodeName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|nn| node_by_name.get(nn).copied());
        pod_node_idx.push(bound_idx);
        if let Some(n_idx) = bound_idx {
            per_node_pods[n_idx].push(Arc::clone(p));
            bound_pods.push(p_idx);
            if let Some(labels) = p
                .get("metadata")
                .and_then(|m| m.get("labels"))
                .and_then(Value::as_object)
            {
                for (k, v) in labels {
                    if let Some(vs) = v.as_str() {
                        label_kv_pods
                            .entry(k.clone())
                            .or_default()
                            .entry(vs.to_string())
                            .or_default()
                            .push(p_idx);
                    }
                }
            }
        }
    }

    for l in &live_llms {
        if let Some(n_idx) = l
            .get("spec")
            .and_then(|s| s.get("nodeName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|nn| node_by_name.get(nn).copied())
        {
            per_node_llms[n_idx].push(Arc::clone(l));
        }
    }

    let mut node_infos = Vec::with_capacity(n_count);
    let mut node_stats = Vec::with_capacity(n_count);
    for ((n, npods), nllms) in nodes.iter().zip(per_node_pods).zip(per_node_llms) {
        node_stats.push(NodeStats::compute(n, &npods, &nllms));
        node_infos.push(NodeInfo {
            node: Arc::clone(n),
            pods: npods,
            llms: nllms,
        });
    }

    Snapshot {
        nodes: node_infos,
        pods: live,
        pvcs: pvcs.to_vec(),
        agents: live_agents,
        llms: live_llms,
        index: Some(Arc::new(SnapshotIndex {
            node_by_name,
            node_by_ptr,
            node_stats,
            pod_node_idx,
            label_kv_pods,
            bound_pods,
        })),
    }
}

type CacheStamp = (u64, u64, u64, u64, u64);

/// Version-fenced cluster [`Snapshot`] cache shared across scheduler workers.
/// Invalidated strictly when any of the 5 underlying [`ObjectStore`] mutation
/// counters advances.
#[derive(Default)]
pub(crate) struct SnapshotCache {
    inner: Mutex<Option<(CacheStamp, Arc<Snapshot>)>>,
}

impl SnapshotCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get_or_build(
        &self,
        pods: &ObjectStore,
        nodes: &ObjectStore,
        pvcs: &ObjectStore,
        agents: &ObjectStore,
        llms: &ObjectStore,
    ) -> Arc<Snapshot> {
        let stamp = (
            pods.version(),
            nodes.version(),
            pvcs.version(),
            agents.version(),
            llms.version(),
        );
        if let Ok(guard) = self.inner.lock() {
            if let Some((cached_stamp, snap)) = guard.as_ref() {
                if *cached_stamp == stamp {
                    return Arc::clone(snap);
                }
            }
        }
        let built = Arc::new(Snapshot::build_with_workloads(
            &pods.list(None),
            &nodes.list(None),
            &pvcs.list(None),
            &agents.list(None),
            &llms.list(None),
        ));
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some((stamp, Arc::clone(&built)));
        }
        built
    }
}
