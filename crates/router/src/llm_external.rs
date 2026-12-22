//! External LAN node LLM/VLM/ASR backend registry for the built-in openrusty
//! LLM Router (TODO **05-2**).
//!
//! Unifies non-ORLM cluster backends (`node04` llama-server + Ollama, `node02`
//! vLLM Qwen3-ASR-1.7B + Ollama) with `node03` k3as `Llm` CRs inside a single
//! [`LlmRouteTable`]. Configured declaratively via `/etc/k3as/llm-external-peers.json`
//! (or `INIT_PRO_LLM_EXTERNAL_PEERS_FILE` / `INIT_PRO_LLM_EXTERNAL_PEERS_JSON`)
//! with hot reload and optional TCP reachability filtering.
#![forbid(unsafe_code)]

use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::Value;

use crate::llm_route::{LlmEndpointView, LlmMap};

/// Default operator config file for LAN external LLM/VLM/ASR backends.
pub const DEFAULT_EXTERNAL_PEERS_FILE: &str = "/etc/k3as/llm-external-peers.json";
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Pure descriptor of one external LAN inference backend (llama-server, vLLM, Ollama).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalLlmPeer {
    pub name: String,
    pub node: String,
    pub addr: SocketAddr,
    pub models: Vec<String>,
    pub max_context_tokens: u64,
    pub cache_salt_affinity: bool,
    pub enabled: bool,
}

