//! Controlled WASM plugin allowlist and built-in `vllm-kv-scheduler` config
//! compiler for the openrusty Router data plane (TODO **05-1**).
//!
//! Normal Ingress / NodePort / ClusterIP routes keep [`RouterPluginsSpec::Disabled`]
//! (empty `0700` no-op dir -> zero WASM engine overhead, ST1-ST6 & G31 parity).
//! LLM routes opt into [`RouterPluginsSpec::VllmKvScheduler`] which materializes
//! ONLY the build-pinned `vllm-kv-scheduler.wasm` into a private `0700` dir and
//! forwards `extract = "body:cache_salt"` (+ `prompt_cache_key` / `session_id`
//! fallbacks), `affinity_ttl_s`, `max_tasks_per_node`, `timeout_ms`, and
//! `on_failure = FailPolicy::FailOpen`.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use openrusty_core::config::{FailPolicy, PluginsConfig};

/// Canonical plugin name for openrusty's KV-cache affinity scheduler.
pub const PLUGIN_VLLM_KV_SCHEDULER: &str = "vllm-kv-scheduler";
/// Strict security allowlist: the router NEVER loads arbitrary `.wasm` files.
pub const ALLOWED_PLUGINS: &[&str] = &[PLUGIN_VLLM_KV_SCHEDULER];
/// Build-pinned `vllm-kv-scheduler.wasm` compiled from `link_repos/openrusty`.
pub const BUILTIN_VLLM_KV_SCHEDULER_WASM: &[u8] =
    include_bytes!("../assets/vllm-kv-scheduler.wasm");

/// Pure configuration for the built-in `vllm-kv-scheduler` WASM plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvSchedulerConfig {
    /// Primary task-key extractor (default: `"body:cache_salt"`).
    pub extract: String,
    /// Ordered fallback extractors (default: `["body:prompt_cache_key", "body:session_id"]`).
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
            extract: "body:cache_salt".to_string(),
            extract_fallbacks: vec![
                "body:prompt_cache_key".to_string(),
                "body:session_id".to_string(),
                "query:cache_salt".to_string(),
            ],
            affinity_ttl_s: 300,
            max_tasks_per_node: 0,
            timeout_ms: 50,
            max_memory_mb: 16,
            on_failure: FailPolicy::FailOpen,
        }
    }
}

/// Plugin engagement policy for a compiled openrusty listener [`openrusty_core::config::Config`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RouterPluginsSpec {
    /// Zero-plugin no-op (default for ordinary NodePort, ClusterIP, and Ingress routes).
    #[default]
    Disabled,
    /// Enable the build-pinned `vllm-kv-scheduler.wasm` in a private managed dir.
    VllmKvScheduler(KvSchedulerConfig),
    /// Enable `vllm-kv-scheduler` from a caller-supplied controlled directory
    /// (verified strictly against [`ALLOWED_PLUGINS`]; used for staged bundles / tests).
    VllmKvSchedulerFromDir {
        dir: PathBuf,
        config: KvSchedulerConfig,
    },
}

/// Pure predicate checking whether `name` is permitted by [`ALLOWED_PLUGINS`].
pub fn is_allowlisted_plugin(name: &str) -> bool {
    ALLOWED_PLUGINS.contains(&name)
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

/// Validate a controlled plugin directory strictly against [`ALLOWED_PLUGINS`]:
/// rejects symlinks-to-dir, missing dir, or any non-allowlisted `*.wasm` module.
pub fn validate_plugin_dir_allowlist(dir: &Path) -> Result<Vec<String>, String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("plugin dir {} unreadable: {e}", dir.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!(
            "plugin dir {} must be a real directory (symlinks forbidden)",
            dir.display()
        ));
    }
    let mut found = Vec::new();
    let entries =
        fs::read_dir(dir).map_err(|e| format!("read plugin dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read plugin dir entry: {e}"))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("wasm") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("non-UTF-8 plugin filename in {}", dir.display()))?;
        if !is_allowlisted_plugin(stem) {
            return Err(format!(
                "refused non-allowlisted WASM plugin {stem:?} in {} (allowed: {:?})",
                dir.display(),
                ALLOWED_PLUGINS
            ));
        }
        found.push(stem.to_string());
    }
    found.sort();
    Ok(found)
}

fn create_private_temp_dir(prefix: &str) -> PathBuf {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for attempt in 0u32..16 {
        let name = if attempt == 0 {
            format!("{prefix}-{pid}")
        } else {
            format!("{prefix}-{pid}-{attempt}")
        };
        let candidate = base.join(name);
        match fs::symlink_metadata(&candidate) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700));
                return candidate;
            }
            Ok(_) => continue,
            Err(_) => {
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                if builder.create(&candidate).is_ok() {
                    return candidate;
                }
            }
        }
    }
    let fallback = base.join(format!("{prefix}-{pid}"));
    let _ = fs::create_dir_all(&fallback);
    fallback
}

/// Dedicated empty `0700` dir for zero-plugin listeners (NodePort, ClusterIP, default Ingress).
pub(crate) fn plugins_noop_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| create_private_temp_dir("init-pro-router-no-plugins"))
}

