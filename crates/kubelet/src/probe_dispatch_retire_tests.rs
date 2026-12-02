//! Retirement of a replaced container at the pass level (review P2), over
//! real sockets where it matters: the pass retires the dead incarnation
//! (its sticky Failure is gone) while a probe STILL in flight for the dead
//! container is dropped by the expiry fence, and a late result landing
//! after the retirement is rejected by the fold fence -- the live control
//! pod's same result folds normally. The socket budget / fairness cases
//! live in `probe_dispatch_pass_tests.rs`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::json;

use super::tests::inject;
use super::*;
use crate::cri_backend::{ContainerView, SandboxView};
use crate::objects::{pod_view, PodView};
use crate::probes::ProbeSpec;
use crate::runner::probe_pass;
use crate::sync::Snapshot;
use runtime::cri_json::container_labels;

/// A pod `ns/name` (uid `uid`, restart `policy`) whose only container `c0`
/// declares a liveness probe against `port` (1s timeout, 10s period).
fn liveness_pod(name: &str, uid: &str, policy: &str, port: u16) -> PodView {
    pod_view(&json!({
        "metadata": {"name": name, "namespace": "ns", "uid": uid},
        "spec": {
            "restartPolicy": policy,
            "containers": [{
                "name": "c0",
                "image": "img:1",
                "livenessProbe": {
                    "httpGet": {"path": "/z", "port": port},
                    "timeoutSeconds": 1, "periodSeconds": 10,
                    "failureThreshold": 1, "successThreshold": 1,
                },
            }],
        },
    }))
    .unwrap()
}

fn wanted_of(views: &[PodView]) -> BTreeMap<String, PodView> {
    views.iter().map(|v| (v.key.clone(), v.clone())).collect()
}

/// One READY sandbox per `(pod, uid)` on `127.0.0.1` and one `c0`
/// container per `(pod, uid, id, state, exit, attempt)` tuple.
fn snapshot_of(rows: &[(&str, &str, &str, &str, i32, u32)]) -> Snapshot {
    Snapshot {
        images: vec!["img:1".into()],
        sandboxes: rows
            .iter()
            .map(|(name, uid, ..)| SandboxView {
                id: format!("sb-{name}"),
                state: "SANDBOX_READY".into(),
                labels: BTreeMap::new(),
                name: (*name).into(),
                namespace: "ns".into(),
                uid: (*uid).into(),
                ip: Some("127.0.0.1".into()),
            })
            .collect(),
        containers: rows
            .iter()
            .map(|(name, uid, id, state, exit, attempt)| ContainerView {
                id: (*id).into(),
                sandbox_id: format!("sb-{name}"),
                state: (*state).into(),
                name: "c0".into(),
                attempt: *attempt,
                labels: container_labels(name, "ns", uid, "c0"),
                exit_code: *exit,
            })
            .collect(),
    }
}

fn liveness_key(pod: &str, container_id: &str) -> ProbeKey {
    ProbeKey {
        pod_key: format!("ns/{pod}"),
        uid: "u1".into(),
        container: "c0".into(),
        kind: ProbeKind::Liveness,
        container_id: container_id.into(),
    }
}

/// The liveness tracker of `ns/pod` already folded to Failure for `id`.
fn arm_failed_liveness(probes: &mut PodProbeState, pod: &str, id: &str, spec: &ProbeSpec) {
    probes.note_pod_uid(&format!("ns/{pod}"), "u1");
    probes.note_incarnation(&format!("ns/{pod}"), "c0", id, 0);
    let t = probes
        .entry(&format!("ns/{pod}"), "c0")
        .tracker(ProbeKind::Liveness);
    t.arm(0, spec);
    t.observe(false, 1, spec);
    assert!(probes.liveness_failed(&format!("ns/{pod}"), "c0"));
}

