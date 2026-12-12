//! TODO 03-4 integration acceptance:
//! 1. GC cascade deletion of a `Workflow`-owned `Llm`.
//! 2. Namespace drain & finalization removing all `Llm` objects cleanly.
//! 3. `Llm` recreate teardown-hold anti-overlap gate (waiting for GPU release +
//!    ledger retirement + clock-skew margin before unblocking / re-scheduling).
//! 4. Transparent `Workflow` -> child Pod / child Agent `Llm` endpoint injection
//!    (Router `http://llm.k3as.local/v1` and direct `Llm.status.endpoint`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use api::llm_endpoint::{
    ANNOTATION_LLM_ENDPOINT, ANNOTATION_LLM_MODEL, ANNOTATION_LLM_REF, ENV_LLM_BASE_URL,
    ENV_OPENAI_BASE_URL,
};
use controllers::{Client, ControllerManager, ManagerConfig, Stop, StorageClient};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend};

macro_rules! eventually {
    ($ms:expr, $cond:expr) => {{
        let deadline = Instant::now() + Duration::from_millis($ms);
        loop {
            if $cond.await {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for condition");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }};
}

fn llm_obj(name: &str, ns: &str, model_alias: &str, gpus: u64, expose_router: bool) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": name, "namespace": ns, "uid": format!("uid-{name}")},
        "spec": {
            "engine": "orlm",
            "gpu": {"count": gpus, "computeArch": "sm_70"},
            "models": [{"alias": model_alias, "path": format!("/opt/models/{model_alias}"), "default": true}],
            "serve": {"port": 9001, "exposeViaRouter": expose_router}
        }
    })
}

fn node_obj(name: &str, ledger_allocs: Value, released: Value) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": name},
        "status": {
            "capacity": {"nvidia.com/gpu": "3"},
            "allocatable": {"nvidia.com/gpu": "3"},
            "initProRuntime": {
                "gpuLedger": {"nvidia.com/gpu": {"allocations": ledger_allocs}},
                "released": released
            }
        }
    })
}

#[tokio::test]
async fn gc_cascades_workflow_owned_llm_and_namespace_drains_llms() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    let stop = Stop::new();
    let handles =
        ControllerManager::spawn_with(store.clone(), stop.clone(), ManagerConfig::default());

    // 1. Create a Workflow owner + controller-owned Llm dependent.
    let wf_key = Key::new("argoproj.io", "workflows", "default", "wf-llm");
    let wf = client
        .create(
            &wf_key,
            json!({
                "apiVersion": "argoproj.io/v1alpha1",
                "kind": "Workflow",
                "metadata": {"name": "wf-llm", "namespace": "default", "uid": "wf-uid-1"},
                "spec": {"entrypoint": "main", "templates": [{"name": "main", "container": {"image": "busybox"}}]}
            }),
        )
        .await
        .unwrap();
    let wf_uid = wf["metadata"]["uid"].as_str().unwrap().to_string();

    let mut owned_llm = llm_obj("ephemeral-llm", "default", "qwen4", 1, true);
    owned_llm["metadata"]["ownerReferences"] = json!([{
        "apiVersion": "argoproj.io/v1alpha1",
        "kind": "Workflow",
        "name": "wf-llm",
        "uid": wf_uid,
        "controller": true
    }]);
    let llm_key = Key::new("init-pro.io", "llms", "default", "ephemeral-llm");
    client.create(&llm_key, owned_llm).await.unwrap();

    // Give informers a brief moment to sync, then delete the owning Workflow -> GC sweeps Llm.
    tokio::time::sleep(Duration::from_millis(150)).await;
    client.delete(&wf_key).await.unwrap();
    eventually!(5000, async {
        client.get(&llm_key).await.unwrap().is_none()
    });

    // 2. Terminating Namespace must drain all Llm objects before finalizing.
    let ns_key = Key::new("", "namespaces", "", "ai-ephemeral");
    let ns_llm_key = Key::new("init-pro.io", "llms", "ai-ephemeral", "ns-qwen");
    client
        .create(
            &ns_llm_key,
            llm_obj("ns-qwen", "ai-ephemeral", "qwen4", 1, true),
        )
        .await
        .unwrap();
    client
        .create(
            &ns_key,
            json!({
                "apiVersion": "v1",
                "kind": "Namespace",
                "metadata": {
                    "name": "ai-ephemeral",
                    "deletionTimestamp": "2026-12-12T00:00:00Z",
                    "finalizers": ["kubernetes"]
                }
            }),
        )
        .await
        .unwrap();

    eventually!(5000, async {
        client.get(&ns_llm_key).await.unwrap().is_none()
            && client.get(&ns_key).await.unwrap().is_none()
    });

    stop.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }
}

