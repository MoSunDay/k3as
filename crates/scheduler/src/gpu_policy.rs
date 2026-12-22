//! Cluster-level GPU scheduling policies (TODO **02-3**):
//! - Unified `Pod` + `Llm` GPU request extraction & anti-oversubscription.
//! - Pure topology filter (`gpuCount`, `minVramMiB`, `computeArch`, `gpuProduct`)
//!   with actionable machine reasons (`Insufficient ...`, `GpuArchMismatch`,
//!   `GpuVramInsufficient`, `GpuProductMismatch`).
//! - Pure configurable scoring (`BinPack` to keep multi-GPU nodes unfragmented
//!   for PP workloads vs `VramHeadroom` to prefer largest VRAM margin).
#![forbid(unsafe_code)]

use serde_json::Value;

pub use crate::gpu_score::{GpuScoringStrategy, GpuTopologyScore};
use crate::plugin::{NodeInfo, Snapshot, Verdict};
use crate::resources;

/// Managed Node labels published by kubelet GPU discovery (TODO 02-1).
pub const GPU_LABEL_PRODUCT: &str = "gpu.init-pro.io/product";
pub const GPU_LABEL_ARCH: &str = "gpu.init-pro.io/arch";
pub const GPU_LABEL_VRAM_GIB: &str = "gpu.init-pro.io/vram-gib";
pub const GPU_LABEL_COUNT: &str = "gpu.init-pro.io/count";

/// Optional Pod annotations for heterogeneous GPU constraints.
pub const ANN_MIN_VRAM_MIB: &str = "gpu.init-pro.io/min-vram-mib";
pub const ANN_MIN_VRAM_GIB: &str = "gpu.init-pro.io/min-vram-gib";
pub const ANN_COMPUTE_ARCH: &str = "gpu.init-pro.io/arch";
pub const ANN_GPU_PRODUCT: &str = "gpu.init-pro.io/product";

/// Extracted GPU requirements of one `Pod` or `Llm` workload (plain data).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuRequirements {
    pub resource: String,
    pub count: u64,
    pub fractional_error: Option<String>,
    pub min_vram_mib: Option<u64>,
    pub compute_arch: Option<String>,
    pub gpu_product: Option<String>,
}

impl GpuRequirements {
    pub fn is_gpu_workload(&self) -> bool {
        self.count > 0
            || self.fractional_error.is_some()
            || self.min_vram_mib.is_some()
            || self.compute_arch.is_some()
            || self.gpu_product.is_some()
    }
}

/// Extracted per-node GPU capability profile (from `status.initProRuntime.gpus`
/// with fallback to `metadata.labels["gpu.init-pro.io/*"]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeGpuProfile {
    pub card_vram_mibs: Vec<u64>,
    pub archs: Vec<String>,
    pub products: Vec<String>,
}

impl NodeGpuProfile {
    pub fn max_vram_mib(&self) -> u64 {
        self.card_vram_mibs.iter().copied().max().unwrap_or(0)
    }

    pub fn min_nonzero_vram_mib(&self) -> u64 {
        self.card_vram_mibs
            .iter()
            .copied()
            .filter(|&m| m > 0)
            .min()
            .unwrap_or(0)
    }
}

/// Normalize compute architecture strings (`"7.0"` -> `"sm_70"`, `"SM_75"` -> `"sm_75"`).
pub fn normalize_arch(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    if let Some(rest) = t.strip_prefix("sm_") {
        return (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())).then_some(t);
    }
    if let Some((maj, min)) = t.split_once('.') {
        if !maj.is_empty()
            && !min.is_empty()
            && maj.chars().all(|c| c.is_ascii_digit())
            && min.chars().all(|c| c.is_ascii_digit())
        {
            return Some(format!("sm_{maj}{min}"));
        }
    }
    Some(t)
}

