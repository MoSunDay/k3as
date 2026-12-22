//! The real pass over sockets (second-round review): `runner::probe_pass`
//! with the dispatcher -- a wedged endpoint is a FAILED probe inside the
//! budget, a healthy one folds Success in the same cycle, an in-flight
//! probe is never dispatched twice, and due-age ordering keeps dispatch
//! fair over the in-flight cap. Pure bookkeeping cases live in
//! `probe_dispatch_tests.rs`; pass-level retirement of a replaced
//! container (late-result and expiry fences) lives in
//! `probe_dispatch_retire_tests.rs`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::tests::inject;
use super::*;
use crate::cri_backend::{ContainerView, SandboxView};
use crate::objects::{pod_view, PodView};
use crate::probes::{ProbeDecl, ProbeStatus};
use crate::runner::probe_pass;
use crate::sync::Snapshot;
use runtime::cri_json::container_labels;

fn snapshot(uid: &str, ip: &str) -> Snapshot {
    Snapshot {
        images: vec![],
        sandboxes: vec![SandboxView {
            id: "sb".into(),
            state: "SANDBOX_READY".into(),
            labels: BTreeMap::new(),
            name: "p".into(),
            namespace: "ns".into(),
            uid: uid.into(),
            ip: Some(ip.into()),
        }],
        containers: vec![ContainerView {
            id: "cid".into(),
            sandbox_id: "sb".into(),
            state: "CONTAINER_RUNNING".into(),
            name: "c0".into(),
            attempt: 0,
            labels: container_labels("p", "ns", uid, "c0"),
            exit_code: 0,
        }],
    }
}

fn probe_pod(port: u16) -> BTreeMap<String, PodView> {
    let view = pod_view(&json!({
        "metadata": {"name": "p", "namespace": "ns", "uid": "u1"},
        "spec": {"containers": [{
            "name": "c0",
            "image": "img:1",
            "readinessProbe": {
                "httpGet": {"path": "/z", "port": port},
                "timeoutSeconds": 1, "periodSeconds": 10,
                "failureThreshold": 1, "successThreshold": 1,
            },
        }]},
    }))
    .unwrap();
    let mut wanted = BTreeMap::new();
    wanted.insert(view.key.clone(), view);
    wanted
}

/// A wedged endpoint (the listener never answers) is a FAILED probe within
/// its own timeout -- the pass returns in about a second, not 1s x N and
/// never the 5s budget; a healthy endpoint folds Success in the same pass.
#[tokio::test]
async fn a_wedged_endpoint_is_a_failed_probe_inside_the_budget() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wanted = probe_pod(silent.local_addr().unwrap().port());
    let snap = snapshot("u1", "127.0.0.1");
    let mut probes = PodProbeState::new();
    let mut d = ProbeDispatcher::default();
    let started = Instant::now();
    probe_pass(&wanted, &snap, &mut probes, &mut d, 1_000, None).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(1),
        "the timeout is honoured: {elapsed:?}"
    );
    assert!(
        elapsed < PROBE_PASS_BUDGET,
        "bounded by the probe's expiry, not the budget: {elapsed:?}"
    );
    assert_eq!(d.in_flight(), 0, "expired and folded in the same pass");
    assert!(!probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)));
    assert_eq!(
        probes
            .entry("ns/p", "c0")
            .tracker(ProbeKind::Readiness)
            .consecutive_failures,
        1
    );

    // A healthy endpoint: the result lands inside the wait -> Success is
    // visible right after the pass returns (status written this cycle).
    let healthy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = healthy.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut sock, _) = healthy.accept().await.unwrap();
        let mut buf = [0u8; 512];
        let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf))
            .await
            .unwrap_or(Ok(0));
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    });
    let wanted = probe_pod(port);
    let mut probes = PodProbeState::new();
    let started = Instant::now();
    probe_pass(
        &wanted,
        &snap,
        &mut probes,
        &mut ProbeDispatcher::default(),
        2_000,
        None,
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "no waiting past the result"
    );
    assert!(probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)));
    server.await.unwrap();
}

