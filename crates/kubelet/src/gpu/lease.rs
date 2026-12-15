//! Unified GPU lease types, pure device selection, and v1->v2 migration (TODO **02-2**).
//!
//! Plain data + pure functions shared by `Pod` and built-in `Llm` workloads so
//! both workload kinds contend on one atomic mutual-exclusion lock without any
//! possibility of cross-kind physical GPU double-booking.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Current ledger file format version (v2 adds `llm_allocations` + `owner_kind`).
pub const LEDGER_VERSION: u32 = 2;
/// Previous ledger version accepted transparently on load and migrated to v2.
pub const LEDGER_VERSION_V1: u32 = 1;

/// Workload family owning a GPU lease.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum OwnerKind {
    #[default]
    Pod,
    Llm,
}

/// Unique owner identity for one GPU slot reservation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OwnerKey {
    pub kind: OwnerKind,
    pub uid: String,
    /// Container name for `Pod`; slot/runner name (e.g. `"orlm"`) for `Llm`.
    pub slot: String,
}

impl OwnerKey {
    pub fn pod(uid: impl Into<String>, container: impl Into<String>) -> Self {
        Self {
            kind: OwnerKind::Pod,
            uid: uid.into(),
            slot: container.into(),
        }
    }

    pub fn llm(uid: impl Into<String>, slot: impl Into<String>) -> Self {
        Self {
            kind: OwnerKind::Llm,
            uid: uid.into(),
            slot: slot.into(),
        }
    }
}

/// Wire key used inside `status.initProRuntime.gpuLedger.<res>.allocations`.
/// Pods keep their bare UID (frozen T8.5/teardown_hold contract); Llms are
/// prefixed with `llm:` so the two namespaces can never collide.
pub fn owner_wire_id(kind: OwnerKind, uid: &str) -> String {
    match kind {
        OwnerKind::Pod => uid.to_string(),
        OwnerKind::Llm => format!("llm:{uid}"),
    }
}

/// One slot's GPU reservation request (supports whole count, explicit physical
/// device indices like ORLM `--gpus 0,1`, and contiguous-first auto selection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotWant {
    pub slot: String,
    pub resource: String,
    pub count: u64,
    pub preferred_devices: Vec<u64>,
    pub prefer_contiguous: bool,
}

impl SlotWant {
    pub fn count_only(slot: impl Into<String>, resource: impl Into<String>, count: u64) -> Self {
        Self {
            slot: slot.into(),
            resource: resource.into(),
            count,
            preferred_devices: Vec::new(),
            prefer_contiguous: false,
        }
    }

    pub fn contiguous(slot: impl Into<String>, resource: impl Into<String>, count: u64) -> Self {
        Self {
            slot: slot.into(),
            resource: resource.into(),
            count,
            preferred_devices: Vec::new(),
            prefer_contiguous: true,
        }
    }

    pub fn explicit(
        slot: impl Into<String>,
        resource: impl Into<String>,
        devices: Vec<u64>,
    ) -> Self {
        let count = devices.len() as u64;
        Self {
            slot: slot.into(),
            resource: resource.into(),
            count,
            preferred_devices: devices,
            prefer_contiguous: false,
        }
    }
}

/// One container/slot's pinned devices: vendor resource + physical indices +
/// unix timestamp when the entry was (re)created (reconcile grace input).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationEntry {
    pub resource: String,
    pub devices: Vec<u64>,
    pub since: u64,
}

/// One teardown-completion audit record (projected into `status.initProRuntime.released`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedRecord {
    pub pod_uid: String,
    /// RFC3339 (UTC) release time — the wire-visible timestamp.
    pub at: String,
    /// Same instant as unix seconds (retention math; internal only).
    pub at_unix: u64,
    pub reason: String,
    /// Workload family (`Pod` default keeps v1 JSON files 100% compatible).
    #[serde(default, skip_serializing_if = "is_pod_kind")]
    pub owner_kind: OwnerKind,
}

fn is_pod_kind(kind: &OwnerKind) -> bool {
    *kind == OwnerKind::Pod
}

/// The whole durable ledger state (serde wire shape == file shape).
/// v1 files carry `version: 1` and omit `llm_allocations`; loading migrates
/// `version` cleanly to [`LEDGER_VERSION`] (`2`) while keeping all leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerState {
    pub version: u32,
    /// Pod leases: pod UID -> container name -> pinned devices (v1-compatible).
    #[serde(default)]
    pub allocations: BTreeMap<String, BTreeMap<String, AllocationEntry>>,
    /// Built-in Llm leases: llm UID -> slot name -> pinned devices (v2).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub llm_allocations: BTreeMap<String, BTreeMap<String, AllocationEntry>>,
    #[serde(default)]
    pub released: Vec<ReleasedRecord>,
    /// Host-direct Pods (Q60) seen alive — device-less ones included — that
    /// INF4's Recreate hold waits on: pod UID -> unix time of the first
    /// teardown ack (`0` while the Pod is still live). Remembered past Pod
    /// deletion so [`super::ledger::GpuLedger::assert_released`] can keep the
    /// node's `released` statement current until the hold confirms. Additive
    /// field: v1/v2 files load with it empty (wire shape unchanged).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_direct_pending: BTreeMap<String, u64>,
}

impl Default for LedgerState {
    fn default() -> Self {
        Self {
            version: LEDGER_VERSION,
            allocations: BTreeMap::new(),
            llm_allocations: BTreeMap::new(),
            released: Vec::new(),
            host_direct_pending: BTreeMap::new(),
        }
    }
}

