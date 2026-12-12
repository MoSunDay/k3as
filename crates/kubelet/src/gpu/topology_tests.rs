use super::*;
use serde_json::json;

#[test]
fn normalize_compute_cap_handles_heterogeneous_archs() {
    assert_eq!(normalize_compute_cap("7.0"), "sm_70");
    assert_eq!(normalize_compute_cap("7.5"), "sm_75");
    assert_eq!(normalize_compute_cap("8.9"), "sm_89");
    assert_eq!(normalize_compute_cap(" 9.0 "), "sm_90");
    assert_eq!(normalize_compute_cap("SM_70"), "sm_70");
    assert_eq!(normalize_compute_cap("[N/A]"), "");
    assert_eq!(normalize_compute_cap(""), "");
    assert_eq!(normalize_compute_cap("bogus"), "");
}

#[test]
fn normalize_pci_bus_id_trims_nvidia_8digit_domain() {
    assert_eq!(normalize_pci_bus_id("00000000:03:00.0"), "0000:03:00.0");
    assert_eq!(normalize_pci_bus_id("0000:01:00.0"), "0000:01:00.0");
    assert_eq!(normalize_pci_bus_id("00000001:0A:00.0"), "0001:0a:00.0");
    assert_eq!(normalize_pci_bus_id("[N/A]"), "");
}

#[test]
fn parse_nvidia_smi_csv_covers_node02_node03_node04_shapes() {
    let node03_csv = "\
0, GPU-dd7a9a80-b924-0edb-bcb9-5291e37133d2, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:03:00.0
1, GPU-f91e7cfe-835b-1744-8175-a78514dd155a, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:04:00.0
2, GPU-2ecd37bc-1e9e-d5cc-4d2e-b6fd96c2a0ba, Tesla PG503-216, 32768, 7.0, 00000000:06:00.0
";
    let devs = parse_nvidia_smi_csv(node03_csv, |_| Some(0));
    assert_eq!(devs.len(), 3);
    assert_eq!(devs[0].product, "Tesla V100-SXM2-32GB");
    assert_eq!(devs[0].compute_cap, "sm_70");
    assert_eq!(devs[0].vram_mib, 32768);
    assert_eq!(devs[0].pci_bus_id, "0000:03:00.0");
    assert_eq!(devs[0].numa_node, Some(0));
    assert_eq!(devs[2].product, "Tesla PG503-216");
    assert_eq!(
        totals_from_devices(&devs),
        BTreeMap::from([("nvidia.com/gpu".into(), 3)])
    );

    let labels = desired_gpu_labels(&devs, true);
    assert_eq!(
        labels.get(GPU_LABEL_PRODUCT).map(String::as_str),
        Some("Tesla-V100-SXM2-32GB")
    );
    assert_eq!(
        labels.get(GPU_LABEL_ARCH).map(String::as_str),
        Some("sm_70")
    );
    assert_eq!(
        labels.get(GPU_LABEL_VRAM_GIB).map(String::as_str),
        Some("32")
    );
    assert_eq!(labels.get(GPU_LABEL_COUNT).map(String::as_str), Some("3"));

    let node02_csv = "0, GPU-9a6bfcc6, NVIDIA GeForce RTX 4060 Ti, 8188, 8.9, 00000000:03:00.0\n";
    let n2 = parse_nvidia_smi_csv(node02_csv, |_| None);
    let n2_labels = desired_gpu_labels(&n2, true);
    assert_eq!(
        n2_labels.get(GPU_LABEL_PRODUCT).map(String::as_str),
        Some("NVIDIA-GeForce-RTX-4060-Ti")
    );
    assert_eq!(
        n2_labels.get(GPU_LABEL_ARCH).map(String::as_str),
        Some("sm_89")
    );
    assert_eq!(
        n2_labels.get(GPU_LABEL_VRAM_GIB).map(String::as_str),
        Some("8")
    );
    assert_eq!(
        n2_labels.get(GPU_LABEL_COUNT).map(String::as_str),
        Some("1")
    );

    let node04_csv = "0, GPU-4770c260, NVIDIA GeForce RTX 2080 Ti, 22528, 7.5, 00000000:01:00.0\n";
    let n4 = parse_nvidia_smi_csv(node04_csv, |_| None);
    let n4_labels = desired_gpu_labels(&n4, true);
    assert_eq!(
        n4_labels.get(GPU_LABEL_PRODUCT).map(String::as_str),
        Some("NVIDIA-GeForce-RTX-2080-Ti")
    );
    assert_eq!(
        n4_labels.get(GPU_LABEL_ARCH).map(String::as_str),
        Some("sm_75")
    );
    assert_eq!(
        n4_labels.get(GPU_LABEL_VRAM_GIB).map(String::as_str),
        Some("22")
    );
    assert_eq!(
        n4_labels.get(GPU_LABEL_COUNT).map(String::as_str),
        Some("1")
    );
}

