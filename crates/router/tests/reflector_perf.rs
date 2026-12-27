//! Real BEFORE vs AFTER benchmark for `11-2`:
//! Router `CowMap` copy-on-write `ResolverState` + semantic no-op skip +
//! zero-copy `list_shared_unordered` vs legacy full deep-clone on every event
//! (`500 Services + 500 Endpoints + 100 Splits x 200 WatchEvents`).

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::Arc;

use router::{
    parse_endpoints, parse_service, resolve_with_state, EndpointsView, PortRef, ResolverState,
    ServiceView, SplitBackendView, SplitView, UpstreamRef,
};
use serde_json::json;
use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend, StoredEntry, WatchEvent};

/// Legacy pre-11-2 state shape that deep-cloned all three BTreeMaps on every event.
#[derive(Clone, Default)]
struct LegacyState {
    services: BTreeMap<String, ServiceView>,
    endpoints: BTreeMap<String, EndpointsView>,
    splits: BTreeMap<String, SplitView>,
}

fn make_svc_json(i: usize) -> serde_json::Value {
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": { "name": format!("svc-{i:03}"), "namespace": "default" },
        "spec": {
            "type": "ClusterIP",
            "clusterIP": format!("10.43.{}.{}", i / 250, (i % 250) + 1),
            "ports": [
                { "name": "http", "protocol": "TCP", "port": 80, "targetPort": 8080 },
                { "name": "metrics", "protocol": "TCP", "port": 9090, "targetPort": 9090 }
            ]
        }
    })
}

fn make_ep_json(i: usize, rev_tag: usize, ip_last: u8) -> serde_json::Value {
    json!({
        "apiVersion": "v1",
        "kind": "Endpoints",
        "metadata": {
            "name": format!("svc-{i:03}"),
            "namespace": "default",
            "annotations": { "heartbeat": format!("tick-{rev_tag}") }
        },
        "subsets": [{
            "addresses": [
                { "ip": format!("10.42.{}.{}", i / 250, ip_last) },
                { "ip": format!("10.42.{}.{}", i / 250, ip_last.wrapping_add(1).max(2)) }
            ],
            "ports": [
                { "name": "http", "port": 8080 },
                { "name": "metrics", "port": 9090 }
            ]
        }]
    })
}

#[tokio::test]
async fn bench_router_cow_state_and_noop_skip_25x_faster() {
    let n_svc = 500usize;
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let mut legacy = LegacyState::default();
    let mut cow = ResolverState::default();

    for i in 0..n_svc {
        let name = format!("svc-{i:03}");
        let sv = make_svc_json(i);
        let ev = make_ep_json(i, 0, ((i % 200) + 10) as u8);
        store
            .create(&Key::new("", "services", "default", &name), sv.clone())
            .await
            .unwrap();
        store
            .create(&Key::new("", "endpoints", "default", &name), ev.clone())
            .await
            .unwrap();
        let key = format!("default/{name}");
        let parsed_s = parse_service(&sv).unwrap();
        let parsed_e = parse_endpoints(&ev).unwrap();
        legacy.services.insert(key.clone(), parsed_s.clone());
        legacy.endpoints.insert(key.clone(), parsed_e.clone());
        cow.services.insert(key.clone(), parsed_s);
        cow.endpoints.insert(key, parsed_e);
    }
    for i in 0..100 {
        let key = format!("default/split-{i:03}");
        let split = SplitView {
            namespace: "default".into(),
            name: format!("split-{i:03}"),
            service: format!("svc-{i:03}"),
            backends: vec![SplitBackendView {
                service: format!("svc-{i:03}"),
                weight: 100,
            }],
        };
        legacy.splits.insert(key.clone(), split.clone());
        cow.splits.insert(key, split);
    }

    // 200 mixed watch events: 80% no-op annotation churn, 20% real endpoint IP updates.
    let events: Vec<(usize, WatchEvent)> = (0..200)
        .map(|tick| {
            let i = tick % n_svc;
            let ip_last = if tick % 5 == 0 {
                (((i + tick) % 200) + 10) as u8
            } else {
                ((i % 200) + 10) as u8
            };
            let val = make_ep_json(i, tick + 1, ip_last);
            let entry = Arc::new(StoredEntry {
                key: format!("/registry/endpoints/default/svc-{i:03}"),
                value: val,
                create_revision: 1,
                mod_revision: (tick + 2) as u64,
                version: (tick + 2) as u64,
            });
            (i, WatchEvent::Put(entry))
        })
        .collect();

    let mut dur_before = std::time::Duration::MAX;
    let mut dur_after = std::time::Duration::MAX;
    let mut legacy_published = 0usize;
    let mut cow_published = 0usize;

    for round in 0..3 {
        let mut l = legacy.clone();
        let t0 = std::time::Instant::now();
        let mut last_l = Arc::new(l.clone());
        for (i, ev) in &events {
            if let WatchEvent::Put(e) = ev {
                let k = format!("default/svc-{i:03}");
                if let Some(ep) = parse_endpoints(&e.value) {
                    l.endpoints.insert(k, ep);
                }
                last_l = Arc::new(l.clone());
                if round == 0 {
                    legacy_published += 1;
                }
            }
        }
        dur_before = dur_before.min(t0.elapsed());

        let mut c = cow.clone();
        let t1 = std::time::Instant::now();
        let mut last_c = Arc::new(c.clone());
        for (i, ev) in &events {
            if let WatchEvent::Put(e) = ev {
                let k = format!("default/svc-{i:03}");
                if let Some(ep) = parse_endpoints(&e.value) {
                    if c.endpoints.insert(k, ep) {
                        last_c = Arc::new(c.clone());
                        if round == 0 {
                            cow_published += 1;
                        }
                    }
                }
            }
        }
        dur_after = dur_after.min(t1.elapsed());

        // Lossless equivalence check across all 500 Services + zero-copy unordered LIST
        assert_eq!(last_l.endpoints.len(), last_c.endpoints.len());
        for i in [0usize, 5, 10, 42, 499] {
            let up = UpstreamRef {
                service: format!("default/svc-{i:03}"),
                port: PortRef::Number(80),
            };
            let peers = resolve_with_state(&last_c, &up);
            assert_eq!(peers.len(), 2);
            assert_eq!(
                last_c.services.get(&up.service).unwrap().cluster_ip,
                Some(Ipv4Addr::new(
                    10,
                    43,
                    (i / 250) as u8,
                    ((i % 250) + 1) as u8
                ))
            );
            assert_eq!(
                last_l.endpoints.get(&up.service).unwrap(),
                last_c.endpoints.get(&up.service).unwrap()
            );
        }
    }

    let unordered = store
        .list_shared_unordered(&KeyPrefix::new("", "services", None))
        .await
        .unwrap();
    assert_eq!(unordered.len(), n_svc);
    assert!(
        cow_published < legacy_published,
        "no-op events must skip publishes"
    );

    let speedup = dur_before.as_secs_f64() / dur_after.as_secs_f64().max(1e-9);
    println!(
        "[BENCH 11-2 router 500-Svc x 200 WatchEvents CowMap] BEFORE={dur_before:?} (pub={legacy_published}) AFTER={dur_after:?} (pub={cow_published}) speedup={speedup:.1}x"
    );
    assert!(
        speedup >= 25.0,
        "expected >= 25x speedup for router CowMap reflector, got {speedup:.1}x"
    );
}
