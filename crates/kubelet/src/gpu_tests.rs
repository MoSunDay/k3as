//! Module-root unit tests for the GPU plane (TODO **T7.2**, Q61):
//! ledger path, the backend guard matrix, prepare's env-table error
//! channel and teardown completion. Split into this file to keep
//! `gpu.rs` inside the 400-line new-file budget.

use std::collections::BTreeMap;

use serde_json::json;

use crate::objects::{pod_view, PodView};
use crate::sync::{self, Snapshot};

use super::*;

fn gpu_pod(annotations: &[(&str, &str)], count: &str) -> PodView {
    pod_with_request(annotations, Some(count))
}

/// A pod with NO GPU resource key and no rootfs annotation — the guard
/// must ignore it entirely (plain pods never touch the GPU plane).
fn plain_pod() -> PodView {
    pod_with_request(&[], None)
}

fn pod_with_request(annotations: &[(&str, &str)], count: Option<&str>) -> PodView {
    let mut ann = serde_json::Map::new();
    for (k, v) in annotations {
        ann.insert(k.to_string(), json!(v));
    }
    let mut container = json!({"name": "c"});
    if let Some(n) = count {
        container["resources"] = json!({"requests": {"nvidia.com/gpu": n}});
    }
    pod_view(&json!({
        "metadata": {
            "name": "p", "namespace": "default", "uid": "uid-1",
            "annotations": ann,
        },
        "spec": {"nodeName": "n", "containers": [container]}
    }))
    .unwrap()
}

fn view_in_map(view: &PodView) -> BTreeMap<String, PodView> {
    BTreeMap::from([(view.key.clone(), view.clone())])
}

#[test]
fn gpu_t72_ledger_path_under_engine() {
    assert_eq!(
        ledger_path(Path::new("/data")),
        Path::new("/data/engine/gpu-ledger.json")
    );
}

/// GPU1 wiring of the ONE guard (Q60/Q61): plain pods pass everywhere;
/// GPU/host-direct pods demand the builtin engine; GPU pods additionally
/// demand capability and the literal `/` rootfs annotation.
#[test]
fn gpu_t72_backend_guard_matrix() {
    let plain = plain_pod();
    assert_eq!(sync::gpu_backend_guard(&plain, false, false), None);

    let host_direct = gpu_pod(&[("init-pro.io/rootfs", "/")], "0");
    assert!(sync::gpu_backend_guard(&host_direct, false, false)
        .unwrap()
        .contains("require the builtin engine"));

    let gpu = gpu_pod(&[("init-pro.io/rootfs", "/")], "1");
    assert!(sync::gpu_backend_guard(&gpu, false, true)
        .unwrap()
        .contains("require the builtin engine"));
    assert!(sync::gpu_backend_guard(&gpu, true, false)
        .unwrap()
        .contains("not GPU-capable"));
    assert_eq!(sync::gpu_backend_guard(&gpu, true, true), None);

    let unannotated = gpu_pod(&[], "1");
    let reason = sync::gpu_backend_guard(&unannotated, true, true).unwrap();
    assert!(reason.contains("init-pro.io/rootfs"), "{reason}");
}

