//! Programmatic openrusty `Config` assembly (workstream A, decision **Q32**).
//!
//! The Lua era shipped TOML config strings ([`crate::config`], deleted);
//! openrusty exposes public config structs, so the router builds them in
//! memory and applies them hot via `openrusty_server::reload::apply_config`.
//! Everything here is a pure builder + validator call — no plugins (the
//! data plane is wasm-free; `PluginsConfig` is an explicit no-op whose ONE
//! side effect is creating its empty dir on demand, see [`plugins_noop`]).
//!
//! Upstream naming: `svc/<namespace>/<name>:<port>` — unique per
//! [`UpstreamRef`] (validate() rejects duplicates/empties), stable across
//! reconciles, and readable in openrusty access logs.

use std::collections::HashMap;
use std::net::SocketAddr;

use openrusty_core::config::{
    validate, AdminConfig, BalancerKind, Config, EgressConfig, HealthConfig, IngressConfig,
    PeerConfig, RouteConfig, ServerConfig, UpstreamConfig, DEFAULT_MAX_BODY_BYTES,
};

#[cfg(test)]
use crate::plugins::plugins_noop_dir;
use crate::plugins::{build_plugins_config, plugins_noop, RouterPluginsSpec};
use crate::route::{HostMatcher, PathMatcher, PortRef, RouteTable, UpstreamRef};
use crate::split::PeerWeight;

/// Passive-health defaults mirrored from openrusty's serde defaults; active
/// probing stays OFF (documented deviation, Q32): echo/HTTP backends have no
/// universal probe path, and a non-2xx `/` answer would mark healthy peers
/// down. Passive `max_fails` circuit-breaking still applies.
fn passive_health() -> HealthConfig {
    HealthConfig {
        max_fails: 3,
        fail_window_s: 10,
        fail_timeout_s: 10,
        active: None,
    }
}

/// Base config for one listener: HTTP/1.1 + h2c auto-detect, quiet logs.
fn base_config_with_plugins(
    listen: SocketAddr,
    plugins: openrusty_core::config::PluginsConfig,
) -> Config {
    Config {
        server: ServerConfig {
            listen,
            log_level: "warn".to_string(),
            http1_only: false,
            // Single-socket shape: `listen` above stays the sole authority
            // while `listeners` is empty (openrusty `effective_listeners`).
            listeners: Vec::new(),
            log_file: None,
            // Mirrors openrusty's serde default (`default_shutdown_grace_ms`).
            shutdown_grace_ms: 5_000,
            max_connections: 10_000,
            client_body_timeout_ms: 120_000,
            response_idle_timeout_ms: 300_000,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        },
        admin: AdminConfig::default(),
        plugins,
        dynamic: None,
        upstreams: Vec::new(),
        routes: Vec::new(),
        // Inert by construction: the router compiles Ingress routes itself
        // (T5.1-T5.4) and never adopts openrusty's own k8s watch plane, and
        // intercepted egress keeps dialing the original destination.
        ingress: IngressConfig::default(),
        egress: EgressConfig::default(),
    }
}

fn base_config(listen: SocketAddr) -> Config {
    base_config_with_plugins(listen, plugins_noop())
}

/// `svc/<ns>/<name>:<port>` — the openrusty upstream name for a Service port.
fn upstream_name(up: &UpstreamRef) -> String {
    let port = match &up.port {
        PortRef::Number(n) => n.to_string(),
        PortRef::Named(n) => n.clone(),
    };
    format!("svc/{}:{}", up.service, port)
}

/// One Service-port upstream: SWRR balancing (k3s endpoints model) with one
/// retry per request (`retries + 1` attempts, connect/send failures only).
fn upstream_entry(name: String, peers: Vec<PeerWeight>) -> UpstreamConfig {
    UpstreamConfig {
        name,
        balancer: BalancerKind::Swrr,
        retries: 1,
        retry_on_timeout: false,
        connect_timeout_ms: 2000,
        pool_idle_timeout_ms: 60_000,
        // DNS-endpoint discovery stays off: the router's Endpoints watch
        // (T5.3) resolves Service backends to concrete `peers` itself.
        endpoints: Vec::new(),
        peers: peers
            .into_iter()
            .map(|p| PeerConfig {
                addr: p.addr,
                weight: p.weight,
            })
            .collect(),
        tls: None,
        health: passive_health(),
    }
}

