//! The TEARDOWN plane of one hardened attempt (T7.7/Q63; split off
//! `agent_exec_sandbox.rs` for the file-size budget): the attempt handle
//! -- [`Attempt`]: engine child, broker, identity paths -- with its
//! kill-on-drop backstop (H6/C14), the bounded end-to-end teardown (H1/C5:
//! drain, Bye, reap; L3: the isolated socket/dir release) and the budget
//! value. Pure-functional: [`teardown`] returns its [`TeardownReport`] as
//! a value; nothing here is mutated beyond the handle it is handed.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;

use engine_client::{EngineClient, RunStream};

use crate::agent_broker::BrokerHandle;
use crate::agent_sandbox::remove_attempt_dirs;
use crate::agent_sandbox_plan::attempt_dir;
use crate::agent_sandbox_plan::workspace::isolated::{self as sbx_io, IoKind};
use crate::engine::launch;

/// Teardown grace before the reap SIGKILL last resort (pump.rs parity).
pub(super) const REAP_GRACE: Duration = Duration::from_secs(5);
/// Drain budget for the post-signal Exited/Bye frames (best-effort).
pub(super) const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// Budget for the fresh-connection Bye below (bounded so a wedged engine
/// cannot stall teardown; the reap SIGKILL remains the backstop).
pub(super) const BYE_GRACE: Duration = Duration::from_secs(1);
/// Bound of the drop-path reap (H6/C14): SIGKILL is already delivered when
/// the bound expires, so an unreaped engine is init's, never a leak.
pub(super) const DROP_REAP_GRACE: Duration = Duration::from_secs(2);
/// Bound of the teardown's filesystem work (L3): the socket unlink and the
/// attempt-dir removal, ONE isolated step under the attempt key. Local
/// disk, so a healthy removal answers in milliseconds; past the bound the
/// worker is quarantined under the attempt identity (never a wedged
/// teardown) and the next attempt's staging owns the leftover dirs.
pub(super) const TEARDOWN_IO_GRACE: Duration = Duration::from_secs(5);

/// H1 (C5): every wait of [`teardown`] in one value, so the end-to-end
/// bound is explicit (drain + 2x bye + reap + io) and a test can shrink
/// it. Production callers pass [`TEARDOWN_BUDGET`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TeardownBudget {
    /// Signal + Shutdown + the Exited/Bye drain share ONE budget: a
    /// deadline checked between frames could never bound one wedged read.
    pub(super) drain: Duration,
    /// The fresh-connection Bye (the connect and the reply, each).
    pub(super) bye: Duration,
    /// Reap wait before the SIGKILL last resort (pump.rs parity).
    pub(super) reap: Duration,
    /// The isolated socket unlink + attempt-dir removal (L3).
    pub(super) io: Duration,
}

pub(super) const TEARDOWN_BUDGET: TeardownBudget = TeardownBudget {
    drain: DRAIN_GRACE,
    bye: BYE_GRACE,
    reap: REAP_GRACE,
    io: TEARDOWN_IO_GRACE,
};

/// What one [`teardown`] observed. Returned as a value (not only logged)
/// so the bounded-wait contract (H1/C5) and the dir removal (H4/C14) are
/// testable; production callers let it drop.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TeardownReport {
    /// The stream phase hit `budget.drain`: a wedged engine. The reap
    /// SIGKILL (and the stdin parent tie, H6) remain the backstop.
    pub(super) drain_timed_out: bool,
    /// The engine process was waited on by us (`false`: left to init).
    pub(super) reaped: bool,
    /// The per-attempt dirs are gone (H4).
    pub(super) dirs_removed: bool,
}

/// What one attempt spawned: torn down on EVERY exit path (AS4).
pub(super) struct Attempt {
    pub(super) id: String,
    pub(super) socket: PathBuf,
    /// Node data dir (H4/C14: locates the per-attempt dirs to remove).
    pub(super) data_dir: PathBuf,
    /// The engine process WITH its stdin pipe (`launch::spawn_engine`):
    /// the pipe's write end is the engine's parent tie (H6/C14) -- closing
    /// it (the drop below) makes the engine exit even if the kill is missed.
    pub(super) child: Option<Child>,
    pub(super) broker: Option<BrokerHandle>,
}

