//! The gateway 503 gate (workstream A, decision **Q32**; behavior parity
//! with the Lua-era proxy under **Q28**).
//!
//! openrusty answers `502` when a route matches but its upstream has no
//! live peers; the Lua-era NodePort plane answered `503 "no upstream peers
//! available"` (text/plain) while Endpoints were empty, and
//! `service-traffic-e2e.sh` ST2/ST4 gate on that. This tower service wraps
//! the openrusty router and short-circuits to the same 503 whenever the
//! request's target upstream resolves to zero peers — before openrusty's
//! reverse proxy sees it. Requests with no matching route pass through and
//! keep openrusty's own 404.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::Request;
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{header, StatusCode};
use axum::response::Response;
use tower::Service;

use crate::endpoints::{resolve_with_state, EndpointsResolver};
use crate::gate_compiled::{apply_compiled_response_headers, CompiledGateTable, GateMatch};
use crate::ingress_policy::{
    apply_response_headers, denied_response, is_path_denied, rewrite_stripped_uri,
};
use crate::route::{RouteRule, RouteTable, UpstreamRef};

/// Parity with the Lua-era `conn::error_response(503, ...)` body (Q28).
const NO_PEERS_BODY: &str = "no upstream peers available";

/// How a request maps onto the upstreams it may reach *before* proxying.
#[derive(Clone)]
pub(crate) enum GateRoute {
    /// NodePort listener: every request on the port targets this set of
    /// Service ports. Plain listeners carry one entry; a `TrafficSplit`
    /// listener carries the split's backend Services (T8.2, Q57) — the 503
    /// gate fires only when **every** backend is empty. The receiver lets
    /// a split edit swap the set without restarting the listener.
    Any(Arc<tokio::sync::watch::Receiver<Arc<Vec<UpstreamRef>>>>),
    /// Ingress gateway (legacy test seam): consult raw `RouteTable`.
    #[cfg_attr(not(test), allow(dead_code))]
    Table(Arc<tokio::sync::watch::Receiver<Arc<RouteTable>>>),
    /// Ingress gateway (production fast path): pre-compiled host+path gate table
    /// with baked peer liveness and pre-parsed headers (zero alloc per request).
    Compiled(Arc<tokio::sync::watch::Receiver<Arc<CompiledGateTable>>>),
}

impl GateRoute {
    /// A fixed single-target route (tests / callers without a live set).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fixed(upstream: UpstreamRef) -> Self {
        let (_tx, rx) = tokio::sync::watch::channel(Arc::new(vec![upstream]));
        GateRoute::Any(Arc::new(rx))
    }
}

/// Router + gate: an openrusty [`axum::Router`] behind the 503 short-circuit.
#[derive(Clone)]
pub(crate) struct GatedRouter {
    inner: axum::Router,
    route: GateRoute,
    resolver: EndpointsResolver,
}

impl GatedRouter {
    pub(crate) fn new(inner: axum::Router, route: GateRoute, resolver: EndpointsResolver) -> Self {
        Self {
            inner,
            route,
            resolver,
        }
    }

    /// Matched Ingress rule for `req`, when running in `GateRoute::Table` mode.
    fn matched_rule(&self, req: &Request) -> Option<RouteRule> {
        let GateRoute::Table(rx) = &self.route else {
            return None;
        };
        let table = rx.borrow();
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        table.lookup(host, req.uri().path()).cloned()
    }

    /// The upstreams this request may target (empty = no route match).
    fn targets(&self, req: &Request) -> Vec<UpstreamRef> {
        match &self.route {
            GateRoute::Any(rx) => rx.borrow().as_ref().clone(),
            GateRoute::Compiled(_) => Vec::new(),
            GateRoute::Table(rx) => {
                let table = rx.borrow();
                let host = req
                    .headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let path = req.uri().path();
                table
                    .lookup(host, path)
                    .map(|r| vec![r.upstream.clone()])
                    .or_else(|| table.default_upstream().cloned().map(|u| vec![u]))
                    .unwrap_or_default()
            }
        }
    }