/// NodePort listener config: one catch-all route onto the Service upstream.
/// An empty peer list yields an empty-but-valid config — the listener still
/// binds and the gate answers the Q28 503 while Endpoints are unresolved.
pub(crate) fn nodeport_config(
    listen: SocketAddr,
    upstream: &UpstreamRef,
    peers: &[PeerWeight],
) -> Config {
    let mut cfg = base_config(listen);
    if peers.is_empty() {
        return cfg;
    }
    let name = upstream_name(upstream);
    cfg.upstreams
        .push(upstream_entry(name.clone(), peers.to_vec()));
    cfg.routes.push(RouteConfig {
        path_prefix: "/".to_string(),
        host: None,
        upstream: name,
        timeout_ms: 0,
        exact: false,
    });
    cfg
}

/// Which parts of a compiled [`RouteTable`] openrusty can express: hosts must
/// be exact-or-any (openrusty matches hosts exactly; `*.suffix` wildcards are
/// a documented Q32 deviation and are dropped with a warning at compile time).
pub(crate) fn expressible(table: &RouteTable) -> RouteTable {
    let mut out = RouteTable::new();
    for rule in table.rules() {
        if matches!(rule.host, HostMatcher::Wildcard(_)) {
            continue;
        }
        out.push(rule.clone());
    }
    if let Some(d) = table.default_upstream() {
        out = out.with_default(d.clone());
    }
    out.finalise()
}

/// Host string for an openrusty route (`None` = host-less). Wildcards are
/// handled by the caller (`expressible` drops them; defensive None here).
fn route_host(rule: &crate::route::RouteRule) -> Option<String> {
    match &rule.host {
        HostMatcher::Exact(h) => Some(h.clone()),
        HostMatcher::Any => None,
        HostMatcher::Wildcard(_) => None,
    }
}

/// O(path-depth) index over host-less rules for `Exact` path extension fallback
/// (B50b: eliminates `O(R^2)` full-table scans while preserving exact tie-break
/// semantics of the linear longest-match scan).
struct ExactFallbackIndex<'a> {
    root_prefix: Option<(usize, usize, &'a UpstreamRef)>,
    prefix_map: HashMap<&'a str, (usize, usize, &'a UpstreamRef)>,
    exact_map: HashMap<&'a str, (usize, usize, &'a UpstreamRef)>,
    default: Option<&'a UpstreamRef>,
}

impl<'a> ExactFallbackIndex<'a> {
    fn consider(
        best: &mut Option<(usize, usize, &'a UpstreamRef)>,
        cand: (usize, usize, &'a UpstreamRef),
    ) {
        let better = match *best {
            None => true,
            Some((bl, bi, _)) => cand.0 > bl || (cand.0 == bl && cand.1 > bi),
        };
        if better {
            *best = Some(cand);
        }
    }

    fn build(table: &'a RouteTable) -> Self {
        let mut root_prefix = None;
        let mut prefix_map: HashMap<&'a str, (usize, usize, &'a UpstreamRef)> = HashMap::new();
        let mut exact_map: HashMap<&'a str, (usize, usize, &'a UpstreamRef)> = HashMap::new();
        for (idx, rule) in table.rules().iter().enumerate() {
            if !matches!(rule.host, HostMatcher::Any) {
                continue;
            }
            match &rule.path {
                PathMatcher::Exact(ep) => {
                    exact_map.insert(ep.as_str(), (ep.len(), idx, &rule.upstream));
                }
                PathMatcher::Prefix(pp) => {
                    let trimmed = pp.trim_end_matches('/');
                    let cand = (pp.len(), idx, &rule.upstream);
                    if trimmed.is_empty() {
                        Self::consider(&mut root_prefix, cand);
                    } else {
                        let entry = prefix_map.entry(trimmed);
                        match entry {
                            std::collections::hash_map::Entry::Vacant(v) => {
                                v.insert(cand);
                            }
                            std::collections::hash_map::Entry::Occupied(mut o) => {
                                let prev = *o.get();
                                if cand.0 >= prev.0 {
                                    o.insert(cand);
                                }
                            }
                        }
                    }
                }
            }
        }
        Self {
            root_prefix,
            prefix_map,
            exact_map,
            default: table.default_upstream(),
        }
    }

