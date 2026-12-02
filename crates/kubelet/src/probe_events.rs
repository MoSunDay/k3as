//! Readiness triage events (TODO **T4.2**, G62 readiness fix): a probe
//! that is DECLARED but malformed or unsupported can never run, so its
//! container stays NotReady (upstream would have rejected the pod at
//! admission; the kubelet cannot, so it fails closed). This module
//! reports WHY through a `ProbeInvalid` Warning event, deduped per pod
//! incarnation (`ns/name#uid:<uid>`), container and probe kind so one
//! bad declaration costs one event, not one per sync cycle.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::http::HttpJson;
use crate::objects::PodView;
use crate::probes::{pod_identity, ProbeSpec};

/// Warning reason for a declared-but-unusable probe.
pub const PROBE_INVALID_REASON: &str = "ProbeInvalid";

/// A core/v1 Warning event for one invalid probe of `view`, ready to POST
/// to the events REST (`generateName` lets the apiserver suffix a unique
/// name, the `config_error_event` precedent).
pub fn invalid_probe_event(
    view: &PodView,
    container: &str,
    kind: &str,
    reason: &str,
    node: &str,
    now: &str,
) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Event",
        "metadata": {
            "generateName": format!("{}.{}.{kind}.", view.name, container),
            "namespace": view.namespace,
        },
        "involvedObject": {
            "kind": "Pod",
            "apiVersion": "v1",
            "namespace": view.namespace,
            "name": view.name,
            "uid": view.uid,
            "fieldPath": format!("spec.containers{{{container}}}"),
        },
        "reason": PROBE_INVALID_REASON,
        "message": format!("{kind}Probe is invalid and cannot run: {reason}"),
        "type": "Warning",
        "count": 1,
        "firstTimestamp": now,
        "lastTimestamp": now,
        "source": {"component": "kubelet", "host": node},
    })
}

/// Every declared-but-invalid probe of `view`, as (container, kind,
/// reason). Pure; the emitter below turns each into one deduped event.
pub fn invalid_probes(view: &PodView) -> Vec<(&str, &'static str, &str)> {
    let mut out = Vec::new();
    for spec in &view.containers {
        for (kind, probe) in [
            ("startup", &spec.startup_probe),
            ("readiness", &spec.readiness_probe),
            ("liveness", &spec.liveness_probe),
        ] {
            if let Some(reason) = probe.as_ref().and_then(ProbeSpec::invalid_reason) {
                out.push((spec.name.as_str(), kind, reason));
            }
        }
    }
    out
}

/// POST one `ProbeInvalid` event per (pod incarnation, container, probe
/// kind) whose reason changed; `last` dedupes across cycles and is
/// pruned to the live set. Errors are logged at debug (the status write
/// path has the same posture) and retried next cycle.
pub async fn emit_invalid_probe_events(
    client: &HttpJson,
    node_name: &str,
    wanted: &BTreeMap<String, PodView>,
    last: &mut BTreeMap<String, String>,
    now: &str,
) {
    let mut live: BTreeSet<String> = BTreeSet::new();
    for view in wanted.values() {
        if view.deleted {
            continue;
        }
        for (container, kind, reason) in invalid_probes(view) {
            let dedup = format!(
                "{pod_identity}/{container}/{kind}",
                pod_identity = pod_identity(&view.key, &view.uid)
            );
            live.insert(dedup.clone());
            if last.get(&dedup).is_some_and(|r| r == reason) {
                continue; // already reported this exact reason
            }
            let event = invalid_probe_event(view, container, kind, reason, node_name, now);
            let path = format!("/api/v1/namespaces/{}/events", view.namespace);
            match client.post_json(&path, &event).await {
                Ok((201, _)) => {
                    last.insert(dedup, reason.to_string());
                }
                Ok((code, body)) => tracing::debug!(
                    target: "init-pro",
                    code = code, %body,
                    "kubelet: invalid-probe event POST rejected"
                ),
                Err(e) => tracing::debug!(
                    target: "init-pro",
                    error = %e,
                    "kubelet: invalid-probe event POST failed"
                ),
            }
        }
    }
    last.retain(|k, _| live.contains(k));
}
