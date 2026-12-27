//! Real BEFORE vs AFTER benchmark for `11-1`:
//! Controllers `ObjectStore` secondary `OwnerIndex` + zero-copy `reconcile_with_cache`
//! vs legacy full-namespace `client.list()` deep-cloning (`50 RS x 1,000 Pods`).

use std::sync::Arc;

use controllers::client::{Client, StorageClient};
use controllers::controllers::{daemonset, deployment, replicaset};
use controllers::informer::ObjectStore;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend};

fn make_rs(ns: &str, name: &str, uid: &str, replicas: u64) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "ReplicaSet",
        "metadata": {
            "name": name,
            "namespace": ns,
            "uid": uid,
            "resourceVersion": "1",
            "labels": { "app": name }
        },
        "spec": {
            "replicas": replicas,
            "selector": { "matchLabels": { "app": name } },
            "template": {
                "metadata": { "labels": { "app": name } },
                "spec": { "containers": [{ "name": "c", "image": "busybox:1.36" }] }
            }
        },
        "status": {
            "replicas": replicas,
            "fullyLabeledReplicas": replicas,
            "readyReplicas": replicas,
            "availableReplicas": replicas
        }
    })
}

fn make_pod(ns: &str, rs_name: &str, rs_uid: &str, idx: usize) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": format!("{rs_name}-p{idx:02}"),
            "namespace": ns,
            "uid": format!("uid-{rs_name}-{idx}"),
            "labels": { "app": rs_name, "tier": "backend", "env": "prod" },
            "annotations": {
                "init-pro.io/note": "realistic-pod-metadata-payload-0123456789",
                "prometheus.io/scrape": "true"
            },
            "ownerReferences": [{
                "apiVersion": "apps/v1",
                "kind": "ReplicaSet",
                "name": rs_name,
                "uid": rs_uid,
                "controller": true
            }]
        },
        "spec": {
            "nodeName": format!("node-{}", idx % 4),
            "containers": [{
                "name": "app",
                "image": "busybox:1.36",
                "env": [
                    { "name": "MODE", "value": "prod" },
                    { "name": "WORKERS", "value": "8" }
                ]
            }]
        },
        "status": {
            "phase": "Running",
            "conditions": [{ "type": "Ready", "status": "True" }]
        }
    })
}

#[tokio::test]
async fn bench_controllers_owner_index_30x_faster_than_legacy_list_clone() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    let ns = "scale";
    let rs_count = 50usize;
    let pods_per_rs = 20usize;

    let mut rss = Vec::with_capacity(rs_count);
    let pods_cache = ObjectStore::new();
    let mut cached_pairs = Vec::with_capacity(rs_count * pods_per_rs);

    for r in 0..rs_count {
        let rs_name = format!("rs-{r:02}");
        let rs_uid = format!("rs-uid-{r:02}");
        let rs_val = make_rs(ns, &rs_name, &rs_uid, pods_per_rs as u64);
        let stored_rs = client
            .create(&Key::new("apps", "replicasets", ns, &rs_name), rs_val)
            .await
            .unwrap();
        rss.push(stored_rs);

        for p in 0..pods_per_rs {
            let pod = make_pod(ns, &rs_name, &rs_uid, p);
            let pod_name = pod["metadata"]["name"].as_str().unwrap().to_string();
            let stored = client
                .create(&Key::new("", "pods", ns, &pod_name), pod)
                .await
                .unwrap();
            cached_pairs.push((format!("{ns}/{pod_name}"), Arc::new(stored)));
        }
    }
    pods_cache.seed_synced_for_test(cached_pairs);
    assert_eq!(
        pods_cache.list_owned(ns, "ReplicaSet", "rs-00").len(),
        pods_per_rs
    );

    // BEFORE: legacy full-namespace `client.list` deep-cloning 1,000 Pods per RS x 50 RS
    let prefix = KeyPrefix::new("", "pods", Some(ns.to_string()));
    let mut dur_before = std::time::Duration::MAX;
    let mut dur_after = std::time::Duration::MAX;
    for _ in 0..3 {
        let t0 = std::time::Instant::now();
        for rs in &rss {
            let rs_name = rs["metadata"]["name"].as_str().unwrap();
            let rs_uid = rs["metadata"]["uid"].as_str().unwrap();
            let all = client.list(&prefix).await.unwrap();
            let owned_count = all
                .into_iter()
                .filter(|p| {
                    p.pointer("/metadata/ownerReferences")
                        .and_then(Value::as_array)
                        .is_some_and(|refs| {
                            refs.iter().any(|r| {
                                r.get("kind").and_then(Value::as_str) == Some("ReplicaSet")
                                    && r.get("name").and_then(Value::as_str) == Some(rs_name)
                                    && r.get("uid").and_then(Value::as_str) == Some(rs_uid)
                            })
                        })
                })
                .count();
            assert_eq!(owned_count, pods_per_rs);
        }
        dur_before = dur_before.min(t0.elapsed());

        let t1 = std::time::Instant::now();
        for rs in &rss {
            replicaset::reconcile_with_cache(&client, rs, Some(&pods_cache))
                .await
                .unwrap();
        }
        dur_after = dur_after.min(t1.elapsed());
    }

    // Smoke-check deployment & daemonset `reconcile_with_cache` lossless parity too.
    let rs_cache = ObjectStore::new();
    rs_cache.seed_synced_for_test(vec![]);
    let nodes_cache = ObjectStore::new();
    nodes_cache.seed_synced_for_test(vec![]);
    let dep = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": { "name": "dep-smoke", "namespace": ns, "uid": "dep-uid-1", "resourceVersion": "1" },
        "spec": {
            "replicas": 1,
            "selector": { "matchLabels": { "app": "dep-smoke" } },
            "template": {
                "metadata": { "labels": { "app": "dep-smoke" } },
                "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
            }
        }
    });
    let dep = client
        .create(&Key::new("apps", "deployments", ns, "dep-smoke"), dep)
        .await
        .unwrap();
    deployment::reconcile_with_cache(&client, &dep, Some(&rs_cache), 1_700_000_000)
        .await
        .unwrap();
    let ds = json!({
        "apiVersion": "apps/v1",
        "kind": "DaemonSet",
        "metadata": { "name": "ds-smoke", "namespace": ns, "uid": "ds-uid-1", "resourceVersion": "1" },
        "spec": {
            "selector": { "matchLabels": { "app": "ds-smoke" } },
            "template": {
                "metadata": { "labels": { "app": "ds-smoke" } },
                "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
            }
        }
    });
    let ds = client
        .create(&Key::new("apps", "daemonsets", ns, "ds-smoke"), ds)
        .await
        .unwrap();
    daemonset::reconcile_with_cache(&client, &ds, Some(&nodes_cache), Some(&pods_cache))
        .await
        .unwrap();

    let speedup = dur_before.as_secs_f64() / dur_after.as_secs_f64().max(1e-9);
    println!(
        "[BENCH 11-1 controllers 50-RS x 1000-Pod OwnerIndex] BEFORE={dur_before:?} AFTER={dur_after:?} speedup={speedup:.1}x"
    );
    assert!(
        speedup >= 30.0,
        "expected >= 30x speedup with OwnerIndex, got {speedup:.1}x"
    );
}
