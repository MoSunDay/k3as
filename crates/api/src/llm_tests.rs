use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{
    Affinity, NodeAffinity, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm,
    ResourceRequirements, Toleration,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use serde_json::json;

use super::*;
use crate::apply::{apply_object, set_managed_fields, ApplyOptions};
use crate::patch::PatchStrategy;
use crate::serde_ext::{from_json, round_trip, to_json, to_json_pretty};
use crate::validate::admit;

fn fully_populated_llm() -> Llm {
    let mut llm = new_llm(
        "orlm-qwen4",
        "default",
        LlmSpec {
            node_name: Some("node03".to_string()),
            node_selector: BTreeMap::from([(
                "init-pro.io/workload-class".to_string(),
                "llm-inference".to_string(),
            )]),
            tolerations: vec![Toleration {
                effect: Some("NoSchedule".to_string()),
                key: Some("init-pro.io/workload".to_string()),
                operator: Some("Equal".to_string()),
                toleration_seconds: None,
                value: Some("llm-inference".to_string()),
            }],
            affinity: Some(Affinity {
                node_affinity: Some(NodeAffinity {
                    preferred_during_scheduling_ignored_during_execution: None,
                    required_during_scheduling_ignored_during_execution: Some(NodeSelector {
                        node_selector_terms: vec![NodeSelectorTerm {
                            match_expressions: Some(vec![NodeSelectorRequirement {
                                key: "gpu.init-pro.io/arch".to_string(),
                                operator: "In".to_string(),
                                values: Some(vec!["sm_70".to_string()]),
                            }]),
                            match_fields: None,
                        }],
                    }),
                }),
                pod_affinity: None,
                pod_anti_affinity: None,
            }),
            scheduler_name: "init-pro-scheduler".to_string(),
            resources: Some(ResourceRequirements {
                claims: None,
                limits: Some(BTreeMap::from([(
                    "memory".to_string(),
                    Quantity("32Gi".to_string()),
                )])),
                requests: Some(BTreeMap::from([(
                    "cpu".to_string(),
                    Quantity("4".to_string()),
                )])),
            }),
            engine: ENGINE_ORLM.to_string(),
            gpu: LlmGpuSpec {
                count: 2,
                device_indices: vec![0, 1],
                min_vram_mib: Some(28672),
                compute_arch: Some("sm_70".to_string()),
                product: Some("Tesla-V100-SXM2-32GB".to_string()),
                vendor: Some("nvidia".to_string()),
                resource: "nvidia.com/gpu".to_string(),
            },
            models: vec![
                LlmModelSpec {
                    alias: "qwen4".to_string(),
                    path: "/opt/models/qwen4.gguf".to_string(),
                    gpu_partition: Some("0,1".to_string()),
                    mtp_draft: Some(3),
                    precision: Some(PRECISION_BF16.to_string()),
                    default: true,
                },
                LlmModelSpec {
                    alias: "coder-fp8".to_string(),
                    path: "/opt/models/coder.gguf".to_string(),
                    gpu_partition: None,
                    mtp_draft: None,
                    precision: Some(PRECISION_FP8.to_string()),
                    default: false,
                },
            ],
            runtime: LlmRuntimeSpec {
                adaptive_mtp: true,
                cuda_graph: true,
                max_batch: Some(6),
                host_ram_gb: Some(24),
                max_contexts: Some(312_000),
                spill_dir: Some("/var/lib/orlm/spill".to_string()),
                lazy_gpu: false,
                keep_in_ram: true,
                pin_model_weights: true,
                default_model: Some("qwen4".to_string()),
            },
            serve: LlmServeSpec {
                port: Some(9001),
                expose_via_router: true,
                router_host: Some("llm.k3as.local".to_string()),
                router_path_prefix: Some("/v1".to_string()),
                cache_salt_affinity: true,
            },
        },
    );
    llm.status = Some(LlmStatus {
        phase: PHASE_READY.to_string(),
        node_name: Some("node03".to_string()),
        allocated_gpus: vec![0, 1],
        endpoint: Some("http://192.168.31.224:9001".to_string()),
        loaded_models: vec!["qwen4".to_string()],
        resident_models: vec!["qwen4".to_string(), "coder-fp8".to_string()],
        metrics: Some(LlmMetrics {
            requests_inflight: Some(2),
            active_batch: Some(2),
            tokens_per_sec: Some(48.5),
            kv_cache_usage_pct: Some(31.2),
            cache_salt_hit_ratio_pct: Some(82.4),
            model_swaps_total: Some(3),
            active_contexts: Some(4),
            cross_model_sessions: Some(2),
            last_model_switch_ms: Some(118.5),
            vram_used_mib: Some(44_044),
            max_context_tokens: Some(312_000),
        }),
        conditions: vec![LlmCondition {
            type_: "Ready".to_string(),
            status: "True".to_string(),
            reason: "ModelReady".to_string(),
            message: "serving /v1/models".to_string(),
            last_transition_time: Some("2026-12-12T03:00:00Z".to_string()),
        }],
    });
    llm
}

#[test]
fn register_and_resolve_llm_with_short_name() {
    let mut reg = SchemaRegistry::new();
    register(&mut reg);
    let info = reg.get(&gvk()).expect("Llm registered");
    assert_eq!(info.kind, "Llm");
    assert_eq!(info.resource, "llms");
    assert_eq!(info.list_kind, "LlmList");
    assert_eq!(info.scope, Scope::Namespaced);
    assert_eq!(info.short_names, vec!["llm".to_string()]);
}

#[test]
fn llm_json_round_trip_and_wire_shape_contract() {
    let llm = fully_populated_llm();
    assert_eq!(round_trip(&llm).unwrap(), llm);

    let pretty = to_json_pretty(&llm).unwrap();
    for frag in [
        "\"apiVersion\": \"init-pro.io/v1\"",
        "\"kind\": \"Llm\"",
        "\"engine\": \"orlm\"",
        "\"minVramMiB\": 28672",
        "\"computeArch\": \"sm_70\"",
        "\"deviceIndices\"",
        "\"gpuPartition\": \"0,1\"",
        "\"mtpDraft\": 3",
        "\"adaptiveMtp\": true",
        "\"cudaGraph\": true",
        "\"exposeViaRouter\": true",
        "\"cacheSaltAffinity\": true",
        "\"allocatedGpus\"",
        "\"loadedModels\"",
        "\"residentModels\"",
    ] {
        assert!(pretty.contains(frag), "missing {frag} in:\n{pretty}");
    }

    let mut no_status = llm.clone();
    no_status.status = None;
    assert!(!String::from_utf8(to_json(&no_status).unwrap())
        .unwrap()
        .contains("\"status\""));

    // Empty status defaults phase to Pending; omitted engine defaults to "orlm".
    let minimal: Llm = from_json(
        br#"{
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "m1", "namespace": "default"},
        "spec": {"models": [{"alias": "q", "path": "/opt/models/q.gguf"}]},
        "status": {}
    }"#,
    )
    .unwrap();
    assert_eq!(minimal.spec.engine, ENGINE_ORLM);
    assert_eq!(minimal.spec.gpu.count, 1);
    assert_eq!(minimal.spec.gpu.resource, "nvidia.com/gpu");
    assert_eq!(minimal.status.unwrap().phase, PHASE_PENDING);
}

