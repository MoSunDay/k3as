//! Pure ORLM Prometheus `/metrics` parser, status write debouncer, declarative
//! hot-swap planner, and `/v1/models/{load,unload}` admin HTTP client (TODO **04-4**).
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::time::Duration;

use api::llm::{LlmMetrics, LlmSpec, LlmStatus};
use serde_json::{json, Value};

use crate::http::HttpJson;

/// Explicit annotation overriding which declared model alias should be GPU-resident.
pub const ANNOTATION_LOAD_MODEL: &str = "init-pro.io/llm-load-model";
/// Comma-separated model aliases to unload from GPU back to Host RAM (`POST /v1/models/unload`).
pub const ANNOTATION_UNLOAD_MODELS: &str = "init-pro.io/llm-unload-models";
/// Optional nonce annotation to re-trigger explicit load/unload reconciliation.
pub const ANNOTATION_SWAP_NONCE: &str = "init-pro.io/llm-swap-nonce";

const TPS_EPSILON: f64 = 0.5;
const PCT_EPSILON: f64 = 0.5;
const MS_EPSILON: f64 = 1.0;

/// Declarative hot-swap target extracted from an `Llm` object (plain immutable data).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LlmHotSwapDesired {
    pub target_load: Option<String>,
    pub target_unload: Vec<String>,
    pub swap_nonce: Option<String>,
}

/// One ordered ORLM admin operation to converge GPU residency without restarting ORLM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HotSwapAction {
    Unload(String),
    Load(String),
}

/// Parsed reply from ORLM `POST /v1/models/load` or `POST /v1/models/unload`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelAdminReply {
    pub status: String,
    pub model: String,
    pub switch_ms: Option<f64>,
    pub evicted_salt_contexts: Option<u64>,
    pub max_context_tokens: Option<u64>,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn parse_prom_sample(line: &str) -> Option<(&str, f64)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (metric_part, rest) = if let Some(brace_start) = trimmed.find('{') {
        let brace_end = trimmed[brace_start..].find('}')? + brace_start;
        (
            &trimmed[..brace_start],
            trimmed[brace_end + 1..].trim_start(),
        )
    } else {
        let mut parts = trimmed.split_whitespace();
        let name = parts.next()?;
        let val = parts.next()?;
        let parsed = val.parse::<f64>().ok()?;
        return parsed.is_finite().then_some((name, parsed));
    };
    let val_str = rest.split_whitespace().next()?;
    let parsed = val_str.parse::<f64>().ok()?;
    parsed.is_finite().then_some((metric_part.trim(), parsed))
}

/// Pure parser for ORLM Prometheus text exposition (`GET /metrics`, v0.0.4).
///
/// Matches exact real ORLM metric names from `orlm/src/server/metrics.zig`.
pub fn parse_orlm_metrics(text: &str) -> LlmMetrics {
    let mut out = LlmMetrics::default();
    let mut ema_tps: Option<f64> = None;
    let mut avg_tps: Option<f64> = None;
    let mut last_tps: Option<f64> = None;
    let mut explicit_active_batch: Option<u64> = None;

    for line in text.lines() {
        let Some((name, val)) = parse_prom_sample(line) else {
            continue;
        };
        match name {
            "orlm_requests_inflight" => {
                out.requests_inflight = Some(val.max(0.0).round() as u64);
            }
            "orlm_active_batch" => {
                explicit_active_batch = Some(val.max(0.0).round() as u64);
            }
            "orlm_ema_decode_tokens_per_second" => {
                ema_tps = Some(round1(val.max(0.0)));
            }
            "orlm_avg_decode_tokens_per_second" => {
                avg_tps = Some(round1(val.max(0.0)));
            }
            "orlm_last_decode_tokens_per_second" => {
                last_tps = Some(round1(val.max(0.0)));
            }
            "orlm_gpu_kv_utilization_ratio" => {
                out.kv_cache_usage_pct = Some(round1((val * 100.0).clamp(0.0, 100.0)));
            }
            "orlm_salt_cache_hit_token_ratio" => {
                out.cache_salt_hit_ratio_pct = Some(round1((val * 100.0).clamp(0.0, 100.0)));
            }
            "orlm_model_switches_total" => {
                out.model_swaps_total = Some(val.max(0.0).round() as u64);
            }
            "orlm_active_contexts" => {
                out.active_contexts = Some(val.max(0.0).round() as u64);
            }
            "orlm_cross_model_sessions" => {
                out.cross_model_sessions = Some(val.max(0.0).round() as u64);
            }
            "orlm_last_model_switch_seconds" => {
                out.last_model_switch_ms = Some(round1((val * 1000.0).max(0.0)));
            }
            "orlm_max_context_tokens" => {
                let n = val.max(0.0).round() as u64;
                if n > 0 {
                    out.max_context_tokens = Some(n);
                }
            }
            _ => {}
        }
    }

    out.active_batch = explicit_active_batch.or(out.requests_inflight);
    out.tokens_per_sec = ema_tps
        .filter(|&v| v > 0.0)
        .or_else(|| avg_tps.filter(|&v| v > 0.0))
        .or_else(|| last_tps.filter(|&v| v > 0.0))
        .or(ema_tps)
        .or(avg_tps)
        .or(last_tps);
    out
}

