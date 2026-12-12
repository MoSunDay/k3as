//! Rich per-GPU topology inventory and Node label derivation (TODO **02-1**).
//!
//! Pure-functional data structures and parsers for heterogeneous GPU nodes
//! (e.g. `node03` Tesla V100 32GB `sm_70`, `node04` RTX 2080 Ti 22GB `sm_75`,
//! `node02` RTX 4060 Ti 8GB `sm_89`). All formatting, label sanitization,
//! offline-drop clearing, and `fake:...` synthesis stay pure and deterministic
//! so CPU-only unit tests cover every edge case.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;

use common::gpu::{GPU_RESOURCE_AMD, GPU_RESOURCE_NVIDIA};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Managed Node label keys published from the measured GPU topology.
pub const GPU_LABEL_PRODUCT: &str = "gpu.init-pro.io/product";
pub const GPU_LABEL_ARCH: &str = "gpu.init-pro.io/arch";
pub const GPU_LABEL_VRAM_GIB: &str = "gpu.init-pro.io/vram-gib";
pub const GPU_LABEL_COUNT: &str = "gpu.init-pro.io/count";

/// Every Node label key owned by GPU topology publication; cleared when a
/// node loses GPU capability or all GPUs drop offline.
pub const MANAGED_GPU_LABELS: [&str; 4] = [
    GPU_LABEL_PRODUCT,
    GPU_LABEL_ARCH,
    GPU_LABEL_VRAM_GIB,
    GPU_LABEL_COUNT,
];

/// Max length of a Kubernetes label value (RFC 1123 / K8s validation).
const K8S_LABEL_MAX_LEN: usize = 63;

/// Plain-data description of one physical (or synthesized `fake:`) GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuDevice {
    pub index: u64,
    pub vendor: String,
    pub resource: String,
    pub uuid: String,
    pub product: String,
    pub vram_mib: u64,
    pub compute_cap: String,
    pub pci_bus_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numa_node: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_used_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature_c: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_pids: Vec<u32>,
}

/// Normalize NVIDIA compute capability (`"7.0"` -> `"sm_70"`, `"8.9"` -> `"sm_89"`).
/// Already-prefixed `"sm_70"` passes through lowercased; N/A or malformed yields `""`.
pub fn normalize_compute_cap(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("[n/a]")
        || trimmed.eq_ignore_ascii_case("n/a")
    {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("sm_") {
        return if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            lower
        } else {
            String::new()
        };
    }
    if let Some((maj, min)) = lower.split_once('.') {
        if !maj.is_empty()
            && !min.is_empty()
            && maj.chars().all(|c| c.is_ascii_digit())
            && min.chars().all(|c| c.is_ascii_digit())
        {
            return format!("sm_{maj}{min}");
        }
    }
    String::new()
}

/// Normalize PCI bus ID (`"00000000:03:00.0"` -> `"0000:03:00.0"`) so it
/// matches `/sys/bus/pci/devices/<bdf>`.
pub fn normalize_pci_bus_id(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "[n/a]" || lower == "n/a" {
        return String::new();
    }
    if let Some((domain, rest)) = lower.split_once(':') {
        if domain.len() == 8 && domain.starts_with("0000") {
            return format!("{}:{rest}", &domain[4..]);
        }
    }
    lower
}

/// Read `/sys/bus/pci/devices/<bdf>/numa_node`; returns `None` when absent,
/// unparseable, or `-1` (non-NUMA single-socket host).
pub fn read_pci_numa_node(pci_bus_id: &str) -> Option<i32> {
    read_pci_numa_node_under(Path::new("/sys/bus/pci/devices"), pci_bus_id)
}

/// Testable seam for [`read_pci_numa_node`].
pub fn read_pci_numa_node_under(pci_root: &Path, pci_bus_id: &str) -> Option<i32> {
    let bdf = normalize_pci_bus_id(pci_bus_id);
    if bdf.is_empty() || bdf.contains('/') || bdf.contains("..") {
        return None;
    }
    let body = std::fs::read_to_string(pci_root.join(&bdf).join("numa_node")).ok()?;
    let n: i32 = body.trim().parse().ok()?;
    (n >= 0).then_some(n)
}

/// Parse `nvidia-smi --query-gpu=index,uuid,name,memory.total,compute_cap,pci.bus_id --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_csv(
    stdout: &str,
    numa_lookup: impl Fn(&str) -> Option<i32>,
) -> Vec<GpuDevice> {
    let mut devices = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 6 {
            continue;
        }
        let Ok(index) = cols[0].parse::<u64>() else {
            continue;
        };
        let uuid = clean_field(cols[1]);
        let product = clean_field(cols[2]);
        let vram_mib = cols[3].parse::<u64>().unwrap_or(0);
        let compute_cap = normalize_compute_cap(cols[4]);
        let pci_bus_id = normalize_pci_bus_id(cols[5]);
        let numa_node = if pci_bus_id.is_empty() {
            None
        } else {
            numa_lookup(&pci_bus_id)
        };
        let tel = if cols.len() >= 9 {
            super::telemetry::parse_combined_telemetry_cols(cols[6], cols[7], cols[8])
        } else {
            None
        };
        devices.push(GpuDevice {
            index,
            vendor: "nvidia".to_string(),
            resource: GPU_RESOURCE_NVIDIA.to_string(),
            uuid,
            product,
            vram_mib,
            compute_cap,
            pci_bus_id,
            numa_node,
            vram_used_mib: tel.as_ref().map(|t| t.vram_used_mib),
            utilization_pct: tel.as_ref().map(|t| t.utilization_pct),
            temperature_c: tel.as_ref().map(|t| t.temperature_c),
            active_pids: Vec::new(),
        });
    }
    devices.sort_by_key(|d| d.index);
    devices
}

