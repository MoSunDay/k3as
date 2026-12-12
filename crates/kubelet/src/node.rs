//! Node registration + heartbeat loops (TODO **T4.2**).
//!
//! Task 3 of [`crate::runner::spawn`]: ensure the Node object exists
//! (GET -> 404 -> POST, tolerating a concurrent 409), then every heartbeat
//! period renew the `kube-node-lease` Lease and refresh the node's Ready
//! status via a full PUT (resourceVersion preserved, so CAS; a 409 just
//! retries on the next tick). All failures are logged and retried.
//!
//! B2 (long-run bug sweep): the status PUT is change-gated -- liveness is
//! the Lease, so the Node object is only rewritten when its content changed
//! (`node_status::semantically_equal`) or once per
//! `node_status::STATUS_REFRESH_FLOOR`; a clock-only heartbeat is not a
//! write. Unchanged conditions keep their `lastTransitionTime`.
//!
//! T4.2 hardening: the annotation `init-pro.io/kubelet-port` (the relay
//! discovery key, T4.2 Scope C / Q31) is only set at Node creation, so an
//! operator changing `--kubelet-port` and restarting the agent would leave
//! a stale port behind. The heartbeat therefore also reconciles that
//! annotation on every refresh via
//! [`reconciled_kubelet_port_annotation`] (no extra request: the corrected
//! map rides the same GET-modify-PUT as the status refresh, and the write
//! is skipped entirely when the annotation already matches).

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::http::HttpJson;
use crate::node_status::{self, StatusGate};
use crate::objects;
use crate::runner::KubeletConfig;

/// Annotation key on the Node object carrying the local log/exec listener
/// port (frozen contract with `apiserver::pod_io`; NOTE: the key contains
/// '/', so never address it through a JSON pointer).
const KUBELET_PORT_ANNOTATION: &str = "init-pro.io/kubelet-port";

/// Task 3: ensure the Node object exists, then heartbeat the lease and the
/// node Ready status every heartbeat period.
pub(crate) async fn node_task(
    client: Arc<HttpJson>,
    cfg: KubeletConfig,
    gpu: crate::gpu::GpuHandle,
    shutdown: infra::Shutdown,
) {
    loop {
        match ensure_node(&client, &cfg).await {
            Ok(()) => break,
            Err(e) => {
                tracing::warn!(target: "init-pro", error = %e, "kubelet: node registration failed; retrying");
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
    let mut tick = tokio::time::interval(cfg.heartbeat_period);
    // B2: the status write gate rides the loop as a value.
    let mut status_gate = StatusGate::default();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        status_gate = heartbeat(&client, &cfg, &gpu, status_gate).await;
    }
}

async fn ensure_node(client: &HttpJson, cfg: &KubeletConfig) -> Result<(), String> {
    let name = cfg.node_name.as_str();
    let path = format!("/api/v1/nodes/{name}");
    match client.get_json(&path).await {
        Ok((200, _)) => Ok(()),
        Ok((404, _)) => {
            let body = objects::node_object(
                name,
                &cfg.node_ip,
                cfg.kubelet_port,
                &cfg.runtime_version,
                &now_str(),
            );
            match client.post_json("/api/v1/nodes", &body).await {
                Ok((code, _)) if code == 200 || code == 201 => Ok(()),
                Ok((409, _)) => Ok(()), // created concurrently elsewhere
                Ok((code, resp)) => Err(format!("POST node -> HTTP {code}: {resp}")),
                Err(e) => Err(e.to_string()),
            }
        }
        Ok((code, resp)) => Err(format!("GET node -> HTTP {code}: {resp}")),
        Err(e) => Err(e.to_string()),
    }
}

/// One heartbeat: renew (or create) the node lease, refresh node status
/// when it changed. Returns the status gate for the next tick (B2).
async fn heartbeat(
    client: &HttpJson,
    cfg: &KubeletConfig,
    gpu: &crate::gpu::GpuHandle,
    status_gate: StatusGate,
) -> StatusGate {
    let name = cfg.node_name.as_str();
    let now = now_str();
    let lease_path =
        format!("/apis/coordination.k8s.io/v1/namespaces/kube-node-lease/leases/{name}");
    let lease = match client.get_json(&lease_path).await {
        Ok((200, l)) => Some(l),
        Ok((404, _)) => None,
        Ok((code, resp)) => {
            tracing::warn!(target: "init-pro", code = %code, %resp, "kubelet: lease GET failed");
            return status_gate;
        }
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "kubelet: lease GET failed");
            return status_gate;
        }
    };
    let write = match lease {
        Some(l) => {
            client
                .put_json(&lease_path, &objects::renew_lease(&l, &now))
                .await
        }
        None => {
            let path = "/apis/coordination.k8s.io/v1/namespaces/kube-node-lease/leases";
            client
                .post_json(
                    path,
                    &objects::new_lease("kube-node-lease", name, name, &now),
                )
                .await
        }
    };
    match write {
        Ok((code, _)) if code == 200 || code == 201 || code == 409 => {}
        Ok((code, resp)) => {
            tracing::warn!(target: "init-pro", code = %code, %resp, "kubelet: lease write rejected");
        }
        Err(e) => tracing::warn!(target: "init-pro", error = %e, "kubelet: lease write failed"),
    }
    refresh_node_status(client, cfg, gpu, &now, status_gate).await
}