/// Through the real pass: an in-flight probe is not dispatched again, the
/// pass waits only for its expiry, fails it once, and a late result of the
/// previous incarnation never reaches the new tracker.
#[tokio::test]
async fn pass_never_double_dispatches_and_drops_dead_incarnation_results() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wanted = probe_pod(silent.local_addr().unwrap().port());
    let snap = snapshot("u1", "127.0.0.1");
    let mut probes = PodProbeState::new();
    let mut d = ProbeDispatcher::default();
    // The tracker is already armed and due, and a dispatch of this probe
    // is already in flight -- 1.2s old, i.e. about to expire.
    probes.note_pod_uid("ns/p", "u1");
    probes.note_incarnation("ns/p", "c0", "cid", 0);
    let spec = wanted.values().next().unwrap().containers[0]
        .readiness_probe
        .clone()
        .unwrap();
    inject(
        &mut d,
        ProbeKey {
            pod_key: "ns/p".into(),
            uid: "u1".into(),
            container: "c0".into(),
            kind: ProbeKind::Readiness,
            container_id: "cid".into(),
        },
        0,
        &spec,
        Duration::from_secs(1) + EXPIRY_SLACK - Duration::from_millis(300),
    );
    let started = Instant::now();
    probe_pass(&wanted, &snap, &mut probes, &mut d, 5_000, None).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(2),
        "{elapsed:?}"
    );
    assert_eq!(d.in_flight(), 0);
    let t = probes.entry("ns/p", "c0").tracker(ProbeKind::Readiness);
    assert_eq!(
        t.consecutive_failures, 1,
        "one expiry, one failure, no second dispatch"
    );
    assert_eq!(t.next_probe_at, Some(5_010));
}

/// `n` probe pods (`ns/p00`..`ns/pNN`), each with a readiness TCP probe
/// against `port`, plus the matching READY sandbox + RUNNING container
/// snapshot -- the many-pod shape of the fairness case.
fn many_probe_pods(n: usize, port: u16) -> (BTreeMap<String, PodView>, Snapshot) {
    let mut wanted = BTreeMap::new();
    let mut sandboxes = Vec::new();
    let mut containers = Vec::new();
    for i in 0..n {
        let (name, uid, sid, cid) = (
            format!("p{i:02}"),
            format!("u{i:02}"),
            format!("sb{i:02}"),
            format!("cid{i:02}"),
        );
        let view = pod_view(&json!({
            "metadata": {"name": name, "namespace": "ns", "uid": uid},
            "spec": {"containers": [{
                "name": "c0",
                "image": "img:1",
                "readinessProbe": {
                    "tcpSocket": {"port": port},
                    "timeoutSeconds": 1, "periodSeconds": 10,
                    "failureThreshold": 1, "successThreshold": 1,
                },
            }]},
        }))
        .unwrap();
        sandboxes.push(SandboxView {
            id: sid.clone(),
            state: "SANDBOX_READY".into(),
            labels: BTreeMap::new(),
            name: name.clone(),
            namespace: "ns".into(),
            uid: uid.clone(),
            ip: Some("127.0.0.1".into()),
        });
        containers.push(ContainerView {
            id: cid,
            sandbox_id: sid,
            state: "CONTAINER_RUNNING".into(),
            name: "c0".into(),
            attempt: 0,
            labels: container_labels(&name, "ns", &uid, "c0"),
            exit_code: 0,
        });
        wanted.insert(view.key.clone(), view);
    }
    (
        wanted,
        Snapshot {
            images: vec![],
            sandboxes,
            containers,
        },
    )
}

/// Third-round review: FAIR dispatch over the in-flight cap. The old pass
/// dispatched in `BTreeMap` pod order, so with more due probes than
/// [`MAX_PROBES_IN_FLIGHT`] the lexicographic TAIL was starved for as long
/// as the head stayed due (`periodSeconds <= sync period`). Due-age
/// ordering rotates the cap: over a few rounds EVERY pod -- including the
/// tail -- is probed. The listener only needs to complete the TCP
/// handshakes (connect-then-close probes); no accept loop is required.
#[tokio::test]
async fn pass_is_fair_over_the_in_flight_cap_across_rounds() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (wanted, snap) = many_probe_pods(40, port);
    assert!(
        wanted.len() > MAX_PROBES_IN_FLIGHT,
        "the case must exceed the cap"
    );
    let mut probes = PodProbeState::new();
    let mut d = ProbeDispatcher::with_budget(Duration::from_secs(1));

    // Period 10s: every round is a fresh FULL due set (the previous round's
    // probes folded and armed `now + 10`, so `now + 20` is due again).
    let mut now = 1_000_u64;
    for round in 0..4 {
        probe_pass(&wanted, &snap, &mut probes, &mut d, now, None).await;
        assert_eq!(
            d.in_flight(),
            0,
            "round {round}: every dispatched probe folded"
        );
        now += 20;
    }
    for key in wanted.keys() {
        let t = probes
            .entry(key, "c0")
            .tracker(ProbeKind::Readiness)
            .clone();
        assert!(
            t.consecutive_successes >= 1,
            "{key}: the tail is probed too (fair due-age dispatch), got {t:?}"
        );
        assert_eq!(t.status, ProbeStatus::Success, "{key}");
    }
}

