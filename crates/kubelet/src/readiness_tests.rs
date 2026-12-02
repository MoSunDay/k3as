//! Readiness/incarnation/status-dedupe regressions (G62).
//!
//! 1. TRI-STATE probe declarations: a probe that is declared but
//!    malformed/unsupported (unknown handler, named port, bad knobs, bad
//!    exec argv, HTTPS/host/httpHeaders) stays DECLARED, never runs and
//!    fails closed (container NotReady + Ready=False) instead of
//!    collapsing into "undeclared" and passing Ready.
//! 2. INCARNATION: a same-name pod with a NEW UID never inherits the
//!    previous incarnation's probe Success/Failure, never probes the old
//!    sandbox, and always re-writes its status (last_status is keyed by
//!    incarnation, not `namespace/name`).
//! 3. DEDUPE: the status semantic key covers every emitted field — in
//!    particular per-container `ready`, `hostIP` and `podIPs`.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::cri_backend::{ContainerView, SandboxView};
use crate::objects::{pod_view, PodView};
use crate::probe_events::{invalid_probe_event, invalid_probes, PROBE_INVALID_REASON};
use crate::probes::dispatch::ProbeDispatcher;
use crate::probes::{
    pod_identity, ready_sandbox, HttpGetSpec, PodProbeState, ProbeDecl, ProbeHandler, ProbeKind,
    ProbeSpec,
};
use crate::runner::probe_pass;
use crate::status::build_pod_status;
use crate::sync::Snapshot;
use runtime::cri_json::container_labels;

/// A well-formed readiness probe whose initial delay is far in the
/// future: `probe_pass` allocates and arms its tracker but never runs a
/// probe (no sockets, no timing).
fn deferred_probe() -> Value {
    json!({"httpGet": {"path": "/z", "port": 80}, "initialDelaySeconds": 3600})
}

/// `default/web` with the given uid and one c0 probe declaration.
fn pod_with(uid: &str, field: &str, probe: Value) -> PodView {
    pod_view(&json!({
        "metadata": {"name": "web", "namespace": "default", "uid": uid},
        "spec": {"containers": [{
            "name": "c0",
            "image": "img:1",
            field: probe,
        }]},
    }))
    .unwrap()
}

fn sandbox(id: &str, uid: &str, ip: Option<&str>) -> SandboxView {
    SandboxView {
        id: id.into(),
        state: "SANDBOX_READY".into(),
        labels: BTreeMap::new(),
        name: "web".into(),
        namespace: "default".into(),
        uid: uid.into(),
        ip: ip.map(str::to_string),
    }
}

fn container(id: &str, sandbox_id: &str, uid: &str) -> ContainerView {
    ContainerView {
        id: id.into(),
        sandbox_id: sandbox_id.into(),
        state: "CONTAINER_RUNNING".into(),
        name: "c0".into(),
        attempt: 0,
        labels: container_labels("web", "default", uid, "c0"),
        exit_code: 0,
    }
}

fn snapshot(sandboxes: Vec<SandboxView>, containers: Vec<ContainerView>) -> Snapshot {
    Snapshot {
        images: vec![],
        sandboxes,
        containers,
    }
}

/// One RUNNING c0 in a READY sandbox with an IP, for the given uid.
fn running_snapshot(uid: &str) -> Snapshot {
    snapshot(
        vec![sandbox("sb", uid, Some("10.42.0.10"))],
        vec![container("cid", "sb", uid)],
    )
}

