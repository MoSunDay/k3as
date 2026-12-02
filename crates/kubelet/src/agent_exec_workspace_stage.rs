//! The EXECUTING half of the Agent workspace stage, split out of
//! `agent_exec_workspace.rs` for the file-size budget: the one-lease /
//! one-budget [`stage_workspace`] section -- root mkdir, liveness probe,
//! (re)mount, scaffold -- with every `std::fs` step on its own detached
//! worker, the per-root (re)mount serialization and the helper bounds
//! (`mount.nfs` / `umount -l`, with their quarantine). The on-worker
//! filesystem steps live in `stage_fs`, the pure plans and the root-mount
//! decision in `plan`, the outcome classes in `verdict`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

use crate::agent_sandbox_plan::workspace::isolated::{self as sbx_io, IoKind};
use crate::nfs_mount;

use super::plan::{plan_root, validate_plan, NfsSource, RootPlan, WorkspacePlan};
use super::stage_fs::{ensure_root, mounts_text, prepare_failed, scaffold};
use super::verdict::{
    is_helper_timeout_error, is_transient_mount_error, mount_failed, StageError, StagedWorkspace,
};

const UMOUNT_BIN: &str = "umount";
/// How long one stage keeps retrying `mount.nfs` before classifying the
/// last error (bounded; the target is the boot-time export root, so the
/// first try normally wins) -- always inside the stage budget.
const MOUNT_WAIT: Duration = Duration::from_secs(20);
/// How long the lazy unmount of a stale root may take (a lazy umount
/// detaches without a server round-trip; a longer one is wedged).
const UMOUNT_WAIT: Duration = Duration::from_secs(3);
const RETRY_PAUSE: Duration = Duration::from_millis(500);
/// How long a root stays quarantined after a mount/umount HELPER was
/// killed at its bound (mirrors `nfs_mount::MOUNT_TIMEOUT`): the kernel
/// RPC the helper started can neither be cancelled nor observed, so the
/// root refuses further dispatch for one settle window -- the same refusal
/// a timed-out worker's key gets -- instead of a retry mounting into a
/// half-settled root. Bounded, so a healthy node always recovers.
const HELPER_QUARANTINE_HOLD: Duration = Duration::from_secs(30);

/// Run the workspace stage of one attempt (module docs): lease the plan's
/// KEY for the Workspace pool (waiting at most `wait` for a slot; a
/// QUARANTINED key is refused at once), then the sub-steps under that one
/// lease and one budget. `Ok` hands back the per-Agent host dir.
pub(crate) async fn stage_workspace(
    plan: &WorkspacePlan,
    mount_bin: &Path,
    wait: Duration,
) -> Result<StagedWorkspace, StageError> {
    // Workspace I/O hardening: the LAST word on the paths this stage may
    // bind/chmod/scaffold, and the FIRST thing it does -- before any lease,
    // worker thread or helper runs. A hand-built plan gets exactly the
    // fail-closed verdict of a parsed one.
    validate_plan(plan)?;
    let deadline = Instant::now() + wait;
    let lease = sbx_io::acquire_within(plan.key.clone(), IoKind::Workspace, wait)
        .await
        .map_err(StageError::Isolated)?;
    let stage = Stage {
        lease,
        deadline,
        mount_bin: mount_bin.to_path_buf(),
    };
    match &plan.nfs {
        Some(src) => stage.nfs(src, &plan.host).await,
        None => stage.local(&plan.host).await,
    }
}

/// One stage's lease, budget and helper seam.
struct Stage {
    lease: Arc<sbx_io::Lease>,
    deadline: Instant,
    mount_bin: PathBuf,
}

impl Stage {
    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn expired(&self, what: &str) -> StageError {
        StageError::Transient {
            reason: "WorkspaceIOTimeout",
            msg: format!(
                "{what}: the workspace stage budget ran out at {} (retrying)",
                self.lease.key().display()
            ),
        }
    }

