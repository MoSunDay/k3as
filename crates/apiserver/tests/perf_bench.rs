use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use storage::{Key, RdbStorage, StorageBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
#[ignore]
async fn bench_apiserver_rbac_authz_http() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-authz-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    let store: Arc<dyn StorageBackend> =
        Arc::new(RdbStorage::open(&dir.join("rdb")).await.unwrap());

    for i in 0..40 {
        store
            .create(
                &Key::new(
                    "rbac.authorization.k8s.io",
                    "clusterroles",
                    "",
                    format!("cr-{i}"),
                ),
                json!({
                    "apiVersion": "rbac.authorization.k8s.io/v1",
                    "kind": "ClusterRole",
                    "metadata": {"name": format!("cr-{i}")},
                    "rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]
                }),
            )
            .await
            .unwrap();
        store
            .create(
                &Key::new(
                    "rbac.authorization.k8s.io",
                    "clusterrolebindings",
                    "",
                    format!("crb-{i}"),
                ),
                json!({
                    "apiVersion": "rbac.authorization.k8s.io/v1",
                    "kind": "ClusterRoleBinding",
                    "metadata": {"name": format!("crb-{i}")},
                    "subjects": [{"kind": "User", "name": format!("user-{i}")}],
                    "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": format!("cr-{i}")}
                }),
            )
            .await
            .unwrap();

        let ns = if i == 39 {
            "default".to_string()
        } else {
            format!("ns-{i}")
        };
        store
            .create(
                &Key::new(
                    "rbac.authorization.k8s.io",
                    "roles",
                    &ns,
                    format!("role-{i}"),
                ),
                json!({
                    "apiVersion": "rbac.authorization.k8s.io/v1",
                    "kind": "Role",
                    "metadata": {"name": format!("role-{i}"), "namespace": ns},
                    "rules": [{"apiGroups": [""], "resources": ["configmaps"], "verbs": ["get", "list"]}]
                }),
            )
            .await
            .unwrap();
        store
            .create(
                &Key::new(
                    "rbac.authorization.k8s.io",
                    "rolebindings",
                    &ns,
                    format!("rb-{i}"),
                ),
                json!({
                    "apiVersion": "rbac.authorization.k8s.io/v1",
                    "kind": "RoleBinding",
                    "metadata": {"name": format!("rb-{i}"), "namespace": ns},
                    "subjects": [{"kind": "User", "name": if i == 39 { "bench-user".to_string() } else { format!("other-{i}") }}],
                    "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": format!("role-{i}")}
                }),
            )
            .await
            .unwrap();
    }
    store
        .create(
            &Key::new("", "configmaps", "default", "cm-1"),
            json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"cm-1","namespace":"default"},"data":{"k":"v"}}),
        )
        .await
        .unwrap();

    let tok_file = dir.join("tokens.csv");
    std::fs::write(&tok_file, "bench-tok,bench-user,u-bench,\"devs\"\n").unwrap();
    let auth = Arc::new(apiserver::TokenAuth::load(&tok_file).unwrap());
    let mut reg = api::SchemaRegistry::with_core_v1();
    api::rbac::register(&mut reg);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bound = probe.local_addr().unwrap();
    drop(probe);

    let opts = apiserver::ServeOptions {
        auth: Some(auth),
        ..Default::default()
    };
    let srv_store = store.clone();
    let srv = tokio::spawn(async move {
        let _ = apiserver::serve(reg, srv_store, bound, bound.to_string(), opts, async move {
            let _ = rx.await;
        })
        .await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let req_bytes = format!(
        "GET /api/v1/namespaces/default/configmaps/cm-1 HTTP/1.1\r\nHost: {bound}\r\nAuthorization: Bearer bench-tok\r\nConnection: keep-alive\r\n\r\n"
    );
    let mut stream = TcpStream::connect(bound).await.unwrap();
    stream.set_nodelay(true).unwrap();

    let mut buf = [0u8; 4096];
    let n_reqs = 200usize;
    let t0 = Instant::now();
    for _ in 0..n_reqs {
        stream.write_all(req_bytes.as_bytes()).await.unwrap();
        let mut got = Vec::new();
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
                    break;
                }
            }
        }
    }
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let qps = n_reqs as f64 / (total_ms / 1000.0);

    let _ = tx.send(());
    let _ = srv.await;
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "BENCH_JSON: {{\"bench\":\"apiserver_rbac_authz\",\"reqs\":{n_reqs},\"total_ms\":{total_ms:.3},\"qps\":{qps:.1}}}"
    );
}

#[tokio::test]
#[ignore]
async fn bench_apiserver_list_300_pods() {
    let store: Arc<dyn StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
    for i in 0..300usize {
        store
            .create(
                &Key::new("", "pods", "default", format!("pod-{i:03}")),
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {
                        "name": format!("pod-{i:03}"),
                        "namespace": "default",
                        "uid": format!("uid-{i:03}"),
                        "labels": { "app": "worker", "shard": format!("s{}", i % 10), "tier": "backend" },
                        "annotations": { "init-pro.io/rootfs": "/", "k3as.io/owner": "bench" }
                    },
                    "spec": {
                        "nodeName": format!("node-{:02}", i % 20),
                        "containers": [
                            {
                                "name": "app",
                                "image": "/",
                                "command": ["/bin/run", "--port", "8080"],
                                "env": [
                                    {"name": "RUST_LOG", "value": "info"},
                                    {"name": "SHARD_ID", "value": format!("{i}")}
                                ],
                                "resources": { "requests": { "cpu": "500m", "memory": "512Mi" } }
                            }
                        ]
                    },
                    "status": {
                        "phase": "Running",
                        "podIP": format!("10.42.0.{}", (i % 250) + 1),
                        "conditions": [
                            {"type": "Ready", "status": "True"},
                            {"type": "ContainersReady", "status": "True"}
                        ]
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

    async fn http_get(stream: &mut TcpStream, req: &[u8]) -> usize {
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
                    return cl;
                }
            }
        }
    }

    let list_req = format!(
        "GET /api/v1/namespaces/default/pods HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"
    );
    let get_req = format!(
        "GET /api/v1/namespaces/default/pods/pod-000 HTTP/1.1\r\nHost: {bound}\r\nConnection: keep-alive\r\n\r\n"
    );

    // Warm up one call so any lazy cache populates fairly.
    let list_bytes = http_get(&mut stream, list_req.as_bytes()).await;
    assert!(
        list_bytes > 50_000,
        "expected full 300-pod list, got {list_bytes}B"
    );

    let list_iters = 100usize;
    let t0 = Instant::now();
    for _ in 0..list_iters {
        let len = http_get(&mut stream, list_req.as_bytes()).await;
        assert_eq!(len, list_bytes);
    }
    let list_100_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let get_iters = 500usize;
    let t1 = Instant::now();
    for _ in 0..get_iters {
        let len = http_get(&mut stream, get_req.as_bytes()).await;
        assert!(len > 200);
    }
    let get_500_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let _ = tx.send(());
    let _ = srv.await;
    println!(
        "BENCH_JSON: {{\"bench\":\"apiserver_list_300_pods\",\"list_bytes\":{list_bytes},\"list_100_ms\":{list_100_ms:.3},\"get_500_ms\":{get_500_ms:.3}}}"
    );
}
