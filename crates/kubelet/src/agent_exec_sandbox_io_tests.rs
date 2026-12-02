//! Q63 long-run review: the hardened attempt under a WEDGED workspace.
//! The hang is injected through the isolated executor's test gate -- a
//! worker parked BEFORE its op, never a real NFS stall -- with the step
//! wait set to a few ms, so every case is deterministic and bounded: a
//! timed-out step is a Pending outcome with nothing left behind (no
//! broker, no sockets, no attempt dirs, no duplicate status write), the
//! key is quarantined while the worker lives, and the step resumes the
//! moment it returns. Split off `agent_exec_sandbox_tests.rs` (file size).
#![cfg(test)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{watch, Mutex};

use crate::agent_exec::status::fake::{fake_agent_api, FakeAgentApi, Live};
use crate::agent_exec::Written;
use crate::agent_exec_sandbox::transient_workspace_pending;
use crate::agent_exec_sandbox::try_hardened;
use crate::agent_exec_sandbox_tests::{gate_cfg, gate_record, view};
use crate::agent_objects as objs;
use crate::agent_sandbox_plan::workspace::isolated::{self as sbx_io, test_hook};
use crate::agent_sandbox_plan::{attempt_dir, attempt_id};

/// Short bound: the shape is under test, not its size. Wide enough (2 s)
/// to survive parallel-test CPU contention on a busy host: the budget is
/// both the wedge-expiry timeout and the live success-path budget, and a
/// 300 ms budget flaked as `WorkspaceIOTimeout` under load (trial-closure
/// r3, 2026-12-03).
const WAIT: Duration = Duration::from_millis(2000);
/// How long a case waits for a deterministic event (a worker entering its
/// gate, a key being released); a regression fails instead of hanging.
const SETTLE: Duration = Duration::from_secs(5);

/// The node-local workspace of `ag-1` -- the isolation key of the whole
/// workspace section (the stage, then the policy write, the chmod walk +
/// verify and the audit read).
fn ws_key(data: &Path) -> PathBuf {
    crate::agent_exec::workspace::workspace_dir(data, "ag-1").expect("ag-1 is a valid name")
}

/// The attempt dir of `ag-1` -- the key of the per-attempt staging, and
/// the identity the engine/broker sockets derive from.
fn stage_key(data: &Path) -> PathBuf {
    attempt_dir(data, &attempt_id(&view()))
}

/// A fresh data dir + a healthy fake apiserver serving the Pending Agent.
struct Harness {
    data: PathBuf,
    api: FakeAgentApi,
    written: Written,
}

async fn harness(tag: &str) -> Harness {
    let data = std::env::temp_dir().join(format!("init-pro-sbx-io-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", &view().uid, objs::PHASE_PENDING)),
        ..Live::default()
    })
    .await;
    Harness {
        data,
        api,
        written: Arc::new(Mutex::new(BTreeMap::new())),
    }
}

/// One `try_hardened` call to completion under the short step wait.
async fn run(h: &Harness) -> Option<(&'static str, Value)> {
    let client = h.api.client();
    let mut cfg = gate_cfg(&h.data);
    cfg.sandbox_io_wait = WAIT;
    let written = h.written.clone();
    let record = gate_record();
    let (_keep, mut keep_going) = watch::channel(true);
    tokio::time::timeout(
        SETTLE,
        try_hardened(&client, &cfg, &written, &record, &mut keep_going),
    )
    .await
    .expect("the attempt is bounded")
}

/// `Some((phase, reason))` of a Pending outcome -- the fail-closed shape
/// every I/O timeout/refusal must take (never Failed, never `None`).
fn pending_reason(out: Option<(&'static str, Value)>) -> (&'static str, String) {
    let (phase, cond) = out.expect("an I/O bound is always an observable outcome");
    assert_eq!(
        phase,
        objs::PHASE_PENDING,
        "retryable, not terminal: {cond}"
    );
    assert_eq!(cond["type"], objs::COND_READY);
    assert_eq!(cond["status"], "False");
    (
        phase,
        cond["reason"].as_str().unwrap_or_default().to_string(),
    )
}

/// Every `*.sock` under `dir` (recursively; the broker and engine sockets
/// live in their own subdirs, which `revoke` / teardown may leave behind).
fn sockets_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "sock") {
                found.push(p);
            }
        }
    }
    found
}

