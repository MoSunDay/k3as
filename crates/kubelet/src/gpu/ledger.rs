//! Persistent whole-GPU exclusive allocation ledger (TODO **T7.2** / **02-2**,
//! decision **Q61**; gates **GPU2**/**GPU3**/**GPU4**).
//!
//! One durable JSON file at `<data_dir>/engine/gpu-ledger.json` (atomic
//! write + fsync + rename) shared by **both `Pod` and built-in `Llm`**
//! workloads under one mutual-exclusion lock (`OwnerKey { kind, uid, slot }`),
//! making cross-kind physical GPU double-booking structurally impossible.
//! Schema v2 loads v1 files seamlessly via [`parse_and_migrate_ledger`].
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;

pub use super::lease::{
    owner_wire_id, parse_and_migrate_ledger, pick_devices, AllocationEntry, LedgerState, OwnerKey,
    OwnerKind, ReleasedRecord, SlotWant, LEDGER_VERSION, LEDGER_VERSION_V1,
};

/// Retention for `released` audit records: the most recent 10 minutes.
pub const RELEASED_RETENTION_SECS: u64 = 600;
/// INF4 re-assertion cadence (one kubelet heartbeat): a remembered teardown
/// re-stamps its `released.at` this often so the Deployment hold's clock-skew
/// rule (`at > teardown-since + margin`, S47 F3) is met by a CURRENT node
/// statement instead of a one-shot timestamp written seconds after the hold began.
pub const RELEASED_REFRESH_SECS: u64 = 10;
/// Grace before entries whose owner vanished from the store are pruned
/// (crash/retry loops of LIVE workloads never hit this — only store absence
/// plus elapsed time does).
pub const RECONCILE_GRACE_SECS: u64 = 300;

/// Thin state holder: the file path plus the in-memory ledger state.
#[derive(Debug)]
pub struct GpuLedger {
    path: PathBuf,
    pub state: LedgerState,
}

/// One container's allocation want: (container name, resource, count).
pub type Want = (String, String, u64);

