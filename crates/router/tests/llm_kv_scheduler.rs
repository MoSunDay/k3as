//! TODO 05-1 Router integration acceptance:
//! 1. Concurrent requests carrying the same `cache_salt` pin 100% to ONE backend LLM peer,
//!    while a second distinct `cache_salt` spreads onto the least-loaded peer.
//! 2. `prompt_cache_key` and `session_id` JSON body fallbacks achieve 100% sticky affinity;
//!    unsalted requests cleanly decline and fall back to SWRR across healthy peers.
//! 3. A trapping plugin fails open (`FailPolicy::FailOpen`) without disrupting service.
//! 4. Ordinary Ingress/NodePort configs keep `RouterPluginsSpec::Disabled` (zero WASM overhead).

use std::collections::BTreeSet;
use std::fs;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::routing::any;
use axum::Router;
use openrusty_core::config::{FailPolicy, RouteConfig};
use router::{
    ingress_config_with_plugins, llm_gateway_config, llm_upstream_config, HostMatcher,
    KvSchedulerConfig, PathMatcher, PeerWeight, RouteRule, RouteTable, RouterPluginsSpec,
    UpstreamRef, PLUGIN_VLLM_KV_SCHEDULER,
};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

async fn spawn_mock_llm_peer(label: &'static str) -> (SocketAddr, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = hits.clone();
    let app = Router::new().fallback(any(move || {
        let hits = hits_c.clone();
        async move {
            hits.fetch_add(1, Ordering::Relaxed);
            label
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, hits)
}

async fn post_chat(svc: &Router, body: &str) -> (u16, String) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("host", "llm.local")
        .header("content-type", "application/json")
        .extension(axum::extract::ConnectInfo(
            "127.0.0.1:41234".parse::<SocketAddr>().unwrap(),
        ))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = svc.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
        .await
        .expect("read body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn build_llm_router(peers: &[SocketAddr], plugins: &RouterPluginsSpec) -> Router {
    let weighted: Vec<PeerWeight> = peers
        .iter()
        .map(|&addr| PeerWeight { addr, weight: 1 })
        .collect();
    let up = llm_upstream_config("llm-orlm", &weighted);
    let route = RouteConfig {
        path_prefix: "/v1".to_string(),
        host: None,
        upstream: "llm-orlm".to_string(),
        timeout_ms: 3_600_000,
        exact: false,
    };
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let cfg = llm_gateway_config(listen, vec![up], vec![route], plugins).expect("llm config");
    let app = openrusty_server::state::from_config(cfg, std::path::PathBuf::from("llm-test"))
        .expect("bootstrap openrusty with vllm-kv-scheduler");
    openrusty_server::app::router(app)
}

#[tokio::test]
async fn concurrent_cache_salt_pins_100_percent_and_spreads_distinct_salts() {
    let (p1, _) = spawn_mock_llm_peer("peer-a").await;
    let (p2, _) = spawn_mock_llm_peer("peer-b").await;
    let svc = build_llm_router(
        &[p1, p2],
        &RouterPluginsSpec::VllmKvScheduler(KvSchedulerConfig::default()),
    );

    // Seed salt-alpha once so concurrent wave observes the affinity record cleanly,
    // then fire 20 concurrent requests carrying the identical cache_salt.
    let body_a = r#"{"model":"Qwen4-35B-A3B-FP8","cache_salt":"salt-alpha","messages":[]}"#;
    let (st0, first_a) = post_chat(&svc, body_a).await;
    assert_eq!(st0, 200, "unexpected body: {first_a}");
    assert!(first_a == "peer-a" || first_a == "peer-b");

    let mut futs = Vec::new();
    for _ in 0..20 {
        let s = svc.clone();
        futs.push(tokio::spawn(async move { post_chat(&s, body_a).await }));
    }
    let mut seen_a = BTreeSet::new();
    for h in futs {
        let (st, peer) = h.await.unwrap();
        assert_eq!(st, 200);
        seen_a.insert(peer);
    }
    assert_eq!(
        seen_a.len(),
        1,
        "salt-alpha must stick 100% to one peer: {seen_a:?}"
    );
    assert!(seen_a.contains(&first_a));

    // A second distinct salt picks the OTHER (least-loaded) peer and pins 100% (12/12).
    let body_b = r#"{"model":"Qwen4-35B-A3B-FP8","cache_salt":"salt-beta","messages":[]}"#;
    let (stb0, first_b) = post_chat(&svc, body_b).await;
    assert_eq!(stb0, 200);
    assert_ne!(
        first_b, first_a,
        "least-loaded scheduler should place distinct salt-beta on the idle peer"
    );
    let mut futs_b = Vec::new();
    for _ in 0..12 {
        let s = svc.clone();
        futs_b.push(tokio::spawn(async move { post_chat(&s, body_b).await }));
    }
    for h in futs_b {
        let (st, peer) = h.await.unwrap();
        assert_eq!(st, 200);
        assert_eq!(peer, first_b, "salt-beta must remain 100% pinned");
    }
}

#[tokio::test]
async fn prompt_cache_key_and_session_id_fallbacks_stick_and_unsalted_balances() {
    let (p1, h1) = spawn_mock_llm_peer("peer-a").await;
    let (p2, h2) = spawn_mock_llm_peer("peer-b").await;
    let svc = build_llm_router(
        &[p1, p2],
        &RouterPluginsSpec::VllmKvScheduler(KvSchedulerConfig::default()),
    );

    // Fallback 1: prompt_cache_key (OpenAI/Codex format)
    let pk_body = r#"{"model":"qwen4","prompt_cache_key":"codex-pk-42","messages":[]}"#;
    let mut pk_peers = BTreeSet::new();
    for _ in 0..6 {
        let (st, peer) = post_chat(&svc, pk_body).await;
        assert_eq!(st, 200);
        pk_peers.insert(peer);
    }
    assert_eq!(
        pk_peers.len(),
        1,
        "prompt_cache_key must stick 100%: {pk_peers:?}"
    );

    // Fallback 2: session_id (agent format)
    let sid_body = r#"{"model":"qwen4","session_id":"agent-sess-99","messages":[]}"#;
    let mut sid_peers = BTreeSet::new();
    for _ in 0..6 {
        let (st, peer) = post_chat(&svc, sid_body).await;
        assert_eq!(st, 200);
        sid_peers.insert(peer);
    }
    assert_eq!(
        sid_peers.len(),
        1,
        "session_id must stick 100%: {sid_peers:?}"
    );
    assert_ne!(
        pk_peers, sid_peers,
        "distinct fallback keys balance across both peers"
    );

    // Unsalted requests cleanly decline and fall back to SWRR across both peers.
    let before1 = h1.load(Ordering::Relaxed);
    let before2 = h2.load(Ordering::Relaxed);
    let unsalted = r#"{"model":"qwen4","messages":[{"role":"user","content":"hi"}]}"#;
    for _ in 0..6 {
        let (st, _) = post_chat(&svc, unsalted).await;
        assert_eq!(st, 200);
    }
    assert!(
        h1.load(Ordering::Relaxed) > before1,
        "unsalted must reach peer-a"
    );
    assert!(
        h2.load(Ordering::Relaxed) > before2,
        "unsalted must reach peer-b"
    );
}

#[tokio::test]
async fn trapping_plugin_fails_open_without_interrupting_traffic() {
    let (p1, _) = spawn_mock_llm_peer("peer-a").await;
    let (p2, _) = spawn_mock_llm_peer("peer-b").await;
    let dir = std::env::temp_dir().join(format!("router-fail-open-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // Wasmtime compiles WAT directly: trapping `orr_on_phase` tests fail_open vs fail_closed.
    let trap_wat = r#"
(module
  (func (export "orr_on_phase") (param i32 i32) (result i32) unreachable)
  (func (export "orr_alloc") (param i32) (result i32) i32.const 0)
  (memory (export "memory") 1))
"#;
    fs::write(
        dir.join(format!("{PLUGIN_VLLM_KV_SCHEDULER}.wasm")),
        trap_wat.as_bytes(),
    )
    .unwrap();

    let open_svc = build_llm_router(
        &[p1, p2],
        &RouterPluginsSpec::VllmKvSchedulerFromDir {
            dir: dir.clone(),
            config: KvSchedulerConfig {
                on_failure: FailPolicy::FailOpen,
                ..KvSchedulerConfig::default()
            },
        },
    );
    let body = r#"{"model":"qwen4","cache_salt":"trap-resilient"}"#;
    for _ in 0..4 {
        let (st, peer) = post_chat(&open_svc, body).await;
        assert_eq!(
            st, 200,
            "fail_open must serve traffic despite plugin trap (body={peer})"
        );
        assert!(peer == "peer-a" || peer == "peer-b");
    }

    // Contrast: fail_closed turns the same trap into 503 (proving the trap genuinely ran!).
    let closed_svc = build_llm_router(
        &[p1, p2],
        &RouterPluginsSpec::VllmKvSchedulerFromDir {
            dir: dir.clone(),
            config: KvSchedulerConfig {
                on_failure: FailPolicy::FailClosed,
                ..KvSchedulerConfig::default()
            },
        },
    );
    let (st_closed, _) = post_chat(&closed_svc, body).await;
    assert_eq!(st_closed, 503, "fail_closed must deny when plugin traps");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ordinary_ingress_keeps_zero_plugin_overhead_when_disabled() {
    let mut table = RouteTable::new();
    table.push(RouteRule {
        host: HostMatcher::new("web.local"),
        path: PathMatcher::new("Prefix", "/"),
        upstream: UpstreamRef::port("default/web", 80),
        origin: "default/web".to_string(),
        policy: router::ingress_policy::RoutePolicy::default(),
    });
    let table = table.finalise();
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let peer: SocketAddr = "127.0.0.1:18080".parse().unwrap();
    let cfg = ingress_config_with_plugins(
        listen,
        &table,
        &|_| vec![peer],
        &RouterPluginsSpec::Disabled,
    )
    .expect("disabled ingress config");
    assert!(cfg.plugins.order.is_empty());
    assert!(cfg.plugins.settings.is_empty());
}
