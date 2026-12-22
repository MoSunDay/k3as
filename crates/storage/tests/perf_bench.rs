use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use storage::{EmbeddedStorage, Key, KeyPrefix, RdbStorage, StorageBackend};

#[tokio::test]
#[ignore]
async fn bench_storage_get_and_list() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-rdb-{nanos}"));
    let rdb = Arc::new(RdbStorage::open(&dir).await.expect("open rdb"));
    let emb = Arc::new(EmbeddedStorage::new());

    let n = 300usize;
    for i in 0..n {
        let key = Key::new("", "pods", "default", format!("pod-{i:04}"));
        let val = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": format!("pod-{i:04}"),
                "namespace": "default",
                "uid": format!("uid-{i:04}"),
                "labels": {"app": "bench", "tier": "backend"}
            },
            "spec": {"nodeName": "node04", "containers": [{"name": "c", "image": "/"}]},
            "status": {"phase": "Running", "podIP": "192.168.31.159"}
        });
        rdb.create(&key, val.clone()).await.unwrap();
        emb.create(&key, val).await.unwrap();
    }

    let prefix = KeyPrefix::new("", "pods", Some("default".into()));
    let get_key = Key::new("", "pods", "default", "pod-0150");

    // RdbStorage GET x 1000
    let t0 = Instant::now();
    for _ in 0..1000 {
        let _ = rdb.get(&get_key).await.unwrap();
    }
    let rdb_get_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // RdbStorage LIST x 100
    let t0 = Instant::now();
    for _ in 0..100 {
        let items = rdb.list(&prefix).await.unwrap();
        assert_eq!(items.len(), n);
    }
    let rdb_list_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // EmbeddedStorage 16-way concurrent GET x 1000 each
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..16 {
        let s = emb.clone();
        let k = get_key.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..1000 {
                let _ = s.get(&k).await.unwrap();
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let emb_conc_get_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Zero-clone RdbStorage get_shared x 1000
    let t0 = Instant::now();
    for _ in 0..1000 {
        let _ = rdb.get_shared(&get_key).await.unwrap();
    }
    let rdb_get_shared_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Zero-clone RdbStorage list_shared_with_revision x 100
    let t0 = Instant::now();
    for _ in 0..100 {
        let (items, _rev) = rdb.list_shared_with_revision(&prefix).await.unwrap();
        assert_eq!(items.len(), n);
    }
    let rdb_list_shared_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Zero-clone EmbeddedStorage 16-way concurrent get_shared x 1000 each
    let t0 = Instant::now();
    let mut handles2 = Vec::new();
    for _ in 0..16 {
        let s = emb.clone();
        let k = get_key.clone();
        handles2.push(tokio::spawn(async move {
            for _ in 0..1000 {
                let _ = s.get_shared(&k).await.unwrap();
            }
        }));
    }
    for h in handles2 {
        h.await.unwrap();
    }
    let emb_conc_shared_ms = t0.elapsed().as_secs_f64() * 1000.0;

    drop(rdb);
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "BENCH_JSON: {{\"bench\":\"storage\",\"objects\":{n},\"rdb_get_1000_ms\":{rdb_get_ms:.3},\"rdb_list_100_ms\":{rdb_list_ms:.3},\"emb_16x1000_get_ms\":{emb_conc_get_ms:.3},\"rdb_get_shared_1000_ms\":{rdb_get_shared_ms:.3},\"rdb_list_shared_100_ms\":{rdb_list_shared_ms:.3},\"emb_16x1000_get_shared_ms\":{emb_conc_shared_ms:.3}}}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_rdb_concurrent_writes_group_commit() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-rdb-gc-{nanos}"));
    let rdb = Arc::new(RdbStorage::open(&dir).await.expect("open rdb"));

    let workers = 64usize;
    let rounds = 5usize;
    let total_writes = workers * rounds;

    // Seed 64 distinct keys so every worker executes realistic CAS updates.
    for w in 0..workers {
        let key = Key::new("", "leases", "kube-node-lease", format!("node-{w:03}"));
        let val = json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": {"name": format!("node-{w:03}"), "namespace": "kube-node-lease"},
            "spec": {"holderIdentity": format!("node-{w:03}"), "leaseTransitions": 0}
        });
        rdb.create(&key, val).await.unwrap();
    }

    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let store = Arc::clone(&rdb);
        handles.push(tokio::spawn(async move {
            let key = Key::new("", "leases", "kube-node-lease", format!("node-{w:03}"));
            let mut cur = store.get(&key).await.unwrap().unwrap().mod_revision;
            for r in 1..=rounds {
                let val = json!({
                    "apiVersion": "coordination.k8s.io/v1",
                    "kind": "Lease",
                    "metadata": {"name": format!("node-{w:03}"), "namespace": "kube-node-lease"},
                    "spec": {"holderIdentity": format!("node-{w:03}"), "leaseTransitions": r}
                });
                let updated = store.update(&key, val, Some(cur)).await.unwrap();
                cur = updated.mod_revision;
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let wps = (total_writes as f64) / (elapsed_ms / 1000.0);

    let final_rev = rdb.current_revision().await.unwrap();
    assert_eq!(final_rev, (workers + total_writes) as u64);

    drop(rdb);
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "BENCH_JSON: {{\"bench\":\"rdb_concurrent_writes\",\"workers\":{workers},\"rounds\":{rounds},\"total_writes\":{total_writes},\"elapsed_ms\":{elapsed_ms:.3},\"writes_per_sec\":{wps:.1}}}"
    );
}

#[tokio::test]
#[ignore]
async fn bench_rdb_watch_replay_hot() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-rdb-replay-{nanos}"));
    let rdb = Arc::new(RdbStorage::open(&dir).await.expect("open rdb"));

    // Populate 500 recent revisions across two prefixes (250 pods + 250 configmaps).
    for i in 0..250usize {
        let pk = Key::new("", "pods", "default", format!("pod-{i:04}"));
        let pv = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": format!("pod-{i:04}"), "namespace": "default"},
            "status": {"phase": "Running"}
        });
        rdb.create(&pk, pv).await.unwrap();

        let ck = Key::new("", "configmaps", "kube-system", format!("cm-{i:04}"));
        let cv = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": format!("cm-{i:04}"), "namespace": "kube-system"},
            "data": {"k": "v"}
        });
        rdb.create(&ck, cv).await.unwrap();
    }

    let prefix = KeyPrefix::new("", "pods", Some("default".into()));
    let iters = 200usize;
    let start_rev = 201u64; // replays revisions 201..=500 (150 pod events out of 300 log records)
    let t0 = Instant::now();
    let mut total_events = 0usize;
    for _ in 0..iters {
        let mut w = rdb.watch(&prefix, Some(start_rev)).await.unwrap();
        for _ in 0..150 {
            assert!(w.recv().await.is_some());
            total_events += 1;
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(total_events, iters * 150);

    drop(rdb);
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "BENCH_JSON: {{\"bench\":\"rdb_watch_replay_hot\",\"iters\":{iters},\"events_per_iter\":150,\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}
