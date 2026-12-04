//! Dispatcher cases (second-round review), pure bookkeeping: fold fences,
//! expiry, cap, prune, budget. The real pass over sockets lives in
//! `probe_dispatch_pass_tests.rs`.

use std::time::{Duration, Instant};

use super::*;
use crate::probes::{ProbeDecl, ProbeStatus, Tracker};

/// One-second-timeout probe with threshold 1 (so a single outcome decides).
pub(super) fn fast_spec(handler: ProbeHandler) -> ProbeSpec {
    ProbeSpec {
        handler,
        initial_delay_seconds: 0,
        period_seconds: 10,
        timeout_seconds: 1,
        failure_threshold: 1,
        success_threshold: 1,
    }
}

fn readiness_key(container_id: &str) -> ProbeKey {
    ProbeKey {
        pod_key: "ns/p".into(),
        uid: "u1".into(),
        container: "c0".into(),
        kind: ProbeKind::Readiness,
        container_id: container_id.into(),
    }
}

/// Seed an in-flight entry without spawning (the task is irrelevant to
/// the bookkeeping under test); returns the dispatch sequence number.
pub(super) fn inject(
    d: &mut ProbeDispatcher,
    key: ProbeKey,
    attempt: u32,
    spec: &ProbeSpec,
    ago: Duration,
) -> u64 {
    let seq = d.next_seq;
    d.next_seq += 1;
    d.in_flight.insert(
        key,
        InFlight {
            seq,
            attempt,
            spec: spec.clone(),
            dispatched_at: Instant::now() - ago,
        },
    );
    seq
}

fn result(key: ProbeKey, seq: u64, ok: bool) -> ProbeResult {
    ProbeResult {
        key,
        seq,
        ok,
        error: (!ok).then(|| "simulated".to_string()),
    }
}

/// Trackers scoped to `u1` / container `c0` at incarnation `id`/`attempt`.
fn tracked(id: &str, attempt: u32) -> PodProbeState {
    let mut probes = PodProbeState::new();
    probes.note_pod_uid("ns/p", "u1");
    probes.note_incarnation("ns/p", "c0", id, attempt);
    probes
}

fn tracker(probes: &mut PodProbeState) -> Tracker {
    probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Readiness)
        .clone()
}

#[test]
fn fold_takes_only_its_own_dispatch_and_only_a_live_incarnation() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut probes = tracked("cid-1", 0);
    let mut d = ProbeDispatcher::default();

    // The matching result folds: Success, entry gone.
    let seq = inject(&mut d, readiness_key("cid-1"), 0, &spec, Duration::ZERO);
    d.drain(&mut probes, 100);
    assert_eq!(d.in_flight(), 1, "nothing landed yet");
    d.tx.send(result(readiness_key("cid-1"), seq, true))
        .unwrap();
    d.drain(&mut probes, 100);
    assert_eq!(d.in_flight(), 0);
    let t = tracker(&mut probes);
    assert_eq!(t.status, ProbeStatus::Success);
    assert_eq!(t.next_probe_at, Some(110), "period runs from the fold");

    // A stale sequence (an older dispatch of the same key) is dropped and
    // leaves the live dispatch alone.
    let seq = inject(&mut d, readiness_key("cid-1"), 0, &spec, Duration::ZERO);
    d.tx.send(result(readiness_key("cid-1"), seq - 1, false))
        .unwrap();
    d.drain(&mut probes, 101);
    assert_eq!(d.in_flight(), 1, "the live dispatch is untouched");
    assert_eq!(tracker(&mut probes).consecutive_failures, 0);

    // Same seq but the container restarted meanwhile: the result describes
    // a dead incarnation -- consumed, never observed.
    probes.note_incarnation("ns/p", "c0", "cid-2", 1);
    d.tx.send(result(readiness_key("cid-1"), seq, false))
        .unwrap();
    d.drain(&mut probes, 102);
    assert_eq!(d.in_flight(), 0);
    assert_eq!(tracker(&mut probes).consecutive_failures, 0);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Unknown);

    // Likewise for a recreated pod (new uid) and a result nobody dispatched.
    probes.note_pod_uid("ns/p", "u2");
    let seq = inject(&mut d, readiness_key("cid-2"), 1, &spec, Duration::ZERO);
    d.tx.send(result(readiness_key("cid-2"), seq, true))
        .unwrap();
    d.drain(&mut probes, 103);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Unknown);
    d.tx.send(result(readiness_key("zz"), 99, true)).unwrap();
    d.drain(&mut probes, 104);
    assert_eq!(d.in_flight(), 0);
}

