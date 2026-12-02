//! Pod status construction for the `/status` write path (TODO **T4.2**).
//!
//! Phase ladder (upstream kubelet semantics, T4.2 Scope B support for
//! T7.3 / Argo workflows): `Running` when the sandbox is READY and every
//! spec container is RUNNING (not probe-gated); when EVERY spec
//! container's latest observation is EXITED, `restartPolicy: Never`
//! reaches terminal `Succeeded`/`Failed` (by exit code) and `OnFailure`
//! reaches `Succeeded` only when all exits were 0 (non-zero keeps
//! restarting); `Always` never leaves `Pending` on exit (restart
//! semantics keep it non-terminal). Timestamps are wall-clock strings
//! passed in, and [`status_semantically_eq`] ignores them so the sync
//! loop doesn't spam identical PUTs every cycle.

use serde_json::{json, Value};

use crate::objects::PodView;
use crate::probes::{ready_sandbox, PodProbeState, ProbeDecl};
use crate::sync::Snapshot;

/// Build the `.status` subtree for one pod from the observed CRI state.
/// Sprint 20 S1: per-container `ready` is probe-aware (RUNNING plus
/// readiness/startup Success when DECLARED in the spec — a declared probe
/// with no Success tracker reads NotReady, G61 fix; probe-less and
/// liveness-only containers are not gated); the Ready condition is
/// sandbox-ready && all containers ready. Phase stays RUNNING-state-only
/// (not probe-gated — matches upstream).
pub fn build_pod_status(
    pod: &PodView,
    snap: &Snapshot,
    now: &str,
    probes: &PodProbeState,
    host_ip: &str,
) -> Value {
    // G62: sandbox selection is by pod UID, never namespace/name alone.
    let ready_sandbox = ready_sandbox(&snap.sandboxes, &pod.uid);
    let sandbox_ready = ready_sandbox.is_some();
    let mut statuses: Vec<Value> = Vec::new();
    let mut all_running = !pod.containers.is_empty();
    let mut all_ready = all_running && sandbox_ready;
    // Terminal tracking (T4.2 Scope B): every spec container's latest
    // observation EXITED, and whether any exited non-zero.
    let mut all_terminated = !pod.containers.is_empty();
    let mut any_failed = false;
    for spec in &pod.containers {
        // Highest-attempt observation wins (latest incarnation of the name).
        let observed = snap
            .containers
            .iter()
            .filter(|c| pod_owns(pod, c) && c.name == spec.name)
            .max_by_key(|c| c.attempt);
        let Some(c) = observed else {
            all_running = false;
            all_ready = false;
            all_terminated = false;
            statuses.push(json!({
                "name": spec.name,
                "ready": false,
                "restartCount": 0,
                "image": spec.image,
                "state": {"waiting": {"reason": "ContainerCreating"}},
            }));
            continue;
        };
        let running = c.state == "CONTAINER_RUNNING";
        let exited = c.state == "CONTAINER_EXITED";
        // Readiness is SPEC-declared (G61 fix) and TRI-STATE (G62): a
        // declared readiness/startup probe needs an actual Success tracker
        // — the runner allocates trackers only for READY sandboxes with an
        // IP and a RUNNING match, so a declared probe with no result must
        // read NotReady — and a declared-but-malformed/unsupported probe
        // can never produce one, so it also reads NotReady. Probe-less and
        // liveness-only containers keep the plain RUNNING semantics.
        let decl = ProbeDecl::from_probes(
            spec.startup_probe.as_ref(),
            spec.readiness_probe.as_ref(),
            spec.liveness_probe.as_ref(),
        );
        let ready = running && probes.is_ready(&pod.key, &spec.name, decl);
        all_running = all_running && running;
        all_ready = all_ready && ready;
        all_terminated = all_terminated && exited;
        any_failed = any_failed || (exited && c.exit_code != 0);
        let state = if running {
            json!({"running": {"startedAt": now}})
        } else if exited {
            let code = c.exit_code;
            json!({"terminated": {"exitCode": code, "reason": if code == 0 { "Completed" } else { "Error" }, "finishedAt": now}})
        } else {
            json!({"terminated": {"exitCode": 137, "reason": "Error", "finishedAt": now}})
        };
        statuses.push(json!({
            "name": spec.name,
            "ready": ready,
            "restartCount": c.attempt,
            "image": spec.image,
            "containerID": format!("cri://{}", c.id),
            "state": state,
        }));
    }
    let phase = if sandbox_ready && all_running {
        "Running"
    } else if all_terminated {
        match pod.restart_policy.as_str() {
            // Never: the exit is the pod's verdict (Argo Workflow pods).
            "Never" if any_failed => "Failed",
            "Never" => "Succeeded",
            // OnFailure: exited-0 has nothing left to restart; non-zero
            // exits keep restarting, so the pod stays Pending.
            "OnFailure" if !any_failed => "Succeeded",
            // Always (the PodView default) restarts forever: never terminal.
            _ => "Pending",
        }
    } else {
        "Pending"
    };
    let pod_ip = ready_sandbox.and_then(|sb| sb.ip.clone());
    // T4.9: spec-derived, stable for the pod's lifetime (upstream parity:
    // `kubectl get pod -o yaml` shows status.qosClass).
    let qos = crate::resources::qos_class(&pod.containers).as_str();
    let mut status = json!({
        "phase": phase,
        "qosClass": qos,
        "conditions": [
            {
                "type": "PodScheduled",
                "status": "True",
                "reason": "Scheduler",
                "message": "assigned to this node",
                "lastTransitionTime": now,
            },
            {
                "type": "Ready",
                "status": if all_ready { "True" } else { "False" },
                "reason": if all_ready { "ContainersReady" } else { "ContainersNotReady" },
                "message": if all_ready { "all containers ready" } else { "not all containers ready" },
                "lastTransitionTime": now,
            },
        ],
        "containerStatuses": statuses,
    });
    if let Some(ip) = &pod_ip {
        // hostIP: the kubelet's node IP (--node-ip) — same source as
        // objects::node_object; builtin pods share it (podIP == hostIP, Q52).
        status["podIP"] = json!(ip);
        status["podIPs"] = json!([{ "ip": ip }]);
        status["hostIP"] = json!(host_ip);
    }
    status
}

