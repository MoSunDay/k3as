//! TODO 03-3 integration acceptance: `init-pro.io/v1 Llm` scheduling loop,
//! GPU-aware placement onto heterogeneous nodes (`node02` 1x8GB sm_89,
//! `node04` 1x22GB sm_75, `node03` 3x32GB sm_70 tainted `llm-inference`),
//! `Unschedulable` condition + silent RV (zero hot-loop), and immediate
//! re-enqueue & binding on `Llm` / `Pod` release.

use std::sync::Arc;
use std::time::{Duration, Instant};

use controllers::{Client, Stop, StorageClient};
use scheduler::gpu_policy::{
    GPU_LABEL_ARCH, GPU_LABEL_COUNT, GPU_LABEL_PRODUCT, GPU_LABEL_VRAM_GIB,
};
use scheduler::{SchedulerConfig, SchedulerManager};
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

fn gpu_node(
    name: &str,
    count: u64,
    arch: &str,
    product: &str,
    vram_mib: u64,
    tainted_llm: bool,
) -> Value {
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
    let mut node = json!({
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
            "capacity": {"cpu": "16", "memory": "128Gi", "nvidia.com/gpu": count.to_string()},
            "allocatable": {"cpu": "16", "memory": "128Gi", "nvidia.com/gpu": count.to_string()},
            "initProRuntime": {"gpus": gpus, "gpuLedger": {}, "released": []}
        }
    });
    if tainted_llm {
        node["metadata"]["labels"]["init-pro.io/workload-class"] = json!("llm-inference");
        node["spec"] = json!({
            "taints": [{
                "key": "init-pro.io/workload",
                "value": "llm-inference",
                "effect": "NoSchedule"
            }]
        });
    }
    node
}

fn llm_manifest(
    name: &str,
    gpus: u64,
    arch: Option<&str>,
    min_vram_mib: Option<u64>,
    tolerate_llm_taint: bool,
) -> Value {
    let mut gpu = json!({"count": gpus});
    if let Some(a) = arch {
        gpu["computeArch"] = json!(a);
    }
    if let Some(v) = min_vram_mib {
        gpu["minVramMiB"] = json!(v);
    }
    let tolerations = if tolerate_llm_taint {
        json!([{
            "key": "init-pro.io/workload",
            "operator": "Equal",
            "value": "llm-inference",
            "effect": "NoSchedule"
        }])
    } else {
        json!([])
    };
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {
            "engine": "orlm",
            "tolerations": tolerations,
            "gpu": gpu,
            "models": [
                {"alias": "qwen4", "path": "/opt/models/Qwen4-35B-A3B-FP8", "default": true},
                {"alias": "qwen38", "path": "/opt/models/Qwen3.8-27B-FP8"}
            ]
        }
    })
}

fn gpu_pod(name: &str, gpus: u64, node_selector: Value) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {
            "nodeSelector": node_selector,
            "containers": [{
                "name": "worker",
                "image": "pause",
                "resources": {"requests": {"nvidia.com/gpu": gpus.to_string()}}
            }]
        }
    })
}

fn llm_key(name: &str) -> Key {
    Key::new("init-pro.io", "llms", "default", name)
}