    /// The upstream an Exact path falls back to for the `/x/…` extension space:
    /// the longest host-less rule matching `p + "/"`, else the default backend.
    fn lookup(&self, path: &str) -> Option<&'a UpstreamRef> {
        let base = path.trim_end_matches('/');
        let mut best = self.root_prefix;
        if !self.prefix_map.is_empty() && !base.is_empty() {
            let bytes = base.as_bytes();
            for i in 1..bytes.len() {
                if bytes[i] == b'/' {
                    if let Some(&cand) = self.prefix_map.get(&base[..i]) {
                        Self::consider(&mut best, cand);
                    }
                }
            }
            if let Some(&cand) = self.prefix_map.get(base) {
                Self::consider(&mut best, cand);
            }
        }
        if !self.exact_map.is_empty() {
            let probe = format!("{base}/");
            if let Some(&cand) = self.exact_map.get(probe.as_str()) {
                Self::consider(&mut best, cand);
            }
        }
        best.map(|(_, _, up)| up).or(self.default)
    }
}

/// Ingress gateway config from a compiled [`RouteTable`].
///
/// Mapping (Q32; parity with the Lua-era [`crate::route::RouteTable`] where
/// openrusty allows it):
/// - exact hosts become `routes.host`, host-less rules become host-less
///   routes (openrusty's host-class-then-`or_else` matching reproduces the
///   old "specific host first, host-less fallback" semantics);
/// - `Exact` paths compile to the prefix `p` plus a synthetic `p + "/"`
///   fallback route (the extension space belongs to the host-less class, as
///   in the old table). Documented deviation: `/x`-exact ALSO matches
///   `/xyz`-style extensions (openrusty prefixes have no separator boundary);
/// - empty-peer upstreams are omitted entirely — the gate 503s them;
/// - the default backend becomes the host-less `"/"` catch-all.
fn ensure_upstream<'a>(
    cfg: &mut Config,
    resolved: &mut HashMap<&'a UpstreamRef, Option<String>>,
    peers_of: &dyn Fn(&UpstreamRef) -> Vec<SocketAddr>,
    up: &'a UpstreamRef,
) -> Option<String> {
    // Resolve each unique UpstreamRef once per fold (B50b: O(U) vs O(R*U)).
    if let Some(cached) = resolved.get(up) {
        return cached.clone();
    }
    let peers = peers_of(up);
    let name = if peers.is_empty() {
        None
    } else {
        let name = upstream_name(up);
        cfg.upstreams
            .push(upstream_entry(name.clone(), crate::split::uniform(peers)));
        Some(name)
    };
    resolved.insert(up, name.clone());
    name
}

