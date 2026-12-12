//! Cluster-internal `Llm` endpoint resolution SSOT (TODO **03-4**).
//!
//! Pure helpers shared across `controllers`, `kubelet`, and `agent` so
//! `Agent` and `Workflow` workloads can transparently address built-in
//! `init-pro.io/v1 Llm` services via either the built-in `openrusty` Router
//! (`http://llm.k3as.local/v1`) or an `Llm`'s direct `status.endpoint` —
//! without hardcoding any credentials or tokens.
#![forbid(unsafe_code)]

use serde_json::{json, Value};

/// Default built-in Router virtual host for `Llm` inference traffic.
pub const DEFAULT_ROUTER_LLM_HOST: &str = "llm.k3as.local";
/// Default OpenAI-compatible path prefix served by ORLM / Router.
pub const DEFAULT_ROUTER_LLM_PATH_PREFIX: &str = "/v1";
/// Default cluster-internal OpenAI-compatible base URL via built-in Router.
pub const DEFAULT_ROUTER_LLM_BASE_URL: &str = "http://llm.k3as.local/v1";

/// Annotation on a `Workflow` or `Agent` referencing a built-in `Llm`:
/// `"router"` (default cluster router), `"<name>"` (same namespace), or
/// `"<namespace>/<name>"`.
pub const ANNOTATION_LLM_REF: &str = "init-pro.io/llm-ref";
/// Resolved OpenAI-compatible base URL stamped onto child `Agent`/`Pod` objects.
pub const ANNOTATION_LLM_ENDPOINT: &str = "init-pro.io/llm-endpoint";
/// Resolved default model alias stamped when the target `Llm` declares one.
pub const ANNOTATION_LLM_MODEL: &str = "init-pro.io/llm-model";

/// Standard OpenAI-compatible base URL env injected into Workflow step Pods.
pub const ENV_OPENAI_BASE_URL: &str = "OPENAI_BASE_URL";
/// init-pro explicit base URL env injected alongside `OPENAI_BASE_URL`.
pub const ENV_LLM_BASE_URL: &str = "INIT_PRO_LLM_BASE_URL";
/// Optional default model alias env injected into Workflow step Pods.
pub const ENV_LLM_MODEL: &str = "INIT_PRO_LLM_MODEL";

/// Resolved cluster-internal connection target for an `Llm` (no credentials).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLlmEndpoint {
    pub base_url: String,
    pub default_model: Option<String>,
}

/// Parse an `init-pro.io/llm-ref` annotation value into either the cluster
/// default Router (`None`) or a specific `(namespace, name)` `Llm` object.
pub fn parse_llm_ref(raw: &str, default_ns: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("router") {
        return None;
    }
    match trimmed.split_once('/') {
        Some((ns, name)) if !ns.is_empty() && !name.is_empty() => {
            Some((ns.to_string(), name.to_string()))
        }
        _ => Some((default_ns.to_string(), trimmed.to_string())),
    }
}

/// Compute the stable OpenAI-compatible base URL for an `init-pro.io/v1 Llm`
/// JSON object (pure):
/// - `spec.serve.exposeViaRouter == true` -> `http://<routerHost|llm.k3as.local><prefix|/v1>`
/// - otherwise -> `<status.endpoint><prefix|/v1>` (when `status.endpoint` is populated).
pub fn resolve_llm_base_url(llm: &Value) -> Option<String> {
    let prefix = normalize_prefix(
        llm.pointer("/spec/serve/routerPathPrefix")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_ROUTER_LLM_PATH_PREFIX),
    );
    if llm
        .pointer("/spec/serve/exposeViaRouter")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let host = llm
            .pointer("/spec/serve/routerHost")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ROUTER_LLM_HOST);
        return Some(format!("http://{host}{prefix}"));
    }
    let endpoint = llm
        .pointer("/status/endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with(&prefix) {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}{prefix}"))
    }
}