/// True when the container's labels mark it as belonging to `pod`.
fn pod_owns(pod: &PodView, c: &crate::cri_backend::ContainerView) -> bool {
    use runtime::cri_json::{LABEL_POD_NAME, LABEL_POD_NAMESPACE, LABEL_POD_UID};
    let uid = c.labels.get(LABEL_POD_UID).map(String::as_str);
    if let Some(u) = uid {
        return u == pod.uid;
    }
    let ns = c.labels.get(LABEL_POD_NAMESPACE).map(String::as_str);
    let name = c.labels.get(LABEL_POD_NAME).map(String::as_str);
    ns == Some(pod.namespace.as_str()) && name == Some(pod.name.as_str())
}

/// Semantic equality for status writes: every semantic field the status
/// writer emits — phase, qosClass, condition outcomes (type/status/
/// reason/message), per-container outcomes (name, ready, restartCount,
/// image, containerID, state shape incl. exitCode/reason), podIP, podIPs
/// and hostIP — IGNORING timestamps (`startedAt`, `finishedAt`,
/// `lastTransitionTime`) so unchanged pods skip the PUT. G62: a change in
/// ANY of those fields (per-container `ready`, `hostIP`, `podIPs` in
/// particular) must re-write, never be skipped.
pub fn status_semantically_eq(a: &Value, b: &Value) -> bool {
    semantic_key(a) == semantic_key(b)
}

/// (phase, qosClass, sorted conditions, sorted container outcomes,
/// podIP, podIPs, hostIP) — the semantic status core.
type SemanticKey = (
    String,
    String,
    Vec<(String, String, String, String)>,
    Vec<(String, bool, u64, String, String, String)>,
    String,
    Vec<String>,
    String,
);

/// Timestamp keys stripped before comparison (wall clock, not semantics).
const TIME_KEYS: [&str; 4] = [
    "startedAt",
    "finishedAt",
    "lastTransitionTime",
    "lastHeartbeatTime",
];

