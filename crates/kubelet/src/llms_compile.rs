//! Pure `LlmSpec -> Engine ContainerSpec` (CRI) compiler for `clone3`-managed
//! `orlm serve` launches (TODO **04-3**).
//!
//! Compiles:
//! - exact `orlm serve` CLI flags (single/multi-model, single/multi-GPU PP,
//!   logical `0..k-1` GPU indices, MTP/CUDA-Graph/Host-RAM/spill/residency);
//! - strict `:ro` model mounts + isolated writable `<spill_base>/<ns>/<name>`;
//! - cgroup v2 CPU/Memory limits with automatic Host-RAM OOM headroom;
//! - Q60 host-direct `init-pro.io/rootfs: /` sandbox & `log_rotate.rs`
//!   date-segmented CRI log paths (`<log_root>/<uid>/<YYYY-MM-DD>/orlm.<n>.log`).
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use api::llm::{PRECISION_BF16, PRECISION_FP8};
use runtime::cri_json::{
    container_labels, pod_labels, ContainerConfig, ContainerMetadata, ImageSpec, KeyValue,
    LinuxContainerConfig, LinuxResources, Mount, PodSandboxConfig, SandboxMetadata,
};

use crate::engine::{HOST_DIRECT_ROOT, ROOTFS_ANNOTATION};
use crate::gpu::device::inject_gpu_runtime_env;
use crate::llms_spec::LlmRecord;

/// Label separating `Llm` sandboxes/containers from Pod reconciler ownership.
/// True when CRI labels belong to a node-managed `Llm` workload.
pub fn is_llm_labels(labels: &BTreeMap<String, String>) -> bool {
    labels.get(LABEL_WORKLOAD_KIND).map(String::as_str) == Some(WORKLOAD_KIND_LLM)
}

pub const LABEL_WORKLOAD_KIND: &str = "init-pro.io/workload-kind";
pub const WORKLOAD_KIND_LLM: &str = "Llm";
/// Canonical container name inside an `Llm` sandbox (also used by `kubectl logs llm/<name>`).
pub const LLM_CONTAINER_NAME: &str = "orlm";
/// Extra RAM headroom above `spec.runtime.hostRamGb` so cgroup v2 never OOM-kills ORLM.
pub const HOST_RAM_HEADROOM_GIB: u64 = 8;
const GIB: u64 = 1024 * 1024 * 1024;

/// Compute the isolated writable spill directory `<spill_base>/<namespace>/<name>`.
/// If `spec.runtime.spill_dir` is set, uses it as `<spill_base>`; otherwise
/// defaults to `<data_dir>/llms/spill`.
pub fn isolated_spill_dir(rec: &LlmRecord, data_dir: &Path) -> PathBuf {
    let base = rec
        .spec
        .runtime
        .spill_dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("llms").join("spill"));
    base.join(&rec.namespace).join(&rec.name)
}

/// Derive the host directory to mount `:ro` for one model path (file weights
/// like `.gguf`/`.safetensors`/`.bin` mount their parent dir; directory models
/// mount themselves).
pub fn model_mount_dir(model_path: &str) -> PathBuf {
    let p = Path::new(model_path);
    let is_weight_file = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "gguf" | "safetensors" | "bin" | "pt" | "pth"
            )
        })
        .unwrap_or(false);
    if is_weight_file {
        p.parent().unwrap_or(p).to_path_buf()
    } else {
        p.to_path_buf()
    }
}

