//! Pure `init-pro.io/v1 Llm` endpoint parser, route-table compiler, and openrusty
//! `Config` generator (TODO **05-2**).
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use openrusty_core::config::{Config, RouteConfig, UpstreamConfig};
use serde_json::{json, Value};

use crate::gateway_config::{llm_gateway_config, llm_upstream_config};
use crate::plugins::{KvSchedulerConfig, RouterPluginsSpec};
use crate::split::PeerWeight;

/// Long streaming timeout (1h) matching standalone openrusty for SSE/long-context LLM decode.
pub const LLM_STREAM_TIMEOUT_MS: u64 = 3_600_000;

/// Pure parsed projection of one `init-pro.io/v1 Llm` object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmEndpointView {
    pub key: String,
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub phase: String,
    pub expose_via_router: bool,
    pub cache_salt_affinity: bool,
    pub router_host: Option<String>,
    pub router_path_prefix: String,
    pub peer_addr: Option<SocketAddr>,
    pub loaded_models: Vec<String>,
    pub resident_models: Vec<String>,
    pub declared_models: Vec<String>,
    pub max_context_tokens: Option<u64>,
}

/// Map of `namespace/name` -> parsed [`LlmEndpointView`].
pub type LlmMap = BTreeMap<String, LlmEndpointView>;

/// One compiled model-scoped backend pool for model-aware dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmModelPool {
    pub alias: String,
    pub internal_host: String,
    pub upstream_name: String,
    pub peers: Vec<SocketAddr>,
    pub max_context_tokens: u64,
    pub gpu_resident: bool,
}

/// Immutable compiled routing snapshot consumed by [`crate::llm_gateway`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LlmRouteTable {
    pub all_peers: Vec<SocketAddr>,
    pub models: Vec<LlmModelPool>,
    pub alias_to_host: BTreeMap<String, String>,
    pub ready_instances: usize,
    pub cache_salt_affinity: bool,
}

fn parse_endpoint_addr(raw: &str) -> Option<SocketAddr> {
    let trimmed = raw.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    without_scheme.split('/').next()?.parse::<SocketAddr>().ok()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Pure parser from raw `init-pro.io/v1 Llm` JSON into [`LlmEndpointView`].
pub fn parse_llm_endpoint(raw: &Value) -> Option<LlmEndpointView> {
    let name = raw.pointer("/metadata/name").and_then(Value::as_str)?;
    if name.is_empty() {
        return None;
    }
    let namespace = raw
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let uid = raw
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or(name)
        .to_string();
    let phase = raw
        .pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or("Pending")
        .to_string();
    let deleting = raw
        .pointer("/metadata/deletionTimestamp")
        .map(|v| !v.is_null())
        .unwrap_or(false);
    let effective_phase = if deleting {
        "Terminating".to_string()
    } else {
        phase
    };
    let expose_via_router = raw
        .pointer("/spec/serve/exposeViaRouter")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cache_salt_affinity = raw
        .pointer("/spec/serve/cacheSaltAffinity")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let router_host = raw
        .pointer("/spec/serve/routerHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let router_path_prefix = raw
        .pointer("/spec/serve/routerPathPrefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/v1")
        .to_string();
    let peer_addr = raw
        .pointer("/status/endpoint")
        .and_then(Value::as_str)
        .and_then(parse_endpoint_addr);
    let loaded_models = str_list(raw.pointer("/status/loadedModels"));
    let resident_models = str_list(raw.pointer("/status/residentModels"));
    let declared_models = raw
        .pointer("/spec/models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("alias").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let max_context_tokens = raw
        .pointer("/status/metrics/maxContextTokens")
        .and_then(Value::as_u64);

    Some(LlmEndpointView {
        key: format!("{namespace}/{name}"),
        name: name.to_string(),
        namespace,
        uid,
        phase: effective_phase,
        expose_via_router,
        cache_salt_affinity,
        router_host,
        router_path_prefix,
        peer_addr,
        loaded_models,
        resident_models,
        declared_models,
        max_context_tokens,
    })
}

/// True iff this `Llm` instance is Ready, opted into Router exposure, and has a peer address.
/// `Terminating`, `Degraded`, `Failed`, `Loading`, `Pending` are strictly excluded.
pub fn is_routable_llm(v: &LlmEndpointView) -> bool {
    v.phase == "Ready" && v.expose_via_router && v.peer_addr.is_some()
}

/// Pure compiler folding all observed `Llm` objects into a deduplicated [`LlmRouteTable`].
pub fn compile_llm_table(map: &LlmMap) -> LlmRouteTable {
    let mut all_peers_set: BTreeSet<SocketAddr> = BTreeSet::new();
    let mut per_model: BTreeMap<String, (BTreeSet<SocketAddr>, u64, bool)> = BTreeMap::new();
    let mut ready_instances = 0usize;
    let mut cache_salt_affinity = false;

    for v in map.values() {
        if !is_routable_llm(v) {
            continue;
        }
        let Some(addr) = v.peer_addr else {
            continue;
        };
        ready_instances += 1;
        cache_salt_affinity |= v.cache_salt_affinity;
        all_peers_set.insert(addr);

        let loaded_set: BTreeSet<&str> = v.loaded_models.iter().map(String::as_str).collect();
        let mut aliases: BTreeSet<String> = BTreeSet::new();
        for m in v
            .loaded_models
            .iter()
            .chain(v.resident_models.iter())
            .chain(v.declared_models.iter())
        {
            aliases.insert(m.clone());
        }
        let ctx = v.max_context_tokens.unwrap_or(0);
        for alias in aliases {
            let entry = per_model
                .entry(alias.clone())
                .or_insert_with(|| (BTreeSet::new(), 0, false));
            entry.0.insert(addr);
            entry.1 = entry.1.max(ctx);
            if loaded_set.contains(alias.as_str()) {
                entry.2 = true;
            }
        }
    }

    let mut models = Vec::with_capacity(per_model.len());
    let mut alias_to_host = BTreeMap::new();
    for (alias, (peers_set, max_ctx, gpu_resident)) in per_model {
        let tag = alias_tag(&alias);
        let internal_host = format!("m-{tag}.llm.internal");
        let upstream_name = format!("llm-{tag}");
        let peers: Vec<SocketAddr> = peers_set.into_iter().collect();
        alias_to_host.insert(alias.clone(), internal_host.clone());
        alias_to_host.insert(alias.to_ascii_lowercase(), internal_host.clone());
        models.push(LlmModelPool {
            alias,
            internal_host,
            upstream_name,
            peers,
            max_context_tokens: max_ctx,
            gpu_resident,
        });
    }

    LlmRouteTable {
        all_peers: all_peers_set.into_iter().collect(),
        models,
        alias_to_host,
        ready_instances,
        cache_salt_affinity,
    }
}

fn alias_tag(alias: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in alias.as_bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Resolve a requested OpenAI `model` field (exact, case-insensitive, or basename)
/// to its [`LlmModelPool`] (pure).
pub fn resolve_model_pool<'a>(table: &'a LlmRouteTable, model: &str) -> Option<&'a LlmModelPool> {
    let host = resolve_model_internal_host(table, model)?;
    table.models.iter().find(|m| m.internal_host == host)
}

/// Resolve a requested OpenAI `model` field (exact, case-insensitive, or basename)
/// to its internal openrusty host route (pure).
pub fn resolve_model_internal_host<'a>(table: &'a LlmRouteTable, model: &str) -> Option<&'a str> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    if let Some(h) = table.alias_to_host.get(trimmed) {
        return Some(h.as_str());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(h) = table.alias_to_host.get(&lower) {
        return Some(h.as_str());
    }
    let base = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    table.alias_to_host.get(&base).map(String::as_str)
}

