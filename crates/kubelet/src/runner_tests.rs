//! Kubelet loop helpers, split out of runner.rs (file size limit):
//! config defaults, watch-event map folding, default node name and the
//! pod-dir cleanup candidate set.

use super::*;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn config_defaults() {
    std::env::remove_var("INIT_PRO_SANDBOX_IMAGE");
    let cfg = KubeletConfig::new("http://127.0.0.1:6443", "n1", "/tmp/dd");
    assert_eq!(cfg.sandbox_image, runtime::DEFAULT_SANDBOX_IMAGE);
    assert_eq!(cfg.sync_period, Duration::from_secs(2));
    assert_eq!(cfg.heartbeat_period, Duration::from_secs(10));
    assert_eq!(cfg.log_root(), PathBuf::from("/tmp/dd/pods"));
}

#[test]
fn apply_event_upserts_tombstones_and_filters() {
    let mut map = BTreeMap::new();
    let pod = serde_json::json!({
        "metadata": {"name": "p", "namespace": "default", "uid": "u"},
        "spec": {"nodeName": "n1"},
    });
    apply_event("ADDED", &pod, "n1", &mut map);
    assert_eq!(map.len(), 1);
    // Rescheduled away -> removed.
    let mut away = pod.clone();
    away["spec"]["nodeName"] = serde_json::json!("other");
    apply_event("MODIFIED", &away, "n1", &mut map);
    assert!(map.is_empty());
    // Hard delete leaves a deleted tombstone for teardown.
    apply_event("ADDED", &pod, "n1", &mut map);
    apply_event("DELETED", &pod, "n1", &mut map);
    assert_eq!(map.len(), 1);
    assert!(map["default/p"].deleted);
    // Soft delete (deletionTimestamp) stays desired with deleted=true.
    let mut soft = pod.clone();
    soft["metadata"]["deletionTimestamp"] = serde_json::json!("2026-08-16T00:00:00Z");
    apply_event("MODIFIED", &soft, "n1", &mut map);
    assert_eq!(map.len(), 1);
    assert!(map["default/p"].deleted);
    // Unknown event types are ignored.
    apply_event("BOOKMARK", &pod, "n1", &mut map);
    assert_eq!(map.len(), 1);
}

#[test]
fn default_node_name_is_never_empty() {
    assert!(!default_node_name().is_empty());
}

#[test]
fn cleanup_candidates_collect_deleted_and_orphaned_pods() {
    use crate::cri_backend::SandboxView;
    let mut wanted = BTreeMap::new();
    let alive = serde_json::json!({
        "metadata": {"name": "a", "namespace": "d", "uid": "u-a"},
        "spec": {"nodeName": "n1"},
    });
    let mut dying = alive.clone();
    dying["metadata"]["name"] = serde_json::json!("gone");
    dying["metadata"]["uid"] = serde_json::json!("u-gone");
    dying["metadata"]["deletionTimestamp"] = serde_json::json!("2026-08-23T00:00:00Z");
    apply_event("ADDED", &alive, "n1", &mut wanted);
    apply_event("ADDED", &dying, "n1", &mut wanted);
    let sb = |name: &str, uid: &str| SandboxView {
        id: format!("sb-{name}"),
        state: "SANDBOX_READY".into(),
        labels: Default::default(),
        name: name.into(),
        namespace: "d".into(),
        uid: uid.into(),
        ip: None,
    };
    let snap = Snapshot {
        sandboxes: vec![sb("a", "u-a"), sb("orphan", "u-o"), sb("", "")],
        ..Default::default()
    };
    let cands = cleanup_candidates(&wanted, &snap);
    assert_eq!(
        cands,
        vec![
            ("d/gone".to_string(), "u-gone".to_string()),
            ("d/orphan".to_string(), "u-o".to_string()),
        ],
        "deleted tombstone + sandbox absent from wanted; alive and garbage skipped"
    );
}

// ---- review P2: probe-state retirement of replaced containers -------------

/// A landed `create` of `name` for `pod_key` (the outcome `execute` reports).
fn create_ok(pod_key: &str, name: &str) -> (sync::Action, Result<(), String>) {
    (
        sync::Action::CreateStartContainer {
            pod_key: pod_key.into(),
            sandbox_id: "sb1".into(),
            ccfg: Box::new(runtime::ContainerConfig {
                metadata: runtime::cri_json::ContainerMetadata {
                    name: name.into(),
                    attempt: 1,
                },
                ..Default::default()
            }),
            pcfg: Default::default(),
        },
        Ok(()),
    )
}

fn create_err(pod_key: &str, name: &str) -> (sync::Action, Result<(), String>) {
    let (action, _) = create_ok(pod_key, name);
    (action, Err("create failed".into()))
}

fn remove(pod_key: &str, id: &str, res: Result<(), String>) -> (sync::Action, Result<(), String>) {
    (
        sync::Action::RemoveContainer {
            pod_key: pod_key.into(),
            id: id.into(),
        },
        res,
    )
}