/// Compile pure `orlm serve` CLI arguments (everything after the binary path).
///
/// Physical GPU indices travel via `CUDA_VISIBLE_DEVICES`; `orlm` always sees
/// logical indices `0..allocated_physical_gpus.len()-1`.
pub fn compile_orlm_argv(
    rec: &LlmRecord,
    allocated_physical_gpus: &[u64],
    bind_host: &str,
    port: u16,
    spill_dir: Option<&Path>,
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
    let mut single_mtp: Option<u8> = None;
    for (idx, m) in rec.spec.models.iter().enumerate() {
        if m.default && default_alias.is_none() {
            default_alias = Some(m.alias.as_str());
        }
        if rec.spec.models.len() == 1 && idx == 0 {
            single_mtp = m.mtp_draft;
        }
        let mut spec_str = format!("{}={}", m.alias, m.path);
        let mut opts: Vec<String> = Vec::new();
        if let Some(part) = &m.gpu_partition {
            opts.push(format!("gpus={part}"));
        }
        if let Some(mtp) = m.mtp_draft {
            if mtp == 0 {
                opts.push("no-mtp".to_string());
            } else {
                opts.push(format!("mtp={mtp}"));
            }
        }
        if let Some(prec) = &m.precision {
            if prec == PRECISION_FP8 {
                opts.push("fp8-dense".to_string());
            } else if prec == PRECISION_BF16 {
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
    let effective_default = rec
        .spec
        .runtime
        .default_model
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(default_alias);
    if let Some(def) = effective_default {
        args.push("--default-model".to_string());
        args.push(def.to_string());
    }

    if let Some(mtp) = single_mtp {
        if mtp == 0 {
            args.push("--no-mtp".to_string());
        } else {
            args.push("--mtp-draft".to_string());
            args.push(mtp.to_string());
        }
    }

    let rt = &rec.spec.runtime;
    if let Some(gb) = rt.host_ram_gb {
        args.push("--host-ram-gb".to_string());
        args.push(gb.to_string());
    }
    if let Some(ctx) = rt.max_contexts {
        args.push("--max-contexts".to_string());
        args.push(ctx.to_string());
    }
    if let Some(b) = rt.max_batch {
        args.push("--max-batch".to_string());
        args.push(b.to_string());
    }
    let any_mtp_enabled = rec
        .spec
        .models
        .iter()
        .any(|m| m.mtp_draft.is_some_and(|n| n > 0));
    if rt.adaptive_mtp {
        args.push("--adaptive-mtp".to_string());
    } else if any_mtp_enabled {
        args.push("--fixed-mtp".to_string());
    }
    if rt.cuda_graph {
        args.push("--cuda-graph".to_string());
    } else {
        args.push("--no-cuda-graph".to_string());
    }
    if let Some(dir) = spill_dir {
        args.push("--spill-dir".to_string());
        args.push(dir.display().to_string());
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

/// Compile strict `:ro` model mounts + isolated writable spill mount (deduped).
pub fn compile_orlm_mounts(rec: &LlmRecord, spill_dir: &Path) -> Vec<Mount> {
    let mut ro_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for m in &rec.spec.models {
        let dir = model_mount_dir(&m.path);
        if dir != Path::new("/") {
            ro_dirs.insert(dir);
        }
    }
    let mut mounts: Vec<Mount> = ro_dirs
        .into_iter()
        .map(|dir| {
            let p = dir.display().to_string();
            Mount {
                container_path: p.clone(),
                host_path: p,
                readonly: true,
            }
        })
        .collect();
    let spill = spill_dir.display().to_string();
    mounts.push(Mount {
        container_path: spill.clone(),
        host_path: spill,
        readonly: false,
    });
    mounts
}

/// Compile cgroup v2 CPU/Memory limits from `spec.resources`, preserving a
/// Host-RAM safety margin `(host_ram_gb + HOST_RAM_HEADROOM_GIB) GiB` whenever
/// a memory limit is active so cgroup v2 never OOM-kills ORLM's KV/RAM pool.
pub fn compile_orlm_resources(rec: &LlmRecord) -> LinuxResources {
    let mut res = if let Some(spec_res) = &rec.spec.resources {
        if let Ok(val) = serde_json::to_value(spec_res) {
            let wrapped = serde_json::json!({ "resources": val });
            let parsed = crate::resources::parse_requirements(&wrapped);
            crate::resources::linux_resources(&parsed)
        } else {
            LinuxResources::default()
        }
    } else {
        LinuxResources::default()
    };
    if let Some(ram_gb) = rec.spec.runtime.host_ram_gb {
        if res.memory_limit_in_bytes > 0 {
            let min_bytes = (ram_gb as u64 + HOST_RAM_HEADROOM_GIB).saturating_mul(GIB) as i64;
            if res.memory_limit_in_bytes < min_bytes {
                res.memory_limit_in_bytes = min_bytes;
            }
        }
    }
    res
}

/// Compile the full Q60 host-direct `clone3` CRI `(PodSandboxConfig, ContainerConfig)`
/// pair plus the isolated writable spill directory path.
#[allow(clippy::too_many_arguments)]
pub fn compile_llm_cri_configs(
    rec: &LlmRecord,
    bin_path: &Path,
    allocated_physical_gpus: &[u64],
    bind_host: &str,
    port: u16,
    data_dir: &Path,
    log_root: &Path,
    date: &str,
    attempt: u32,
) -> (PodSandboxConfig, ContainerConfig, PathBuf) {
    let spill_dir = isolated_spill_dir(rec, data_dir);
    let pass_spill = rec.spec.runtime.spill_dir.is_some();
    let argv = compile_orlm_argv(
        rec,
        allocated_physical_gpus,
        bind_host,
        port,
        pass_spill.then_some(spill_dir.as_path()),
    );
    let mut gpu_env_pairs: Vec<(String, String)> = vec![
        (
            "PATH".to_string(),
            "/usr/local/cuda/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
                .to_string(),
        ),
        (
            "LD_LIBRARY_PATH".to_string(),
            "/usr/local/cuda/lib64:/usr/lib/x86_64-linux-gnu".to_string(),
        ),
        ("HOME".to_string(), "/root".to_string()),
    ];
    inject_gpu_runtime_env(
        &mut gpu_env_pairs,
        &rec.spec.gpu.resource,
        allocated_physical_gpus,
    );
    let envs: Vec<KeyValue> = gpu_env_pairs
        .into_iter()
        .map(|(key, value)| KeyValue { key, value })
        .collect();

    let mut sb_labels = pod_labels(&rec.name, &rec.namespace, &rec.uid);
    sb_labels.insert(
        LABEL_WORKLOAD_KIND.to_string(),
        WORKLOAD_KIND_LLM.to_string(),
    );

    let mut ct_labels = container_labels(&rec.name, &rec.namespace, &rec.uid, LLM_CONTAINER_NAME);
    ct_labels.insert(
        LABEL_WORKLOAD_KIND.to_string(),
        WORKLOAD_KIND_LLM.to_string(),
    );

    let annotations =
        BTreeMap::from([(ROOTFS_ANNOTATION.to_string(), HOST_DIRECT_ROOT.to_string())]);
    let log_directory = log_root.join(&rec.uid).join(date).display().to_string();

    let pcfg = PodSandboxConfig {
        metadata: SandboxMetadata {
            name: rec.name.clone(),
            namespace: rec.namespace.clone(),
            uid: rec.uid.clone(),
            attempt,
        },
        labels: sb_labels,
        annotations,
        hostname: rec.name.clone(),
        log_directory,
    };

    let ccfg = ContainerConfig {
        metadata: ContainerMetadata {
            name: LLM_CONTAINER_NAME.to_string(),
            attempt,
        },
        image: ImageSpec {
            image: "orlm:local".to_string(),
        },
        command: vec![bin_path.display().to_string()],
        args: argv,
        envs,
        labels: ct_labels,
        log_path: format!("{LLM_CONTAINER_NAME}.{attempt}.log"),
        mounts: compile_orlm_mounts(rec, &spill_dir),
        linux: LinuxContainerConfig {
            resources: compile_orlm_resources(rec),
        },
    };
    (pcfg, ccfg, spill_dir)
}

#[cfg(test)]
#[path = "llms_compile_tests.rs"]
mod tests;