/// True when `LlmMetrics` carries at least one populated metric field.
pub fn has_any_metric(m: &LlmMetrics) -> bool {
    m.requests_inflight.is_some()
        || m.active_batch.is_some()
        || m.tokens_per_sec.is_some()
        || m.kv_cache_usage_pct.is_some()
        || m.cache_salt_hit_ratio_pct.is_some()
        || m.model_swaps_total.is_some()
        || m.active_contexts.is_some()
        || m.cross_model_sessions.is_some()
        || m.last_model_switch_ms.is_some()
        || m.vram_used_mib.is_some()
        || m.max_context_tokens.is_some()
}

/// Combine scraped `/metrics` with `/health`'s `max_context_tokens` fallback (pure).
pub fn merge_metrics(
    scraped: Option<LlmMetrics>,
    health_max_ctx: Option<u64>,
) -> Option<LlmMetrics> {
    let mut m = scraped.unwrap_or_default();
    if m.max_context_tokens.is_none() {
        m.max_context_tokens = health_max_ctx;
    }
    has_any_metric(&m).then_some(m)
}

fn float_differs(a: Option<f64>, b: Option<f64>, eps: f64) -> bool {
    match (a, b) {
        (None, None) => false,
        (Some(x), Some(y)) => (x - y).abs() >= eps,
        _ => true,
    }
}

/// Pure material-change predicate filtering sub-epsilon float jitter on `/metrics`.
pub fn metrics_changed_materially(prev: &Option<LlmMetrics>, next: &Option<LlmMetrics>) -> bool {
    match (prev, next) {
        (None, None) => false,
        (Some(a), Some(b)) => {
            a.requests_inflight != b.requests_inflight
                || a.active_batch != b.active_batch
                || a.model_swaps_total != b.model_swaps_total
                || a.active_contexts != b.active_contexts
                || a.cross_model_sessions != b.cross_model_sessions
                || a.vram_used_mib != b.vram_used_mib
                || a.max_context_tokens != b.max_context_tokens
                || float_differs(a.tokens_per_sec, b.tokens_per_sec, TPS_EPSILON)
                || float_differs(a.kv_cache_usage_pct, b.kv_cache_usage_pct, PCT_EPSILON)
                || float_differs(
                    a.cache_salt_hit_ratio_pct,
                    b.cache_salt_hit_ratio_pct,
                    PCT_EPSILON,
                )
                || float_differs(a.last_model_switch_ms, b.last_model_switch_ms, MS_EPSILON)
        }
        _ => true,
    }
}

/// Pure status-write debounce gate: structural state changes (phase, models,
/// GPUs, endpoint, conditions) publish immediately; metrics-only updates wait
/// for `debounce` and require a material delta.
pub fn should_publish_status(
    last_written: &LlmStatus,
    candidate: &LlmStatus,
    elapsed_since_write: Duration,
    metrics_debounce: Duration,
) -> bool {
    let structural_changed = last_written.phase != candidate.phase
        || last_written.node_name != candidate.node_name
        || last_written.allocated_gpus != candidate.allocated_gpus
        || last_written.endpoint != candidate.endpoint
        || last_written.loaded_models != candidate.loaded_models
        || last_written.resident_models != candidate.resident_models
        || last_written.conditions != candidate.conditions;
    if structural_changed {
        return true;
    }
    elapsed_since_write >= metrics_debounce
        && metrics_changed_materially(&last_written.metrics, &candidate.metrics)
}

