use crate::support;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use api::SchemaRegistry;
use kubelet::{spawn, CriBackend, HttpJson, KubeletConfig};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};
use support::FakeCri;
use tokio::net::TcpListener;

fn served() -> SchemaRegistry {
    let mut reg = SchemaRegistry::with_core_v1();
    reg.register_native::<k8s_openapi::api::coordination::v1::Lease>();
    reg
}

#[tokio::test]
#[ignore]
async fn bench_kubelet_pod_coldstart_default_sync_period() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let app = apiserver::api_app(Arc::new(served()), store, "127.0.0.1:6443".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let url = format!("http://{addr}");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-kub-{nanos}"));
    // Keep DEFAULT sync_period (2s) to measure real production cold-start latency!
    let mut cfg = KubeletConfig::new(url.clone(), "bench-node", dir.clone());
    cfg.kubelet_port = 0;
    let cri: Arc<dyn CriBackend> = Arc::new(FakeCri::new());
    let shutdown = infra::Shutdown::new();
    let handles = spawn(cfg, cri, shutdown.clone());
    let client = HttpJson::parse_url(&url).unwrap();

    // Wait for initial watch + node registration to settle
    tokio::time::sleep(Duration::from_millis(250)).await;

    let mut samples_ms = Vec::new();
    for i in 0..3 {
        let name = format!("bench-pod-{i}");
        let pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": name,
                "namespace": "default",
                "annotations": {"init-pro.io/rootfs": "/"}
            },
            "spec": {
                "nodeName": "bench-node",
                "containers": [{"name": "app", "image": "/", "command": ["/bin/true"]}]
            }
        });
        let t0 = Instant::now();
        let (code, _) = client
            .post_json("/api/v1/namespaces/default/pods", &pod)
            .await
            .unwrap();
        assert_eq!(code, 201);
        loop {
            let (gc, body) = client
                .get_json(&format!("/api/v1/namespaces/default/pods/{name}"))
                .await
                .unwrap();
            if gc == 200 && body.pointer("/status/phase").and_then(Value::as_str) == Some("Running")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    shutdown.trigger();
    for h in handles {
        let _ = h.await;
    }
    let _ = std::fs::remove_dir_all(&dir);
    let avg_ms = samples_ms.iter().sum::<f64>() / samples_ms.len() as f64;
    println!(
        "BENCH_JSON: {{\"bench\":\"kubelet_coldstart\",\"samples_ms\":{samples_ms:?},\"avg_ms\":{avg_ms:.2}}}"
    );
}

#[tokio::test]
#[ignore]
async fn bench_kubelet_https_keepalive() {
    let mat = apiserver::generate_self_signed(&["127.0.0.1".to_string()]).expect("tls");
    let acc = apiserver::acceptor(&mat).expect("acceptor");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let handle = tokio::spawn(async move {
        let _ = apiserver::serve(
            SchemaRegistry::with_core_v1(),
            store,
            addr,
            addr.to_string(),
            apiserver::ServeOptions {
                tls: Some(acc),
                ..Default::default()
            },
            std::future::pending(),
        )
        .await;
    });

    let url = format!("https://127.0.0.1:{}", addr.port());
    let client = HttpJson::parse_url_with_ca(&url, Some(mat.ca_pem.as_bytes().to_vec())).unwrap();

    // Warm up until apiserver TLS listener is ready.
    for _ in 0..40 {
        if client.get_json("/api").await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let reqs = 100usize;
    let ca_bytes = mat.ca_pem.as_bytes().to_vec();
    let t_fresh = Instant::now();
    for _ in 0..reqs {
        let fresh = HttpJson::parse_url_with_ca(&url, Some(ca_bytes.clone())).unwrap();
        let (code, body) = fresh.get_json("/api").await.unwrap();
        assert_eq!(code, 200);
        assert_eq!(body["kind"], "APIVersions");
    }
    let fresh_ms = t_fresh.elapsed().as_secs_f64() * 1000.0;

    let hits_before = client.keepalive_pool_hits();
    let t0 = Instant::now();
    for _ in 0..reqs {
        let (code, body) = client.get_json("/api").await.unwrap();
        assert_eq!(code, 200);
        assert_eq!(body["kind"], "APIVersions");
    }
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let qps = reqs as f64 / (total_ms / 1000.0);
    let pool_hits = client.keepalive_pool_hits() - hits_before;
    assert_eq!(
        pool_hits, reqs,
        "all 100 HTTPS requests must reuse the pooled TLS connection"
    );
    let speedup_x = fresh_ms / total_ms;
    handle.abort();
    println!(
        "BENCH_JSON: {{\"bench\":\"kubelet_https_keepalive\",\"reqs\":{reqs},\"pool_hits\":{pool_hits},\"fresh_ms\":{fresh_ms:.3},\"total_ms\":{total_ms:.3},\"qps\":{qps:.1},\"speedup_x\":{speedup_x:.2}}}"
    );
}
