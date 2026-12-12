use super::*;
use crate::gpu::topology::parse_nvidia_smi_csv;

#[test]
fn parse_compute_apps_groups_and_sorts_pids_per_uuid() {
    let raw = "\
GPU-dd7a9a80, 2857, 21168
GPU-f91e7cfe, 2857, 22340
GPU-dd7a9a80, 1100, 512
GPU-dd7a9a80, 2857, 21168
bad-line
";
    let apps = parse_compute_apps_csv(raw);
    assert_eq!(apps.get("GPU-dd7a9a80"), Some(&vec![1100, 2857]));
    assert_eq!(apps.get("GPU-f91e7cfe"), Some(&vec![2857]));
    assert_eq!(apps.len(), 2);
}

#[test]
fn parse_nvidia_9col_csv_populates_telemetry_and_apps() {
    let csv = "\
0, GPU-dd7a9a80, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:03:00.0, 21232, 12, 45
1, GPU-f91e7cfe, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:04:00.0, 22712, 0, 47
";
    let mut devs = parse_nvidia_smi_csv(csv, |_| Some(0));
    let apps = parse_compute_apps_csv("GPU-dd7a9a80, 2857, 21168\nGPU-f91e7cfe, 2857, 22340\n");
    attach_active_pids(&mut devs, &apps);

    assert_eq!(devs.len(), 2);
    assert_eq!(devs[0].vram_used_mib, Some(21232));
    assert_eq!(devs[0].utilization_pct, Some(12));
    assert_eq!(devs[0].temperature_c, Some(45));
    assert_eq!(devs[0].active_pids, vec![2857]);
    assert_eq!(devs[1].vram_used_mib, Some(22712));
    assert_eq!(devs[1].temperature_c, Some(47));
}

#[test]
fn debounce_holds_steady_on_jitter_and_publishes_real_changes() {
    let base = parse_nvidia_smi_csv(
        "0, GPU-1, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:03:00.0, 21000, 10, 45\n",
        |_| Some(0),
    );
    // Minor jitter (+32 MiB, +2%, +1 C, same PIDs) -> stays equal to base (zero RDB churn).
    let mut jitter = parse_nvidia_smi_csv(
        "0, GPU-1, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:03:00.0, 21032, 12, 46\n",
        |_| Some(0),
    );
    debounce_devices(&base, &mut jitter);
    assert_eq!(jitter, base);

    // Significant VRAM delta (+512 MiB >= 128) -> publishes fresh sample.
    let mut loaded = parse_nvidia_smi_csv(
        "0, GPU-1, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:03:00.0, 21512, 12, 46\n",
        |_| Some(0),
    );
    debounce_devices(&base, &mut loaded);
    assert_eq!(loaded[0].vram_used_mib, Some(21512));

    // Active PID change alone breaks deadband immediately.
    let mut pid_changed = base.clone();
    pid_changed[0].active_pids = vec![2857];
    debounce_devices(&base, &mut pid_changed);
    assert_eq!(pid_changed[0].active_pids, vec![2857]);
}

#[test]
fn debounced_telemetry_keeps_node_status_semantically_equal() {
    use crate::gpu::ledger::LedgerState;
    use crate::gpu::status::decorate_node_status_with_devices;
    use crate::node_status::semantically_equal;
    use serde_json::json;

    let totals = BTreeMap::from([("nvidia.com/gpu".to_string(), 1u64)]);
    let prev = parse_nvidia_smi_csv(
        "0, GPU-1, RTX 4060 Ti, 8188, 8.9, 00000000:03:00.0, 7200, 2, 42\n",
        |_| None,
    );
    let mut cur = parse_nvidia_smi_csv(
        "0, GPU-1, RTX 4060 Ti, 8188, 8.9, 00000000:03:00.0, 7220, 4, 43\n",
        |_| None,
    );
    debounce_devices(&prev, &mut cur);

    let mut s1 = json!({"capacity": {"cpu": "4"}, "allocatable": {"cpu": "4"}});
    let mut s2 = s1.clone();
    decorate_node_status_with_devices(&mut s1, &totals, &prev, true, &LedgerState::default());
    decorate_node_status_with_devices(&mut s2, &totals, &cur, true, &LedgerState::default());
    assert!(semantically_equal(Some(&s1), &s2));
}
