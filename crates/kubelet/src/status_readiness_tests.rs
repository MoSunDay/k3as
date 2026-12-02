//! Readiness-gating cases for [`crate::status::build_pod_status`]
//! (T4.2 S1 + the G61 readiness fix), split out of status.rs to keep that
//! file inside the 800-line iterating budget (the server_tests.rs
//! precedent: own fixture, instant and deterministic, no sockets).
//!
//! Per-container `ready` = CRI RUNNING && the SPEC-declared probe rule:
//! a declared readinessProbe/startupProbe needs an actual Success tracker
//! in [`PodProbeState`] — no tracker (the runner never got to probe), an
//! allocated state without the tracker, or a pending/Unknown tracker all
//! read NotReady — while probe-less and liveness-only containers keep the
//! plain RUNNING semantics. Phase is never probe-gated.

use serde_json::json;

use crate::cri_backend::{ContainerView, SandboxView};
use crate::objects::{pod_view, PodView};
use crate::probes::{HttpGetSpec, PodProbeState, ProbeHandler, ProbeKind, ProbeSpec, ProbeStatus};
use crate::status::build_pod_status;
use crate::sync::Snapshot;
use runtime::cri_json::container_labels;
use std::collections::BTreeMap;

/// Same snapshot fixture as status.rs `tests::snap`: one READY sandbox
/// (no IP) and one c0 container in `state` (highest attempt 0).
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

/// Probe-less pod (the status.rs `tests::pod` fixture).
fn pod() -> PodView {
    pod_with_probes(false, false, false)
}

fn no_probes() -> PodProbeState {
    PodProbeState::new()
}

/// Probe spec as the runner sees it after `pod_view` defaulting:
/// initialDelay 0 (probed in the very first pass), period 1.
fn probe_spec() -> ProbeSpec {
    ProbeSpec {
        handler: ProbeHandler::HttpGet(HttpGetSpec {
            path: "/z".into(),
            port: 80,
        }),
        initial_delay_seconds: 0,
        period_seconds: 1,
        timeout_seconds: 1,
        failure_threshold: 1,
        success_threshold: 1,
    }
}

/// Same fixture as [`pod`] with the given probes DECLARED on c0
/// (`httpGet /z:80`, initialDelay 0 — the normal S1 shape).
fn pod_with_probes(startup: bool, readiness: bool, liveness: bool) -> PodView {
    let probe = json!({"httpGet": {"path": "/z", "port": 80}, "initialDelaySeconds": 0});
    let mut c = json!({"name": "c0", "image": "img:1"});
    if startup {
        c["startupProbe"] = probe.clone();
    }
    if readiness {
        c["readinessProbe"] = probe.clone();
    }
    if liveness {
        c["livenessProbe"] = probe.clone();
    }
    pod_view(&json!({
        "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
        "spec": {"containers": [c]},
    }))
    .unwrap()
}

/// (container ready, Ready condition True, Ready reason) for a RUNNING
/// c0 under the given probe state.
fn ready_verdict(pod: &PodView, probes: &PodProbeState) -> (bool, bool, String) {
    let s = build_pod_status(pod, &snap("CONTAINER_RUNNING"), "T", probes, "127.0.0.1");
    let cond = &s["conditions"][1];
    (
        s["containerStatuses"][0]["ready"].as_bool().unwrap(),
        cond["status"] == "True",
        cond["reason"].as_str().unwrap().to_string(),
    )
}

#[test]
fn readiness_probe_gates_ready_condition_only() {
    let pod = pod_with_probes(false, true, false);
    let pspec = probe_spec();
    let mut probes = no_probes();
    probes
        .entry(&pod.key, "c0")
        .tracker(ProbeKind::Readiness)
        .observe(false, 1, &pspec);
    assert_eq!(
        probes
            .entry(&pod.key, "c0")
            .readiness
            .as_ref()
            .map(|t| t.status),
        Some(ProbeStatus::Failure)
    );
    let s = build_pod_status(&pod, &snap("CONTAINER_RUNNING"), "T", &probes, "127.0.0.1");
    assert_eq!(s["phase"], "Running", "phase is NOT probe-gated");
    assert_eq!(s["conditions"][1]["status"], "False");
    assert_eq!(s["conditions"][1]["reason"], "ContainersNotReady");
    assert_eq!(s["containerStatuses"][0]["ready"], false);
    // A later success flips the condition without touching the phase.
    probes
        .entry(&pod.key, "c0")
        .tracker(ProbeKind::Readiness)
        .observe(true, 2, &pspec);
    let s = build_pod_status(&pod, &snap("CONTAINER_RUNNING"), "T", &probes, "127.0.0.1");
    assert_eq!(s["phase"], "Running");
    assert_eq!(s["conditions"][1]["status"], "True");
    assert_eq!(s["conditions"][1]["reason"], "ContainersReady");
    assert_eq!(s["containerStatuses"][0]["ready"], true);
}

