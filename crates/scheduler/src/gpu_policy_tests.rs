use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::plugin::{NodeInfo, Score, Snapshot};

fn make_gpu_node(name: &str, count: u64, arch: &str, product: &str, vram_mib: u64) -> Value {
    let gpus: Vec<Value> = (0..count)
        .map(|i| {
            json!({
                "index": i,
                "vendor": "nvidia",
                "resource": "nvidia.com/gpu",
                "uuid": format!("GPU-{name}-{i}"),
                "product": product,
                "vramMib": vram_mib,
                "computeCap": arch,
                "pciBusId": format!("0000:0{}:00.0", i + 1)
            })
        })
        .collect();
    json!({
        "metadata": {
            "name": name,
            "labels": {
                "kubernetes.io/hostname": name,
                GPU_LABEL_COUNT: count.to_string(),
                GPU_LABEL_ARCH: arch,
                GPU_LABEL_PRODUCT: product.replace(' ', "-"),
                GPU_LABEL_VRAM_GIB: ((vram_mib + 512) / 1024).to_string()
            }
        },
        "status": {
            "capacity": {"cpu": "4", "memory": "8Gi", "nvidia.com/gpu": count.to_string()},
            "allocatable": {"cpu": "4", "memory": "8Gi", "nvidia.com/gpu": count.to_string()},
            "initProRuntime": {"gpus": gpus, "gpuLedger": {}, "released": []}
        }
    })
}

fn gpu_pod(name: &str, count: &str, node: Option<&str>, annotations: Value) -> Value {
    let mut spec = json!({
        "containers": [{
            "name": "c",
            "resources": {"requests": {"nvidia.com/gpu": count}}
        }]
    });
    if let Some(n) = node {
        spec["nodeName"] = json!(n);
    }
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "default", "annotations": annotations},
        "spec": spec
    })
}

fn llm_obj(
    name: &str,
    count: u64,
    node: Option<&str>,
    arch: Option<&str>,
    min_vram_mib: Option<u64>,
    product: Option<&str>,
) -> Value {
    let mut gpu = json!({"count": count, "resource": "nvidia.com/gpu"});
    if let Some(a) = arch {
        gpu["computeArch"] = json!(a);
    }
    if let Some(m) = min_vram_mib {
        gpu["minVramMiB"] = json!(m);
    }
    if let Some(p) = product {
        gpu["product"] = json!(p);
    }
    let mut spec = json!({"gpu": gpu});
    if let Some(n) = node {
        spec["nodeName"] = json!(n);
    }
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": name, "namespace": "default"},
        "spec": spec
    })
}

#[test]
fn extracts_requirements_from_both_pod_and_llm() {
    let p = gpu_pod(
        "p1",
        "1",
        None,
        json!({
            ANN_COMPUTE_ARCH: "7.5",
            ANN_MIN_VRAM_GIB: "16",
            ANN_GPU_PRODUCT: "RTX 2080 Ti"
        }),
    );
    let r = extract_gpu_requirements(&p);
    assert_eq!(r.count, 1);
    assert_eq!(r.compute_arch.as_deref(), Some("sm_75"));
    assert_eq!(r.min_vram_mib, Some(16 * 1024));
    assert_eq!(r.gpu_product.as_deref(), Some("RTX 2080 Ti"));

    let l = llm_obj("qwen4", 2, None, Some("sm_70"), Some(28000), Some("V100"));
    let lr = extract_gpu_requirements(&l);
    assert_eq!(lr.count, 2);
    assert_eq!(lr.compute_arch.as_deref(), Some("sm_70"));
    assert_eq!(lr.min_vram_mib, Some(28000));
    assert_eq!(lr.gpu_product.as_deref(), Some("V100"));
}

