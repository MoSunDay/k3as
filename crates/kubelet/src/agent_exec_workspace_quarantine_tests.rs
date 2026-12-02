//! The hang / killed-helper cases of the workspace STAGE
//! (`agent_exec_workspace.rs`) and the verdict classes they pin: a root
//! step that does not return (gate-driven: the first worker of the key
//! parks before its op), a `mount.nfs` killed at its budget, the sibling
//! that waited on the root lock while the root was quarantined, and the
//! transient-vs-deterministic / helper-timeout classifiers -- the latter
//! pinned against the REAL failure line `nfs_mount` produces.

use std::path::Path;
use std::time::Duration;

use super::test_util::{fake_mount, phase_of, recorded, temp_dir, valid_plan, SETTLE, WAIT};
use super::*;
use crate::agent_sandbox_plan::workspace::isolated::test_hook;
use crate::nfs_mount;

/// Transient (ESTALE/EIO/timeouts: a retry heals them) vs deterministic
/// (EACCES, ENOENT, EROFS: terminal) -- by errno and by mount helper text.
#[test]
fn verdict_classification_separates_transient_from_deterministic() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    for errno in [5, 11, 16, 110, 116] {
        assert!(
            is_transient_io(&io::Error::from_raw_os_error(errno)),
            "errno {errno}"
        );
    }
    for errno in [2, 13, 20, 30] {
        assert!(
            !is_transient_io(&io::Error::from_raw_os_error(errno)),
            "errno {errno}"
        );
    }
    assert!(is_transient_io(&io::Error::new(
        io::ErrorKind::TimedOut,
        "t"
    )));
    assert!(is_transient_mount_error("mount.nfs: Stale file handle"));
    assert!(is_transient_mount_error("mount: /x: Input/output error"));
    assert!(!is_transient_mount_error(
        "mount.nfs: access denied by server"
    ));
    assert!(!is_transient_mount_error(
        "mount.nfs: No such file or directory"
    ));
}

/// The outcome mapping: a transient verdict is Pending under its own
/// reason, a deterministic one Failed under the historical shape, and an
/// isolated refusal Pending under the workspace busy/timeout shape.
#[test]
fn stage_errors_map_to_exactly_one_outcome_each() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    let k = Path::new("/k");
    assert_eq!(
        phase_of(
            StageError::Transient {
                reason: "WorkspaceIOTransient",
                msg: "stale".into()
            }
            .pending(k)
        ),
        (objs::PHASE_PENDING, "WorkspaceIOTransient".to_string())
    );
    assert_eq!(
        phase_of(mount_failed("bad export").pending(k)),
        (objs::PHASE_FAILED, "WorkspaceMountFailed".to_string())
    );
    assert_eq!(
        phase_of(StageError::Isolated(IsolatedError::Refused(sbx_io::Refusal::Busy)).pending(k)),
        (objs::PHASE_PENDING, "WorkspaceIOBusy".to_string())
    );
    assert_eq!(
        phase_of(StageError::Isolated(IsolatedError::TimedOut(WAIT)).pending(k)),
        (objs::PHASE_PENDING, "WorkspaceIOTimeout".to_string())
    );
}

/// The helper-timeout verdict is a shape of its own: the transient SERVER
/// texts never match it, and a bad export / permission never matches it.
#[test]
fn helper_timeouts_are_recognized_by_their_own_shape() {
    let _io_serial = crate::io_test_serial::gate().blocking_lock();
    assert!(is_helper_timeout_error(
        "/x/mount.nfs: /x/mount.nfs did not finish within 30s (killed)"
    ));
    assert!(is_helper_timeout_error(
        "umount -l did not answer within 3s (killed)"
    ));
    assert!(!is_helper_timeout_error("mount.nfs: Stale file handle"));
    assert!(!is_helper_timeout_error(
        "mount.nfs: access denied by server"
    ));
    // A killed helper is NOT one of the transient server texts -- which is
    // exactly why it used to be classified terminal.
    assert!(!is_transient_mount_error(
        "/x/mount.nfs: /x/mount.nfs did not finish within 30s (killed)"
    ));
}

