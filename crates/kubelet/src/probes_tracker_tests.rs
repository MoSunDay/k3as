//! Probe handler-execution + tracker state-machine cases, split out of
//! probes.rs (file size limit). Declaration parsing cases live in
//! probes_parse_tests.rs.

use std::time::Duration;

use super::*;

fn spec() -> ProbeSpec {
    ProbeSpec {
        handler: ProbeHandler::HttpGet(HttpGetSpec {
            path: "/readyz".into(),
            port: 8080,
        }),
        initial_delay_seconds: 0,
        period_seconds: 1,
        timeout_seconds: 1,
        failure_threshold: 3,
        success_threshold: 1,
    }
}

#[test]
fn exec_verdict_is_exit_code_zero_only() {
    assert!(exec_probe_healthy(0));
    assert!(!exec_probe_healthy(1));
    assert!(!exec_probe_healthy(127));
    assert!(!exec_probe_healthy(-1));
}

#[tokio::test]
async fn tcp_probe_succeeds_on_open_listener() {
    // Bind an ephemeral loopback listener (the "container" side) and
    // accept in the background so the connect completes.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = tokio::spawn(async move {
        // "connect then close": the prober drops immediately; accept
        // errors (prober-side reset) are fine, just keep accepting.
        while listener.accept().await.is_ok() {}
    });
    assert!(
        run_tcp_probe("127.0.0.1", addr.port(), Duration::from_secs(1))
            .await
            .is_ok()
    );
    acceptor.abort();
}

#[tokio::test]
async fn tcp_probe_fails_on_closed_port() {
    // A freshly-freed ephemeral port can be SNIPED: tokio tests run in
    // parallel, and a sibling bind((127.0.0.1, 0)) can land on the exact
    // port this test just dropped, turning the refused-connect into a
    // false success. Retry with fresh ports; only fail the assertion
    // once every attempt got answered (probability ~0 in practice).
    for _ in 0..8 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        match run_tcp_probe("127.0.0.1", addr.port(), Duration::from_secs(1)).await {
            Err(_) => return,   // refused, as a closed port must be
            Ok(()) => continue, // sniped between drop and connect
        }
    }
    panic!("closed port must fail: connect answered on 8 fresh ports");
}

#[tokio::test]
async fn tcp_probe_timeout_is_a_failure() {
    // A bound-but-unaccepted socket still completes the TCP handshake
    // (kernel backlog), so a true timeout needs a black hole: probe an
    // unroutable TEST-NET address with a tiny budget -> timeout branch.
    let res = run_tcp_probe("192.0.2.1", 9999, Duration::from_millis(150)).await;
    assert!(res.is_err(), "unreachable target must fail: {res:?}");
}

#[test]
fn thresholds_need_consecutive_outcomes() {
    let mut t = Tracker::new();
    for i in 1..=3 {
        t.observe(false, i, &spec());
        assert_eq!(
            t.status,
            if i < 3 {
                ProbeStatus::Unknown
            } else {
                ProbeStatus::Failure
            }
        );
    }
    t.observe(true, 4, &spec());
    assert_eq!(
        (t.status, t.consecutive_failures),
        (ProbeStatus::Success, 0)
    );
    let mut s = spec();
    s.success_threshold = 2;
    let mut t = Tracker::new();
    t.observe(true, 1, &s);
    assert_eq!(t.status, ProbeStatus::Unknown);
    t.observe(true, 2, &s);
    assert_eq!(t.status, ProbeStatus::Success);
    t.observe(false, 3, &s);
    assert_eq!(t.status, ProbeStatus::Unknown, "a failure resets successes");
    assert_eq!(t.consecutive_successes, 0);
}

#[test]
fn startup_gates_ready_and_liveness() {
    let decl = ProbeDecl::new(true, true);
    let mut state = ContainerProbeState::default();
    // Nothing declared: a fresh state is ready (probe-less semantics).
    assert!(
        state.is_startup_ok(false) && state.is_ready(ProbeDecl::NONE) && !state.liveness_failed()
    );
    // Declared but never observed: no result is not Success (G61 fix).
    assert!(!state.is_ready(decl));
    // failureThreshold 3: one failure -> Unknown (not ok / no restart).
    state.tracker(ProbeKind::Startup).observe(false, 1, &spec());
    state
        .tracker(ProbeKind::Liveness)
        .observe(false, 2, &spec());
    assert!(!state.is_startup_ok(true) && !state.is_ready(decl) && !state.liveness_failed());
    state.tracker(ProbeKind::Startup).observe(true, 3, &spec());
    assert!(state.is_startup_ok(true));
    assert!(!state.is_ready(decl), "readiness declared, never observed");
    // Fold liveness to Failure (3 consecutive) while startup is ok.
    (4..=6).for_each(|i| {
        state
            .tracker(ProbeKind::Liveness)
            .observe(false, i, &spec())
    });
    assert!(state.liveness_failed(), "startup passed + liveness failed");
    // One readiness failure (below failureThreshold) drops ready already.
    state
        .tracker(ProbeKind::Readiness)
        .observe(false, 7, &spec());
    assert!(!state.is_ready(decl), "readiness failure gates ready");
    state
        .tracker(ProbeKind::Readiness)
        .observe(true, 8, &spec());
    assert!(state.is_ready(decl));
}

#[test]
fn scheduling_arms_initial_delay_then_period() {
    let mut t = Tracker::new();
    let mut s = spec();
    s.initial_delay_seconds = 5;
    t.arm(100, &s);
    assert!(!t.due(104) && t.due(105), "first probe after initial delay");
    t.observe(true, 105, &s); // period 1
    assert!(t.due(106) && !t.due(105), "next probe a period later");
    t.arm(1000, &s);
    assert!(t.due(106), "arm must not move an armed tracker");
}

#[test]
fn incarnation_change_resets_and_prune_drops() {
    let mut probes = PodProbeState::new();
    probes.note_incarnation("ns/p", "c0", "id1", 0);
    let t = probes.entry("ns/p", "c0").tracker(ProbeKind::Liveness);
    (1..=3).for_each(|i| t.observe(false, i, &spec()));
    assert!(probes.liveness_failed("ns/p", "c0"));
    probes.note_incarnation("ns/p", "c0", "id1", 0);
    assert!(
        probes.liveness_failed("ns/p", "c0"),
        "same incarnation keeps failure"
    );
    probes.note_incarnation("ns/p", "c0", "id2", 1);
    assert!(
        !probes.liveness_failed("ns/p", "c0") && !probes.next_probe_due("ns/p", "c0", 1_000_000),
        "new incarnation resets failure + re-arms"
    );
    // Fold a liveness Failure on the NEW incarnation so the prune below
    // is observed through surviving trackers, not through an empty map.
    let t = probes.entry("ns/p", "c0").tracker(ProbeKind::Liveness);
    (1..=3).for_each(|i| t.observe(false, i, &spec()));
    probes.prune(&["ns/p"].iter().map(|s| s.to_string()).collect());
    assert!(
        probes.liveness_failed("ns/p", "c0") && probes.is_ready("ns/p", "c0", ProbeDecl::NONE),
        "kept pod's trackers survive (liveness-only never gates readiness)"
    );
    probes.prune(&BTreeSet::new());
    assert!(
        !probes.next_probe_due("ns/p", "c0", 0),
        "pruned pod drops trackers"
    );
}
