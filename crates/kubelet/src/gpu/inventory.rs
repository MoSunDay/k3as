//! GPU inventory source + best-effort host detection (TODO **T7.2**,
//! decision **Q61**).
//!
//! The `--gpu-inventory` agent flag selects where whole-GPU counts come
//! from: `auto` (DEFAULT — best-effort real detection, cached once per
//! heartbeat), `none` (never publish), or `fake:<resource>:<count>` for
//! hardware-free CI. Parsing is pure and total (`parse_inventory`); real
//! detection is best-effort and NEVER fails agent startup — a missing
//! driver tool or unreadable sysfs simply yields no inventory for that
//! resource. Fractional GPUs / MIG / time-slicing stay out of scope
//! (Q61): counts are whole devices.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::gpu::{GPU_RESOURCE_AMD, GPU_RESOURCE_NVIDIA};

use super::topology::{parse_nvidia_smi_csv, read_pci_numa_node, synthesize_devices, GpuDevice};

/// Upper bound for `fake:<resource>:<count>` (sanity; Q61 first slice).
pub const FAKE_COUNT_MAX: u64 = 64;

/// The `--gpu-inventory` source (T7.2, Q61).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuInventorySource {
    /// DEFAULT: best-effort real detection (`nvidia-smi`, `rocm-smi`,
    /// sysfs PCI vendor fallback), refreshed at most once per heartbeat.
    Auto,
    /// Explicit opt-out: the node never publishes GPU inventory.
    None,
    /// Hardware-free CI inventory: `count` whole devices of `resource`
    /// (e.g. `fake:nvidia.com/gpu:1`).
    Fake { resource: String, count: u64 },
}

impl Default for GpuInventorySource {
    #[allow(clippy::derivable_impls)] // explicit: Auto is the flag default
    fn default() -> Self {
        Self::Auto
    }
}

/// Parse the `--gpu-inventory` flag value (pure, total):
/// `""`/`auto` -> [`GpuInventorySource::Auto`], `none` ->
/// [`GpuInventorySource::None`], `fake:<resource>:<count>` with a KNOWN
/// vendor resource (checked via `common::gpu`) and `count` in `1..=64`.
/// Anything else is an actionable error — the flag is explicit operator
/// intent and never silently defaults (Q61).
pub fn parse_inventory(flag: &str) -> Result<GpuInventorySource, String> {
    let flag = flag.trim();
    match flag {
        "" | "auto" => Ok(GpuInventorySource::Auto),
        "none" => Ok(GpuInventorySource::None),
        _ => {
            let rest = flag
                .strip_prefix("fake:")
                .ok_or_else(|| unknown(flag, "auto|none|fake:<resource>:<count>"))?;
            let (resource, count) = rest
                .split_once(':')
                .ok_or_else(|| unknown(flag, "fake:<resource>:<count> (missing :<count>)"))?;
            if !common::gpu::is_gpu_resource(resource) {
                return Err(format!(
                    "unknown GPU resource {resource:?} (expected one of {:?})",
                    common::gpu::GPU_RESOURCES
                ));
            }
            let count: u64 = count
                .parse()
                .map_err(|_| unknown(flag, "fake:<resource>:<count> with a numeric count"))?;
            if !(1..=FAKE_COUNT_MAX).contains(&count) {
                return Err(format!(
                    "fake GPU count {count} out of range 1..={FAKE_COUNT_MAX} (Q61 whole devices)"
                ));
            }
            Ok(GpuInventorySource::Fake {
                resource: resource.to_string(),
                count,
            })
        }
    }
}

fn unknown(flag: &str, expected: &str) -> String {
    format!("invalid --gpu-inventory value {flag:?} (expected {expected})")
}

