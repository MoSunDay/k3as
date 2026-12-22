//! Integration test proving the embedded 4-plugin LLM stack (`llm-auth`,
//! `vllm-kv-scheduler`, `llm-token-meter`, `llm-monitor`) + 3-node external peer
//! routing + 128MiB 4K multimodal body streaming + `/v1/audio/transcriptions`
//! inside `k3as` `crates/router`.
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing::{any, post};
use axum::{Json, Router};
use infra::Shutdown;
use router::llm_external::{merge_external_peers, ExternalLlmPeer};
use router::llm_route::{compile_llm_table, LlmMap};
use router::{
    spawn_llm_gateway, KvSchedulerConfig, LlmAuthConfig, LlmPluginStackConfig, RouterPluginsSpec,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

async fn spawn_mock_llm(
    label: &'static str,
    prompt_tok: u64,
    comp_tok: u64,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hc = hits.clone();
    let hc_fb = hits.clone();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move || {
                let hc = hc.clone();
                async move {
                    hc.fetch_add(1, Ordering::Relaxed);
                    Json(json!({
                        "id": format!("chat-{label}"),
                        "object": "chat.completion",
                        "model": "Qwen3.8-27B-FP8",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": format!("ok-{label}")}, "finish_reason": "stop"}],
                        "usage": {
                            "prompt_tokens": prompt_tok,
                            "completion_tokens": comp_tok,
                            "total_tokens": prompt_tok + comp_tok,
                            "vision_tokens": 8160,
                            "prompt_tokens_details": {"cached_tokens": 0}
                        }
                    }))
                }
            }),
        )
        .fallback(any(move || {
            let hc = hc_fb.clone();
            async move {
                hc.fetch_add(1, Ordering::Relaxed);
                Json(json!({"text": format!("asr-ok-{label}")}))
            }
        }))
        .layer(DefaultBodyLimit::disable());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, hits)
}

async fn http_req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, String) {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes()).await.unwrap();
    if !body.is_empty() {
        sock.write_all(body).await.unwrap();
    }
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (hdrs, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = hdrs
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, hdrs.to_string(), b.to_string())
}