/// GET the node, replace `.status` with fresh Ready/capacity, full PUT back
/// (resourceVersion preserved -> CAS; a 409 just retries next tick). The
/// same PUT also converges a stale kubelet-port annotation (T4.2 hardening).
///
/// B2: the PUT is skipped when the status is semantically unchanged and no
/// port annotation repair is pending, unless the last write is older than
/// the floor; returns the gate unchanged on a skipped/rejected write.
async fn refresh_node_status(
    client: &HttpJson,
    cfg: &KubeletConfig,
    gpu: &crate::gpu::GpuHandle,
    now: &str,
    gate: StatusGate,
) -> StatusGate {
    let name = cfg.node_name.as_str();
    let path = format!("/api/v1/nodes/{name}");
    let Ok((200, mut node)) = client.get_json(&path).await else {
        return gate;
    };
    let Some(mut status) = objects::node_object(
        name,
        &cfg.node_ip,
        cfg.kubelet_port,
        &cfg.runtime_version,
        now,
    )
    .pointer("/status")
    .cloned() else {
        return gate;
    };
    // GPU publication (T7.2, Q61): auto mode detects once per heartbeat
    // (cache TTL = the heartbeat period), then the plane decorates
    // capacity/allocatable + the frozen initProRuntime extension in place.
    let _ = crate::gpu::refresh_totals(gpu, cfg.heartbeat_period).await;
    let desired_gpu_labels =
        crate::gpu::publish_snapshot(&mut crate::gpu::lock(gpu), cfg, &mut status, unix_now());
    // B2: unchanged conditions keep their transition stamp, then a
    // clock-only difference is not a change (and so not a write).
    node_status::carry_transition_times(node.get("status"), &mut status);
    let annotations = reconciled_kubelet_port_annotation(&node, cfg.kubelet_port);
    let labels = crate::gpu::topology::reconciled_gpu_labels(&node, &desired_gpu_labels);
    let changed = !node_status::semantically_equal(node.get("status"), &status)
        || annotations.is_some()
        || labels.is_some();
    let instant = std::time::Instant::now();
    if !gate.due(changed, instant) {
        return gate;
    }
    if let Some(annotations) = annotations {
        tracing::info!(
            target: "init-pro",
            node = name,
            port = cfg.kubelet_port,
            "kubelet: node kubelet-port annotation stale; reconciling"
        );
        node["metadata"]["annotations"] = annotations;
    }
    if let Some(labels) = labels {
        node["metadata"]["labels"] = labels;
    }
    node["status"] = status;
    match client.put_json(&path, &node).await {
        Ok((200, _)) => gate.mark(instant),
        Ok((code, resp)) => {
            tracing::debug!(target: "init-pro", code = %code, %resp, "kubelet: node refresh rejected");
            gate
        }
        Err(e) => {
            tracing::debug!(target: "init-pro", error = %e, "kubelet: node refresh failed");
            gate
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn now_str() -> String {
    common::time::now_rfc3339(unix_now())
}

/// Pure decision for kubelet-port annotation convergence (T4.2 hardening):
/// does the stored Node need a new `metadata.annotations`, and if so what
/// should the corrected map be?
///
/// Returns `Some(annotations)`: every pre-existing annotation preserved and
/// [`KUBELET_PORT_ANNOTATION`] set to `kubelet_port`, for when the stored
/// annotation is missing, non-string or stale. Returns `None` when it
/// already matches, so the heartbeat skips the write and causes no extra
/// CAS/resourceVersion churn on the happy path.
pub(crate) fn reconciled_kubelet_port_annotation(node: &Value, kubelet_port: u16) -> Option<Value> {
    // `get` chains, not a pointer: the annotation key contains '/'.
    let stored = node
        .get("metadata")
        .and_then(|m| m.get("annotations"))
        .and_then(|a| a.get(KUBELET_PORT_ANNOTATION))
        .and_then(Value::as_str);
    let wanted = kubelet_port.to_string();
    if stored == Some(wanted.as_str()) {
        return None;
    }
    let mut annotations = node
        .get("metadata")
        .and_then(|m| m.get("annotations"))
        .filter(|a| a.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    annotations[KUBELET_PORT_ANNOTATION] = Value::String(wanted);
    Some(annotations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node_with_annotations(annotations: Value) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "9", "annotations": annotations},
            "spec": {},
            "status": {},
        })
    }

    #[test]
    fn kubelet_port_annotation_already_correct_no_update() {
        let node = node_with_annotations(json!({"init-pro.io/kubelet-port": "10250"}));
        assert_eq!(reconciled_kubelet_port_annotation(&node, 10250), None);
    }

    #[test]
    fn kubelet_port_annotation_stale_or_missing_produces_update() {
        // Stale port (operator changed --kubelet-port, agent restarted).
        let node = node_with_annotations(json!({"init-pro.io/kubelet-port": "10250"}));
        assert_eq!(
            reconciled_kubelet_port_annotation(&node, 10255),
            Some(json!({"init-pro.io/kubelet-port": "10255"}))
        );
        // Annotation missing entirely (hand-written Node fixture).
        let node = json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1"},
        });
        assert_eq!(
            reconciled_kubelet_port_annotation(&node, 10250),
            Some(json!({"init-pro.io/kubelet-port": "10250"}))
        );
        // Non-string value counts as stale, not as a match.
        let node = node_with_annotations(json!({"init-pro.io/kubelet-port": 10250}));
        assert_eq!(
            reconciled_kubelet_port_annotation(&node, 10250),
            Some(json!({"init-pro.io/kubelet-port": "10250"}))
        );
    }

    #[test]
    fn kubelet_port_annotation_preserves_other_annotations() {
        let node = node_with_annotations(json!({
            "init-pro.io/kubelet-port": "10250",
            "flannel.alpha/coreos.com/public-ip": "10.0.0.7",
            "another/example": "keep-me",
        }));
        assert_eq!(
            reconciled_kubelet_port_annotation(&node, 10255),
            Some(json!({
                "init-pro.io/kubelet-port": "10255",
                "flannel.alpha/coreos.com/public-ip": "10.0.0.7",
                "another/example": "keep-me",
            }))
        );
    }
}