#[test]
fn parse_nvidia_smi_csv_ignores_malformed_lines_and_sorts() {
    let raw = "\nnot,enough\n2, GPU-b, Card B, 16384, 7.5, 00000000:02:00.0\nbad, x, y, 0, 7.0, 0:0:0\n0, GPU-a, Card A, [N/A], [N/A], [N/A]\n";
    let devs = parse_nvidia_smi_csv(raw, |_| None);
    assert_eq!(devs.len(), 2);
    assert_eq!(devs[0].index, 0);
    assert_eq!(devs[0].vram_mib, 0);
    assert_eq!(devs[0].compute_cap, "");
    assert_eq!(devs[1].index, 2);
}

#[test]
fn sanitize_k8s_label_value_respects_length_and_charset() {
    assert_eq!(
        sanitize_k8s_label_value("  NVIDIA GeForce RTX 4060 Ti  "),
        "NVIDIA-GeForce-RTX-4060-Ti"
    );
    assert_eq!(
        sanitize_k8s_label_value("---weird/name:v1!---"),
        "weird-name-v1"
    );
    let long = "A".repeat(80);
    assert_eq!(sanitize_k8s_label_value(&long).len(), K8S_LABEL_MAX_LEN);
}

#[test]
fn reconciled_gpu_labels_updates_preserves_manual_and_clears_on_drop() {
    let base_node = json!({
        "metadata": {
            "name": "node03",
            "labels": {
                "kubernetes.io/hostname": "node03",
                "init-pro.io/workload-class": "llm-inference"
            }
        }
    });
    let devs = parse_nvidia_smi_csv(
        "0, GPU-1, Tesla V100-SXM2-32GB, 32768, 7.0, 00000000:03:00.0\n",
        |_| Some(0),
    );
    let desired = desired_gpu_labels(&devs, true);
    let first = reconciled_gpu_labels(&base_node, &desired).expect("must add GPU labels");
    assert_eq!(first["kubernetes.io/hostname"], "node03");
    assert_eq!(first["init-pro.io/workload-class"], "llm-inference");
    assert_eq!(first[GPU_LABEL_PRODUCT], "Tesla-V100-SXM2-32GB");
    assert_eq!(first[GPU_LABEL_ARCH], "sm_70");
    assert_eq!(first[GPU_LABEL_VRAM_GIB], "32");
    assert_eq!(first[GPU_LABEL_COUNT], "1");

    // Steady state -> None (no CAS churn).
    let populated = json!({"metadata": {"name": "node03", "labels": first}});
    assert_eq!(reconciled_gpu_labels(&populated, &desired), None);

    // GPU drops offline (or node loses capability) -> managed labels removed, manual kept.
    let cleared = reconciled_gpu_labels(&populated, &desired_gpu_labels(&[], true))
        .expect("must clear stale GPU labels");
    assert_eq!(cleared["kubernetes.io/hostname"], "node03");
    assert_eq!(cleared["init-pro.io/workload-class"], "llm-inference");
    for key in MANAGED_GPU_LABELS {
        assert!(cleared.get(key).is_none(), "stale label {key} remained");
    }
}

#[test]
fn fake_devices_omit_arch_and_vram_labels() {
    let devs = synthesize_devices("nvidia.com/gpu", 2, true);
    assert_eq!(devs.len(), 2);
    assert_eq!(devs[0].uuid, "fake-nvidia-0");
    let labels = desired_gpu_labels(&devs, true);
    assert_eq!(labels.get(GPU_LABEL_COUNT).map(String::as_str), Some("2"));
    assert_eq!(
        labels.get(GPU_LABEL_PRODUCT).map(String::as_str),
        Some("fake-nvidia")
    );
    assert!(!labels.contains_key(GPU_LABEL_ARCH));
    assert!(!labels.contains_key(GPU_LABEL_VRAM_GIB));
}

#[test]
fn read_pci_numa_node_under_handles_positive_and_negative_one() {
    let dir = std::env::temp_dir().join(format!("init-pro-gpu-numa-{}", std::process::id()));
    let dev0 = dir.join("0000:03:00.0");
    let dev1 = dir.join("0000:01:00.0");
    std::fs::create_dir_all(&dev0).unwrap();
    std::fs::create_dir_all(&dev1).unwrap();
    std::fs::write(dev0.join("numa_node"), "0\n").unwrap();
    std::fs::write(dev1.join("numa_node"), "-1\n").unwrap();

    assert_eq!(read_pci_numa_node_under(&dir, "00000000:03:00.0"), Some(0));
    assert_eq!(read_pci_numa_node_under(&dir, "00000000:01:00.0"), None);
    assert_eq!(read_pci_numa_node_under(&dir, "../escape"), None);

    let _ = std::fs::remove_dir_all(&dir);
}