#[test]
fn mixed_pod_and_llm_accounting_prevents_oversubscription() {
    let n3 = Arc::new(make_gpu_node(
        "node03",
        3,
        "sm_70",
        "Tesla V100-SXM2-32GB",
        32768,
    ));
    let bound_llm = Arc::new(llm_obj(
        "qwen4",
        2,
        Some("node03"),
        Some("sm_70"),
        None,
        None,
    ));
    let bound_pod = Arc::new(gpu_pod("worker", "1", Some("node03"), json!({})));
    let snap = Snapshot::build_with_workloads(&[bound_pod], &[n3], &[], &[], &[bound_llm]);
    let info = snap.node("node03").unwrap();

    assert_eq!(resources::node_requested(info, "nvidia.com/gpu"), 3.0);

    // 4th GPU request (whether Pod or Llm) must reject with Insufficient nvidia.com/gpu.
    let next_pod = gpu_pod("p2", "1", None, json!({}));
    let err = gpu_topology_fit_reason(&next_pod, info).unwrap();
    assert!(err.contains("Insufficient nvidia.com/gpu"), "{err}");

    let next_llm = llm_obj("orlm2", 1, None, Some("sm_70"), None, None);
    let err2 = gpu_topology_fit_reason(&next_llm, info).unwrap();
    assert!(err2.contains("Insufficient nvidia.com/gpu"), "{err2}");
}

#[test]
fn arch_vram_and_product_filters_emit_actionable_reasons() {
    let n2 = NodeInfo {
        node: Arc::new(make_gpu_node(
            "node02",
            1,
            "sm_89",
            "NVIDIA GeForce RTX 4060 Ti",
            8188,
        )),
        pods: vec![],
        llms: vec![],
    };
    let n3 = NodeInfo {
        node: Arc::new(make_gpu_node(
            "node03",
            3,
            "sm_70",
            "Tesla V100-SXM2-32GB",
            32768,
        )),
        pods: vec![],
        llms: vec![],
    };
    let n4 = NodeInfo {
        node: Arc::new(make_gpu_node(
            "node04",
            1,
            "sm_75",
            "NVIDIA GeForce RTX 2080 Ti",
            22528,
        )),
        pods: vec![],
        llms: vec![],
    };

    let want_v100 = llm_obj("qwen4", 1, None, Some("sm_70"), Some(24576), Some("V100"));
    assert!(gpu_topology_fit_reason(&want_v100, &n3).is_none());
    assert!(gpu_topology_fit_reason(&want_v100, &n2)
        .unwrap()
        .starts_with("GpuArchMismatch"));
    assert!(gpu_topology_fit_reason(&want_v100, &n4)
        .unwrap()
        .starts_with("GpuArchMismatch"));

    let want_big_vram = llm_obj("big", 1, None, None, Some(24576), None);
    assert!(gpu_topology_fit_reason(&want_big_vram, &n3).is_none());
    assert!(gpu_topology_fit_reason(&want_big_vram, &n4)
        .unwrap()
        .starts_with("GpuVramInsufficient"));
    assert!(gpu_topology_fit_reason(&want_big_vram, &n2)
        .unwrap()
        .starts_with("GpuVramInsufficient"));

    let want_2080 = llm_obj("t2080", 1, None, None, None, Some("RTX 2080 Ti"));
    assert!(gpu_topology_fit_reason(&want_2080, &n4).is_none());
    assert!(gpu_topology_fit_reason(&want_2080, &n2)
        .unwrap()
        .starts_with("GpuProductMismatch"));
}

