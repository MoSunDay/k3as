//! Deterministic cases for the bounded, isolated blocking executor and its
//! hang quarantine (`agent_sandbox_workspace_io.rs`). The hang is injected
//! through the test gate -- a worker parked BEFORE its op -- never through a
//! real NFS stall; every wait for a deterministic event is bounded so a
//! regression fails instead of hanging.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::test_hook;
use super::*;

/// Short: the shape of the bound is under test, not its size.
/// Wide enough (2 s) to survive parallel-test CPU contention on a busy
/// host: the budget is both the wedge-expiry timeout and the live
/// success-path budget (trial-closure r3 flake, 2026-12-03).
const WAIT: Duration = Duration::from_millis(2000);
/// How long a test waits for a worker to enter its gate / release a key.
const SETTLE: Duration = Duration::from_secs(5);

/// Keys are process-global: the pid keeps parallel test binaries apart, the
/// tag keeps the cases apart.
fn key(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ip-sbx-io-{}-{tag}", std::process::id()))
}

/// Live workers of exactly ONE key (the registry's map, read under its
/// lock; `None` when the key holds no lease at all).
fn sbx_live_for_key(k: &Path) -> usize {
    locked().keys.get(k).map_or(0, |s| s.active.len())
}

#[tokio::test]
async fn a_completed_step_returns_its_value_and_releases_the_key() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let k = key("done");
    let ran = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&ran);
    let out = run_isolated(k.clone(), IoKind::Workspace, WAIT, move || {
        hits.fetch_add(1, Ordering::SeqCst);
        "ok".to_string()
    })
    .await;
    assert_eq!(out.as_deref(), Ok("ok"));
    assert_eq!(ran.load(Ordering::SeqCst), 1, "the op ran exactly once");
    assert!(
        test_hook::wait_until(SETTLE, || refusal_for(&k).is_none()).await,
        "a returned worker releases its key"
    );
}

/// THE regression: the wait expires on a parked worker -> `TimedOut`; the
/// key is quarantined, so a second dispatch is refused WITHOUT running its
/// op (no second thread is sent into the wedged path), an unrelated key
/// keeps working, and the key is released exactly when the worker returns.
#[tokio::test]
async fn a_hung_worker_is_quarantined_and_the_key_refuses_further_dispatch() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let k = key("hang");
    let other = key("other");
    let gate = test_hook::arm(&k);

    let ran = Arc::new(AtomicUsize::new(0));
    let first_hits = Arc::clone(&ran);
    let out = run_isolated(k.clone(), IoKind::Workspace, WAIT, move || {
        first_hits.fetch_add(1, Ordering::SeqCst);
    })
    .await;
    assert!(
        matches!(out, Err(IsolatedError::TimedOut(_))),
        "the wait expired: {out:?}"
    );
    assert!(
        test_hook::wait_until(SETTLE, || gate.entered() == 1).await,
        "the worker entered its gate"
    );
    assert!(refusal_for(&k).is_some(), "the key is quarantined");
    assert!(
        live_workers(IoKind::Workspace) >= 1,
        "the parked worker counts against the process cap"
    );

    // Second dispatch: refused at once, the op never runs.
    let second_hits = Arc::clone(&ran);
    let started = Instant::now();
    let out = run_isolated(
        k.clone(),
        IoKind::Workspace,
        Duration::from_secs(30),
        move || {
            second_hits.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;
    assert_eq!(
        out.as_ref().err(),
        Some(&IsolatedError::Refused(Refusal::Busy))
    );
    assert!(
        started.elapsed() < WAIT,
        "refused without waiting on the bound"
    );
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "no op ran for the quarantined key"
    );
    assert_eq!(gate.entered(), 1, "no second worker was dispatched");

    // Isolation: another key is unaffected by the wedged one.
    assert_eq!(
        run_isolated(other, IoKind::Workspace, WAIT, || 7).await,
        Ok(7)
    );

    // The worker returns -> the key is released -> dispatch resumes.
    gate.release();
    assert!(
        test_hook::wait_until(SETTLE, || refusal_for(&k).is_none()).await,
        "a returned worker releases its key"
    );
    let after = Arc::new(AtomicUsize::new(0));
    let after_hits = Arc::clone(&after);
    assert_eq!(
        run_isolated(k, IoKind::Workspace, WAIT, move || after_hits
            .fetch_add(1, Ordering::SeqCst))
        .await,
        Ok(0)
    );
    assert_eq!(after.load(Ordering::SeqCst), 1);
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the parked op did run once released"
    );
}

