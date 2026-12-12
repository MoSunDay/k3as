use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::json;

use super::super::status::{decorate_node_status, init_pro_runtime, INIT_PRO_RUNTIME_FIELD};
use super::*;

fn totals(n: u64) -> BTreeMap<String, u64> {
    BTreeMap::from([("nvidia.com/gpu".to_string(), n)])
}

fn mem_ledger() -> GpuLedger {
    GpuLedger {
        path: PathBuf::from("/tmp/unused-v2-ledger"),
        state: LedgerState::default(),
    }
}

#[test]
fn pod_and_llm_share_one_mutex_and_never_double_book() {
    let mut l = mem_ledger();
    // Qwen4 Llm reserves 2 explicit cards [0, 1] on a 3-GPU node03.
    let qwen = l
        .allocate_llm(
            "llm-qwen4",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![0, 1])],
            &totals(3),
            100,
        )
        .unwrap();
    assert_eq!(qwen["orlm"], vec![0, 1]);
    assert_eq!(l.allocated_count("nvidia.com/gpu"), 2);
    assert_eq!(l.free_devices("nvidia.com/gpu", 3), vec![2]);

    // A Pod requesting 1 GPU gets the only remaining card [2], NEVER 0 or 1.
    let pod = l
        .allocate_pod(
            "pod-uid-1",
            &[("worker".into(), "nvidia.com/gpu".into(), 1)],
            &totals(3),
            101,
        )
        .unwrap();
    assert_eq!(pod["worker"], vec![2]);
    assert_eq!(l.allocated_count("nvidia.com/gpu"), 3);
    assert!(l.free_devices("nvidia.com/gpu", 3).is_empty());

    // Another Llm or Pod cannot book ANY card while all 3 are occupied.
    assert!(l
        .allocate_llm(
            "llm-extra",
            &[SlotWant::count_only("orlm", "nvidia.com/gpu", 1)],
            &totals(3),
            102,
        )
        .is_err());
    assert!(l
        .allocate_pod(
            "pod-uid-2",
            &[("c".into(), "nvidia.com/gpu".into(), 1)],
            &totals(3),
            103,
        )
        .is_err());

    // Explicit request targeting a card held by Pod [2] fails cleanly.
    let err = l
        .allocate_llm(
            "llm-steal",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![2])],
            &totals(3),
            104,
        )
        .unwrap_err();
    assert!(err.contains("already allocated"));

    // Release Pod -> card [2] becomes available for Llm #2.
    assert!(l.release("pod-uid-1", 200, "teardown-complete"));
    let orlm2 = l
        .allocate_llm(
            "llm-orlm2",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![2])],
            &totals(3),
            201,
        )
        .unwrap();
    assert_eq!(orlm2["orlm"], vec![2]);
    assert_eq!(l.allocated_count("nvidia.com/gpu"), 3);
}

#[test]
fn contiguous_auto_allocation_prefers_adjacent_cards_with_fallback() {
    let mut l = mem_ledger();
    // Hold GPU 1 on a 4-GPU host -> free = [0, 2, 3].
    l.allocate_owner(
        OwnerKind::Pod,
        "pod-mid",
        &[SlotWant::explicit("c", "nvidia.com/gpu", vec![1])],
        &totals(4),
        10,
    )
    .unwrap();
    // Contiguous-first 2-GPU Llm picks [2, 3] instead of splitting [0, 2].
    let got = l
        .allocate_llm(
            "llm-contig",
            &[SlotWant::contiguous("orlm", "nvidia.com/gpu", 2)],
            &totals(4),
            11,
        )
        .unwrap();
    assert_eq!(got["orlm"], vec![2, 3]);

    // Non-contiguous fallback: on 3-GPU host with GPU 1 held, free = [0, 2].
    let mut l2 = mem_ledger();
    l2.allocate_owner(
        OwnerKind::Pod,
        "pod-mid",
        &[SlotWant::explicit("c", "nvidia.com/gpu", vec![1])],
        &totals(3),
        10,
    )
    .unwrap();
    let fallback = l2
        .allocate_llm(
            "llm-fallback",
            &[SlotWant::contiguous("orlm", "nvidia.com/gpu", 2)],
            &totals(3),
            11,
        )
        .unwrap();
    assert_eq!(fallback["orlm"], vec![0, 2]);
}

