use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use router::ingress_policy::DenyRule;
use router::ingress_policy::{internal_rule_host, RoutePolicy};
use router::llm_gateway::extract_routing_hints;
use router::{
    resolve_with_state, CompiledGateTable, EndpointsView, GateMatch, HostMatcher, PathMatcher,
    PortRef, ResolverState, RouteRule, RouteTable, ServiceView, SvcPort, TargetPort, UpstreamRef,
};

#[test]
#[ignore]
fn bench_router_fastpath_and_llm_scanner() {
    // 1. 64 MiB multimodal JSON scan (worst-case no cache_salt + with cache_salt at tail)
    let big_b64 = "A".repeat(64 * 1024 * 1024);
    let payload_no_salt = format!(
        r#"{{"messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{big_b64}"}}}}]}}],"model":"Qwen4-35B-A3B-FP8"}}"#
    );
    let payload_with_salt = format!(
        r#"{{"model":"Qwen4-35B-A3B-FP8","cache_salt":"sess-4k-1","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{big_b64}"}}}}]}}]}}"#
    );

    let t0 = Instant::now();
    let h1 = extract_routing_hints(payload_no_salt.as_bytes());
    let scan_64m_tail_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(h1.model.as_deref(), Some("Qwen4-35B-A3B-FP8"));

    let t0 = Instant::now();
    let h2 = extract_routing_hints(payload_with_salt.as_bytes());
    let scan_64m_head_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(h2.model.as_deref(), Some("Qwen4-35B-A3B-FP8"));
    assert_eq!(h2.salt.as_deref(), Some("sess-4k-1"));

    // 2. 50-rule Ingress lookup + 503 peer check + internal_host (baseline GatedRouter work)
    let mut table = RouteTable::new();
    let mut state = ResolverState::default();
    for i in 0..50 {
        let svc = format!("default/svc-{i:02}");
        state.services.insert(
            svc.clone(),
            ServiceView {
                namespace: "default".into(),
                name: format!("svc-{i:02}"),
                kind_type: "ClusterIP".into(),
                ports: vec![SvcPort {
                    name: Some("http".into()),
                    protocol: Some("TCP".into()),
                    port: 80,
                    target_port: Some(TargetPort::Number(8080)),
                    node_port: None,
                }],
                ingress_ip: None,
                cluster_ip: Some(Ipv4Addr::new(10, 43, 0, (i + 1) as u8)),
            },
        );
        state
            .endpoints
            .insert(svc.clone(), EndpointsView::default());
        table.push(RouteRule {
            host: HostMatcher::Exact(format!("app-{i:02}.k3as.local")),
            path: PathMatcher::new("Prefix", &format!("/svc-{i:02}")),
            upstream: UpstreamRef::port(svc, 80),
            origin: format!("ing-{i}"),
            policy: RoutePolicy {
                strip_prefix: Some(format!("/svc-{i:02}")),
                response_headers: vec![("X-Frame-Options".into(), "SAMEORIGIN".into())],
                deny_paths: vec![DenyRule::Dotfile],
                deny_status: 403,
                timeout_ms: 60000,
            },
        });
    }
    let table = table.finalise();
    let host = "app-49.k3as.local";
    let path = "/svc-49/api/v1/status";
    let iters = 20_000usize;
    let t0 = Instant::now();
    let mut hits = 0usize;
    for _ in 0..iters {
        // Exact work performed by current GatedRouter::call per request
        let matched = table.lookup(host, path).cloned();
        let targets = table
            .lookup(host, path)
            .map(|r| vec![r.upstream.clone()])
            .unwrap_or_default();
        let _empty = targets
            .iter()
            .all(|t| resolve_with_state(&state, t).is_empty());
        if let Some(r) = matched {
            let _ih = r.policy.strip_prefix.as_deref().map(|p| {
                internal_rule_host(&format!(
                    "{:?}|{:?}|{}|{}|{}",
                    r.host, r.path, r.upstream.service, p, r.policy.timeout_ms
                ))
            });
            hits += 1;
        }
    }
    let gate_20k_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(hits, iters);

    let compiled = CompiledGateTable::compile(&table, &state);
    let t0 = Instant::now();
    let mut compiled_hits = 0usize;
    for _ in 0..iters {
        if let GateMatch::Rule(r) = compiled.lookup(host, path) {
            let _empty = !r.has_live_peers;
            let _ih = r.internal_host_hdr.as_ref();
            compiled_hits += 1;
        }
    }
    let compiled_gate_20k_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(compiled_hits, iters);

    let _ = (
        BTreeMap::<String, String>::new(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        SocketAddr::from(([127, 0, 0, 1], 80)),
        Arc::new(0),
        PortRef::Number(80),
    );
    println!(
        "BENCH_JSON: {{\"bench\":\"router\",\"scan_64m_tail_ms\":{scan_64m_tail_ms:.3},\"scan_64m_head_ms\":{scan_64m_head_ms:.3},\"gate_20k_ms\":{gate_20k_ms:.3},\"compiled_gate_20k_ms\":{compiled_gate_20k_ms:.3}}}"
    );
}

#[tokio::test]
#[ignore]
async fn bench_llm_gateway_wasm_reload() {
    use router::llm_route::{compile_llm_openrusty_config, compile_llm_table, LlmEndpointView};
    use router::plugins::RouterPluginsSpec;

    let listen = SocketAddr::from(([127, 0, 0, 1], 18080));
    let plugins = RouterPluginsSpec::LlmFullStack(Default::default());

    let make_table = |peer_port: u16| {
        let mut map = BTreeMap::new();
        map.insert(
            "default/qwen-0".to_string(),
            LlmEndpointView {
                key: "default/qwen-0".into(),
                name: "qwen-0".into(),
                namespace: "default".into(),
                uid: "u0".into(),
                phase: "Ready".into(),
                expose_via_router: true,
                cache_salt_affinity: true,
                router_host: None,
                router_path_prefix: "/".into(),
                peer_addr: Some(SocketAddr::from(([127, 0, 0, 1], peer_port))),
                loaded_models: vec!["Qwen4-35B".into()],
                resident_models: vec!["Qwen4-35B".into()],
                declared_models: vec!["Qwen4-35B".into()],
                max_context_tokens: Some(32768),
            },
        );
        compile_llm_table(&map)
    };

    let cfg0 = compile_llm_openrusty_config(listen, &make_table(19000), &plugins).unwrap();
    let app = openrusty_server::state::from_config(cfg0, std::path::PathBuf::from("bench-llm"))
        .expect("bootstrap openrusty app with full-stack LLM wasm plugins");

    let reloads = 10usize;
    let t0 = Instant::now();
    for i in 0..reloads {
        let cfg =
            compile_llm_openrusty_config(listen, &make_table(19001 + i as u16), &plugins).unwrap();
        openrusty_server::reload::apply_config(&app, &cfg)
            .await
            .expect("apply_config");
    }
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let avg_ms = total_ms / reloads as f64;
    println!(
        "BENCH_JSON: {{\"bench\":\"llm_wasm_reload\",\"reloads\":{reloads},\"total_ms\":{total_ms:.3},\"avg_ms\":{avg_ms:.3}}}"
    );
}

#[test]
#[ignore]
fn bench_router_ingress_config_2000_rules() {
    use router::{ingress_config_with_plugins, parse_endpoints, parse_service, RouterPluginsSpec};
    use serde_json::json;

    let mut state = ResolverState::default();
    let num_svcs = 200usize;
    for i in 0..num_svcs {
        let name = format!("svc-{i:03}");
        let key = format!("default/{name}");
        let svc_val = json!({
            "metadata": {"name": name, "namespace": "default"},
            "spec": {"type": "ClusterIP", "clusterIP": format!("10.43.{}.{}", (i / 200) + 1, (i % 200) + 1), "ports": [{"name": "http", "port": 80, "targetPort": 8080}]}
        });
        let ep_val = json!({
            "metadata": {"name": name, "namespace": "default"},
            "subsets": [{
                "addresses": [
                    {"ip": format!("10.42.{}.1", i % 250 + 1)},
                    {"ip": format!("10.42.{}.2", i % 250 + 1)},
                    {"ip": format!("10.42.{}.3", i % 250 + 1)}
                ],
                "ports": [{"name": "http", "port": 8080}]
            }]
        });
        state
            .services
            .insert(key.clone(), parse_service(&svc_val).unwrap());
        state
            .endpoints
            .insert(key, parse_endpoints(&ep_val).unwrap());
    }

    let mut table = RouteTable::new();
    for i in 0..1000usize {
        let svc = format!("default/svc-{:03}", i % num_svcs);
        table.push(RouteRule {
            host: if i % 4 == 0 {
                HostMatcher::Any
            } else {
                HostMatcher::Exact(format!("app-{:02}.k3as.local", i % 40))
            },
            path: PathMatcher::new("Exact", &format!("/api/v1/grp-{:02}/item-{i:04}", i % 50)),
            upstream: UpstreamRef::port(svc, 80),
            origin: format!("ingress/default/ing-exact-{i}"),
            policy: RoutePolicy::default(),
        });
    }
    for i in 0..1000usize {
        let svc = format!("default/svc-{:03}", i % num_svcs);
        table.push(RouteRule {
            host: if i % 2 == 0 {
                HostMatcher::Any
            } else {
                HostMatcher::Exact(format!("app-{:02}.k3as.local", i % 40))
            },
            path: PathMatcher::new(
                "Prefix",
                &format!("/api/v1/grp-{:02}/sub-{:03}", i % 50, i % 200),
            ),
            upstream: UpstreamRef::port(svc, 80),
            origin: format!("ingress/default/ing-prefix-{i}"),
            policy: RoutePolicy::default(),
        });
    }
    let table = table
        .with_default(UpstreamRef::port("default/svc-000", 80))
        .finalise();

    let listen = SocketAddr::from(([127, 0, 0, 1], 18081));
    let rounds = 10usize;
    let mut upstreams_cnt = 0usize;
    let mut routes_cnt = 0usize;
    let t0 = Instant::now();
    for _ in 0..rounds {
        let cfg = ingress_config_with_plugins(
            listen,
            &table,
            &|up| resolve_with_state(&state, up),
            &RouterPluginsSpec::Disabled,
        )
        .unwrap();
        let compiled = CompiledGateTable::compile(&table, &state);
        upstreams_cnt = cfg.upstreams.len();
        routes_cnt = cfg.routes.len();
        assert!(matches!(
            compiled.lookup("app-01.k3as.local", "/api/v1/grp-01/item-0001"),
            GateMatch::Rule(r) if r.has_live_peers
        ));
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(upstreams_cnt, num_svcs);
    println!(
        "BENCH_JSON: {{\"bench\":\"router_ingress_config_2000_rules\",\"rules\":2000,\"rounds\":{rounds},\"upstreams\":{upstreams_cnt},\"routes\":{routes_cnt},\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}