/// The bounds are pure registry edits (M1): each POOL is capped process-wide
/// (`MAX_WORKSPACE_IN_FLIGHT` / `MAX_STAGE_IN_FLIGHT`, the next lease is
/// `Saturated`, never queued), the pools are INDEPENDENT (a wedged
/// workspace pool never blocks local staging), one key holds at most
/// `MAX_PER_KEY` workers (the third is `Contended`), and only the exact
/// lease releases.
#[test]
fn the_registry_bounds_each_pool_process_wide_and_independently() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    let mut reg = Registry::default();
    let leases: Vec<Lease> = (0..MAX_WORKSPACE_IN_FLIGHT)
        .map(|i| {
            reg.acquire(key(&format!("cap-{i}")), IoKind::Workspace)
                .expect("within the cap")
        })
        .collect();
    assert_eq!(reg.live(IoKind::Workspace), MAX_WORKSPACE_IN_FLIGHT);
    assert_eq!(reg.live(IoKind::Stage), 0, "the pools count separately");
    assert!(
        matches!(
            reg.acquire(key("cap-over"), IoKind::Workspace),
            Err(Refusal::Saturated)
        ),
        "beyond the cap nothing is dispatched"
    );
    assert!(
        reg.acquire(key("cap-over"), IoKind::Stage).is_ok(),
        "M1: a saturated workspace pool never blocks local staging"
    );
    assert_eq!(reg.live(IoKind::Stage), 1);

    // A `Lease` releases into the PROCESS registry on drop (production has
    // only that one); a `Registry` under test is released explicitly, so
    // the dropped stand-ins below never touch it.
    // M2: a second lease of an in-flight key is granted (a healthy root
    // flows two Agents) -- given a free slot: the pool cap is checked
    // after the per-key cap -- and the third is Contended, not a
    // quarantine, even with the pool full again.
    reg.release(&leases[MAX_WORKSPACE_IN_FLIGHT - 1]);
    assert!(
        reg.acquire(key("cap-0"), IoKind::Workspace).is_ok(),
        "the second lease of an in-flight key is granted"
    );
    assert_eq!(reg.live(IoKind::Workspace), MAX_WORKSPACE_IN_FLIGHT);
    assert!(
        matches!(
            reg.acquire(key("cap-0"), IoKind::Workspace),
            Err(Refusal::Contended)
        ),
        "the third lease of the key is contended, not granted"
    );
    assert!(
        !reg.in_flight(&key("cap-0")),
        "contention is not a quarantine"
    );

    // Only the exact lease releases (a stale generation is a no-op).
    let stale = Lease {
        key: key("cap-0"),
        gen: leases[0].gen - 1,
        pool: IoKind::Workspace,
    };
    reg.release(&stale);
    assert_eq!(reg.live(IoKind::Workspace), MAX_WORKSPACE_IN_FLIGHT);

    reg.release(&leases[0]);
    assert_eq!(reg.live(IoKind::Workspace), MAX_WORKSPACE_IN_FLIGHT - 1);
    assert!(
        reg.acquire(key("cap-over"), IoKind::Workspace).is_ok(),
        "a released lease frees capacity"
    );
    // The stage pool has its own cap.
    let stage: Vec<Lease> = (1..MAX_STAGE_IN_FLIGHT)
        .map(|i| {
            reg.acquire(key(&format!("stage-{i}")), IoKind::Stage)
                .unwrap()
        })
        .collect();
    assert_eq!(reg.live(IoKind::Stage), MAX_STAGE_IN_FLIGHT);
    assert!(matches!(
        reg.acquire(key("stage-over"), IoKind::Stage),
        Err(Refusal::Saturated)
    ));
    for l in stage {
        reg.release(&l);
    }
    assert_eq!(reg.live(IoKind::Stage), 1);
}

/// The lease describes its own key and pool (the multi-step workspace
/// section logs and classifies through it).
#[test]
fn a_lease_names_its_key_and_pool() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    let mut reg = Registry::default();
    let lease = reg.acquire(key("shape-lease"), IoKind::Stage).unwrap();
    assert_eq!(lease.key(), key("shape-lease"));
    assert_eq!(lease.pool(), IoKind::Stage);
    let outcome = IsolatedError::Refused(Refusal::Contended).pending(
        IoKind::Workspace,
        "mount probe",
        lease.key(),
    );
    assert_eq!(outcome.0, "WorkspaceIOBusy");
    assert!(outcome.1.contains("mount probe") && outcome.1.contains("2"));
    // Released into the registry that issued it (see the cap test).
    reg.release(&lease);
    drop(lease);
    assert_eq!(reg.live(IoKind::Stage), 0);
}

