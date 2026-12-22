//! H1/H6/H4 teardown cases split out of agent_exec_sandbox.rs (file size
//! limit): the bounded teardown on a REAL child process (`sleep` stands in
//! for the engine) and a REAL unix-socket peer (wedged, or closing at
//! once), the drop-path kill, and the repeat-Pending log gate (H2). NO
//! real engine spawn here -- this test binary is not the multicall
//! `init-pro`; that is the e2e's job.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine_proto::ContainerSpec;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::sync::Mutex;

use super::*;
use crate::agent_sandbox_plan::workspace::isolated::{self as sbx_io, test_hook, IoKind};

/// A fast budget: the production one is 5s/1s/5s/5s (far too slow for a
/// unit test). The SHAPE of the bound is what is under test, not its size.
/// `io` stays generous (a ceiling, never a wait): the isolated release
/// spawns a thread, so a loaded CI box may take a few hundred ms for it.
fn fast_budget() -> TeardownBudget {
    TeardownBudget {
        drain: Duration::from_millis(150),
        bye: Duration::from_millis(150),
        reap: Duration::from_millis(150),
        io: Duration::from_secs(2),
    }
}

/// L3: the `Drop` backstop releases the paths on a DETACHED thread, so the
/// cleaner's effect is observed by a bounded wait, never inline. `false`
/// on timeout (a regression fails instead of hanging).
fn wait_cleaned(dir: &Path, id: &str, socket: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while socket.exists() || crate::agent_sandbox_plan::attempt_dir(dir, id).exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Isolated per-test data dir (tests share one pid, so the name carries
/// the test too). Short: unix socket paths cap at 108 bytes.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ip-sbx-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A live `sleep` standing in for the engine process. `None` on a host
/// without coreutils (`launch_tests.rs` precedent: nothing to assert).
fn live_child() -> Option<Child> {
    Command::new("sleep")
        .arg("60")
        .stdin(Stdio::piped())
        .spawn()
        .ok()
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn socket_of(dir: &Path, id: &str) -> PathBuf {
    let socket = launch::engine_dir(dir).join(format!("{id}.sock"));
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    socket
}

/// An attempt in the state `run_engine` reaches right after the engine
/// spawn: dirs prepared (with a staged payload), socket present, child
/// live. The socket is a plain FILE here (no engine behind it): a connect
/// to it fails fast, like a socket whose engine is gone.
fn attempt_in(dir: &Path, id: &str, child: Option<Child>) -> Attempt {
    let (rootfs, scratch) = prepare_sandbox_dirs(dir, id).unwrap();
    assert!(rootfs.is_dir() && scratch.is_dir());
    std::fs::write(rootfs.join("payload"), b"runner copy stand-in").unwrap();
    let socket = socket_of(dir, id);
    std::fs::write(&socket, b"").unwrap();
    Attempt {
        id: id.to_string(),
        socket,
        data_dir: dir.to_path_buf(),
        child,
        broker: None,
    }
}

fn assert_cleaned(dir: &Path, id: &str, socket: &Path) {
    assert!(!socket.exists(), "engine socket unlinked");
    assert!(
        !crate::agent_sandbox_plan::attempt_dir(dir, id).exists(),
        "attempt dir removed (H4)"
    );
}

/// H6 (C14): the bug this guards against -- the attempt task is dropped
/// (panic or cancellation) before `teardown` could run. The engine must
/// die AND be reaped (no zombie), and take its socket + dirs along (H4).
#[test]
fn attempt_drop_kills_the_engine_and_removes_the_attempt_dirs() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    let Some(child) = live_child() else {
        return;
    };
    let dir = temp_dir("drop");
    let attempt = attempt_in(&dir, "ag-drop", Some(child));
    let pid = attempt.child.as_ref().unwrap().id();
    let (socket, id) = (attempt.socket.clone(), attempt.id.clone());
    let started = Instant::now();
    drop(attempt);
    assert!(!pid_alive(pid), "the stand-in engine is gone and reaped");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the drop itself never waits on the filesystem (L3): {:?}",
        started.elapsed()
    );
    assert!(
        wait_cleaned(&dir, &id, &socket),
        "the detached cleaner released socket + dirs (H4/L3)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// H4 (C14): after `teardown` took the child, the later drop is a pure
/// cleaner (socket + dirs, both idempotent) and never touches a process.
#[test]
fn attempt_drop_without_a_child_only_cleans_up() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    let dir = temp_dir("drop-nokid");
    let attempt = attempt_in(&dir, "ag-nokid", None);
    let (socket, id) = (attempt.socket.clone(), attempt.id.clone());
    drop(attempt);
    assert!(
        wait_cleaned(&dir, &id, &socket),
        "the detached cleaner released socket + dirs (L3)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// How long a case waits for a deterministic event (a worker entering its
/// op, a quarantined key being released); a regression fails, not hangs.
const SETTLE: Duration = Duration::from_secs(5);

/// Third-round review (L3): the shared body of the two live-worker cases.
/// A staging op HAS STARTED and parks (a wedged local step); `attempt_wait`
/// decides whether its async side stays inside its budget (the worker is
/// merely ALIVE) or times out (the key is QUARANTINED). In both shapes the
/// staging worker owns the attempt dir, so `Attempt::drop` must refuse the
/// attempt key and skip the removal -- there is no lease-less
/// `remove_dir_all` racing the live worker. Once the worker returns and
/// the key is released, the SAME drop path takes the exclusive lease and
/// cleans the dirs.
async fn drop_skips_the_dirs_a_staging_worker_owns(name: &str, attempt_wait: Duration) {
    let dir = temp_dir(name);
    let id = "ag-livestage";
    let attempt = attempt_in(&dir, id, None);
    let (socket, data_dir) = (attempt.socket.clone(), attempt.data_dir.clone());
    let key = crate::agent_sandbox_plan::attempt_dir(&data_dir, id);
    assert!(
        key.is_dir() && socket.exists(),
        "the attempt dirs are staged"
    );

    // The staging op has entered and parks until the test releases it.
    let started = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let op_started = Arc::clone(&started);
    let parked_key = key.clone();
    let staging = tokio::spawn(async move {
        sbx_io::run_isolated(parked_key, IoKind::Stage, attempt_wait, move || {
            op_started.store(true, Ordering::SeqCst);
            let _ = rx.recv(); // the op is alive but not returning
            7
        })
        .await
    });
    assert!(
        test_hook::wait_until(SETTLE, || started.load(Ordering::SeqCst)).await,
        "the staging worker entered its op"
    );

    // Drop while the worker owns the key: the cleaner must be refused.
    drop(attempt);
    tokio::time::sleep(Duration::from_millis(200)).await; // a lease-less cleaner would have run
    assert!(
        key.is_dir(),
        "the live worker's dirs survive the drop (L3: same-key lease)"
    );
    assert!(socket.exists(), "its socket survives the drop too");

    // The worker returns -> the key is released ...
    if attempt_wait < SETTLE {
        // The async side already timed out; the op is STILL parked, so the
        // key must read quarantined before the test releases the worker.
        let outcome = staging.await.unwrap();
        assert!(outcome.is_err(), "the async side timed out (quarantine)");
        assert!(
            sbx_io::refusal_for(&key).is_some(),
            "the key was quarantined"
        );
        tx.send(()).unwrap();
        assert!(
            test_hook::wait_until(SETTLE, || sbx_io::refusal_for(&key).is_none()).await,
            "the returned worker releases the key"
        );
    } else {
        tx.send(()).unwrap();
        let outcome = staging.await.unwrap();
        assert_eq!(outcome.unwrap(), 7, "the op returned inside its budget");
    }

    // ... and the same drop path now takes the exclusive lease + cleans.
    let cleaner = Attempt {
        id: id.to_string(),
        socket: socket.clone(),
        data_dir: data_dir.clone(),
        child: None,
        broker: None,
    };
    drop(cleaner);
    assert!(
        wait_cleaned(&dir, id, &socket),
        "a free key is cleaned by the drop path (H4/L3)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// L3: the staging worker is ALIVE inside its budget when the attempt is
/// dropped -- the attempt key is leased, so the dirs must survive.
#[tokio::test]
async fn attempt_drop_skips_the_dirs_of_a_live_staging_worker() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    drop_skips_the_dirs_a_staging_worker_owns("drop-live-stage", SETTLE).await;
}

/// L3: the staging worker is QUARANTINED (its async side timed out) when
/// the attempt is dropped -- `Busy`, so the dirs must survive here too.
/// The wait sits above the dispatch floor (`MIN_DISPATCH_BUDGET`): a
/// sub-floor budget is refused without a worker now, which would leave
/// nothing to quarantine.
#[tokio::test]
async fn attempt_drop_skips_the_dirs_of_a_quarantined_staging_worker() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    drop_skips_the_dirs_a_staging_worker_owns("drop-quar-stage", Duration::from_millis(300)).await;
}

/// H1 (C5): the `spawn_failed` shape -- no session was ever established.
/// The child is killed, the reap is ours, the dirs go, and the whole
/// teardown is bounded by the budget (never the 5s production grace).
#[tokio::test]
async fn teardown_without_a_session_reaps_and_cleans_within_budget() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let Some(child) = live_child() else {
        return;
    };
    let dir = temp_dir("nosession");
    let mut attempt = attempt_in(&dir, "ag-nosession", Some(child));
    let pid = attempt.child.as_ref().unwrap().id();
    let (socket, id) = (attempt.socket.clone(), attempt.id.clone());
    let started = Instant::now();
    let report = teardown(&mut attempt, None, false, fast_budget()).await;
    assert_eq!(
        report,
        TeardownReport {
            drain_timed_out: false,
            reaped: true,
            dirs_removed: true
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "bounded: {:?}",
        started.elapsed()
    );
    assert!(attempt.child.is_none() && attempt.broker.is_none());
    assert!(!pid_alive(pid), "the stand-in engine is gone and reaped");
    assert_cleaned(&dir, &id, &socket);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// H1 (C5): the bug this guards against -- an engine that stops answering
/// mid-drain. The run stream faces a peer that never writes; the teardown
/// must still return within the budget, REPORT the timeout, reap the
/// process and remove the dirs. Before, the `next()` read had no deadline.
#[tokio::test]
async fn teardown_survives_a_wedged_engine() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let Some(child) = live_child() else {
        return;
    };
    let dir = temp_dir("wedged");
    let id = "ag-wedged";
    let (rootfs, _scratch) = prepare_sandbox_dirs(&dir, id).unwrap();
    let socket = socket_of(&dir, id);
    // The wedged peer: bound, never accepting, never answering.
    let peer = UnixListener::bind(&socket).unwrap();
    let spec: ContainerSpec =
        serde_json::from_value(json!({"id": id, "rootfs": rootfs, "argv": []})).unwrap();
    let mut stream = EngineClient::connect(&socket)
        .await
        .unwrap()
        .run(spec)
        .await
        .unwrap();
    let mut attempt = Attempt {
        id: id.to_string(),
        socket: socket.clone(),
        data_dir: dir.clone(),
        child: Some(child),
        broker: None,
    };
    let pid = attempt.child.as_ref().unwrap().id();
    let budget = fast_budget();
    let started = Instant::now();
    let report = teardown(&mut attempt, Some(&mut stream), true, budget).await;
    assert!(
        report.drain_timed_out,
        "the wedged read hit the drain budget"
    );
    assert!(report.reaped, "the reap SIGKILL is the backstop");
    assert!(report.dirs_removed, "H4");
    // drain + bye (connect) + bye (reply) + reap + io + slack -- not the 16s
    // the production budget would take, which proves each wait is budgeted.
    let bound = budget.drain + budget.bye * 2 + budget.reap + budget.io + Duration::from_secs(3);
    assert!(
        started.elapsed() < bound,
        "teardown outlived its budget: {:?}",
        started.elapsed()
    );
    assert!(!pid_alive(pid), "the stand-in engine died on the reap path");
    assert_cleaned(&dir, id, &socket);
    drop(peer);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// H1 (C5), the fast path: a COOPERATIVE peer (closes at once, like an
/// engine whose session already ended) ends the drain at EOF well before
/// the budget -- the bound is a ceiling, not a fixed wait.
#[tokio::test]
async fn teardown_drains_a_closing_peer_before_the_budget() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let Some(child) = live_child() else {
        return;
    };
    let dir = temp_dir("closing");
    let id = "ag-closing";
    let (rootfs, _scratch) = prepare_sandbox_dirs(&dir, id).unwrap();
    let socket = socket_of(&dir, id);
    let listener = UnixListener::bind(&socket).unwrap();
    let closer = tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let _ = conn.shutdown().await;
        }
    });
    let spec: ContainerSpec =
        serde_json::from_value(json!({"id": id, "rootfs": rootfs, "argv": []})).unwrap();
    let mut stream = EngineClient::connect(&socket)
        .await
        .unwrap()
        .run(spec)
        .await
        .unwrap();
    let mut attempt = Attempt {
        id: id.to_string(),
        socket: socket.clone(),
        data_dir: dir.clone(),
        child: Some(child),
        broker: None,
    };
    let started = Instant::now();
    let report = teardown(&mut attempt, Some(&mut stream), true, fast_budget()).await;
    assert!(
        !report.drain_timed_out,
        "EOF ended the drain: not a fixed wait"
    );
    assert!(report.reaped && report.dirs_removed);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "fast path stays fast: {:?}",
        started.elapsed()
    );
    assert_cleaned(&dir, id, &socket);
    closer.abort();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// H1 (C5) + L3: the production bound is the documented one -- drain 5s +
/// two Byes 1s + reap 5s + the isolated socket/dir release 5s, so a
/// teardown never runs past ~17s + the SIGKILL.
#[test]
fn production_teardown_budget_is_the_documented_bound() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    assert_eq!(
        TEARDOWN_BUDGET,
        TeardownBudget {
            drain: DRAIN_GRACE,
            bye: BYE_GRACE,
            reap: REAP_GRACE,
            io: TEARDOWN_IO_GRACE,
        }
    );
    let total =
        TEARDOWN_BUDGET.drain + TEARDOWN_BUDGET.bye * 2 + TEARDOWN_BUDGET.reap + TEARDOWN_BUDGET.io;
    assert!(total <= Duration::from_secs(17), "{total:?}");
}