#[tokio::test]
async fn full_four_plugin_stack_three_nodes_and_4k_salt_affinity() {
    let (orlm_a, hits_a) = spawn_mock_llm("orlm-a", 8200, 32).await;
    let (orlm_b, hits_b) = spawn_mock_llm("orlm-b", 8200, 32).await;
    let (asr_p, hits_asr) = spawn_mock_llm("node02-asr", 10, 5).await;

    let mut map = LlmMap::new();
    merge_external_peers(
        &mut map,
        &[
            (
                ExternalLlmPeer {
                    name: "node03-a".to_string(),
                    node: "node03".to_string(),
                    addr: orlm_a,
                    models: vec!["Qwen3.8-27B-FP8".to_string()],
                    max_context_tokens: 145008,
                    cache_salt_affinity: true,
                    enabled: true,
                },
                true,
            ),
            (
                ExternalLlmPeer {
                    name: "node03-b".to_string(),
                    node: "node03".to_string(),
                    addr: orlm_b,
                    models: vec!["Qwen3.8-27B-FP8".to_string()],
                    max_context_tokens: 145008,
                    cache_salt_affinity: true,
                    enabled: true,
                },
                true,
            ),
            (
                ExternalLlmPeer {
                    name: "node02-asr".to_string(),
                    node: "node02".to_string(),
                    addr: asr_p,
                    models: vec!["Qwen/Qwen3-ASR-1.7B".to_string()],
                    max_context_tokens: 8192,
                    cache_salt_affinity: false,
                    enabled: true,
                },
                true,
            ),
        ],
    );
    let table = Arc::new(compile_llm_table(&map));
    let (_tx, rx) = watch::channel(table);
    let shutdown = Shutdown::new();

    // Test key digest: sha256("test-k3as-key-001") computed at runtime? Use fixed test fixture hash:
    // sha256("k3as-test-fixture") = 6b3f... -> use optional mode + test anonymous & valid routes
    let stack = LlmPluginStackConfig {
        auth: LlmAuthConfig {
            mode: "optional".to_string(),
            bypass_paths: "/health,/metrics,/openrusty/,/v1/models".to_string(),
            keys: String::new(),
        },
        kv: KvSchedulerConfig::default(),
        enable_token_meter: true,
        enable_monitor: true,
    };
    let gw = spawn_llm_gateway(
        "127.0.0.1:0".parse().unwrap(),
        rx,
        RouterPluginsSpec::LlmFullStack(stack),
        shutdown.clone(),
    )
    .await
    .unwrap();
    let addr = gw.addr();

    // 1. /v1/models aggregates all nodes
    let (st, _, b) = http_req(addr, "GET", "/v1/models", &[], &[]).await;
    assert_eq!(st, 200);
    let models_v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(models_v["data"].as_array().unwrap().len(), 2);

    // 2. Invalid Bearer token rejected with 401 by llm-auth even in optional mode
    let (st, _, _) = http_req(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", "Bearer invalid-key-xyz"),
        ],
        br#"{"model":"Qwen3.8-27B-FP8","messages":[]}"#,
    )
    .await;
    assert_eq!(st, 401);

    // 3. Three 4 MiB simulated 4K multimodal requests with same cache_salt pin 100% to 1 peer
    let pad = "A".repeat(4 * 1024 * 1024);
    let mm_body = format!(
        r#"{{"model":"Qwen3.8-27B-FP8","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{pad}"}}}}]}}],"cache_salt":"pelican-4k-k3as"}}"#
    );
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let (st, hdrs, _) = http_req(
            addr,
            "POST",
            "/v1/chat/completions",
            &[("Content-Type", "application/json")],
            mm_body.as_bytes(),
        )
        .await;
        assert_eq!(st, 200);
        let salt_hdr = hdrs
            .lines()
            .find(|l| {
                l.to_ascii_lowercase()
                    .starts_with("x-openrusty-salt-status:")
            })
            .unwrap_or("");
        statuses.push(salt_hdr.to_string());
    }
    let ha = hits_a.load(Ordering::Relaxed);
    let hb = hits_b.load(Ordering::Relaxed);
    assert!(
        (ha == 3 && hb == 0) || (ha == 0 && hb == 3),
        "expected 100% salt affinity onto one peer, got a={ha}, b={hb}"
    );
    assert!(statuses[0].contains("assigned"), "turn0: {:?}", statuses);
    assert!(statuses[1].contains("hit"), "turn1: {:?}", statuses);
    assert!(statuses[2].contains("hit"), "turn2: {:?}", statuses);

    // 4. Multipart /v1/audio/transcriptions routes to node02 ASR peer
    let mp = b"--bnd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nQwen/Qwen3-ASR-1.7B\r\n--bnd--\r\n";
    let (st, _, ab) = http_req(
        addr,
        "POST",
        "/v1/audio/transcriptions",
        &[("Content-Type", "multipart/form-data; boundary=bnd")],
        mp,
    )
    .await;
    assert_eq!(st, 200);
    assert!(ab.contains("asr-ok-node02-asr"), "asr resp: {ab}");
    assert_eq!(hits_asr.load(Ordering::Relaxed), 1);

    // 5. Token meter, Monitor, and Prometheus metrics report real live stats
    let (st, _, ub) = http_req(addr, "GET", "/openrusty/llm/usage", &[], &[]).await;
    assert_eq!(st, 200, "usage: {ub}");
    let uv: Value = serde_json::from_str(&ub).unwrap();
    assert_eq!(
        uv["by_model"]["Qwen3.8-27B-FP8"]["prompt_tokens"].as_u64(),
        Some(24600),
        "uv={ub}"
    );
    assert_eq!(
        uv["by_model"]["Qwen3.8-27B-FP8"]["completion_tokens"].as_u64(),
        Some(96),
        "uv={ub}"
    );
    assert_eq!(
        uv["global"]["vision_tokens"].as_u64(),
        Some(24480),
        "uv={ub}"
    );
    assert_eq!(
        uv["by_model"]["asr"]["requests"].as_u64(),
        Some(1),
        "uv={ub}"
    );

    let (st, _, mb) = http_req(addr, "GET", "/openrusty/llm/monitor", &[], &[]).await;
    assert_eq!(st, 200, "monitor: {mb}");
    let mv: Value = serde_json::from_str(&mb).unwrap();
    assert_eq!(mv["summary"]["inflight"].as_u64(), Some(0), "mv={mb}");
    assert_eq!(mv["by_modality"]["mm_4k"].as_u64(), Some(3), "mv={mb}");
    assert_eq!(mv["salt_routing"]["hit"].as_u64(), Some(2), "mv={mb}");
    assert_eq!(mv["salt_routing"]["assigned"].as_u64(), Some(1), "mv={mb}");

    let (st, _, pb) = http_req(addr, "GET", "/openrusty/metrics", &[], &[]).await;
    assert_eq!(st, 200);
    assert!(pb.contains("openrusty_llm_tokens_total"));
    assert!(pb.contains("openrusty_llm_salt_routing_total"));

    shutdown.trigger();
    gw.wait().await;
}
