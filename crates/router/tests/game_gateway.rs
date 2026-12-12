//! E2E acceptance for TODO **05-3** (game gateway Router capabilities):
//! WebSocket bidirectional tunnel + subprotocol + sliding idle timeout,
//! `strip-prefix`, `response-headers` (COOP/COEP/CORS/Cache-Control),
//! `Range` / `Accept-Ranges` 206 passthrough, and `deny-paths` 403/404 blocking.
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use infra::Shutdown;
use router::ingress_policy::{
    ANN_DENY_PATHS, ANN_DENY_STATUS, ANN_RESPONSE_HEADERS, ANN_STRIP_PREFIX, ANN_WS_IDLE_TIMEOUT,
};
use router::{NodePortConfig, NodePortPlane};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn spawn_game_backend() -> (SocketAddr, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let hits_srv = hits.clone();
    tokio::spawn(async move {
        let asset: Vec<u8> = (0u8..100).map(|i| b'A' + (i % 26)).collect();
        while let Ok((mut s, _)) = l.accept().await {
            let hits_c = hits_srv.clone();
            let asset_c = asset.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut total = 0usize;
                loop {
                    let n = s.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total == buf.len() {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..total]).into_owned();
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or("");
                let target = req_line.split_whitespace().nth(1).unwrap_or("/");
                let mut upgrade_ws = false;
                let mut ws_proto = String::new();
                let mut range_hdr = String::new();
                let mut xfp = String::new();
                let mut xfh = String::new();
                for l in lines {
                    if let Some((k, v)) = l.split_once(':') {
                        let (kl, vt) = (k.trim().to_ascii_lowercase(), v.trim());
                        match kl.as_str() {
                            "upgrade" if vt.eq_ignore_ascii_case("websocket") => upgrade_ws = true,
                            "sec-websocket-protocol" => ws_proto = vt.to_string(),
                            "range" => range_hdr = vt.to_string(),
                            "x-forwarded-prefix" => xfp = vt.to_string(),
                            "x-forwarded-host" => xfh = vt.to_string(),
                            _ => {}
                        }
                    }
                }
                if upgrade_ws && target.starts_with("/ws/game") {
                    let proto_line = if ws_proto.is_empty() {
                        String::new()
                    } else {
                        format!("Sec-WebSocket-Protocol: {ws_proto}\r\n")
                    };
                    let hs = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n{proto_line}\r\n"
                    );
                    if s.write_all(hs.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut frame = [0u8; 256];
                    while let Ok(n) = s.read(&mut frame).await {
                        if n == 0 {
                            break;
                        }
                        let mut reply = b"echo:".to_vec();
                        reply.extend_from_slice(&frame[..n]);
                        if s.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                    return;
                }
                hits_c.fetch_add(1, Ordering::SeqCst);
                if target == "/audio/bgm.mp3" {
                    if let Some(spec) = range_hdr.strip_prefix("bytes=") {
                        if let Some((a, b)) = spec.split_once('-') {
                            let start: usize = a.parse().unwrap_or(0);
                            let end: usize = b
                                .parse()
                                .unwrap_or(asset_c.len() - 1)
                                .min(asset_c.len() - 1);
                            let slice = &asset_c[start..=end];
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                asset_c.len(),
                                slice.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                            let _ = s.write_all(slice).await;
                            return;
                        }
                    }
                }
                let body = json!({"path": target, "xfp": xfp, "xfh": xfh}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, hits)
}

async fn seed_service(store: &EmbeddedStorage, name: &str, backend: SocketAddr) {
    store
        .create(
            &Key::new("", "services", "default", name),
            json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": { "name": name, "namespace": "default" },
                "spec": { "type": "ClusterIP", "ports": [{ "port": 80, "targetPort": backend.port() }] }
            }),
        )
        .await
        .unwrap();
    store
        .create(
            &Key::new("", "endpoints", "default", name),
            json!({
                "apiVersion": "v1", "kind": "Endpoints",
                "metadata": { "name": name, "namespace": "default" },
                "subsets": [{ "addresses": [{ "ip": backend.ip().to_string() }], "ports": [{ "port": backend.port() }] }]
            }),
        )
        .await
        .unwrap();
}

async fn seed_ingress(store: &EmbeddedStorage, name: &str, path: &str, svc: &str, ann: Value) {
    store
        .create(
            &Key::new("networking.k8s.io", "ingresses", "default", name),
            json!({
                "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
                "metadata": { "name": name, "namespace": "default", "annotations": ann },
                "spec": {
                    "rules": [{
                        "host": "games.lan",
                        "http": { "paths": [{ "path": path, "pathType": "Prefix", "backend": { "service": { "name": svc, "port": { "number": 80 } } } }] }
                    }]
                }
            }),
        )
        .await
        .unwrap();
}

async fn raw_http(
    addr: SocketAddr,
    host: &str,
    path: &str,
    extra_hdrs: &str,
) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req =
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra_hdrs}\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (code, head.to_string(), body.to_string())
}