#[test]
fn expire_fails_a_silent_probe_once_and_forgets_it() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut probes = tracked("cid-1", 0);
    let mut d = ProbeDispatcher::default();
    let overdue = Duration::from_secs(1) + EXPIRY_SLACK + Duration::from_millis(50);
    let seq = inject(&mut d, readiness_key("cid-1"), 0, &spec, overdue);
    // A second, fresh dispatch of ANOTHER pod plus a dead incarnation's.
    inject(&mut d, readiness_key("cid-fresh"), 0, &spec, Duration::ZERO);
    let mut dead = readiness_key("cid-dead");
    dead.uid = "u-gone".into();
    inject(&mut d, dead.clone(), 0, &spec, overdue);

    d.expire(&mut probes, 200);
    let t = tracker(&mut probes);
    assert_eq!(t.consecutive_failures, 1, "a silent probe is one failure");
    assert_eq!(t.status, ProbeStatus::Failure, "failureThreshold 1 decides");
    assert_eq!(t.next_probe_at, Some(210));
    assert_eq!(
        d.in_flight(),
        1,
        "the overdue entries are gone; the fresh one stays"
    );
    assert!(d.is_running(&readiness_key("cid-fresh")));

    // The timed-out task's eventual result is discarded by the seq fence.
    d.tx.send(result(readiness_key("cid-1"), seq, true))
        .unwrap();
    d.drain(&mut probes, 201);
    assert_eq!(tracker(&mut probes).consecutive_failures, 1);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Failure);

    // Expiry is idempotent.
    d.expire(&mut probes, 202);
    assert_eq!(tracker(&mut probes).consecutive_failures, 1);
}

#[test]
fn cap_and_prune_bound_the_bookkeeping() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut d = ProbeDispatcher::default();
    for i in 0..MAX_PROBES_IN_FLIGHT {
        inject(
            &mut d,
            readiness_key(&format!("c{i}")),
            0,
            &spec,
            Duration::ZERO,
        );
    }
    assert!(d.is_full());
    let mut probes = tracked("c0", 0);
    assert!(
        !d.dispatch(readiness_key("overflow"), 0, &spec, "127.0.0.1", None),
        "at the cap nothing is dispatched"
    );
    assert_eq!(d.in_flight(), MAX_PROBES_IN_FLIGHT);
    assert!(!d.is_running(&readiness_key("overflow")));

    // Pods no longer desired lose their bookkeeping; results find nothing.
    d.prune(&["other/x".to_string()].into_iter().collect());
    assert_eq!(d.in_flight(), 0);
    d.drain(&mut probes, 1);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Unknown);
}

#[tokio::test]
async fn settle_returns_at_once_with_nothing_in_flight() {
    let mut probes = tracked("cid", 0);
    let mut d = ProbeDispatcher::default();
    let started = Instant::now();
    d.settle(&mut probes, 1).await;
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "no wait without in-flight probes"
    );
}

#[tokio::test]
async fn settle_folds_what_lands_and_gives_up_at_the_earliest_expiry() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut probes = tracked("cid", 0);
    let mut d = ProbeDispatcher::default();

    // A result already queued folds at once and the wait ends with it.
    let seq = inject(&mut d, readiness_key("cid"), 0, &spec, Duration::ZERO);
    d.tx.send(result(readiness_key("cid"), seq, true)).unwrap();
    let started = Instant::now();
    d.settle(&mut probes, 300).await;
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(d.in_flight(), 0);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Success);

    // A silent probe: the wait ends at ITS expiry (not the budget) and the
    // probe is failed in the same pass.
    let mut probes = tracked("cid", 0);
    let remaining = Duration::from_millis(400);
    let ago = Duration::from_secs(1) + EXPIRY_SLACK - remaining;
    inject(&mut d, readiness_key("cid"), 0, &spec, ago);
    let started = Instant::now();
    d.settle(&mut probes, 400).await;
    let waited = started.elapsed();
    assert!(
        waited >= remaining - Duration::from_millis(100),
        "waited {waited:?}"
    );
    assert!(
        waited < PROBE_PASS_BUDGET,
        "the earliest expiry bounds the wait, not the budget"
    );
    assert_eq!(d.in_flight(), 0);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Failure);
}

