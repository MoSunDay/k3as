//! `init-pro.io/v1` `Llm` first-class built-in inference resource (TODO **03-1**).
//!
//! Symmetrical to [`crate::agent::Agent`]: models an ORLM inference deployment
//! directly inside `k3as` with Pod/Agent scheduling-alignment fields
//! (`nodeName`, `nodeSelector`, `tolerations`, `affinity`, `schedulerName`,
//! `resources`), GPU topology requirements, multi-model hot-swap declarations,
//! ORLM runtime flags, and built-in Router exposure settings.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{Affinity, ResourceRequirements, Toleration};
use kube_core::gvk::GroupVersionKind;
use kube_core::metadata::{ListMeta, ObjectMeta, TypeMeta};
use serde::{Deserialize, Serialize};

use crate::schema::{SchemaRegistry, Scope};

pub const GROUP: &str = "init-pro.io";
pub const VERSION: &str = "v1";
pub const API_VERSION: &str = "init-pro.io/v1";

pub const KIND: &str = "Llm";
pub const PLURAL: &str = "llms";
pub const LIST_KIND: &str = "LlmList";
pub const SHORT_NAME: &str = "llm";

/// Default built-in inference engine.
pub const ENGINE_ORLM: &str = "orlm";

/// Allowed precision spellings for `LlmModelSpec.precision`.
pub const PRECISION_BF16: &str = "bf16";
pub const PRECISION_FP8: &str = "fp8";

/// Observed `status.phase` lifecycle states for an `Llm`.
pub const PHASE_PENDING: &str = "Pending";
pub const PHASE_SCHEDULED: &str = "Scheduled";
pub const PHASE_LOADING: &str = "Loading";
pub const PHASE_WARMUP: &str = "Warmup";
pub const PHASE_READY: &str = "Ready";
pub const PHASE_SWAPPING: &str = "Swapping";
pub const PHASE_DEGRADED: &str = "Degraded";
pub const PHASE_TERMINATING: &str = "Terminating";
pub const PHASE_FAILED: &str = "Failed";

fn default_engine() -> String {
    ENGINE_ORLM.to_string()
}

fn default_gpu_resource() -> String {
    common::gpu::GPU_RESOURCE_NVIDIA.to_string()
}

fn default_phase() -> String {
    PHASE_PENDING.to_string()
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// First-class `init-pro.io/v1` `Llm` object (JSON-only wire format, Q10).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Llm {
    #[serde(flatten)]
    pub types: TypeMeta,
    pub metadata: ObjectMeta,
    pub spec: LlmSpec,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub status: Option<LlmStatus>,
}

/// Desired state of an `Llm` workload (scheduling parity with `AgentSpec`
/// plus ORLM GPU/model/runtime/router configuration).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlmSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_selector: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tolerations: Vec<Toleration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity: Option<Affinity>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scheduler_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
    #[serde(default = "default_engine")]
    pub engine: String,
    #[serde(default)]
    pub gpu: LlmGpuSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<LlmModelSpec>,
    #[serde(default)]
    pub runtime: LlmRuntimeSpec,
    #[serde(default)]
    pub serve: LlmServeSpec,
}

impl Default for LlmSpec {
    fn default() -> Self {
        Self {
            node_name: None,
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            affinity: None,
            scheduler_name: String::new(),
            resources: None,
            engine: default_engine(),
            gpu: LlmGpuSpec::default(),
            models: Vec::new(),
            runtime: LlmRuntimeSpec::default(),
            serve: LlmServeSpec::default(),
        }
    }
}

/// GPU topology & reservation spec consumed by `scheduler::gpu_policy` and
/// `kubelet::gpu::ledger`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlmGpuSpec {
    #[serde(default)]
    pub count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub device_indices: Vec<u64>,
    #[serde(
        rename = "minVramMiB",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub min_vram_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default = "default_gpu_resource")]
    pub resource: String,
}

impl Default for LlmGpuSpec {
    fn default() -> Self {
        Self {
            count: 1,
            device_indices: Vec::new(),
            min_vram_mib: None,
            compute_arch: None,
            product: None,
            vendor: None,
            resource: default_gpu_resource(),
        }
    }
}

/// One model entry served (or hot-swappable) by the `Llm` instance.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlmModelSpec {
    pub alias: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_partition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtp_draft: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub default: bool,
}

/// ORLM runtime knobs compiled into `orlm serve` CLI flags by `kubelet::llms`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlmRuntimeSpec {
    #[serde(default, skip_serializing_if = "is_false")]
    pub adaptive_mtp: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cuda_graph: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_batch: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ram_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_contexts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill_dir: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lazy_gpu: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub keep_in_ram: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pin_model_weights: bool,
    /// Declarative active/default model alias for zero-restart Host-RAM<->GPU hot-swap (TODO 04-4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// Network exposure & built-in `openrusty` Router integration settings.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlmServeSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub expose_via_router: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_path_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cache_salt_affinity: bool,
}

/// Observed status reported by scheduler + node `kubelet::llms` loop.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlmStatus {
    #[serde(default = "default_phase")]
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allocated_gpus: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resident_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<LlmMetrics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<LlmCondition>,
}

impl Default for LlmStatus {
    fn default() -> Self {
        Self {
            phase: default_phase(),
            node_name: None,
            allocated_gpus: Vec::new(),
            endpoint: None,
            loaded_models: Vec::new(),
            resident_models: Vec::new(),
            metrics: None,
            conditions: Vec::new(),
        }
    }
}

/// Lightweight live inference metrics projected from ORLM `/metrics` + `/health`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlmMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_inflight: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_batch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_cache_usage_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_salt_hit_ratio_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_swaps_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_contexts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_model_sessions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_switch_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_used_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<u64>,
}

/// Condition entry on `LlmStatus` (subset of `meta/v1.Condition`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlmCondition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
}

/// Collection wrapper for `Llm`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct LlmList {
    #[serde(flatten)]
    pub types: TypeMeta,
    #[serde(default)]
    pub metadata: ListMeta,
    #[serde(default)]
    pub items: Vec<Llm>,
}

/// Register `init-pro.io/v1 Llm` into a [`SchemaRegistry`] (short name `llm`).
pub fn register(registry: &mut SchemaRegistry) {
    registry.register_with_short_names(
        GROUP,
        VERSION,
        KIND,
        PLURAL,
        LIST_KIND,
        Scope::Namespaced,
        &[SHORT_NAME],
    );
}

/// The GVK for `Llm`.
pub fn gvk() -> GroupVersionKind {
    GroupVersionKind::gvk(GROUP, VERSION, KIND)
}

/// Construct an `Llm` with canonical `TypeMeta` and a `Pending` status.
pub fn new_llm(name: &str, namespace: &str, spec: LlmSpec) -> Llm {
    Llm {
        types: TypeMeta {
            api_version: API_VERSION.to_string(),
            kind: KIND.to_string(),
        },
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            ..ObjectMeta::default()
        },
        spec,
        status: Some(LlmStatus::default()),
    }
}

#[cfg(test)]
#[path = "llm_tests.rs"]
mod tests;