/// Review P2: the planner replaced `c0` and the replacement exited 0 (not
/// RUNNING). The pass retires the pair -- the dead incarnation's sticky
/// Failure is gone -- and the probe STILL in flight for the dead container
/// (injected, about to expire) is dropped by the expiry fence without
/// failing the fresh state. With that, the planner keeps the completed
/// OnFailure replacement in place (its exited-0 invariant).
#[tokio::test]
async fn pass_retires_a_replaced_container_and_its_expiry_fences_out() {
    let wanted = wanted_of(&[liveness_pod("p", "u1", "OnFailure", 1)]);
    let spec = wanted["ns/p"].containers[0].liveness_probe.clone().unwrap();
    let snap = snapshot_of(&[("p", "u1", "cid2", "CONTAINER_EXITED", 0, 1)]);
    let mut probes = PodProbeState::new();
    arm_failed_liveness(&mut probes, "p", "cid", &spec);
    let mut d = ProbeDispatcher::default();
    inject(
        &mut d,
        liveness_key("p", "cid"),
        0,
        &spec,
        Duration::from_secs(1) + EXPIRY_SLACK - Duration::from_millis(300),
    );
    assert_eq!(d.in_flight(), 1);

    let started = Instant::now();
    probe_pass(&wanted, &snap, &mut probes, &mut d, 5_000, None).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(2),
        "the pass waited for the stale entry's expiry only: {elapsed:?}"
    );
    assert_eq!(d.in_flight(), 0, "the stale entry expired and was dropped");
    assert!(!probes.liveness_failed("ns/p", "c0"), "the Failure retired");
    assert!(!probes.has_tracker("ns/p", "c0", ProbeKind::Liveness));
    assert!(
        !probes.tracks_incarnation("ns/p", "u1", "c0", "cid", 0),
        "nothing of the replaced incarnation is tracked any more"
    );

    // End to end with the planner: the completed OnFailure replacement stays.
    let actions = crate::sync::plan(
        &wanted,
        &snap,
        "registry.k8s.io/pause:3.10",
        std::path::Path::new("/tmp/init-pro-kubelet-test/pods"),
        "2026-11-06",
        &probes,
        &crate::env_fetch::EnvTable::new(),
    );
    assert!(
        actions.is_empty(),
        "no recreate from a dead incarnation: {actions:?}"
    );
}

/// Review P2 over real sockets: pod `p` is replaced while its liveness
/// probe is in flight; pod `q` keeps RUNNING as the control. The silent
/// acceptor answers nothing, so both probe tasks time out at their own
/// 1s and land as results AFTER the pass that retired `p`. The next pass
/// drains both: `q`'s folds a Failure (its incarnation is live), `p`'s
/// is rejected by the fold fence -- no Failure, no tracker, nothing left
/// in flight.
#[tokio::test]
async fn a_late_result_of_a_replaced_container_never_folds() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let wanted = wanted_of(&[
        liveness_pod("p", "u1", "OnFailure", port),
        liveness_pod("q", "u2", "OnFailure", port),
    ]);
    let running = snapshot_of(&[
        ("p", "u1", "cid-p", "CONTAINER_RUNNING", 0, 0),
        ("q", "u2", "cid-q", "CONTAINER_RUNNING", 0, 0),
    ]);
    let replaced = snapshot_of(&[
        ("p", "u1", "cid-p2", "CONTAINER_EXITED", 0, 1),
        ("q", "u2", "cid-q", "CONTAINER_RUNNING", 0, 0),
    ]);
    let mut probes = PodProbeState::new();
    let mut d = ProbeDispatcher::with_budget(Duration::from_millis(50));

    // Pass 1: both probes dispatched; the budget ends the wait first.
    probe_pass(&wanted, &running, &mut probes, &mut d, 1_000, None).await;
    assert_eq!(d.in_flight(), 2);
    assert!(probes.tracks_incarnation("ns/p", "u1", "c0", "cid-p", 0));
    assert!(probes.tracks_incarnation("ns/q", "u2", "c0", "cid-q", 0));

    // Pass 2: `p`'s replacement is not RUNNING -> retired; the in-flight
    // entry outlives the retirement until its result (or expiry) lands.
    probe_pass(&wanted, &replaced, &mut probes, &mut d, 2_000, None).await;
    assert_eq!(d.in_flight(), 2, "nothing landed yet, nothing expired yet");
    assert!(
        !probes.has_tracker("ns/p", "c0", ProbeKind::Liveness),
        "p retired"
    );
    assert!(!probes.tracks_incarnation("ns/p", "u1", "c0", "cid-p", 0));
    assert!(
        probes.has_tracker("ns/q", "c0", ProbeKind::Liveness),
        "q intact"
    );

    // Both probe tasks hit their own 1s timeout and land in the channel.
    tokio::time::sleep(Duration::from_millis(1_200)).await;

    // Pass 3: the late results drain -- q's folds, p's is fenced out.
    probe_pass(&wanted, &replaced, &mut probes, &mut d, 3_000, None).await;
    assert_eq!(d.in_flight(), 0);
    assert!(!probes.has_tracker("ns/p", "c0", ProbeKind::Liveness));
    assert!(
        !probes.liveness_failed("ns/p", "c0"),
        "p's late result never folded"
    );
    assert_eq!(
        probes
            .entry("ns/q", "c0")
            .tracker(ProbeKind::Liveness)
            .consecutive_failures,
        1,
        "control: the same late result against a live incarnation folds"
    );
}