/// Deterministic FNV-1a fingerprint so identical reconciles skip openrusty reload (pure).
pub fn llm_table_fingerprint(listen: SocketAddr, table: &LlmRouteTable) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
    };
    mix(listen.to_string().as_bytes());
    mix(&[u8::from(table.cache_salt_affinity)]);
    for p in &table.all_peers {
        mix(p.to_string().as_bytes());
    }
    for m in &table.models {
        mix(m.alias.as_bytes());
        mix(m.internal_host.as_bytes());
        for p in &m.peers {
            mix(p.to_string().as_bytes());
        }
    }
    h
}

/// Compile the aggregated OpenAI `GET /v1/models` JSON response (pure).
pub fn render_aggregated_models_json(table: &LlmRouteTable) -> Value {
    let data: Vec<Value> = table
        .models
        .iter()
        .map(|m| {
            let status = if m.gpu_resident {
                "gpu_resident"
            } else {
                "ram_cached"
            };
            json!({
                "id": m.alias,
                "object": "model",
                "owned_by": "orlm",
                "max_model_len": m.max_context_tokens,
                "status": status,
                "endpoints": m.peers.len(),
            })
        })
        .collect();
    json!({ "object": "list", "data": data })
}

/// Compile an openrusty [`Config`] for the live [`LlmRouteTable`] with model-scoped
/// host routes, `llm-all` catch-all routes, 1h streaming timeouts, and KV-scheduler plugin.
pub fn compile_llm_openrusty_config(
    listen: SocketAddr,
    table: &LlmRouteTable,
    plugins: &RouterPluginsSpec,
) -> Result<Config, String> {
    let effective_plugins = match plugins {
        RouterPluginsSpec::Disabled if table.cache_salt_affinity => {
            RouterPluginsSpec::VllmKvScheduler(KvSchedulerConfig::default())
        }
        other => other.clone(),
    };
    if table.all_peers.is_empty() {
        return llm_gateway_config(listen, Vec::new(), Vec::new(), &effective_plugins);
    }
    let mut upstreams: Vec<UpstreamConfig> = Vec::with_capacity(table.models.len() + 1);
    let mut routes: Vec<RouteConfig> = Vec::with_capacity(table.models.len() * 4 + 4);

    for m in &table.models {
        if m.peers.is_empty() {
            continue;
        }
        let peers: Vec<PeerWeight> = m
            .peers
            .iter()
            .map(|&addr| PeerWeight { addr, weight: 1 })
            .collect();
        upstreams.push(llm_upstream_config(&m.upstream_name, &peers));
        for prefix in ["/v1", "/sessions", "/contexts", "/"] {
            routes.push(RouteConfig {
                path_prefix: prefix.to_string(),
                host: Some(m.internal_host.clone()),
                upstream: m.upstream_name.clone(),
                timeout_ms: LLM_STREAM_TIMEOUT_MS,
                exact: false,
            });
        }
    }

    let all_weighted: Vec<PeerWeight> = table
        .all_peers
        .iter()
        .map(|&addr| PeerWeight { addr, weight: 1 })
        .collect();
    upstreams.push(llm_upstream_config("llm-all", &all_weighted));
    for prefix in ["/v1", "/sessions", "/contexts", "/"] {
        routes.push(RouteConfig {
            path_prefix: prefix.to_string(),
            host: None,
            upstream: "llm-all".to_string(),
            timeout_ms: LLM_STREAM_TIMEOUT_MS,
            exact: false,
        });
    }
    llm_gateway_config(listen, upstreams, routes, &effective_plugins)
}