#[test]
fn multi_slot_partial_unavailability_rolls_back_atomically() {
    let mut l = mem_ledger();
    l.allocate_llm(
        "llm-holder",
        &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![0])],
        &totals(3),
        10,
    )
    .unwrap();
    // Slot s1 succeeds (gets [1]), slot s2 wants [0, 2] which collides on GPU 0 -> FULL rollback.
    let err = l
        .allocate_llm(
            "llm-multi",
            &[
                SlotWant::count_only("s1", "nvidia.com/gpu", 1),
                SlotWant::explicit("s2", "nvidia.com/gpu", vec![0, 2]),
            ],
            &totals(3),
            11,
        )
        .unwrap_err();
    assert!(err.contains("already allocated"));
    assert!(l.entry_for(&OwnerKey::llm("llm-multi", "s1")).is_none());
    assert!(l.entry_for(&OwnerKey::llm("llm-multi", "s2")).is_none());
    assert_eq!(l.allocated_count("nvidia.com/gpu"), 1);
    assert_eq!(l.free_devices("nvidia.com/gpu", 3), vec![1, 2]);
}

#[test]
fn explicit_validation_rejects_duplicates_oob_and_count_mismatch() {
    let mut l = mem_ledger();
    assert!(l
        .allocate_llm(
            "llm-dup",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![0, 0])],
            &totals(3),
            10,
        )
        .unwrap_err()
        .contains("duplicate"));
    assert!(l
        .allocate_llm(
            "llm-oob",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![3])],
            &totals(3),
            10,
        )
        .unwrap_err()
        .contains("out of range"));
    let mismatch = SlotWant {
        slot: "orlm".into(),
        resource: "nvidia.com/gpu".into(),
        count: 2,
        preferred_devices: vec![0],
        prefer_contiguous: false,
    };
    assert!(l
        .allocate_llm("llm-mis", &[mismatch], &totals(3), 10)
        .unwrap_err()
        .contains("length"));
}

#[test]
fn v1_on_disk_ledger_migrates_cleanly_to_v2_and_survives_restart() {
    let path = std::env::temp_dir().join(format!(
        "init-pro-gpu-ledger-v1-mig-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let v1_json = json!({
        "version": 1,
        "allocations": {
            "pod-legacy": {
                "app": {"resource": "nvidia.com/gpu", "devices": [0], "since": 50}
            }
        },
        "released": [
            {"pod_uid": "pod-old", "at": "2026-12-12T00:00:00Z", "at_unix": 10, "reason": "teardown-complete"}
        ]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&v1_json).unwrap()).unwrap();

    let mut reopened = GpuLedger::open(&path);
    assert_eq!(reopened.state.version, LEDGER_VERSION);
    assert_eq!(
        reopened.entry("pod-legacy", "app").unwrap().devices,
        vec![0]
    );
    assert_eq!(reopened.state.released[0].owner_kind, OwnerKind::Pod);

    // Allocate Llm on remaining cards [1, 2], persist, reload, retry idempotently.
    reopened
        .allocate_llm(
            "llm-qwen4",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![1, 2])],
            &totals(3),
            200,
        )
        .unwrap();
    reopened.save().unwrap();

    let mut after_restart = GpuLedger::open(&path);
    assert_eq!(after_restart.state.version, LEDGER_VERSION);
    assert_eq!(
        after_restart
            .entry_for(&OwnerKey::llm("llm-qwen4", "orlm"))
            .unwrap()
            .devices,
        vec![1, 2]
    );
    let retry = after_restart
        .allocate_llm(
            "llm-qwen4",
            &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![1, 2])],
            &totals(3),
            300,
        )
        .unwrap();
    assert_eq!(retry["orlm"], vec![1, 2]);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn pod_reconcile_never_evicts_llm_leases_and_vice_versa() {
    let mut l = mem_ledger();
    l.allocate_pod(
        "pod-1",
        &[("c".into(), "nvidia.com/gpu".into(), 1)],
        &totals(3),
        100,
    )
    .unwrap();
    l.allocate_llm(
        "llm-1",
        &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![1, 2])],
        &totals(3),
        100,
    )
    .unwrap();

    // Pod reconcile with empty live_pods prunes pod-1 after grace, NEVER llm-1.
    let empty: BTreeSet<String> = BTreeSet::new();
    assert!(l.reconcile(&empty, 100 + RECONCILE_GRACE_SECS + 1));
    assert!(l.entry("pod-1", "c").is_none());
    assert!(l.entry_for(&OwnerKey::llm("llm-1", "orlm")).is_some());

    // Llm reconcile prunes llm-1 after grace and records OwnerKind::Llm release.
    assert!(l.reconcile_kind(OwnerKind::Llm, &empty, 100 + RECONCILE_GRACE_SECS + 1));
    assert!(l.entry_for(&OwnerKey::llm("llm-1", "orlm")).is_none());
    let llm_rel = l
        .state
        .released
        .iter()
        .find(|r| r.owner_kind == OwnerKind::Llm)
        .expect("llm release record");
    assert_eq!(llm_rel.pod_uid, "llm-1");
    assert_eq!(llm_rel.reason, "llm-absent-grace");
}