    /// 503 short-circuit when every target resolves to zero peers (Q28
    /// parity; a split is healthy while any backend still has peers).
    fn short_circuit(&self, req: &Request) -> Option<Response> {
        let targets = self.targets(req);
        // Only a route-table miss means "openrusty owns the 404": an empty
        // target set on a NodePort listener is a split with every backend
        // disabled (`weight: 0`, Q57), which must answer the Q28 503.
        if targets.is_empty() && matches!(self.route, GateRoute::Table(_)) {
            return None;
        }
        let state = self.resolver.snapshot();
        if targets
            .iter()
            .all(|t| resolve_with_state(&state, t).is_empty())
        {
            Some(no_peers_response())
        } else {
            None
        }
    }
}

/// The Q28-parity 503: text/plain, no upstream peers available.
pub(crate) fn no_peers_response() -> Response {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"))
        .body(axum::body::Body::from(NO_PEERS_BODY))
        .expect("static 503 response builds")
}

impl Service<Request> for GatedRouter {
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        <axum::Router as Service<Request>>::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        if let GateRoute::Compiled(rx) = &self.route {
            let compiled = rx.borrow().clone();
            let host = req
                .headers()
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let path = req.uri().path();
            let resp_headers = match compiled.lookup(host, path) {
                GateMatch::NoRoute => None,
                GateMatch::DefaultBackend { has_live_peers } => {
                    if !has_live_peers {
                        let resp = no_peers_response();
                        return Box::pin(async move { Ok(resp) });
                    }
                    None
                }
                GateMatch::Rule(rule) => {
                    if is_path_denied(&rule.policy, path) {
                        let resp = denied_response(rule.policy.deny_status);
                        return Box::pin(async move { Ok(resp) });
                    }
                    if !rule.has_live_peers {
                        let resp = no_peers_response();
                        return Box::pin(async move { Ok(resp) });
                    }
                    if let Some(orig_host) = req.headers().get(header::HOST).cloned() {
                        req.headers_mut()
                            .entry(HeaderName::from_static("x-forwarded-host"))
                            .or_insert(orig_host);
                    }
                    if let (Some(prefix), Some(ihost)) = (
                        rule.policy.strip_prefix.as_deref(),
                        rule.internal_host_hdr.as_ref(),
                    ) {
                        if let Some(new_uri) = rewrite_stripped_uri(req.uri(), prefix) {
                            *req.uri_mut() = new_uri;
                        }
                        if let Some(pv) = rule.strip_prefix_hdr.as_ref() {
                            req.headers_mut()
                                .insert(HeaderName::from_static("x-forwarded-prefix"), pv.clone());
                        }
                        req.headers_mut().insert(header::HOST, ihost.clone());
                    }
                    (!rule.response_headers.is_empty()).then(|| Arc::clone(&rule.response_headers))
                }
            };
            let mut inner = self.inner.clone();
            return Box::pin(async move {
                let mut resp = Service::call(&mut inner, req).await?;
                if let Some(hdrs) = resp_headers {
                    apply_compiled_response_headers(&mut resp, &hdrs);
                }
                Ok(resp)
            });
        }