fn ssa_opts(manager: &str) -> ApplyOptions {
    ApplyOptions {
        field_manager: manager.to_string(),
        api_version: API_VERSION.to_string(),
        ..Default::default()
    }
}

#[test]
fn llm_ssa_field_ownership_merges_disjoint_and_detects_conflict() {
    let strat = PatchStrategy::default();
    let base = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "qwen4", "namespace": "default"},
        "spec": {
            "gpu": {"count": 2, "computeArch": "sm_70"},
            "models": [{"alias": "qwen4", "path": "/opt/models/qwen4.gguf"}]
        }
    });
    let mut r1 = apply_object(None, &base, &ssa_opts("ops-cli"), &strat);
    assert!(r1.conflicts.is_empty());
    set_managed_fields(&mut r1.value, r1.managed_fields);

    // Second manager touches spec.serve only -> clean disjoint merge.
    let serve_patch = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "qwen4", "namespace": "default"},
        "spec": {"serve": {"exposeViaRouter": true, "cacheSaltAffinity": true}}
    });
    let mut r2 = apply_object(
        Some(&r1.value),
        &serve_patch,
        &ssa_opts("router-ctl"),
        &strat,
    );
    assert!(r2.conflicts.is_empty());
    set_managed_fields(&mut r2.value, r2.managed_fields);
    assert_eq!(r2.value["spec"]["gpu"]["count"], 2);
    assert_eq!(r2.value["spec"]["serve"]["cacheSaltAffinity"], true);

    // Conflicting edit on spec.gpu.count without force -> conflict reported.
    let conflict_patch = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "qwen4", "namespace": "default"},
        "spec": {"gpu": {"count": 1}}
    });
    let r3 = apply_object(Some(&r2.value), &conflict_patch, &ssa_opts("other"), &strat);
    assert!(
        !r3.conflicts.is_empty(),
        "expected SSA conflict on spec.gpu.count"
    );
}