/// Whether the auto-mode cache has a definitive measurement yet. Used to
/// distinguish "not yet measured this boot" (skip allocation quietly,
/// the heartbeat will measure) from "measured zero" (a definitive
/// insufficient-inventory error).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Totals {
    /// `auto` before the first heartbeat detection (or while a detection
    /// pass is still in flight).
    #[default]
    NotMeasured,
    /// Definitive per-resource whole-device counts (possibly empty).
    Measured(BTreeMap<String, u64>),
}

/// Resolve the definitive totals for a source (pure): `fake` and `none`
/// are static; `auto` adopts the latest detection (or
/// [`Totals::NotMeasured`] when none ran yet).
pub fn resolve_totals(source: &GpuInventorySource, detected: &Totals) -> Totals {
    match source {
        GpuInventorySource::Auto => detected.clone(),
        GpuInventorySource::None => Totals::Measured(BTreeMap::new()),
        GpuInventorySource::Fake { resource, count } => {
            Totals::Measured(BTreeMap::from([(resource.clone(), *count)]))
        }
    }
}

/// Measured whole-GPU totals paired with rich per-GPU topology entries (TODO 02-1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuSnapshot {
    pub totals: BTreeMap<String, u64>,
    pub devices: Vec<GpuDevice>,
}

/// Resolve the definitive per-device topology slice for a source (pure).
pub fn resolve_devices(source: &GpuInventorySource, detected: &[GpuDevice]) -> Vec<GpuDevice> {
    match source {
        GpuInventorySource::Auto => detected.to_vec(),
        GpuInventorySource::None => Vec::new(),
        GpuInventorySource::Fake { resource, count } => synthesize_devices(resource, *count, true),
    }
}

/// Per-heartbeat detection cache: pure struct, refreshed through
/// [`TotalsCache::refresh`] with an injected clock so tests stay
/// deterministic.
#[derive(Debug, Default)]
pub struct TotalsCache {
    totals: Totals,
    at: Option<Instant>,
}

impl TotalsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the cached totals, running `detect` only when the TTL
    /// expired (once per heartbeat; Q61 "cache per heartbeat").
    pub fn refresh(
        &mut self,
        ttl: Duration,
        now: Instant,
        detect: impl FnOnce() -> BTreeMap<String, u64>,
    ) -> Totals {
        if self.at.is_none() || now.duration_since(self.at.unwrap()) >= ttl {
            self.totals = Totals::Measured(detect());
            self.at = Some(now);
        }
        self.totals.clone()
    }

    /// The current cached value without refreshing.
    pub fn peek(&self) -> &Totals {
        &self.totals
    }
}

/// sysfs PCI vendor IDs (best-effort fallback when vendor CLIs are absent).
const VENDOR_ID_NVIDIA: &str = "0x10de";
const VENDOR_ID_AMD: &str = "0x1002";

/// Map one sysfs vendor-id file body to its GPU resource name (pure).
pub fn classify_vendor_id(body: &str) -> Option<&'static str> {
    match body.trim() {
        VENDOR_ID_NVIDIA => Some(GPU_RESOURCE_NVIDIA),
        VENDOR_ID_AMD => Some(GPU_RESOURCE_AMD),
        _ => None,
    }
}

/// Count non-empty output lines (one `nvidia-smi --query-gpu=index` line
/// per GPU). Pure; used by both the tool path and its tests.
pub fn count_lines(stdout: &str) -> u64 {
    stdout.lines().filter(|l| !l.trim().is_empty()).count() as u64
}

/// Count `rocm-smi --showproductname --csv` data rows: non-empty lines
/// that are not the header row (the header is the only line carrying
/// "Card,"/"card" column labels; data rows start with a card id).
pub fn count_rocm_rows(stdout: &str) -> u64 {
    stdout
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.to_ascii_lowercase().starts_with("card,")
        })
        .count() as u64
}

