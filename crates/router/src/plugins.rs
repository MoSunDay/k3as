//! Controlled WASM plugin allowlist and built-in LLM plugin stack
//! materializer for the openrusty Router data plane (TODO **05-1**).
//!
//! Normal Ingress / NodePort / ClusterIP routes keep [`RouterPluginsSpec::Disabled`]
//! (empty `0700` no-op dir -> zero WASM engine overhead, ST1-ST6 & G31 parity).
//! LLM routes opt into [`RouterPluginsSpec::LlmFullStack`] (or legacy
//! [`RouterPluginsSpec::VllmKvScheduler`]) which materializes ONLY the
//! build-pinned allowlisted `.wasm` modules into a private `0700` dir.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use openrusty_core::config::{FailPolicy, PluginsConfig};

pub use crate::llm_plugins_config::{
    builtin_wasm_bytes, compile_full_stack_plugins, kv_scheduler_settings, llm_auth_settings,
    load_auth_config_from_env, parse_auth_conf, KvSchedulerConfig, LlmAuthConfig,
    LlmPluginStackConfig, ALLOWED_PLUGINS, BUILTIN_LLM_AUTH_WASM, BUILTIN_LLM_MONITOR_WASM,
    BUILTIN_LLM_TOKEN_METER_WASM, BUILTIN_VLLM_KV_SCHEDULER_WASM, DEFAULT_LLM_AUTH_FILE,
    PLUGIN_LLM_AUTH, PLUGIN_LLM_MONITOR, PLUGIN_LLM_TOKEN_METER, PLUGIN_VLLM_KV_SCHEDULER,
};

/// Plugin engagement policy for a compiled openrusty listener [`openrusty_core::config::Config`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RouterPluginsSpec {
    /// Zero-plugin no-op (default for ordinary NodePort, ClusterIP, and Ingress routes).
    #[default]
    Disabled,
    /// Enable the full 4-plugin LLM stack (`llm-auth`, `vllm-kv-scheduler`,
    /// `llm-token-meter`, `llm-monitor`) from build-pinned embedded WASM bytes.
    LlmFullStack(LlmPluginStackConfig),
    /// Enable only `vllm-kv-scheduler.wasm` in a private managed dir.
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

/// Validate a controlled plugin directory strictly against [`ALLOWED_PLUGINS`]:
/// rejects symlinks-to-dir, missing dir, or any non-allowlisted `*.wasm` module.
pub fn validate_plugin_dir_allowlist(dir: &Path) -> Result<Vec<String>, String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("plugin dir {} unreadable: {e}", dir.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!(
            "plugin dir {} must be a real directory (not a symlink)",
            dir.display()
        ));
    }
    let mut found = Vec::new();
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("read plugin dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read plugin dir entry: {e}"))?;
        let path = entry.path();
        let fmeta = fs::symlink_metadata(&path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        if fmeta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink plugin entry {}",
                path.display()
            ));
        }
        if !fmeta.is_file() {
            continue;
        }
        if path.extension().and_then(|s| s.to_str()) != Some("wasm") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if !is_allowlisted_plugin(stem) {
            return Err(format!(
                "plugin {stem:?} in {} is not in ALLOWED_PLUGINS ({:?})",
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
    let base = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
    let _ = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base);
    let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700));
    base
}

/// Process-lifetime empty `0700` directory used by plugin-free listeners.
pub fn plugins_noop_dir() -> &'static Path {
    static NOOP: OnceLock<PathBuf> = OnceLock::new();
    NOOP.get_or_init(|| create_private_temp_dir("init-pro-router-noop-plugins"))
        .as_path()
}

/// Zero-overhead no-op [`PluginsConfig`] for ordinary Ingress / NodePort / ClusterIP routes.
pub fn plugins_noop() -> PluginsConfig {
    PluginsConfig {
        dir: plugins_noop_dir().to_string_lossy().into_owned(),
        order: Vec::new(),
        timeout_ms: 50,
        max_memory_mb: 16,
        on_failure: FailPolicy::FailOpen,
        settings: BTreeMap::new(),
        instance_pool_size: 0,
        log_on_no_route: false,
    }
}