fn annotation<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.pointer("/metadata/annotations")
        .and_then(Value::as_object)
        .and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Extract declarative hot-swap intent from an `Llm` object (pure).
///
/// Priority for `target_load`:
/// 1. `metadata.annotations["init-pro.io/llm-load-model"]`
/// 2. `spec.runtime.defaultModel`
/// 3. `spec.models[*]` entry with `default: true`
pub fn extract_hotswap_desired(obj: &Value, spec: &LlmSpec) -> LlmHotSwapDesired {
    let target_load = annotation(obj, ANNOTATION_LOAD_MODEL)
        .map(str::to_string)
        .or_else(|| {
            spec.runtime
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            spec.models
                .iter()
                .find(|m| m.default)
                .map(|m| m.alias.clone())
        });
    let mut seen = BTreeSet::new();
    let target_unload: Vec<String> = annotation(obj, ANNOTATION_UNLOAD_MODELS)
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty() && seen.insert((*s).to_string()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let swap_nonce = annotation(obj, ANNOTATION_SWAP_NONCE).map(str::to_string);
    LlmHotSwapDesired {
        target_load,
        target_unload,
        swap_nonce,
    }
}

/// Compute ordered `Unload` -> `Load` ORLM admin calls to converge GPU residency
/// without restarting the process (pure).
pub fn plan_hotswap_actions(
    desired: &LlmHotSwapDesired,
    loaded_models: &[String],
    declared_aliases: &[String],
) -> Vec<HotSwapAction> {
    let declared: BTreeSet<&str> = declared_aliases.iter().map(String::as_str).collect();
    let loaded: BTreeSet<&str> = loaded_models.iter().map(String::as_str).collect();
    let mut actions = Vec::new();
    for alias in &desired.target_unload {
        if declared.contains(alias.as_str())
            && loaded.contains(alias.as_str())
            && desired.target_load.as_deref() != Some(alias.as_str())
        {
            actions.push(HotSwapAction::Unload(alias.clone()));
        }
    }
    if let Some(target) = &desired.target_load {
        if declared.contains(target.as_str()) && !loaded.contains(target.as_str()) {
            actions.push(HotSwapAction::Load(target.clone()));
        }
    }
    actions
}

/// Call ORLM `POST /v1/models/load` or `POST /v1/models/unload` over localhost.
pub async fn call_orlm_model_admin(
    port: u16,
    action: &HotSwapAction,
    timeout: Duration,
) -> Result<ModelAdminReply, String> {
    let (path, alias) = match action {
        HotSwapAction::Load(m) => ("/v1/models/load", m.as_str()),
        HotSwapAction::Unload(m) => ("/v1/models/unload", m.as_str()),
    };
    let client = HttpJson::parse_url(&format!("http://127.0.0.1:{port}"))
        .map_err(|e| format!("invalid orlm admin URL: {e}"))?
        .with_read_timeout(timeout);
    let (code, body) = client
        .post_json(path, &json!({ "model": alias }))
        .await
        .map_err(|e| format!("POST {path} ({alias}) failed: {e}"))?;
    if !(200..300).contains(&code) {
        let detail = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        return Err(format!("POST {path} ({alias}) HTTP {code}: {detail}"));
    }
    Ok(ModelAdminReply {
        status: body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ok")
            .to_string(),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(alias)
            .to_string(),
        switch_ms: body.get("switch_ms").and_then(Value::as_f64),
        evicted_salt_contexts: body.get("evicted_salt_contexts").and_then(Value::as_u64),
        max_context_tokens: body.get("max_context_tokens").and_then(Value::as_u64),
    })
}

#[cfg(test)]
#[path = "llms_metrics_tests.rs"]
mod tests;
