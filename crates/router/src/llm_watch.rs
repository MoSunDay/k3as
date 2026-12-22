//! In-process storage LIST->WATCH reflector for `init-pro.io/v1 Llm` objects (TODO **05-2**).
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use infra::Shutdown;
use serde_json::Value;
use storage::{KeyPrefix, StorageBackend, WatchEvent};
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use crate::llm_route::{
    compile_llm_openrusty_config, compile_llm_table, is_routable_llm, llm_table_fingerprint,
    parse_llm_endpoint, render_aggregated_models_json, resolve_model_internal_host,
    resolve_model_pool, LlmEndpointView, LlmMap, LlmModelPool, LlmRouteTable,
    LLM_STREAM_TIMEOUT_MS,
};

use crate::llm_external::{load_and_probe_external_peers_opt, merge_external_peers};

const RECONNECT_DELAY: Duration = Duration::from_millis(100);
const EXTERNAL_PROBE_INTERVAL: Duration = Duration::from_secs(10);

/// Storage key prefix for `init-pro.io/v1 Llm` resources.
pub fn llms_prefix() -> KeyPrefix {
    KeyPrefix::new("init-pro.io", "llms", None)
}

/// Fold one JSON watch event (`ADDED`/`MODIFIED`/`DELETED`) into `map` (pure).
pub fn fold_llm_raw(map: &mut LlmMap, kind: &str, obj: &Value) {
    let Some(view) = parse_llm_endpoint(obj) else {
        return;
    };
    if kind.eq_ignore_ascii_case("DELETED") {
        map.remove(&view.key);
    } else {
        map.insert(view.key.clone(), view);
    }
}

fn ns_name_from_storage_key(key: &str) -> Option<String> {
    let mut parts = key.rsplitn(3, '/');
    let name = parts.next()?;
    let ns = parts.next()?;
    if name.is_empty() || ns.is_empty() {
        return None;
    }
    Some(format!("{ns}/{name}"))
}

/// Spawn an in-process LIST->WATCH reflector over `StorageBackend`.
/// Does NOT implicitly read host `/etc/k3as/llm-external-peers.json` (explicit
/// env overrides still apply); production CLI callers opt into the host file
/// via [`supervise_llm_storage_with_host_peers`].
pub fn supervise_llm_storage(
    store: Arc<dyn StorageBackend>,
    shutdown: Shutdown,
) -> (watch::Receiver<Arc<LlmRouteTable>>, JoinHandle<()>) {
    supervise_llm_storage_with_host_peers(store, false, shutdown)
}