/// Atomically materialize the requested allowlisted built-in `.wasm` files into
/// a private `0700` directory, purging any stray non-requested `.wasm` files.
pub fn materialize_builtin_plugins_dir(
    subdir_prefix: &str,
    names: &[&str],
) -> Result<PathBuf, String> {
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = create_private_temp_dir(subdir_prefix);

    // Purge any `.wasm` file not in `names` so openrusty only loads requested modules.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("wasm") {
                let keep = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| names.contains(&stem) && is_allowlisted_plugin(stem));
                if !keep {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    for &name in names {
        let bytes = builtin_wasm_bytes(name)
            .ok_or_else(|| format!("plugin {name:?} is not an allowlisted built-in"))?;
        let target = dir.join(format!("{name}.wasm"));
        let needs_write = match fs::read(&target) {
            Ok(existing) => existing != bytes,
            Err(_) => true,
        };
        if needs_write {
            let tmp = dir.join(format!(".{name}.wasm.tmp"));
            fs::write(&tmp, bytes)
                .map_err(|e| format!("write builtin wasm {}: {e}", tmp.display()))?;
            fs::rename(&tmp, &target)
                .map_err(|e| format!("rename builtin wasm {}: {e}", target.display()))?;
        }
    }

    validate_plugin_dir_allowlist(&dir)?;
    Ok(dir)
}

/// Legacy single-plugin helper (materializes only `vllm-kv-scheduler.wasm`).
pub fn materialize_builtin_kv_scheduler_dir() -> Result<PathBuf, String> {
    materialize_builtin_plugins_dir("init-pro-router-kv-plugins", &[PLUGIN_VLLM_KV_SCHEDULER])
}

/// Compile a [`RouterPluginsSpec`] into a validated openrusty [`PluginsConfig`].
pub fn build_plugins_config(spec: &RouterPluginsSpec) -> Result<PluginsConfig, String> {
    match spec {
        RouterPluginsSpec::Disabled => Ok(plugins_noop()),
        RouterPluginsSpec::LlmFullStack(cfg) => {
            let mut active: Vec<&str> = Vec::with_capacity(4);
            if !cfg.auth.mode.eq_ignore_ascii_case("off") {
                active.push(PLUGIN_LLM_AUTH);
            }
            active.push(PLUGIN_VLLM_KV_SCHEDULER);
            if cfg.enable_token_meter {
                active.push(PLUGIN_LLM_TOKEN_METER);
            }
            if cfg.enable_monitor {
                active.push(PLUGIN_LLM_MONITOR);
            }
            let dir = materialize_builtin_plugins_dir("init-pro-router-llm-plugins", &active)?;
            Ok(compile_full_stack_plugins(&dir, cfg))
        }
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
        instance_pool_size: 128,
        log_on_no_route: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_accepts_four_llm_plugins_and_rejects_foreign_wasm() {
        for p in ALLOWED_PLUGINS {
            assert!(is_allowlisted_plugin(p));
        }
        assert!(!is_allowlisted_plugin("dynamic-echo"));
        assert!(!is_allowlisted_plugin("evil"));

        let tmp = std::env::temp_dir().join(format!("router-plug-allow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        for p in ALLOWED_PLUGINS {
            fs::write(tmp.join(format!("{p}.wasm")), b"\0asm").unwrap();
        }
        let found = validate_plugin_dir_allowlist(&tmp).unwrap();
        assert_eq!(found.len(), 4);

        fs::write(tmp.join("rogue.wasm"), b"\0asm").unwrap();
        let err = validate_plugin_dir_allowlist(&tmp).unwrap_err();
        assert!(err.contains("rogue"), "unexpected err: {err}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn disabled_vs_full_stack_and_kv_scheduler_configs() {
        let off = build_plugins_config(&RouterPluginsSpec::Disabled).unwrap();
        assert!(off.order.is_empty());
        assert_eq!(off.instance_pool_size, 0);

        let full = build_plugins_config(&RouterPluginsSpec::LlmFullStack(
            LlmPluginStackConfig::default(),
        ))
        .unwrap();
        assert_eq!(
            full.order,
            vec![
                PLUGIN_LLM_AUTH.to_string(),
                PLUGIN_VLLM_KV_SCHEDULER.to_string(),
                PLUGIN_LLM_TOKEN_METER.to_string(),
                PLUGIN_LLM_MONITOR.to_string(),
            ]
        );
        for p in ALLOWED_PLUGINS {
            assert!(Path::new(&full.dir).join(format!("{p}.wasm")).is_file());
        }

        let kv = build_plugins_config(&RouterPluginsSpec::VllmKvScheduler(
            KvSchedulerConfig::default(),
        ))
        .unwrap();
        assert_eq!(kv.order, vec![PLUGIN_VLLM_KV_SCHEDULER.to_string()]);
        assert!(Path::new(&kv.dir).join("vllm-kv-scheduler.wasm").is_file());
    }
}