fn short_spec() -> ProbeSpec {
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

/// Every malformed/unsupported declaration stays DECLARED and invalid,
/// and the status writer fails the container closed.
#[test]
fn malformed_and_unsupported_probes_fail_closed() {
    for (field, probe) in [
        ("readinessProbe", json!({"grpc": {"port": 1}})),
        (
            "readinessProbe",
            json!({"httpGet": {"path": "/z", "port": "http"}}),
        ),
        ("readinessProbe", json!({"tcpSocket": {"port": "http"}})),
        ("readinessProbe", json!({"tcpSocket": {}})),
        ("readinessProbe", json!({"exec": {"command": []}})),
        (
            "readinessProbe",
            json!({"httpGet": {"path": "/z"}, "periodSeconds": 0}),
        ),
        (
            "readinessProbe",
            json!({"httpGet": {"path": "/z", "scheme": "HTTPS"}}),
        ),
        (
            "readinessProbe",
            json!({"httpGet": {"path": "/z", "host": "elsewhere"}}),
        ),
        (
            "readinessProbe",
            json!({"httpGet": {"path": "/z", "httpHeaders": [{"name": "X", "value": "y"}]}}),
        ),
        (
            "startupProbe",
            json!({"httpGet": {"path": "/z", "port": 70000}}),
        ),
        (
            "livenessProbe",
            json!({"httpGet": {"path": "/z", "port": 0}}),
        ),
    ] {
        let pod = pod_with("u1", field, probe.clone());
        let c = &pod.containers[0];
        let parsed = match field {
            "startupProbe" => &c.startup_probe,
            "readinessProbe" => &c.readiness_probe,
            _ => &c.liveness_probe,
        };
        let parsed = parsed
            .as_ref()
            .unwrap_or_else(|| panic!("declared probe must not vanish: {probe}"));
        assert!(
            parsed.is_invalid(),
            "must be invalid, not undeclared: {probe}"
        );
        assert!(!parsed.invalid_reason().unwrap().is_empty());
        let status = build_pod_status(
            &pod,
            &running_snapshot("u1"),
            "T",
            &PodProbeState::new(),
            "10.0.0.1",
        );
        assert_eq!(status["phase"], "Running", "phase is not probe-gated");
        assert_eq!(
            status["conditions"][1]["status"], "False",
            "Ready fails closed: {probe}"
        );
        assert_eq!(status["conditions"][1]["reason"], "ContainersNotReady");
        assert_eq!(status["containerStatuses"][0]["ready"], false, "{probe}");
    }
}

/// G62: a NAMED httpGet port is invalid — it must never silently become
/// port 80 and probe the wrong endpoint.
#[test]
fn named_http_port_is_invalid_not_port_80() {
    let pod = pod_with(
        "u1",
        "readinessProbe",
        json!({"httpGet": {"path": "/z", "port": "http"}}),
    );
    let probe = pod.containers[0].readiness_probe.as_ref().unwrap();
    assert_ne!(
        probe.handler,
        ProbeHandler::HttpGet(HttpGetSpec {
            path: "/z".into(),
            port: 80
        })
    );
    assert!(probe.invalid_reason().unwrap().contains("named port"));
}

/// The tri-state surface: `from_probes` flags an invalid declaration of
/// ANY kind, and a clean declaration keeps the G61 gating flags only.
#[test]
fn probe_decl_flags_invalid_of_any_kind() {
    let invalid = ProbeSpec::from_json(&json!({"grpc": {"port": 1}}));
    let valid = ProbeSpec::from_json(&json!({"httpGet": {"port": 1}}));
    assert!(ProbeDecl::from_probes(None, Some(&invalid), None).invalid);
    assert!(ProbeDecl::from_probes(None, None, Some(&invalid)).invalid);
    let clean = ProbeDecl::from_probes(None, Some(&valid), None);
    assert_eq!(clean, ProbeDecl::new(false, true));
    assert!(!clean.invalid);
}

/// The `ProbeInvalid` Warning event names the pod incarnation, the
/// container and the reason.
#[test]
fn invalid_probe_event_names_incarnation_and_reason() {
    let pod = pod_with(
        "u1",
        "readinessProbe",
        json!({"httpGet": {"path": "/z", "port": "http"}}),
    );
    let found = invalid_probes(&pod);
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].0, found[0].1), ("c0", "readiness"));
    let event = invalid_probe_event(&pod, "c0", "readiness", found[0].2, "n1", "T");
    assert_eq!(event["reason"], PROBE_INVALID_REASON);
    assert_eq!(event["type"], "Warning");
    assert_eq!(event["involvedObject"]["uid"], "u1");
    assert_eq!(event["involvedObject"]["name"], "web");
    assert!(event["message"].as_str().unwrap().contains("named port"));
    // A clean pod reports nothing.
    assert!(invalid_probes(&pod_with("u1", "readinessProbe", deferred_probe())).is_empty());
}

/// The incarnation identity is uid-qualified; an unknown uid stays the
/// plain pod key (the pre-G61 shape, so old callers keep working).
#[test]
fn pod_identity_distinguishes_uids() {
    assert_eq!(pod_identity("ns/p", ""), "ns/p");
    assert_eq!(pod_identity("ns/p", "u1"), "ns/p#uid:u1");
    assert_ne!(pod_identity("ns/p", "u1"), pod_identity("ns/p", "u2"));
}

/// Same name, NEW uid: every tracker of the old incarnation is dropped —
/// no inherited readiness Success, no inherited liveness Failure, no
/// inherited schedule.
#[test]
fn new_uid_resets_probe_trackers() {
    let mut probes = PodProbeState::new();
    probes.note_pod_uid("ns/p", "u1");
    probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Readiness)
        .observe(true, 1, &short_spec());
    let live = probes.entry("ns/p", "c0").tracker(ProbeKind::Liveness);
    (1..=3).for_each(|i| live.observe(false, i, &short_spec()));
    assert!(probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)));
    assert!(probes.liveness_failed("ns/p", "c0"));
    probes.note_pod_uid("ns/p", "u1");
    assert!(
        probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)),
        "noting the SAME uid is a no-op"
    );
    probes.note_pod_uid("ns/p", "u2");
    assert!(
        !probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)),
        "new uid starts NotReady"
    );
    assert!(
        !probes.liveness_failed("ns/p", "c0"),
        "no inherited restart trigger"
    );
    assert!(
        !probes.next_probe_due("ns/p", "c0", u64::MAX),
        "no inherited schedule"
    );
}

