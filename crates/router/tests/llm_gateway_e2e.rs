//! E2E tests for TODO **05-2**: `supervise_llm_storage` + `supervise_llm_http` + `spawn_llm_gateway`.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header::CONTENT_TYPE, Response, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use infra::Shutdown;
use router::{spawn_llm_gateway, supervise_llm_storage, KvSchedulerConfig, RouterPluginsSpec};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct MockOrlm {
    id: String,
    seen: Arc<Mutex<HashSet<String>>>,
}

fn resp(status: StatusCode, ct: &'static str, body: String) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, ct)
        .body(Body::from(body))
        .unwrap()
}

async fn spawn_mock_orlm(id: &str) -> SocketAddr {
    let st = MockOrlm {
        id: id.into(),
        seen: Arc::new(Mutex::new(HashSet::new())),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(handle_infer))
        .route("/v1/responses", post(handle_infer))
        .route("/sessions/{salt}", get(handle_session))
        .with_state(st);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    addr
}

async fn handle_infer(State(st): State<MockOrlm>, body: String) -> Response<Body> {
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    if let Some(s) = v
        .get("cache_salt")
        .or_else(|| v.get("session_id"))
        .and_then(Value::as_str)
    {
        st.seen.lock().unwrap().insert(s.to_string());
    }
    if v.get("stream").and_then(Value::as_bool) == Some(true) {
        let sse = format!(
            "data: {{\"backend\":\"{}\",\"delta\":\"c1\"}}\n\ndata: [DONE]\n\n",
            st.id
        );
        return resp(StatusCode::OK, "text/event-stream", sse);
    }
    resp(
        StatusCode::OK,
        "application/json",
        json!({"backend": st.id}).to_string(),
    )
}

async fn handle_session(State(st): State<MockOrlm>, Path(salt): Path<String>) -> Response<Body> {
    if st.seen.lock().unwrap().contains(&salt) {
        resp(
            StatusCode::OK,
            "application/json",
            json!({"backend": st.id, "salt": salt}).to_string(),
        )
    } else {
        resp(
            StatusCode::NOT_FOUND,
            "application/json",
            r#"{"error":"not found"}"#.into(),
        )
    }
}

fn llm_obj(name: &str, phase: &str, expose: bool, addr: SocketAddr, alias: &str) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1", "kind": "Llm",
        "metadata": { "name": name, "namespace": "llm-system", "uid": name },
        "spec": {
            "models": [{ "alias": alias, "path": "/opt/m", "default": true }],
            "serve": { "port": addr.port(), "exposeViaRouter": expose, "cacheSaltAffinity": true }
        },
        "status": {
            "phase": phase, "endpoint": format!("http://{addr}"),
            "loadedModels": [alias], "residentModels": [alias], "metrics": { "maxContextTokens": 32768 }
        }
    })
}

