//! Pure `init-pro.io/v1 Llm` node-side parsing, ORLM CLI compilation, status
//! projection, and orphan-PID sweeping (TODO **04-2**).
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use api::llm::{LlmSpec, LlmStatus, API_VERSION, KIND};
use serde_json::{json, Value};

use crate::llms_metrics::{extract_hotswap_desired, LlmHotSwapDesired};

const TEARDOWN_PENDING_ANNOTATION: &str = "init-pro.io/teardown-pending";

/// Parsed node-side view of one `init-pro.io/v1 Llm` object (plain data).
#[derive(Clone, Debug, PartialEq)]
pub struct LlmRecord {
    pub key: String,
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: Option<String>,
    pub spec: LlmSpec,
    pub status: LlmStatus,
    pub deleting: bool,
    pub teardown_hold_active: bool,
    pub spec_fingerprint: String,
    pub hotswap: LlmHotSwapDesired,
}

/// Extract an [`LlmRecord`] from a raw API JSON object (pure).
pub fn parse_llm_record(obj: &Value) -> Option<LlmRecord> {
    let name = obj.pointer("/metadata/name").and_then(Value::as_str)?;
    if name.is_empty() {
        return None;
    }
    let namespace = obj
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let uid = obj
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
        .to_string();
    let resource_version = obj
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let spec: LlmSpec = serde_json::from_value(obj.get("spec")?.clone()).ok()?;
    let status: LlmStatus = obj
        .get("status")
        .and_then(|s| serde_json::from_value(s.clone()).ok())
        .unwrap_or_default();
    let deleting = obj
        .pointer("/metadata/deletionTimestamp")
        .map(|v| !v.is_null())
        .unwrap_or(false);
    let teardown_hold_active = obj
        .pointer("/metadata/annotations")
        .and_then(Value::as_object)
        .and_then(|a| a.get(TEARDOWN_PENDING_ANNOTATION))
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let spec_fingerprint = runtime_spec_fingerprint(&spec);
    let hotswap = extract_hotswap_desired(obj, &spec);
    Some(LlmRecord {
        key: format!("{namespace}/{name}"),
        namespace,
        name: name.to_string(),
        uid,
        resource_version,
        spec,
        status,
        deleting,
        teardown_hold_active,
        spec_fingerprint,
        hotswap,
    })
}

/// Client-side node binding filter (G52: apiserver ignores field selectors).
pub fn is_bound_to_node(rec: &LlmRecord, node_name: &str) -> bool {
    rec.spec.node_name.as_deref() == Some(node_name)
}