/// prepare() folds guard failures into the env table (never clobbering
/// an existing error) so the stock event pass reports them; a valid GPU
/// pod on a capable node allocates deterministically (first-free).
#[test]
fn gpu_t72_prepare_blocks_and_allocates() {
    let dir = std::env::temp_dir().join(format!("gpu-prep-{}", std::process::id()));
    let mut rt = GpuRuntime::open(
        &dir,
        GpuInventorySource::Fake {
            resource: "nvidia.com/gpu".to_string(),
            count: 1,
        },
    );
    let cfg = KubeletConfig::new("http://127.0.0.1:1", "n", dir.clone());
    let mut cfg = cfg;
    cfg.engine_builtin = true;
    cfg.builtin_rootfs = crate::engine::RootfsMode::Host;

    // Invalid: GPU key with a fractional request -> blocking error.
    let mut table = crate::env_fetch::EnvTable::new();
    let frac = gpu_pod(&[("init-pro.io/rootfs", "/")], "500m");
    let wants_empty = pod_view_gpu_wants(&frac).is_empty();
    assert!(wants_empty);
    let prepared = prepare(&mut rt, &cfg, &view_in_map(&frac), &mut table, 100);
    assert!(prepared.devices.is_empty());
    let err = table
        .get("default/p")
        .unwrap()
        .get("c")
        .unwrap()
        .error
        .clone();
    assert!(err.unwrap().contains("whole-device"), "error channel");

    // Valid: one device universe, allocated first-free and injected into
    // the prepared map under (pod key, container).
    let mut table = crate::env_fetch::EnvTable::new();
    let good = gpu_pod(&[("init-pro.io/rootfs", "/")], "1");
    let prepared = prepare(&mut rt, &cfg, &view_in_map(&good), &mut table, 101);
    assert_eq!(
        prepared.devices_for("default/p", "c"),
        Some(("nvidia.com/gpu".to_string().as_str(), &[0u64][..]))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// GPU4 teardown completion: released only when the uid left the desired
/// set AND the observed snapshot (one cycle after the CRI teardown).
#[test]
fn gpu_t72_completed_teardowns_need_desired_and_observed_absence() {
    let live = gpu_pod(&[], "0");
    let mut desired = view_in_map(&live);
    let snap = Snapshot::default();
    assert!(sync::completed_gpu_teardowns(&["uid-1".to_string()], &desired, &snap).is_empty());

    desired.remove("default/p");
    let gone = sync::completed_gpu_teardowns(&["uid-1".to_string()], &desired, &snap);
    assert_eq!(gone, vec!["uid-1".to_string()]);

    // A sandbox still carrying the uid holds the release one more cycle.
    let mut snap = Snapshot::default();
    snap.sandboxes.push(crate::cri_backend::SandboxView {
        id: "sb".into(),
        state: "SANDBOX_READY".into(),
        labels: BTreeMap::new(),
        name: "p".into(),
        namespace: "default".into(),
        uid: "uid-1".into(),
        ip: None,
    });
    assert!(sync::completed_gpu_teardowns(&["uid-1".to_string()], &desired, &snap).is_empty());
}

/// A host-direct Pod with NO device (Q60 `/` rootfs, e.g. a game web root):
/// the INF4 hold waits on it exactly like on a GPU holder.
fn host_direct_web_pod() -> PodView {
    pod_with_request(&[("init-pro.io/rootfs", "/")], None)
}

fn builtin_cfg(dir: &Path) -> KubeletConfig {
    let mut cfg = KubeletConfig::new("http://127.0.0.1:1", "n", dir.to_path_buf());
    cfg.engine_builtin = true;
    cfg.builtin_rootfs = crate::engine::RootfsMode::Host;
    cfg
}

/// INF4: `prepare` remembers every live host-direct Pod — device-less ones
/// included — BEFORE the `NotMeasured` early return, and persists the note
/// so a restart between deletion and release still acks. Plain Pods and
/// already-deleted views are never noted.
#[test]
fn inf4_prepare_notes_live_host_direct_pods_before_the_early_return() {
    let dir = std::env::temp_dir().join(format!("gpu-inf4-note-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Auto source before the first heartbeat detection: totals unmeasured.
    let mut rt = GpuRuntime::open(&dir, GpuInventorySource::Auto);
    let cfg = builtin_cfg(&dir);
    let mut table = crate::env_fetch::EnvTable::new();

    let web = host_direct_web_pod();
    let prepared = prepare(&mut rt, &cfg, &view_in_map(&web), &mut table, 100);
    assert!(prepared.devices.is_empty());
    assert!(
        table.is_empty(),
        "device-less pods never enter the env table"
    );
    assert_eq!(
        rt.ledger.host_direct_pending_uids(),
        vec!["uid-1".to_string()]
    );
    assert_eq!(
        reopen_ledger(&dir).host_direct_pending_uids(),
        vec!["uid-1".to_string()],
        "note persisted"
    );

    // Plain pod: not noted. Deleted host-direct view: not noted.
    let plain = plain_pod();
    prepare(&mut rt, &cfg, &view_in_map(&plain), &mut table, 101);
    let mut gone = host_direct_web_pod();
    gone.uid = "uid-gone".into();
    gone.deleted = true;
    prepare(&mut rt, &cfg, &view_in_map(&gone), &mut table, 102);
    assert_eq!(
        rt.ledger.host_direct_pending_uids(),
        vec!["uid-1".to_string()]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reopen the ledger file alone (what a restarted agent would see).
fn reopen_ledger(dir: &Path) -> ledger::GpuLedger {
    ledger::GpuLedger::open(ledger_path(dir))
}

fn sandbox_with_uid(uid: &str) -> Snapshot {
    let mut snap = Snapshot::default();
    snap.sandboxes.push(crate::cri_backend::SandboxView {
        id: "sb".into(),
        state: "SANDBOX_READY".into(),
        labels: BTreeMap::new(),
        name: "p".into(),
        namespace: "default".into(),
        uid: uid.into(),
        ip: None,
    });
    snap
}

/// INF4: a deleted device-less host-direct Pod gets exactly ONE first
/// `teardown-complete` ack (the same `status.initProRuntime.released`
/// record GPU holders get) once its sandbox is gone; later cycles only
/// re-assert the timestamp, and the re-stamp is persisted.
#[test]
fn inf4_device_less_host_direct_teardown_acks_once_then_reasserts() {
    let dir = std::env::temp_dir().join(format!("gpu-inf4-ack-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut rt = GpuRuntime::open(
        &dir,
        GpuInventorySource::Fake {
            resource: "nvidia.com/gpu".to_string(),
            count: 1,
        },
    );
    let cfg = builtin_cfg(&dir);
    let mut table = crate::env_fetch::EnvTable::new();
    let web = host_direct_web_pod();
    prepare(&mut rt, &cfg, &view_in_map(&web), &mut table, 100);

    // Still desired: no ack.
    let empty_snap = Snapshot::default();
    assert_eq!(
        release_finished(&mut rt, &view_in_map(&web), &empty_snap, 101),
        0
    );
    // Deleted but the sandbox is still observed: teardown in flight, no ack.
    let no_desired = BTreeMap::new();
    assert_eq!(
        release_finished(&mut rt, &no_desired, &sandbox_with_uid("uid-1"), 102),
        0
    );
    assert!(rt.ledger.state.released.is_empty());

    // Gone from desired AND observed: exactly one first ack.
    assert_eq!(release_finished(&mut rt, &no_desired, &empty_snap, 103), 1);
    assert_eq!(rt.ledger.state.released.len(), 1);
    let r = &rt.ledger.state.released[0];
    assert_eq!(
        (r.pod_uid.as_str(), r.reason.as_str(), r.at_unix),
        ("uid-1", "teardown-complete", 103)
    );
    assert_eq!(rt.ledger.state.host_direct_pending["uid-1"], 103);
    // Inside the refresh cadence: nothing changes, nothing to persist.
    assert_eq!(release_finished(&mut rt, &no_desired, &empty_snap, 105), 0);
    assert_eq!(rt.ledger.state.released[0].at_unix, 103);
    // Past the cadence: the timestamp is re-stamped AND persisted.
    assert_eq!(
        release_finished(
            &mut rt,
            &no_desired,
            &empty_snap,
            103 + ledger::RELEASED_REFRESH_SECS
        ),
        0
    );
    assert_eq!(rt.ledger.state.released[0].at_unix, 113);
    assert_eq!(
        reopen_ledger(&dir).state.released[0].at_unix,
        113,
        "re-stamp persisted for the node heartbeat"
    );
    assert_eq!(rt.ledger.state.host_direct_pending["uid-1"], 103);
    let _ = std::fs::remove_dir_all(&dir);
}

/// INF4: a GPU holder's one-shot `released.at` is likewise kept current
/// after `release` (the hold's margin rule needs `at > teardown-since +
/// 60s`, which a timestamp written seconds after the hold began never
/// satisfies); the device itself is freed exactly once.
#[test]
fn inf4_gpu_teardown_ack_is_restamped_after_release() {
    let dir = std::env::temp_dir().join(format!("gpu-inf4-gpu-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut rt = GpuRuntime::open(
        &dir,
        GpuInventorySource::Fake {
            resource: "nvidia.com/gpu".to_string(),
            count: 1,
        },
    );
    let cfg = builtin_cfg(&dir);
    let mut table = crate::env_fetch::EnvTable::new();
    let gpu = gpu_pod(&[("init-pro.io/rootfs", "/")], "1");
    let prepared = prepare(&mut rt, &cfg, &view_in_map(&gpu), &mut table, 200);
    assert!(prepared.devices_for("default/p", "c").is_some());

    let (no_desired, snap) = (BTreeMap::new(), Snapshot::default());
    assert_eq!(release_finished(&mut rt, &no_desired, &snap, 300), 1);
    assert!(rt.ledger.allocated_uids().is_empty(), "device freed once");
    assert_eq!(rt.ledger.state.released.len(), 1);
    assert_eq!(rt.ledger.state.released[0].at_unix, 300);
    assert_eq!(release_finished(&mut rt, &no_desired, &snap, 305), 0);
    assert_eq!(rt.ledger.state.released[0].at_unix, 300);
    assert_eq!(
        release_finished(&mut rt, &no_desired, &snap, 310),
        0,
        "no second first-ack"
    );
    assert_eq!(rt.ledger.state.released[0].at_unix, 310);
    assert_eq!(rt.ledger.state.released.len(), 1);
    assert_eq!(rt.ledger.state.host_direct_pending["uid-1"], 300);
    let _ = std::fs::remove_dir_all(&dir);
}