async fn seed_three_node_cluster(client: &Arc<dyn Client>) {
    for node in [
        gpu_node("node02", 1, "sm_89", "RTX 4060 Ti", 8192, false),
        gpu_node("node03", 3, "sm_70", "Tesla V100-SXM2-32GB", 32768, true),
        gpu_node("node04", 1, "sm_75", "RTX 2080 Ti", 22528, false),
    ] {
        let name = node["metadata"]["name"].as_str().unwrap();
        client
            .create(&Key::new("", "nodes", "", name), node)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn multi_model_two_gpu_llm_lands_on_node03_unschedulable_quiesces_and_requeues_on_release() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    seed_three_node_cluster(&client).await;

    let stop = Stop::new();
    let handles = SchedulerManager::spawn(store.clone(), SchedulerConfig::new(), stop.clone());

    // 1. Multi-model 2-GPU Llm (sm_70, 28GiB) -> automatically binds to node03 with Scheduled=True.
    client
        .create(
            &llm_key("qwen4"),
            llm_manifest("qwen4", 2, Some("sm_70"), Some(28672), true),
        )
        .await
        .unwrap();

    eventually!(3000, async {
        client
            .get(&llm_key("qwen4"))
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/spec/nodeName")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("node03")
    });
    let qwen4 = client.get(&llm_key("qwen4")).await.unwrap().unwrap();
    assert_eq!(
        qwen4
            .pointer("/status/conditions/0/type")
            .and_then(Value::as_str),
        Some("Scheduled")
    );
    assert_eq!(
        qwen4
            .pointer("/status/conditions/0/status")
            .and_then(Value::as_str),
        Some("True")
    );

    // 2. Fill the 3rd GPU on node03 with a 1-GPU Llm (`coder`).
    client
        .create(
            &llm_key("coder"),
            llm_manifest("coder", 1, Some("sm_70"), None, true),
        )
        .await
        .unwrap();
    eventually!(3000, async {
        client
            .get(&llm_key("coder"))
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/spec/nodeName")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("node03")
    });

    // 3. Submit another 1-GPU sm_70 Llm (`waiting`) when all 3 V100s are occupied:
    //    must be marked Scheduled=False (Unschedulable) and resourceVersion must quiesce.
    client
        .create(
            &llm_key("waiting"),
            llm_manifest("waiting", 1, Some("sm_70"), None, true),
        )
        .await
        .unwrap();
    eventually!(3000, async {
        client
            .get(&llm_key("waiting"))
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/status/conditions/0/reason")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("Unschedulable")
    });
    let rv_before = store
        .get(&llm_key("waiting"))
        .await
        .unwrap()
        .unwrap()
        .mod_revision;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rv_after = store
        .get(&llm_key("waiting"))
        .await
        .unwrap()
        .unwrap()
        .mod_revision;
    assert_eq!(
        rv_before, rv_after,
        "Unschedulable Llm must stay RV-silent (no hot-loop)"
    );

    // 4. Delete the 1-GPU `coder` Llm -> informer fan-out immediately wakes `waiting`
    //    (well before the 30s backstop) and binds it to node03.
    client.delete(&llm_key("coder")).await.unwrap();
    eventually!(3000, async {
        client
            .get(&llm_key("waiting"))
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/spec/nodeName")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("node03")
    });

    stop.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }
}

#[tokio::test]
async fn pod_gpu_release_immediately_wakes_and_binds_waiting_llm() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    seed_three_node_cluster(&client).await;

    let stop = Stop::new();
    let handles = SchedulerManager::spawn(store.clone(), SchedulerConfig::new(), stop.clone());

    // 1. Occupy node04's single 22GB sm_75 GPU with a GPU Pod.
    let pod_key = Key::new("", "pods", "default", "gpu-holder");
    client
        .create(
            &pod_key,
            gpu_pod("gpu-holder", 1, json!({"kubernetes.io/hostname": "node04"})),
        )
        .await
        .unwrap();
    eventually!(3000, async {
        client
            .get(&pod_key)
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/spec/nodeName")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("node04")
    });

    // 2. Submit a 1-GPU sm_75 Llm -> must wait as Unschedulable because Pod holds node04 GPU.
    client
        .create(
            &llm_key("edge-llm"),
            llm_manifest("edge-llm", 1, Some("sm_75"), Some(16384), false),
        )
        .await
        .unwrap();
    eventually!(3000, async {
        client
            .get(&llm_key("edge-llm"))
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/status/conditions/0/reason")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("Unschedulable")
    });

    // 3. Delete the GPU Pod -> Pod delete fan-out immediately wakes & binds `edge-llm` to node04.
    client.delete(&pod_key).await.unwrap();
    eventually!(3000, async {
        client
            .get(&llm_key("edge-llm"))
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/spec/nodeName")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("node04")
    });

    // 4. Conversely, submitting another GPU Pod targeting node04 must NOT oversubscribe
    //    the GPU now held by `edge-llm`.
    let pod2_key = Key::new("", "pods", "default", "gpu-blocked");
    client
        .create(
            &pod2_key,
            gpu_pod(
                "gpu-blocked",
                1,
                json!({"kubernetes.io/hostname": "node04"}),
            ),
        )
        .await
        .unwrap();
    eventually!(3000, async {
        client
            .get(&pod2_key)
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/status/conditions/0/reason")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("Unschedulable")
    });

    stop.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }
}
