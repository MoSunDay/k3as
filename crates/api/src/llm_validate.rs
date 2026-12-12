//! Pure admission validation for `init-pro.io/v1` `Llm` objects (TODO **03-1** / **03-2**).
//!
//! Composed into [`crate::validate::admit`]: any `Err(String)` surfaces as an
//! upstream-shaped `422 Invalid` Status. Never silently defaults invalid
//! explicit values.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::{Component, Path};

use serde_json::Value;

use crate::llm::{
    LlmGpuSpec, LlmModelSpec, LlmRuntimeSpec, LlmServeSpec, LlmSpec, ENGINE_ORLM, PRECISION_BF16,
    PRECISION_FP8,
};

const MAX_GPUS_PER_LLM: u64 = 64;
/// ORLM compile-time continuous-batching ceiling (`orlm/src/model/types.zig: MAX_BATCH = 6`).
pub const MAX_BATCH_ORLM: u32 = 6;
/// ORLM speculative MTP draft depth range (`0` = disabled, `1..=5` draft tokens).
pub const MAX_MTP_DRAFT: u8 = 5;

/// Validate an incoming `init-pro.io/v1 Llm` JSON body (pure).
pub fn validate_llm(body: &Value) -> Result<(), String> {
    let spec_val = body
        .get("spec")
        .ok_or_else(|| "spec: required for init-pro.io/v1 Llm".to_string())?;
    reject_secrets_in_json(spec_val, "spec")?;
    let spec: LlmSpec = serde_json::from_value(spec_val.clone())
        .map_err(|e| format!("spec: invalid LlmSpec: {e}"))?;
    validate_llm_spec(&spec)
}

/// Validate a typed [`LlmSpec`] (pure).
pub fn validate_llm_spec(spec: &LlmSpec) -> Result<(), String> {
    if spec.engine != ENGINE_ORLM {
        return Err(format!(
            "spec.engine: unsupported engine {:?} (expected {:?})",
            spec.engine, ENGINE_ORLM
        ));
    }
    if let Ok(val) = serde_json::to_value(spec) {
        reject_secrets_in_json(&val, "spec")?;
    }
    validate_gpu(&spec.gpu)?;
    validate_models(&spec.models)?;
    validate_runtime(&spec.runtime, &spec.models)?;
    validate_serve(&spec.serve)?;
    Ok(())
}

fn validate_gpu(gpu: &LlmGpuSpec) -> Result<(), String> {
    if !common::gpu::is_gpu_resource(&gpu.resource) {
        return Err(format!(
            "spec.gpu.resource: unknown GPU resource {:?} (expected one of {:?})",
            gpu.resource,
            common::gpu::GPU_RESOURCES
        ));
    }
    let effective_count = if gpu.count == 0 && !gpu.device_indices.is_empty() {
        gpu.device_indices.len() as u64
    } else {
        gpu.count
    };
    if !(1..=MAX_GPUS_PER_LLM).contains(&effective_count) {
        return Err(format!(
            "spec.gpu.count: must be a whole GPU count in 1..={MAX_GPUS_PER_LLM} (got {effective_count})"
        ));
    }
    if !gpu.device_indices.is_empty() {
        if gpu.count > 0 && gpu.device_indices.len() as u64 != gpu.count {
            return Err(format!(
                "spec.gpu.deviceIndices: length {} does not match spec.gpu.count {}",
                gpu.device_indices.len(),
                gpu.count
            ));
        }
        let mut seen = BTreeSet::new();
        for &idx in &gpu.device_indices {
            if !seen.insert(idx) {
                return Err(format!(
                    "spec.gpu.deviceIndices: duplicate device index {idx}"
                ));
            }
        }
    }
    if let Some(vram) = gpu.min_vram_mib {
        if vram == 0 {
            return Err("spec.gpu.minVramMiB: must be > 0".to_string());
        }
    }
    if let Some(arch) = &gpu.compute_arch {
        if !is_valid_compute_arch(arch) {
            return Err(format!(
                "spec.gpu.computeArch: invalid architecture {arch:?} (expected e.g. \"sm_70\" or \"7.0\")"
            ));
        }
    }
    if let Some(prod) = &gpu.product {
        if prod.trim().is_empty() || has_control(prod) {
            return Err(
                "spec.gpu.product: must be non-empty without control characters".to_string(),
            );
        }
    }
    Ok(())
}

fn validate_models(models: &[LlmModelSpec]) -> Result<(), String> {
    if models.is_empty() {
        return Err("spec.models: at least one model entry is required".to_string());
    }
    let mut aliases = BTreeSet::new();
    let mut defaults = 0usize;
    for (i, m) in models.iter().enumerate() {
        if m.alias.trim().is_empty() || m.alias.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                "spec.models[{i}].alias: must be non-empty without whitespace or control chars"
            ));
        }
        if !aliases.insert(m.alias.as_str()) {
            return Err(format!(
                "spec.models[{i}].alias: duplicate alias {:?}",
                m.alias
            ));
        }
        validate_safe_abs_path(&m.path, &format!("spec.models[{i}].path"))?;
        if let Some(draft) = m.mtp_draft {
            if draft > MAX_MTP_DRAFT {
                return Err(format!(
                    "spec.models[{i}].mtpDraft: must be in 0..={MAX_MTP_DRAFT} (got {draft})"
                ));
            }
        }
        if let Some(prec) = &m.precision {
            if prec != PRECISION_BF16 && prec != PRECISION_FP8 {
                return Err(format!(
                    "spec.models[{i}].precision: invalid precision {prec:?} (expected {:?} or {:?})",
                    PRECISION_BF16, PRECISION_FP8
                ));
            }
        }
        if let Some(part) = &m.gpu_partition {
            if part.trim().is_empty() || has_control(part) {
                return Err(format!(
                    "spec.models[{i}].gpuPartition: must be non-empty without control chars"
                ));
            }
        }
        if m.default {
            defaults += 1;
        }
    }
    if defaults > 1 {
        return Err(format!(
            "spec.models: at most one model may set default=true (found {defaults})"
        ));
    }
    Ok(())
}

