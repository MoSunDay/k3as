//! Kubernetes-faithful resource model for init-pro (TODO **T1.1**).
//!
//! Built on `kube-core` + `k8s-openapi`. The wire format is **JSON-only for
//! v1** (decision **Q10**): there is no protobuf codec — serde JSON is the
//! sole transport for the API server, etcd storage, and watch streams.
//!
//! # Modules
//!
//! - [`gvk`] — `ApiVersion` parsing + GVK/GVR join helpers.
//! - [`schema`] — `SchemaRegistry`: GVK → type info (kind/plural/list/scope).
//! - [`serde_ext`] — round-trip-faithful JSON (de)serialization helpers.
//! - [`patch`] — Strategic Merge Patch (core/v1 strategies) + JSON Patch fallback.
//! - [`apply`] — Server-Side Apply field-manager (T1.2c).
//! - [`agent`] — the `init-pro.io/v1` `Agent` resource (T7.1 rewrite, Q35).
//! - [`agent_policy`] — T7.7/Q63 Agent action policy + hardened sandbox:
//!   wire types, admission validation, and the node-side narrowing-only
//!   effective-policy/gate engine.
//! - [`initpro`] — the `init-pro.io/v1` CRD types (e.g. `LuaRouter`).
//! - [`traffic`] — `TrafficSplit`: weighted one-click traffic switching
//!   consumed by the Router's NodePort plane (T8.2, Q57).
//! - [`pipeline`] / [`build`] — `ServicePipeline` + `Build`: per-service
//!   CI/CD config and immutable build records (T8.3, Q56).
//! - [`networking`] — the `networking.k8s.io/v1` group (Ingress/IngressClass
//!   consumed by the openrusty Ingress gateway, decision Q32; NetworkPolicy
//!   and its shared LabelSelector matcher for the node-side enforcement
//!   keeper, TODO T4.4 / Q64).
//! - [`validate`] — admission validation for Pod specs/templates: explicit
//!   `imagePullPolicy`, whole-GPU quantities, GPU visibility-env conflict,
//!   and the shared host-direct rules (T4.15/T7.2, Q60/Q61).
#![forbid(unsafe_code)]

pub mod agent;
pub mod agent_policy;
pub mod apply;
pub mod argoproj;
pub mod build;
pub mod discovery;
pub mod gvk;
pub mod initpro;
pub mod llm;
pub mod llm_endpoint;
pub mod llm_validate;
pub mod networking;
pub mod patch;
pub mod pipeline;
pub mod rbac;
pub mod schema;
pub mod serde_ext;
pub mod traffic;
pub mod validate;
pub mod validate_host_direct;

// T7.7/Q63 unit evidence (AS1) — split out of `agent_policy` to respect the
// file-size limit.
#[cfg(test)]
mod agent_policy_tests;

// Convenience re-exports so consumers depend on `api` only.
pub use agent::{
    Agent, AgentCondition, AgentList, AgentSpec, AgentStatus, KIND as AGENT_KIND,
    PLURAL as AGENT_PLURAL,
};
pub use agent_policy::{AgentPolicySpec, AgentSandboxSpec, BindRule, SandboxLimits, ToolClass};
pub use apply::{apply_object, ApplyOptions, ApplyResult, Conflict, ManagedFieldEntry, Operation};
pub use build::{Build, BuildList, BuildSpec, BuildStatus};
pub use discovery::{api_group_list, api_resource_list, core_api_versions};
pub use gvk::{ApiVersion, ApiVersionError, GroupVersionKind, GroupVersionResource};
pub use initpro::{LuaRouter, LuaRouterSpec};
pub use llm::{
    Llm, LlmCondition, LlmGpuSpec, LlmList, LlmMetrics, LlmModelSpec, LlmRuntimeSpec, LlmServeSpec,
    LlmSpec, LlmStatus, KIND as LLM_KIND, PLURAL as LLM_PLURAL,
};
pub use networking::{
    effective_policy_types, ipv4_cidr_range, label_selector_matches, validate_network_policy,
};
pub use networking::{
    HTTPIngressPath, HTTPIngressRuleValue, IPBlock, Ingress, IngressBackend, IngressClass,
    IngressClassList, IngressClassSpec, IngressList, IngressLoadBalancerIngress,
    IngressLoadBalancerStatus, IngressRule, IngressServiceBackend, IngressSpec, IngressStatus,
    IngressTLS, IntOrString, LabelSelector, LabelSelectorRequirement, NetworkPolicy,
    NetworkPolicyEgressRule, NetworkPolicyIngressRule, NetworkPolicyList, NetworkPolicyPeer,
    NetworkPolicyPort, NetworkPolicySpec, ServiceBackendPort, TypedLocalObjectReference,
    API_VERSION as NETWORKING_API_VERSION, GROUP as NETWORKING_GROUP,
    VERSION as NETWORKING_VERSION,
};
pub use patch::{strategic_merge, PatchStrategy};
pub use pipeline::{
    BuildOptions, BuildRef, PipelineImage, PipelineRelease, PipelineSource, PipelineTarget,
    ReleaseStep, RolloutStatus, ServicePipeline, ServicePipelineList, ServicePipelineSpec,
    ServicePipelineStatus,
};
pub use rbac::{
    ClusterRole, ClusterRoleBinding, ClusterRoleBindingList, ClusterRoleList, PolicyRule, Role,
    RoleBinding, RoleBindingList, RoleRef, Subject,
};
pub use schema::{SchemaRegistry, Scope, TypeInfo};
pub use serde_ext::{from_json, to_json, to_json_pretty};
pub use traffic::{
    SplitBackend, TrafficSplit, TrafficSplitList, TrafficSplitSpec, TrafficSplitStatus,
};
pub use validate::{admit, HOST_DIRECT_ROOT, ROOTFS_ANNOTATION};