/// The classifier is pinned to the REAL line: a `mount.nfs` that is killed
/// at its budget reports "... did not finish within <budget> (killed)" --
/// not a spawn failure, not a transient server text -- through the very
/// function the stage's mount retry loop calls (`nfs_mount::mount_nfs_within`
/// is the test seam under `mount_nfs`). A wording drift in `nfs_mount`
/// fails here instead of silently un-quarantining a killed helper's root.
#[tokio::test]
async fn the_real_helper_timeout_line_is_classified_as_a_helper_timeout() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let bin = fake_mount("real-helper-timeout", "exec sleep 30");
    let dir = temp_dir("real-helper-timeout-dir");
    let started = std::time::Instant::now();
    let line = nfs_mount::mount_nfs_within(
        &bin,
        "10.0.0.4:2049",
        "/agent",
        &dir,
        Duration::from_millis(300),
    )
    .await
    .expect_err("the helper is killed at its budget");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "killed at the budget, not waited out"
    );
    assert!(line.contains("did not finish within"), "{line}");
    assert!(line.contains("(killed)"), "{line}");
    assert!(
        !line.contains("spawn "),
        "a killed helper is not a spawn failure: {line}"
    );
    assert!(is_helper_timeout_error(&line), "{line}");
    assert!(
        !is_transient_mount_error(&line),
        "the helper timeout is not a server-settling text: {line}"
    );
    // `recorded` keeps one line per argv word (`-o`, opts, source, dir).
    assert_eq!(recorded(&bin).len(), 4, "the helper ran once");
    let _ = std::fs::remove_dir_all(&dir);
}

/// THE regression: a root step that hangs (gate-driven: the FIRST worker
/// of the key parks before its op) is a Pending `WorkspaceIOTimeout` with
/// its key -- the MOUNT ROOT -- quarantined, so the next stage of ANY
/// Agent on that root is refused at once (`WorkspaceIOBusy`) without a
/// second worker or a mount.nfs call, and resumes when the worker returns.
#[tokio::test]
async fn a_hung_root_step_quarantines_the_mount_root() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("nfs-hang");
    let bin = fake_mount("nfs-hang", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.3:2049"), "/agent/sub", "ag-1");
    let gate = test_hook::arm(&plan.key);
    let out = stage_workspace(&plan, &bin, Duration::from_millis(80))
        .await
        .expect_err("the hung step times out");
    assert!(
        matches!(out, StageError::Isolated(IsolatedError::TimedOut(_))),
        "{out:?}"
    );
    assert_eq!(
        phase_of(out.pending(&plan.key)),
        (objs::PHASE_PENDING, "WorkspaceIOTimeout".to_string())
    );
    assert!(
        test_hook::wait_until(SETTLE, || gate.entered() >= 1).await,
        "a worker of the root is parked"
    );
    assert!(
        sbx_io::refusal_for(&plan.key).is_some(),
        "the ROOT is quarantined"
    );
    // A sibling Agent on the same root: refused at once, no mount.nfs call.
    let sibling = valid_plan(&data, Some("10.0.0.3:2049"), "/agent/sub", "ag-2");
    assert_eq!(sibling.key, plan.key);
    let mounts_before = recorded(&bin).len();
    let out = stage_workspace(&sibling, &bin, Duration::from_secs(5))
        .await
        .expect_err("refused");
    assert_eq!(
        out,
        StageError::Isolated(IsolatedError::Refused(sbx_io::Refusal::Busy))
    );
    assert_eq!(
        recorded(&bin).len(),
        mounts_before,
        "no second worker touched the root"
    );
    assert_eq!(
        phase_of(out.pending(&sibling.key)),
        (objs::PHASE_PENDING, "WorkspaceIOBusy".to_string())
    );
    // The worker returns -> the root is released -> the stage resumes.
    gate.release();
    assert!(
        test_hook::wait_until(SETTLE, || sbx_io::refusal_for(&plan.key).is_none()).await,
        "a returned worker releases the root"
    );
    let staged = stage_workspace(&sibling, &bin, Duration::from_secs(5))
        .await
        .expect("the stage resumes");
    assert!(staged.host.join("skills").is_dir());
    let _ = std::fs::remove_dir_all(&data);
}

