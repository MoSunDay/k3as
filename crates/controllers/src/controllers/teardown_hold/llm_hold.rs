//! Recreate runtime-teardown hold for `init-pro.io/v1 Llm` (TODO **03-4**).
//!
//! Pure predicates + verdict math reusing [`super`]'s RFC3339 parser and
//! clock-skew margin (`CONFIRM_MARGIN_SECS`). When an `Llm`'s GPU/model/runtime
//! spec changes while running on a node, this gate holds the new launch until:
//! 1. `status.allocatedGpus` is empty (old ORLM process exited);
//! 2. the hosting node's `status.initProRuntime.released` acknowledges `uid`
//!    (or `"llm:<uid>"`) strictly after `teardown-since + CONFIRM_MARGIN_SECS`;
//! 3. NO node's `status.initProRuntime.gpuLedger.*.allocations` still references
//!    `uid` or `"llm:<uid>"`.
#![forbid(unsafe_code)]

use serde_json::{json, Value};

use super::{
    latest_released_at, parse_rfc3339_lenient, released_after, CONFIRM_MARGIN_SECS,
    TEARDOWN_PENDING_ANNOTATION, TEARDOWN_SINCE_ANNOTATION,
};

/// Annotation recording the last applied runtime-shaping spec fingerprint.
pub(crate) const LLM_APPLIED_FINGERPRINT_ANNOTATION: &str = "init-pro.io/llm-applied-fingerprint";
/// Annotation recording the last applied GPU-topology spec fingerprint (when
/// this changes, the controller clears `spec.nodeName` after release so the
/// scheduler re-places the updated GPU request).
pub(crate) const LLM_GPU_FINGERPRINT_ANNOTATION: &str = "init-pro.io/llm-gpu-fingerprint";

/// One `Llm` incarnation whose GPU runtime teardown the recreate hold awaits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LlmTeardownWatch {
    pub uid: String,
    pub owner_id: String,
    pub node: String,
    pub target_fingerprint: String,
    pub gpu_changed: bool,
}

/// Pure verdict for one `Llm` recreate-hold evaluation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LlmRecreateHold {
    /// Steady state (no spec change requiring GPU teardown, no active hold).
    FastPath,
    /// Initial stamp: record fingerprints on a fresh/unbound `Llm` without
    /// entering a teardown hold.
    StampInitial { runtime_fp: String, gpu_fp: String },
    /// Spec changed while placed on a node: start the teardown hold now.
    Begin(LlmTeardownWatch),
    /// Hold active; awaiting old process exit, node release-ack, or ledger clear.
    Waiting {
        watch: LlmTeardownWatch,
        reason: &'static str,
    },
    /// Teardown fully confirmed: clear hold annotations, advance fingerprints,
    /// and unbind `spec.nodeName` iff `gpu_changed`.
    Complete {
        runtime_fp: String,
        gpu_fp: String,
        unbind_node: bool,
    },
}

/// Deterministic FNV-1a 64-bit hex fingerprint of process-shaping fields
/// (`engine`, `gpu`, `models` minus `default`, `runtime` minus `defaultModel`,
/// `serve.port`). Hot-swappable active-model selectors are stripped so
/// declarative Host-RAM<->GPU swaps never trigger a recreate teardown hold.
pub(crate) fn llm_runtime_fingerprint(llm: &Value) -> String {
    let mut models = llm.pointer("/spec/models").cloned().unwrap_or(Value::Null);
    if let Some(arr) = models.as_array_mut() {
        for m in arr {
            if let Some(obj) = m.as_object_mut() {
                obj.remove("default");
            }
        }
    }
    let mut runtime = llm.pointer("/spec/runtime").cloned().unwrap_or(Value::Null);
    if let Some(obj) = runtime.as_object_mut() {
        obj.remove("defaultModel");
    }
    let canonical = json!({
        "engine": llm.pointer("/spec/engine").unwrap_or(&Value::Null),
        "gpu": llm.pointer("/spec/gpu").unwrap_or(&Value::Null),
        "models": models,
        "runtime": runtime,
        "port": llm.pointer("/spec/serve/port").unwrap_or(&Value::Null),
    });
    fnv1a64_hex(&canonical.to_string())
}

