use std::sync::Arc;
use std::time::Instant;

use controllers::informer::ObjectStore;
use serde_json::json;
use storage::{StoredEntry, WatchEvent};

#[test]
#[ignore]
fn bench_object_store_ns_list_5000() {
    let store = ObjectStore::new();
    let namespaces = 100usize;
    let per_ns = 50usize;
    let mut rev = 0u64;
    for ns_i in 0..namespaces {
        let ns = format!("ns-{ns_i:03}");
        for pod_i in 0..per_ns {
            rev += 1;
            let name = format!("pod-{pod_i:03}");
            let entry = Arc::new(StoredEntry {
                key: format!("/registry/pods/{ns}/{name}"),
                value: json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {"name": name, "namespace": ns}
                }),
                create_revision: rev,
                mod_revision: rev,
                version: 1,
            });
            store.apply_event(&WatchEvent::Put(entry));
        }
    }
    assert_eq!(store.len(), namespaces * per_ns);

    let iters = 500usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        let items = store.list(Some("ns-042"));
        assert_eq!(items.len(), per_ns);
        assert_eq!(items[0]["metadata"]["name"], "pod-000");
        assert_eq!(items[per_ns - 1]["metadata"]["name"], "pod-049");
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "BENCH_JSON: {{\"bench\":\"object_store_ns_list_5000\",\"objects\":{},\"iters\":{iters},\"elapsed_ms\":{elapsed_ms:.3}}}",
        namespaces * per_ns
    );
}

#[test]
#[ignore]
fn bench_workflow_dag_compile_500_tasks() {
    let layers = 20usize;
    let width = 25usize; // 500 tasks total
    let mut tasks = Vec::with_capacity(layers * width);
    for l in 0..layers {
        for w in 0..width {
            let name = format!("l{l:02}-t{w:02}");
            let mut task = json!({
                "name": name,
                "template": "work",
            });
            if l > 0 {
                let d1 = format!("l{:02}-t{:02}.Succeeded", l - 1, w);
                let d2 = format!("l{:02}-t{:02}.Succeeded", l - 1, (w + 1) % width);
                let d3 = format!("l{:02}-t{:02}.Succeeded", l - 1, (w + 2) % width);
                task["depends"] = json!(format!("{d1} && {d2} && {d3}"));
            }
            tasks.push(task);
        }
    }
    let wf = json!({
        "metadata": {"name": "bench-dag-500"},
        "spec": {
            "entrypoint": "main",
            "templates": [
                {"name": "main", "dag": {"tasks": tasks}},
                {"name": "work", "container": {"image": "busybox", "command": ["/bin/true"]}},
            ],
        },
    });

    let iters = 50usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        let plan = workflow_engine::plan::build_plan(&wf).expect("valid 500-task dag");
        assert_eq!(plan.groups.len(), layers);
        assert_eq!(plan.groups[0].len(), width);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "BENCH_JSON: {{\"bench\":\"workflow_dag_compile_500\",\"tasks\":{},\"iters\":{iters},\"elapsed_ms\":{elapsed_ms:.3}}}",
        layers * width
    );
}

