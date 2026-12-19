//! Build-pinned 4-plugin LLM governance stack configuration for the built-in
//! openrusty Router (`llm-auth`, `vllm-kv-scheduler`, `llm-token-meter`,
//! `llm-monitor`).
//!
//! Zero hardcoded secrets: authentication keys (SHA-256 hex digests only) are
//! loaded exclusively from environment variables or an operator-managed `0600`
//! config file (`/etc/k3as/llm-auth.conf`).
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use openrusty_core::config::{FailPolicy, PluginsConfig};

/// Canonical plugin names in deterministic pipeline execution order.
pub const PLUGIN_LLM_AUTH: &str = "llm-auth";
pub const PLUGIN_VLLM_KV_SCHEDULER: &str = "vllm-kv-scheduler";
pub const PLUGIN_LLM_TOKEN_METER: &str = "llm-token-meter";
pub const PLUGIN_LLM_MONITOR: &str = "llm-monitor";

/// Strict security allowlist: the router NEVER loads arbitrary `.wasm` files.
pub const ALLOWED_PLUGINS: &[&str] = &[
    PLUGIN_LLM_AUTH,
    PLUGIN_VLLM_KV_SCHEDULER,
    PLUGIN_LLM_TOKEN_METER,
    PLUGIN_LLM_MONITOR,
];

/// Build-pinned `.wasm` modules compiled from `link_repos/openrusty`.
pub const BUILTIN_LLM_AUTH_WASM: &[u8] = include_bytes!("../assets/llm-auth.wasm");
pub const BUILTIN_VLLM_KV_SCHEDULER_WASM: &[u8] =
    include_bytes!("../assets/vllm-kv-scheduler.wasm");
pub const BUILTIN_LLM_TOKEN_METER_WASM: &[u8] = include_bytes!("../assets/llm-token-meter.wasm");
pub const BUILTIN_LLM_MONITOR_WASM: &[u8] = include_bytes!("../assets/llm-monitor.wasm");

/// Default auth config file path (operator-managed `0600`, never committed).
pub const DEFAULT_LLM_AUTH_FILE: &str = "/etc/k3as/llm-auth.conf";

/// Pure lookup returning the embedded WASM bytes for an allowlisted plugin.
pub fn builtin_wasm_bytes(name: &str) -> Option<&'static [u8]> {
    match name {
        PLUGIN_LLM_AUTH => Some(BUILTIN_LLM_AUTH_WASM),
        PLUGIN_VLLM_KV_SCHEDULER => Some(BUILTIN_VLLM_KV_SCHEDULER_WASM),
        PLUGIN_LLM_TOKEN_METER => Some(BUILTIN_LLM_TOKEN_METER_WASM),
        PLUGIN_LLM_MONITOR => Some(BUILTIN_LLM_MONITOR_WASM),
        _ => None,
    }
}

/// Pure configuration for the built-in `vllm-kv-scheduler` WASM plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvSchedulerConfig {
    /// Primary task-key extractor (zero-copy `body_json:` / `header:` / `query:`).
    pub extract: String,
    /// Ordered fallback extractors for multimodal & OpenAI clients.
    pub extract_fallbacks: Vec<String>,
    /// Affinity entry TTL in seconds (renewed on every cache hit).
    pub affinity_ttl_s: u64,
    /// Concurrent task cap per peer (`0` = unlimited).
    pub max_tasks_per_node: u32,
    /// Hard Wasmtime epoch timeout per plugin phase call (ms).
    pub timeout_ms: u64,
    /// Per-request Wasm memory ceiling (MiB).
    pub max_memory_mb: u32,
    /// Failure handling (`FailPolicy::FailOpen` keeps traffic flowing if a plugin traps).
    pub on_failure: FailPolicy,
}

impl Default for KvSchedulerConfig {
    fn default() -> Self {
        Self {
            extract: "header:x-cache-salt".to_string(),
            extract_fallbacks: vec![
                "header:x-session-id".to_string(),
                "body_json:cache_salt".to_string(),
                "body_json:prompt_cache_key".to_string(),
                "body_json:session_id".to_string(),
                "body_json:extra_body.cache_salt".to_string(),
                "query:cache_salt".to_string(),
            ],
            affinity_ttl_s: 300,
            max_tasks_per_node: 0,
            timeout_ms: 100,
            max_memory_mb: 16,
            on_failure: FailPolicy::FailOpen,
        }
    }
}

/// Pure configuration for the built-in `llm-auth` WASM plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmAuthConfig {
    /// `"optional"` (enforce valid keys/ACL/RPM, allow anonymous LAN traffic),
    /// `"enforce"` (reject missing keys with 401), or `"off"`.
    pub mode: String,
    /// Comma-separated path prefixes exempt from auth (health/metrics/models).
    pub bypass_paths: String,
    /// Semicolon-separated hashed key specs (`key_id:tenant:sha256hex:models_csv:rpm`).
    pub keys: String,
}

impl Default for LlmAuthConfig {
    fn default() -> Self {
        Self {
            mode: "optional".to_string(),
            bypass_paths: "/health,/metrics,/openrusty/,/v1/models".to_string(),
            keys: String::new(),
        }
    }
}

/// Pure parser for simple `key=value` lines in `/etc/k3as/llm-auth.conf`.
pub fn parse_auth_conf(raw: &str) -> LlmAuthConfig {
    let mut cfg = LlmAuthConfig::default();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        match key {
            "mode" if !val.is_empty() => cfg.mode = val.to_string(),
            "bypass_paths" => cfg.bypass_paths = val.to_string(),
            "keys" => cfg.keys = val.to_string(),
            _ => {}
        }
    }
    cfg
}

