//! `init-pro.io/v1 Llm` lifecycle controller (TODO **03-4**).
//!
//! Responsibilities:
//! 1. Enforce the GPU recreate teardown-hold gate (`teardown_hold::llm_hold`)
//!    so updating an `Llm`'s models / GPU partition / runtime flags waits for
//!    the old ORLM process to exit and `gpu-ledger.json` release confirmation
//!    before launching the replacement (preventing VRAM/OOM overlap).
//! 2. Resolve cluster-internal `Llm` endpoints (`http://llm.k3as.local/v1` via
//!    built-in Router or direct `Llm.status.endpoint`) for `Workflow` & `Agent`
//!    consumers referencing `init-pro.io/llm-ref`.
#![forbid(unsafe_code)]

use std::sync::Arc;

use api::llm_endpoint::{
    default_router_endpoint, parse_llm_ref, resolve_llm_endpoint, ResolvedLlmEndpoint,
    ANNOTATION_LLM_REF,
};
use serde_json::{json, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::controllers::teardown_hold::llm_hold::{
    evaluate_llm_recreate_hold, llm_hold_message, llm_watch_from_annotation,
    llm_watch_to_annotation, LlmRecreateHold, LLM_APPLIED_FINGERPRINT_ANNOTATION,
    LLM_GPU_FINGERPRINT_ANNOTATION,
};
use crate::controllers::teardown_hold::{TEARDOWN_PENDING_ANNOTATION, TEARDOWN_SINCE_ANNOTATION};
use crate::error::ControllerError;
use crate::object::{name, namespace, resource_version, semantic_eq};
use crate::time::now_rfc3339;

const COND_TEARDOWN_HOLD: &str = "TeardownHold";

/// Outcome returned by [`reconcile`] so the worker knows whether to schedule
/// a short resync tick while a teardown hold is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconcileOutcome {
    Steady,
    WaitingForHold,
}

/// Reconcile one `init-pro.io/v1 Llm` (reads fresh object + fresh Nodes).
pub(crate) async fn reconcile(
    client: &Arc<dyn Client>,
    llm: &Value,
    now_unix: u64,
) -> Result<ReconcileOutcome, ControllerError> {
    let ns = namespace(llm).unwrap_or("default");
    let Some(llm_name) = name(llm) else {
        return Ok(ReconcileOutcome::Steady);
    };
    let key = Key::new("init-pro.io", "llms", ns, llm_name);
    let Some(current) = client.get(&key).await? else {
        return Ok(ReconcileOutcome::Steady);
    };
    if current
        .pointer("/metadata/deletionTimestamp")
        .map(|v| !v.is_null())
        .unwrap_or(false)
    {
        return Ok(ReconcileOutcome::Steady);
    }

    // Fetch fresh Nodes ONLY when a teardown hold is active (zero extra reads
    // on the FastPath / StampInitial path).
    let (hosting_nodes, all_nodes) = if let Some(watch) = llm_watch_from_annotation(&current) {
        let host = client
            .get(&Key::new("", "nodes", "", &watch.node))
            .await?
            .into_iter()
            .collect::<Vec<_>>();
        let all = client.list(&KeyPrefix::new("", "nodes", None)).await?;
        (host, all)
    } else {
        (Vec::new(), Vec::new())
    };

    let verdict = evaluate_llm_recreate_hold(&current, &hosting_nodes, &all_nodes);
    let mut next = current.clone();
    let outcome = match verdict {
        LlmRecreateHold::FastPath => return Ok(ReconcileOutcome::Steady),
        LlmRecreateHold::StampInitial { runtime_fp, gpu_fp } => {
            set_annotation(&mut next, LLM_APPLIED_FINGERPRINT_ANNOTATION, &runtime_fp);
            set_annotation(&mut next, LLM_GPU_FINGERPRINT_ANNOTATION, &gpu_fp);
            ReconcileOutcome::Steady
        }
        LlmRecreateHold::Begin(watch) => {
            let since = now_rfc3339(now_unix);
            set_annotation(&mut next, TEARDOWN_SINCE_ANNOTATION, &since);
            set_annotation(
                &mut next,
                TEARDOWN_PENDING_ANNOTATION,
                &llm_watch_to_annotation(&watch),
            );
            set_condition(
                &mut next,
                COND_TEARDOWN_HOLD,
                "True",
                "WaitingForGpuRelease",
                &format!(
                    "Waiting for {} on {} to exit and release GPUs before recreate",
                    watch.owner_id, watch.node
                ),
                &since,
            );
            ReconcileOutcome::WaitingForHold
        }
        LlmRecreateHold::Waiting { watch, reason } => {
            let since_str = current
                .pointer("/metadata/annotations")
                .and_then(|a| a.get(TEARDOWN_SINCE_ANNOTATION))
                .and_then(Value::as_str);
            set_annotation(
                &mut next,
                TEARDOWN_PENDING_ANNOTATION,
                &llm_watch_to_annotation(&watch),
            );
            let msg = llm_hold_message(&watch, reason, &hosting_nodes, since_str);
            set_condition(
                &mut next,
                COND_TEARDOWN_HOLD,
                "True",
                "WaitingForGpuRelease",
                &msg,
                &now_rfc3339(now_unix),
            );
            ReconcileOutcome::WaitingForHold
        }
        LlmRecreateHold::Complete {
            runtime_fp,
            gpu_fp,
            unbind_node,
        } => {
            remove_annotation(&mut next, TEARDOWN_SINCE_ANNOTATION);
            remove_annotation(&mut next, TEARDOWN_PENDING_ANNOTATION);
            set_annotation(&mut next, LLM_APPLIED_FINGERPRINT_ANNOTATION, &runtime_fp);
            set_annotation(&mut next, LLM_GPU_FINGERPRINT_ANNOTATION, &gpu_fp);
            if unbind_node {
                if let Some(spec) = next.get_mut("spec").and_then(Value::as_object_mut) {
                    spec.remove("nodeName");
                }
            }
            set_condition(
                &mut next,
                COND_TEARDOWN_HOLD,
                "False",
                "Released",
                "Previous Llm GPU lease released; safe to launch updated spec",
                &now_rfc3339(now_unix),
            );
            ReconcileOutcome::Steady
        }
    };

    if semantic_eq(&current, &next) {
        return Ok(outcome);
    }
    let rev = resource_version(&current);
    client.update(&key, next, rev).await?;
    Ok(outcome)
}