#[test]
fn admit_validates_llm_and_rejects_illegal_fields() {
    let valid = serde_json::to_value(fully_populated_llm()).unwrap();
    assert!(admit(GROUP, KIND, &valid).is_ok());

    let cases: Vec<(&str, serde_json::Value)> = vec![
        (
            "missing spec",
            json!({"apiVersion": "init-pro.io/v1", "kind": "Llm"}),
        ),
        (
            "bad engine",
            json!({"spec": {"engine": "vllm", "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        ("empty models", json!({"spec": {"models": []}})),
        (
            "dup alias",
            json!({"spec": {"models": [{"alias": "a", "path": "/m1"}, {"alias": "a", "path": "/m2"}]}}),
        ),
        (
            "two defaults",
            json!({"spec": {"models": [{"alias": "a", "path": "/m1", "default": true}, {"alias": "b", "path": "/m2", "default": true}]}}),
        ),
        (
            "bad precision",
            json!({"spec": {"models": [{"alias": "a", "path": "/m", "precision": "int4"}]}}),
        ),
        (
            "relative path",
            json!({"spec": {"models": [{"alias": "a", "path": "models/a.gguf"}]}}),
        ),
        (
            "traversal path",
            json!({"spec": {"models": [{"alias": "a", "path": "/opt/../etc/shadow"}]}}),
        ),
        (
            "zero gpus",
            json!({"spec": {"gpu": {"count": 0}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "dup deviceIndices",
            json!({"spec": {"gpu": {"count": 2, "deviceIndices": [0, 0]}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "len mismatch deviceIndices",
            json!({"spec": {"gpu": {"count": 2, "deviceIndices": [0]}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "bad gpu resource",
            json!({"spec": {"gpu": {"count": 1, "resource": "cpu"}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "bad arch",
            json!({"spec": {"gpu": {"count": 1, "computeArch": "ampere"}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "zero vram",
            json!({"spec": {"gpu": {"count": 1, "minVramMiB": 0}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "zero port",
            json!({"spec": {"serve": {"port": 0}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "bad prefix",
            json!({"spec": {"serve": {"routerPathPrefix": "v1"}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "maxBatch > 6",
            json!({"spec": {"runtime": {"maxBatch": 7}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "maxBatch == 0",
            json!({"spec": {"runtime": {"maxBatch": 0}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "mtpDraft > 5",
            json!({"spec": {"models": [{"alias": "a", "path": "/m", "mtpDraft": 6}]}}),
        ),
        (
            "secret api key in alias",
            json!({"spec": {"models": [{"alias": "sk-live-secret123", "path": "/m"}]}}),
        ),
        (
            "secret bearer in gpuPartition",
            json!({"spec": {"models": [{"alias": "a", "path": "/m", "gpuPartition": "Bearer abc123"}]}}),
        ),
        (
            "secret key name in spec",
            json!({"spec": {"api_key": "hardcoded", "models": [{"alias": "a", "path": "/m"}]}}),
        ),
        (
            "private key in spillDir",
            json!({"spec": {"runtime": {"spillDir": "/tmp/-----BEGIN PRIVATE KEY-----"}, "models": [{"alias": "a", "path": "/m"}]}}),
        ),
    ];
    for (label, body) in cases {
        assert!(
            admit(GROUP, KIND, &body).is_err(),
            "case {label} must reject"
        );
    }
}

#[test]
fn validate_llm_runtime_default_model_must_match_declared_alias() {
    let mut llm = fully_populated_llm();
    llm.spec.runtime.default_model = Some("coder-fp8".to_string());
    assert!(crate::llm_validate::validate_llm_spec(&llm.spec).is_ok());
    llm.spec.runtime.default_model = Some("ghost-model".to_string());
    let err = crate::llm_validate::validate_llm_spec(&llm.spec).unwrap_err();
    assert!(err.contains("defaultModel"), "unexpected err: {err}");
}