/// Best-effort real detection (async; every failure degrades to
/// "resource absent", never an error): NVIDIA via `nvidia-smi`, AMD via
/// `rocm-smi` with the sysfs `/sys/class/drm/card*/device/vendor` scan as
/// the fallback for both vendors.
pub async fn detect_host_gpus() -> BTreeMap<String, u64> {
    detect_host_gpu_snapshot().await.totals
}

/// Best-effort rich detection returning both whole-GPU resource counts and
/// per-device topology metadata (TODO 02-1). Never errors on missing tools.
pub async fn detect_host_gpu_snapshot() -> GpuSnapshot {
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    let mut devices: Vec<GpuDevice> = Vec::new();
    if let Some(stdout) = run_tool_stdout_within(
        &[
            "nvidia-smi",
            "--query-gpu=index,uuid,name,memory.total,compute_cap,pci.bus_id,memory.used,utilization.gpu,temperature.gpu",
            "--format=csv,noheader,nounits",
        ],
        TOOL_TIMEOUT,
    )
    .await
    {
        let mut nv = parse_nvidia_smi_csv(&stdout, read_pci_numa_node);
        if !nv.is_empty() {
            if let Some(apps_out) = run_tool_stdout_within(
                &[
                    "nvidia-smi",
                    "--query-compute-apps=gpu_uuid,pid,used_memory",
                    "--format=csv,noheader,nounits",
                ],
                TOOL_TIMEOUT,
            )
            .await
            {
                let apps = super::telemetry::parse_compute_apps_csv(&apps_out);
                super::telemetry::attach_active_pids(&mut nv, &apps);
            }
            totals.insert(GPU_RESOURCE_NVIDIA.to_string(), nv.len() as u64);
            devices.extend(nv);
        }
    }
    if let Some(n) = run_tool(&["rocm-smi", "--showproductname", "--csv"], count_rocm_rows)
        .await
        .filter(|n| *n > 0)
    {
        totals.insert(GPU_RESOURCE_AMD.to_string(), n);
        devices.extend(synthesize_devices(GPU_RESOURCE_AMD, n, false));
    }
    // sysfs fallback fills only vendors not already answered by vendor CLIs.
    for (res, n) in sysfs_vendor_counts() {
        if n > 0 && !totals.contains_key(&res) {
            totals.insert(res.clone(), n);
            devices.extend(synthesize_devices(&res, n, false));
        }
    }
    GpuSnapshot { totals, devices }
}

/// Budget of one vendor-CLI probe (`nvidia-smi` / `rocm-smi` must answer
/// or be assumed wedged).
const TOOL_TIMEOUT: Duration = Duration::from_secs(3);

/// Run one vendor CLI with a bounded timeout; `None` on any failure
/// (missing binary, non-zero exit, timeout, utf8 noise). D: `kill_on_drop`
/// -- dropping the timed-out future SIGKILLs the helper, so a hung
/// `nvidia-smi` no longer leaks one process per heartbeat.
async fn run_tool(argv: &[&str], count: fn(&str) -> u64) -> Option<u64> {
    run_tool_within(argv, TOOL_TIMEOUT, count).await
}

/// [`run_tool`] with an explicit budget (the unit-test seam).
async fn run_tool_within(argv: &[&str], budget: Duration, count: fn(&str) -> u64) -> Option<u64> {
    let stdout = run_tool_stdout_within(argv, budget).await?;
    Some(count(&stdout))
}