/// Trackers of `ns/p` describe `c1`/0 under `u1` with a liveness Failure.
fn failed_probes() -> (PodProbeState, crate::probes::ProbeSpec) {
    let spec = crate::probes::ProbeSpec {
        handler: crate::probes::ProbeHandler::HttpGet(crate::probes::HttpGetSpec {
            path: "/".into(),
            port: 80,
        }),
        initial_delay_seconds: 0,
        period_seconds: 1,
        timeout_seconds: 1,
        failure_threshold: 1,
        success_threshold: 1,
    };
    let mut probes = PodProbeState::new();
    probes.note_pod_uid("ns/p", "u1");
    probes.note_incarnation("ns/p", "c0", "c1", 0);
    let t = probes.entry("ns/p", "c0").tracker(ProbeKind::Liveness);
    t.arm(0, &spec);
    t.observe(false, 1, &spec);
    assert!(probes.liveness_failed("ns/p", "c0"));
    (probes, spec)
}

#[test]
fn retire_replaced_clears_the_failure_and_fences_the_old_incarnation() {
    let (mut probes, _spec) = failed_probes();
    let outcomes = vec![remove("ns/p", "c1", Ok(())), create_ok("ns/p", "c0")];
    retire_replaced(&outcomes, &mut probes);
    assert!(
        !probes.liveness_failed("ns/p", "c0"),
        "trackers start clean"
    );
    assert!(!probes.has_tracker("ns/p", "c0", ProbeKind::Liveness));
    assert!(
        !probes.tracks_incarnation("ns/p", "u1", "c0", "c1", 0),
        "a late result probed against the replaced container fails the fold fence"
    );
    // The next RUNNING observation notes the real incarnation and takes over.
    probes.note_incarnation("ns/p", "c0", "c2", 1);
    assert!(probes.tracks_incarnation("ns/p", "u1", "c0", "c2", 1));
}

#[test]
fn retire_replaced_keeps_the_state_when_a_removal_failed() {
    let (mut probes, _spec) = failed_probes();
    let outcomes = vec![
        remove("ns/p", "c1", Err("stop failed".into())),
        create_ok("ns/p", "c0"),
    ];
    retire_replaced(&outcomes, &mut probes);
    assert!(
        probes.liveness_failed("ns/p", "c0"),
        "the old container is still there: its Failure drives the retry"
    );
    assert!(probes.tracks_incarnation("ns/p", "u1", "c0", "c1", 0));
}

#[test]
fn retire_replaced_keeps_the_state_when_the_create_failed() {
    let (mut probes, _spec) = failed_probes();
    let outcomes = vec![remove("ns/p", "c1", Ok(())), create_err("ns/p", "c0")];
    retire_replaced(&outcomes, &mut probes);
    assert!(probes.liveness_failed("ns/p", "c0"));
    assert!(probes.tracks_incarnation("ns/p", "u1", "c0", "c1", 0));
}

#[test]
fn retire_replaced_scopes_the_removal_check_to_the_pod() {
    let (mut probes, _spec) = failed_probes();
    // Another pod's failed removal must not hold THIS pod's retirement back.
    let outcomes = vec![
        remove("ns/other", "cx", Err("stop failed".into())),
        remove("ns/p", "c1", Ok(())),
        create_ok("ns/p", "c0"),
    ];
    retire_replaced(&outcomes, &mut probes);
    assert!(!probes.liveness_failed("ns/p", "c0"));
    assert!(!probes.tracks_incarnation("ns/p", "u1", "c0", "c1", 0));
}

#[test]
fn retire_replaced_ignores_a_create_without_any_removal() {
    let (mut probes, _spec) = failed_probes();
    // A create with no removal of the pod at all (not a replacement of a
    // tracked incarnation in this batch) still retires: nothing of the old
    // incarnation is pending, so the trackers describe nothing live.
    let outcomes = vec![create_ok("ns/p", "c0")];
    retire_replaced(&outcomes, &mut probes);
    assert!(!probes.liveness_failed("ns/p", "c0"));
}

#[test]
fn retire_replaced_ignores_unrelated_actions_and_other_containers() {
    let (mut probes, _spec) = failed_probes();
    let outcomes = vec![
        (
            sync::Action::StartContainer {
                pod_key: "ns/p".into(),
                id: "c1".into(),
            },
            Ok(()),
        ),
        (
            sync::Action::StopRemoveSandbox {
                pod_key: "ns/p".into(),
                id: "sb1".into(),
            },
            Ok(()),
        ),
        create_ok("ns/p", "c1"), // a sibling container, not the tracked pair
    ];
    retire_replaced(&outcomes, &mut probes);
    assert!(
        probes.liveness_failed("ns/p", "c0"),
        "the c0 pair is untouched by a sibling's create"
    );
}