/// Load `LlmAuthConfig` from `/etc/k3as/llm-auth.conf` (or `INIT_PRO_LLM_AUTH_FILE`)
/// with optional `INIT_PRO_LLM_AUTH_{MODE,KEYS,BYPASS_PATHS}` overrides.
pub fn load_auth_config_from_env() -> LlmAuthConfig {
    let path = std::env::var("INIT_PRO_LLM_AUTH_FILE")
        .unwrap_or_else(|_| DEFAULT_LLM_AUTH_FILE.to_string());
    let mut cfg = fs::read_to_string(&path)
        .map(|s| parse_auth_conf(&s))
        .unwrap_or_default();
    if let Ok(m) = std::env::var("INIT_PRO_LLM_AUTH_MODE") {
        if !m.trim().is_empty() {
            cfg.mode = m.trim().to_string();
        }
    }
    if let Ok(k) = std::env::var("INIT_PRO_LLM_AUTH_KEYS") {
        cfg.keys = k.trim().to_string();
    }
    if let Ok(bp) = std::env::var("INIT_PRO_LLM_AUTH_BYPASS_PATHS") {
        cfg.bypass_paths = bp.trim().to_string();
    }
    cfg
}

/// Combined 4-plugin LLM Router stack configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmPluginStackConfig {
    pub auth: LlmAuthConfig,
    pub kv: KvSchedulerConfig,
    pub enable_token_meter: bool,
    pub enable_monitor: bool,
}

impl Default for LlmPluginStackConfig {
    fn default() -> Self {
        Self {
            auth: LlmAuthConfig::default(),
            kv: KvSchedulerConfig::default(),
            enable_token_meter: true,
            enable_monitor: true,
        }
    }
}

impl LlmPluginStackConfig {
    pub fn from_env() -> Self {
        Self {
            auth: load_auth_config_from_env(),
            ..Self::default()
        }
    }
}

/// Pure settings map passed under `[plugins.settings.vllm-kv-scheduler]`.
pub fn kv_scheduler_settings(cfg: &KvSchedulerConfig) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert("extract".to_string(), cfg.extract.clone());
    let fallbacks: Vec<&str> = cfg
        .extract_fallbacks
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !fallbacks.is_empty() {
        map.insert("extract_fallbacks".to_string(), fallbacks.join(","));
    }
    map.insert("affinity_ttl_s".to_string(), cfg.affinity_ttl_s.to_string());
    map.insert(
        "max_tasks_per_node".to_string(),
        cfg.max_tasks_per_node.to_string(),
    );
    map
}

/// Pure settings map passed under `[plugins.settings.llm-auth]`.
pub fn llm_auth_settings(cfg: &LlmAuthConfig) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert("mode".to_string(), cfg.mode.clone());
    map.insert("bypass_paths".to_string(), cfg.bypass_paths.clone());
    map.insert("keys".to_string(), cfg.keys.clone());
    map
}

/// Compile the full 4-plugin deterministic OpenRusty [`PluginsConfig`] (pure).
pub fn compile_full_stack_plugins(dir: &Path, cfg: &LlmPluginStackConfig) -> PluginsConfig {
    let mut order = Vec::with_capacity(4);
    let mut settings = BTreeMap::new();

    if !cfg.auth.mode.eq_ignore_ascii_case("off") {
        order.push(PLUGIN_LLM_AUTH.to_string());
        settings.insert(PLUGIN_LLM_AUTH.to_string(), llm_auth_settings(&cfg.auth));
    }
    order.push(PLUGIN_VLLM_KV_SCHEDULER.to_string());
    settings.insert(
        PLUGIN_VLLM_KV_SCHEDULER.to_string(),
        kv_scheduler_settings(&cfg.kv),
    );
    if cfg.enable_token_meter {
        order.push(PLUGIN_LLM_TOKEN_METER.to_string());
    }
    if cfg.enable_monitor {
        order.push(PLUGIN_LLM_MONITOR.to_string());
    }

    PluginsConfig {
        dir: dir.to_string_lossy().into_owned(),
        order,
        timeout_ms: cfg.kv.timeout_ms.max(1),
        max_memory_mb: cfg.kv.max_memory_mb.max(1),
        on_failure: cfg.kv.on_failure,
        settings,
        instance_pool_size: 256,
        log_on_no_route: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_conf_without_hardcoded_secrets() {
        let raw = "# comment\nmode = enforce\nbypass_paths = /health,/openrusty/\nkeys = k1:dev:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:*:60\n";
        let cfg = parse_auth_conf(raw);
        assert_eq!(cfg.mode, "enforce");
        assert_eq!(cfg.bypass_paths, "/health,/openrusty/");
        assert!(cfg.keys.starts_with("k1:dev:"));
    }

    #[test]
    fn full_stack_order_is_deterministic() {
        let cfg = LlmPluginStackConfig::default();
        let pc = compile_full_stack_plugins(Path::new("/tmp/test-plugs"), &cfg);
        assert_eq!(
            pc.order,
            vec![
                "llm-auth".to_string(),
                "vllm-kv-scheduler".to_string(),
                "llm-token-meter".to_string(),
                "llm-monitor".to_string(),
            ]
        );
        assert_eq!(pc.instance_pool_size, 256);
        assert!(pc.log_on_no_route);
    }
}