/// Deterministic FNV-1a 64-bit hex fingerprint of process-shaping `LlmSpec` fields.
/// Strips hot-swappable active-model selectors (`models[*].default` and
/// `runtime.defaultModel`) so declarative Host-RAM<->GPU swaps never restart ORLM.
pub fn runtime_spec_fingerprint(spec: &LlmSpec) -> String {
    let mut models: Vec<_> = spec.models.clone();
    for m in &mut models {
        m.default = false;
    }
    let mut runtime = spec.runtime.clone();
    runtime.default_model = None;
    let payload = json!({
        "engine": spec.engine,
        "gpu": spec.gpu,
        "models": models,
        "runtime": runtime,
        "port": spec.serve.port,
    })
    .to_string();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in payload.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Pick the listen port for an `Llm`: explicit `spec.serve.port` or a stable
/// hash-derived port in `19000..19999`.
pub fn effective_serve_port(rec: &LlmRecord) -> u16 {
    if let Some(p) = rec.spec.serve.port.filter(|&p| p > 0) {
        return p;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in rec.key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    19_000 + (h % 1000) as u16
}

/// Effective GPU count requested by an `LlmSpec` (`deviceIndices` length when
/// `count == 0`, else `count.max(1)`).
pub fn requested_gpu_count(spec: &LlmSpec) -> u64 {
    if spec.gpu.count == 0 && !spec.gpu.device_indices.is_empty() {
        spec.gpu.device_indices.len() as u64
    } else {
        spec.gpu.count.max(1)
    }
}

/// Compile `orlm serve` CLI arguments from [`LlmSpec`] and the allocated
/// logical GPU count (inside the process `CUDA_VISIBLE_DEVICES` remaps
/// allocated physical GPUs to logical `0..allocated.len()`).
pub fn build_orlm_args(
    rec: &LlmRecord,
    allocated_physical_gpus: &[u64],
    bind_host: &str,
    port: u16,
) -> Vec<String> {
    let mut args = vec![
        "serve".to_string(),
        "--host".to_string(),
        bind_host.to_string(),
        "--port".to_string(),
        port.to_string(),
    ];
    let logical_gpus: Vec<String> = (0..allocated_physical_gpus.len())
        .map(|i| i.to_string())
        .collect();
    if logical_gpus.len() == 1 {
        args.push("--gpu".to_string());
        args.push(logical_gpus[0].clone());
    } else if logical_gpus.len() > 1 {
        args.push("--gpus".to_string());
        args.push(logical_gpus.join(","));
    }

    let mut default_alias: Option<&str> = None;
    for m in &rec.spec.models {
        if m.default && default_alias.is_none() {
            default_alias = Some(m.alias.as_str());
        }
        let mut spec_str = format!("{}={}", m.alias, m.path);
        let mut opts: Vec<String> = Vec::new();
        if let Some(part) = &m.gpu_partition {
            opts.push(format!("gpus={part}"));
        }
        if let Some(mtp) = m.mtp_draft {
            opts.push(format!("mtp={mtp}"));
        }
        if let Some(prec) = &m.precision {
            if prec == api::llm::PRECISION_FP8 {
                opts.push("fp8-dense".to_string());
            } else if prec == api::llm::PRECISION_BF16 {
                opts.push("bf16-dense".to_string());
            }
        }
        if !opts.is_empty() {
            spec_str.push('@');
            spec_str.push_str(&opts.join(";"));
        }
        args.push("-m".to_string());
        args.push(spec_str);
    }
    if let Some(def) = default_alias {
        args.push("--default-model".to_string());
        args.push(def.to_string());
    }

    let rt = &rec.spec.runtime;
    if let Some(b) = rt.max_batch {
        args.push("--max-batch".to_string());
        args.push(b.to_string());
    }
    if let Some(gb) = rt.host_ram_gb {
        args.push("--host-ram-gb".to_string());
        args.push(gb.to_string());
    }
    if let Some(ctx) = rt.max_contexts {
        args.push("--max-contexts".to_string());
        args.push(ctx.to_string());
    }
    if let Some(dir) = &rt.spill_dir {
        args.push("--spill-dir".to_string());
        args.push(dir.clone());
    }
    if rt.adaptive_mtp {
        args.push("--adaptive-mtp".to_string());
    }
    if rt.cuda_graph {
        args.push("--cuda-graph".to_string());
    }
    if rt.lazy_gpu {
        args.push("--lazy-gpu".to_string());
    }
    if rt.keep_in_ram {
        args.push("--keep-in-ram".to_string());
    }
    if rt.pin_model_weights {
        args.push("--pin-model-weights".to_string());
    }
    args
}

/// REST path for the `Llm` `/status` CAS subresource (TODO 03-2).
pub fn llm_status_path(namespace: &str, name: &str) -> String {
    format!("/apis/init-pro.io/v1/namespaces/{namespace}/llms/{name}/status")
}

/// Full-object body accepted by `PUT /apis/.../llms/{name}/status`.
pub fn build_status_put_body(rec: &LlmRecord, status: &LlmStatus) -> Value {
    json!({
        "apiVersion": API_VERSION,
        "kind": KIND,
        "metadata": {
            "name": rec.name,
            "namespace": rec.namespace,
            "uid": rec.uid,
        },
        "status": status,
    })
}

/// Directory storing per-Llm pidfiles for crash/restart orphan cleanup.
pub fn llm_pids_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("llms").join("pids")
}

/// Per-Llm pidfile path (`<data_dir>/llms/pids/<uid>.pid`).
pub fn llm_pid_file(data_dir: &Path, uid: &str) -> PathBuf {
    llm_pids_dir(data_dir).join(format!("{uid}.pid"))
}

/// Persist the spawned child PID (best-effort; parent dir created on demand).
pub fn write_pid_file(data_dir: &Path, uid: &str, pid: u32) {
    let path = llm_pid_file(data_dir, uid);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, format!("{pid}\n"));
}

/// Remove the per-Llm pidfile after the child has been reaped.
pub fn remove_pid_file(data_dir: &Path, uid: &str) {
    let _ = fs::remove_file(llm_pid_file(data_dir, uid));
}

/// Send SIGTERM to `pid` safely without `unsafe` (zero Cargo feature drift).
pub fn send_sigterm(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// On kubelet startup, terminate any orphan `orlm` processes whose UIDs are no
/// longer desired on this node (or stale from a crashed prior kubelet),
/// returning the PIDs signaled.
pub fn sweep_orphan_llm_pids(data_dir: &Path, live_uids: &BTreeSet<String>) -> Vec<u32> {
    let dir = llm_pids_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut signaled = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_suffix(".pid"))
        else {
            continue;
        };
        let _is_live = live_uids.contains(stem);
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if send_sigterm(pid) {
                    signaled.push(pid);
                }
            }
        }
        let _ = fs::remove_file(&path);
    }
    signaled
}