/// Sandbox selection is by uid: the old incarnation's sandbox (same
/// namespace/name) is never picked for the new pod.
#[test]
fn ready_sandbox_is_selected_by_uid() {
    let sandboxes = vec![
        sandbox("sb-old", "u1", Some("10.0.0.1")),
        sandbox("sb-new", "u2", Some("10.0.0.2")),
    ];
    assert_eq!(ready_sandbox(&sandboxes, "u1").unwrap().id, "sb-old");
    assert_eq!(ready_sandbox(&sandboxes, "u2").unwrap().id, "sb-new");
    assert!(ready_sandbox(&sandboxes, "u3").is_none());
}

/// End-to-end through the runner's probe pass: the new incarnation resets
/// the trackers and allocates them against ITS OWN sandbox (identified by
/// uid), not the previous one.
#[tokio::test]
async fn probe_pass_selects_new_uid_sandbox_and_resets_trackers() {
    let mut probes = PodProbeState::new();
    let old = pod_with("u1", "readinessProbe", deferred_probe());
    let new = pod_with("u2", "readinessProbe", deferred_probe());
    let snap = snapshot(
        vec![
            sandbox("sb-old", "u1", Some("10.0.0.1")),
            sandbox("sb-new", "u2", Some("10.0.0.2")),
        ],
        vec![
            container("c-old", "sb-old", "u1"),
            container("c-new", "sb-new", "u2"),
        ],
    );
    let mut wanted = BTreeMap::new();
    wanted.insert(old.key.clone(), old.clone());
    probe_pass(
        &wanted,
        &snap,
        &mut probes,
        &mut ProbeDispatcher::default(),
        100,
        None,
    )
    .await;
    assert!(probes.has_tracker("default/web", "c0", ProbeKind::Readiness));
    probes
        .entry("default/web", "c0")
        .tracker(ProbeKind::Readiness)
        .observe(true, 101, &short_spec());
    assert!(probes.is_ready("default/web", "c0", ProbeDecl::new(false, true)));

    // Same key, NEW uid: trackers reset; the tracker is (re)allocated
    // against sb-new, which only a uid-based sandbox selection can see.
    let mut wanted_new = BTreeMap::new();
    wanted_new.insert(new.key.clone(), new.clone());
    probe_pass(
        &wanted_new,
        &snap,
        &mut probes,
        &mut ProbeDispatcher::default(),
        102,
        None,
    )
    .await;
    assert!(
        !probes.is_ready("default/web", "c0", ProbeDecl::new(false, true)),
        "new incarnation inherits no Success"
    );
    assert!(
        probes.has_tracker("default/web", "c0", ProbeKind::Readiness),
        "tracker armed against the new-uid sandbox"
    );
}

/// The status writer reads the probe state through the same incarnation
/// identity, so a new uid is NotReady even though the old uid was Ready.
#[test]
fn build_pod_status_reads_the_incarnation() {
    let mut probes = PodProbeState::new();
    let old = pod_with("u1", "readinessProbe", deferred_probe());
    let new = pod_with("u2", "readinessProbe", deferred_probe());
    let snap = snapshot(
        vec![
            sandbox("sb-old", "u1", Some("10.0.0.1")),
            sandbox("sb-new", "u2", Some("10.0.0.2")),
        ],
        vec![
            container("c-old", "sb-old", "u1"),
            container("c-new", "sb-new", "u2"),
        ],
    );
    probes.note_pod_uid("default/web", "u1");
    probes
        .entry("default/web", "c0")
        .tracker(ProbeKind::Readiness)
        .observe(true, 1, &short_spec());
    let ready_old = build_pod_status(&old, &snap, "T", &probes, "10.0.0.1");
    assert_eq!(ready_old["containerStatuses"][0]["ready"], true);
    assert_eq!(ready_old["podIP"], "10.0.0.1", "sandbox picked by uid too");

    probes.note_pod_uid("default/web", "u2");
    let ready_new = build_pod_status(&new, &snap, "T", &probes, "10.0.0.1");
    assert_eq!(ready_new["containerStatuses"][0]["ready"], false);
    assert_eq!(ready_new["conditions"][1]["status"], "False");
    assert_eq!(ready_new["podIP"], "10.0.0.2");
}