/// The budget is the runner's: a dispatcher bounded to a short budget gives
/// up on a slow (not yet expired) probe without failing it -- the entry
/// stays in flight and the result folds at the next pass's `drain`.
#[tokio::test]
async fn a_short_budget_leaves_a_slow_probe_in_flight_for_the_next_pass() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut probes = tracked("cid", 0);
    let mut d = ProbeDispatcher::with_budget(Duration::from_millis(100));
    let seq = inject(&mut d, readiness_key("cid"), 0, &spec, Duration::ZERO);
    let started = Instant::now();
    d.settle(&mut probes, 500).await;
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(90) && waited < Duration::from_millis(900),
        "{waited:?}"
    );
    assert_eq!(d.in_flight(), 1, "slow, not failed");
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Unknown);

    // Next pass: the result has landed and folds.
    d.tx.send(result(readiness_key("cid"), seq, true)).unwrap();
    d.drain(&mut probes, 510);
    assert_eq!(d.in_flight(), 0);
    assert_eq!(tracker(&mut probes).status, ProbeStatus::Success);
}

// --- Startup gate + latch (bug sweep) ---------------------------------------------

fn kind_key(kind: ProbeKind) -> ProbeKey {
    ProbeKey {
        pod_key: "ns/p".into(),
        uid: "u1".into(),
        container: "c0".into(),
        kind,
        container_id: "cid-1".into(),
    }
}

fn kind_tracker(probes: &mut PodProbeState, kind: ProbeKind) -> Tracker {
    probes.entry("ns/p", "c0").tracker(kind).clone()
}

/// The gate itself: liveness/readiness are held while a DECLARED startup
/// probe has not Succeeded (no tracker yet, Unknown or Failure); startup is
/// dispatched exactly then and never again after Success. An undeclared
/// startup probe gates nothing.
#[test]
fn startup_gate_holds_liveness_and_readiness_until_startup_succeeds() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut state = ContainerProbeState::default();
    // Declared, no tracker yet (the first pass): startup is due, the rest wait.
    assert!(dispatchable(&state, ProbeKind::Startup, true));
    assert!(!dispatchable(&state, ProbeKind::Liveness, true));
    assert!(!dispatchable(&state, ProbeKind::Readiness, true));
    // Undeclared: nothing is gated, and a Startup kind is never dispatched.
    assert!(dispatchable(&state, ProbeKind::Liveness, false));
    assert!(dispatchable(&state, ProbeKind::Readiness, false));
    assert!(!dispatchable(&state, ProbeKind::Startup, false));

    // Startup FAILS (threshold 1): the gate stays shut, startup keeps trying.
    state.tracker(ProbeKind::Startup).observe(false, 100, &spec);
    assert_eq!(
        state.tracker(ProbeKind::Startup).status,
        ProbeStatus::Failure
    );
    assert!(!dispatchable(&state, ProbeKind::Liveness, true));
    assert!(!dispatchable(&state, ProbeKind::Readiness, true));
    assert!(dispatchable(&state, ProbeKind::Startup, true));
    assert!(!state.liveness_failed(), "a startup Failure never restarts");

    // Startup SUCCEEDS: done for this incarnation, the other kinds flow.
    state.tracker(ProbeKind::Startup).observe(true, 110, &spec);
    assert!(state.is_startup_ok(true));
    assert!(
        !dispatchable(&state, ProbeKind::Startup, true),
        "no startup dispatch after Success"
    );
    assert!(dispatchable(&state, ProbeKind::Liveness, true));
    assert!(dispatchable(&state, ProbeKind::Readiness, true));
}