/// M2: a CONTENDED key (two live workers) is refused -- but only after the
/// dispatch waited out its budget for a slot, never at once like a
/// quarantine -- and dispatches again once a worker returned.
#[tokio::test]
async fn a_contended_key_waits_for_a_slot_then_refuses() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let k = key("contended");
    // One gate per dispatch (FIFO): the 1st worker of the key parks on
    // `first`, the 2nd on `second` -- exactly the per-key cap in flight.
    let first = test_hook::arm(&k);
    let second = test_hook::arm(&k);
    let ran = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let (k, ran) = (k.clone(), Arc::clone(&ran));
        tasks.push(tokio::spawn(async move {
            run_isolated(k, IoKind::Workspace, Duration::from_secs(30), move || {
                ran.fetch_add(1, Ordering::SeqCst)
            })
            .await
        }));
    }
    assert!(
        test_hook::wait_until(SETTLE, || first.entered() + second.entered() == 2).await,
        "two workers of the key are parked (the per-key cap)"
    );
    assert!(
        live_workers(IoKind::Workspace) >= 2,
        "both count against the pool"
    );
    assert!(refusal_for(&k).is_none(), "not a quarantine");

    let started = Instant::now();
    let third_hits = Arc::clone(&ran);
    let out = run_isolated(k.clone(), IoKind::Workspace, WAIT, move || {
        third_hits.fetch_add(10, Ordering::SeqCst)
    })
    .await;
    assert_eq!(
        out.as_ref().err(),
        Some(&IsolatedError::Refused(Refusal::Contended))
    );
    assert!(
        started.elapsed() >= WAIT,
        "a contended dispatch waits out its budget for a slot"
    );
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "nothing ran while both parked"
    );

    // One worker returns: the slot frees and the next dispatch runs.
    first.release();
    assert!(
        test_hook::wait_until(SETTLE, || first.entered() == 1 && sbx_live_for_key(&k) == 1).await,
        "the first worker returned and freed its slot (the second is still parked)"
    );
    let after_hits = Arc::clone(&ran);
    let out = run_isolated(k.clone(), IoKind::Workspace, WAIT, move || {
        after_hits.fetch_add(100, Ordering::SeqCst)
    })
    .await;
    // The returned worker's own +1 ran before: the op observed `ran == 1`.
    assert_eq!(out, Ok(1), "a returned worker frees the key's slot");
    assert!(ran.load(Ordering::SeqCst) >= 100);
    second.release();
    for t in tasks {
        assert!(
            t.await.unwrap().is_ok(),
            "a parked worker completes once released"
        );
    }
    assert_eq!(
        ran.load(Ordering::SeqCst),
        102,
        "both parked ops ran once released"
    );
    assert!(
        test_hook::wait_until(SETTLE, || sbx_live_for_key(&k) == 0).await,
        "every worker of the key returned"
    );
}

/// A panicking worker is an error (not a hang), and its key is released.
#[tokio::test]
async fn a_panicking_worker_is_an_error_and_releases_its_key() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let k = key("panic");
    let out = run_isolated(
        k.clone(),
        IoKind::Workspace,
        Duration::from_secs(5),
        || -> usize {
            panic!("worker boom");
        },
    )
    .await;
    assert!(
        matches!(out, Err(IsolatedError::Worker(_))),
        "the panic surfaced as a step failure: {out:?}"
    );
    assert!(
        test_hook::wait_until(SETTLE, || refusal_for(&k).is_none()).await,
        "a dead worker releases its key"
    );
}

/// The Pending shapes: a distinct reason per surface and outcome, the key
/// in the message, and every one of them a retryable (non-terminal) shape.
#[test]
fn pending_shapes_name_the_reason_and_the_key() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    let k = key("shape");
    let (reason, msg) =
        IsolatedError::TimedOut(WAIT).pending(IoKind::Workspace, "policy write", &k);
    assert_eq!(reason, "WorkspaceIOTimeout");
    assert!(msg.contains("policy write") && msg.contains("quarantined") && msg.contains("shape"));

    let (reason, msg) =
        IsolatedError::Refused(Refusal::Busy).pending(IoKind::Workspace, "chmod", &k);
    assert_eq!(reason, "WorkspaceIOBusy");
    assert!(msg.contains("chmod") && msg.contains("quarantined"));

    let (reason, msg) =
        IsolatedError::Refused(Refusal::Saturated).pending(IoKind::Stage, "staging", &k);
    assert_eq!(reason, "SandboxStageIOBusy");
    assert!(msg.contains("8 sandbox I/O workers") && msg.contains("staging"));

    let (reason, msg) = IsolatedError::TimedOut(WAIT).pending(IoKind::Stage, "staging", &k);
    assert_eq!(reason, "SandboxStageIOTimeout");
    assert!(msg.contains("staging"));

    let (reason, msg) =
        IsolatedError::Worker(std::io::Error::other("spawn")).pending(IoKind::Stage, "staging", &k);
    assert_eq!(reason, "SandboxIOFailed");
    assert!(msg.contains("spawn"));
}
