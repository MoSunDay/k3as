//! Incarnation fence of the pure planner (T4.2 Sprint 20 S1, review P2):
//! a liveness Failure drives a restart only while it describes a container
//! incarnation STILL observed for the pod's CURRENT uid. The runner's probe
//! pass retires the pair once the probed container is replaced, but a
//! replacement that is not RUNNING yet (or a pod the pass skips) leaves the
//! previous incarnation's Failure behind -- and an OnFailure pod whose
//! replacement exited 0 must stay completed (the `sync_plan` exited-0
//! invariant), never recreated by a Failure that was never its own.
//! Genuine failures restart exactly as before.

use crate::support;

use std::path::Path;

use kubelet::probes::ProbeKind;
use kubelet::{
    plan, Action, ContainerView, HttpGetSpec, PodProbeState, PodView, ProbeHandler, ProbeSpec,
    Snapshot,
};
use support::*;

const LOG_ROOT: &str = "/tmp/init-pro-kubelet-test/pods";

/// One container `c0` declaring a liveness probe, under `policy`.
fn liveness_pod(policy: &str) -> PodView {
    view_full(
        "default",
        "web",
        "u1",
        policy,
        serde_json::json!([{
            "name": "c0", "image": "img:1", "command": ["/bin/c0"],
            "livenessProbe": {"httpGet": {"path": "/healthz", "port": 80}},
        }]),
    )
}

fn ready_snapshot(container: ContainerView) -> Snapshot {
    Snapshot {
        images: vec![SANDBOX_IMAGE.into(), "img:1".into()],
        sandboxes: vec![sandbox("default", "web", "u1", "sb1", "SANDBOX_READY")],
        containers: vec![container],
    }
}

/// The probe-pass bookkeeping behind a liveness Failure of `id`/`attempt`
/// (uid noted, incarnation noted, tracker folded past the threshold).
fn failed_liveness(probes: &mut PodProbeState, pod: &PodView, uid: &str, id: &str, attempt: u32) {
    probes.note_pod_uid(&pod.key, uid);
    probes.note_incarnation(&pod.key, "c0", id, attempt);
    let spec = ProbeSpec {
        handler: ProbeHandler::HttpGet(HttpGetSpec {
            path: "/healthz".into(),
            port: 80,
        }),
        initial_delay_seconds: 0,
        period_seconds: 1,
        timeout_seconds: 1,
        failure_threshold: 1,
        success_threshold: 1,
    };
    let t = probes.entry(&pod.key, "c0").tracker(ProbeKind::Liveness);
    t.arm(0, &spec);
    t.observe(false, 1, &spec);
    assert!(
        probes.liveness_failed(&pod.key, "c0"),
        "fixture: Failure folded"
    );
}

fn plan_with(pod: &PodView, snap: &Snapshot, probes: &PodProbeState) -> Vec<Action> {
    plan(
        &desired_of(std::slice::from_ref(pod)),
        snap,
        SANDBOX_IMAGE,
        Path::new(LOG_ROOT),
        TEST_DATE,
        probes,
        &kubelet::EnvTable::new(),
    )
}

/// One Remove of `old` followed by a Create at `attempt`.
fn assert_restart(actions: &[Action], old: &str, attempt: u32) {
    assert!(
        matches!(actions.first(), Some(Action::RemoveContainer { id, .. }) if id == old),
        "the old container goes first: {actions:?}"
    );
    assert_eq!(
        actions.len(),
        2,
        "Remove + Create in one cycle: {actions:?}"
    );
    assert_eq!(ccfg_of(actions).metadata.attempt, attempt);
}

