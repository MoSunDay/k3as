//! Status-dedupe regressions (G62): the semantic status key covers every
//! field the status writer emits, so a change is never skipped — in
//! particular per-container `ready`, `hostIP` and `podIPs`, which the old
//! key ignored.

use serde_json::{json, Value};

use crate::cri_backend::{ContainerView, SandboxView};
use crate::objects::pod_view;
use crate::probes::PodProbeState;
use crate::status::{build_pod_status, status_semantically_eq};
use crate::sync::Snapshot;
use runtime::cri_json::container_labels;
use std::collections::BTreeMap;

/// One RUNNING c0 in a READY sandbox with an IP (the status.rs fixture).
fn running_snapshot() -> Snapshot {
    Snapshot {
        images: vec![],
        sandboxes: vec![SandboxView {
            id: "sb".into(),
            state: "SANDBOX_READY".into(),
            labels: BTreeMap::new(),
            name: "web".into(),
            namespace: "default".into(),
            uid: "u1".into(),
            ip: Some("10.42.0.10".into()),
        }],
        containers: vec![ContainerView {
            id: "cid".into(),
            sandbox_id: "sb".into(),
            state: "CONTAINER_RUNNING".into(),
            name: "c0".into(),
            attempt: 0,
            labels: container_labels("web", "default", "u1", "c0"),
            exit_code: 0,
        }],
    }
}

fn base_status() -> Value {
    let pod = pod_view(&json!({
        "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
        "spec": {"containers": [{"name": "c0", "image": "img:1"}]},
    }))
    .unwrap();
    build_pod_status(
        &pod,
        &running_snapshot(),
        "T1",
        &PodProbeState::new(),
        "10.0.0.1",
    )
}

#[test]
fn dedupe_covers_per_container_ready() {
    let pod = pod_view(&json!({
        "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
        "spec": {"containers": [{
            "name": "c0",
            "image": "img:1",
            "readinessProbe": {"httpGet": {"path": "/z", "port": 80}, "initialDelaySeconds": 0},
        }]},
    }))
    .unwrap();
    let snap = running_snapshot();
    let pspec = crate::probes::ProbeSpec {
        handler: crate::probes::ProbeHandler::HttpGet(crate::probes::HttpGetSpec {
            path: "/z".into(),
            port: 80,
        }),
        initial_delay_seconds: 0,
        period_seconds: 1,
        timeout_seconds: 1,
        failure_threshold: 1,
        success_threshold: 1,
    };
    let mut probes = PodProbeState::new();
    probes.note_pod_uid("default/web", "u1");
    probes
        .entry("default/web", "c0")
        .tracker(crate::probes::ProbeKind::Readiness)
        .observe(true, 1, &pspec);
    let ready = build_pod_status(&pod, &snap, "T1", &probes, "10.0.0.1");
    assert_eq!(ready["containerStatuses"][0]["ready"], true);
    let mut failed = probes.clone();
    failed
        .entry("default/web", "c0")
        .tracker(crate::probes::ProbeKind::Readiness)
        .observe(false, 2, &pspec);
    let not_ready = build_pod_status(&pod, &snap, "T1", &failed, "10.0.0.1");
    assert_eq!(not_ready["containerStatuses"][0]["ready"], false);
    assert!(
        !status_semantically_eq(&ready, &not_ready),
        "a per-container ready flip must re-write"
    );
}

#[test]
fn dedupe_covers_host_ip() {
    let pod = pod_view(&json!({
        "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
        "spec": {"containers": [{"name": "c0", "image": "img:1"}]},
    }))
    .unwrap();
    let snap = running_snapshot();
    let a = build_pod_status(&pod, &snap, "T", &PodProbeState::new(), "10.0.0.1");
    let b = build_pod_status(&pod, &snap, "T", &PodProbeState::new(), "10.0.0.2");
    assert_eq!(a["hostIP"], "10.0.0.1");
    assert_eq!(b["hostIP"], "10.0.0.2");
    assert!(
        !status_semantically_eq(&a, &b),
        "a hostIP change must re-write"
    );
}

#[test]
fn dedupe_covers_pod_ips() {
    let a = base_status();
    let same = base_status();
    assert!(
        status_semantically_eq(&a, &same),
        "timestamps alone never re-write"
    );

    // podIP value change.
    let mut ip = a.clone();
    ip["podIP"] = json!("10.42.0.11");
    assert!(
        !status_semantically_eq(&a, &ip),
        "a podIP change must re-write"
    );

    // podIPs list growth (dual-stack / multiple IPs).
    let mut ips = a.clone();
    ips["podIPs"] = json!([{"ip": "10.42.0.10"}, {"ip": "fd00::10"}]);
    assert!(
        !status_semantically_eq(&a, &ips),
        "a podIPs change must re-write"
    );

    // podIPs value change with the same length.
    let mut ips_value = a.clone();
    ips_value["podIPs"] = json!([{"ip": "10.42.0.99"}]);
    assert!(
        !status_semantically_eq(&a, &ips_value),
        "a podIPs value change must re-write"
    );

    // Removing podIPs is visible too.
    let mut none = a.clone();
    none.as_object_mut().unwrap().remove("podIPs");
    assert!(
        !status_semantically_eq(&a, &none),
        "dropping podIPs must re-write"
    );
}

#[test]
fn dedupe_covers_conditions_and_container_identity() {
    let a = base_status();
    let mut msg = a.clone();
    msg["conditions"][1]["message"] = json!("different");
    assert!(
        !status_semantically_eq(&a, &msg),
        "condition message must re-write"
    );
    let mut cid = a.clone();
    cid["containerStatuses"][0]["containerID"] = json!("cri://other");
    assert!(
        !status_semantically_eq(&a, &cid),
        "containerID must re-write"
    );
    let mut img = a.clone();
    img["containerStatuses"][0]["image"] = json!("img:2");
    assert!(!status_semantically_eq(&a, &img), "image must re-write");
    let mut restarted = a.clone();
    restarted["containerStatuses"][0]["restartCount"] = json!(1);
    assert!(
        !status_semantically_eq(&a, &restarted),
        "restartCount must re-write"
    );
}