async fn wait_gw_addr(plane: &NodePortPlane) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(a) = plane.ingress_addr() {
            return a;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("ingress gateway did not bind");
}

#[tokio::test]
async fn game_gateway_supports_ws_strip_prefix_headers_range_and_deny_paths() {
    let store = Arc::new(EmbeddedStorage::new());
    let (backend, hits) = spawn_game_backend().await;
    seed_service(&store, "mu-svc", backend).await;
    seed_service(&store, "maple-svc", backend).await;
    seed_service(&store, "dhzg-svc", backend).await;

    seed_ingress(
        &store,
        "mu-web",
        "/mu",
        "mu-svc",
        json!({
            ANN_STRIP_PREFIX: "true",
            ANN_DENY_PATHS: "*.php, /admin0708, /qj/web.config, dotfiles",
            ANN_WS_IDLE_TIMEOUT: "350ms"
        }),
    )
    .await;
    seed_ingress(
        &store,
        "maple-wasm",
        "/maple",
        "maple-svc",
        json!({
            ANN_STRIP_PREFIX: "true",
            ANN_RESPONSE_HEADERS: "Cross-Origin-Opener-Policy: same-origin\nCross-Origin-Embedder-Policy: require-corp\nAccess-Control-Allow-Origin: *\nCache-Control: public, max-age=3600",
            ANN_DENY_PATHS: "*.env",
            ANN_DENY_STATUS: "404"
        }),
    )
    .await;
    seed_ingress(
        &store,
        "dhzg-assets",
        "/dhzg",
        "dhzg-svc",
        json!({ ANN_STRIP_PREFIX: "true", ANN_WS_IDLE_TIMEOUT: "3600s" }),
    )
    .await;

    let shutdown = Shutdown::new();
    let (resolver, reflectors) = router::supervise(store.clone(), shutdown.clone());
    let plane = router::spawn_nodeport_plane(
        resolver,
        NodePortConfig {
            ingress_listen: Some("127.0.0.1:0".parse().unwrap()),
            ..NodePortConfig::default()
        },
        shutdown.clone(),
    );
    let gw = wait_gw_addr(&plane).await;

    // Wait until hot-apply serves 200 on /mu/api/status.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ok_body = String::new();
    while Instant::now() < deadline {
        let (c, _, b) = raw_http(gw, "games.lan", "/mu/api/status?k=1", "").await;
        if c == 200 {
            ok_body = b;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let v: Value = serde_json::from_str(&ok_body).unwrap();
    assert_eq!(v["path"], "/api/status?k=1");
    assert_eq!(v["xfp"], "/mu");
    assert_eq!(v["xfh"], "games.lan");

    // 1. deny-paths: 403/404 without touching upstream (hits counter must stay unchanged!).
    let before_deny = hits.load(Ordering::SeqCst);
    for bad in [
        "/mu/shell.php",
        "/mu/API/Test.PHP",
        "/mu/admin0708/login",
        "/mu/%61dmin0708",
        "/mu/sub/../admin0708",
        "/mu/qj/web.config",
        "/mu/.env",
        "/mu/%252egit/config",
    ] {
        let (c, _, _) = raw_http(gw, "games.lan", bad, "").await;
        assert_eq!(c, 403, "expected 403 for {bad}");
    }
    assert_eq!(
        raw_http(gw, "games.lan", "/maple/secret.env", "").await.0,
        404
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before_deny,
        "denied paths must never hit upstream"
    );
    assert_eq!(
        raw_http(gw, "games.lan", "/mu/admin07080/ok", "").await.0,
        200
    );

    // 2. response-headers injection (COOP/COEP + CORS + Cache-Control).
    let (cm, hm, bm) = raw_http(gw, "games.lan", "/maple/index.html", "").await;
    assert_eq!(cm, 200);
    let hl = hm.to_ascii_lowercase();
    assert!(
        hl.contains("cross-origin-opener-policy: same-origin"),
        "{hm}"
    );
    assert!(
        hl.contains("cross-origin-embedder-policy: require-corp"),
        "{hm}"
    );
    assert!(hl.contains("access-control-allow-origin: *"), "{hm}");
    assert!(hl.contains("cache-control: public, max-age=3600"), "{hm}");
    assert_eq!(
        serde_json::from_str::<Value>(&bm).unwrap()["path"],
        "/index.html"
    );

    // 3. Byte-range passthrough (206 Partial Content + Accept-Ranges + Content-Range).
    let (cr, hr, br) = raw_http(
        gw,
        "games.lan",
        "/dhzg/audio/bgm.mp3",
        "Range: bytes=10-29\r\n",
    )
    .await;
    assert_eq!(cr, 206, "range hdrs={hr}");
    let hrl = hr.to_ascii_lowercase();
    assert!(hrl.contains("accept-ranges: bytes"), "{hr}");
    assert!(hrl.contains("content-range: bytes 10-29/100"), "{hr}");
    let expected_slice: String = (10u8..=29).map(|i| (b'A' + (i % 26)) as char).collect();
    assert_eq!(br, expected_slice);

    // 4. WebSocket bidirectional tunnel through strip-prefix + subprotocol + sliding idle timeout.
    let mut ws = TcpStream::connect(gw).await.unwrap();
    let hs = "GET /mu/ws/game?tok=7 HTTP/1.1\r\nHost: games.lan\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: game-bin\r\n\r\n";
    ws.write_all(hs.as_bytes()).await.unwrap();
    let mut hbuf = [0u8; 1024];
    let n = ws.read(&mut hbuf).await.unwrap();
    let hstr = String::from_utf8_lossy(&hbuf[..n]);
    assert!(
        hstr.starts_with("HTTP/1.1 101"),
        "ws upgrade failed: {hstr}"
    );
    assert!(
        hstr.to_ascii_lowercase()
            .contains("sec-websocket-protocol: game-bin"),
        "{hstr}"
    );

    // 3 messages spaced 150ms apart (450ms total > 350ms idle timeout): sliding window keeps WS alive!
    for i in 1..=3 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let msg = format!("ping-{i}");
        ws.write_all(msg.as_bytes()).await.unwrap();
        let mut rbuf = [0u8; 64];
        let rn = tokio::time::timeout(Duration::from_secs(1), ws.read(&mut rbuf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&rbuf[..rn], format!("echo:{msg}").as_bytes());
    }
    // Staying silent past 350ms idle timeout cleanly closes the tunnel!
    let mut eof_buf = [0u8; 16];
    let closed = tokio::time::timeout(Duration::from_millis(900), ws.read(&mut eof_buf))
        .await
        .expect("idle WS tunnel must close after 350ms")
        .unwrap_or(0);
    assert_eq!(closed, 0, "expected clean EOF after idle timeout");

    shutdown.trigger();
    plane.drain().await;
    for h in reflectors {
        let _ = h.await;
    }
}