fn view(uid: &str) -> objs::AgentView {
    objs::AgentView {
        key: "default/ag-1".to_string(),
        uid: uid.to_string(),
        name: "ag-1".to_string(),
        namespace: "default".to_string(),
        node_name: None,
        phase: objs::PHASE_PENDING.to_string(),
        prompt: "do it".to_string(),
        model: None,
        agent: None,
    }
}

/// H2 (C14): repeat detection follows the LAST written status body of the
/// same object -- Pending + same reason = repeat; another reason, a
/// terminal phase, no body, no Ready condition, or ANOTHER object (a
/// recreated same-name Agent) = first.
#[tokio::test]
async fn repeat_pending_detection_follows_the_last_written_body() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let ag = view("uid-1");
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    assert!(
        !is_repeat_pending(&written, &ag, "SandboxUnavailable").await,
        "no body yet = first"
    );
    let pending = |reason: &str| objs::status_patch(objs::PHASE_PENDING, &[fail_cond(reason, "x")]);
    written
        .lock()
        .await
        .insert(dedupe_id(&ag), pending("SandboxUnavailable"));
    assert!(is_repeat_pending(&written, &ag, "SandboxUnavailable").await);
    assert!(
        !is_repeat_pending(&written, &ag, "SandboxRequired").await,
        "another reason = first"
    );
    assert!(
        !is_repeat_pending(&written, &view("uid-2"), "SandboxUnavailable").await,
        "a recreated object starts over"
    );
    written.lock().await.insert(
        dedupe_id(&ag),
        objs::status_patch(objs::PHASE_FAILED, &[fail_cond("SandboxSpecInvalid", "x")]),
    );
    assert!(
        !is_repeat_pending(&written, &ag, "SandboxSpecInvalid").await,
        "terminal phase = not a Pending repeat"
    );
    written
        .lock()
        .await
        .insert(dedupe_id(&ag), objs::status_patch(objs::PHASE_PENDING, &[]));
    assert!(
        !is_repeat_pending(&written, &ag, "SandboxUnavailable").await,
        "no Ready condition = first"
    );
}