fn validate_runtime(rt: &LlmRuntimeSpec, models: &[LlmModelSpec]) -> Result<(), String> {
    if let Some(batch) = rt.max_batch {
        if !(1..=MAX_BATCH_ORLM).contains(&batch) {
            return Err(format!(
                "spec.runtime.maxBatch: must be in 1..={MAX_BATCH_ORLM} (got {batch})"
            ));
        }
    }
    if rt.host_ram_gb == Some(0) {
        return Err("spec.runtime.hostRamGb: must be >= 1".to_string());
    }
    if rt.max_contexts == Some(0) {
        return Err("spec.runtime.maxContexts: must be >= 1".to_string());
    }
    if let Some(dir) = &rt.spill_dir {
        validate_safe_abs_path(dir, "spec.runtime.spillDir")?;
    }
    if let Some(def) = &rt.default_model {
        if def.trim().is_empty() || has_control(def) {
            return Err(
                "spec.runtime.defaultModel: must be non-empty without control chars".to_string(),
            );
        }
        if !models.iter().any(|m| m.alias == *def) {
            return Err(format!(
                "spec.runtime.defaultModel: alias {def:?} not declared in spec.models"
            ));
        }
    }
    Ok(())
}

fn validate_serve(serve: &LlmServeSpec) -> Result<(), String> {
    if serve.port == Some(0) {
        return Err("spec.serve.port: must be in 1..=65535".to_string());
    }
    if let Some(host) = &serve.router_host {
        if host.trim().is_empty()
            || host.contains('/')
            || host.contains("..")
            || host.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("spec.serve.routerHost: invalid host {host:?}"));
        }
    }
    if let Some(prefix) = &serve.router_path_prefix {
        if !prefix.starts_with('/')
            || prefix.contains("..")
            || prefix.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                "spec.serve.routerPathPrefix: must start with '/' without whitespace/traversal (got {prefix:?})"
            ));
        }
    }
    Ok(())
}

/// Recursively forbid hardcoded credentials / tokens / private keys anywhere
/// inside `LlmSpec` (pure; checks both suspicious key names and token shapes).
fn reject_secrets_in_json(val: &Value, path: &str) -> Result<(), String> {
    match val {
        Value::String(s) => {
            if looks_like_secret_value(s) {
                return Err(format!(
                    "{path}: sensitive credential or private key material is forbidden in Llm spec"
                ));
            }
            Ok(())
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                reject_secrets_in_json(item, &format!("{path}[{i}]"))?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, v) in map {
                let child = format!("{path}.{k}");
                if is_secret_key_name(k) {
                    return Err(format!(
                        "{child}: sensitive credential field is forbidden in Llm spec"
                    ));
                }
                reject_secrets_in_json(v, &child)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_secret_key_name(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "api_key"
            | "apikey"
            | "access_token"
            | "auth_token"
            | "bearer_token"
            | "private_key"
            | "client_secret"
    )
}

fn looks_like_secret_value(raw: &str) -> bool {
    const EXACT_PREFIXES: &[&str] = &[
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "AIza",
        "AKIA",
        "xoxb-",
        "xoxp-",
    ];
    if EXACT_PREFIXES.iter().any(|p| raw.contains(p)) {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    const LOWER_SUBSTRS: &[&str] = &[
        "-----begin ",
        "private key-----",
        "bearer ",
        "password=",
        "passwd=",
        "api_key=",
        "apikey=",
        "secret=",
        "token=",
    ];
    LOWER_SUBSTRS.iter().any(|p| lower.contains(p))
}

fn validate_safe_abs_path(raw: &str, field: &str) -> Result<(), String> {
    if raw.is_empty() || has_control(raw) {
        return Err(format!(
            "{field}: path must be non-empty without control chars"
        ));
    }
    let p = Path::new(raw);
    if !p.is_absolute() {
        return Err(format!("{field}: path {raw:?} must be absolute"));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{field}: path {raw:?} must not contain '..'"));
    }
    Ok(())
}

fn is_valid_compute_arch(raw: &str) -> bool {
    let t = raw.trim().to_ascii_lowercase();
    if let Some(rest) = t.strip_prefix("sm_") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    if let Some((maj, min)) = t.split_once('.') {
        return !maj.is_empty()
            && !min.is_empty()
            && maj.chars().all(|c| c.is_ascii_digit())
            && min.chars().all(|c| c.is_ascii_digit());
    }
    false
}

fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}