impl GpuLedger {
    /// Open (or start) the ledger at `path`, migrating v1 -> v2 transparently.
    /// A missing or corrupt file is NOT fatal (best-effort empty state keeps
    /// the agent alive per Q61).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|body| parse_and_migrate_ledger(&body).ok())
            .unwrap_or_default();
        GpuLedger { path, state }
    }

    /// Persist atomically: write `<path>.tmp`, `sync_all`, then atomic rename
    /// over the target (readers never observe a torn file; parent created on
    /// demand).
    pub fn save(&self) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(&self.state)
            .map_err(|e| format!("serialize ledger: {e}"))?;
        let mut f =
            std::fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        f.write_all(body.as_bytes())
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), self.path.display()))
    }

    /// Every pod UID currently holding devices (Pod-only compatibility view).
    pub fn allocated_uids(&self) -> Vec<String> {
        self.allocated_uids_for(OwnerKind::Pod)
    }

    /// Every UID of `kind` currently holding devices.
    pub fn allocated_uids_for(&self, kind: OwnerKind) -> Vec<String> {
        self.state.map_for(kind).keys().cloned().collect()
    }

    /// Devices currently held for `resource` (across BOTH `Pod` and `Llm`).
    pub fn allocated_count(&self, resource: &str) -> u64 {
        self.state.allocated_count(resource)
    }

    /// The pinned entry for one Pod `(uid, container)`, if allocated.
    pub fn entry(&self, pod_uid: &str, container: &str) -> Option<&AllocationEntry> {
        self.entry_for(&OwnerKey::pod(pod_uid, container))
    }

    /// The pinned entry for any [`OwnerKey`] (`Pod` or `Llm`), if allocated.
    pub fn entry_for(&self, key: &OwnerKey) -> Option<&AllocationEntry> {
        self.state.map_for(key.kind).get(&key.uid)?.get(&key.slot)
    }

    /// Free device indices for `resource` inside `0..total` across ALL kinds.
    pub fn free_devices(&self, resource: &str, total: u64) -> Vec<u64> {
        let held = self.state.held_devices(resource);
        (0..total).filter(|i| !held.contains(i)).collect()
    }

    /// Transactionally allocate every want of one `Pod` (GPU2/GPU3).
    pub fn allocate_pod(
        &mut self,
        pod_uid: &str,
        wants: &[Want],
        totals: &BTreeMap<String, u64>,
        now_unix: u64,
    ) -> Result<BTreeMap<String, Vec<u64>>, String> {
        let slot_wants: Vec<SlotWant> = wants
            .iter()
            .map(|(slot, res, count)| SlotWant::count_only(slot.clone(), res.clone(), *count))
            .collect();
        self.allocate_owner(OwnerKind::Pod, pod_uid, &slot_wants, totals, now_unix)
    }

    /// Transactionally allocate every slot of one built-in `Llm` workload
    /// (supports explicit indices like `--gpus 0,1` and contiguous-first picks).
    pub fn allocate_llm(
        &mut self,
        llm_uid: &str,
        wants: &[SlotWant],
        totals: &BTreeMap<String, u64>,
        now_unix: u64,
    ) -> Result<BTreeMap<String, Vec<u64>>, String> {
        self.allocate_owner(OwnerKind::Llm, llm_uid, wants, totals, now_unix)
    }

    /// Unified transactional multi-slot allocator for both `Pod` and `Llm`:
    /// - Reuses existing `(kind, uid, slot, resource)` bindings verbatim (GPU3).
    /// - Supports explicit indices or contiguous-first auto selection.
    /// - Rolls back every mutation made by this call on ANY failure (GPU2).
    pub fn allocate_owner(
        &mut self,
        kind: OwnerKind,
        uid: &str,
        wants: &[SlotWant],
        totals: &BTreeMap<String, u64>,
        now_unix: u64,
    ) -> Result<BTreeMap<String, Vec<u64>>, String> {
        let mut undo: Vec<(String, Option<AllocationEntry>)> = Vec::new();
        let mut out: BTreeMap<String, Vec<u64>> = BTreeMap::new();

        for want in wants {
            if !common::gpu::is_gpu_resource(&want.resource) {
                self.rollback_owner(kind, uid, &undo);
                return Err(format!(
                    "unknown GPU resource {:?} (expected one of {:?})",
                    want.resource,
                    common::gpu::GPU_RESOURCES
                ));
            }
            if want.count == 0 && want.preferred_devices.is_empty() {
                continue;
            }
            let total = totals.get(&want.resource).copied().unwrap_or(0);
            let existing = self
                .state
                .map_for(kind)
                .get(uid)
                .and_then(|m| m.get(&want.slot))
                .cloned();
            if let Some(prev) = &existing {
                if prev.resource != want.resource {
                    self.rollback_owner(kind, uid, &undo);
                    return Err(format!(
                        "slot {} already holds {} devices; \
                         changing the GPU resource in place is not supported",
                        want.slot, prev.resource
                    ));
                }
            }
            let existing_devs = existing
                .as_ref()
                .map(|e| e.devices.as_slice())
                .unwrap_or(&[]);
            let free = self.free_devices(&want.resource, total);
            let chosen = match pick_devices(want, &free, existing_devs, total) {
                Ok(devs) => devs,
                Err(err) => {
                    self.rollback_owner(kind, uid, &undo);
                    return Err(err);
                }
            };
            // GPU3 stability: unchanged existing entry keeps its original `since`.
            if let Some(prev) = &existing {
                if prev.devices == chosen {
                    out.insert(want.slot.clone(), prev.devices.clone());
                    continue;
                }
            }
            undo.push((want.slot.clone(), existing));
            let entry = AllocationEntry {
                resource: want.resource.clone(),
                devices: chosen.clone(),
                since: now_unix,
            };
            self.state
                .map_for_mut(kind)
                .entry(uid.to_string())
                .or_default()
                .insert(want.slot.clone(), entry);
            out.insert(want.slot.clone(), chosen);
        }
        Ok(out)
    }

    fn rollback_owner(
        &mut self,
        kind: OwnerKind,
        uid: &str,
        undo: &[(String, Option<AllocationEntry>)],
    ) {
        let map = self.state.map_for_mut(kind);
        let Some(per_owner) = map.get_mut(uid) else {
            return;
        };
        for (slot, prev) in undo.iter().rev() {
            match prev {
                Some(entry) => {
                    per_owner.insert(slot.clone(), entry.clone());
                }
                None => {
                    per_owner.remove(slot);
                }
            }
        }
        if per_owner.is_empty() {
            map.remove(uid);
        }
    }

    /// Release every device owned by `pod_uid` after teardown confirmation (GPU4).
    pub fn release(&mut self, pod_uid: &str, now_unix: u64, reason: &str) -> bool {
        self.release_owner(OwnerKind::Pod, pod_uid, now_unix, reason)
    }

    /// Release every device owned by `(kind, uid)` after teardown confirmation,
    /// recording an audit entry for `status.initProRuntime.released`. Idempotent.
    pub fn release_owner(
        &mut self,
        kind: OwnerKind,
        uid: &str,
        now_unix: u64,
        reason: &str,
    ) -> bool {
        let Some(per_owner) = self.state.map_for_mut(kind).remove(uid) else {
            return false;
        };
        if per_owner.is_empty() {
            return false;
        }
        self.state.released.push(ReleasedRecord {
            pod_uid: uid.to_string(),
            at: common::time::now_rfc3339(now_unix),
            at_unix: now_unix,
            reason: reason.to_string(),
            owner_kind: kind,
        });
        true
    }

    /// Remember a live host-direct Pod (Q60, INF4). The Deployment Recreate hold
    /// waits for a node ack from EVERY host-direct/GPU pod, but only GPU holders
    /// ever pass through [`release`](Self::release), so device-less host-direct
    /// pods (e.g. a game web root) must be remembered here while alive — after
    /// deletion the desired set no longer says they were host-direct. Idempotent;
    /// never resets an ack time already recorded. True when newly remembered.
    pub fn note_host_direct(&mut self, pod_uid: &str) -> bool {
        self.state
            .host_direct_pending
            .insert(pod_uid.to_string(), 0)
            .is_none()
    }

    /// Pod UIDs remembered by [`note_host_direct`](Self::note_host_direct).
    pub fn host_direct_pending_uids(&self) -> Vec<String> {
        self.state.host_direct_pending.keys().cloned().collect()
    }

    /// First teardown ack for a Pod that held no device (INF4): the same
    /// `status.initProRuntime.released` audit record [`release_owner`](Self::release_owner)
    /// writes for GPU holders, so the controller-side hold confirms it alike.
    /// Idempotent while a record survives retention; true when written.
    pub fn ack_released(&mut self, pod_uid: &str, now_unix: u64, reason: &str) -> bool {
        if self
            .state
            .released
            .iter()
            .any(|r| r.owner_kind == OwnerKind::Pod && r.pod_uid == pod_uid)
        {
            return false;
        }
        self.state.released.push(ReleasedRecord {
            pod_uid: pod_uid.to_string(),
            at: common::time::now_rfc3339(now_unix),
            at_unix: now_unix,
            reason: reason.to_string(),
            owner_kind: OwnerKind::Pod,
        });
        true
    }

    /// Keep the teardown statement of `pod_uid` CURRENT (INF4 liveness): remember
    /// the first ack, re-stamp `released.at` every [`RELEASED_REFRESH_SECS`] and
    /// forget the Pod (letting its record age out) [`RELEASED_RETENTION_SECS`]
    /// after that first ack. Pure state math over the caller's clock; true when
    /// anything changed (the caller persists).
    pub fn assert_released(&mut self, pod_uid: &str, now_unix: u64) -> bool {
        let mut changed = false;
        let first_ack = *self
            .state
            .host_direct_pending
            .entry(pod_uid.to_string())
            .or_insert(0);
        if first_ack == 0 {
            changed = true;
        }
        let expire =
            first_ack != 0 && now_unix.saturating_sub(first_ack) >= RELEASED_RETENTION_SECS;
        if expire {
            self.state.host_direct_pending.remove(pod_uid);
            changed = true;
        } else if first_ack == 0 {
            self.state
                .host_direct_pending
                .insert(pod_uid.to_string(), now_unix);
        }
        if !expire {
            if let Some(r) = self
                .state
                .released
                .iter_mut()
                .find(|r| r.owner_kind == OwnerKind::Pod && r.pod_uid == pod_uid)
            {
                if now_unix.saturating_sub(r.at_unix) >= RELEASED_REFRESH_SECS {
                    r.at = common::time::now_rfc3339(now_unix);
                    r.at_unix = now_unix;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Drop stale `Pod` entries absent from `live_uids` past `RECONCILE_GRACE_SECS`.
    /// Never touches `Llm` entries.
    pub fn reconcile(&mut self, live_uids: &BTreeSet<String>, now_unix: u64) -> bool {
        self.reconcile_kind(OwnerKind::Pod, live_uids, now_unix)
    }

    /// Drop stale entries of `kind` absent from `live_uids` past grace.
    pub fn reconcile_kind(
        &mut self,
        kind: OwnerKind,
        live_uids: &BTreeSet<String>,
        now_unix: u64,
    ) -> bool {
        let stale: Vec<String> = self
            .state
            .map_for(kind)
            .iter()
            .filter(|(uid, per_owner)| {
                !per_owner.is_empty()
                    && !live_uids.contains(*uid)
                    && now_unix
                        .saturating_sub(per_owner.values().map(|e| e.since).min().unwrap_or(0))
                        > RECONCILE_GRACE_SECS
            })
            .map(|(uid, _)| uid.clone())
            .collect();
        let reason = match kind {
            OwnerKind::Pod => "pod-absent-grace",
            OwnerKind::Llm => "llm-absent-grace",
        };
        let mut changed = false;
        for uid in stale {
            changed |= self.release_owner(kind, &uid, now_unix, reason);
        }
        changed
    }

    /// Keep only the most recent [`RELEASED_RETENTION_SECS`] of audit records.
    pub fn prune_released(&mut self, now_unix: u64) -> bool {
        let before = self.state.released.len();
        self.state
            .released
            .retain(|r| now_unix.saturating_sub(r.at_unix) <= RELEASED_RETENTION_SECS);
        before != self.state.released.len()
    }
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod ledger_tests;

#[cfg(test)]
#[path = "ledger_v2_tests.rs"]
mod ledger_v2_tests;