/// Round-4 (09-3) benchmark: GC sweep over 1,500 live objects (Pods,
/// ReplicaSets, Endpoints, Services, Deployments) backed by StorageClient +
/// real synced owner caches. Measures per-sweep Value deep-cloning (B39) and
/// steady-state 2s backstop rescanning (B40).
#[tokio::test]
#[ignore = "benchmark; run with --ignored --nocapture"]
async fn bench_gc_sweep_1500_objects() {
    use controllers::client::{Client, StorageClient};
    use controllers::controllers::{gc, gc_fence, Caches};
    use controllers::informer::Informer;
    use controllers::Stop;
    use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend};

    let raw_store = Arc::new(EmbeddedStorage::new());
    let store: Arc<dyn StorageBackend> = raw_store.clone();
    let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
    let caches = Arc::new(Caches::new());

    for i in 0..50usize {
        let dep_name = format!("dep-{i:03}");
        let dep_uid = format!("dep-uid-{i:03}");
        store
            .create(
                &Key::new("apps", "deployments", "default", &dep_name),
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": {
                        "name": dep_name,
                        "namespace": "default",
                        "uid": dep_uid,
                        "labels": {"app": format!("svc-{i:03}")}
                    },
                    "spec": {
                        "replicas": 10,
                        "selector": {"matchLabels": {"app": format!("svc-{i:03}")}},
                        "template": {
                            "metadata": {"labels": {"app": format!("svc-{i:03}")}},
                            "spec": {"containers": [{"name": "app", "image": "registry.local/app:v1"}]}
                        }
                    }
                }),
            )
            .await
            .unwrap();

        let rs_name = format!("rs-{i:03}");
        let rs_uid = format!("rs-uid-{i:03}");
        store
            .create(
                &Key::new("apps", "replicasets", "default", &rs_name),
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "ReplicaSet",
                    "metadata": {
                        "name": rs_name,
                        "namespace": "default",
                        "uid": rs_uid,
                        "ownerReferences": [{
                            "apiVersion": "apps/v1",
                            "kind": "Deployment",
                            "name": dep_name,
                            "uid": dep_uid,
                            "controller": true
                        }]
                    },
                    "spec": {
                        "replicas": 10,
                        "template": {
                            "metadata": {"labels": {"app": format!("svc-{i:03}")}},
                            "spec": {"containers": [{"name": "app", "image": "registry.local/app:v1"}]}
                        }
                    }
                }),
            )
            .await
            .unwrap();

        let svc_name = format!("svc-{i:03}");
        let svc_uid = format!("svc-uid-{i:03}");
        store
            .create(
                &Key::new("", "services", "default", &svc_name),
                json!({
                    "apiVersion": "v1",
                    "kind": "Service",
                    "metadata": {"name": svc_name, "namespace": "default", "uid": svc_uid},
                    "spec": {"clusterIP": format!("10.43.0.{}", i + 10)}
                }),
            )
            .await
            .unwrap();

        store
            .create(
                &Key::new("", "endpoints", "default", &svc_name),
                json!({
                    "apiVersion": "v1",
                    "kind": "Endpoints",
                    "metadata": {
                        "name": svc_name,
                        "namespace": "default",
                        "uid": format!("ep-uid-{i:03}"),
                        "ownerReferences": [{
                            "apiVersion": "v1",
                            "kind": "Service",
                            "name": svc_name,
                            "uid": svc_uid,
                            "controller": true
                        }]
                    },
                    "subsets": [{"addresses": [{"ip": "10.42.0.1"}], "ports": [{"port": 8080}]}]
                }),
            )
            .await
            .unwrap();
    }

    // Seed 1,300 pods (1,000 RS-owned + 300 standalone) -> 1,500 live objects total.
    for p in 0..1300usize {
        let pod_name = format!("pod-{p:04}");
        let mut meta = json!({
            "name": pod_name,
            "namespace": "default",
            "uid": format!("pod-uid-{p:04}"),
            "labels": {"app": format!("svc-{:03}", p % 50), "tier": "backend"},
            "annotations": {"k3as.io/note": "steady-state-workload-metadata-padding-0123456789"}
        });
        if p < 1000 {
            let idx = p % 50;
            meta["ownerReferences"] = json!([{
                "apiVersion": "apps/v1",
                "kind": "ReplicaSet",
                "name": format!("rs-{idx:03}"),
                "uid": format!("rs-uid-{idx:03}"),
                "controller": true
            }]);
        }
        store
            .create(
                &Key::new("", "pods", "default", &pod_name),
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": meta,
                    "spec": {
                        "nodeName": format!("node-{:02}", p % 10),
                        "containers": [{
                            "name": "app",
                            "image": "registry.local/app:v1",
                            "command": ["/bin/app", "--serve"],
                            "env": [
                                {"name": "ENV_A", "value": "val-a"},
                                {"name": "ENV_B", "value": "val-b"}
                            ]
                        }]
                    },
                    "status": {"phase": "Running", "podIP": format!("10.42.{}.{}", p / 250, (p % 250) + 1)}
                }),
            )
            .await
            .unwrap();
    }

    // Sync real owner informers so every owner cache is genuinely authoritative.
    let stop = Stop::new();
    let specs = [
        (
            KeyPrefix::new("apps", "deployments", None),
            caches.deployments.clone(),
        ),
        (
            KeyPrefix::new("apps", "replicasets", None),
            caches.replicasets.clone(),
        ),
        (
            KeyPrefix::new("", "services", None),
            caches.services.clone(),
        ),
        (
            KeyPrefix::new("apps", "statefulsets", None),
            caches.statefulsets.clone(),
        ),
        (
            KeyPrefix::new("apps", "daemonsets", None),
            caches.daemonsets.clone(),
        ),
        (
            KeyPrefix::new("argoproj.io", "workflows", None),
            caches.workflows.clone(),
        ),
        (
            KeyPrefix::new("argoproj.io", "cronworkflows", None),
            caches.cronworkflows.clone(),
        ),
    ];
    let mut handles = Vec::new();
    for (pref, obj_store) in specs {
        let c = client.clone();
        let st = stop.clone();
        handles.push(tokio::spawn(async move {
            Informer::new(pref)
                .run(c, obj_store, Arc::new(|_| {}), st)
                .await;
        }));
    }
    while !caches.is_synced() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let iters = 50usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        gc::sweep(&client, &caches).await.unwrap();
    }
    let sweep_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Warm the clean-sweep fence once, then measure 50 steady-state 2s backstop ticks.
    assert!(gc_fence::sweep_if_changed(&client, &caches).await.unwrap());
    let t1 = Instant::now();
    for _ in 0..iters {
        assert!(!gc_fence::sweep_if_changed(&client, &caches).await.unwrap());
    }
    let fenced_ms = t1.elapsed().as_secs_f64() * 1000.0;

    stop.trigger();
    for h in handles {
        let _ = h.await;
    }
    println!(
        "BENCH_JSON: {{\"bench\":\"gc_sweep_1500_objects\",\"objects\":1500,\"iters\":{iters},\"sweep_ms\":{sweep_ms:.3},\"fenced_ms\":{fenced_ms:.3}}}"
    );
}