/// Resolve an object's `init-pro.io/llm-ref` annotation via [`Client`] into a
/// concrete cluster-internal [`ResolvedLlmEndpoint`]. Returns `Ok(None)` when
/// the annotation is absent or the referenced `Llm` has no endpoint yet.
pub(crate) async fn resolve_ref_for_object(
    client: &Arc<dyn Client>,
    obj: &Value,
) -> Result<Option<ResolvedLlmEndpoint>, ControllerError> {
    let Some(raw_ref) = obj
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(ANNOTATION_LLM_REF))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let default_ns = namespace(obj).unwrap_or("default");
    let Some((target_ns, target_name)) = parse_llm_ref(raw_ref, default_ns) else {
        return Ok(Some(default_router_endpoint()));
    };
    let Some(llm) = client
        .get(&Key::new("init-pro.io", "llms", &target_ns, &target_name))
        .await?
    else {
        return Ok(None);
    };
    Ok(resolve_llm_endpoint(&llm))
}

fn set_annotation(obj: &mut Value, key: &str, val: &str) {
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
    meta.get_mut("annotations")
        .and_then(Value::as_object_mut)
        .unwrap()
        .insert(key.to_string(), json!(val));
}

fn remove_annotation(obj: &mut Value, key: &str) {
    if let Some(anns) = obj
        .pointer_mut("/metadata/annotations")
        .and_then(Value::as_object_mut)
    {
        anns.remove(key);
    }
}

fn set_condition(
    obj: &mut Value,
    cond_type: &str,
    status: &str,
    reason: &str,
    message: &str,
    now: &str,
) {
    let existing = obj
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut next = Vec::with_capacity(existing.len() + 1);
    let mut replaced = false;
    for c in existing {
        if c.get("type").and_then(Value::as_str) == Some(cond_type) {
            let same = c.get("status").and_then(Value::as_str) == Some(status);
            let ltt = if same {
                c.get("lastTransitionTime")
                    .and_then(Value::as_str)
                    .unwrap_or(now)
                    .to_string()
            } else {
                now.to_string()
            };
            next.push(json!({
                "type": cond_type,
                "status": status,
                "reason": reason,
                "message": message,
                "lastTransitionTime": ltt,
            }));
            replaced = true;
        } else {
            next.push(c);
        }
    }
    if !replaced {
        next.push(json!({
            "type": cond_type,
            "status": status,
            "reason": reason,
            "message": message,
            "lastTransitionTime": now,
        }));
    }
    if obj.get("status").and_then(Value::as_object).is_none() {
        obj["status"] = json!({});
    }
    obj["status"]["conditions"] = Value::Array(next);
}
