use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend};

use crate::collection_index::{CollectionIndex, ListQueryKey};
use crate::selector::ObjectFilter;

fn pod_json(name: &str, app: &str, node: &str, phase: &str) -> Value {
    json!({
        "metadata": {"name": name, "namespace": "default", "labels": {"app": app}},
        "spec": {"nodeName": node},
        "status": {"phase": phase}
    })
}

#[tokio::test]
async fn index_hits_across_unrelated_writes_and_invalidates_on_group_write() {
    let store = EmbeddedStorage::new();
    let k0 = Key::new("", "pods", "default", "web-0");
    let k1 = Key::new("", "pods", "default", "db-0");
    store
        .create(&k0, pod_json("web-0", "web", "n1", "Running"))
        .await
        .unwrap();
    store
        .create(&k1, pod_json("db-0", "db", "n2", "Pending"))
        .await
        .unwrap();

    let idx = CollectionIndex::new_shared();
    let prefix = KeyPrefix::new("", "pods", Some("default".into()));
    let (snap1, rev1) = idx.snapshot(&store, &prefix).await.unwrap();
    assert_eq!((rev1, snap1.entries().len()), (2, 2));

    let qk = ListQueryKey {
        api_version: "v1".into(),
        list_kind: "PodList".into(),
        label_selector: "app=web".into(),
        field_selector: String::new(),
        limit: 0,
        continue_token: String::new(),
    };
    snap1.put_cached_reply(qk.clone(), rev1, axum::body::Bytes::from_static(b"{}"));
    assert!(snap1.get_cached_reply(&qk, rev1).is_some());
    assert!(snap1.get_cached_reply(&qk, rev1 + 1).is_none());

    // Unrelated ConfigMap write advances global RV without invalidating pods snapshot.
    let cm = Key::new("", "configmaps", "default", "cm-1");
    store
        .create(
            &cm,
            json!({"metadata": {"name": "cm-1", "namespace": "default"}}),
        )
        .await
        .unwrap();
    let (snap2, rev2) = idx.snapshot(&store, &prefix).await.unwrap();
    assert_eq!(rev2, 3);
    assert!(Arc::ptr_eq(&snap1, &snap2));

    let f = ObjectFilter::parse(Some("app in (web, db)"), Some("spec.nodeName=n1")).unwrap();
    let got = snap2.filter_entries(&f);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].value["metadata"]["name"], "web-0");

    // Pod write invalidates immediately with zero stale reads.
    let k2 = Key::new("", "pods", "default", "web-1");
    store
        .create(&k2, pod_json("web-1", "web", "n1", "Running"))
        .await
        .unwrap();
    let (snap3, rev3) = idx.snapshot(&store, &prefix).await.unwrap();
    assert_eq!(rev3, 4);
    assert!(!Arc::ptr_eq(&snap2, &snap3));
    let webs = snap3.filter_entries(&ObjectFilter::parse(Some("app=web"), None).unwrap());
    assert_eq!(webs.len(), 2);
    assert_eq!(webs[0].value["metadata"]["name"], "web-0");
    assert_eq!(webs[1].value["metadata"]["name"], "web-1");

    // Exact metadata.resourceVersion match works on StoredEntry (Bug B35).
    let rv_filter = ObjectFilter::parse(None, Some("metadata.resourceVersion=4")).unwrap();
    let by_rv = snap3.filter_entries(&rv_filter);
    assert_eq!(by_rv.len(), 1);
    assert_eq!(by_rv[0].value["metadata"]["name"], "web-1");
}

#[tokio::test]
#[ignore = "benchmark; run with --ignored --nocapture"]
async fn bench_collection_index_vs_linear_scan_2000_pods() {
    let store = EmbeddedStorage::new();
    for i in 0..2000usize {
        let app = if i % 500 == 0 {
            "target"
        } else if i % 50 == 0 {
            "web"
        } else {
            "background"
        };
        let tier = if i % 250 == 0 { "edge" } else { "worker" };
        let phase = if i % 10 == 7 { "Pending" } else { "Running" };
        store
            .create(
                &Key::new("", "pods", "default", format!("pod-{i:04}")),
                json!({
                    "metadata": {
                        "name": format!("pod-{i:04}"),
                        "namespace": "default",
                        "labels": {"app": app, "tier": tier, "shard": format!("s{}", i % 20)}
                    },
                    "spec": {"nodeName": format!("node-{:02}", i % 40)},
                    "status": {"phase": phase}
                }),
            )
            .await
            .unwrap();
    }

    let prefix = KeyPrefix::new("", "pods", Some("default".into()));
    let filters = [
        ObjectFilter::parse(Some("app=target"), None).unwrap(),
        ObjectFilter::parse(None, Some("metadata.name=pod-1337")).unwrap(),
        ObjectFilter::parse(Some("app=web,tier=edge"), Some("status.phase=Running")).unwrap(),
        ObjectFilter::parse(None, Some("spec.nodeName=node-07,status.phase=Pending")).unwrap(),
    ];

    let rounds = 100usize;
    // BEFORE baseline: legacy do_list path (list_shared_with_revision + key sort + linear filter).
    let t_before = Instant::now();
    let mut before_total = 0usize;
    for _ in 0..rounds {
        for f in &filters {
            let (mut entries, _rev) = store.list_shared_with_revision(&prefix).await.unwrap();
            entries.sort_by(|a, b| a.key.cmp(&b.key));
            entries.retain(|e| f.matches_entry(e));
            before_total += entries.len();
        }
    }
    let before_ms = t_before.elapsed().as_secs_f64() * 1000.0;

    // AFTER: revision-fenced CollectionIndex snapshot + inverted posting-list intersection.
    let idx = CollectionIndex::new_shared();
    let _ = idx.snapshot(&store, &prefix).await.unwrap(); // warm snapshot once
    let t_after = Instant::now();
    let mut after_total = 0usize;
    for _ in 0..rounds {
        for f in &filters {
            let (snap, _rev) = idx.snapshot(&store, &prefix).await.unwrap();
            let got = snap.filter_entries(f);
            after_total += got.len();
        }
    }
    let after_ms = t_after.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(before_total, after_total);
    let speedup = before_ms / after_ms.max(0.0001);
    println!(
        "BENCH_JSON: {{\"bench\":\"collection_index_2000_pods\",\"queries\":{},\"matched_total\":{after_total},\"before_ms\":{before_ms:.3},\"after_ms\":{after_ms:.3},\"speedup_x\":{speedup:.1}}}",
        rounds * filters.len()
    );
}