/// G61 readiness fix: a DECLARED probe with no result is NotReady even
/// though the container is RUNNING — the runner never allocated a
/// tracker (no sandbox IP / no RUNNING match), which used to read as
/// "no probes" and pass vacuously.
#[test]
fn declared_probe_without_tracker_is_not_ready() {
    let (ready, cond, reason) = ready_verdict(&pod_with_probes(false, true, false), &no_probes());
    assert!(
        !ready && !cond,
        "declared readinessProbe, no tracker -> NotReady"
    );
    assert_eq!(reason, "ContainersNotReady");
    // Startup-only declaration gates the same way.
    let (ready, cond, _) = ready_verdict(&pod_with_probes(true, false, false), &no_probes());
    assert!(
        !ready && !cond,
        "declared startupProbe, no tracker -> NotReady"
    );
    // An allocated container state without a readiness tracker is still
    // no result (not merely an allocated state).
    let pod = pod_with_probes(false, true, false);
    let mut probes = no_probes();
    probes.entry(&pod.key, "c0");
    let (ready, cond, _) = ready_verdict(&pod, &probes);
    assert!(
        !ready && !cond,
        "allocated state without a readiness tracker"
    );
}

/// Pending (Unknown) is not Success: below failureThreshold the probe
/// has a result but not a verdict, so the container stays NotReady.
#[test]
fn pending_declared_probe_is_not_ready() {
    let pod = pod_with_probes(false, true, false);
    let mut pspec = probe_spec();
    pspec.failure_threshold = 3;
    let mut probes = no_probes();
    probes
        .entry(&pod.key, "c0")
        .tracker(ProbeKind::Readiness)
        .observe(false, 1, &pspec);
    assert_eq!(
        probes
            .entry(&pod.key, "c0")
            .readiness
            .as_ref()
            .map(|t| t.status),
        Some(ProbeStatus::Unknown)
    );
    let (ready, cond, _) = ready_verdict(&pod, &probes);
    assert!(!ready && !cond, "Unknown is not a pass");
}

/// The actual Success tracker is what flips a declared probe Ready; a
/// declared startup probe needs its own Success first.
#[test]
fn success_tracker_flips_declared_probe_ready() {
    let pod = pod_with_probes(true, true, false);
    let pspec = probe_spec();
    let mut probes = no_probes();
    probes
        .entry(&pod.key, "c0")
        .tracker(ProbeKind::Readiness)
        .observe(true, 1, &pspec);
    let (ready, cond, reason) = ready_verdict(&pod, &probes);
    assert!(
        !ready && !cond,
        "readiness Success but startup still pending"
    );
    assert_eq!(reason, "ContainersNotReady");
    probes
        .entry(&pod.key, "c0")
        .tracker(ProbeKind::Startup)
        .observe(true, 2, &pspec);
    let (ready, cond, reason) = ready_verdict(&pod, &probes);
    assert!(ready && cond, "startup + readiness Success -> Ready");
    assert_eq!(reason, "ContainersReady");
}

/// Probe-less and liveness-only containers keep the plain RUNNING
/// semantics (no declaration -> nothing gates), liveness failures
/// included — they drive restarts, never readiness.
#[test]
fn probeless_and_liveness_only_keep_running_semantics() {
    let (ready, cond, _) = ready_verdict(&pod(), &no_probes());
    assert!(ready && cond, "probe-less RUNNING container is Ready");
    let live = pod_with_probes(false, false, true);
    let (ready, cond, _) = ready_verdict(&live, &no_probes());
    assert!(ready && cond, "liveness-only without a tracker is Ready");
    let pspec = probe_spec();
    let mut probes = no_probes();
    let t = probes.entry(&live.key, "c0").tracker(ProbeKind::Liveness);
    t.observe(false, 1, &pspec);
    let (ready, cond, _) = ready_verdict(&live, &probes);
    assert!(ready && cond, "a liveness Failure never gates readiness");
    assert!(
        probes.liveness_failed(&live.key, "c0"),
        "but it still restarts"
    );
}
