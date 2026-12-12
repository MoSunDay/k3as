//! TODO 02-3 integration acceptance: cluster-level GPU scheduling across
//! heterogeneous nodes (`node02` 1x8GB sm_89, `node04` 1x22GB sm_75,
//! `node03` 3x32GB sm_70) covering single/2-GPU PP placement, Pod+Llm
//! anti-oversubscription, arch/VRAM rejection, BinPack vs VramHeadroom, and
//! automatic rescheduling when a GPU workload completes.

use std::sync::Arc;
use std::time::{Duration, Instant};

use controllers::{Client, Stop, StorageClient};
use scheduler::gpu_policy::{
    GpuScoringStrategy, ANN_COMPUTE_ARCH, ANN_MIN_VRAM_MIB, GPU_LABEL_ARCH, GPU_LABEL_COUNT,
    GPU_LABEL_PRODUCT, GPU_LABEL_VRAM_GIB,
};
use scheduler::{
    default_filters, schedule_one, scheduler_scores, SchedulerConfig, SchedulerManager, Snapshot,
};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};

macro_rules! eventually {
    ($ms:expr, $cond:expr) => {{
        let deadline = Instant::now() + Duration::from_millis($ms);
        loop {
            if $cond.await {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for condition");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }};
}

fn gpu_node(name: &str, count: u64, arch: &str, product: &str, vram_mib: u64) -> Value {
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
        "apiVersion": "v1",
        "kind": "Node",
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

fn gpu_pod(name: &str, count: u64, annotations: Value) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "default", "annotations": annotations},
        "spec": {
            "containers": [{
                "name": "worker",
                "image": "pause",
                "resources": {"requests": {"nvidia.com/gpu": count.to_string()}}
            }]
        }
    })
}

#[tokio::test]
async fn heterogeneous_single_and_two_gpu_pp_placement_with_pod_llm_mix() {
    let n2 = Arc::new(gpu_node(
        "node02",
        1,
        "sm_89",
        "NVIDIA GeForce RTX 4060 Ti",
        8188,
    ));
    let n3 = Arc::new(gpu_node(
        "node03",
        3,
        "sm_70",
        "Tesla V100-SXM2-32GB",
        32768,
    ));
    let n4 = Arc::new(gpu_node(
        "node04",
        1,
        "sm_75",
        "NVIDIA GeForce RTX 2080 Ti",
        22528,
    ));
    let nodes = vec![n2.clone(), n3.clone(), n4.clone()];
    let filters = default_filters();
    let binpack = scheduler_scores(GpuScoringStrategy::BinPack);
    let headroom = scheduler_scores(GpuScoringStrategy::VramHeadroom);

    // 1. Small 1-GPU workload under BinPack picks node02 (1x8GB), keeping node03 (3x32GB) whole.
    let small = json!({"apiVersion": "init-pro.io/v1", "kind": "Llm",
        "metadata": {"name": "small-1gpu"}, "spec": {"gpu": {"count": 1}}});
    let snap0 = Snapshot::build_with_workloads(&[], &nodes, &[], &[], &[]);
    let out_bp = schedule_one(&small, &snap0, &filters, &binpack, None).await;
    assert_eq!(out_bp.node.as_deref(), Some("node02"));

    // Under VramHeadroom, same 1-GPU workload prefers node03 (32GB).
    let out_hr = schedule_one(&small, &snap0, &filters, &headroom, None).await;
    assert_eq!(out_hr.node.as_deref(), Some("node03"));

    // 2. 2-GPU PP Qwen4 workload only fits node03 (3x32GB sm_70).
    let qwen4 = json!({
        "apiVersion": "init-pro.io/v1", "kind": "Llm",
        "metadata": {"name": "qwen4"},
        "spec": {"gpu": {"count": 2, "computeArch": "sm_70", "minVramMiB": 28000}}
    });
    let out_pp = schedule_one(&qwen4, &snap0, &filters, &binpack, None).await;
    assert_eq!(out_pp.node.as_deref(), Some("node03"));

    // 3. Once qwen4 (2 GPUs) + a 1-GPU Pod are bound to node03, another sm_70 Llm is rejected.
    let mut bound_qwen4 = qwen4.clone();
    bound_qwen4["spec"]["nodeName"] = json!("node03");
    let mut bound_pod = gpu_pod("p-n3", 1, json!({}));
    bound_pod["spec"]["nodeName"] = json!("node03");
    let snap_full = Snapshot::build_with_workloads(
        &[Arc::new(bound_pod)],
        &nodes,
        &[],
        &[],
        &[Arc::new(bound_qwen4)],
    );
    let orlm2 = json!({
        "apiVersion": "init-pro.io/v1", "kind": "Llm",
        "metadata": {"name": "orlm2"},
        "spec": {"gpu": {"count": 1, "computeArch": "sm_70"}}
    });
    let out_blocked = schedule_one(&orlm2, &snap_full, &filters, &binpack, None).await;
    assert!(out_blocked.node.is_none());
    assert!(
        out_blocked.reason.contains("Insufficient nvidia.com/gpu"),
        "{}",
        out_blocked.reason
    );
    assert!(
        out_blocked.reason.contains("GpuArchMismatch"),
        "{}",
        out_blocked.reason
    );

    // 4. Terminal (Succeeded) Llm releases its 2 GPUs in the snapshot -> orlm2 immediately fits!
    let mut done_qwen4 = qwen4.clone();
    done_qwen4["spec"]["nodeName"] = json!("node03");
    done_qwen4["status"] = json!({"phase": "Succeeded"});
    let snap_freed = Snapshot::build_with_workloads(&[], &nodes, &[], &[], &[Arc::new(done_qwen4)]);
    let out_freed = schedule_one(&orlm2, &snap_freed, &filters, &binpack, None).await;
    assert_eq!(out_freed.node.as_deref(), Some("node03"));
}

#[tokio::test]
async fn live_scheduler_reschedules_gpu_pod_when_capacity_frees_without_churn() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let stop = Stop::new();
    let _handles = SchedulerManager::spawn(store.clone(), SchedulerConfig::new(), stop.clone());
    let client = StorageClient::new(store);

    // Cluster has node02 (1x8GB sm_89) and node04 (1x22GB sm_75).
    client
        .create(
            &Key::new("", "nodes", "", "node02"),
            gpu_node("node02", 1, "sm_89", "NVIDIA GeForce RTX 4060 Ti", 8188),
        )
        .await
        .unwrap();
    client
        .create(
            &Key::new("", "nodes", "", "node04"),
            gpu_node("node04", 1, "sm_75", "NVIDIA GeForce RTX 2080 Ti", 22528),
        )
        .await
        .unwrap();

    // First 16GiB-VRAM pod must land on node04 (node02 has only 8GB -> GpuVramInsufficient).
    client
        .create(
            &Key::new("", "pods", "default", "gpu-a"),
            gpu_pod("gpu-a", 1, json!({ANN_MIN_VRAM_MIB: "16384"})),
        )
        .await
        .unwrap();
    eventually!(15_000, async {
        let p = client
            .get(&Key::new("", "pods", "default", "gpu-a"))
            .await
            .unwrap()
            .unwrap();
        p.pointer("/spec/nodeName").and_then(Value::as_str) == Some("node04")
    });

    // Second sm_75 pod is blocked (node04 full, node02 wrong arch) and must quiesce cleanly.
    client
        .create(
            &Key::new("", "pods", "default", "gpu-b"),
            gpu_pod("gpu-b", 1, json!({ANN_COMPUTE_ARCH: "sm_75"})),
        )
        .await
        .unwrap();
    eventually!(15_000, async {
        let p = client
            .get(&Key::new("", "pods", "default", "gpu-b"))
            .await
            .unwrap()
            .unwrap();
        p.pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|cs| {
                cs.iter()
                    .any(|c| c.get("reason").and_then(Value::as_str) == Some("Unschedulable"))
            })
    });
    let rv_before = client
        .get(&Key::new("", "pods", "default", "gpu-b"))
        .await
        .unwrap()
        .unwrap()
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rv_after = client
        .get(&Key::new("", "pods", "default", "gpu-b"))
        .await
        .unwrap()
        .unwrap()
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert_eq!(rv_before, rv_after, "unschedulable GPU pod must quiesce");

    // Delete gpu-a -> gpu-b automatically binds to node04!
    client
        .delete(&Key::new("", "pods", "default", "gpu-a"))
        .await
        .unwrap();
    eventually!(15_000, async {
        let p = client
            .get(&Key::new("", "pods", "default", "gpu-b"))
            .await
            .unwrap()
            .unwrap();
        p.pointer("/spec/nodeName").and_then(Value::as_str) == Some("node04")
    });
}