fn build_ingress_config(
    listen: SocketAddr,
    table: &RouteTable,
    peers_of: &dyn Fn(&UpstreamRef) -> Vec<SocketAddr>,
    plugins: openrusty_core::config::PluginsConfig,
) -> Config {
    let mut cfg = base_config_with_plugins(listen, plugins);
    cfg.routes.reserve(table.len() + 1);
    let mut resolved: HashMap<&UpstreamRef, Option<String>> = HashMap::new();
    let has_exact = table
        .rules()
        .iter()
        .any(|r| matches!(r.path, PathMatcher::Exact(_)));
    let fallback_index = has_exact.then(|| ExactFallbackIndex::build(table));
    let push = |cfg: &mut Config,
                host: Option<String>,
                prefix: String,
                upstream: String,
                timeout_ms: u64| {
        cfg.routes.push(RouteConfig {
            path_prefix: prefix,
            host,
            upstream,
            timeout_ms,
            // Prefix semantics: pathType Exact is emulated upstream of here
            // (exact path + "{p}/" fallback routes); see `compile`.
            exact: false,
        });
    };

    for rule in table.rules() {
        // Wildcard-host rules were dropped from `expressible`; defensively
        // skip any that still arrive (openrusty would over-match them).
        if matches!(rule.host, HostMatcher::Wildcard(_)) {
            tracing::warn!(target: "init-pro", "wildcard Ingress host dropped (openrusty matches hosts exactly)");
            continue;
        }
        let host = route_host(rule);
        let Some(name) = ensure_upstream(&mut cfg, &mut resolved, peers_of, &rule.upstream) else {
            continue; // no live peers -> gate 503s this subtree
        };
        let tms = rule.policy.timeout_ms;
        if let Some(ihost) = rule.internal_host() {
            push(&mut cfg, Some(ihost), "/".to_string(), name, tms);
            continue;
        }
        match &rule.path {
            PathMatcher::Exact(p) => {
                push(&mut cfg, host.clone(), p.clone(), name, tms);
                if let Some(fallback) = fallback_index.as_ref().and_then(|idx| idx.lookup(p)) {
                    if let Some(fb_name) =
                        ensure_upstream(&mut cfg, &mut resolved, peers_of, fallback)
                    {
                        push(&mut cfg, host, format!("{p}/"), fb_name, 0);
                    }
                }
            }
            PathMatcher::Prefix(p) => push(&mut cfg, host, p.clone(), name, tms),
        }
    }

    // Default backend -> host-less "/" catch-all (openrusty's host-less
    // class is only consulted after host-specific classes).
    if let Some(default) = table.default_upstream() {
        if let Some(name) = ensure_upstream(&mut cfg, &mut resolved, peers_of, default) {
            push(&mut cfg, None, "/".to_string(), name, 0);
        }
    }
    cfg
}

pub(crate) fn ingress_config(
    listen: SocketAddr,
    table: &RouteTable,
    peers_of: &dyn Fn(&UpstreamRef) -> Vec<SocketAddr>,
) -> Config {
    let cfg = build_ingress_config(listen, table, peers_of, plugins_noop());
    if let Err(e) = validate(&cfg) {
        tracing::warn!(target: "init-pro", error = %e, "generated ingress config failed validation");
    }
    cfg
}

/// Ingress gateway config with an explicit [`RouterPluginsSpec`] (TODO **05-1**).
/// Ordinary Ingress callers continue using [`ingress_config`] (`Disabled`, zero WASM overhead).
pub fn ingress_config_with_plugins(
    listen: SocketAddr,
    table: &RouteTable,
    peers_of: &dyn Fn(&UpstreamRef) -> Vec<SocketAddr>,
    plugins: &RouterPluginsSpec,
) -> Result<Config, String> {
    let plugins_cfg = build_plugins_config(plugins)?;
    let cfg = build_ingress_config(listen, table, peers_of, plugins_cfg);
    validate(&cfg).map_err(|e| format!("invalid router config: {e}"))?;
    Ok(cfg)
}

/// Compile one LLM upstream with SWRR fallback, 2 connect retries, and passive health.
pub fn llm_upstream_config(name: impl Into<String>, peers: &[PeerWeight]) -> UpstreamConfig {
    let mut up = upstream_entry(name.into(), peers.to_vec());
    up.retries = 2;
    up
}