// --- Startup gate through the real pass (bug sweep) -------------------------------

/// A container with a startup probe against `startup_port` and a liveness
/// probe against `liveness_port` (thresholds 1, period 1 s, no delay).
fn startup_and_liveness_pod(startup_port: u16, liveness_port: u16) -> BTreeMap<String, PodView> {
    let tcp = |port: u16| {
        json!({
            "tcpSocket": {"port": port},
            "timeoutSeconds": 1, "periodSeconds": 1,
            "failureThreshold": 1, "successThreshold": 1,
        })
    };
    let view = pod_view(&json!({
        "metadata": {"name": "p", "namespace": "ns", "uid": "u1"},
        "spec": {"containers": [{
            "name": "c0",
            "image": "img:1",
            "startupProbe": tcp(startup_port),
            "livenessProbe": tcp(liveness_port),
        }]},
    }))
    .unwrap();
    let mut wanted = BTreeMap::new();
    wanted.insert(view.key.clone(), view);
    wanted
}

/// Through the real pass: a slow-starting app under a startup probe with a
/// FAILING liveness endpoint (nobody listens: refused at once). While
/// startup has not Succeeded, the liveness probe is not dispatched at all
/// -- no liveness tracker exists, so no failure is recorded and no restart
/// fires the instant startup passes (the old pass ran both from container
/// start and the accumulated liveness Failure restarted the container as
/// soon as startup turned ok). Once startup Succeeded, startup is not
/// probed again and liveness runs FRESH.
#[tokio::test]
async fn pass_holds_liveness_behind_the_startup_probe_and_runs_it_fresh_after() {
    // A closed port: the liveness endpoint fails at once (connection refused).
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let liveness_port = closed.local_addr().unwrap().port();
    drop(closed);
    // The startup endpoint answers (handshakes only; connect-then-close probes).
    let healthy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let startup_port = healthy.local_addr().unwrap().port();
    let wanted = startup_and_liveness_pod(startup_port, liveness_port);
    let snap = snapshot("u1", "127.0.0.1");
    let mut probes = PodProbeState::new();
    let mut d = ProbeDispatcher::default();

    // Pass 1: startup dispatches and folds Success in the same cycle.
    probe_pass(&wanted, &snap, &mut probes, &mut d, 1_000, None).await;
    assert_eq!(d.in_flight(), 0);
    assert!(probes.is_startup_ok("ns/p", "c0", true), "startup passed");
    assert!(
        !probes.has_tracker("ns/p", "c0", ProbeKind::Liveness),
        "liveness was never armed or dispatched behind the gate"
    );
    assert!(
        !probes.liveness_failed("ns/p", "c0"),
        "no restart on the instant startup passes"
    );

    // Pass 2 (next period): startup is done (not dispatched again); the
    // liveness probe is armed NOW and runs for the first time -- its failure
    // is observed from a FRESH tracker, which is what drives the restart.
    probe_pass(&wanted, &snap, &mut probes, &mut d, 1_001, None).await;
    assert_eq!(d.in_flight(), 0);
    let startup = probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Startup)
        .clone();
    assert_eq!(
        startup.consecutive_successes, 1,
        "startup was not probed again"
    );
    let liveness = probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Liveness)
        .clone();
    assert_eq!(
        liveness.consecutive_failures, 1,
        "the first liveness probe ran now"
    );
    assert!(
        probes.liveness_failed("ns/p", "c0"),
        "a fresh liveness Failure restarts"
    );
}

struct FakeExecCri {
    reply: std::sync::Mutex<Result<(i32, String), String>>,
    calls: std::sync::Mutex<Vec<(String, Vec<String>)>>,
}