/// Same as [`supervise_llm_storage`], with explicit opt-in for loading
/// `/etc/k3as/llm-external-peers.json` when no env override is configured.
pub fn supervise_llm_storage_with_host_peers(
    store: Arc<dyn StorageBackend>,
    load_default_host_file: bool,
    shutdown: Shutdown,
) -> (watch::Receiver<Arc<LlmRouteTable>>, JoinHandle<()>) {
    let (tx, rx) = watch::channel(Arc::new(LlmRouteTable::default()));
    let state = Arc::new(Mutex::new(LlmMap::new()));
    let handle = tokio::spawn(async move {
        let prefix = llms_prefix();
        loop {
            let (listed, rev) = tokio::select! {
                _ = shutdown.cancelled() => return,
                r = store.list_shared_with_revision(&prefix) => match r {
                    Ok(v) => v,
                    Err(_) => {
                        tokio::time::sleep(RECONNECT_DELAY).await;
                        continue;
                    }
                }
            };
            let ext_peers = tokio::task::spawn_blocking(move || {
                load_and_probe_external_peers_opt(load_default_host_file)
            })
            .await
            .unwrap_or_default();
            {
                let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                map.clear();
                for entry in listed {
                    if let Some(view) = parse_llm_endpoint(&entry.value) {
                        map.insert(view.key.clone(), view);
                    }
                }
                merge_external_peers(&mut map, &ext_peers);
                let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
            }
            let mut stream = match store.watch(&prefix, Some(rev.saturating_add(1))).await {
                Ok(s) => s,
                Err(_) => {
                    tokio::time::sleep(RECONNECT_DELAY).await;
                    continue;
                }
            };
            let mut ext_tick = tokio::time::interval(EXTERNAL_PROBE_INTERVAL);
            ext_tick.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = ext_tick.tick() => {
                        let ext = tokio::task::spawn_blocking(move || load_and_probe_external_peers_opt(load_default_host_file)).await.unwrap_or_default();
                        let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                        merge_external_peers(&mut map, &ext);
                        let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                    }
                    ev = stream.recv() => match ev {
                        Some(WatchEvent::Put(e)) => {
                            let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(v) = parse_llm_endpoint(&e.value) {
                                map.insert(v.key.clone(), v);
                                let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                            }
                        }
                        Some(WatchEvent::Delete { key, prev, .. }) => {
                            let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                            let map_key = prev
                                .as_deref()
                                .and_then(|e| parse_llm_endpoint(&e.value).map(|v| v.key))
                                .or_else(|| ns_name_from_storage_key(&key));
                            if let Some(k) = map_key {
                                map.remove(&k);
                                let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                            }
                        }
                        None => break,
                    }
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            }
        }
    });
    (rx, handle)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::net::SocketAddr;

    use super::*;
    use crate::plugins::RouterPluginsSpec;

    fn sample_llm(name: &str, phase: &str, expose: bool, ep: &str, model: &str) -> Value {
        json!({
            "apiVersion": "init-pro.io/v1",
            "kind": "Llm",
            "metadata": { "name": name, "namespace": "llm-system", "uid": format!("u-{name}") },
            "spec": {
                "models": [{ "alias": model, "path": format!("/opt/models/{model}") }],
                "serve": { "exposeViaRouter": expose, "cacheSaltAffinity": true }
            },
            "status": {
                "phase": phase,
                "endpoint": ep,
                "loadedModels": [model],
                "residentModels": [model],
                "metrics": { "maxContextTokens": 312000 }
            }
        })
    }

    #[test]
    fn filters_only_ready_exposed_llms_and_drains_terminating_or_degraded() {
        let mut map = LlmMap::new();
        for v in [
            sample_llm(
                "qwen4",
                "Ready",
                true,
                "http://192.168.31.224:9001",
                "Qwen4-35B-A3B-FP8",
            ),
            sample_llm(
                "qwen38",
                "Ready",
                true,
                "http://192.168.31.224:9003",
                "Qwen3.8-27B-FP8",
            ),
            sample_llm(
                "draining",
                "Terminating",
                true,
                "http://192.168.31.224:9004",
                "Ghost",
            ),
            sample_llm(
                "broken",
                "Degraded",
                true,
                "http://192.168.31.224:9005",
                "Broken",
            ),
            sample_llm(
                "private",
                "Ready",
                false,
                "http://192.168.31.224:9006",
                "Private",
            ),
        ] {
            fold_llm_raw(&mut map, "ADDED", &v);
        }
        let table = compile_llm_table(&map);
        assert_eq!(table.ready_instances, 2);
        assert_eq!(table.all_peers.len(), 2);
        assert!(resolve_model_internal_host(&table, "Qwen4-35B-A3B-FP8").is_some());
        assert!(resolve_model_internal_host(&table, "Qwen3.8-27B-FP8").is_some());
        assert!(resolve_model_internal_host(&table, "Ghost").is_none());
        assert!(resolve_model_internal_host(&table, "Private").is_none());
        assert!(resolve_model_internal_host(&table, "auto").is_none());

        let models_json = render_aggregated_models_json(&table);
        assert_eq!(models_json["data"].as_array().unwrap().len(), 2);

        let listen: SocketAddr = "127.0.0.1:8180".parse().unwrap();
        let cfg =
            compile_llm_openrusty_config(listen, &table, &RouterPluginsSpec::Disabled).unwrap();
        assert_eq!(cfg.plugins.order, vec!["vllm-kv-scheduler".to_string()]);
        assert_eq!(cfg.routes[0].timeout_ms, LLM_STREAM_TIMEOUT_MS);
    }
}