#[test]
fn mixed_pod_and_llm_leases_surface_in_node_status_and_allocatable() {
    let mut l = mem_ledger();
    l.allocate_pod(
        "pod-1",
        &[("c".into(), "nvidia.com/gpu".into(), 1)],
        &totals(3),
        100,
    )
    .unwrap();
    l.allocate_llm(
        "llm-qwen4",
        &[SlotWant::explicit("orlm", "nvidia.com/gpu", vec![1, 2])],
        &totals(3),
        101,
    )
    .unwrap();

    let mut status = json!({
        "capacity": {"cpu": "4"},
        "allocatable": {"cpu": "4"},
    });
    decorate_node_status(&mut status, &totals(3), true, &l.state);
    assert_eq!(status["capacity"]["nvidia.com/gpu"], "3");
    assert_eq!(status["allocatable"]["nvidia.com/gpu"], "0");

    let rt = init_pro_runtime(&totals(3), &l.state);
    assert_eq!(
        rt["gpuLedger"]["nvidia.com/gpu"]["allocations"]["pod-1"]["c"],
        json!([0])
    );
    assert_eq!(
        rt["gpuLedger"]["nvidia.com/gpu"]["allocations"]["llm:llm-qwen4"]["orlm"],
        json!([1, 2])
    );
    assert_eq!(status[INIT_PRO_RUNTIME_FIELD], rt);

    // Release Llm -> allocatable rises back to 2 and released record carries ownerKind=llm.
    assert!(l.release_owner(OwnerKind::Llm, "llm-qwen4", 200, "teardown-complete"));
    let rt2 = init_pro_runtime(&totals(3), &l.state);
    assert!(rt2["gpuLedger"]["nvidia.com/gpu"]["allocations"]
        .get("llm:llm-qwen4")
        .is_none());
    assert_eq!(rt2["released"][0]["ownerKind"], "llm");
    assert_eq!(rt2["released"][0]["ownerUID"], "llm-qwen4");
    assert_eq!(rt2["released"][0]["podUID"], "llm:llm-qwen4");
}

#[test]
fn concurrent_pod_and_llm_threads_never_double_book_a_gpu() {
    use std::sync::{Arc, Barrier, Mutex};
    let shared = Arc::new(Mutex::new(mem_ledger()));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8usize {
        let shared = Arc::clone(&shared);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut g = shared.lock().unwrap();
            if i % 2 == 0 {
                g.allocate_llm(
                    &format!("llm-{i}"),
                    &[SlotWant::contiguous("orlm", "nvidia.com/gpu", 2)],
                    &totals(3),
                    100 + i as u64,
                )
            } else {
                g.allocate_pod(
                    &format!("pod-{i}"),
                    &[("c".into(), "nvidia.com/gpu".into(), 1)],
                    &totals(3),
                    100 + i as u64,
                )
            }
        }));
    }
    let mut seen = BTreeSet::new();
    for h in handles {
        if let Ok(map) = h.join().unwrap() {
            for devs in map.values() {
                for d in devs {
                    assert!(seen.insert(*d), "duplicate GPU {d} double-booked!");
                }
            }
        }
    }
    assert_eq!(seen.len(), 3);
    assert_eq!(shared.lock().unwrap().allocated_count("nvidia.com/gpu"), 3);
}