/// H2 (C14): the log gate -- the warn closure runs once (first failure),
/// then only once the reason changes; repeats log at debug instead.
#[tokio::test]
async fn warn_first_pending_warns_once_per_reason() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let ag = view("uid-1");
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let mut warns = 0;
    warn_first_pending(&written, &ag, "SandboxUnavailable", || warns += 1).await;
    assert_eq!(warns, 1, "first failure warns");
    written.lock().await.insert(
        dedupe_id(&ag),
        objs::status_patch(objs::PHASE_PENDING, &[fail_cond("SandboxUnavailable", "x")]),
    );
    warn_first_pending(&written, &ag, "SandboxUnavailable", || warns += 1).await;
    assert_eq!(warns, 1, "a repeat only logs at debug");
    warn_first_pending(&written, &ag, "SandboxRequired", || warns += 1).await;
    assert_eq!(warns, 2, "a new reason is actionable again");
}

/// T7.7 no-overlap review: the pre-spawn cancel exit ([`abandoned`]) runs
/// the SHARED teardown with nothing running yet -- the broker (credentials)
/// is revoked, its socket gone, the per-attempt dirs removed (H4/AS4) --
/// and abandons the attempt like a mid-flight cancel (`None`).
#[tokio::test]
async fn an_abandoned_pre_spawn_attempt_revokes_the_broker_and_removes_the_dirs() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let dir = temp_dir("prespawn-abandon");
    let id = "ag-abandon";
    let (rootfs, _scratch) = prepare_sandbox_dirs(&dir, id).unwrap();
    std::fs::write(rootfs.join("runner"), b"staged runner stand-in").unwrap();
    let broker = spawn_broker(
        crate::agent_broker::BrokerConfig {
            upstream_url: "http://127.0.0.1:9/v1".to_string(),
            credential_header: "Authorization".to_string(),
            credential_value: "Bearer canary-SECRET".to_string(),
            allowed_operations: Vec::new(),
        },
        &dir,
        "default/ag-1",
        id,
    )
    .await
    .unwrap();
    let socket = broker.socket_path.clone();
    assert!(
        tokio::net::UnixStream::connect(&socket).await.is_ok(),
        "the broker is live before the cancel"
    );
    let mut attempt = Attempt {
        id: id.to_string(),
        socket: socket_of(&dir, id),
        data_dir: dir.clone(),
        child: None, // the engine was not spawned yet
        broker: Some(broker),
    };

    assert!(
        abandoned(&mut attempt).await.is_none(),
        "abandoned, nothing to patch"
    );

    assert!(
        tokio::net::UnixStream::connect(&socket).await.is_err(),
        "the broker socket is revoked (no credential-owning accept task)"
    );
    assert!(!socket.exists());
    assert!(
        !crate::agent_sandbox_plan::attempt_dir(&dir, id).exists(),
        "attempt dir removed (H4)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// --- Dispatch-budget floor of the one-call isolated dispatch -----------------------

/// Keys are process-global: the pid keeps parallel test binaries apart, the
/// tag keeps the cases apart.
fn io_key(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ip-sbx-floor-{}-{tag}", std::process::id()))
}

/// Park ONE Stage worker on `key` (the `drop_skips_the_dirs...` pattern):
/// the op signals `started` and blocks on its channel until the test sends
/// on it; its async side waits 30 s, so the worker stays ALIVE inside its
/// budget (leased, never quarantined).
fn park_stage_worker(
    key: PathBuf,
    started: Arc<AtomicBool>,
) -> (tokio::task::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = sbx_io::run_isolated(key, IoKind::Stage, Duration::from_secs(30), move || {
            started.store(true, Ordering::SeqCst);
            let _ = rx.recv(); // parked until the test releases it
        })
        .await;
    });
    (task, tx)
}