impl FakeExecCri {
    fn new(reply: Result<(i32, String), String>) -> Self {
        Self {
            reply: std::sync::Mutex::new(reply),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn set_reply(&self, reply: Result<(i32, String), String>) {
        *self.reply.lock().unwrap() = reply;
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl crate::cri_backend::CriBackend for FakeExecCri {
    async fn list_image_tags(&self) -> Result<Vec<String>, String> {
        Ok(vec![])
    }
    async fn pull_image(&self, _image: &str) -> Result<(), String> {
        Ok(())
    }
    async fn list_sandboxes(&self) -> Result<Vec<SandboxView>, String> {
        Ok(vec![])
    }
    async fn list_containers(&self) -> Result<Vec<ContainerView>, String> {
        Ok(vec![])
    }
    async fn run_pod_sandbox(
        &self,
        _cfg: &runtime::cri_json::PodSandboxConfig,
    ) -> Result<String, String> {
        Ok(String::new())
    }
    async fn create_container(
        &self,
        _sb: &str,
        _cc: &runtime::cri_json::ContainerConfig,
        _pc: &runtime::cri_json::PodSandboxConfig,
    ) -> Result<String, String> {
        Ok(String::new())
    }
    async fn start_container(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn stop_container(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn remove_container(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn stop_pod_sandbox(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn remove_pod_sandbox(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn exec_container(
        &self,
        container_id: &str,
        cmd: &[String],
        _timeout: Duration,
    ) -> Result<(i32, String), String> {
        self.calls
            .lock()
            .unwrap()
            .push((container_id.to_string(), cmd.to_vec()));
        self.reply.lock().unwrap().clone()
    }
}

fn exec_probe_pod() -> BTreeMap<String, PodView> {
    let view = pod_view(&json!({
        "metadata": {"name": "p", "namespace": "ns", "uid": "u1"},
        "spec": {"containers": [{
            "name": "c0",
            "image": "img:1",
            "readinessProbe": {
                "exec": {"command": ["/bin/sh", "-c", "test -f /ready"]},
                "timeoutSeconds": 1, "periodSeconds": 1,
                "failureThreshold": 1, "successThreshold": 1,
            },
            "livenessProbe": {
                "exec": {"command": ["/bin/true"]},
                "timeoutSeconds": 1, "periodSeconds": 1,
                "failureThreshold": 1, "successThreshold": 1,
            },
        }]},
    }))
    .unwrap();
    let mut wanted = BTreeMap::new();
    wanted.insert(view.key.clone(), view);
    wanted
}

#[tokio::test]
async fn pass_exec_probe_routes_through_active_cri_backend() {
    let fake = std::sync::Arc::new(FakeExecCri::new(Ok((0, "ok\n".into()))));
    let cri: std::sync::Arc<dyn crate::cri_backend::CriBackend> = fake.clone();
    let wanted = exec_probe_pod();
    let snap = snapshot("u1", "127.0.0.1");
    let mut probes = PodProbeState::new();
    let mut d = ProbeDispatcher::default();

    // Pass 1: rc=0 -> both readiness and liveness succeed via CriBackend::exec_container.
    probe_pass(&wanted, &snap, &mut probes, &mut d, 1_000, Some(&cri)).await;
    assert_eq!(d.in_flight(), 0);
    assert!(probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)));
    assert!(!probes.liveness_failed("ns/p", "c0"));
    assert_eq!(fake.calls().len(), 2);
    assert!(fake.calls().iter().all(|(id, _)| id == "cid"));

    // Pass 2: rc=1 -> readiness flips NotReady and liveness fails.
    fake.set_reply(Ok((1, "unhealthy".into())));
    probe_pass(&wanted, &snap, &mut probes, &mut d, 1_001, Some(&cri)).await;
    assert!(!probes.is_ready("ns/p", "c0", ProbeDecl::new(false, true)));
    assert!(probes.liveness_failed("ns/p", "c0"));

    // Pass 3: backend error -> treated as failed observation without panic.
    fake.set_reply(Err("container gone".into()));
    probe_pass(&wanted, &snap, &mut probes, &mut d, 1_002, Some(&cri)).await;
    assert!(probes.liveness_failed("ns/p", "c0"));
}
