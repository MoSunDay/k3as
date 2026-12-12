//! Low-noise real-time GPU telemetry parsing & debouncing (TODO **02-5**).
//!
//! Pure functions that parse `nvidia-smi` memory/utilization/temperature and
//! active compute-app PIDs, attach them onto [`GpuDevice`] entries, and
//! debounce small steady-state jitter so `Node.status.initProRuntime.gpus[]`
//! never triggers hot RDB writes on 1°C / 1% / minor VRAM noise.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use super::topology::GpuDevice;

/// Debounce thresholds (changes strictly below ALL thresholds and with the
/// same `active_pids` keep the previously published telemetry verbatim).
pub const VRAM_DELTA_MIB: u64 = 128;
pub const UTIL_DELTA_PCT: u8 = 5;
pub const TEMP_DELTA_C: u32 = 3;

/// Instantaneous telemetry snapshot for one GPU (plain data).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelemetrySample {
    pub vram_used_mib: u64,
    pub utilization_pct: u8,
    pub temperature_c: u32,
    pub active_pids: Vec<u32>,
}

/// Parse `nvidia-smi --query-gpu=uuid,memory.used,utilization.gpu,temperature.gpu --format=csv,noheader,nounits`
/// (or columns 1,6,7,8 of the combined 9-column topology+telemetry query).
pub fn parse_combined_telemetry_cols(
    vram_used_raw: &str,
    util_raw: &str,
    temp_raw: &str,
) -> Option<TelemetrySample> {
    let vram_used_mib = parse_metric_u64(vram_used_raw)?;
    let utilization_pct = parse_metric_u64(util_raw).unwrap_or(0).min(100) as u8;
    let temperature_c = parse_metric_u64(temp_raw).unwrap_or(0) as u32;
    Some(TelemetrySample {
        vram_used_mib,
        utilization_pct,
        temperature_c,
        active_pids: Vec::new(),
    })
}

fn parse_metric_u64(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("[n/a]") || t.eq_ignore_ascii_case("n/a") {
        return None;
    }
    t.parse::<u64>().ok()
}

/// Parse `nvidia-smi --query-compute-apps=gpu_uuid,pid,used_memory --format=csv,noheader,nounits`
/// into `gpu_uuid -> sorted unique active PIDs`.
pub fn parse_compute_apps_csv(stdout: &str) -> BTreeMap<String, Vec<u32>> {
    let mut out: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split(',').map(str::trim);
        let Some(uuid) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(pid) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let list = out.entry(uuid.to_string()).or_default();
        if !list.contains(&pid) {
            list.push(pid);
        }
    }
    for pids in out.values_mut() {
        pids.sort_unstable();
    }
    out
}

/// Attach active compute-app PIDs onto matching `GpuDevice`s by UUID (pure).
pub fn attach_active_pids(devices: &mut [GpuDevice], apps: &BTreeMap<String, Vec<u32>>) {
    for dev in devices {
        if let Some(pids) = apps.get(&dev.uuid) {
            dev.active_pids = pids.clone();
        } else {
            dev.active_pids.clear();
        }
    }
}

/// Debounce freshly sampled telemetry on `fresh` against `previous` (pure):
/// if a GPU's identity/topology matches and every live metric moved strictly
/// less than its threshold (`VRAM_DELTA_MIB`, `UTIL_DELTA_PCT`, `TEMP_DELTA_C`)
/// with identical `active_pids`, retain the previous published telemetry so
/// `node_status::semantically_equal` skips the Node PUT (zero RDB churn).
pub fn debounce_devices(previous: &[GpuDevice], fresh: &mut [GpuDevice]) {
    for dev in fresh.iter_mut() {
        let Some(prev) = previous
            .iter()
            .find(|p| p.index == dev.index && p.uuid == dev.uuid && p.resource == dev.resource)
        else {
            continue;
        };
        if telemetry_within_deadband(prev, dev) {
            dev.vram_used_mib = prev.vram_used_mib;
            dev.utilization_pct = prev.utilization_pct;
            dev.temperature_c = prev.temperature_c;
            dev.active_pids = prev.active_pids.clone();
        }
    }
}

fn telemetry_within_deadband(prev: &GpuDevice, cur: &GpuDevice) -> bool {
    if prev.active_pids != cur.active_pids {
        return false;
    }
    let vram_ok = match (prev.vram_used_mib, cur.vram_used_mib) {
        (Some(a), Some(b)) => {
            // Exact zero <-> non-zero transitions always surface immediately.
            if (a == 0) != (b == 0) {
                false
            } else {
                a.abs_diff(b) < VRAM_DELTA_MIB
            }
        }
        (None, None) => true,
        _ => false,
    };
    let util_ok = match (prev.utilization_pct, cur.utilization_pct) {
        (Some(a), Some(b)) => a.abs_diff(b) < UTIL_DELTA_PCT,
        (None, None) => true,
        _ => false,
    };
    let temp_ok = match (prev.temperature_c, cur.temperature_c) {
        (Some(a), Some(b)) => a.abs_diff(b) < TEMP_DELTA_C,
        (None, None) => true,
        _ => false,
    };
    vram_ok && util_ok && temp_ok
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
