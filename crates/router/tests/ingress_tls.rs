//! E2E test for TODO **05-4**: optional Ingress TLS/WSS termination (`--ingress-tls-listen`).
//! Proves HTTPS + COOP/COEP + strip-prefix + deny-paths 403 AND encrypted WSS (`wss://`)
//! bidirectional frames through the live built-in openrusty Router.
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use infra::Shutdown;
use router::ingress_policy::{ANN_DENY_PATHS, ANN_RESPONSE_HEADERS, ANN_STRIP_PREFIX};
use router::{IngressTlsConfig, NodePortConfig, NodePortPlane};
use rustls::pki_types::ServerName;
use serde_json::json;
use storage::{EmbeddedStorage, Key, StorageBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

async fn spawn_backend() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let target = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let hs = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSec-WebSocket-Protocol: binary\r\n\r\n";
                    if s.write_all(hs.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut f = [0u8; 128];
                    while let Ok(rn) = s.read(&mut f).await {
                        if rn == 0 {
                            break;
                        }
                        let mut out = b"wss:".to_vec();
                        out.extend_from_slice(&f[..rn]);
                        if s.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                    return;
                }
                let body = format!(r#"{{"path":"{target}"}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    addr
}

fn tls_connector_from_ca(ca_pem: &str) -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut ca_pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
}

async fn wait_tls_addr(plane: &NodePortPlane) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(a) = plane.ingress_tls_addr() {
            return a;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("ingress TLS listener did not bind");
}

#[tokio::test]
async fn ingress_tls_serves_https_policies_and_wss_upgrade() {
    let store = Arc::new(EmbeddedStorage::new());
    let backend = spawn_backend().await;

    // Multi-namespace Service + Endpoints + Ingress in `game-dhzg`!
    store
        .create(
            &Key::new("", "services", "game-dhzg", "web"),
            json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": { "name": "web", "namespace": "game-dhzg" },
                "spec": { "type": "ClusterIP", "ports": [{ "port": 80, "targetPort": backend.port() }] }
            }),
        )
        .await
        .unwrap();
    store
        .create(
            &Key::new("", "endpoints", "game-dhzg", "web"),
            json!({
                "apiVersion": "v1", "kind": "Endpoints",
                "metadata": { "name": "web", "namespace": "game-dhzg" },
                "subsets": [{ "addresses": [{ "ip": backend.ip().to_string() }], "ports": [{ "port": backend.port() }] }]
            }),
        )
        .await
        .unwrap();
    store
        .create(
            &Key::new("networking.k8s.io", "ingresses", "game-dhzg", "dhzg"),
            json!({
                "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
                "metadata": {
                    "name": "dhzg", "namespace": "game-dhzg",
                    "annotations": {
                        ANN_STRIP_PREFIX: "true",
                        ANN_RESPONSE_HEADERS: "Cross-Origin-Opener-Policy: same-origin\nCross-Origin-Embedder-Policy: require-corp",
                        ANN_DENY_PATHS: "dotfiles, *.php"
                    }
                },
                "spec": {
                    "rules": [{
                        "host": "dhzg.k3as.local",
                        "http": { "paths": [{ "path": "/dhzg", "pathType": "Prefix", "backend": { "service": { "name": "web", "port": { "number": 80 } } } }] }
                    }]
                }
            }),
        )
        .await
        .unwrap();

    let cert_dir =
        std::env::temp_dir().join(format!("k3as-router-tls-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cert_dir);
    let shutdown = Shutdown::new();
    let (resolver, reflectors) = router::supervise(store.clone(), shutdown.clone());
    let plane = router::spawn_nodeport_plane(
        resolver,
        NodePortConfig {
            ingress_listen: Some("127.0.0.1:0".parse().unwrap()),
            ingress_tls: Some(IngressTlsConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                cert_dir: cert_dir.clone(),
                sans: vec!["dhzg.k3as.local".to_string()],
            }),
            ..NodePortConfig::default()
        },
        shutdown.clone(),
    );
    let tls_addr = wait_tls_addr(&plane).await;
    let ca_pem = std::fs::read_to_string(cert_dir.join("ca.crt")).unwrap();
    let connector = tls_connector_from_ca(&ca_pem);
    let sni = ServerName::try_from("dhzg.k3as.local".to_string()).unwrap();

    // 1. HTTPS GET with CA trust verification + strip-prefix + COOP/COEP headers.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got = String::new();
    while Instant::now() < deadline {
        let tcp = TcpStream::connect(tls_addr).await.unwrap();
        let mut tls = connector.connect(sni.clone(), tcp).await.unwrap();
        tls.write_all(
            b"GET /dhzg/index.html HTTP/1.1\r\nHost: dhzg.k3as.local\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut raw = Vec::new();
        let _ = tls.read_to_end(&mut raw).await;
        let text = String::from_utf8_lossy(&raw).into_owned();
        if text.starts_with("HTTP/1.1 200") {
            got = text;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(got.contains(r#"{"path":"/index.html"}"#), "got={got}");
    assert!(
        got.to_ascii_lowercase()
            .contains("cross-origin-opener-policy: same-origin"),
        "{got}"
    );
    assert!(
        got.to_ascii_lowercase()
            .contains("cross-origin-embedder-policy: require-corp"),
        "{got}"
    );

    // 2. HTTPS deny-paths returns 403 over TLS.
    {
        let tcp = TcpStream::connect(tls_addr).await.unwrap();
        let mut tls = connector.connect(sni.clone(), tcp).await.unwrap();
        tls.write_all(
            b"GET /dhzg/.env HTTP/1.1\r\nHost: dhzg.k3as.local\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut raw = Vec::new();
        let _ = tls.read_to_end(&mut raw).await;
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.starts_with("HTTP/1.1 403"),
            "expected 403 over TLS: {text}"
        );
    }

    // 3. WSS (WebSocket over TLS) bidirectional tunnel + subprotocol.
    {
        let tcp = TcpStream::connect(tls_addr).await.unwrap();
        let mut tls = connector.connect(sni, tcp).await.unwrap();
        let hs = "GET /dhzg/ws/game HTTP/1.1\r\nHost: dhzg.k3as.local\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: binary\r\n\r\n";
        tls.write_all(hs.as_bytes()).await.unwrap();
        let mut hbuf = [0u8; 1024];
        let n = tls.read(&mut hbuf).await.unwrap();
        let hstr = String::from_utf8_lossy(&hbuf[..n]);
        assert!(hstr.starts_with("HTTP/1.1 101"), "WSS failed: {hstr}");
        assert!(
            hstr.to_ascii_lowercase()
                .contains("sec-websocket-protocol: binary"),
            "{hstr}"
        );
        tls.write_all(b"hello-wss").await.unwrap();
        let mut rbuf = [0u8; 64];
        let rn = tokio::time::timeout(Duration::from_secs(1), tls.read(&mut rbuf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&rbuf[..rn], b"wss:hello-wss");
    }

    shutdown.trigger();
    plane.drain().await;
    for h in reflectors {
        let _ = h.await;
    }
    let _ = std::fs::remove_dir_all(&cert_dir);
}