#[test]
fn binpack_protects_multi_gpu_node_while_vram_headroom_prefers_32gb() {
    let snap = Snapshot::default();
    let n2 = NodeInfo {
        node: Arc::new(make_gpu_node(
            "node02",
            1,
            "sm_89",
            "NVIDIA GeForce RTX 4060 Ti",
            8188,
        )),
        pods: vec![],
        llms: vec![],
    };
    let n4 = NodeInfo {
        node: Arc::new(make_gpu_node(
            "node04",
            1,
            "sm_75",
            "NVIDIA GeForce RTX 2080 Ti",
            22528,
        )),
        pods: vec![],
        llms: vec![],
    };
    let n3 = NodeInfo {
        node: Arc::new(make_gpu_node(
            "node03",
            3,
            "sm_70",
            "Tesla V100-SXM2-32GB",
            32768,
        )),
        pods: vec![],
        llms: vec![],
    };
    let one_gpu = llm_obj("small", 1, None, None, None, None);

    let binpack = GpuTopologyScore::new(GpuScoringStrategy::BinPack);
    let s2 = binpack.score(&one_gpu, &n2, &snap);
    let s4 = binpack.score(&one_gpu, &n4, &snap);
    let s3 = binpack.score(&one_gpu, &n3, &snap);
    assert!(
        s2 > s4 && s4 > s3,
        "BinPack expected n2({s2}) > n4({s4}) > n3({s3})"
    );

    let headroom = GpuTopologyScore::new(GpuScoringStrategy::VramHeadroom);
    let h2 = headroom.score(&one_gpu, &n2, &snap);
    let h4 = headroom.score(&one_gpu, &n4, &snap);
    let h3 = headroom.score(&one_gpu, &n3, &snap);
    assert!(
        h3 > h4 && h4 > h2,
        "VramHeadroom expected n3({h3}) > n4({h4}) > n2({h2})"
    );

    // Non-GPU pod gets flat 0 under both strategies (no CPU scheduling distortion).
    let cpu_pod = json!({"spec": {"containers": [{"name": "c"}]}});
    assert_eq!(binpack.score(&cpu_pod, &n3, &snap), 0);
    assert_eq!(headroom.score(&cpu_pod, &n3, &snap), 0);
}

#[test]
fn label_fallback_works_when_init_pro_runtime_gpus_absent() {
    let label_only = json!({
        "metadata": {
            "name": "n-lbl",
            "labels": {
                GPU_LABEL_ARCH: "sm_89",
                GPU_LABEL_PRODUCT: "RTX-4060-Ti",
                GPU_LABEL_VRAM_GIB: "8",
                GPU_LABEL_COUNT: "1"
            }
        },
        "status": {"allocatable": {"nvidia.com/gpu": "1"}}
    });
    let info = NodeInfo {
        node: Arc::new(label_only),
        pods: vec![],
        llms: vec![],
    };
    let ok = llm_obj("s", 1, None, Some("sm_89"), Some(8192), Some("4060"));
    assert!(gpu_topology_fit_reason(&ok, &info).is_none());
    let too_big = llm_obj("b", 1, None, Some("sm_89"), Some(16384), None);
    assert!(gpu_topology_fit_reason(&too_big, &info)
        .unwrap()
        .starts_with("GpuVramInsufficient"));
}

#[test]
fn multi_gpu_kubelet_allocatable_is_not_double_subtracted_and_honors_teardown_hold() {
    let mut n3 = make_gpu_node("node03", 3, "sm_70", "Tesla V100-SXM2-32GB", 32768);
    n3["status"]["allocatable"]["nvidia.com/gpu"] = json!("1");
    let bound_pp2 = Arc::new(gpu_pod("pp2", "2", Some("node03"), json!({})));
    let info = NodeInfo {
        node: Arc::new(n3.clone()),
        pods: vec![bound_pp2.clone()],
        llms: vec![],
    };
    let third = gpu_pod("p3", "1", None, json!({}));
    assert!(gpu_topology_fit_reason(&third, &info).is_none());

    let mut n3_hold = n3;
    n3_hold["status"]["allocatable"]["nvidia.com/gpu"] = json!("0");
    let info_hold = NodeInfo {
        node: Arc::new(n3_hold),
        pods: vec![bound_pp2],
        llms: vec![],
    };
    let err = gpu_topology_fit_reason(&third, &info_hold).unwrap();
    assert!(err.contains("Insufficient nvidia.com/gpu"), "{err}");
}
