//! G61 readiness-fix regression cases split out of probes.rs (file size
//! limit; the gpu_tests.rs precedent): readiness follows the SPEC
//! declaration ([`ProbeDecl`]) plus an actual Success tracker. A declared
//! readiness/startup probe with no result — no tracker at all (the runner
//! skips sandboxes without an IP or without a RUNNING match), an allocated
//! container state without the tracker, or a pending/Unknown tracker — is
//! NotReady; probe-less and liveness-only containers keep the plain
//! RUNNING semantics. The status-writer view of the same rule is tested in
//! status.rs (`declared_probe_without_tracker_is_not_ready` & co).

use super::{
    HttpGetSpec, PodProbeState, ProbeDecl, ProbeHandler, ProbeKind, ProbeSpec, ProbeStatus,
};

/// failureThreshold 3 / successThreshold 1: one failure stays Unknown.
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

/// G61 readiness fix: readiness follows the SPEC declaration plus an
/// actual Success tracker — never tracker presence/absence alone.
#[test]
fn declared_probe_without_success_tracker_is_not_ready() {
    let ready = ProbeDecl::new(false, true);
    let both = ProbeDecl::new(true, true);
    let mut probes = PodProbeState::new();
    // No tracker at all (runner skipped: no sandbox IP / no RUNNING match).
    assert!(
        !probes.is_ready("ns/p", "c0", ready),
        "declared readiness, never tracked"
    );
    assert!(
        !probes.is_ready("ns/p", "c0", both),
        "declared startup, never tracked"
    );
    assert!(!probes.is_startup_ok("ns/p", "c0", true));
    // An allocated container state WITHOUT a readiness tracker is still
    // "no result", not a pass.
    probes.entry("ns/p", "c0");
    assert!(
        !probes.is_ready("ns/p", "c0", ready),
        "allocated state is not a result"
    );
    // Pending / Unknown (one failure below failureThreshold 3) is not ready.
    probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Readiness)
        .observe(false, 1, &spec());
    assert_eq!(
        probes
            .entry("ns/p", "c0")
            .readiness
            .as_ref()
            .map(|t| t.status),
        Some(ProbeStatus::Unknown)
    );
    assert!(!probes.is_ready("ns/p", "c0", ready));
    // The actual Success flips it; a declared startup probe still gates.
    probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Readiness)
        .observe(true, 2, &spec());
    assert!(probes.is_ready("ns/p", "c0", ready));
    assert!(
        !probes.is_ready("ns/p", "c0", both),
        "startup declared, no Success yet"
    );
    probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Startup)
        .observe(false, 3, &spec());
    assert!(
        !probes.is_ready("ns/p", "c0", both),
        "startup Unknown gates a readiness Success"
    );
    probes
        .entry("ns/p", "c0")
        .tracker(ProbeKind::Startup)
        .observe(true, 4, &spec());
    assert!(probes.is_ready("ns/p", "c0", both));
}

/// Probe-less and liveness-only containers keep the plain RUNNING
/// semantics: no declaration -> nothing gates, whatever the map holds.
#[test]
fn probeless_and_liveness_only_are_not_gated() {
    let mut probes = PodProbeState::new();
    assert!(
        probes.is_ready("ns/p", "c0", ProbeDecl::NONE),
        "no tracker, nothing declared"
    );
    assert!(probes.is_startup_ok("ns/p", "c0", false));
    probes.entry("ns/p", "c0").tracker(ProbeKind::Liveness);
    assert!(
        probes.is_ready("ns/p", "c0", ProbeDecl::NONE),
        "allocated liveness-only state stays ready"
    );
    let t = probes.entry("ns/p", "c0").tracker(ProbeKind::Liveness);
    (1..=3).for_each(|i| t.observe(false, i, &spec()));
    assert!(
        probes.liveness_failed("ns/p", "c0"),
        "liveness drives restarts"
    );
    assert!(
        probes.is_ready("ns/p", "c0", ProbeDecl::NONE),
        "liveness never gates readiness"
    );
}
