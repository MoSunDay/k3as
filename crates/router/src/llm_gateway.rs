//! Dedicated built-in openrusty LLM Router listener (`0.0.0.0:8180` parity, TODO **05-2**).
//!
//! Layers pure model-aware routing, aggregated `GET /v1/models`, sticky `"model": "auto"`
//! & `/sessions/<salt>` dispatch, and zero-endpoint 503 gating directly in front of an
//! `openrusty_server` instance armed with `vllm-kv-scheduler.wasm` (`body:cache_salt`,
//! `prompt_cache_key`, `session_id`) and zero-buffer SSE streaming (`timeout_ms = 3600000`).
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST, TRANSFER_ENCODING};
use axum::http::{HeaderValue, Method, Response, StatusCode};
use infra::Shutdown;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower::{Service, ServiceExt};

use crate::llm_watch::{
    compile_llm_openrusty_config, llm_table_fingerprint, render_aggregated_models_json,
    resolve_model_internal_host, resolve_model_pool, LlmRouteTable,
};
use crate::plugins::{KvSchedulerConfig, RouterPluginsSpec};
use crate::serve;

const MAX_ROUTING_BODY_BYTES: usize = 16 * 1024 * 1024;
const STICKY_TTL: Duration = Duration::from_secs(300);
const STICKY_MAX_ENTRIES: usize = 4096;

/// Handle to a running built-in LLM Router gateway listener.
pub struct LlmGatewayHandle {
    addr: SocketAddr,
    join: JoinHandle<()>,
}

impl LlmGatewayHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn wait(self) {
        let _ = self.join.await;
    }
}

type SaltStickyMap = Arc<Mutex<HashMap<String, (String, Instant)>>>;

/// Pure routing hints extracted from an OpenAI-compatible JSON request body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestRoutingHints {
    pub model: Option<String>,
    pub salt: Option<String>,
}

/// Extract `model` and the first non-empty salt key (`cache_salt`, `prompt_cache_key`,
/// `session_id`) from a JSON request body (pure).
pub fn extract_routing_hints(body: &[u8]) -> RequestRoutingHints {
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return RequestRoutingHints::default();
    };
    let str_field = |k: &str| {
        val.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let model = str_field("model");
    let salt = str_field("cache_salt")
        .or_else(|| str_field("prompt_cache_key"))
        .or_else(|| str_field("session_id"));
    RequestRoutingHints { model, salt }
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn sticky_get(map: &SaltStickyMap, salt: &str) -> Option<String> {
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some((host, exp)) = g.get(salt) {
        if *exp > now {
            return Some(host.clone());
        }
    }
    g.remove(salt);
    None
}

fn sticky_put(map: &SaltStickyMap, salt: &str, host: &str) {
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if g.len() >= STICKY_MAX_ENTRIES {
        g.retain(|_, (_, exp)| *exp > now);
        if g.len() >= STICKY_MAX_ENTRIES {
            g.clear();
        }
    }
    g.insert(salt.to_string(), (host.to_string(), now + STICKY_TTL));
}

fn is_inference_post(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/v1/chat/completions"
                | "/v1/completions"
                | "/v1/responses"
                | "/v1/embeddings"
                | "/completion"
        )
}

#[derive(Clone)]
struct LlmDispatchService {
    inner: axum::Router,
    table_rx: watch::Receiver<Arc<LlmRouteTable>>,
    sticky: SaltStickyMap,
}

impl Service<Request> for LlmDispatchService {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let inner = self.inner.clone();
        let table = self.table_rx.borrow().clone();
        let sticky = self.sticky.clone();
        Box::pin(async move { Ok(dispatch_request(inner, table, sticky, req).await) })
    }
}

