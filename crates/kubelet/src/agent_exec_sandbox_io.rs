//! The isolated-steps seam of the hardened attempt (`agent_exec_sandbox.rs`,
//! Q63 long-run review): the fail-closed Pending shape of an I/O step that
//! did not complete under its bound, and the per-attempt staging closure
//! that runs on the isolated worker. Pure glue over
//! `agent_sandbox_plan::workspace::isolated` -- no I/O of its own except
//! through the worker closure.
//!
//! Second-round review (H1/M1): the workspace pre-flight that used to live
//! here is gone -- the workspace STAGE (`agent_exec::workspace::stage_workspace`)
//! leases the MOUNT ROOT first and its acquire refuses a quarantined root at
//! once, so no separate lookup is needed before the workspace work.

use std::path::{Path, PathBuf};

use serde_json::Value;

use api::agent_policy::EffectivePolicy;

use super::prepare_sandbox_dirs;
use crate::agent_exec::fail_cond;
use crate::agent_objects as objs;
use crate::agent_sandbox_plan::workspace::isolated::{IoKind, IsolatedError};
use crate::agent_sandbox_plan::{stage_policy_into_rootfs, stage_runner_into_rootfs};

/// The fail-closed Pending outcome of a hardened I/O step that did not
/// complete under its bound (Q63 long-run review): retryable -- the loop's
/// backoff spaces the retries while the quarantine keeps them off the path.
pub(super) fn pending_io(
    e: &IsolatedError,
    kind: IoKind,
    what: &str,
    key: &Path,
) -> Option<(&'static str, Value)> {
    let (reason, msg) = e.pending(kind, what, key);
    Some((objs::PHASE_PENDING, fail_cond(reason, &msg)))
}

/// The per-attempt staging as ONE isolated step (Q63 long-run review): the
/// private rootfs/scratch skeleton, the hardened runner + its ELF closure,
/// the private policy copy. The step leases the ATTEMPT identity (its dir),
/// so a hung step quarantines exactly the id the sockets/dirs derive from.
pub(super) fn stage_attempt(
    data_dir: &Path,
    id: &str,
    runner: &Path,
    eff: &EffectivePolicy,
) -> std::io::Result<(PathBuf, PathBuf)> {
    let (rootfs, scratch) = prepare_sandbox_dirs(data_dir, id)?;
    stage_runner_into_rootfs(&rootfs, runner)?;
    stage_policy_into_rootfs(&rootfs, eff)?;
    Ok((rootfs, scratch))
}