    /// One blocking sub-step on its own detached thread under the section
    /// lease (`isolated::run_leased`): on expiry the worker is quarantined
    /// and the step is a retryable Pending.
    async fn run<T: Send + 'static>(
        &self,
        what: &str,
        op: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, StageError> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Err(self.expired(what));
        }
        sbx_io::run_leased(&self.lease, remaining, op)
            .await
            .map_err(StageError::Isolated)
    }

    /// Node-local workspace (no NFS, Q37 degraded mode): the scaffold on
    /// the worker like every other workspace step, so the stage is one
    /// bounded section on either path.
    async fn local(&self, host: &Path) -> Result<StagedWorkspace, StageError> {
        let key = self.lease.key().to_path_buf();
        let prompt = self
            .run("workspace scaffold", {
                let dir = host.to_path_buf();
                move || scaffold(&dir)
            })
            .await?
            .map_err(|e| prepare_failed(&key, host, &e))?;
        Ok(StagedWorkspace {
            key,
            host: host.to_path_buf(),
            prompt_file: prompt.then(|| host.join("prompt.md")),
        })
    }

    /// The anyhome-backed workspace: mkdir root, probe, (re)mount, scaffold.
    ///
    /// The per-root lock is held through the SCAFFOLD, not just the mount
    /// decision: dropping it after the remount let a sibling Agent's
    /// Recover lazy-unmount the root UNDER this Agent's scaffold (ESTALE/
    /// EIO, or worse a scaffold that lands on the bare local dir and is
    /// shadowed by the next mount). One root, one decision + one scaffold.
    async fn nfs(&self, src: &NfsSource, host: &Path) -> Result<StagedWorkspace, StageError> {
        let root = src.root.clone();
        // Serialized per root: two concurrent Recover decisions would
        // lazy-unmount each other's fresh mount -- and neither may race the
        // other's scaffold (held to the end of this fn).
        let serial = {
            let lock = root_lock(&root);
            let remaining = self.remaining();
            tokio::time::timeout(remaining, lock.lock_owned())
                .await
                .map_err(|_| self.expired("mount decision"))?
        };
        // Re-check the quarantine AFTER the root lock: this stage's lease
        // was acquired BEFORE a sibling -- which held the lock until now --
        // could quarantine the root (a helper killed at its bound, a hung
        // worker), so the acquire above predates that fence. Refuse the
        // same way the acquire would, BEFORE any mkdir/probe through the
        // possibly half-settled mount; the next attempt retries.
        if let Some(refused) = sbx_io::refusal_for(&root) {
            return Err(StageError::Isolated(refused));
        }
        let root_for_mkdir = root.clone();
        self.run("workspace root mkdir", move || ensure_root(&root_for_mkdir))
            .await?
            .map_err(|e| mount_failed(format!("create {}: {e}", root.display())))?;
        // Bounded liveness probe: a read through a live mount answers
        // fast; through a stale one it errors (ESTALE once the server is
        // back) or parks until the budget expires -> quarantine -> Pending.
        let probe = {
            let root = root.clone();
            self.run("workspace mount probe", move || {
                std::fs::read_dir(&root).map(|_| ())
            })
            .await?
        };
        let probe = probe.as_ref().map(|_| ());
        let mounts = mounts_text(&root) // procfs: never a network mount
            .map_err(|e| mount_failed(format!("read the mounts table: {e}")))?;
        match plan_root(&mounts, src, probe) {
            RootPlan::Reuse => {
                tracing::debug!(target: "init-pro", dir = %root.display(),
                    "reusing pinned workspace root");
            }
            // The root is a mountpoint of ANOTHER source than this
            // workspace's `addr:/parent` (a legacy-aliased root, a manual
            // mount, a hash collision): the path alone must never make the
            // stage reuse it. Terminal, and the foreign mount is left as
            // found (not ours to unmount; remounting would only hide it).
            RootPlan::Foreign { found, expected } => {
                tracing::warn!(target: "init-pro", dir = %root.display(), %found, %expected,
                    "workspace root is mounted from a foreign source; not reused, not remounted");
                return Err(mount_failed(format!(
                    "{}: mounted from {found}, expected {expected} \
                     (foreign source; never reused, not remounted)",
                    root.display()
                )));
            }
            // An ARBITRARY probe error is not "stale": only a transient
            // verdict (ESTALE/EIO/timeout) means the server restarted under
            // the mount. A permission/shape error is terminal -- a Recover
            // here would lazy-unmount a healthy mount and hide the cause.
            RootPlan::Failed(msg) => {
                return Err(mount_failed(format!(
                    "probe {}: {msg} (not stale; no remount)",
                    root.display()
                )))
            }
            RootPlan::Recover => {
                // Lazy unmount detaches the dead filehandles without a
                // server round-trip (a plain umount could block on the
                // stale RPC); mount then rebuilds a live mount in place.
                tracing::warn!(target: "init-pro", dir = %root.display(),
                    "workspace root stale (anyhome restarted?); lazy-unmounting and remounting");
                self.lazy_umount(&root).await?;
                self.mount(src).await?;
            }
            RootPlan::Mount => self.mount(src).await?,
        }
        // `serial` (the root lock) stays held THROUGH the scaffold; it is
        // released explicitly below (and by unwinding on any early `?`).
        let key = self.lease.key().to_path_buf();
        let prompt = self
            .run("workspace scaffold", {
                let dir = host.to_path_buf();
                move || scaffold(&dir)
            })
            .await?
            .map_err(|e| prepare_failed(&key, host, &e))?;
        drop(serial);
        Ok(StagedWorkspace {
            key,
            host: host.to_path_buf(),
            prompt_file: prompt.then(|| host.join("prompt.md")),
        })
    }

    /// Quarantine the stage's key after a HELPER (`mount.nfs` / `umount -l`)
    /// was killed at its bound: the kernel RPC it started may still be
    /// settling, so the root gets the SAME refuse-until-settled fence a
    /// timed-out worker's key gets (`isolated::quarantine_for`), held past
    /// this stage's own lease. Without it the next retry would mount into a
    /// half-settled root and classify the fallout as a bad export.
    fn quarantine_helper(&self, what: &str) {
        tracing::warn!(target: "init-pro", key = %self.lease.key().display(), what,
            hold = ?HELPER_QUARANTINE_HOLD,
            "workspace helper killed at its bound; the root is quarantined for one settle window");
        sbx_io::quarantine_for(self.lease.clone(), HELPER_QUARANTINE_HOLD);
    }

    /// `umount -l <root>` under the remaining budget with kill-on-drop. A
    /// failed or wedged umount makes the stage transient (the remount
    /// would only report the consequence); the next attempt re-probes. A
    /// umount KILLED at the bound additionally quarantines the root: the
    /// kernel may still be detaching the mount under it.
    async fn lazy_umount(&self, root: &Path) -> Result<(), StageError> {
        let wait = UMOUNT_WAIT.min(self.remaining());
        if wait.is_zero() {
            return Err(self.expired("lazy umount"));
        }
        let why = match tokio::time::timeout(
            wait,
            Command::new(UMOUNT_BIN)
                .arg("-l")
                .arg(root)
                .kill_on_drop(true)
                .output(),
        )
        .await
        {
            Ok(Ok(o)) if o.status.success() => return Ok(()),
            Ok(Ok(o)) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Ok(Err(e)) => e.to_string(),
            Err(_) => {
                self.quarantine_helper("lazy umount");
                format!("umount -l did not answer within {wait:?} (killed)")
            }
        };
        Err(StageError::Transient {
            reason: "WorkspaceIOTransient",
            msg: format!("lazy umount of {}: {why} (retrying)", root.display()),
        })
    }

    /// `mount.nfs` retrying inside min([`MOUNT_WAIT`], the stage budget).
    /// A helper killed at the budget is transient; otherwise the LAST
    /// error decides (transient text -> Pending, else terminal).
    async fn mount(&self, src: &NfsSource) -> Result<(), StageError> {
        let deadline = (Instant::now() + MOUNT_WAIT).min(self.deadline);
        let what = format!(
            "mount {}:{} on {}",
            src.addr,
            src.parent,
            src.root.display()
        );
        let mut last: Option<String> = None;
        while self.remaining() > Duration::ZERO && Instant::now() < deadline {
            let attempt = tokio::time::timeout(
                self.remaining(),
                nfs_mount::mount_nfs(&self.mount_bin, &src.addr, &src.parent, &src.root),
            )
            .await;
            match attempt {
                Ok(Ok(())) => return Ok(()),
                // The helper's OWN bound (`nfs_mount::MOUNT_TIMEOUT`) killed
                // it: transient like a server verdict, but the root is also
                // quarantined -- retrying into the mount it may still be
                // settling is what must not happen.
                Ok(Err(e)) if is_helper_timeout_error(&e) => {
                    self.quarantine_helper("mount.nfs");
                    return Err(StageError::Transient {
                        reason: "WorkspaceIOTimeout",
                        msg: format!(
                            "{what}: {e} (the root is quarantined for {HELPER_QUARANTINE_HOLD:?}; retrying)"
                        ),
                    });
                }
                Ok(Err(e)) => {
                    tracing::debug!(target: "init-pro", dir = %src.root.display(), error = %e,
                        "workspace root mount retrying");
                    last = Some(e);
                    let pause = RETRY_PAUSE.min(deadline.saturating_duration_since(Instant::now()));
                    if !pause.is_zero() {
                        tokio::time::sleep(pause).await;
                    }
                }
                Err(_) => {
                    self.quarantine_helper("mount.nfs");
                    return Err(StageError::Transient {
                        reason: "WorkspaceIOTimeout",
                        msg: format!(
                            "{what}: no answer within the stage budget (killed; the root is \
                             quarantined for {HELPER_QUARANTINE_HOLD:?}; retrying)"
                        ),
                    });
                }
            }
        }
        match last {
            Some(e) if is_transient_mount_error(&e) => Err(StageError::Transient {
                reason: "WorkspaceIOTransient",
                msg: format!("{what}: {e} (server settling?; retrying)"),
            }),
            Some(e) => Err(mount_failed(format!("{what}: {e}"))),
            None => Err(self.expired("mount.nfs")),
        }
    }
}

/// The per-root serialization of the (re)mount decision (module docs).
/// Bounded: one entry per anyhome address.
fn root_lock(root: &Path) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    locks
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(root.to_path_buf())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}