/// Extract the default model alias declared by an `Llm` (first `default: true`,
/// else the first entry's `alias` if present).
pub fn default_llm_model(llm: &Value) -> Option<String> {
    let models = llm.pointer("/spec/models").and_then(Value::as_array)?;
    let explicit = models
        .iter()
        .find(|m| m.get("default").and_then(Value::as_bool) == Some(true))
        .and_then(|m| m.get("alias").and_then(Value::as_str));
    explicit
        .or_else(|| {
            models
                .first()
                .and_then(|m| m.get("alias").and_then(Value::as_str))
        })
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve full target metadata from an `Llm` JSON object (pure).
pub fn resolve_llm_endpoint(llm: &Value) -> Option<ResolvedLlmEndpoint> {
    Some(ResolvedLlmEndpoint {
        base_url: resolve_llm_base_url(llm)?,
        default_model: default_llm_model(llm),
    })
}

/// Default cluster router endpoint when `init-pro.io/llm-ref: router` is used.
pub fn default_router_endpoint() -> ResolvedLlmEndpoint {
    ResolvedLlmEndpoint {
        base_url: DEFAULT_ROUTER_LLM_BASE_URL.to_string(),
        default_model: None,
    }
}

/// Inject resolved `Llm` endpoint annotations & non-secret env vars into a Pod
/// (never overwrites user-supplied env entries). Returns `true` if mutated.
pub fn inject_llm_into_pod(pod: &mut Value, target: &ResolvedLlmEndpoint) -> bool {
    let mut changed = stamp_llm_annotations(pod, target);
    for path in ["/spec/containers", "/spec/initContainers"] {
        let Some(containers) = pod.pointer_mut(path).and_then(Value::as_array_mut) else {
            continue;
        };
        for c in containers {
            if ensure_env(c, ENV_OPENAI_BASE_URL, &target.base_url) {
                changed = true;
            }
            if ensure_env(c, ENV_LLM_BASE_URL, &target.base_url) {
                changed = true;
            }
            if let Some(model) = &target.default_model {
                if ensure_env(c, ENV_LLM_MODEL, model) {
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Inject resolved `Llm` endpoint annotations (and default `spec.model` when
/// unset) into an `init-pro.io/v1 Agent`. Returns `true` if mutated.
pub fn inject_llm_into_agent(agent: &mut Value, target: &ResolvedLlmEndpoint) -> bool {
    let mut changed = stamp_llm_annotations(agent, target);
    if let Some(model) = &target.default_model {
        let missing = agent
            .pointer("/spec/model")
            .and_then(Value::as_str)
            .map(str::is_empty)
            .unwrap_or(true);
        if missing {
            if let Some(spec) = agent.get_mut("spec").and_then(Value::as_object_mut) {
                spec.insert("model".to_string(), json!(model));
                changed = true;
            }
        }
    }
    changed
}

fn stamp_llm_annotations(obj: &mut Value, target: &ResolvedLlmEndpoint) -> bool {
    let mut changed = false;
    if obj.get("metadata").and_then(Value::as_object).is_none() {
        obj["metadata"] = json!({});
    }
    let meta = obj
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .unwrap();
    if meta.get("annotations").and_then(Value::as_object).is_none() {
        meta.insert("annotations".to_string(), json!({}));
    }
    let anns = meta
        .get_mut("annotations")
        .and_then(Value::as_object_mut)
        .unwrap();
    if anns.get(ANNOTATION_LLM_ENDPOINT).and_then(Value::as_str) != Some(target.base_url.as_str()) {
        anns.insert(ANNOTATION_LLM_ENDPOINT.to_string(), json!(target.base_url));
        changed = true;
    }
    if let Some(model) = &target.default_model {
        if anns.get(ANNOTATION_LLM_MODEL).and_then(Value::as_str) != Some(model.as_str()) {
            anns.insert(ANNOTATION_LLM_MODEL.to_string(), json!(model));
            changed = true;
        }
    }
    changed
}

fn ensure_env(container: &mut Value, name: &str, value: &str) -> bool {
    let Some(obj) = container.as_object_mut() else {
        return false;
    };
    let entry = obj.entry("env").or_insert_with(|| json!([]));
    let Some(list) = entry.as_array_mut() else {
        return false;
    };
    if list
        .iter()
        .any(|e| e.get("name").and_then(Value::as_str) == Some(name))
    {
        return false;
    }
    list.push(json!({"name": name, "value": value}));
    true
}

fn normalize_prefix(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_router_and_direct_endpoints_and_injects_without_overwriting() {
        let router_llm = json!({
            "spec": {
                "models": [{"alias": "qwen4", "path": "/opt/m", "default": true}],
                "serve": {"exposeViaRouter": true}
            }
        });
        let ep = resolve_llm_endpoint(&router_llm).unwrap();
        assert_eq!(ep.base_url, "http://llm.k3as.local/v1");
        assert_eq!(ep.default_model.as_deref(), Some("qwen4"));

        let direct_llm = json!({
            "spec": {"models": [{"alias": "coder", "path": "/opt/c"}]},
            "status": {"endpoint": "http://192.168.31.224:9003/"}
        });
        let ep2 = resolve_llm_endpoint(&direct_llm).unwrap();
        assert_eq!(ep2.base_url, "http://192.168.31.224:9003/v1");
        assert_eq!(ep2.default_model.as_deref(), Some("coder"));

        let mut pod = json!({
            "metadata": {"name": "step-1"},
            "spec": {"containers": [{"name": "main", "env": [{"name": "OPENAI_BASE_URL", "value": "http://custom/v1"}]}]}
        });
        assert!(inject_llm_into_pod(&mut pod, &ep));
        let envs = pod
            .pointer("/spec/containers/0/env")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(envs[0]["value"], "http://custom/v1");
        assert!(envs
            .iter()
            .any(|e| e["name"] == ENV_LLM_BASE_URL && e["value"] == "http://llm.k3as.local/v1"));

        let mut agent = json!({"metadata": {"name": "ag1"}, "spec": {"agent": "opencoder"}});
        assert!(inject_llm_into_agent(&mut agent, &ep));
        assert_eq!(agent["spec"]["model"], "qwen4");
        assert_eq!(
            agent["metadata"]["annotations"][ANNOTATION_LLM_ENDPOINT],
            "http://llm.k3as.local/v1"
        );
    }
}