fn clean_field(raw: &str) -> String {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("[n/a]") || t.eq_ignore_ascii_case("n/a") {
        String::new()
    } else {
        t.to_string()
    }
}

/// Synthesize deterministic devices for `--gpu-inventory fake:<resource>:<count>`
/// or fallback vendor counts without CLI metadata.
pub fn synthesize_devices(resource: &str, count: u64, fake: bool) -> Vec<GpuDevice> {
    let vendor = vendor_for_resource(resource);
    (0..count)
        .map(|index| GpuDevice {
            index,
            vendor: vendor.to_string(),
            resource: resource.to_string(),
            uuid: if fake {
                format!("fake-{vendor}-{index}")
            } else {
                format!("{vendor}-{index}")
            },
            product: if fake {
                format!("fake-{vendor}")
            } else {
                vendor.to_string()
            },
            vram_mib: 0,
            compute_cap: String::new(),
            pci_bus_id: String::new(),
            numa_node: None,
            vram_used_mib: None,
            utilization_pct: None,
            temperature_c: None,
            active_pids: Vec::new(),
        })
        .collect()
}

/// Map a GPU extended resource name to its short vendor label.
pub fn vendor_for_resource(resource: &str) -> &'static str {
    match resource {
        GPU_RESOURCE_NVIDIA => "nvidia",
        GPU_RESOURCE_AMD => "amd",
        _ => "gpu",
    }
}

/// Aggregate whole-GPU counts per resource from a rich device slice (pure).
pub fn totals_from_devices(devices: &[GpuDevice]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for d in devices {
        *out.entry(d.resource.clone()).or_insert(0) += 1;
    }
    out
}

/// Round MiB to nearest whole GiB (e.g. `8188` -> `8`, `22528` -> `22`, `32768` -> `32`).
pub fn mib_to_gib_rounded(vram_mib: u64) -> u64 {
    if vram_mib == 0 {
        0
    } else {
        vram_mib.saturating_add(512) / 1024
    }
}

/// Sanitize a raw GPU product string into a valid Kubernetes label value:
/// `[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?`, max 63 chars.
pub fn sanitize_k8s_label_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(K8S_LABEL_MAX_LEN));
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let capped = if trimmed.len() > K8S_LABEL_MAX_LEN {
        &trimmed[..K8S_LABEL_MAX_LEN]
    } else {
        trimmed
    };
    capped
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string()
}

/// Pick the most frequent non-empty value (tie-break by earliest occurrence).
fn dominant_string(values: impl Iterator<Item = String>) -> String {
    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (order, val) in values.enumerate() {
        if val.is_empty() {
            continue;
        }
        counts
            .entry(val)
            .and_modify(|(c, _)| *c += 1)
            .or_insert((1, order));
    }
    counts
        .into_iter()
        .max_by(|(_, (c1, o1)), (_, (c2, o2))| c1.cmp(c2).then_with(|| o2.cmp(o1)))
        .map(|(v, _)| v)
        .unwrap_or_default()
}

/// Compute the managed `gpu.init-pro.io/*` labels for one Node (pure).
/// Returns an empty map when `!capable || devices.is_empty()` so stale
/// labels are stripped cleanly on capability loss or device drop-off.
pub fn desired_gpu_labels(devices: &[GpuDevice], capable: bool) -> BTreeMap<&'static str, String> {
    let mut labels = BTreeMap::new();
    if !capable || devices.is_empty() {
        return labels;
    }
    labels.insert(GPU_LABEL_COUNT, devices.len().to_string());

    let product = dominant_string(devices.iter().map(|d| sanitize_k8s_label_value(&d.product)));
    if !product.is_empty() {
        labels.insert(GPU_LABEL_PRODUCT, product);
    }

    let arch = dominant_string(
        devices
            .iter()
            .map(|d| sanitize_k8s_label_value(&d.compute_cap)),
    );
    if !arch.is_empty() {
        labels.insert(GPU_LABEL_ARCH, arch);
    }

    let min_vram_gib = devices
        .iter()
        .map(|d| mib_to_gib_rounded(d.vram_mib))
        .filter(|&g| g > 0)
        .min();
    if let Some(gib) = min_vram_gib {
        labels.insert(GPU_LABEL_VRAM_GIB, gib.to_string());
    }
    labels
}

/// Pure convergence decision for `Node.metadata.labels`: returns `None` when
/// every managed `gpu.init-pro.io/*` label already matches `desired` (zero
/// CAS churn), or `Some(updated_labels)` preserving all non-managed labels
/// while setting present keys and deleting stale keys.
pub fn reconciled_gpu_labels(
    node: &Value,
    desired: &BTreeMap<&'static str, String>,
) -> Option<Value> {
    let existing = node
        .get("metadata")
        .and_then(|m| m.get("labels"))
        .and_then(Value::as_object);

    let matches = MANAGED_GPU_LABELS.iter().all(|key| {
        let cur = existing.and_then(|m| m.get(*key)).and_then(Value::as_str);
        cur == desired.get(key).map(String::as_str)
    });
    if matches {
        return None;
    }

    let mut out = existing.cloned().unwrap_or_default();
    for key in MANAGED_GPU_LABELS {
        match desired.get(key) {
            Some(val) => {
                out.insert(key.to_string(), Value::String(val.clone()));
            }
            None => {
                out.remove(key);
            }
        }
    }
    Some(Value::Object(out))
}

#[cfg(test)]
#[path = "topology_tests.rs"]
mod tests;