async fn run_tool_stdout_within(argv: &[&str], budget: Duration) -> Option<String> {
    let out = tokio::time::timeout(
        budget,
        tokio::process::Command::new(argv[0])
            .args(&argv[1..])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Scan `/sys/class/drm/*/device/vendor`, deduplicating `card*`/`renderD*`
/// pairs by canonical PCI device path and excluding legacy display-only
/// `radeon` cards (ROCm compute requires `amdgpu`).
pub fn sysfs_vendor_counts() -> BTreeMap<String, u64> {
    sysfs_vendor_counts_under(Path::new("/sys/class/drm"))
}

pub fn sysfs_vendor_counts_under(drm_root: &Path) -> BTreeMap<String, u64> {
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    let mut seen_pci: BTreeSet<PathBuf> = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return out;
    };
    for e in entries.flatten() {
        let dev_dir = e.path().join("device");
        let Ok(body) = std::fs::read_to_string(dev_dir.join("vendor")) else {
            continue;
        };
        let Some(res) = classify_vendor_id(&body) else {
            continue;
        };
        if res == GPU_RESOURCE_AMD && is_legacy_radeon_driver(&dev_dir) {
            continue;
        }
        let key = std::fs::canonicalize(&dev_dir).unwrap_or(dev_dir);
        if !seen_pci.insert(key) {
            continue;
        }
        *out.entry(res.to_string()).or_insert(0) += 1;
    }
    out
}

fn is_legacy_radeon_driver(dev_dir: &Path) -> bool {
    std::fs::read_link(dev_dir.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .is_some_and(|name| name == "radeon")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_t72_parse_inventory_rules() {
        assert_eq!(parse_inventory(""), Ok(GpuInventorySource::Auto));
        assert_eq!(parse_inventory("auto"), Ok(GpuInventorySource::Auto));
        assert_eq!(parse_inventory(" none "), Ok(GpuInventorySource::None));
        assert_eq!(
            parse_inventory("fake:nvidia.com/gpu:1"),
            Ok(GpuInventorySource::Fake {
                resource: "nvidia.com/gpu".into(),
                count: 1
            })
        );
        assert_eq!(
            parse_inventory("fake:amd.com/gpu:64"),
            Ok(GpuInventorySource::Fake {
                resource: "amd.com/gpu".into(),
                count: 64
            })
        );
    }

    #[test]
    fn gpu_t72_parse_inventory_rejects_bad_values() {
        for bad in [
            "bogus",
            "fake",
            "fake:nvidia.com/gpu",
            "fake:cpu:1",
            "fake:nvidia.com/gpu:0",
            "fake:nvidia.com/gpu:65",
            "fake:nvidia.com/gpu:-1",
            "fake:nvidia.com/gpu:x",
        ] {
            assert!(
                parse_inventory(bad).is_err(),
                "value {bad:?} must not parse"
            );
        }
    }

    #[test]
    fn gpu_t72_resolve_totals_static_sources() {
        let e = BTreeMap::new();
        assert_eq!(
            resolve_totals(&GpuInventorySource::None, &Totals::NotMeasured),
            Totals::Measured(e.clone())
        );
        assert_eq!(
            resolve_totals(
                &GpuInventorySource::Fake {
                    resource: "nvidia.com/gpu".into(),
                    count: 2
                },
                &Totals::NotMeasured
            ),
            Totals::Measured(BTreeMap::from([("nvidia.com/gpu".into(), 2)]))
        );
        assert_eq!(
            resolve_totals(&GpuInventorySource::Auto, &Totals::NotMeasured),
            Totals::NotMeasured
        );
        let measured = Totals::Measured(BTreeMap::from([("amd.com/gpu".into(), 1)]));
        assert_eq!(
            resolve_totals(&GpuInventorySource::Auto, &measured),
            measured
        );
    }

    #[test]
    fn gpu_t72_totals_cache_refreshes_once_per_ttl() {
        let mut c = TotalsCache::new();
        let t0 = Instant::now();
        let ttl = Duration::from_secs(10);
        let mut calls = 0;
        let t = c.refresh(ttl, t0, || {
            calls += 1;
            BTreeMap::from([("nvidia.com/gpu".to_string(), 1)])
        });
        assert_eq!(
            t,
            Totals::Measured(BTreeMap::from([("nvidia.com/gpu".to_string(), 1)]))
        );
        // Within the TTL: cached, no new detection.
        let _ = c.refresh(ttl, t0 + Duration::from_secs(2), || {
            calls += 1;
            BTreeMap::new()
        });
        assert_eq!(calls, 1);
        // Past the TTL (one heartbeat later): re-detect.
        let t2 = c.refresh(ttl, t0 + ttl, || {
            calls += 1;
            BTreeMap::new()
        });
        assert_eq!(calls, 2);
        assert_eq!(t2, Totals::Measured(BTreeMap::new()));
    }

    #[test]
    fn gpu_t72_line_and_vendor_classification() {
        assert_eq!(count_lines("0\n1\n\n2\n"), 3);
        assert_eq!(
            count_rocm_rows("Card,Card series\n card0,AMD Instinct\n"),
            1
        );
        assert_eq!(classify_vendor_id("0x10de\n"), Some("nvidia.com/gpu"));
        assert_eq!(classify_vendor_id("0x1002\n"), Some("amd.com/gpu"));
        assert_eq!(classify_vendor_id("0x8086\n"), None); // i915: not a GPU vendor we track
    }

    /// D: a vendor CLI that never answers is killed with the timed-out
    /// future (`kill_on_drop`), not left behind once per heartbeat; a CLI
    /// that answers inside the budget is still counted.
    #[tokio::test]
    async fn gpu_t72_run_tool_kills_a_hung_helper() {
        let pid_file =
            std::env::temp_dir().join(format!("init-pro-gpu-run-tool-{}", std::process::id()));
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        let started = Instant::now();
        assert_eq!(
            run_tool_within(
                &["sh", "-c", &script],
                Duration::from_millis(300),
                count_lines
            )
            .await,
            None,
            "a hung helper is a failed probe"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "bounded by the budget"
        );
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        let _ = std::fs::remove_file(&pid_file);
        // SIGKILLed on drop and reaped by tokio: the /proc entry goes away.
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            assert!(Instant::now() < deadline, "hung helper {pid} leaked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            run_tool_within(
                &["sh", "-c", "echo 0; echo 1"],
                Duration::from_secs(5),
                count_lines
            )
            .await,
            Some(2)
        );
    }

    #[test]
    fn gpu_02_1_sysfs_deduplicates_card_render_and_skips_legacy_radeon() {
        let root = std::env::temp_dir().join(format!("init-pro-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pci_nv = root.join("pci/0000:03:00.0");
        let pci_rad = root.join("pci/0000:0b:00.0");
        let pci_amd = root.join("pci/0000:0c:00.0");
        let drv_radeon = root.join("drivers/radeon");
        let drv_amdgpu = root.join("drivers/amdgpu");
        for d in [&pci_nv, &pci_rad, &pci_amd, &drv_radeon, &drv_amdgpu] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            pci_nv.join("vendor"),
            "0x10de
",
        )
        .unwrap();
        std::fs::write(
            pci_rad.join("vendor"),
            "0x1002
",
        )
        .unwrap();
        std::fs::write(
            pci_amd.join("vendor"),
            "0x1002
",
        )
        .unwrap();
        std::os::unix::fs::symlink(&drv_radeon, pci_rad.join("driver")).unwrap();
        std::os::unix::fs::symlink(&drv_amdgpu, pci_amd.join("driver")).unwrap();

        let drm = root.join("drm");
        for (name, target) in [
            ("card0", &pci_nv),
            ("renderD128", &pci_nv),
            ("card1", &pci_rad),
            ("renderD129", &pci_rad),
            ("card2", &pci_amd),
            ("renderD130", &pci_amd),
        ] {
            std::fs::create_dir_all(drm.join(name)).unwrap();
            std::os::unix::fs::symlink(target, drm.join(name).join("device")).unwrap();
        }

        let counts = sysfs_vendor_counts_under(&drm);
        assert_eq!(
            counts,
            BTreeMap::from([
                ("nvidia.com/gpu".to_string(), 1),
                ("amd.com/gpu".to_string(), 1),
            ])
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
