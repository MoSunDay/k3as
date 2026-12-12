//! Controlled NVIDIA/AMD GPU device preflight & runtime env injection (TODO **02-4**).
//!
//! Pure-functional helpers for `clone3` host-direct GPU containers and built-in
//! `Llm` (`orlm`) runners:
//! - Verifies required host `/dev/nvidia*` device nodes before launch (strict
//!   `GpuUnavailable` error on missing driver/devices — never falls back to
//!   `containerd`).
//! - Injects canonical `CUDA_VISIBLE_DEVICES`, `NVIDIA_VISIBLE_DEVICES`,
//!   `NVIDIA_DRIVER_CAPABILITIES=compute,utility`, and logical-index metadata.
//! - Computes the exact logical `0..N-1` <-> physical GPU index mapping needed
//!   by `orlm serve --gpus` under `CUDA_VISIBLE_DEVICES`.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use common::gpu::{GPU_RESOURCE_AMD, GPU_RESOURCE_NVIDIA};

/// Required host NVIDIA control device basenames under `/dev`.
pub const NVIDIA_REQUIRED_CONTROL_DEVS: [&str; 2] = ["nvidiactl", "nvidia-uvm"];
/// Optional host NVIDIA helper device basenames under `/dev`.
pub const NVIDIA_OPTIONAL_CONTROL_DEVS: [&str; 2] = ["nvidia-uvm-tools", "nvidia-modeset"];

pub const ENV_NVIDIA_VISIBLE_DEVICES: &str = "NVIDIA_VISIBLE_DEVICES";
pub const ENV_NVIDIA_DRIVER_CAPABILITIES: &str = "NVIDIA_DRIVER_CAPABILITIES";
pub const ENV_GPU_LOGICAL_INDICES: &str = "INIT_PRO_GPU_LOGICAL_INDICES";
pub const DEFAULT_NVIDIA_DRIVER_CAPABILITIES: &str = "compute,utility";

/// Verified host device plan and logical/physical index mapping for one slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvidiaDevicePlan {
    pub physical_indices: Vec<u64>,
    pub logical_indices: Vec<u64>,
    pub required_paths: Vec<PathBuf>,
    pub optional_paths: Vec<PathBuf>,
}

/// Logical CUDA device indices visible inside the container (`0..N-1`) once
/// `CUDA_VISIBLE_DEVICES` filters the physical set.
pub fn logical_indices_for(physical_indices: &[u64]) -> Vec<u64> {
    (0..physical_indices.len() as u64).collect()
}

/// Comma-joined logical indices for `orlm serve --gpus` inside a container
/// whose `CUDA_VISIBLE_DEVICES` is set to `physical_indices` (e.g. physical
/// `[2]` -> `"0"`, physical `[1, 2]` -> `"0,1"`).
pub fn logical_orlm_gpus_arg(physical_indices: &[u64]) -> String {
    crate::env::gpu_env_value(&logical_indices_for(physical_indices))
}

/// Explicit `(logical_idx, physical_idx)` pairs in container-visible order.
pub fn logical_to_physical_map(physical_indices: &[u64]) -> Vec<(u64, u64)> {
    physical_indices
        .iter()
        .enumerate()
        .map(|(logical, &physical)| (logical as u64, physical))
        .collect()
}