/// Compile a dedicated LLM gateway config (e.g. `/v1/*` routes + `vllm-kv-scheduler` WASM
/// `body:cache_salt` affinity) and validate it against openrusty's config contract (TODO **05-1**).
pub fn llm_gateway_config(
    listen: SocketAddr,
    upstreams: Vec<UpstreamConfig>,
    routes: Vec<RouteConfig>,
    plugins: &RouterPluginsSpec,
) -> Result<Config, String> {
    let plugins_cfg = build_plugins_config(plugins)?;
    let mut cfg = base_config_with_plugins(listen, plugins_cfg);
    cfg.upstreams = upstreams;
    cfg.routes = routes;
    validate(&cfg).map_err(|e| format!("invalid llm gateway config: {e}"))?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::RouteRule;

    fn rule(host: HostMatcher, path: PathMatcher, svc: &str) -> RouteRule {
        RouteRule {
            host,
            path,
            upstream: UpstreamRef::port(svc, 80),
            origin: format!("test/{svc}"),
            policy: crate::ingress_policy::RoutePolicy::default(),
        }
    }

    fn table(rules: Vec<RouteRule>, default: Option<&str>) -> RouteTable {
        let mut t = RouteTable::new();
        for r in rules {
            t.push(r);
        }
        if let Some(d) = default {
            t = t.with_default(UpstreamRef::port(d, 80));
        }
        t.finalise()
    }

    fn peers(_up: &UpstreamRef) -> Vec<SocketAddr> {
        vec!["127.0.0.1:9001".parse().unwrap()]
    }

    fn weighted_peers(addrs: &[&str]) -> Vec<PeerWeight> {
        crate::split::uniform(addrs.iter().map(|a| a.parse().unwrap()).collect())
    }

    #[test]
    fn nodeport_config_is_valid_and_catch_all() {
        let listen: SocketAddr = "127.0.0.1:30080".parse().unwrap();
        let up = UpstreamRef::port("default/web", 80);
        let cfg = nodeport_config(listen, &up, &weighted_peers(&["127.0.0.1:9001"]));
        validate(&cfg).expect("nodeport config valid");
        assert_eq!(cfg.upstreams.len(), 1);
        assert_eq!(cfg.upstreams[0].name, "svc/default/web:80");
        assert_eq!(cfg.upstreams[0].peers.len(), 1);
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.routes[0].path_prefix, "/");
        assert!(cfg.routes[0].host.is_none());
        assert_eq!(cfg.plugins.dir, plugins_noop_dir().to_string_lossy());
    }

    #[test]
    fn nodeport_config_empty_peers_stays_valid_and_empty() {
        let listen: SocketAddr = "127.0.0.1:30080".parse().unwrap();
        let cfg = nodeport_config(listen, &UpstreamRef::port("default/web", 80), &[]);
        validate(&cfg).expect("empty config valid");
        assert!(cfg.upstreams.is_empty() && cfg.routes.is_empty());
    }

    #[test]
    fn ingress_config_emits_host_routes_and_default_backend() {
        let listen: SocketAddr = "127.0.0.1:30080".parse().unwrap();
        let t = table(
            vec![
                rule(
                    HostMatcher::new(""),
                    PathMatcher::new("Prefix", "/"),
                    "catch",
                ),
                rule(
                    HostMatcher::new("api.io"),
                    PathMatcher::new("Prefix", "/v1"),
                    "api",
                ),
                rule(
                    HostMatcher::new("*.io"),
                    PathMatcher::new("Prefix", "/w"),
                    "wild",
                ),
            ],
            Some("fallback"),
        );
        let cfg = ingress_config(listen, &expressible(&t), &peers);
        validate(&cfg).expect("ingress config valid");
        // Wildcard rule dropped; 2 host-class rules + default backend route.
        assert_eq!(cfg.upstreams.len(), 3, "api + catch + fallback");
        let hosts: Vec<Option<&String>> = cfg.routes.iter().map(|r| r.host.as_ref()).collect();
        assert!(hosts.contains(&Some(&"api.io".to_string())));
        assert!(hosts.contains(&None));
        // The catch-all is last (default backend -> "/").
        let last = cfg.routes.last().unwrap();
        assert_eq!(last.path_prefix, "/");
        assert_eq!(last.upstream, "svc/fallback:80");
    }

    #[test]
    fn exact_path_gets_extension_fallback_route() {
        let listen: SocketAddr = "127.0.0.1:30081".parse().unwrap();
        let t = table(
            vec![
                rule(
                    HostMatcher::new("api.io"),
                    PathMatcher::new("Exact", "/x"),
                    "exact",
                ),
                rule(
                    HostMatcher::new(""),
                    PathMatcher::new("Prefix", "/x"),
                    "broad",
                ),
            ],
            None,
        );
        let cfg = ingress_config(listen, &expressible(&t), &peers);
        validate(&cfg).expect("valid");
        let prefixes: Vec<&str> = cfg.routes.iter().map(|r| r.path_prefix.as_str()).collect();
        assert!(prefixes.contains(&"/x"), "exact route emitted");
        assert!(prefixes.contains(&"/x/"), "extension fallback emitted");
        let fallback = cfg.routes.iter().find(|r| r.path_prefix == "/x/").unwrap();
        assert_eq!(fallback.upstream, "svc/broad:80");
    }

    #[test]
    fn empty_peer_upstreams_are_omitted() {
        let listen: SocketAddr = "127.0.0.1:30082".parse().unwrap();
        let t = table(
            vec![rule(
                HostMatcher::new("api.io"),
                PathMatcher::new("Prefix", "/v1"),
                "api",
            )],
            None,
        );
        let cfg = ingress_config(listen, &t, &|_| Vec::new());
        assert!(cfg.upstreams.is_empty());
        assert!(cfg.routes.is_empty());
        validate(&cfg).expect("still valid");
    }

    /// Probe: the generated nodeport config actually ROUTES through the
    /// openrusty runtime (app::router oneshot, no listener needed).
    #[tokio::test]
    async fn generated_config_routes_through_openrusty() {
        use tower::ServiceExt as _;

        let listen: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let up = UpstreamRef::port("default/web", 80);
        let peers = weighted_peers(&["127.0.0.1:39999"]);
        let cfg = nodeport_config(listen, &up, &peers);
        let app = openrusty_server::state::from_config(cfg, std::path::PathBuf::from("probe"))
            .expect("bootstrap");
        let svc = openrusty_server::app::router(app);
        let req = axum::extract::Request::builder()
            .uri("/")
            .header("host", "test")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = svc.oneshot(req).await.expect("oneshot");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .expect("body");
        // No live peer at :39999 -> connect failure -> openrusty 502/504,
        // but NEVER 404 (a 404 would mean the route did not match).
        assert!(
            !bytes.windows(3).any(|w| w == b"404"),
            "route did not match"
        );
    }

    #[test]
    fn expressible_drops_wildcard_hosts() {
        let t = table(
            vec![
                rule(
                    HostMatcher::new("*.io"),
                    PathMatcher::new("Prefix", "/"),
                    "wild",
                ),
                rule(
                    HostMatcher::new("a.io"),
                    PathMatcher::new("Prefix", "/"),
                    "exact",
                ),
            ],
            None,
        );
        let kept = expressible(&t);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept.rules()[0].upstream.service, "exact");
    }

    #[test]
    fn nodeport_config_carries_weights() {
        let listen: SocketAddr = "127.0.0.1:30080".parse().unwrap();
        let up = UpstreamRef::port("default/web", 80);
        let peers = vec![
            PeerWeight {
                addr: "127.0.0.1:9001".parse().unwrap(),
                weight: 45,
            },
            PeerWeight {
                addr: "127.0.0.1:9002".parse().unwrap(),
                weight: 10,
            },
        ];
        let cfg = nodeport_config(listen, &up, &peers);
        validate(&cfg).expect("weighted config valid");
        let ws: Vec<u32> = cfg.upstreams[0].peers.iter().map(|p| p.weight).collect();
        assert_eq!(ws, vec![45, 10]);
    }

    #[test]
    fn exact_fallback_index_matches_linear_scan_identically() {
        let mut t = RouteTable::new();
        t.push(rule(
            HostMatcher::Any,
            PathMatcher::new("Prefix", "/"),
            "root",
        ));
        t.push(rule(
            HostMatcher::Any,
            PathMatcher::new("Prefix", "/api"),
            "api",
        ));
        t.push(rule(
            HostMatcher::Any,
            PathMatcher::new("Prefix", "/api/v1"),
            "v1",
        ));
        t.push(rule(
            HostMatcher::Any,
            PathMatcher::new("Prefix", "/api/v1/"),
            "v1-slash",
        ));
        t.push(rule(
            HostMatcher::Any,
            PathMatcher::new("Exact", "/api/v1/x/"),
            "exact-slash",
        ));
        t.push(rule(
            HostMatcher::Exact("h.io".into()),
            PathMatcher::new("Prefix", "/api/v1/x"),
            "host-only",
        ));
        let t = t.with_default(UpstreamRef::port("def", 80)).finalise();

        let linear = |path: &str| -> Option<UpstreamRef> {
            let probe = format!("{}/", path.trim_end_matches('/'));
            let mut best: Option<(usize, &UpstreamRef)> = None;
            for r in t.rules() {
                if !matches!(r.host, HostMatcher::Any) {
                    continue;
                }
                if r.path.matches(&probe) {
                    let len = r.path.len();
                    if best.map(|(bl, _)| len >= bl).unwrap_or(true) {
                        best = Some((len, &r.upstream));
                    }
                }
            }
            best.map(|(_, u)| u.clone())
                .or_else(|| t.default_upstream().cloned())
        };

        let idx = ExactFallbackIndex::build(&t);
        for probe_path in [
            "/",
            "/other",
            "/api",
            "/api/v1",
            "/api/v1/x",
            "/api/v1/x/",
            "/api/v1/y",
        ] {
            assert_eq!(
                idx.lookup(probe_path).cloned(),
                linear(probe_path),
                "mismatch for {probe_path}"
            );
        }
    }

    #[test]
    #[ignore]
    fn bench_exact_fallback_2000_rules() {
        let mut t = RouteTable::new();
        for i in 0..1000usize {
            t.push(rule(
                HostMatcher::Any,
                PathMatcher::new(
                    "Prefix",
                    &format!("/api/v1/grp-{:02}/sub-{:03}", i % 50, i % 200),
                ),
                &format!("svc-{:03}", i % 200),
            ));
            t.push(rule(
                HostMatcher::Exact(format!("app-{:02}.k3as.local", i % 40)),
                PathMatcher::new("Exact", &format!("/api/v1/grp-{:02}/item-{i:04}", i % 50)),
                &format!("svc-{:03}", i % 200),
            ));
        }
        let t = t.with_default(UpstreamRef::port("svc-000", 80)).finalise();
        let exact_paths: Vec<String> = t
            .rules()
            .iter()
            .filter_map(|r| match &r.path {
                PathMatcher::Exact(p) => Some(p.clone()),
                _ => None,
            })
            .collect();

        let t0 = std::time::Instant::now();
        let mut legacy_hits = 0usize;
        for p in &exact_paths {
            let probe = format!("{}/", p.trim_end_matches('/'));
            let mut best: Option<(usize, &UpstreamRef)> = None;
            for r in t.rules() {
                if !matches!(r.host, HostMatcher::Any) {
                    continue;
                }
                if r.path.matches(&probe) {
                    let len = r.path.len();
                    if best.map(|(bl, _)| len >= bl).unwrap_or(true) {
                        best = Some((len, &r.upstream));
                    }
                }
            }
            if best.is_some() || t.default_upstream().is_some() {
                legacy_hits += 1;
            }
        }
        let legacy_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        let idx = ExactFallbackIndex::build(&t);
        let mut fast_hits = 0usize;
        for p in &exact_paths {
            if idx.lookup(p).is_some() {
                fast_hits += 1;
            }
        }
        let fast_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(legacy_hits, fast_hits);
        let speedup = legacy_ms / fast_ms.max(0.001);
        println!(
            "BENCH_JSON: {{\"bench\":\"router_exact_fallback_2000\",\"exact_paths\":{},\"before_ms\":{legacy_ms:.3},\"after_ms\":{fast_ms:.3},\"speedup\":{speedup:.1}}}",
            exact_paths.len()
        );
    }
}