/// H6/C14: a dropped `Attempt` never leaves an engine behind. Every normal
/// path runs [`teardown`], which `take()`s the child, so this only fires
/// on a panic or a cancelled task: SIGKILL + bounded reap, then the socket
/// and the per-attempt dirs (H4). The broker revokes through its own Drop.
///
/// L3 (third-round review): the cleanup takes the SAME Stage lease as the
/// staging/teardown worker -- there is no lease-less `remove_dir_all`. A
/// Drop may land on a runtime worker (the cancelled task's frame, an
/// unwinding panic) and cannot await, so the lease is tried ONCE,
/// synchronously ([`sbx_io::try_acquire_exclusive`]): a Busy key -- the
/// staging worker of THIS attempt is still live or quarantined -- skips the
/// removal and leaves the dirs to the next safe retry (the next attempt's
/// idempotent `prepare_sandbox_dirs`) or the boot sweep. Only a free key
/// gets a detached cleaner, and the lease travels with it: the key is
/// released exactly when the removal returns. The thread is detached, not
/// joined: a Drop cannot wait.
impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let reaped = launch::kill_and_reap(child, DROP_REAP_GRACE);
            tracing::warn!(target: "init-pro", attempt = %self.id, reaped,
                "T7.7 attempt dropped without teardown (C14); engine killed");
        }
        release_paths_leased(&self.socket, &self.data_dir, &self.id);
    }
}

/// The drop-path release UNDER THE ATTEMPT'S STAGE LEASE (L3): `true` when
/// a cleaner was dispatched/ran, `false` when the key was refused (Busy /
/// Contended / Saturated) and the paths were left untouched. The lease is
/// held by the cleaner until the removal returns; a failed thread spawn
/// runs the SAME closure inline under the same lease (the OS is already
/// out of threads, so the identity must not leak either).
pub(super) fn release_paths_leased(socket: &Path, data_dir: &Path, id: &str) -> bool {
    let key = attempt_dir(data_dir, id);
    let lease = match sbx_io::try_acquire_exclusive(key.clone(), IoKind::Stage) {
        Ok(lease) => lease,
        Err(refusal) => {
            tracing::debug!(target: "init-pro", attempt = %id, key = %key.display(),
                refusal = ?refusal,
                "T7.7 drop-path release skipped; the attempt key is live/quarantined or the \
                pool is full -- the dirs stay for the next safe retry (C14/L3)");
            return false;
        }
    };
    let paths = (socket.to_path_buf(), data_dir.to_path_buf(), id.to_string());
    let worker_paths = paths.clone();
    let worker_lease = Arc::clone(&lease);
    let spawned = std::thread::Builder::new()
        .name("init-pro-sbx-release".to_string())
        .spawn(move || {
            let removed = release_paths(&worker_paths.0, &worker_paths.1, &worker_paths.2);
            drop(worker_lease); // the key frees exactly when the removal returned
            removed
        });
    match spawned {
        Ok(_) => {
            drop(lease); // the worker's Arc keeps the key; this one is the async side's
            true
        }
        Err(e) => {
            tracing::debug!(target: "init-pro", attempt = %paths.2, error = %e,
                "T7.7 drop-path cleaner thread not spawnable; releasing inline under the \
                same lease (L3)");
            let removed = release_paths(&paths.0, &paths.1, &paths.2);
            drop(lease);
            removed
        }
    }
}

pub(super) fn release_paths(socket: &Path, data_dir: &Path, id: &str) -> bool {
    let _ = std::fs::remove_file(socket);
    remove_attempt_dirs(data_dir, id)
}