/// Saturate the Stage pool with parked workers (`MAX_PER_KEY` per key) and
/// return the release handles.
async fn saturate_stage_pool() -> Vec<(tokio::task::JoinHandle<()>, std::sync::mpsc::Sender<()>)> {
    let mut parked = Vec::new();
    let keys = sbx_io::MAX_STAGE_IN_FLIGHT / sbx_io::MAX_PER_KEY;
    for i in 0..keys {
        let k = io_key(&format!("parked-{i}"));
        for _ in 0..sbx_io::MAX_PER_KEY {
            let started = Arc::new(AtomicBool::new(false));
            let (task, tx) = park_stage_worker(k.clone(), Arc::clone(&started));
            assert!(
                test_hook::wait_until(SETTLE, || started.load(Ordering::SeqCst)).await,
                "the parked worker entered its op"
            );
            parked.push((task, tx));
        }
    }
    assert_eq!(
        sbx_io::live_workers(IoKind::Stage),
        sbx_io::MAX_STAGE_IN_FLIGHT,
        "the Stage pool is saturated"
    );
    parked
}

/// Release every parked worker and wait for the pool to drain.
async fn drain(parked: Vec<(tokio::task::JoinHandle<()>, std::sync::mpsc::Sender<()>)>) {
    for (task, tx) in parked {
        let _ = tx.send(());
        let _ = task.await;
    }
    assert!(
        test_hook::wait_until(SETTLE, || sbx_io::live_workers(IoKind::Stage) == 0).await,
        "the Stage pool drained"
    );
}

