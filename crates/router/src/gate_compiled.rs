//! Pre-compiled, zero-allocation Ingress gate table & router runtime sizing (TODO 04-1).
//!
//! Moves every per-request allocation and lookup out of `GatedRouter::call` into
//! the rare Ingress/Endpoints fold path (`gateway.rs`):
//! - Exact-host `HashMap<String, Vec<usize>>` bucket lookup (O(1) vs O(N) scan)
//! - Stack-allocated `[u8; 256]` ASCII host lowercasing (zero heap alloc)
//! - Pre-computed `has_live_peers` per rule and default backend (zero `resolve_with_state` per request)
//! - Pre-computed `internal_host` `HeaderValue`, `strip_prefix` `HeaderValue`,
//!   and pre-parsed response `(HeaderName, HeaderValue)` pairs.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use axum::http::header::{HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::response::Response;

use crate::endpoints::{resolve_with_state, ResolverState};
use crate::ingress_policy::RoutePolicy;
use crate::route::{HostMatcher, PathMatcher, RouteTable};

/// Multi-thread Tokio worker count for the NodePort/Ingress and ClusterIP planes.
/// Configurable via `INIT_PRO_ROUTER_WORKERS`; defaults to `available_parallelism().clamp(2, 8)`.
pub fn router_worker_threads() -> usize {
    if let Ok(raw) = std::env::var("INIT_PRO_ROUTER_WORKERS") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            if n > 0 {
                return n.clamp(1, 64);
            }
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

/// One pre-compiled Ingress rule ready for zero-allocation hot-path gating.
#[derive(Clone, Debug)]
pub struct CompiledRule {
    pub host: HostMatcher,
    pub path: PathMatcher,
    pub has_live_peers: bool,
    pub policy: Arc<RoutePolicy>,
    pub strip_prefix_hdr: Option<HeaderValue>,
    pub internal_host_hdr: Option<HeaderValue>,
    pub response_headers: Arc<Vec<(HeaderName, HeaderValue)>>,
}

/// Result of one [`CompiledGateTable::lookup`] call.
#[derive(Debug)]
pub enum GateMatch<'a> {
    Rule(&'a CompiledRule),
    DefaultBackend { has_live_peers: bool },
    NoRoute,
}

/// Pre-compiled host+path gate index with baked liveness and pre-parsed headers.
#[derive(Clone, Debug, Default)]
pub struct CompiledGateTable {
    rules: Vec<CompiledRule>,
    exact_hosts: HashMap<String, Vec<usize>>,
    non_exact: Vec<usize>,
    default_has_live_peers: Option<bool>,
}

impl CompiledGateTable {
    /// Compile a finalised [`RouteTable`] against a [`ResolverState`] snapshot,
    /// deduplicating upstream resolution per unique [`crate::route::UpstreamRef`].
    pub fn compile(table: &RouteTable, state: &ResolverState) -> Self {
        let mut live_cache: HashMap<&crate::route::UpstreamRef, bool> = HashMap::new();
        Self::compile_with_liveness(table, |up| {
            *live_cache
                .entry(up)
                .or_insert_with(|| !resolve_with_state(state, up).is_empty())
        })
    }

    /// Compile using a pre-resolved upstream map (avoids duplicate endpoint
    /// lookups in the gateway fold loop, B50c).
    pub(crate) fn compile_with_peers(
        table: &RouteTable,
        peers: &HashMap<crate::route::UpstreamRef, Vec<std::net::SocketAddr>>,
    ) -> Self {
        Self::compile_with_liveness(table, |up| peers.get(up).is_some_and(|v| !v.is_empty()))
    }

    fn compile_with_liveness<'a>(
        table: &'a RouteTable,
        mut has_peers: impl FnMut(&'a crate::route::UpstreamRef) -> bool,
    ) -> Self {
        let mut rules = Vec::with_capacity(table.len());
        let mut exact_hosts: HashMap<String, Vec<usize>> = HashMap::new();
        let mut non_exact = Vec::new();

        for (idx, rule) in table.rules().iter().enumerate() {
            let has_live_peers = has_peers(&rule.upstream);
            let strip_prefix_hdr = rule
                .policy
                .strip_prefix
                .as_deref()
                .and_then(|p| HeaderValue::from_str(p).ok());
            let internal_host_hdr = rule
                .internal_host()
                .and_then(|h| HeaderValue::from_str(&h).ok());
            let response_headers: Vec<(HeaderName, HeaderValue)> = rule
                .policy
                .response_headers
                .iter()
                .filter_map(|(k, v)| {
                    let hn = HeaderName::from_bytes(k.as_bytes()).ok()?;
                    let hv = HeaderValue::from_str(v).ok()?;
                    Some((hn, hv))
                })
                .collect();

            match &rule.host {
                HostMatcher::Exact(h) => {
                    exact_hosts.entry(h.clone()).or_default().push(idx);
                }
                HostMatcher::Wildcard(_) | HostMatcher::Any => {
                    non_exact.push(idx);
                }
            }

            rules.push(CompiledRule {
                host: rule.host.clone(),
                path: rule.path.clone(),
                has_live_peers,
                policy: Arc::new(rule.policy.clone()),
                strip_prefix_hdr,
                internal_host_hdr,
                response_headers: Arc::new(response_headers),
            });
        }

        let default_has_live_peers = table.default_upstream().map(&mut has_peers);

        Self {
            rules,
            exact_hosts,
            non_exact,
            default_has_live_peers,
        }
    }

    /// Single-pass zero-allocation lookup preserving exact `RouteTable::finalise`
    /// specificity order (`Exact` > `Wildcard` > `Any`, then path rank/length).
    pub fn lookup(&self, raw_host: &str, path: &str) -> GateMatch<'_> {
        let bare = strip_host_port(raw_host);
        let mut stack_buf = [0u8; 256];
        let lower_host: Cow<'_, str> = lowercase_ascii_stack(bare, &mut stack_buf);

        if let Some(bucket) = self.exact_hosts.get(lower_host.as_ref()) {
            for &idx in bucket {
                let rule = &self.rules[idx];
                if rule.path.matches(path) {
                    return GateMatch::Rule(rule);
                }
            }
        }
        for &idx in &self.non_exact {
            let rule = &self.rules[idx];
            if non_exact_host_matches(&rule.host, lower_host.as_ref()) && rule.path.matches(path) {
                return GateMatch::Rule(rule);
            }
        }
        match self.default_has_live_peers {
            Some(has_live_peers) => GateMatch::DefaultBackend { has_live_peers },
            None => GateMatch::NoRoute,
        }
    }
}

