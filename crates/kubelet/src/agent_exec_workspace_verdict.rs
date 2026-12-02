//! The OUTCOME classes of the Agent workspace stage, split out of `plan`
//! for the file-size budget: what one stage completed with
//! ([`StagedWorkspace`]), why it did not ([`StageError`], mapped to exactly
//! ONE observable outcome each) and the pure transient-vs-deterministic
//! verdicts over I/O errors and helper stderr. Nothing here touches the
//! filesystem; `plan` decides, `stage` executes, this module names the
//! result.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::agent_exec::fail_cond;
use crate::agent_objects as objs;
use crate::agent_sandbox_plan::workspace::isolated::{IoKind, IsolatedError};

/// What one stage completed with.
#[derive(Debug, PartialEq)]
pub(crate) struct StagedWorkspace {
    /// The isolation KEY the stage ran under (the mount root, or the
    /// node-local per-Agent dir): every later workspace step of the attempt
    /// -- policy write, chmod walk, audit read -- leases THIS key, so one
    /// wedged root stops them all.
    pub(crate) key: PathBuf,
    /// The per-Agent host dir (exactly `plan::workspace_host_path` for NFS).
    pub(crate) host: PathBuf,
    /// `<host>/prompt.md` is a REGULAR file (never a symlink; observed by
    /// the scaffold worker, never by an inline stat through the mount).
    pub(crate) prompt_file: Option<PathBuf>,
}

/// Why a stage did not complete. Every variant maps to exactly ONE
/// observable outcome through [`StageError::pending`]: the first two are
/// retryable Pending shapes, [`StageError::Fatal`] is terminal.
#[derive(Debug, PartialEq)]
pub(crate) enum StageError {
    /// A sub-step did not return under the bound, or the dispatch was
    /// refused (`agent_sandbox_plan::workspace::isolated`): the hung
    /// worker's key is quarantined until it really returns.
    Isolated(IsolatedError),
    /// A transient verdict: a helper that did not answer within the
    /// budget, an ESTALE/EIO through the mount, a budget that ran out in
    /// a retry loop. Nothing is quarantined -- the next attempt retries.
    Transient { reason: &'static str, msg: String },
    /// A deterministic failure: terminal under the historical reason.
    Fatal { reason: &'static str, msg: String },
}

impl StageError {
    /// The outcome of a failed stage: `(Pending | Failed, Ready=False)`.
    pub(crate) fn pending(&self, key: &Path) -> Option<(&'static str, Value)> {
        match self {
            Self::Isolated(e) => Some(pending_io(e, key)),
            Self::Transient { reason, msg } => {
                tracing::debug!(target: "init-pro", key = %key.display(), reason, message = %msg,
                    "workspace stage transient; retrying");
                Some((objs::PHASE_PENDING, fail_cond(reason, msg)))
            }
            Self::Fatal { reason, msg } => {
                tracing::warn!(target: "init-pro", key = %key.display(), reason, error = %msg,
                    "workspace stage failed deterministically");
                Some((objs::PHASE_FAILED, fail_cond(reason, msg)))
            }
        }
    }
}

fn pending_io(e: &IsolatedError, key: &Path) -> (&'static str, Value) {
    let (reason, msg) = e.pending(IoKind::Workspace, "workspace stage", key);
    (objs::PHASE_PENDING, fail_cond(reason, &msg))
}

/// A deterministic mount-side failure (the historical terminal shape): a
/// mount that kept failing on a non-transient helper error, a probe error
/// that is not stale, or a pinned root mounted from a FOREIGN source.
pub(super) fn mount_failed(msg: impl Into<String>) -> StageError {
    StageError::Fatal {
        reason: "WorkspaceMountFailed",
        msg: msg.into(),
    }
}

/// A workspace source that must never be mounted, bound, chmod-ed or
/// scaffolded (traversal, a non-normalized export, an invalid name or
/// address, a host path outside the containment root): terminal, like
/// every other deterministic misconfiguration -- a retry cannot heal a bad
/// annotation or flag.
pub(crate) fn invalid_source(msg: impl Into<String>) -> StageError {
    StageError::Fatal {
        reason: "WorkspaceSourceInvalid",
        msg: msg.into(),
    }
}

/// Linux errno values of "the server did not answer / the handle went
/// stale": the verdicts a retry can heal (EIO 5, EAGAIN 11, EBUSY 16,
/// ENETDOWN 100, ENETUNREACH 101, ECONNRESET 104, ETIMEDOUT 110,
/// EHOSTUNREACH 113, ESTALE 116).
const TRANSIENT_ERRNOS: [i32; 9] = [5, 11, 16, 100, 101, 104, 110, 113, 116];

/// Pure: is this I/O verdict transient (retry heals it) or deterministic?
/// Shared with the post-stage workspace steps of the hardened attempt
/// (`agent_exec_sandbox.rs`), which classify an ESTALE/EIO through the
/// mount as retryable Pending exactly like the stage does.
pub(crate) fn is_transient_io(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) || e
        .raw_os_error()
        .is_some_and(|n| TRANSIENT_ERRNOS.contains(&n))
}

const TRANSIENT_MOUNT_TEXTS: [&str; 8] = [
    "stale file handle",
    "input/output error",
    "timed out",
    "connection refused",
    "no route to host",
    "host is down",
    "resource temporarily unavailable",
    "network is unreachable",
];

/// Pure: does `mount.nfs`'s stderr describe a server that is settling
/// (transient) rather than a bad export / permission (terminal)?
pub(super) fn is_transient_mount_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    TRANSIENT_MOUNT_TEXTS.iter().any(|t| lower.contains(t))
}

/// Pure: was the mount/umount HELPER killed at its bound? `nfs_mount::run`
/// reports its own timeout as "... did not finish within <budget> (killed)"
/// -- a shape the transient SERVER texts above deliberately do not match.
/// The helper process is gone, but the kernel RPC it started can neither be
/// cancelled nor observed, so the caller QUARANTINES the root instead of
/// letting the next attempt mount into it (and never reports it terminal:
/// a killed helper is retryable). The workspace stage tests pin this
/// against the REAL failure line (`nfs_mount::mount_nfs_within`), so a
/// wording drift cannot silently stop the quarantine.
pub(super) fn is_helper_timeout_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("did not finish within") || lower.contains("did not answer within")
}
