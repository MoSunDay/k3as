use std::sync::Arc;
use std::time::Instant;

use scheduler::{default_filters, default_scores, schedule_one, Snapshot};
use serde_json::{json, Value};

#[tokio::test]
#[ignore]
async fn bench_scheduler_batch_50nodes_500pods() {
    let num_nodes = 50usize;
    let pods_per_node = 10usize;
    let pending_count = 100usize;

    let nodes: Vec<Arc<Value>> = (0..num_nodes)
        .map(|i| {
            Arc::new(json!({
                "apiVersion": "v1",
                "kind": "Node",
                "metadata": {
                    "name": format!("node-{i:03}"),
                    "labels": {
                        "kubernetes.io/hostname": format!("node-{i:03}"),
                        "zone": format!("zone-{}", i % 5),
                        "disk": if i % 2 == 0 { "nvme" } else { "ssd" }
                    }
                },
                "status": {
                    "capacity": { "cpu": "64", "memory": "128Gi" },
                    "allocatable": { "cpu": "64", "memory": "128Gi" }
                }
            }))
        })
        .collect();

    let mut existing_pods: Vec<Arc<Value>> = Vec::with_capacity(num_nodes * pods_per_node);
    for n in 0..num_nodes {
        for p in 0..pods_per_node {
            existing_pods.push(Arc::new(json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {
                    "name": format!("run-{n:03}-{p:02}"),
                    "namespace": "default",
                    "labels": { "app": format!("svc-{}", (n * pods_per_node + p) % 20) }
                },
                "spec": {
                    "nodeName": format!("node-{n:03}"),
                    "containers": [
                        {
                            "name": "main",
                            "image": "/",
                            "resources": { "requests": { "cpu": "500m", "memory": "512Mi" } }
                        },
                        {
                            "name": "sidecar",
                            "image": "/",
                            "resources": { "requests": { "cpu": "100m", "memory": "128Mi" } }
                        }
                    ]
                },
                "status": { "phase": "Running" }
            })));
        }
    }

    let pending_pods: Vec<Value> = (0..pending_count)
        .map(|i| {
            json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {
                    "name": format!("pending-{i:03}"),
                    "namespace": "default",
                    "labels": { "app": "batch-worker" }
                },
                "spec": {
                    "nodeSelector": { "disk": "nvme" },
                    "affinity": {
                        "podAntiAffinity": {
                            "requiredDuringSchedulingIgnoredDuringExecution": [{
                                "topologyKey": "kubernetes.io/hostname",
                                "labelSelector": { "matchLabels": { "app": "exclusive-none" } }
                            }],
                            "preferredDuringSchedulingIgnoredDuringExecution": [{
                                "weight": 50,
                                "podAffinityTerm": {
                                    "topologyKey": "kubernetes.io/hostname",
                                    "labelSelector": { "matchLabels": { "app": "svc-0" } }
                                }
                            }]
                        }
                    },
                    "containers": [{
                        "name": "worker",
                        "image": "/",
                        "resources": { "requests": { "cpu": "1000m", "memory": "1Gi" } }
                    }]
                }
            })
        })
        .collect();

    let filters = default_filters();
    let scores = default_scores();

    // Realistic batch: each pending pod builds/reads Snapshot and runs schedule_one.
    let t0 = Instant::now();
    let mut placed = 0usize;
    for pod in &pending_pods {
        let snap = Snapshot::build(&existing_pods, &nodes, &[]);
        let out = schedule_one(pod, &snap, &filters, &scores, None).await;
        assert!(out.node.is_some(), "pod must schedule: {out:?}");
        placed += 1;
    }
    let rebuild_each_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Also measure with a single shared Snapshot (simulating SnapshotCache hits).
    let t1 = Instant::now();
    let snap = Snapshot::build(&existing_pods, &nodes, &[]);
    for pod in &pending_pods {
        let out = schedule_one(pod, &snap, &filters, &scores, None).await;
        assert!(out.node.is_some());
    }
    let shared_snap_ms = t1.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(placed, pending_count);
    println!(
        "BENCH_JSON: {{\"bench\":\"scheduler_batch\",\"nodes\":{num_nodes},\"existing_pods\":{},\"pending_pods\":{pending_count},\"rebuild_each_ms\":{rebuild_each_ms:.3},\"shared_snap_ms\":{shared_snap_ms:.3}}}",
        existing_pods.len()
    );
}