async fn dispatch_request(
    inner: axum::Router,
    table: Arc<LlmRouteTable>,
    sticky: SaltStickyMap,
    mut req: Request,
) -> Response<Body> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    if method == Method::GET && path == "/health" {
        let models: Vec<&str> = table.models.iter().map(|m| m.alias.as_str()).collect();
        if table.all_peers.is_empty() {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({"status": "unavailable", "ready_instances": 0, "models": []}),
            );
        }
        return json_response(
            StatusCode::OK,
            &json!({"status": "ok", "ready_instances": table.ready_instances, "models": models}),
        );
    }

    if table.all_peers.is_empty() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "error": {
                    "message": "no Ready Llm endpoints available",
                    "type": "service_unavailable"
                }
            }),
        );
    }

    if method == Method::GET && path == "/v1/models" {
        return json_response(StatusCode::OK, &render_aggregated_models_json(&table));
    }

    if is_inference_post(&method, &path) {
        let (mut parts, body) = req.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, MAX_ROUTING_BODY_BYTES).await else {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({"error": {"message": "request body exceeds 16MiB limit", "type": "invalid_request_error"}}),
            );
        };
        let hints = extract_routing_hints(&bytes);
        let target_host = match hints.model.as_deref() {
            Some(m) if !m.eq_ignore_ascii_case("auto") => {
                let Some(pool) = resolve_model_pool(&table, m) else {
                    let avail: Vec<&str> = table.models.iter().map(|p| p.alias.as_str()).collect();
                    return json_response(
                        StatusCode::NOT_FOUND,
                        &json!({
                            "error": {
                                "message": format!("model {m:?} not found on any Ready Llm"),
                                "type": "invalid_request_error",
                                "available_models": avail,
                            }
                        }),
                    );
                };
                if let Some(salt) = hints.salt.as_deref() {
                    sticky_put(&sticky, salt, &pool.alias);
                }
                Some(pool.internal_host.clone())
            }
            _ => hints
                .salt
                .as_deref()
                .and_then(|s| sticky_get(&sticky, s))
                .and_then(|alias| resolve_model_internal_host(&table, &alias))
                .map(str::to_string),
        };
        parts.headers.remove(TRANSFER_ENCODING);
        if let Ok(cl) = HeaderValue::from_str(&bytes.len().to_string()) {
            parts.headers.insert(CONTENT_LENGTH, cl);
        }
        if let Some(host) = target_host {
            if let Ok(hv) = HeaderValue::from_str(&host) {
                parts.headers.insert(HOST, hv);
            }
        } else {
            parts.headers.remove(HOST);
        }
        let rebuilt = Request::from_parts(parts, Body::from(bytes));
        return inner.oneshot(rebuilt).await.unwrap_or_else(|e| match e {});
    }

    // `/sessions/<salt>`: tag `query:cache_salt` so vllm-kv-scheduler hits the pinned replica.
    if let Some(raw_salt) = path.strip_prefix("/sessions/").filter(|s| !s.is_empty()) {
        let pq = format!("{path}?cache_salt={raw_salt}");
        if req.uri().query().is_none() {
            if let Ok(uri) = pq.parse() {
                *req.uri_mut() = uri;
            }
        }
        if let Some(host) = sticky_get(&sticky, raw_salt)
            .and_then(|alias| resolve_model_internal_host(&table, &alias))
            .map(str::to_string)
        {
            if let Ok(hv) = HeaderValue::from_str(&host) {
                req.headers_mut().insert(HOST, hv);
            }
            return inner.oneshot(req).await.unwrap_or_else(|e| match e {});
        }
        if table.models.len() > 1 && matches!(method, Method::GET | Method::DELETE) {
            let (parts, _body) = req.into_parts();
            let mut last = None;
            for m in &table.models {
                let mut p = parts.clone();
                if let Ok(hv) = HeaderValue::from_str(&m.internal_host) {
                    p.headers.insert(HOST, hv);
                }
                let probe_req = Request::from_parts(p, Body::empty());
                let resp = inner
                    .clone()
                    .oneshot(probe_req)
                    .await
                    .unwrap_or_else(|e| match e {});
                if resp.status() != StatusCode::NOT_FOUND {
                    sticky_put(&sticky, raw_salt, &m.alias);
                    return resp;
                }
                last = Some(resp);
            }
            if let Some(r) = last {
                return r;
            }
            return json_response(
                StatusCode::NOT_FOUND,
                &json!({"error": "session not found"}),
            );
        }
    }

    // Clear external Host so host-less `llm-all` route matches cleanly.
    let mut r = req;
    r.headers_mut().remove(HOST);
    inner.oneshot(r).await.unwrap_or_else(|e| match e {})
}

/// Bind and run the built-in openrusty LLM Router listener with live hot-reloading.
pub async fn spawn_llm_gateway(
    listen: SocketAddr,
    mut rx: watch::Receiver<Arc<LlmRouteTable>>,
    plugins: RouterPluginsSpec,
    shutdown: Shutdown,
) -> std::io::Result<LlmGatewayHandle> {
    let effective_plugins = match plugins {
        RouterPluginsSpec::Disabled => {
            RouterPluginsSpec::VllmKvScheduler(KvSchedulerConfig::default())
        }
        other => other,
    };
    let listener = serve::bind(listen).await?;
    let bound = listener.local_addr()?;

    let initial = rx.borrow_and_update().clone();
    let mut last_fp = llm_table_fingerprint(bound, &initial);
    let init_cfg = compile_llm_openrusty_config(bound, &initial, &effective_plugins)
        .map_err(std::io::Error::other)?;
    let app = openrusty_server::state::from_config(init_cfg, PathBuf::from("k3as-llm-router"))
        .map_err(|e| std::io::Error::other(format!("llm router bootstrap: {e}")))?;
    let (applied_tx, applied_rx) = watch::channel(initial.clone());

    let svc = LlmDispatchService {
        inner: openrusty_server::app::router(app.clone()),
        table_rx: applied_rx,
        sticky: Arc::new(Mutex::new(HashMap::new())),
    };

    tracing::info!(
        target: "init-pro",
        %bound,
        ready_llms = initial.ready_instances,
        models = initial.models.len(),
        "built-in openrusty LLM router listening (TODO 05-2)"
    );

    let reload_shutdown = shutdown.clone();
    let reload_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = reload_shutdown.cancelled() => return,
                changed = rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            let next = rx.borrow_and_update().clone();
            let fp = llm_table_fingerprint(bound, &next);
            if fp == last_fp {
                continue;
            }
            match compile_llm_openrusty_config(bound, &next, &effective_plugins) {
                Ok(cfg) => match openrusty_server::reload::apply_config(&app, &cfg).await {
                    Ok(_) => {
                        last_fp = fp;
                        let ready_llms = next.ready_instances;
                        let models = next.models.len();
                        let _ = applied_tx.send_replace(next);
                        tracing::info!(
                            target: "init-pro",
                            %bound,
                            ready_llms,
                            models,
                            "LLM router config hot-applied"
                        );
                    }
                    Err(e) => tracing::warn!(
                        target: "init-pro",
                        %bound,
                        error = %e,
                        "LLM router hot-apply failed; keeping last serving snapshot"
                    ),
                },
                Err(e) => tracing::warn!(
                    target: "init-pro",
                    %bound,
                    error = %e,
                    "LLM router config compile failed"
                ),
            }
        }
    });

    let serve_shutdown = shutdown.clone();
    let join = tokio::spawn(async move {
        serve::serve_until(listener, svc, serve_shutdown).await;
        let _ = reload_task.await;
    });

    Ok(LlmGatewayHandle { addr: bound, join })
}