/// The container state without timestamps: branch plus its non-time
/// fields (exitCode/reason/message ...), canonicalized as `branch:{...}`
/// so a state-shape change is always visible to the dedupe.
fn state_detail(c: &Value) -> String {
    let Some(state) = c.pointer("/state").and_then(Value::as_object) else {
        return String::new();
    };
    let mut parts: Vec<String> = state
        .iter()
        .map(|(branch, body)| format!("{branch}:{}", strip_times(body)))
        .collect();
    parts.sort();
    parts.join(",")
}

/// Value with timestamp keys removed recursively, so `startedAt` /
/// `finishedAt` / `lastTransitionTime` noise never defeats the dedupe.
fn strip_times(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| !TIME_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), strip_times(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn semantic_key(v: &Value) -> SemanticKey {
    let text = |p: &str| {
        v.pointer(p)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let mut conditions: Vec<(String, String, String, String)> = v
        .pointer("/conditions")
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .map(|c| {
                    let g = |p: &str| {
                        c.pointer(p)
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    (g("/type"), g("/status"), g("/reason"), g("/message"))
                })
                .collect()
        })
        .unwrap_or_default();
    conditions.sort();
    let mut containers: Vec<(String, bool, u64, String, String, String)> = v
        .pointer("/containerStatuses")
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .map(|c| {
                    let g = |p: &str| {
                        c.pointer(p)
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    (
                        g("/name"),
                        c.pointer("/ready")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        c.pointer("/restartCount")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        g("/image"),
                        g("/containerID"),
                        state_detail(c),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    containers.sort();
    let pod_ips: Vec<String> = v
        .pointer("/podIPs")
        .and_then(Value::as_array)
        .map(|ips| {
            ips.iter()
                .filter_map(|e| e.get("ip").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    (
        text("/phase"),
        text("/qosClass"),
        conditions,
        containers,
        text("/podIP"),
        pod_ips,
        text("/hostIP"),
    )
}

/// Clone `pod` with `.status` replaced — the body the `/status` route PUTs
/// (the route only reads `.status`; stored metadata/spec survive).
pub fn merge_pod_for_status(pod: &Value, status: &Value) -> Value {
    let mut merged = pod.clone();
    if let Some(obj) = merged.as_object_mut() {
        obj.insert("status".to_string(), status.clone());
    }
    merged
}

#[cfg(test)]
#[path = "status_readiness_tests.rs"] // readiness-gating cases (file size limit)
mod readiness_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cri_backend::{ContainerView, SandboxView};
    use crate::objects::pod_view;
    use runtime::cri_json::container_labels;
    use std::collections::BTreeMap;

    fn pod() -> PodView {
        pod_view(&json!({
            "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
            "spec": {"containers": [{"name": "c0", "image": "img:1"}]},
        }))
        .unwrap()
    }

    fn snap(state: &str) -> Snapshot {
        Snapshot {
            images: vec![],
            sandboxes: vec![SandboxView {
                id: "sb1".into(),
                state: "SANDBOX_READY".into(),
                labels: BTreeMap::new(),
                name: "web".into(),
                namespace: "default".into(),
                uid: "u1".into(),
                ip: None,
            }],
            containers: vec![ContainerView {
                id: "cid1".into(),
                sandbox_id: "sb1".into(),
                state: state.into(),
                name: "c0".into(),
                attempt: 0,
                labels: container_labels("web", "default", "u1", "c0"),
                exit_code: 0,
            }],
        }
    }

    fn no_probes() -> PodProbeState {
        PodProbeState::new()
    }

    /// Same fixture as [`pod`] with an explicit `spec.restartPolicy`
    /// (`pod()` omits it, so it defaults to "Always").
    fn pod_with_restart(policy: &str) -> PodView {
        pod_view(&json!({
            "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
            "spec": {
                "restartPolicy": policy,
                "containers": [{"name": "c0", "image": "img:1"}],
            },
        }))
        .unwrap()
    }

    /// Latest observation EXITED with the given exit code.
    fn snap_exit(code: i32) -> Snapshot {
        let mut s = snap("CONTAINER_EXITED");
        s.containers[0].exit_code = code;
        s
    }

    #[test]
    fn running_pod_status_shape() {
        let s = build_pod_status(
            &pod(),
            &snap("CONTAINER_RUNNING"),
            "2026-08-16T00:00:00Z",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Running");
        assert_eq!(s["conditions"][0]["type"], "PodScheduled");
        assert_eq!(s["conditions"][1]["type"], "Ready");
        assert_eq!(s["conditions"][1]["status"], "True");
        assert_eq!(s["containerStatuses"][0]["ready"], true);
        assert_eq!(s["containerStatuses"][0]["containerID"], "cri://cid1");
        assert_eq!(s["containerStatuses"][0]["restartCount"], 0);
        assert_eq!(
            s["containerStatuses"][0]["state"]["running"]["startedAt"],
            "2026-08-16T00:00:00Z"
        );
    }

    #[test]
    fn exited_container_is_pending_and_terminated() {
        let s = build_pod_status(
            &pod(),
            &snap("CONTAINER_EXITED"),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Pending");
        assert_eq!(s["conditions"][1]["status"], "False");
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["exitCode"],
            0
        );
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["reason"],
            "Completed"
        );
        // Non-exit unknown states map to error termination.
        let s = build_pod_status(
            &pod(),
            &snap("CONTAINER_UNKNOWN"),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["exitCode"],
            137
        );
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["reason"],
            "Error"
        );
    }

    // T4.2 Scope B: terminal phases for Never/OnFailure pods (T7.3 /
    // Argo Workflow containers exit rather than run forever).
    #[test]
    fn never_policy_exited_zero_is_succeeded() {
        let s = build_pod_status(
            &pod_with_restart("Never"),
            &snap_exit(0),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Succeeded");
        assert_eq!(s["conditions"][1]["status"], "False");
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["reason"],
            "Completed"
        );
    }

    #[test]
    fn never_policy_exited_nonzero_is_failed() {
        let s = build_pod_status(
            &pod_with_restart("Never"),
            &snap_exit(1),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Failed");
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["exitCode"],
            1
        );
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["reason"],
            "Error"
        );
    }

    #[test]
    fn onfailure_policy_exited_zero_is_succeeded() {
        let s = build_pod_status(
            &pod_with_restart("OnFailure"),
            &snap_exit(0),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Succeeded", "nothing left to restart");
    }

    #[test]
    fn onfailure_policy_exited_nonzero_stays_pending() {
        let s = build_pod_status(
            &pod_with_restart("OnFailure"),
            &snap_exit(1),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Pending", "non-zero keeps restarting");
    }

    #[test]
    fn always_policy_exited_zero_stays_pending() {
        // Restart semantics keep the pod out of a terminal phase (this is
        // also what the restartPolicy-absent default "Always" does).
        let s = build_pod_status(
            &pod_with_restart("Always"),
            &snap_exit(0),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Pending");
    }

    #[test]
    fn running_phase_wins_over_terminal_ladder() {
        // A RUNNING container under any policy is phase Running — the
        // ladder only engages once every container is EXITED.
        let s = build_pod_status(
            &pod_with_restart("Never"),
            &snap("CONTAINER_RUNNING"),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Running");
    }

    #[test]
    fn missing_container_reports_waiting() {
        let mut s0 = snap("CONTAINER_RUNNING");
        s0.containers.clear();
        let s = build_pod_status(&pod(), &s0, "T", &no_probes(), "127.0.0.1");
        assert_eq!(s["phase"], "Pending");
        assert_eq!(
            s["containerStatuses"][0]["state"]["waiting"]["reason"],
            "ContainerCreating"
        );
    }

    #[test]
    fn semantic_eq_ignores_timestamps_only() {
        let a = build_pod_status(
            &pod(),
            &snap("CONTAINER_RUNNING"),
            "T1",
            &no_probes(),
            "127.0.0.1",
        );
        let b = build_pod_status(
            &pod(),
            &snap("CONTAINER_RUNNING"),
            "T2",
            &no_probes(),
            "127.0.0.1",
        );
        assert!(status_semantically_eq(&a, &b), "timestamps must not matter");
        let c = build_pod_status(
            &pod(),
            &snap("CONTAINER_EXITED"),
            "T1",
            &no_probes(),
            "127.0.0.1",
        );
        assert!(!status_semantically_eq(&a, &c), "state change must matter");
        let mut d = a.clone();
        d["containerStatuses"][0]["restartCount"] = json!(1);
        assert!(!status_semantically_eq(&a, &d), "restartCount must matter");
        let mut e = a.clone();
        e["phase"] = json!("Pending");
        assert!(!status_semantically_eq(&a, &e), "phase must matter");
    }

    #[test]
    fn ready_sandbox_ip_surfaces_as_pod_ip() {
        let mut snap = snap("CONTAINER_RUNNING");
        snap.sandboxes[0].ip = Some("10.42.0.10".into());
        let s = build_pod_status(&pod(), &snap, "T", &no_probes(), "127.0.0.1");
        assert_eq!(s["phase"], "Running");
        assert_eq!(s["podIP"], "10.42.0.10");
        assert_eq!(s["podIPs"][0]["ip"], "10.42.0.10");
        assert_eq!(s["hostIP"], "127.0.0.1");
    }

    #[test]
    fn ready_sandbox_without_ip_omits_pod_ip() {
        let s = build_pod_status(
            &pod(),
            &snap("CONTAINER_RUNNING"),
            "T",
            &no_probes(),
            "127.0.0.1",
        );
        assert_eq!(s["phase"], "Running");
        assert!(s.get("podIP").is_none(), "no ip -> no podIP key: {s}");
        assert!(s.get("podIPs").is_none());
        assert!(s.get("hostIP").is_none());
    }

    #[test]
    fn semantic_eq_detects_pod_ip_change() {
        let snap = snap("CONTAINER_RUNNING");
        let without = build_pod_status(&pod(), &snap, "T", &no_probes(), "127.0.0.1");
        let mut with_ip = snap.clone();
        with_ip.sandboxes[0].ip = Some("10.42.0.10".into());
        let with = build_pod_status(&pod(), &with_ip, "T", &no_probes(), "127.0.0.1");
        assert!(
            !status_semantically_eq(&without, &with),
            "late-arriving podIP must trigger a status re-write"
        );
        let same = build_pod_status(&pod(), &with_ip, "T2", &no_probes(), "127.0.0.1");
        assert!(status_semantically_eq(&with, &same));
    }

    #[test]
    fn merge_replaces_status_only() {
        let pod = json!({"metadata": {"name": "web"}, "spec": {"x": 1}});
        let merged = merge_pod_for_status(&pod, &json!({"phase": "Running"}));
        assert_eq!(merged["spec"]["x"], 1);
        assert_eq!(merged["status"]["phase"], "Running");
        assert!(pod.get("status").is_none(), "input untouched");
    }

    #[test]
    fn exited_container_reports_real_exit_code() {
        let mut s0 = snap("CONTAINER_EXITED");
        s0.containers[0].exit_code = 7;
        let s = build_pod_status(&pod(), &s0, "T", &no_probes(), "127.0.0.1");
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["exitCode"],
            7
        );
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["reason"],
            "Error"
        );
        s0.containers[0].exit_code = 0;
        let s = build_pod_status(&pod(), &s0, "T", &no_probes(), "127.0.0.1");
        assert_eq!(
            s["containerStatuses"][0]["state"]["terminated"]["reason"],
            "Completed"
        );
    }

    #[test]
    fn host_ip_param_surfaces_as_host_ip() {
        let mut snap = snap("CONTAINER_RUNNING");
        snap.sandboxes[0].ip = Some("10.42.0.5".into());
        let s = build_pod_status(&pod(), &snap, "T", &no_probes(), "10.9.8.7");
        assert_eq!(s["podIP"], "10.42.0.5");
        assert_eq!(s["hostIP"], "10.9.8.7");
    }
}