/// Deterministic fingerprint of GPU-placement fields (`gpu`, `nodeSelector`,
/// `tolerations`, `affinity`).
pub(crate) fn llm_gpu_fingerprint(llm: &Value) -> String {
    let canonical = json!({
        "gpu": llm.pointer("/spec/gpu").unwrap_or(&Value::Null),
        "nodeSelector": llm.pointer("/spec/nodeSelector").unwrap_or(&Value::Null),
        "tolerations": llm.pointer("/spec/tolerations").unwrap_or(&Value::Null),
        "affinity": llm.pointer("/spec/affinity").unwrap_or(&Value::Null),
    });
    fnv1a64_hex(&canonical.to_string())
}

fn fnv1a64_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Correlation UID for an `Llm` (prefers `metadata.uid`, falls back to name).
pub(crate) fn llm_uid(llm: &Value) -> String {
    llm.pointer("/metadata/uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| llm.pointer("/metadata/name").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

/// Parse an active `LlmTeardownWatch` from `init-pro.io/teardown-pending`.
pub(crate) fn llm_watch_from_annotation(llm: &Value) -> Option<LlmTeardownWatch> {
    let raw = annotation(llm, TEARDOWN_PENDING_ANNOTATION)?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let obj = parsed.as_object()?;
    let uid = obj.get("uid")?.as_str()?.to_string();
    let node = obj.get("node")?.as_str()?.to_string();
    if uid.is_empty() || node.is_empty() {
        return None;
    }
    let owner_id = obj
        .get("ownerId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("llm:{uid}"));
    let target_fingerprint = obj
        .get("targetFingerprint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let gpu_changed = obj
        .get("gpuChanged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(LlmTeardownWatch {
        uid,
        owner_id,
        node,
        target_fingerprint,
        gpu_changed,
    })
}

/// Serialize one `LlmTeardownWatch` into `init-pro.io/teardown-pending`.
pub(crate) fn llm_watch_to_annotation(w: &LlmTeardownWatch) -> String {
    json!({
        "uid": w.uid,
        "ownerId": w.owner_id,
        "node": w.node,
        "targetFingerprint": w.target_fingerprint,
        "gpuChanged": w.gpu_changed,
    })
    .to_string()
}

/// Pure recreate-hold evaluation for an `Llm` against fresh Node objects.
pub(crate) fn evaluate_llm_recreate_hold(
    llm: &Value,
    hosting_nodes: &[Value],
    all_nodes: &[Value],
) -> LlmRecreateHold {
    let runtime_fp = llm_runtime_fingerprint(llm);
    let gpu_fp = llm_gpu_fingerprint(llm);
    let applied_fp = annotation(llm, LLM_APPLIED_FINGERPRINT_ANNOTATION);
    let applied_gpu_fp = annotation(llm, LLM_GPU_FINGERPRINT_ANNOTATION);
    let since = annotation(llm, TEARDOWN_SINCE_ANNOTATION);
    let pending = llm_watch_from_annotation(llm);

    // Active hold in progress: check confirmation against fresh node state.
    if let Some(mut watch) = pending {
        watch.target_fingerprint = runtime_fp.clone();
        if let Some(prev_gpu) = applied_gpu_fp {
            if prev_gpu != gpu_fp {
                watch.gpu_changed = true;
            }
        }
        let Some(since_secs) = since.and_then(parse_rfc3339_lenient) else {
            return LlmRecreateHold::Begin(watch);
        };
        let gpus_cleared = llm
            .pointer("/status/allocatedGpus")
            .and_then(Value::as_array)
            .map(|a| a.is_empty())
            .unwrap_or(true);
        let acked = hosting_nodes
            .iter()
            .find(|n| crate::object::name(n) == Some(watch.node.as_str()))
            .map(|n| llm_released_after(n, &watch, since_secs))
            .unwrap_or(false);
        let ledger_clean = !llm_ledger_references(all_nodes, &watch);
        if gpus_cleared && acked && ledger_clean {
            return LlmRecreateHold::Complete {
                runtime_fp,
                gpu_fp,
                unbind_node: watch.gpu_changed,
            };
        }
        let reason = if !gpus_cleared {
            "gpu-still-allocated"
        } else if !acked {
            "release-unacked"
        } else {
            "ledger-referenced"
        };
        return LlmRecreateHold::Waiting { watch, reason };
    }

    // Leftover teardown-since without pending watch: clean up.
    if since.is_some() {
        return LlmRecreateHold::Complete {
            runtime_fp,
            gpu_fp,
            unbind_node: false,
        };
    }

    // First observation: stamp baseline fingerprints without blocking.
    let Some(prev_fp) = applied_fp else {
        return LlmRecreateHold::StampInitial { runtime_fp, gpu_fp };
    };
    if prev_fp == runtime_fp {
        return LlmRecreateHold::FastPath;
    }

    // Spec changed! Only enter a GPU teardown hold if the Llm was placed on a
    // node (or still holds GPUs); an unbound Pending Llm advances directly.
    let active_node = llm
        .pointer("/status/nodeName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            llm.pointer("/spec/nodeName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let Some(node) = active_node else {
        return LlmRecreateHold::StampInitial { runtime_fp, gpu_fp };
    };
    let uid = llm_uid(llm);
    let gpu_changed = applied_gpu_fp.is_some_and(|prev| prev != gpu_fp);
    LlmRecreateHold::Begin(LlmTeardownWatch {
        owner_id: format!("llm:{uid}"),
        uid,
        node: node.to_string(),
        target_fingerprint: runtime_fp,
        gpu_changed,
    })
}

/// Actionable human-readable hold message mirroring `teardown_hold::hold_message`.
pub(crate) fn llm_hold_message(
    watch: &LlmTeardownWatch,
    reason: &str,
    hosting_nodes: &[Value],
    since: Option<&str>,
) -> String {
    let ack_at = hosting_nodes
        .iter()
        .find(|n| crate::object::name(n) == Some(watch.node.as_str()))
        .and_then(|n| {
            latest_released_at(n, &watch.owner_id).or_else(|| latest_released_at(n, &watch.uid))
        })
        .unwrap_or("unset");
    format!(
        "Llm recreate hold: old runtime teardown pending for {}@{} ({reason}, ack-at={ack_at}) (teardown-since={}, margin={CONFIRM_MARGIN_SECS}s)",
        watch.owner_id,
        watch.node,
        since.unwrap_or("unset"),
    )
}

fn llm_released_after(node: &Value, watch: &LlmTeardownWatch, since_secs: u64) -> bool {
    released_after(node, &watch.owner_id, since_secs)
        || released_after(node, &watch.uid, since_secs)
}

fn llm_ledger_references(all_nodes: &[Value], watch: &LlmTeardownWatch) -> bool {
    super::ledger_references(all_nodes, &watch.owner_id)
        || super::ledger_references(all_nodes, &watch.uid)
}

fn annotation<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.pointer("/metadata/annotations")
        .and_then(Value::as_object)
        .and_then(|m| m.get(key))
        .and_then(Value::as_str)
}

#[cfg(test)]
mod hotswap_fp_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hotswap_default_model_keeps_runtime_fingerprint_stable() {
        let base = json!({
            "spec": {
                "engine": "orlm",
                "gpu": { "count": 2 },
                "models": [
                    { "alias": "qwen4", "path": "/opt/models/qwen4", "default": true },
                    { "alias": "coder", "path": "/opt/models/coder", "default": false }
                ],
                "runtime": { "keepInRam": true, "defaultModel": "qwen4" },
                "serve": { "port": 9001 }
            }
        });
        let mut swapped = base.clone();
        swapped["spec"]["runtime"]["defaultModel"] = json!("coder");
        swapped["spec"]["models"][0]["default"] = json!(false);
        swapped["spec"]["models"][1]["default"] = json!(true);
        assert_eq!(
            llm_runtime_fingerprint(&base),
            llm_runtime_fingerprint(&swapped),
            "hot-swap active-model edits must not trigger recreate teardown hold"
        );
        let mut real_change = base.clone();
        real_change["spec"]["runtime"]["maxBatch"] = json!(4);
        assert_ne!(
            llm_runtime_fingerprint(&base),
            llm_runtime_fingerprint(&real_change),
            "process-shaping runtime edits must still change fingerprint"
        );
    }
}