/// Explicit zero-plugin [`PluginsConfig`]: WASM engine never engaged (Q32).
pub(crate) fn plugins_noop() -> PluginsConfig {
    PluginsConfig {
        dir: plugins_noop_dir().to_string_lossy().into_owned(),
        order: Vec::new(),
        timeout_ms: 50,
        max_memory_mb: 16,
        on_failure: FailPolicy::FailOpen,
        settings: BTreeMap::new(),
    }
}

/// Materialize ONLY the pinned `vllm-kv-scheduler.wasm` into a private `0700`
/// directory and purge any stray non-allowlisted `.wasm` files.
pub(crate) fn materialize_builtin_kv_scheduler_dir() -> Result<PathBuf, String> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = DIR
        .get_or_init(|| create_private_temp_dir("init-pro-router-kv-plugins"))
        .clone();
    // Purge any stray non-allowlisted `.wasm` files defensively.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("wasm") {
                let allowed = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(is_allowlisted_plugin);
                if !allowed {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    let target = dir.join(format!("{PLUGIN_VLLM_KV_SCHEDULER}.wasm"));
    let needs_write = match fs::read(&target) {
        Ok(existing) => existing != BUILTIN_VLLM_KV_SCHEDULER_WASM,
        Err(_) => true,
    };
    if needs_write {
        let tmp = dir.join(format!(".{PLUGIN_VLLM_KV_SCHEDULER}.wasm.tmp"));
        fs::write(&tmp, BUILTIN_VLLM_KV_SCHEDULER_WASM)
            .map_err(|e| format!("write builtin wasm {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &target)
            .map_err(|e| format!("rename builtin wasm {}: {e}", target.display()))?;
    }
    validate_plugin_dir_allowlist(&dir)?;
    Ok(dir)
}

/// Compile a [`RouterPluginsSpec`] into a validated openrusty [`PluginsConfig`].
pub fn build_plugins_config(spec: &RouterPluginsSpec) -> Result<PluginsConfig, String> {
    match spec {
        RouterPluginsSpec::Disabled => Ok(plugins_noop()),
        RouterPluginsSpec::VllmKvScheduler(cfg) => {
            let dir = materialize_builtin_kv_scheduler_dir()?;
            Ok(kv_plugins_config(&dir, cfg))
        }
        RouterPluginsSpec::VllmKvSchedulerFromDir { dir, config } => {
            validate_plugin_dir_allowlist(dir)?;
            Ok(kv_plugins_config(dir, config))
        }
    }
}

fn kv_plugins_config(dir: &Path, cfg: &KvSchedulerConfig) -> PluginsConfig {
    let mut settings = BTreeMap::new();
    settings.insert(
        PLUGIN_VLLM_KV_SCHEDULER.to_string(),
        kv_scheduler_settings(cfg),
    );
    PluginsConfig {
        dir: dir.to_string_lossy().into_owned(),
        order: vec![PLUGIN_VLLM_KV_SCHEDULER.to_string()],
        timeout_ms: cfg.timeout_ms.max(1),
        max_memory_mb: cfg.max_memory_mb.max(1),
        on_failure: cfg.on_failure,
        settings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_accepts_only_vllm_kv_scheduler_and_rejects_foreign_wasm() {
        assert!(is_allowlisted_plugin(PLUGIN_VLLM_KV_SCHEDULER));
        assert!(!is_allowlisted_plugin("dynamic-echo"));
        assert!(!is_allowlisted_plugin("evil"));

        let tmp = std::env::temp_dir().join(format!("router-plug-allow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("vllm-kv-scheduler.wasm"), b"\0asm").unwrap();
        assert_eq!(
            validate_plugin_dir_allowlist(&tmp).unwrap(),
            vec!["vllm-kv-scheduler".to_string()]
        );

        fs::write(tmp.join("rogue.wasm"), b"\0asm").unwrap();
        let err = validate_plugin_dir_allowlist(&tmp).unwrap_err();
        assert!(err.contains("rogue"), "unexpected err: {err}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn kv_scheduler_settings_passes_cache_salt_fallbacks_and_limits() {
        let cfg = KvSchedulerConfig::default();
        let s = kv_scheduler_settings(&cfg);
        assert_eq!(
            s.get("extract").map(String::as_str),
            Some("body:cache_salt")
        );
        assert_eq!(
            s.get("extract_fallbacks").map(String::as_str),
            Some("body:prompt_cache_key,body:session_id,query:cache_salt")
        );
        assert_eq!(s.get("affinity_ttl_s").map(String::as_str), Some("300"));
        assert_eq!(s.get("max_tasks_per_node").map(String::as_str), Some("0"));
    }

    #[test]
    fn disabled_vs_builtin_kv_scheduler_configs() {
        let off = build_plugins_config(&RouterPluginsSpec::Disabled).unwrap();
        assert!(off.order.is_empty());
        assert!(off.settings.is_empty());

        let on = build_plugins_config(&RouterPluginsSpec::VllmKvScheduler(
            KvSchedulerConfig::default(),
        ))
        .unwrap();
        assert_eq!(on.order, vec![PLUGIN_VLLM_KV_SCHEDULER.to_string()]);
        assert_eq!(on.on_failure, FailPolicy::FailOpen);
        assert_eq!(on.timeout_ms, 50);
        assert!(Path::new(&on.dir).join("vllm-kv-scheduler.wasm").is_file());
    }
}