#[tokio::test]
async fn llm_recreate_teardown_hold_blocks_until_gpu_release_and_ledger_clear() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    let stop = Stop::new();
    let handles =
        ControllerManager::spawn_with(store.clone(), stop.clone(), ManagerConfig::default());

    let node_key = Key::new("", "nodes", "", "node03");
    let key = Key::new("init-pro.io", "llms", "default", "qwen4");

    // Seed node03 with an active GPU lease for `llm:uid-qwen4`.
    client
        .create(
            &node_key,
            node_obj("node03", json!({"llm:uid-qwen4": [0, 1]}), json!([])),
        )
        .await
        .unwrap();

    let mut initial = llm_obj("qwen4", "default", "qwen4", 2, true);
    initial["spec"]["nodeName"] = json!("node03");
    initial["status"] = json!({"phase": "Ready", "nodeName": "node03", "allocatedGpus": [0, 1]});
    client.create(&key, initial).await.unwrap();

    // Wait for baseline fingerprint stamp.
    eventually!(3000, async {
        client
            .get(&key)
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/metadata/annotations/init-pro.io~1llm-applied-fingerprint")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .is_some()
    });

    // Update model & GPU count (2 -> 3 GPUs) -> must enter TeardownHold=True!
    let mut updated = client.get(&key).await.unwrap().unwrap();
    let rev = updated["metadata"]["resourceVersion"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok());
    updated["spec"]["gpu"]["count"] = json!(3);
    updated["spec"]["models"] =
        json!([{"alias": "qwen4-next", "path": "/opt/models/qwen4-next", "default": true}]);
    client.update(&key, updated, rev).await.unwrap();

    eventually!(3000, async {
        client
            .get(&key)
            .await
            .unwrap()
            .and_then(|v| {
                v.pointer("/metadata/annotations/init-pro.io~1teardown-pending")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .is_some()
    });

    // Still blocked while allocatedGpus is non-empty & ledger holds `llm:uid-qwen4`.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mid = client.get(&key).await.unwrap().unwrap();
    assert_eq!(
        mid["spec"]["nodeName"], "node03",
        "must not unbind before release"
    );
    assert!(mid
        .pointer("/metadata/annotations/init-pro.io~1teardown-since")
        .is_some());

    // Simulate kubelet stopping old ORLM: clear allocatedGpus, retire ledger entry,
    // and post a release ack strictly after `teardown-since + 60s` margin.
    let mut clear_gpu = client.get(&key).await.unwrap().unwrap();
    let rev = clear_gpu["metadata"]["resourceVersion"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok());
    clear_gpu["status"]["allocatedGpus"] = json!([]);
    client.update(&key, clear_gpu, rev).await.unwrap();

    let node_cur = client.get(&node_key).await.unwrap().unwrap();
    let nrev = node_cur["metadata"]["resourceVersion"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok());
    client
        .update(
            &node_key,
            node_obj(
                "node03",
                json!({}),
                json!([{"podUID": "llm:uid-qwen4", "at": "2099-01-01T00:00:00Z", "reason": "recreate"}]),
            ),
            nrev,
        )
        .await
        .unwrap();

    // Hold completes: teardown annotations cleared & spec.nodeName unbound for rescheduling (2 -> 3 GPUs).
    eventually!(5000, async {
        let cur = client.get(&key).await.unwrap().unwrap();
        cur.pointer("/metadata/annotations/init-pro.io~1teardown-pending")
            .is_none()
            && cur.pointer("/spec/nodeName").is_none()
    });

    stop.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }
}

#[tokio::test]
async fn workflow_with_llm_ref_injects_router_endpoint_into_child_pods() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    let stop = Stop::new();
    let handles =
        ControllerManager::spawn_with(store.clone(), stop.clone(), ManagerConfig::default());

    // Seed a Router-exposed Llm.
    client
        .create(
            &Key::new("init-pro.io", "llms", "default", "qwen4"),
            llm_obj("qwen4", "default", "qwen4", 2, true),
        )
        .await
        .unwrap();

    // Create a Workflow referencing `init-pro.io/llm-ref: qwen4`.
    client
        .create(
            &Key::new("argoproj.io", "workflows", "default", "infer-wf"),
            json!({
                "apiVersion": "argoproj.io/v1alpha1",
                "kind": "Workflow",
                "metadata": {
                    "name": "infer-wf",
                    "namespace": "default",
                    "annotations": {ANNOTATION_LLM_REF: "qwen4"}
                },
                "spec": {
                    "entrypoint": "call-llm",
                    "templates": [{
                        "name": "call-llm",
                        "container": {"image": "alpine:3", "command": ["sh", "-c", "echo ok"]}
                    }]
                }
            }),
        )
        .await
        .unwrap();

    eventually!(5000, async {
        let pods = client
            .list(&KeyPrefix::new("", "pods", Some("default".into())))
            .await
            .unwrap();
        !pods.is_empty()
    });
    let pods = client
        .list(&KeyPrefix::new("", "pods", Some("default".into())))
        .await
        .unwrap();
    let pod = &pods[0];
    assert_eq!(
        pod.pointer(&format!(
            "/metadata/annotations/{}",
            ANNOTATION_LLM_ENDPOINT.replace('/', "~1")
        ))
        .and_then(Value::as_str),
        Some("http://llm.k3as.local/v1")
    );
    assert_eq!(
        pod.pointer(&format!(
            "/metadata/annotations/{}",
            ANNOTATION_LLM_MODEL.replace('/', "~1")
        ))
        .and_then(Value::as_str),
        Some("qwen4")
    );
    let envs = pod
        .pointer("/spec/containers/0/env")
        .unwrap()
        .as_array()
        .unwrap();
    assert!(envs
        .iter()
        .any(|e| e["name"] == ENV_OPENAI_BASE_URL && e["value"] == "http://llm.k3as.local/v1"));
    assert!(envs
        .iter()
        .any(|e| e["name"] == ENV_LLM_BASE_URL && e["value"] == "http://llm.k3as.local/v1"));

    stop.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }
}
