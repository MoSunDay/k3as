use std::sync::Arc;
use std::time::Instant;

use serde_json::json;

#[ignore]
#[tokio::test]
async fn bench_namespace_drain_200_objects_rdb() {
    use controllers::{Client, StorageClient};
    use storage::{Key, StorageBackend};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-nsdrain-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    let store: Arc<dyn StorageBackend> =
        Arc::new(storage::RdbStorage::open(&dir.join("rdb")).await.unwrap());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));

    let ns_key = Key::new("", "namespaces", "", "drain-ns");
    let ns_entry = store
        .create(
            &ns_key,
            json!({
                "apiVersion": "v1",
                "kind": "Namespace",
                "metadata": {
                    "name": "drain-ns",
                    "deletionTimestamp": "2026-01-01T00:00:00Z",
                    "finalizers": ["kubernetes"]
                }
            }),
        )
        .await
        .unwrap();
    let mut ns_val = ns_entry.value;
    ns_val["metadata"]["resourceVersion"] = json!(ns_entry.mod_revision.to_string());

    // Seed 200 objects (100 Pods + 100 ConfigMaps) concurrently via RdbStorage WriteGroup.
    let mut seed = tokio::task::JoinSet::new();
    for i in 0..100usize {
        let st = store.clone();
        seed.spawn(async move {
            st.create(
                &Key::new("", "pods", "drain-ns", format!("pod-{i:03}")),
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {"name": format!("pod-{i:03}"), "namespace": "drain-ns", "labels": {"app": "drain"}},
                    "spec": {"containers": [{"name": "c", "image": "busybox", "env": [{"name": "K", "value": "V"}]}]}
                }),
            )
            .await
            .unwrap();
        });
        let st2 = store.clone();
        seed.spawn(async move {
            st2.create(
                &Key::new("", "configmaps", "drain-ns", format!("cm-{i:03}")),
                json!({
                    "apiVersion": "v1",
                    "kind": "ConfigMap",
                    "metadata": {"name": format!("cm-{i:03}"), "namespace": "drain-ns"},
                    "data": {"payload": "x".repeat(256)}
                }),
            )
            .await
            .unwrap();
        });
    }
    while let Some(r) = seed.join_next().await {
        r.unwrap();
    }

    // Seed an identical 200-object namespace drained sequentially in the exact
    // same RdbStorage / ZFS window for an apples-to-apples comparison.
    let mut seq_seed = tokio::task::JoinSet::new();
    for i in 0..100usize {
        let st = store.clone();
        seq_seed.spawn(async move {
            st.create(
                &Key::new("", "pods", "seq-ns", format!("pod-{i:03}")),
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {"name": format!("pod-{i:03}"), "namespace": "seq-ns"},
                    "spec": {"containers": [{"name": "c", "image": "busybox"}]}
                }),
            )
            .await
            .unwrap();
        });
        let st2 = store.clone();
        seq_seed.spawn(async move {
            st2.create(
                &Key::new("", "configmaps", "seq-ns", format!("cm-{i:03}")),
                json!({
                    "apiVersion": "v1",
                    "kind": "ConfigMap",
                    "metadata": {"name": format!("cm-{i:03}"), "namespace": "seq-ns"},
                    "data": {"payload": "x".repeat(256)}
                }),
            )
            .await
            .unwrap();
        });
    }
    while let Some(r) = seq_seed.join_next().await {
        r.unwrap();
    }

    let t_seq = Instant::now();
    for resource in ["pods", "configmaps"] {
        let objs = client
            .list(&storage::KeyPrefix::new(
                "",
                resource,
                Some("seq-ns".to_string()),
            ))
            .await
            .unwrap();
        for obj in &objs {
            let n = obj["metadata"]["name"].as_str().unwrap();
            client
                .delete(&Key::new("", resource, "seq-ns", n))
                .await
                .unwrap();
        }
    }
    let seq_ms = t_seq.elapsed().as_secs_f64() * 1000.0;

    let t0 = Instant::now();
    // Pass 1 drains all 200 objects; pass 2 verifies empty and finalizes the namespace.
    controllers::controllers::namespace::reconcile(&client, &ns_val)
        .await
        .unwrap();
    controllers::controllers::namespace::reconcile(&client, &ns_val)
        .await
        .unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    assert!(
        store.get(&ns_key).await.unwrap().is_none(),
        "namespace must be finalized"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let speedup = seq_ms / elapsed_ms.max(0.001);
    println!(
        "BENCH_JSON: {{\"bench\":\"namespace_drain_200_objects_rdb\",\"objects\":200,\"seq_ms\":{seq_ms:.3},\"elapsed_ms\":{elapsed_ms:.3},\"speedup\":{speedup:.1}}}"
    );
}

#[tokio::test]
#[ignore]
async fn bench_endpoints_reconcile_1000_pods() {
    use controllers::{Client, StorageClient};
    use storage::{EmbeddedStorage, Key, StorageBackend};
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));

    for i in 0..1000usize {
        let app = if i < 5 { "target" } else { "other" };
        store
            .create(
                &Key::new("", "pods", "default", format!("pod-{i:04}")),
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {
                        "name": format!("pod-{i:04}"),
                        "namespace": "default",
                        "uid": format!("uid-{i:04}"),
                        "labels": {"app": app, "tier": "backend", "env": "prod"},
                        "annotations": {"note": "a".repeat(256)}
                    },
                    "spec": {
                        "nodeName": format!("node-{}", i % 8),
                        "containers": [{
                            "name": "app",
                            "image": "registry.local/app:v1",
                            "ports": [{"name": "http", "containerPort": 8080}],
                            "env": [
                                {"name": "A", "value": "1234567890"},
                                {"name": "B", "value": "abcdefghij"},
                                {"name": "C", "value": "0987654321"}
                            ]
                        }]
                    },
                    "status": {
                        "phase": "Running",
                        "podIP": format!("10.42.{}.{}", (i / 250) + 1, (i % 250) + 1),
                        "conditions": [{"type": "Ready", "status": "True"}]
                    }
                }),
            )
            .await
            .unwrap();
    }

    let svc = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "target-svc", "namespace": "default", "uid": "svc-uid-1"},
        "spec": {
            "selector": {"app": "target"},
            "ports": [{"name": "http", "port": 80, "targetPort": "http", "protocol": "TCP"}]
        }
    });
    // First reconcile creates Endpoints; steady-state reconciles compare against it.
    controllers::controllers::endpoints::reconcile(&client, &svc, None)
        .await
        .unwrap();
    let existing = client
        .get(&Key::new("", "endpoints", "default", "target-svc"))
        .await
        .unwrap()
        .unwrap();

    let iters = 200usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        controllers::controllers::endpoints::reconcile(&client, &svc, Some(&existing))
            .await
            .unwrap();
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "BENCH_JSON: {{\"bench\":\"endpoints_reconcile_1000_pods\",\"pods\":1000,\"iters\":{iters},\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}