/// Nothing of an attempt exists under `data`: no attempt dirs, no broker
/// socket, no engine socket (the parent dirs may stay -- teardown removes
/// the attempt dir only once empty, H4).
fn assert_nothing_started(data: &Path) {
    assert!(
        !attempt_dir(data, &attempt_id(&view())).exists(),
        "no attempt dirs"
    );
    assert!(
        sockets_under(&data.join("run")).is_empty(),
        "no broker/engine socket"
    );
}

/// THE regression (before the Running write): the FIRST workspace worker of
/// the key parks on the wedged workspace. Second-round review (H1/M1): that
/// is the STAGE's scaffold worker (`agent_exec::workspace::stage_workspace`
/// leases the key first; a node-local workspace is keyed by its own dir,
/// so `ws_key` is still the observable) -- the policy write, the chmod walk
/// and the audit read behind it lease the same key and are never reached.
/// The attempt is Pending `WorkspaceIOTimeout` with NOTHING started -- no
/// status write, no broker, no attempt dirs -- the key is quarantined, so
/// the loop's next attempt is refused (`WorkspaceIOBusy`) by the stage's
/// acquire without a second worker touching the path, and the step resumes
/// exactly when the worker returns.
#[tokio::test]
async fn a_hung_policy_write_is_pending_with_nothing_started_and_quarantines_the_workspace() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let h = harness("policy").await;
    let ws = ws_key(&h.data);
    let gate = test_hook::arm(&ws);

    let (_, reason) = pending_reason(run(&h).await);
    assert_eq!(reason, "WorkspaceIOTimeout");
    assert!(
        h.api.live().await.patches.is_empty(),
        "no Running write before a completed workspace section"
    );
    assert_nothing_started(&h.data);
    assert!(
        test_hook::wait_until(SETTLE, || gate.entered() == 1).await,
        "the worker is parked in its gate"
    );
    assert!(
        sbx_io::refusal_for(&ws).is_some(),
        "the workspace key is quarantined"
    );

    // The loop's retry while the worker is still parked: refused at once.
    let (_, reason) = pending_reason(run(&h).await);
    assert_eq!(reason, "WorkspaceIOBusy");
    assert_eq!(
        gate.entered(),
        1,
        "no second worker was sent into the wedged workspace"
    );
    assert!(
        h.api.live().await.patches.is_empty(),
        "still no status write"
    );
    assert_nothing_started(&h.data);

    // The worker returns: the key is released and the step resumes.
    gate.release();
    assert!(
        test_hook::wait_until(SETTLE, || sbx_io::refusal_for(&ws).is_none()).await,
        "a returned worker releases its key"
    );
    let (phase, cond) = run(&h)
        .await
        .expect("the attempt proceeds past the workspace section");
    assert_eq!(
        h.api.live().await.patches.len(),
        1,
        "exactly the Running write went out once the workspace answered"
    );
    assert_eq!(
        cond["reason"], "SandboxSpawnFailed",
        "then fails closed at the absent runner"
    );
    assert_ne!(phase, objs::PHASE_PENDING);
    assert_nothing_started(&h.data);
    let _ = std::fs::remove_dir_all(&h.data);
}

