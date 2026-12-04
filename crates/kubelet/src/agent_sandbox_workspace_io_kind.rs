//! The KIND/VERDICT half of the isolated sandbox-I/O executor, split out of
//! `agent_sandbox_workspace_io.rs` for the file-size budget: which pool a
//! step is bounded by ([`IoKind`]), why a dispatch never ran ([`Refusal`])
//! and the fail-closed outcome of a step that did not complete
//! ([`IsolatedError`]). The registry and the executor live in the parent
//! and `exec`.

use std::io;
use std::path::Path;
use std::time::Duration;

use super::{MAX_PER_KEY, MAX_STAGE_IN_FLIGHT, MAX_WORKSPACE_IN_FLIGHT};

/// Which surface a step touches -- and therefore which worker POOL it is
/// bounded by (M1): the fail-closed Pending reasons differ so an operator
/// can tell a wedged workspace from a wedged local staging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IoKind {
    Workspace,
    Stage,
}

impl IoKind {
    pub(crate) fn timeout_reason(self) -> &'static str {
        match self {
            Self::Workspace => "WorkspaceIOTimeout",
            Self::Stage => "SandboxStageIOTimeout",
        }
    }

    pub(crate) fn busy_reason(self) -> &'static str {
        match self {
            Self::Workspace => "WorkspaceIOBusy",
            Self::Stage => "SandboxStageIOBusy",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Workspace => "workspace I/O",
            Self::Stage => "sandbox staging I/O",
        }
    }

    /// The process-wide parked-worker cap of this pool.
    pub(crate) fn cap(self) -> usize {
        match self {
            Self::Workspace => MAX_WORKSPACE_IN_FLIGHT,
            Self::Stage => MAX_STAGE_IN_FLIGHT,
        }
    }

    pub(super) fn pool_index(self) -> usize {
        match self {
            Self::Workspace => 0,
            Self::Stage => 1,
        }
    }
}

/// Why a dispatch never ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The key is quarantined: a worker for it is still in flight.
    Busy,
    /// The key's pool is at its cap (and did not free up within the budget).
    Saturated,
    /// The key already holds [`MAX_PER_KEY`] workers (and none returned
    /// within the budget) -- the per-key anti-spread cap, not a quarantine.
    Contended,
}

/// A step that did not complete under the bound.
#[derive(Debug)]
pub(crate) enum IsolatedError {
    /// The wait expired; the worker is quarantined until it returns.
    TimedOut(Duration),
    /// Never dispatched.
    Refused(Refusal),
    /// The worker thread could not be spawned, or died without a result.
    Worker(io::Error),
}

/// Test-facing equality: `io::Error` is not `PartialEq`, so the worker
/// variant compares its kind and message.
impl PartialEq for IsolatedError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::TimedOut(a), Self::TimedOut(b)) => a == b,
            (Self::Refused(a), Self::Refused(b)) => a == b,
            (Self::Worker(a), Self::Worker(b)) => {
                a.kind() == b.kind() && a.to_string() == b.to_string()
            }
            _ => false,
        }
    }
}

impl IsolatedError {
    /// The fail-closed Pending shape (`Ready=False`) of a step that did not
    /// complete: a retryable condition, never a terminal one -- the backoff
    /// curve spaces the retries and the quarantine keeps them off the path.
    pub(crate) fn pending(&self, kind: IoKind, what: &str, key: &Path) -> (&'static str, String) {
        match self {
            Self::TimedOut(waited) => (
                kind.timeout_reason(),
                format!(
                    "{what}: {} did not return within {waited:?}; the worker is quarantined \
                     until it returns and no further I/O is dispatched to {} (Q63)",
                    kind.label(),
                    key.display()
                ),
            ),
            Self::Refused(Refusal::Busy) => (
                kind.busy_reason(),
                format!(
                    "{what}: {} is quarantined: a previous worker for {} has not returned \
                     yet (Q63)",
                    kind.label(),
                    key.display()
                ),
            ),
            // Retryable (the `busy` family), never a quarantine shape: a
            // saturated pool AND a step budget spent before the dispatch
            // floor (`exec::MIN_DISPATCH_BUDGET`) both land here -- nothing
            // ran, so nothing is quarantined and the next scan retries.
            Self::Refused(Refusal::Saturated) => (
                kind.busy_reason(),
                format!(
                    "{what}: the {} pool is saturated ({} sandbox I/O workers already in \
                     flight) or the step budget left no room to dispatch; nothing \
                     dispatched to {} (Q63)",
                    kind.label(),
                    kind.cap(),
                    key.display()
                ),
            ),
            Self::Refused(Refusal::Contended) => (
                kind.busy_reason(),
                format!(
                    "{what}: {MAX_PER_KEY} {} workers for {} are already in flight and none \
                     returned within the budget; nothing dispatched (Q63 per-key cap)",
                    kind.label(),
                    key.display()
                ),
            ),
            Self::Worker(e) => (
                "SandboxIOFailed",
                format!("{what}: the I/O worker failed: {e}"),
            ),
        }
    }
}