        let matched = self.matched_rule(&req);
        if let Some(rule) = matched.as_ref() {
            if is_path_denied(&rule.policy, req.uri().path()) {
                let resp = denied_response(rule.policy.deny_status);
                return Box::pin(async move { Ok(resp) });
            }
        }
        if let Some(resp) = self.short_circuit(&req) {
            return Box::pin(async move { Ok(resp) });
        }
        let policy = matched.as_ref().map(|r| r.policy.clone());
        if let Some(rule) = matched.as_ref() {
            if let Some(orig_host) = req.headers().get(header::HOST).cloned() {
                req.headers_mut()
                    .entry(HeaderName::from_static("x-forwarded-host"))
                    .or_insert(orig_host);
            }
            if let (Some(prefix), Some(ihost)) =
                (rule.policy.strip_prefix.as_deref(), rule.internal_host())
            {
                if let Some(new_uri) = rewrite_stripped_uri(req.uri(), prefix) {
                    *req.uri_mut() = new_uri;
                }
                if let Ok(pv) = HeaderValue::from_str(prefix) {
                    req.headers_mut()
                        .insert(HeaderName::from_static("x-forwarded-prefix"), pv);
                }
                if let Ok(hv) = HeaderValue::from_str(&ihost) {
                    req.headers_mut().insert(header::HOST, hv);
                }
            }
        }
        let mut inner = self.inner.clone();
        Box::pin(async move {
            let mut resp = Service::call(&mut inner, req).await?;
            if let Some(pol) = policy.as_ref() {
                apply_response_headers(&mut resp, pol);
            }
            Ok(resp)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::ResolverState;
    use crate::route::{HostMatcher, PathMatcher, RouteRule};

    /// A resolver over an empty cluster (no Services, no Endpoints).
    fn empty_resolver() -> EndpointsResolver {
        let (state_tx, state_rx) = tokio::sync::watch::channel(Arc::new(ResolverState::default()));
        let (_, ingress_rx) =
            tokio::sync::watch::channel(Arc::new(crate::ingress_watch::IngressMap::default()));
        drop(state_tx);
        EndpointsResolver {
            rx: state_rx,
            ingresses: ingress_rx,
        }
    }

    fn fixed(up: UpstreamRef) -> GateRoute {
        GateRoute::fixed(up)
    }

    fn req(host: &str, path: &str) -> Request {
        Request::builder()
            .uri(path)
            .header(header::HOST, host)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    fn hostless_table(upstream: &str) -> RouteTable {
        let mut t = RouteTable::new();
        t.push(RouteRule {
            host: HostMatcher::Any,
            path: PathMatcher::new("Prefix", "/"),
            upstream: UpstreamRef::port(upstream, 80),
            origin: "test".into(),
            policy: crate::ingress_policy::RoutePolicy::default(),
        });
        t.finalise()
    }

    /// The gate must answer the Lua-era 503 (body + content type) while the
    /// NodePort Service has no Endpoints (ST2/ST4 parity, Q28).
    #[test]
    fn short_circuits_to_503_when_peers_are_empty() {
        let resolver = empty_resolver();
        let gated = GatedRouter::new(
            axum::Router::new(),
            fixed(UpstreamRef::port("default/web", 80)),
            resolver,
        );
        let resp = gated.short_circuit(&req("anything.example", "/")).unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
    }

    /// No route match -> pass through (openrusty owns the 404).
    #[test]
    fn passes_through_when_no_route_matches() {
        let resolver = empty_resolver();
        let (table_tx, table_rx) = tokio::sync::watch::channel(Arc::new(RouteTable::new()));
        let gated = GatedRouter::new(
            axum::Router::new(),
            GateRoute::Table(Arc::new(table_rx)),
            resolver,
        );
        drop(table_tx);
        assert!(gated.short_circuit(&req("h.io", "/x")).is_none());
    }

    /// Table gate: host+path lookup hits the rule's upstream; the default
    /// backend catches host-less requests.
    #[test]
    fn table_gate_resolves_via_host_and_path() {
        let resolver = empty_resolver();
        let (table_tx, table_rx) =
            tokio::sync::watch::channel(Arc::new(hostless_table("default/web")));
        let gated = GatedRouter::new(
            axum::Router::new(),
            GateRoute::Table(Arc::new(table_rx)),
            resolver,
        );
        // Any host matches the host-less rule -> target has no peers -> 503.
        assert!(gated.short_circuit(&req("h.io", "/")).is_some());
        drop(table_tx);
    }

    /// Byte parity of the 503 body with the Lua-era proxy (Q28).
    #[tokio::test]
    async fn body_matches_lua_era_parity_text() {
        let resp = no_peers_response();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024)
            .await
            .expect("read 503 body");
        assert_eq!(&bytes[..], NO_PEERS_BODY.as_bytes());
    }
}