/// Bug-sweep: a budget spent on the slot wait is REFUSED, never dispatched.
/// The Stage pool is saturated by parked workers; ONE slot is freed while
/// the dispatch under test is still inside its 30 ms slot wait, so its
/// acquire succeeds with a sliver of budget left. Before the floor that
/// sliver went into `run_leased`: a worker spawned under `timeout(≈0)` --
/// a spurious `TimedOut`, a QUARANTINED key and backoff growth while the op
/// was about to run. Now: retryable `Saturated`, the op never runs, the key
/// is never leased (so never quarantined).
#[tokio::test]
async fn a_budget_spent_on_the_slot_wait_is_refused_without_a_worker_or_a_quarantine() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let parked = saturate_stage_pool().await;

    let key = io_key("floor");
    let ran = Arc::new(AtomicBool::new(false));
    let ran_in_op = Arc::clone(&ran);
    let dispatch_key = key.clone();
    let dispatch = tokio::spawn(async move {
        sbx_io::run_isolated(
            dispatch_key,
            IoKind::Stage,
            Duration::from_millis(30),
            move || {
                ran_in_op.store(true, Ordering::SeqCst);
            },
        )
        .await
    });
    // Free ONE slot while the dispatch is still waiting for the pool: the
    // acquire succeeds with far less than the dispatch floor left.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let _ = parked[0].1.send(());
    let out = dispatch.await.unwrap();
    assert_eq!(
        out.as_ref().err(),
        Some(&sbx_io::IsolatedError::Refused(sbx_io::Refusal::Saturated)),
        "refused, nothing dispatched: {out:?}"
    );
    assert!(!ran.load(Ordering::SeqCst), "the op never ran");
    assert!(
        sbx_io::refusal_for(&key).is_none(),
        "the key was never leased, let alone quarantined"
    );
    let (reason, msg) = sbx_io::IsolatedError::Refused(sbx_io::Refusal::Saturated).pending(
        IoKind::Stage,
        "staging",
        &key,
    );
    assert_eq!(
        reason, "SandboxStageIOBusy",
        "the retryable busy shape, not a quarantine"
    );
    assert!(msg.contains("staging") && msg.contains("nothing dispatched"));

    drain(parked).await;
}