/// Canonical comparison key for GPU product matching (strips spaces/punctuation).
fn canonical_product(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whole-GPU count requested by ANY workload (`Pod` or `Llm`) for `resource`.
/// Used by `resources::node_requested` to deduct bound `Llm` capacity alongside `Pod`s.
pub fn workload_gpu_request(workload: &Value, resource: &str) -> f64 {
    let pod_q = resources::pod_request(workload, resource);
    if pod_q > 0.0 {
        return pod_q;
    }
    let llm_res = workload
        .pointer("/spec/gpu/resource")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(common::gpu::GPU_RESOURCE_NVIDIA);
    if llm_res == resource {
        if let Some(n) = workload
            .pointer("/spec/gpu/count")
            .or_else(|| workload.pointer("/spec/gpuCount"))
            .and_then(Value::as_u64)
        {
            return n as f64;
        }
        if let Some(devs) = workload
            .pointer("/spec/gpu/deviceIndices")
            .and_then(Value::as_array)
        {
            if !devs.is_empty() {
                return devs.len() as f64;
            }
        }
        if workload.get("kind").and_then(Value::as_str) == Some("Llm")
            && workload.pointer("/spec/gpu").is_none()
        {
            return 1.0;
        }
    }
    0.0
}

/// Fast zero-allocation pre-check: returns `false` when a workload clearly has
/// no GPU resource requests, no `spec.gpu`, is not an `Llm`, and carries no
/// `gpu.init-pro.io/*` annotations (the common case for CPU pods).
fn has_any_gpu_hint(workload: &Value) -> bool {
    if workload.get("kind").and_then(Value::as_str) == Some("Llm") {
        return true;
    }
    if let Some(spec) = workload.get("spec") {
        if spec.get("gpu").is_some() || spec.get("gpuCount").is_some() {
            return true;
        }
        for field in ["containers", "initContainers"] {
            if let Some(list) = spec.get(field).and_then(Value::as_array) {
                for c in list {
                    if let Some(rm) = c
                        .get("resources")
                        .and_then(|r| r.get("requests"))
                        .and_then(Value::as_object)
                    {
                        for res in common::gpu::GPU_RESOURCES {
                            if rm.contains_key(res) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        if let Some(rm) = spec
            .get("resources")
            .and_then(|r| r.get("requests"))
            .and_then(Value::as_object)
        {
            for res in common::gpu::GPU_RESOURCES {
                if rm.contains_key(res) {
                    return true;
                }
            }
        }
    }
    if let Some(anns) = workload
        .get("metadata")
        .and_then(|m| m.get("annotations"))
        .and_then(Value::as_object)
    {
        if anns.contains_key(ANN_MIN_VRAM_MIB)
            || anns.contains_key(ANN_MIN_VRAM_GIB)
            || anns.contains_key(ANN_COMPUTE_ARCH)
            || anns.contains_key(ANN_GPU_PRODUCT)
        {
            return true;
        }
    }
    false
}

/// Extract full GPU requirements from a `Pod` or `Llm` JSON object (pure).
pub fn extract_gpu_requirements(workload: &Value) -> GpuRequirements {
    if !has_any_gpu_hint(workload) {
        return GpuRequirements::default();
    }
    let mut req = GpuRequirements {
        resource: common::gpu::GPU_RESOURCE_NVIDIA.to_string(),
        ..Default::default()
    };

    for resource in common::gpu::GPU_RESOURCES {
        let want = workload_gpu_request(workload, resource);
        if want <= 0.0 {
            continue;
        }
        req.resource = resource.to_string();
        if want.fract() != 0.0 {
            req.fractional_error = Some(format!(
                "Insufficient {resource} (fractional GPU requests are not \
                 supported; whole devices only, Q61)"
            ));
            return req;
        }
        req.count = want as u64;
        break;
    }

    // Llm-native spec.gpu constraints.
    if let Some(res) = workload
        .pointer("/spec/gpu/resource")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        req.resource = res.to_string();
    }
    req.min_vram_mib = workload
        .pointer("/spec/gpu/minVramMiB")
        .and_then(Value::as_u64)
        .or_else(|| {
            workload
                .pointer("/spec/gpu/minVramGiB")
                .and_then(Value::as_u64)
                .map(|g| g.saturating_mul(1024))
        })
        .or_else(|| annotation_u64(workload, ANN_MIN_VRAM_MIB))
        .or_else(|| annotation_u64(workload, ANN_MIN_VRAM_GIB).map(|g| g.saturating_mul(1024)));

    req.compute_arch = workload
        .pointer("/spec/gpu/computeArch")
        .and_then(Value::as_str)
        .or_else(|| annotation_str(workload, ANN_COMPUTE_ARCH))
        .and_then(normalize_arch);

    req.gpu_product = workload
        .pointer("/spec/gpu/product")
        .and_then(Value::as_str)
        .or_else(|| annotation_str(workload, ANN_GPU_PRODUCT))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    req
}

fn annotation_str<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get("metadata")?.get("annotations")?.get(key)?.as_str()
}

fn annotation_u64(obj: &Value, key: &str) -> Option<u64> {
    annotation_str(obj, key)?.trim().parse::<u64>().ok()
}

fn label_str<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node.get("metadata")?.get("labels")?.get(key)?.as_str()
}

/// Extract per-node GPU topology profile from `status.initProRuntime.gpus[]`
/// or `metadata.labels["gpu.init-pro.io/*"]` fallback (pure).
pub fn node_gpu_profile(node: &Value) -> NodeGpuProfile {
    let mut profile = NodeGpuProfile::default();
    if let Some(gpus) = node
        .pointer("/status/initProRuntime/gpus")
        .and_then(Value::as_array)
    {
        for g in gpus {
            if let Some(mib) = g.get("vramMib").and_then(Value::as_u64) {
                profile.card_vram_mibs.push(mib);
            }
            if let Some(arch) = g
                .get("computeCap")
                .and_then(Value::as_str)
                .and_then(normalize_arch)
            {
                if !profile.archs.contains(&arch) {
                    profile.archs.push(arch);
                }
            }
            if let Some(prod) = g.get("product").and_then(Value::as_str) {
                let p = prod.trim();
                if !p.is_empty() && !profile.products.iter().any(|x| x == p) {
                    profile.products.push(p.to_string());
                }
            }
        }
    }
    if profile.archs.is_empty() {
        if let Some(arch) = label_str(node, GPU_LABEL_ARCH).and_then(normalize_arch) {
            profile.archs.push(arch);
        }
    }
    if profile.products.is_empty() {
        if let Some(prod) = label_str(node, GPU_LABEL_PRODUCT) {
            let p = prod.trim();
            if !p.is_empty() {
                profile.products.push(p.to_string());
            }
        }
    }
    if profile.card_vram_mibs.is_empty() {
        if let Some(gib) = label_str(node, GPU_LABEL_VRAM_GIB).and_then(|s| s.parse::<u64>().ok()) {
            let count = label_str(node, GPU_LABEL_COUNT)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            profile.card_vram_mibs = vec![gib.saturating_mul(1024); count];
        }
    }
    profile
}

/// Full GPU fit verdict (capacity across Pod+Llm + arch + VRAM + product).
/// Returns `None` when the workload fits (or requests no GPU); otherwise an
/// actionable kubectl-style rejection reason.
pub fn gpu_topology_fit_reason(workload: &Value, info: &NodeInfo) -> Option<String> {
    let req = extract_gpu_requirements(workload);
    if !req.is_gpu_workload() {
        return None;
    }
    if let Some(err) = req.fractional_error {
        return Some(err);
    }

    let need = req.count.max(1) as f64;
    let (alloc, used) = resources::node_gpu_capacity_and_used(info, &req.resource);
    if need > alloc - used + f64::EPSILON {
        let free = (alloc - used).max(0.0);
        return Some(format!(
            "Insufficient {} (requested {}, allocatable {} of {}; whole devices only, Q61)",
            req.resource, need, free, alloc
        ));
    }

    let profile = node_gpu_profile(&info.node);
    if let Some(want_arch) = &req.compute_arch {
        if !profile.archs.iter().any(|a| a == want_arch) {
            let have = if profile.archs.is_empty() {
                "none".to_string()
            } else {
                profile.archs.join(",")
            };
            return Some(format!(
                "GpuArchMismatch (requested {want_arch}, node has {have})"
            ));
        }
    }

    if let Some(want_mib) = req.min_vram_mib {
        let qualified_cards = profile
            .card_vram_mibs
            .iter()
            .filter(|&&m| m >= want_mib)
            .count() as u64;
        if qualified_cards < req.count.max(1) {
            let have = profile.max_vram_mib();
            return Some(format!(
                "GpuVramInsufficient (requested {want_mib}MiB x{}, node max card vram {have}MiB)",
                req.count.max(1)
            ));
        }
    }

    if let Some(want_prod) = &req.gpu_product {
        let want_key = canonical_product(want_prod);
        let matched = profile
            .products
            .iter()
            .any(|p| canonical_product(p).contains(&want_key));
        if !matched {
            let have = if profile.products.is_empty() {
                "none".to_string()
            } else {
                profile.products.join(",")
            };
            return Some(format!(
                "GpuProductMismatch (requested {want_prod}, node has {have})"
            ));
        }
    }
    None
}

/// Standalone pure GPU requirements filter plugin (reusable in custom pipelines).
pub struct GpuRequirementsFilter;

impl crate::plugin::Filter for GpuRequirementsFilter {
    fn name(&self) -> &'static str {
        "GpuRequirements"
    }
    fn filter(&self, pod: &Value, info: &NodeInfo, _snap: &Snapshot) -> Verdict {
        match gpu_topology_fit_reason(pod, info) {
            Some(reason) => Verdict::reject(self.name(), reason),
            None => Verdict::Pass,
        }
    }
}

#[cfg(test)]
#[path = "gpu_policy_tests.rs"]
mod tests;
