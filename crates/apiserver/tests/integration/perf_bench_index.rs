use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use storage::{Key, StorageBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[ignore]
#[tokio::test]
async fn bench_apiserver_selector_list_500_pods() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let store: Arc<dyn StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
    for i in 0..500usize {
        let app = if i % 100 == 0 { "target" } else { "background" };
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
                        "labels": { "app": app, "shard": format!("s{}", i % 10) }
                    },
                    "spec": {
                        "nodeName": format!("node-{:02}", i % 20),
                        "containers": [{"name": "app", "image": "/", "command": ["/bin/run"]}]
                    },
                    "status": {
                        "phase": "Running",
                        "podIP": format!("10.42.{}.{}", i / 250, (i % 250) + 1)
                    }
                }),
            )
            .await
            .unwrap();
    }

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bound = probe.local_addr().unwrap();
    drop(probe);
    let srv_store = store.clone();
    let srv = tokio::spawn(async move {
        let _ = apiserver::serve(
            api::SchemaRegistry::with_core_v1(),
            srv_store,
            bound,
            bound.to_string(),
            apiserver::ServeOptions::default(),
            async move {
                let _ = rx.await;
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut stream = TcpStream::connect(bound).await.unwrap();
    stream.set_nodelay(true).unwrap();

    async fn http_get_json(stream: &mut TcpStream, req: &[u8]) -> (usize, serde_json::Value) {
        stream.write_all(req).await.unwrap();
        let mut got = Vec::with_capacity(64 * 1024);
        let mut buf = [0u8; 16384];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
            if let Some(pos) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr = std::str::from_utf8(&got[..pos]).unwrap();
                assert!(hdr.starts_with("HTTP/1.1 200"), "got {hdr}");
                let cl = hdr
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if got.len() >= pos + 4 + cl {
                    let body = &got[pos + 4..pos + 4 + cl];
                    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
                    return (cl, v);
                }
            }
        }
    }

    let req = format!(
        "GET /api/v1/namespaces/default/pods?labelSelector=app%3Dtarget HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"
    );
    let (wire_bytes, sample) = http_get_json(&mut stream, req.as_bytes()).await;
    let items_returned = sample["items"].as_array().map(|a| a.len()).unwrap_or(0);

    let iters = 100usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        let (_b, v) = http_get_json(&mut stream, req.as_bytes()).await;
        assert_eq!(v["items"].as_array().unwrap().len(), items_returned);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let _ = tx.send(());
    let _ = srv.await;
    println!(
        "BENCH_JSON: {{\"bench\":\"apiserver_selector_list_500\",\"iters\":{iters},\"items_returned\":{items_returned},\"wire_bytes\":{wire_bytes},\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}

/// Round-4 (09-1) benchmark: selective LIST over 2,000 pods using labelSelector,
/// fieldSelector, and combined selectors over keep-alive HTTP. Measures the
/// pre-index O(N log N) clone+double-sort+linear-scan cost vs revision-fenced
/// CollectionIndex O(1) snapshot + inverted posting-list lookup.
#[tokio::test]
#[ignore = "benchmark; run with --ignored --nocapture"]
async fn bench_apiserver_indexed_selector_2000_pods() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let store: Arc<dyn StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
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
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {
                        "name": format!("pod-{i:04}"),
                        "namespace": "default",
                        "uid": format!("uid-{i:04}"),
                        "labels": { "app": app, "tier": tier, "shard": format!("s{}", i % 20) }
                    },
                    "spec": {
                        "nodeName": format!("node-{:02}", i % 40),
                        "containers": [{"name": "app", "image": "/", "command": ["/bin/run"]}]
                    },
                    "status": {
                        "phase": phase,
                        "podIP": format!("10.42.{}.{}", i / 250, (i % 250) + 1)
                    }
                }),
            )
            .await
            .unwrap();
    }

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bound = probe.local_addr().unwrap();
    drop(probe);
    let srv_store = store.clone();
    let srv = tokio::spawn(async move {
        let _ = apiserver::serve(
            api::SchemaRegistry::with_core_v1(),
            srv_store,
            bound,
            bound.to_string(),
            apiserver::ServeOptions::default(),
            async move {
                let _ = rx.await;
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut stream = TcpStream::connect(bound).await.unwrap();
    stream.set_nodelay(true).unwrap();

    async fn http_get_body(stream: &mut TcpStream, req: &[u8]) -> Vec<u8> {
        stream.write_all(req).await.unwrap();
        let mut got = Vec::with_capacity(16 * 1024);
        let mut buf = [0u8; 16384];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
            if let Some(pos) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr = std::str::from_utf8(&got[..pos]).unwrap();
                assert!(hdr.starts_with("HTTP/1.1 200"), "got {hdr}");
                let cl = hdr
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if got.len() >= pos + 4 + cl {
                    return got[pos + 4..pos + 4 + cl].to_vec();
                }
            }
        }
    }

    let reqs = [
        format!("GET /api/v1/namespaces/default/pods?labelSelector=app%3Dtarget HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"),
        format!("GET /api/v1/namespaces/default/pods?fieldSelector=metadata.name%3Dpod-1337 HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"),
        format!("GET /api/v1/namespaces/default/pods?labelSelector=app%3Dweb,tier%3Dedge&fieldSelector=status.phase%3DRunning HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"),
        format!("GET /api/v1/namespaces/default/pods?fieldSelector=spec.nodeName%3Dnode-07,status.phase%3DPending HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"),
    ];
    // Warm up once and verify decoded JSON counts + exact byte lengths.
    let mut expected_counts = Vec::new();
    let mut expected_lens = Vec::new();
    for r in &reqs {
        let body = http_get_body(&mut stream, r.as_bytes()).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let cnt = v["items"].as_array().map(|a| a.len()).unwrap_or(0);
        assert!(cnt > 0, "query returned zero items unexpectedly: {r}");
        expected_counts.push(cnt);
        expected_lens.push(body.len());
    }

    let rounds = 100usize;
    let t0 = Instant::now();
    for _ in 0..rounds {
        for (r, &exp_len) in reqs.iter().zip(expected_lens.iter()) {
            let body = http_get_body(&mut stream, r.as_bytes()).await;
            assert_eq!(body.len(), exp_len);
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let total_reqs = rounds * reqs.len();

    let _ = tx.send(());
    let _ = srv.await;
    println!(
        "BENCH_JSON: {{\"bench\":\"apiserver_indexed_selector_2000\",\"total_reqs\":{total_reqs},\"counts\":{:?},\"elapsed_ms\":{elapsed_ms:.3}}}",
        expected_counts
    );
}

#[tokio::test]
#[ignore]
async fn bench_apiserver_create_500_services() {
    let store: Arc<dyn StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bound = probe.local_addr().unwrap();
    drop(probe);

    let srv_store = store.clone();
    let srv = tokio::spawn(async move {
        let _ = apiserver::serve(
            api::SchemaRegistry::with_core_v1(),
            srv_store,
            bound,
            bound.to_string(),
            apiserver::ServeOptions::default(),
            async move {
                let _ = rx.await;
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut stream = TcpStream::connect(bound).await.unwrap();
    stream.set_nodelay(true).unwrap();

    async fn http_post_json(
        stream: &mut TcpStream,
        host: std::net::SocketAddr,
        body: &[u8],
    ) -> Vec<u8> {
        let req = format!(
            "POST /api/v1/namespaces/default/services HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut got = Vec::with_capacity(4096);
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
            if let Some(pos) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr = std::str::from_utf8(&got[..pos]).unwrap();
                assert!(hdr.starts_with("HTTP/1.1 201"), "expected 201 got {hdr}");
                let cl = hdr
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if got.len() >= pos + 4 + cl {
                    return got[pos + 4..pos + 4 + cl].to_vec();
                }
            }
        }
    }

    let total = 500usize;
    let payloads: Vec<Vec<u8>> = (0..total)
        .map(|i| {
            let v = if i % 10 == 0 {
                json!({
                    "apiVersion": "v1",
                    "kind": "Service",
                    "metadata": {"name": format!("svc-np-{i}"), "namespace": "default"},
                    "spec": {"type": "NodePort", "ports": [{"port": 80, "protocol": "TCP"}]}
                })
            } else if i % 10 == 9 {
                json!({
                    "apiVersion": "v1",
                    "kind": "Service",
                    "metadata": {"name": format!("svc-hl-{i}"), "namespace": "default"},
                    "spec": {"clusterIP": "None", "ports": [{"port": 80}]}
                })
            } else {
                json!({
                    "apiVersion": "v1",
                    "kind": "Service",
                    "metadata": {"name": format!("svc-cip-{i}"), "namespace": "default"},
                    "spec": {"ports": [{"port": 80}]}
                })
            };
            serde_json::to_vec(&v).unwrap()
        })
        .collect();

    let mut seen_ips = std::collections::HashSet::new();
    let mut seen_nps = std::collections::HashSet::new();
    let t0 = Instant::now();
    for (i, payload) in payloads.iter().enumerate() {
        let resp = http_post_json(&mut stream, bound, payload).await;
        let v: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        if i % 10 == 9 {
            assert_eq!(v["spec"]["clusterIP"].as_str(), Some("None"));
        } else {
            let ip = v["spec"]["clusterIP"]
                .as_str()
                .expect("clusterIP allocated");
            assert!(seen_ips.insert(ip.to_string()), "duplicate clusterIP {ip}");
        }
        if i % 10 == 0 {
            let np = v["spec"]["ports"][0]["nodePort"]
                .as_u64()
                .expect("nodePort allocated");
            assert!(seen_nps.insert(np), "duplicate nodePort {np}");
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(seen_ips.len(), 450);
    assert_eq!(seen_nps.len(), 50);

    let _ = tx.send(());
    let _ = srv.await;
    println!(
        "BENCH_JSON: {{\"bench\":\"apiserver_create_500_services\",\"created\":{total},\"cluster_ips\":{},\"node_ports\":{},\"elapsed_ms\":{elapsed_ms:.3}}}",
        seen_ips.len(),
        seen_nps.len()
    );
}