/// The floor on a FREE pool (timing-free): a step budget below the floor
/// never dispatches even though the slot is granted at once.
#[tokio::test]
async fn a_budget_below_the_dispatch_floor_never_dispatches() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    assert!(
        test_hook::wait_until(SETTLE, || sbx_io::live_workers(IoKind::Stage) == 0).await,
        "prior stage workers must finish teardown before floor check"
    );
    assert!(sbx_io::MIN_DISPATCH_BUDGET > Duration::from_millis(30));
    let key = io_key("short");
    let ran = Arc::new(AtomicBool::new(false));
    let ran_in_op = Arc::clone(&ran);
    let out = sbx_io::run_isolated(
        key.clone(),
        IoKind::Stage,
        Duration::from_millis(30),
        move || {
            ran_in_op.store(true, Ordering::SeqCst);
        },
    )
    .await;
    assert_eq!(
        out.as_ref().err(),
        Some(&sbx_io::IsolatedError::Refused(sbx_io::Refusal::Saturated)),
        "nothing dispatched: {out:?}"
    );
    assert!(!ran.load(Ordering::SeqCst), "the op never ran");
    assert!(sbx_io::refusal_for(&key).is_none(), "no lease left behind");
    assert_eq!(sbx_io::live_workers(IoKind::Stage), 0, "no worker spawned");
}