/// THE regression (after the Running write): the per-attempt staging parks.
/// The SAME bounded teardown as every pre-session failure runs -- the
/// broker (credentials) is revoked, the engine socket and the attempt dirs
/// go -- and the attempt stays Pending `SandboxStageIOTimeout`; the attempt
/// identity is quarantined, so the next attempt of the same object is
/// refused BEFORE its Running write (no second broker) until the worker
/// returns.
#[tokio::test]
async fn a_hung_staging_after_the_running_write_is_pending_and_releases_the_identity() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let h = harness("staging").await;
    let stage = stage_key(&h.data);
    let gate = test_hook::arm(&stage);

    let (_, reason) = pending_reason(run(&h).await);
    assert_eq!(reason, "SandboxStageIOTimeout");
    let live = h.api.live().await;
    assert_eq!(live.patches.len(), 1, "exactly the confirmed Running write");
    assert_eq!(
        objs::phase_of(live.object.as_ref().unwrap()),
        objs::PHASE_RUNNING
    );
    assert_nothing_started(&h.data); // the broker was revoked and unlinked
    assert!(
        test_hook::wait_until(SETTLE, || gate.entered() == 1).await,
        "the staging worker is parked in its gate"
    );
    assert!(
        sbx_io::refusal_for(&stage).is_some(),
        "the attempt identity is quarantined"
    );

    // The retry: refused before the Running write -- no second broker.
    let (_, reason) = pending_reason(run(&h).await);
    assert_eq!(reason, "SandboxStageIOBusy");
    assert_eq!(
        h.api.live().await.patches.len(),
        1,
        "no second Running write"
    );
    assert_eq!(gate.entered(), 1, "no second staging worker");
    assert_nothing_started(&h.data);

    // The worker returns (its staging fails at the absent runner): the
    // identity is released and the next attempt proceeds to its own write.
    gate.release();
    assert!(
        test_hook::wait_until(SETTLE, || sbx_io::refusal_for(&stage).is_none()).await,
        "a returned staging worker releases the identity"
    );
    let (phase, cond) = run(&h).await.expect("the attempt proceeds");
    assert_eq!(
        cond["reason"], "SandboxSpawnFailed",
        "the staging step was dispatched again"
    );
    // The status still says Running at the apiserver, so the fenced write
    // is deduped by the confirmed-body cache (no second PATCH).
    assert_eq!(
        h.api.live().await.patches.len(),
        1,
        "the Running write deduped, not repeated"
    );
    assert_ne!(phase, objs::PHASE_PENDING);
    assert_nothing_started(&h.data); // incl. anything the late worker left behind
    let _ = std::fs::remove_dir_all(&h.data);
}

/// A policy write that COMPLETES with an error is terminal (`PolicyWriteFailed`,
/// never Pending) and quarantines nothing: the worker returned.
#[tokio::test]
async fn a_failed_policy_write_is_terminal_and_leaves_no_quarantine() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let h = harness("policy-fail").await;
    let ws = ws_key(&h.data);
    std::fs::create_dir_all(ws.join(".init-pro").join("policy.json")).unwrap(); // a planted dir

    let (phase, cond) = run(&h).await.expect("an observable outcome");
    assert_eq!(phase, objs::PHASE_FAILED);
    assert_eq!(cond["reason"], "PolicyWriteFailed");
    assert!(h.api.live().await.patches.is_empty(), "no Running write");
    assert!(
        sbx_io::refusal_for(&ws).is_none(),
        "a returned worker holds no lease"
    );
    assert_nothing_started(&h.data);
    let _ = std::fs::remove_dir_all(&h.data);
}

/// The POST-STAGE workspace verdict (policy write, chmod walk + verify)
/// is the stage's own `is_transient_io`: ESTALE/EIO/TimedOut through the
/// mount -> Pending `WorkspaceIOTransient` naming the step (a terminal
/// Failed could never be undone by the healed server); a deterministic
/// EACCES/EROFS/ENOENT keeps the caller's terminal shape (`None`).
#[test]
fn post_stage_workspace_errors_split_transient_from_deterministic() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    use std::io::ErrorKind;

    for e in [
        std::io::Error::from_raw_os_error(116), // ESTALE
        std::io::Error::from_raw_os_error(5),   // EIO
        std::io::Error::new(ErrorKind::TimedOut, "mount probe"),
    ] {
        let (phase, cond) = transient_workspace_pending("workspace chmod walk", &e)
            .expect("a stale mount is retryable after the stage too");
        assert_eq!(phase, objs::PHASE_PENDING);
        assert_eq!(cond["type"], objs::COND_READY);
        assert_eq!(cond["status"], "False");
        assert_eq!(cond["reason"], "WorkspaceIOTransient");
        let msg = cond["message"].as_str().unwrap_or_default();
        assert!(msg.starts_with("workspace chmod walk: "), "{msg}");
        assert!(msg.contains(&e.to_string()), "{msg}");
    }
    for e in [
        std::io::Error::from_raw_os_error(13), // EACCES
        std::io::Error::from_raw_os_error(30), // EROFS
        std::io::Error::from_raw_os_error(2),  // ENOENT
        std::io::Error::new(ErrorKind::PermissionDenied, "policy.json"),
    ] {
        assert!(
            transient_workspace_pending("workspace open", &e).is_none(),
            "{e} is deterministic: the caller keeps its terminal shape"
        );
    }
}