/// Apply pre-parsed response headers to non-101 upstream responses without reparsing.
pub fn apply_compiled_response_headers(resp: &mut Response, headers: &[(HeaderName, HeaderValue)]) {
    if headers.is_empty() || resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        return;
    }
    let map = resp.headers_mut();
    for (name, val) in headers {
        map.insert(name.clone(), val.clone());
    }
}

/// Strip `:port` from an HTTP `Host` header (IPv6 bracket aware), zero alloc.
fn strip_host_port(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &raw[..=end + 1];
        }
        return raw;
    }
    match raw.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => raw,
    }
}

/// Lowercase ASCII host into stack buffer when `<= 256` bytes (zero heap alloc).
fn lowercase_ascii_stack<'a>(s: &'a str, buf: &'a mut [u8; 256]) -> Cow<'a, str> {
    if !s.bytes().any(|b| b.is_ascii_uppercase()) {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    if bytes.len() <= buf.len() {
        for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
            *dst = src.to_ascii_lowercase();
        }
        if let Ok(lower) = std::str::from_utf8(&buf[..bytes.len()]) {
            return Cow::Borrowed(lower);
        }
    }
    Cow::Owned(s.to_ascii_lowercase())
}

fn non_exact_host_matches(matcher: &HostMatcher, lower_host: &str) -> bool {
    match matcher {
        HostMatcher::Any => true,
        HostMatcher::Wildcard(suffix) => {
            if !lower_host.ends_with(suffix.as_str()) || lower_host.len() <= suffix.len() {
                return false;
            }
            let sep = lower_host.len() - suffix.len() - 1;
            if lower_host.as_bytes()[sep] != b'.' {
                return false;
            }
            let label = &lower_host[..sep];
            !label.is_empty() && !label.contains('.')
        }
        HostMatcher::Exact(h) => lower_host == h.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{RouteRule, UpstreamRef};

    #[test]
    fn compiled_gate_matches_exact_wildcard_any_and_default_in_parity_with_route_table() {
        let mut table = RouteTable::new().with_default(UpstreamRef::port("default/fallback", 80));
        table.push(RouteRule {
            host: HostMatcher::Any,
            path: PathMatcher::new("Prefix", "/"),
            upstream: UpstreamRef::port("default/any", 80),
            origin: "any".into(),
            policy: RoutePolicy::default(),
        });
        table.push(RouteRule {
            host: HostMatcher::Wildcard("k3as.local".into()),
            path: PathMatcher::new("Prefix", "/api"),
            upstream: UpstreamRef::port("default/wild", 80),
            origin: "wild".into(),
            policy: RoutePolicy::default(),
        });
        table.push(RouteRule {
            host: HostMatcher::Exact("app.k3as.local".into()),
            path: PathMatcher::new("Prefix", "/api"),
            upstream: UpstreamRef::port("default/exact", 80),
            origin: "exact".into(),
            policy: RoutePolicy {
                strip_prefix: Some("/api".into()),
                response_headers: vec![("X-Frame-Options".into(), "SAMEORIGIN".into())],
                ..RoutePolicy::default()
            },
        });
        let table = table.finalise();
        let compiled = CompiledGateTable::compile(&table, &ResolverState::default());

        match compiled.lookup("APP.K3AS.LOCAL:8080", "/api/v1") {
            GateMatch::Rule(r) => {
                assert_eq!(r.host, HostMatcher::Exact("app.k3as.local".into()));
                assert!(!r.has_live_peers);
                assert!(r.internal_host_hdr.is_some());
                assert_eq!(r.strip_prefix_hdr.as_ref().unwrap(), "/api");
                assert_eq!(r.response_headers.len(), 1);
            }
            other => panic!("expected exact rule, got {other:?}"),
        }

        match compiled.lookup("foo.k3as.local", "/api/v1") {
            GateMatch::Rule(r) => assert_eq!(r.host, HostMatcher::Wildcard("k3as.local".into())),
            other => panic!("expected wildcard rule, got {other:?}"),
        }

        match compiled.lookup("a.b.k3as.local", "/api/v1") {
            GateMatch::Rule(r) => assert_eq!(r.host, HostMatcher::Any),
            other => panic!("multi-label must fall through wildcard to Any, got {other:?}"),
        }
    }

    #[test]
    fn router_worker_threads_is_bounded_positive() {
        let n = router_worker_threads();
        assert!((1..=64).contains(&n));
    }
}