/// The restart hazard, tracker level: a slow-starting app under a DECLARED
/// startup probe with a failing liveness endpoint. Before the gate, liveness
/// ran from container start and reached Failure while startup was still
/// pending -- `liveness_failed` fired the instant startup passed. Now the
/// gated kinds are never armed behind the gate (no tracker, no failure
/// recorded), so the final condition is never `liveness_failed` on account
/// of the slow start; the liveness probe starts FRESH once startup passed.
#[test]
fn a_failing_liveness_probe_is_not_dispatched_behind_the_startup_gate() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut probes = tracked("cid-1", 0);
    // Pass 1 (startup pending): the runner's loop arms only what the gate lets through.
    for kind in [
        ProbeKind::Startup,
        ProbeKind::Readiness,
        ProbeKind::Liveness,
    ] {
        let state = probes.entry("ns/p", "c0");
        if !dispatchable(state, kind, true) {
            continue;
        }
        state.tracker(kind).arm(100, &spec);
    }
    assert!(probes.has_tracker("ns/p", "c0", ProbeKind::Startup));
    assert!(!probes.has_tracker("ns/p", "c0", ProbeKind::Liveness));
    assert!(!probes.has_tracker("ns/p", "c0", ProbeKind::Readiness));

    // The app is slow to come up: startup FAILS (threshold 1 -> Failure).
    let mut d = ProbeDispatcher::default();
    let seq = inject(
        &mut d,
        kind_key(ProbeKind::Startup),
        0,
        &spec,
        Duration::ZERO,
    );
    d.tx.send(result(kind_key(ProbeKind::Startup), seq, false))
        .unwrap();
    d.drain(&mut probes, 100);
    assert_eq!(
        kind_tracker(&mut probes, ProbeKind::Startup).status,
        ProbeStatus::Failure
    );
    assert!(
        !probes.liveness_failed("ns/p", "c0"),
        "a startup Failure never restarts"
    );
    assert!(!probes.is_ready("ns/p", "c0", ProbeDecl::new(true, true)));

    // ...then SUCCEEDS: the liveness probe is armed NOW, Unknown, no restart.
    let seq = inject(
        &mut d,
        kind_key(ProbeKind::Startup),
        0,
        &spec,
        Duration::ZERO,
    );
    d.tx.send(result(kind_key(ProbeKind::Startup), seq, true))
        .unwrap();
    d.drain(&mut probes, 110);
    assert!(probes.is_startup_ok("ns/p", "c0", true));
    let state = probes.entry("ns/p", "c0");
    assert!(!dispatchable(state, ProbeKind::Startup, true));
    assert!(dispatchable(state, ProbeKind::Liveness, true));
    state.tracker(ProbeKind::Liveness).arm(110, &spec);
    assert_eq!(
        kind_tracker(&mut probes, ProbeKind::Liveness).status,
        ProbeStatus::Unknown
    );
    assert!(
        !probes.liveness_failed("ns/p", "c0"),
        "no restart the instant startup passes: the liveness tracker is fresh"
    );
}

/// The latch: a Startup dispatch that raced the Success fold lands late as a
/// Failure -- consumed, never observed (the tracker keeps its Success, no
/// Unknown downgrade of the pod, `liveness_failed` stays possible). The
/// same for a dispatch declared failed by expiry after the Success.
#[test]
fn a_late_startup_failure_after_success_is_ignored_by_fold_and_expiry() {
    let spec = fast_spec(ProbeHandler::Invalid("x".into()));
    let mut probes = tracked("cid-1", 0);
    let mut d = ProbeDispatcher::default();
    // The Success that closed the gate.
    let seq = inject(
        &mut d,
        kind_key(ProbeKind::Startup),
        0,
        &spec,
        Duration::ZERO,
    );
    d.tx.send(result(kind_key(ProbeKind::Startup), seq, true))
        .unwrap();
    d.drain(&mut probes, 100);
    assert_eq!(
        kind_tracker(&mut probes, ProbeKind::Startup).status,
        ProbeStatus::Success
    );
    assert!(probes.is_startup_ok("ns/p", "c0", true));

    // A late Failure of a dispatch that raced the Success...
    let seq = inject(
        &mut d,
        kind_key(ProbeKind::Startup),
        0,
        &spec,
        Duration::ZERO,
    );
    d.tx.send(result(kind_key(ProbeKind::Startup), seq, false))
        .unwrap();
    d.drain(&mut probes, 101);
    assert_eq!(d.in_flight(), 0, "consumed");
    let t = kind_tracker(&mut probes, ProbeKind::Startup);
    assert_eq!(t.status, ProbeStatus::Success, "no Unknown downgrade");
    assert_eq!(t.consecutive_failures, 0, "never observed");
    assert_eq!(t.next_probe_at, Some(110), "the Success's schedule stands");

    // ...and an overdue one that expiry would otherwise declare failed.
    inject(
        &mut d,
        kind_key(ProbeKind::Startup),
        0,
        &spec,
        Duration::from_secs(5),
    );
    d.expire(&mut probes, 102);
    assert_eq!(d.in_flight(), 0, "forgotten");
    assert_eq!(
        kind_tracker(&mut probes, ProbeKind::Startup).status,
        ProbeStatus::Success
    );
    assert!(
        probes.is_startup_ok("ns/p", "c0", true),
        "still Ready-eligible"
    );
}