/// Pure JSON parser accepting either `{ "peers": [ ... ] }` or a bare JSON array `[ ... ]`.
pub fn parse_external_peers_json(raw: &str) -> Result<Vec<ExternalLlmPeer>, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid external peers json: {e}"))?;
    let items = if let Some(arr) = val.as_array() {
        arr
    } else if let Some(arr) = val.get("peers").and_then(Value::as_array) {
        arr
    } else {
        return Err("external peers json must be an array or {\"peers\": [...]}".to_string());
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if !enabled {
            continue;
        }
        let Some(name) = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(ep_raw) = obj
            .get("endpoint")
            .or_else(|| obj.get("addr"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let cleaned = ep_raw
            .trim()
            .strip_prefix("http://")
            .or_else(|| ep_raw.trim().strip_prefix("https://"))
            .unwrap_or(ep_raw.trim())
            .split('/')
            .next()
            .unwrap_or_default();
        let Ok(addr) = cleaned.parse::<SocketAddr>() else {
            continue;
        };
        let models: Vec<String> = obj
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if models.is_empty() {
            continue;
        }
        let node = obj
            .get("node")
            .and_then(Value::as_str)
            .unwrap_or("external")
            .trim()
            .to_string();
        let max_context_tokens = obj
            .get("max_context_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(8192);
        let cache_salt_affinity = obj
            .get("cache_salt_affinity")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        out.push(ExternalLlmPeer {
            name: name.to_string(),
            node,
            addr,
            models,
            max_context_tokens,
            cache_salt_affinity,
            enabled,
        });
    }
    Ok(out)
}

/// Pure conversion of an [`ExternalLlmPeer`] into a routable [`LlmEndpointView`].
pub fn external_peer_to_view(peer: &ExternalLlmPeer, healthy: bool) -> LlmEndpointView {
    LlmEndpointView {
        key: format!("external/{}", peer.name),
        name: peer.name.clone(),
        namespace: format!("external-{}", peer.node),
        uid: format!("ext-{}", peer.name),
        phase: if healthy {
            "Ready".to_string()
        } else {
            "Degraded".to_string()
        },
        expose_via_router: true,
        cache_salt_affinity: peer.cache_salt_affinity,
        router_host: None,
        router_path_prefix: "/v1".to_string(),
        peer_addr: Some(peer.addr),
        loaded_models: peer.models.clone(),
        resident_models: peer.models.clone(),
        declared_models: peer.models.clone(),
        max_context_tokens: Some(peer.max_context_tokens),
    }
}

/// Pure merge of external LAN peers into an [`LlmMap`] (replaces any prior `external/*`
/// entries while leaving all k3as `Llm` CR entries untouched).
pub fn merge_external_peers(map: &mut LlmMap, peers: &[(ExternalLlmPeer, bool)]) {
    map.retain(|k, _| !k.starts_with("external/"));
    for (peer, healthy) in peers {
        let view = external_peer_to_view(peer, *healthy);
        map.insert(view.key.clone(), view);
    }
}

/// Fast non-blocking TCP connect check (250ms budget) so offline external backends
/// are automatically excluded from `LlmRouteTable` without disrupting healthy nodes.
pub fn probe_peer_tcp(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
}

/// Load external LAN peers from env (`INIT_PRO_LLM_EXTERNAL_PEERS_JSON` or
/// `INIT_PRO_LLM_EXTERNAL_PEERS_FILE`, defaulting to `/etc/k3as/llm-external-peers.json`)
/// and probe TCP reachability for each peer.
pub fn load_and_probe_external_peers() -> Vec<(ExternalLlmPeer, bool)> {
    load_and_probe_external_peers_opt(true)
}

/// Like [`load_and_probe_external_peers`], but only falls back to reading the
/// host file [`DEFAULT_EXTERNAL_PEERS_FILE`] when `load_default_host_file` is
/// `true`. Explicit `INIT_PRO_LLM_EXTERNAL_PEERS_JSON` /
/// `INIT_PRO_LLM_EXTERNAL_PEERS_FILE` env vars are always honored.
pub fn load_and_probe_external_peers_opt(
    load_default_host_file: bool,
) -> Vec<(ExternalLlmPeer, bool)> {
    let raw_opt = std::env::var("INIT_PRO_LLM_EXTERNAL_PEERS_JSON")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let path = std::env::var("INIT_PRO_LLM_EXTERNAL_PEERS_FILE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    load_default_host_file.then(|| DEFAULT_EXTERNAL_PEERS_FILE.to_string())
                })?;
            fs::read_to_string(path).ok()
        });
    let Some(raw) = raw_opt else {
        return Vec::new();
    };
    let peers = match parse_external_peers_json(&raw) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "failed to parse external LLM peers");
            return Vec::new();
        }
    };
    peers
        .into_iter()
        .map(|p| {
            let ok = probe_peer_tcp(p.addr);
            (p, ok)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_route::{compile_llm_table, resolve_model_pool};

    #[test]
    fn merges_three_nodes_external_and_cr_models_cleanly() {
        let raw = r#"{
          "peers": [
            {"name":"node04-llama","node":"node04","endpoint":"http://192.168.31.159:8081","models":["Qwen3.8-27B-TURBO-Fable"],"max_context_tokens":8192},
            {"name":"node04-ollama","node":"node04","endpoint":"192.168.31.159:11434","models":["qwen3:32b","bge-m3:latest"],"max_context_tokens":32768},
            {"name":"node02-asr","node":"node02","endpoint":"192.168.31.57:8000","models":["Qwen/Qwen3-ASR-1.7B"],"max_context_tokens":8192},
            {"name":"node02-ollama","node":"node02","endpoint":"192.168.31.57:11434","models":["qwen2.5vl:7b","qwen3:8b"],"max_context_tokens":32768}
          ]
        }"#;
        let peers = parse_external_peers_json(raw).unwrap();
        assert_eq!(peers.len(), 4);

        let mut map = LlmMap::new();
        let probed: Vec<(ExternalLlmPeer, bool)> = peers
            .into_iter()
            .map(|p| {
                let healthy = p.name != "node02-ollama";
                (p, healthy)
            })
            .collect();
        merge_external_peers(&mut map, &probed);

        let table = compile_llm_table(&map);
        assert_eq!(table.ready_instances, 3);
        assert!(resolve_model_pool(&table, "Qwen3.8-27B-TURBO-Fable").is_some());
        assert!(resolve_model_pool(&table, "Qwen/Qwen3-ASR-1.7B").is_some());
        assert!(resolve_model_pool(&table, "qwen3:32b").is_some());
        // Degraded peer excluded cleanly
        assert!(resolve_model_pool(&table, "qwen2.5vl:7b").is_none());
    }
}