impl LedgerState {
    /// Immutable view of the map for `kind`.
    pub fn map_for(&self, kind: OwnerKind) -> &BTreeMap<String, BTreeMap<String, AllocationEntry>> {
        match kind {
            OwnerKind::Pod => &self.allocations,
            OwnerKind::Llm => &self.llm_allocations,
        }
    }

    /// Mutable view of the map for `kind`.
    pub fn map_for_mut(
        &mut self,
        kind: OwnerKind,
    ) -> &mut BTreeMap<String, BTreeMap<String, AllocationEntry>> {
        match kind {
            OwnerKind::Pod => &mut self.allocations,
            OwnerKind::Llm => &mut self.llm_allocations,
        }
    }

    /// Iterate every active allocation across BOTH `Pod` and `Llm` workloads.
    pub fn iter_all_entries(&self) -> impl Iterator<Item = &AllocationEntry> {
        self.allocations
            .values()
            .chain(self.llm_allocations.values())
            .flat_map(|m| m.values())
    }

    /// Devices currently held for `resource` across BOTH `Pod` and `Llm` leases.
    pub fn allocated_count(&self, resource: &str) -> u64 {
        self.iter_all_entries()
            .filter(|e| e.resource == resource)
            .map(|e| e.devices.len() as u64)
            .sum()
    }

    /// Every physical device index currently occupied for `resource` across all kinds.
    pub fn held_devices(&self, resource: &str) -> BTreeSet<u64> {
        self.iter_all_entries()
            .filter(|e| e.resource == resource)
            .flat_map(|e| e.devices.iter().copied())
            .collect()
    }
}

/// Parse persisted ledger JSON (v1 or v2) and upgrade v1 cleanly to v2 (pure).
/// Rejects unknown future versions so callers never silently corrupt newer state.
pub fn parse_and_migrate_ledger(body: &str) -> Result<LedgerState, String> {
    let mut state: LedgerState =
        serde_json::from_str(body).map_err(|e| format!("parse gpu ledger: {e}"))?;
    match state.version {
        LEDGER_VERSION_V1 => {
            state.version = LEDGER_VERSION;
            Ok(state)
        }
        LEDGER_VERSION => Ok(state),
        other => Err(format!(
            "unsupported gpu ledger version {other} (expected {LEDGER_VERSION_V1} or {LEDGER_VERSION})"
        )),
    }
}

/// Pure device selection for one [`SlotWant`] given the currently `free`
/// devices (sorted), `existing` devices already owned by this exact owner slot,
/// and the node `total` for that resource.
pub fn pick_devices(
    want: &SlotWant,
    free: &[u64],
    existing: &[u64],
    total: u64,
) -> Result<Vec<u64>, String> {
    if !want.preferred_devices.is_empty() {
        return pick_explicit(want, free, existing, total);
    }
    if want.count == 0 {
        return Ok(Vec::new());
    }
    if existing.len() as u64 >= want.count {
        return Ok(existing.to_vec());
    }
    let need = (want.count - existing.len() as u64) as usize;
    if free.len() < need {
        return Err(format!(
            "insufficient free {} devices on this node \
             (need {}, {} free of {} total; whole devices only, Q61)",
            want.resource,
            want.count,
            free.len(),
            total
        ));
    }
    if want.prefer_contiguous && existing.is_empty() && need > 1 {
        if let Some(run) = first_contiguous_run(free, need) {
            return Ok(run);
        }
    }
    let mut devices = existing.to_vec();
    devices.extend(free.iter().copied().take(need));
    Ok(devices)
}

fn pick_explicit(
    want: &SlotWant,
    free: &[u64],
    existing: &[u64],
    total: u64,
) -> Result<Vec<u64>, String> {
    let expected_count = if want.count == 0 {
        want.preferred_devices.len() as u64
    } else {
        want.count
    };
    if want.preferred_devices.len() as u64 != expected_count {
        return Err(format!(
            "slot {} preferred device list {:?} length {} != requested count {expected_count}",
            want.slot,
            want.preferred_devices,
            want.preferred_devices.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for &idx in &want.preferred_devices {
        if !seen.insert(idx) {
            return Err(format!(
                "slot {} duplicate preferred {} device index {idx}",
                want.slot, want.resource
            ));
        }
        if idx >= total {
            return Err(format!(
                "slot {} requested {} device {idx} out of range 0..{total}",
                want.slot, want.resource
            ));
        }
    }
    let free_set: BTreeSet<u64> = free.iter().copied().collect();
    let owned_set: BTreeSet<u64> = existing.iter().copied().collect();
    let unavailable: Vec<u64> = want
        .preferred_devices
        .iter()
        .copied()
        .filter(|idx| !owned_set.contains(idx) && !free_set.contains(idx))
        .collect();
    if !unavailable.is_empty() {
        return Err(format!(
            "requested {} device(s) {:?} already allocated to another workload",
            want.resource, unavailable
        ));
    }
    Ok(want.preferred_devices.clone())
}

/// First contiguous ascending slice of length `need` inside sorted `free`.
fn first_contiguous_run(free: &[u64], need: usize) -> Option<Vec<u64>> {
    free.windows(need)
        .find(|w| w.windows(2).all(|p| p[1] == p[0] + 1))
        .map(|w| w.to_vec())
}
