//! E2E test for agent-side HTTP LIST+WATCH LLM Router (`supervise_llm_http` + `spawn_llm_gateway`, TODO **05-2**).
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header::CONTENT_TYPE, Response, StatusCode};
use axum::routing::post;
use axum::Router;
use infra::Shutdown;
use router::{spawn_llm_gateway, supervise_llm_http, KvSchedulerConfig, RouterPluginsSpec};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

async fn spawn_mock_backend(id: &'static str) -> SocketAddr {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"backend": id}).to_string()))
                .unwrap()
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    addr
}

fn llm_obj(phase: &str, addr: SocketAddr) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1", "kind": "Llm",
        "metadata": { "name": "qwen4", "namespace": "llm-system", "uid": "u1" },
        "spec": {
            "models": [{ "alias": "Qwen4-35B-A3B-FP8", "path": "/opt/m", "default": true }],
            "serve": { "port": addr.port(), "exposeViaRouter": true, "cacheSaltAffinity": true }
        },
        "status": {
            "phase": phase, "endpoint": format!("http://{addr}"),
            "loadedModels": ["Qwen4-35B-A3B-FP8"], "residentModels": ["Qwen4-35B-A3B-FP8"]
        }
    })
}

async fn call(addr: SocketAddr, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let cl = body
        .map(|b| {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            )
        })
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{cl}\r\n{payload}"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (code, rest.to_string())
}

async fn wait_for<F: FnMut() -> Fut, Fut: std::future::Future<Output = bool>>(
    limit: Duration,
    mut pred: F,
) {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if pred().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not satisfied within {limit:?}");
}

#[tokio::test]
async fn http_llm_watch_discovers_and_drains_over_apiserver() {
    let backend = spawn_mock_backend("remote-q4").await;
    let initial = Arc::new(Mutex::new(vec![llm_obj("Ready", backend)]));
    let (ev_tx, _) = broadcast::channel::<String>(16);
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let (init_srv, ev_srv) = (initial.clone(), ev_tx.clone());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = api_listener.accept().await {
            let (init_c, mut rx) = (init_srv.clone(), ev_srv.subscribe());
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                if String::from_utf8_lossy(&buf[..n]).contains("watch=true") {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
                        .await;
                    while let Ok(line) = rx.recv().await {
                        let p = format!("{line}\n");
                        let chunk = format!("{:x}\r\n{p}\r\n", p.len());
                        if s.write_all(chunk.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                } else {
                    let body = json!({
                        "apiVersion": "init-pro.io/v1", "kind": "LlmList",
                        "metadata": { "resourceVersion": "10" },
                        "items": init_c.lock().unwrap().clone()
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let shutdown = Shutdown::new();
    let (rx, watch_task) = supervise_llm_http(format!("http://{api_addr}"), None, shutdown.clone());
    let plugins = RouterPluginsSpec::VllmKvScheduler(KvSchedulerConfig::default());
    let gw = spawn_llm_gateway(
        "127.0.0.1:0".parse().unwrap(),
        rx,
        plugins,
        shutdown.clone(),
    )
    .await
    .unwrap();
    let addr = gw.addr();

    wait_for(Duration::from_secs(1), || async {
        call(addr, "GET", "/health", None).await.0 == 200
    })
    .await;
    let (c, b) = call(
        addr,
        "POST",
        "/v1/chat/completions",
        Some(r#"{"model":"Qwen4-35B-A3B-FP8","cache_salt":"hw-1"}"#),
    )
    .await;
    assert_eq!(c, 200, "{b}");
    assert!(b.contains("remote-q4"), "{b}");

    let term = llm_obj("Terminating", backend);
    *initial.lock().unwrap() = vec![term.clone()];
    let _ = ev_tx.send(json!({"type": "MODIFIED", "object": term}).to_string());
    wait_for(Duration::from_secs(1), || async {
        call(addr, "GET", "/health", None).await.0 == 503
    })
    .await;

    shutdown.trigger();
    gw.wait().await;
    let _ = watch_task.await;
}