/// Verify all required host NVIDIA device nodes exist under `dev_root`
/// (`/dev/nvidiactl`, `/dev/nvidia-uvm`, `/dev/nvidia<idx>`), and record any
/// optional helper nodes (`/dev/nvidia-uvm-tools`, `/dev/nvidia-modeset`).
pub fn verify_nvidia_devices(
    dev_root: &Path,
    physical_indices: &[u64],
) -> Result<NvidiaDevicePlan, String> {
    if physical_indices.is_empty() {
        return Err("GpuUnavailable: no physical NVIDIA GPU indices assigned \
             (builtin GPU never falls back to containerd; Q60/Q61)"
            .to_string());
    }

    let mut required_paths =
        Vec::with_capacity(NVIDIA_REQUIRED_CONTROL_DEVS.len() + physical_indices.len());
    for ctrl in NVIDIA_REQUIRED_CONTROL_DEVS {
        required_paths.push(dev_root.join(ctrl));
    }
    for &idx in physical_indices {
        required_paths.push(dev_root.join(format!("nvidia{idx}")));
    }

    let missing: Vec<String> = required_paths
        .iter()
        .filter(|p| !p.exists())
        .map(|p| p.display().to_string())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "GpuUnavailable: missing required host NVIDIA device node(s): {} \
             (check NVIDIA driver/nvidia-uvm module; builtin GPU never falls \
             back to containerd; Q60/Q61)",
            missing.join(", ")
        ));
    }

    let optional_paths: Vec<PathBuf> = NVIDIA_OPTIONAL_CONTROL_DEVS
        .iter()
        .map(|name| dev_root.join(name))
        .filter(|p| p.exists())
        .collect();

    Ok(NvidiaDevicePlan {
        physical_indices: physical_indices.to_vec(),
        logical_indices: logical_indices_for(physical_indices),
        required_paths,
        optional_paths,
    })
}

/// Host `/dev` preflight for any supported GPU vendor resource.
pub fn verify_host_gpu_devices(resource: &str, physical_indices: &[u64]) -> Result<(), String> {
    verify_gpu_devices_under(Path::new("/dev"), resource, physical_indices)
}

/// Testable seam for [`verify_host_gpu_devices`].
pub fn verify_gpu_devices_under(
    dev_root: &Path,
    resource: &str,
    physical_indices: &[u64],
) -> Result<(), String> {
    match resource {
        GPU_RESOURCE_NVIDIA => verify_nvidia_devices(dev_root, physical_indices).map(|_| ()),
        GPU_RESOURCE_AMD => {
            let kfd = dev_root.join("kfd");
            let dri = dev_root.join("dri");
            if !kfd.exists() && !dri.exists() {
                return Err(format!(
                    "GpuUnavailable: missing AMD ROCm device nodes ({}, {}); \
                     builtin GPU never falls back to containerd",
                    kfd.display(),
                    dri.display()
                ));
            }
            Ok(())
        }
        other => Err(format!(
            "GpuUnavailable: unsupported GPU resource {other:?}"
        )),
    }
}

/// Inject full controlled GPU runtime environment variables (last-write-wins):
/// - `CUDA_VISIBLE_DEVICES=<physical>` (or `HIP_VISIBLE_DEVICES` for AMD)
/// - For NVIDIA: also `NVIDIA_VISIBLE_DEVICES=<physical>`,
///   `NVIDIA_DRIVER_CAPABILITIES=compute,utility`, and
///   `INIT_PRO_GPU_LOGICAL_INDICES=<0..N-1>`.
pub fn inject_gpu_runtime_env(
    envs: &mut Vec<(String, String)>,
    resource: &str,
    physical_indices: &[u64],
) -> bool {
    if !crate::env::upsert_gpu_env(envs, resource, physical_indices) {
        return false;
    }
    if resource == GPU_RESOURCE_NVIDIA {
        let phys = crate::env::gpu_env_value(physical_indices);
        let logical = logical_orlm_gpus_arg(physical_indices);
        upsert_env(envs, ENV_NVIDIA_VISIBLE_DEVICES, phys);
        upsert_env(
            envs,
            ENV_NVIDIA_DRIVER_CAPABILITIES,
            DEFAULT_NVIDIA_DRIVER_CAPABILITIES.to_string(),
        );
        upsert_env(envs, ENV_GPU_LOGICAL_INDICES, logical);
    }
    true
}

fn upsert_env(envs: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some((_, existing)) = envs.iter_mut().find(|(k, _)| k == key) {
        *existing = value;
    } else {
        envs.push((key.to_string(), value));
    }
}

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;