/// A helper that does not answer within the stage budget is a RETRYABLE
/// `WorkspaceIOTimeout` (never a terminal `WorkspaceMountFailed`) AND its
/// root is QUARANTINED: the killed helper's kernel mount RPC may still be
/// settling, so the next stage of any Agent on that root is refused at once
/// (`WorkspaceIOBusy`) instead of mounting into it. The helper-timeout text
/// is recognized separately from the transient server verdicts.
#[tokio::test]
async fn a_killed_mount_helper_is_transient_and_quarantines_the_root() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("helper-timeout");
    let bin = fake_mount("helper-timeout", "sleep 30");
    let plan = valid_plan(&data, Some("10.0.0.4:2049"), "/agent/ag-1", "ag-1");
    let out = stage_workspace(&plan, &bin, Duration::from_millis(300))
        .await
        .expect_err("the helper is killed at the stage budget");
    assert_eq!(
        phase_of(out.pending(&plan.key)),
        (objs::PHASE_PENDING, "WorkspaceIOTimeout".to_string())
    );
    assert!(
        sbx_io::refusal_for(&plan.key).is_some(),
        "the root is quarantined after the helper was killed"
    );
    // A sibling Agent on the same root is refused at once.
    let sibling = valid_plan(&data, Some("10.0.0.4:2049"), "/agent/ag-2", "ag-2");
    let out = stage_workspace(&sibling, &bin, Duration::from_secs(1))
        .await
        .expect_err("refused while quarantined");
    assert_eq!(
        out,
        StageError::Isolated(IsolatedError::Refused(sbx_io::Refusal::Busy))
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// The post-lock re-check: the per-key cap lets a sibling lease the SAME
/// root while the holder owns the root lock, so the sibling's lease
/// PREDATES the holder's quarantine. When the holder's step then expires
/// (its worker quarantines the root and drops the lock), the sibling -- now
/// under the lock -- must refuse `Busy` instead of mkdir/probing through
/// the root the hung worker may still be inside. No helper, no second
/// worker; the root resumes once the parked worker returns.
#[tokio::test]
async fn a_sibling_waiting_on_the_root_lock_is_refused_once_the_root_is_quarantined() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("sibling-lock");
    let bin = fake_mount("sibling-lock", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.5:2049"), "/agent/ag-1", "ag-1");
    let sibling = valid_plan(&data, Some("10.0.0.5:2049"), "/agent/ag-2", "ag-2");
    assert_eq!(sibling.key, plan.key, "one root, one key");
    let gate = test_hook::arm(&plan.key);
    // The holder: its FIRST worker (the root mkdir) parks at the gate.
    let holder = tokio::spawn({
        let (plan, bin) = (plan.clone(), bin.clone());
        async move { stage_workspace(&plan, &bin, Duration::from_millis(1000)).await }
    });
    assert!(
        test_hook::wait_until(SETTLE, || gate.entered() >= 1).await,
        "the holder's worker is parked under the root lock"
    );
    // The sibling: leases the key (second worker of the key), then waits
    // on the root lock the holder holds.
    let waiter = tokio::spawn({
        let (plan, bin) = (sibling.clone(), bin.clone());
        async move { stage_workspace(&plan, &bin, Duration::from_secs(4)).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !waiter.is_finished(),
        "the sibling is parked on the root lock"
    );
    assert!(recorded(&bin).is_empty(), "no helper ran yet");
    // The holder's budget expires: its worker is quarantined, the lock
    // goes to the sibling, which re-checks the fence BEFORE any root I/O.
    let out = holder.await.unwrap().expect_err("the hung step times out");
    assert!(
        matches!(out, StageError::Isolated(IsolatedError::TimedOut(_))),
        "{out:?}"
    );
    assert!(
        sbx_io::refusal_for(&plan.key).is_some(),
        "the root is quarantined"
    );
    let out = waiter.await.unwrap().expect_err("refused under the lock");
    assert_eq!(
        out,
        StageError::Isolated(IsolatedError::Refused(sbx_io::Refusal::Busy)),
        "the sibling re-checks the quarantine after acquiring the lock"
    );
    assert_eq!(
        phase_of(out.pending(&sibling.key)),
        (objs::PHASE_PENDING, "WorkspaceIOBusy".to_string())
    );
    assert!(
        recorded(&bin).is_empty(),
        "no mount.nfs through the fenced root"
    );
    assert!(!sibling.host.exists(), "no scaffold below the fenced root");
    // The parked worker returns -> the root is released -> the stage resumes.
    gate.release();
    assert!(
        test_hook::wait_until(SETTLE, || sbx_io::refusal_for(&plan.key).is_none()).await,
        "a returned worker releases the root"
    );
    let staged = stage_workspace(&sibling, &bin, Duration::from_secs(5))
        .await
        .expect("the stage resumes");
    assert!(staged.host.join("skills").is_dir());
    // One mount.nfs = four argv words in `recorded`.
    assert_eq!(
        recorded(&bin).len(),
        4,
        "exactly one mount, after the fence lifted"
    );
    let _ = std::fs::remove_dir_all(&data);
}