async fn put_llm(store: &EmbeddedStorage, name: &str, obj: Value) {
    let key = Key::new("init-pro.io", "llms", "llm-system", name);
    if store.get(&key).await.unwrap().is_some() {
        store.update(&key, obj, None).await.unwrap();
    } else {
        store.create(&key, obj).await.unwrap();
    }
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
    if !head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return (code, rest.to_string());
    }
    let (mut out, mut cur) = (String::new(), rest);
    while let Some((h, r)) = cur.split_once("\r\n") {
        let n = usize::from_str_radix(h.trim(), 16).unwrap_or(0);
        if n == 0 || r.len() < n {
            break;
        }
        out.push_str(&r[..n]);
        cur = r[n..].strip_prefix("\r\n").unwrap_or("");
    }
    (code, out)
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
async fn storage_llm_watch_routes_models_sse_sessions_and_hot_evicts() {
    let (store, shutdown) = (Arc::new(EmbeddedStorage::new()), Shutdown::new());
    let (rx, watch_task) = supervise_llm_storage(store.clone(), shutdown.clone());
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

    assert_eq!(call(addr, "GET", "/health", None).await.0, 503);
    let (q4_a, q4_b, q38) = (
        spawn_mock_orlm("q4-a").await,
        spawn_mock_orlm("q4-b").await,
        spawn_mock_orlm("q38-a").await,
    );
    put_llm(
        &store,
        "pending",
        llm_obj("pending", "Pending", true, q4_a, "Qwen4-35B-A3B-FP8"),
    )
    .await;
    put_llm(
        &store,
        "private",
        llm_obj("private", "Ready", false, q38, "Qwen3.8-27B-FP8"),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(call(addr, "GET", "/v1/models", None).await.0, 503);

    put_llm(
        &store,
        "qwen4-a",
        llm_obj("qwen4-a", "Ready", true, q4_a, "Qwen4-35B-A3B-FP8"),
    )
    .await;
    put_llm(
        &store,
        "qwen4-b",
        llm_obj("qwen4-b", "Ready", true, q4_b, "Qwen4-35B-A3B-FP8"),
    )
    .await;
    put_llm(
        &store,
        "qwen38-a",
        llm_obj("qwen38-a", "Ready", true, q38, "Qwen3.8-27B-FP8"),
    )
    .await;
    wait_for(Duration::from_secs(1), || async {
        let (c, b) = call(addr, "GET", "/health", None).await;
        c == 200 && b.contains("\"ready_instances\":3")
    })
    .await;

    let (code, body) = call(addr, "GET", "/v1/models", None).await;
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["data"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let (c38, b38) = call(
        addr,
        "POST",
        "/v1/chat/completions",
        Some(r#"{"model":"Qwen3.8-27B-FP8"}"#),
    )
    .await;
    assert_eq!(c38, 200, "{b38}");
    assert!(b38.contains("\"backend\":\"q38-a\""), "{b38}");
    assert_eq!(
        call(
            addr,
            "POST",
            "/v1/chat/completions",
            Some(r#"{"model":"NoSuch"}"#)
        )
        .await
        .0,
        404
    );

    let (csse, bsse) = call(
        addr,
        "POST",
        "/v1/chat/completions",
        Some(r#"{"model":"Qwen4-35B-A3B-FP8","stream":true,"cache_salt":"sse-1"}"#),
    )
    .await;
    assert_eq!(csse, 200, "{bsse}");
    assert!(
        bsse.contains("\"delta\":\"c1\"") && bsse.contains("data: [DONE]"),
        "{bsse}"
    );

    let mut pinned: Option<String> = None;
    for _ in 0..12 {
        let (c, b) = call(
            addr,
            "POST",
            "/v1/chat/completions",
            Some(r#"{"model":"Qwen4-35B-A3B-FP8","cache_salt":"salt-sticky-q4"}"#),
        )
        .await;
        assert_eq!(c, 200, "{b}");
        let id = serde_json::from_str::<Value>(&b).unwrap()["backend"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(pinned.get_or_insert(id.clone()), &id, "cache_salt drifted");
    }
    let pinned_id = pinned.unwrap();
    let (ca, ba) = call(
        addr,
        "POST",
        "/v1/responses",
        Some(r#"{"model":"auto","cache_salt":"salt-sticky-q4"}"#),
    )
    .await;
    assert_eq!(ca, 200, "{ba}");
    assert!(ba.contains(&pinned_id), "{ba}");
    let (cs, bs) = call(addr, "GET", "/sessions/salt-sticky-q4", None).await;
    assert_eq!(cs, 200, "{bs}");
    assert!(bs.contains(&pinned_id), "{bs}");

    put_llm(
        &store,
        "qwen4-a",
        llm_obj("qwen4-a", "Terminating", true, q4_a, "Qwen4-35B-A3B-FP8"),
    )
    .await;
    put_llm(
        &store,
        "qwen38-a",
        llm_obj("qwen38-a", "Degraded", true, q38, "Qwen3.8-27B-FP8"),
    )
    .await;
    wait_for(Duration::from_secs(1), || async {
        let (c, b) = call(addr, "GET", "/v1/models", None).await;
        c == 200 && !b.contains("Qwen3.8-27B-FP8") && b.contains("\"endpoints\":1")
    })
    .await;
    for _ in 0..4 {
        let (c, b) = call(
            addr,
            "POST",
            "/v1/chat/completions",
            Some(r#"{"model":"Qwen4-35B-A3B-FP8","cache_salt":"after-drain"}"#),
        )
        .await;
        assert_eq!(c, 200, "{b}");
        assert!(b.contains("\"backend\":\"q4-b\""), "{b}");
    }

    shutdown.trigger();
    gw.wait().await;
    let _ = watch_task.await;
}
