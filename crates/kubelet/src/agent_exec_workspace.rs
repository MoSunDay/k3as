//! The Agent WORKSPACE STAGE of both exec paths -- the legacy Q37 branch
//! (`agent_exec.rs::run_attempt`) and the hardened Q63 branch
//! (`agent_exec_sandbox.rs::try_hardened`): the per-Agent host dir, the
//! pinned per-address NFS root (`<data>/agent-ws/nfs-<addr>`, mounted once
//! per address, Q36/Q37 coordination note), its stale-mount recovery, and
//! the workspace scaffold.
//!
//! Second-round Kubelet review (H1/M1): the WHOLE section -- root mkdir,
//! liveness probe, (re)mount, scaffold -- runs under ONE bounded isolation
//! keyed by the MOUNT ROOT (`<data>/agent-ws/nfs-<addr>`, or the per-Agent
//! dir of a node-local workspace; [`plan_workspace`]): one lease of the
//! Workspace pool (`agent_sandbox_plan::workspace::isolated`) held for the
//! whole section and one budget ([`stage_workspace`]'s `wait`, the node's
//! `sandbox_io_wait`). Every `std::fs` step that may sit behind a wedged
//! NFS mount therefore runs on its own detached thread -- never inline on
//! a runtime worker, never on the shared blocking pool -- and one NFS
//! server is ONE key no matter how many Agents' leaves hang off it: a
//! step that does not return quarantines the ROOT, so no later attempt is
//! sent into the same wedged mount until the worker really returns.
//! Before this, the hardened branch ran the probe and the scaffold
//! inline (`tokio::fs`): through a wedged mount each parked a blocking-
//! pool thread per retry, behind a lease on the LEAF that was long gone.
//!
//! The (re)mount decision is additionally serialized per root
//! (`stage::root_lock`): two Agents recovering the same stale root at once
//! would otherwise lazy-unmount each other's fresh mount.
//!
//! Outcome classes (`verdict::StageError`): a step that did not return
//! under the budget, a refused dispatch, a helper that did not answer, or a
//! transient I/O verdict (ESTALE/EIO through the mount) is a RETRYABLE
//! Pending; a deterministic failure (a mount that kept failing on a
//! non-transient error, an EACCES/EROFS scaffold) is terminal `Failed`
//! under the historical `WorkspaceMountFailed` / `WorkspacePrepareFailed`
//! shapes. `mount.nfs` is a seam: production resolves the bare name
//! through PATH; tests stage a fake script.
//!
//! Reuse is pinned to the SOURCE (workspace I/O hardening follow-up): the
//! per-address root name is injective (`plan::root_name`), and a root that
//! is already a mountpoint is reused only when its mount source is exactly
//! this workspace's `addr:/parent` (`plan::plan_root`); anything else at
//! the path is terminal and never remounted over. The scaffold never
//! writes through a symlink (`stage_fs::scaffold`): the host dir and
//! `.opencoder` must be real directories, `prompt.md` a regular file.

#[path = "agent_exec_workspace_plan.rs"]
mod plan;
#[path = "agent_exec_workspace_stage.rs"]
mod stage;
#[path = "agent_exec_workspace_stage_fs.rs"]
mod stage_fs;
#[path = "agent_exec_workspace_verdict.rs"]
mod verdict;

/// The crate-visible surface the two exec paths use (`agent_exec.rs`,
/// `agent_exec_sandbox.rs`): the plan, the stage, the staged result and
/// the transient-vs-deterministic I/O verdict shared with the POST-STAGE
/// workspace steps of the hardened attempt.
pub(crate) use plan::{default_mount_bin, plan_workspace};
pub(crate) use stage::stage_workspace;
pub(crate) use verdict::{is_transient_io, StagedWorkspace};

// Names the test modules reach through `use super::*` (test-only here:
// the production code of this module lives in the children above).
#[cfg(test)]
use crate::agent_objects as objs;
#[cfg(test)]
use crate::agent_sandbox_plan::workspace::isolated::{self as sbx_io, IsolatedError};
#[cfg(test)]
pub(crate) use plan::workspace_dir; // `agent_exec_sandbox_io_tests` names it here
#[cfg(test)]
use plan::{
    mount_root_dir, plan_root, root_name, split_export, validate_plan, workspace_host_path,
    NfsSource, RootPlan, WorkspacePlan,
};
#[cfg(test)]
use std::io;
#[cfg(test)]
use verdict::{is_helper_timeout_error, is_transient_mount_error, mount_failed, StageError};

#[cfg(test)] // the scratch dirs, the fake `mount.nfs`, the outcome reading, the mounts override
#[path = "agent_exec_workspace_test_util.rs"]
mod test_util;

#[cfg(test)] // the PURE half: naming, plans, root decision, re-validation
#[path = "agent_exec_workspace_plan_tests.rs"]
mod plan_tests;

#[cfg(test)] // the stage over a node-local plan and a fake-mount NFS plan: happy paths, failures, containment
#[path = "agent_exec_workspace_stage_tests.rs"]
mod stage_tests;

#[cfg(test)] // the hang / killed-helper quarantine cases (gate-driven)
#[path = "agent_exec_workspace_quarantine_tests.rs"]
mod quarantine_tests;
