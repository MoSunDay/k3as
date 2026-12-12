//! Unit tests for ORLM Prometheus `/metrics` parsing (including real `node03`
//! wire captures), status debouncing, and declarative hot-swap planning (TODO **04-4**).
#![forbid(unsafe_code)]

use std::time::Duration;

use api::llm::{LlmMetrics, LlmModelSpec, LlmRuntimeSpec, LlmSpec, LlmStatus, PHASE_READY};
use serde_json::json;

use super::*;

#[test]
fn parses_real_node03_orlm_metrics_and_multimodel_swaps() {
    let real_scrape = r#"
# HELP orlm_info Static metadata about the running ORLM engine.
# TYPE orlm_info gauge
orlm_info{model="Qwen4-35B-A3B-FP8",mtp="true",gpu_stages="2"} 1
orlm_uptime_seconds 11978.682
orlm_requests_inflight 3
orlm_requests_total{endpoint="chat",status="ok"} 42
orlm_last_decode_tokens_per_second 51.20
orlm_ema_decode_tokens_per_second 48.74
orlm_avg_decode_tokens_per_second 47.10
orlm_max_context_tokens 312000
orlm_active_contexts 5
orlm_gpu_kv_utilization_ratio 0.4265
orlm_salt_cache_hit_token_ratio 0.8732
orlm_models_registered 2
orlm_models_gpu_resident 1
orlm_models_ram_cached 1
orlm_model_switches_total 7
orlm_last_model_switch_seconds 0.118400
orlm_cross_model_sessions 4
"#;
    let m = parse_orlm_metrics(real_scrape);
    assert_eq!(m.requests_inflight, Some(3));
    assert_eq!(m.active_batch, Some(3));
    assert_eq!(m.tokens_per_sec, Some(48.7));
    assert_eq!(m.kv_cache_usage_pct, Some(42.7));
    assert_eq!(m.cache_salt_hit_ratio_pct, Some(87.3));
    assert_eq!(m.model_swaps_total, Some(7));
    assert_eq!(m.active_contexts, Some(5));
    assert_eq!(m.cross_model_sessions, Some(4));
    assert_eq!(m.last_model_switch_ms, Some(118.4));
    assert_eq!(m.max_context_tokens, Some(312_000));
}

#[test]
fn debounce_gate_publishes_structural_changes_immediately_and_filters_jitter() {
    let base = LlmStatus {
        phase: PHASE_READY.to_string(),
        loaded_models: vec!["qwen4".to_string()],
        metrics: Some(LlmMetrics {
            requests_inflight: Some(1),
            active_batch: Some(1),
            tokens_per_sec: Some(40.0),
            kv_cache_usage_pct: Some(25.0),
            cache_salt_hit_ratio_pct: Some(80.0),
            model_swaps_total: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let debounce = Duration::from_secs(10);

    // Sub-epsilon float jitter is suppressed even after debounce window.
    let mut jitter = base.clone();
    jitter.metrics.as_mut().unwrap().tokens_per_sec = Some(40.2);
    jitter.metrics.as_mut().unwrap().kv_cache_usage_pct = Some(25.2);
    assert!(!should_publish_status(
        &base,
        &jitter,
        Duration::from_secs(30),
        debounce
    ));

    // Material metrics change waits for debounce window.
    let mut material = base.clone();
    material.metrics.as_mut().unwrap().tokens_per_sec = Some(45.5);
    assert!(!should_publish_status(
        &base,
        &material,
        Duration::from_secs(3),
        debounce
    ));
    assert!(should_publish_status(
        &base,
        &material,
        Duration::from_secs(10),
        debounce
    ));

    // Structural change (loadedModels or phase) publishes immediately at 0ms.
    let mut structural = base.clone();
    structural.loaded_models = vec!["coder".to_string()];
    assert!(should_publish_status(
        &base,
        &structural,
        Duration::ZERO,
        debounce
    ));
}

#[test]
fn hotswap_extraction_and_planning_orders_unload_before_load() {
    let spec = LlmSpec {
        models: vec![
            LlmModelSpec {
                alias: "qwen4".to_string(),
                path: "/opt/models/qwen4".to_string(),
                default: true,
                ..Default::default()
            },
            LlmModelSpec {
                alias: "coder".to_string(),
                path: "/opt/models/coder".to_string(),
                default: false,
                ..Default::default()
            },
        ],
        runtime: LlmRuntimeSpec {
            default_model: Some("coder".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let obj = json!({
        "metadata": {
            "annotations": {
                ANNOTATION_UNLOAD_MODELS: "qwen4, ghost"
            }
        }
    });
    let desired = extract_hotswap_desired(&obj, &spec);
    assert_eq!(desired.target_load.as_deref(), Some("coder"));
    assert_eq!(desired.target_unload, vec!["qwen4", "ghost"]);

    let actions = plan_hotswap_actions(
        &desired,
        &["qwen4".to_string()],
        &["qwen4".to_string(), "coder".to_string()],
    );
    assert_eq!(
        actions,
        vec![
            HotSwapAction::Unload("qwen4".to_string()),
            HotSwapAction::Load("coder".to_string()),
        ]
    );

    // Already converged -> empty plan.
    let noop = plan_hotswap_actions(
        &desired,
        &["coder".to_string()],
        &["qwen4".to_string(), "coder".to_string()],
    );
    assert!(noop.is_empty());
}