/// The one shared teardown (AS4). With a live stream and `kill`: signal
/// 9, then Shutdown so the ENGINE runs its graceful stop —
/// `engine/src/session.rs` `stop()` = child.kill + wait + `cleanup()` →
/// `cgroup::remove` writes `cgroup.kill` (`nsrun/src/cgroup.rs`), killing
/// every attempt-cgroup descendant; a wedged engine surviving to the reap
/// SIGKILL still takes the container down via PR_SET_PDEATHSIG
/// (`nsrun/src/child.rs`). After a natural `Exited` the cgroup is already
/// cleaned but the engine CLOSES the session without draining our Shutdown
/// frame — a fresh-connection Shutdown (below) parks it into Bye + exit.
/// Then: reap, revoke the broker, unlink socket, remove the attempt dirs
/// (H4/C14).
///
/// Bounded end to end (C5/H1): `RunStream::next` has no read timeout, so
/// a deadline checked BETWEEN frames could never bound one wedged read.
/// The whole stream phase (Signal, Shutdown, Exited/Bye drain) shares one
/// `budget.drain` and the fresh-connection Bye is bounded by `budget.bye`;
/// the reap (`budget.reap`, then SIGKILL) stays the backstop; the socket +
/// dir release is ONE isolated step under `budget.io` (L3).
pub(super) async fn teardown(
    attempt: &mut Attempt,
    stream: Option<&mut RunStream>,
    kill: bool,
    budget: TeardownBudget,
) -> TeardownReport {
    let mut report = TeardownReport::default();
    if let Some(stream) = stream {
        let id = attempt.id.clone();
        let drain = async {
            if kill {
                let _ = stream.send_signal(&id, 9).await;
            }
            let _ = stream.send_shutdown().await;
            while let Ok(Some(_)) = stream.next().await {} // Exited/Bye tail until EOF
        };
        report.drain_timed_out = tokio::time::timeout(budget.drain, drain).await.is_err();
        if report.drain_timed_out {
            tracing::warn!(target: "init-pro", attempt = %attempt.id,
                "T7.7 teardown drain timed out (C5); the reap SIGKILL is the backstop");
        }
    } else if let Some(child) = attempt.child.as_mut() {
        // No session was ever established: no container to stop gently.
        let _ = child.kill();
    }
    // The run stream dies with its session: when the container exited
    // first (natural, or racing past our Signal 9), `engine/src/session.rs`
    // returns Continue WITHOUT draining our Shutdown frame and closes the
    // socket — the engine would park in its accept loop until the reap
    // SIGKILL a full REAP_GRACE later. Ask once more on a fresh connection
    // (`backend.rs` stop_sandbox_engine parity): a parked engine answers
    // Bye and exits; a busy one takes the request from its backlog.
    if let Some(child) = attempt.child.as_mut() {
        if child.try_wait().ok().flatten().is_none() {
            // C5/H1: the connect itself is bounded -- a wedged backlog must
            // not stall teardown either.
            if let Ok(Ok(client)) =
                tokio::time::timeout(budget.bye, EngineClient::connect(&attempt.socket)).await
            {
                let _ = tokio::time::timeout(budget.bye, client.shutdown()).await;
            }
        }
    }
    if let Some(mut child) = attempt.child.take() {
        // The blocking reap cannot be cancelled: it always runs to the
        // bounded wait + SIGKILL, whatever happens to this task.
        report.reaped = tokio::task::spawn_blocking(move || launch::reap(&mut child, budget.reap))
            .await
            .is_ok_and(|r| r.is_ok());
    }
    if let Some(broker) = attempt.broker.take() {
        broker.revoke().await;
    }
    // H4/C14: the engine (and with it the sandbox mount namespace) is gone
    // and the broker socket is revoked BEFORE the private rootfs/scratch go;
    // the workspace is a pinned per-address NFS root outside this tree, so
    // no umount is involved here.
    //
    // L3: the unlink + the removal are ONE isolated, bounded step under the
    // ATTEMPT key (Stage pool) -- never inline `std::fs` on the runtime
    // worker, and EXCLUSIVE (third-round review): a key with ANY live
    // worker (the staging worker of THIS attempt still parked, quarantined
    // or not) is refused at once, because the live worker owns the paths.
    // The cleanup is then left to the next attempt's staging
    // (`prepare_sandbox_dirs` is idempotent) or the boot sweep -- reported
    // as `dirs_removed = false`, never pretended away.
    let attempt_key = attempt_dir(&attempt.data_dir, &attempt.id);
    report.dirs_removed = release_isolated(&attempt_key, budget.io, attempt).await;
    if !report.dirs_removed {
        tracing::debug!(target: "init-pro", attempt = %attempt.id,
            "T7.7 attempt dirs not fully removed (C14/L3)");
    }
    report
}

/// The teardown's filesystem release as one isolated step (L3): `true`
/// when the attempt dir is gone; `false` on a refusal/expiry (logged at
/// debug, the next attempt owns the leftovers) or a partial removal.
/// EXCLUSIVE lease: it never runs beside a live worker of the same key.
pub(super) async fn release_isolated(key: &Path, wait: Duration, attempt: &Attempt) -> bool {
    let (socket, data_dir, id) = (
        attempt.socket.clone(),
        attempt.data_dir.clone(),
        attempt.id.clone(),
    );
    match sbx_io::run_isolated_exclusive(key.to_path_buf(), IoKind::Stage, wait, move || {
        release_paths(&socket, &data_dir, &id)
    })
    .await
    {
        Ok(removed) => removed,
        Err(e) => {
            tracing::debug!(target: "init-pro", attempt = %attempt.id, key = %key.display(),
                reason = ?e, "T7.7 attempt release not dispatched; the identity stays with \
                its live worker (L3)");
            false
        }
    }
}