#[test]
fn on_failure_keeps_an_exited_0_replacement_despite_the_previous_incarnations_failure() {
    let pod = liveness_pod("OnFailure");
    let mut probes = PodProbeState::new();
    // c1 failed its liveness probe and was restarted; its Failure is sticky.
    failed_liveness(&mut probes, &pod, "u1", "c1", 0);
    // The replacement c2 (attempt 1) already exited 0 -- a completed
    // one-shot. The pass cannot note it (not RUNNING), so the pair still
    // describes c1.
    let snap = ready_snapshot(container(&pod, "c0", "c2", "sb1", "CONTAINER_EXITED", 1));
    let actions = plan_with(&pod, &snap, &probes);
    assert!(
        actions.is_empty(),
        "OnFailure keeps an exited-0 replacement; a dead incarnation's Failure must not recreate it: {actions:?}"
    );
    // Control: the very same observation WITH the tracker describing c2
    // (as if c2 had been probed while running, then exited 0) keeps the
    // pre-existing semantics -- a Failure of the observed incarnation
    // still restarts a completed container.
    let mut own = PodProbeState::new();
    failed_liveness(&mut own, &pod, "u1", "c2", 1);
    assert_restart(&plan_with(&pod, &snap, &own), "c2", 2);
}

#[test]
fn a_stale_failure_never_restarts_a_running_replacement_the_pass_could_not_note() {
    for policy in ["Always", "OnFailure"] {
        let pod = liveness_pod(policy);
        let mut probes = PodProbeState::new();
        failed_liveness(&mut probes, &pod, "u1", "c1", 0);
        // c2 is RUNNING but the pass skipped it (sandbox without an IP, or
        // a cycle before it was noted): the pair still describes c1.
        let snap = ready_snapshot(container(&pod, "c0", "c2", "sb1", "CONTAINER_RUNNING", 1));
        let actions = plan_with(&pod, &snap, &probes);
        assert!(
            actions.is_empty(),
            "{policy}: a healthy replacement must not be restarted in a loop by its predecessor's Failure: {actions:?}"
        );
    }
}

#[test]
fn a_live_failure_still_restarts_the_running_incarnation() {
    for policy in ["Always", "OnFailure"] {
        let pod = liveness_pod(policy);
        let mut probes = PodProbeState::new();
        failed_liveness(&mut probes, &pod, "u1", "c1", 0);
        let snap = ready_snapshot(container(&pod, "c0", "c1", "sb1", "CONTAINER_RUNNING", 0));
        let actions = plan_with(&pod, &snap, &probes);
        assert_restart(&actions, "c1", 1);
    }
}

#[test]
fn on_failure_still_restarts_a_nonzero_exit_with_a_stale_failure_behind_it() {
    let pod = liveness_pod("OnFailure");
    let mut probes = PodProbeState::new();
    failed_liveness(&mut probes, &pod, "u1", "c1", 0);
    let snap = ready_snapshot(ContainerView {
        exit_code: 7,
        ..container(&pod, "c0", "c2", "sb1", "CONTAINER_EXITED", 1)
    });
    assert_restart(&plan_with(&pod, &snap, &probes), "c2", 2);
}

#[test]
fn a_recreated_pod_uid_never_inherits_the_previous_incarnations_failure() {
    let pod = liveness_pod("Always");
    let mut probes = PodProbeState::new();
    // The Failure was folded for the PREVIOUS object (uid-1) under the
    // same namespace/name; the new object (u1 in `pod`, uid-2 below) is
    // a different instance.
    failed_liveness(&mut probes, &pod, "uid-1", "c1", 0);
    let new = liveness_pod("Always");
    let snap = Snapshot {
        images: vec![SANDBOX_IMAGE.into(), "img:1".into()],
        sandboxes: vec![sandbox("default", "web", "uid-2", "sb2", "SANDBOX_READY")],
        containers: vec![ContainerView {
            labels: runtime::cri_json::container_labels("web", "default", "uid-2", "c0"),
            ..container(&new, "c0", "c2", "sb2", "CONTAINER_RUNNING", 0)
        }],
    };
    let pod_key = new.key.clone();
    let mut desired = desired_of(&[new]);
    let view = desired.get_mut(&pod_key).unwrap();
    view.uid = "uid-2".into();
    let actions = plan(
        &desired,
        &snap,
        SANDBOX_IMAGE,
        Path::new(LOG_ROOT),
        TEST_DATE,
        &probes,
        &kubelet::EnvTable::new(),
    );
    assert!(
        actions.is_empty(),
        "a new uid starts from scratch: {actions:?}"
    );
}
