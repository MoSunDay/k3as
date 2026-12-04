//! T7.7 (Q63) long-run review: bounded, ISOLATED blocking execution for the
//! hardened sandbox I/O -- the workspace mount/prepare/policy/chmod/audit
//! steps that may sit behind a wedged NFS mount, and the per-attempt
//! staging/teardown -- plus the hang quarantine and the worker bound.
//!
//! The defect this closes: those steps were plain `std::fs` / `tokio::fs`
//! calls made from the async attempt. Through a wedged NFS mount (hard
//! mount, server gone) every one of them parks in the kernel (D state) for
//! as long as the server is gone. Inline, that froze the tokio worker
//! thread (the run loop of EVERY Agent and every status write); on the
//! shared blocking pool each call of each retry pinned one more pool thread
//! (13 per attempt in the hardened path) until the pool ran dry. A tokio
//! timeout only abandons the FUTURE -- it cannot cancel a kernel I/O -- so
//! the thread stays parked regardless of what we do.
//!
//! Contract:
//! * [`run_isolated`] / [`run_leased`] run ONE closure on its OWN detached
//!   thread (never a tokio blocking-pool thread: a hang costs no shared
//!   capacity) and wait at most `wait`. On expiry the worker is NOT killed
//!   (a D-state thread cannot be) -- its key is QUARANTINED instead
//!   ([`quarantine`]). Nothing pretends otherwise; the log says so.
//! * Lease: a key is held from [`acquire_within`] until every holder
//!   returned ([`Lease`] is `Arc`-shared with the parked worker, so the
//!   async side timing out does NOT free it). Quarantined keys refuse every
//!   dispatch ([`Refusal::Busy`]) without touching the path: no second
//!   worker is ever sent into the same wedged workspace, and the attempt
//!   identity (engine/broker sockets and attempt dirs derived from the same
//!   id) is never reused behind a live worker. When the LAST worker of the
//!   key returns (NFS back), the key is released and dispatch resumes.
//! * Bound: TWO independent pools -- [`IoKind::Workspace`] (workspace
//!   steps, keyed by the per-address MOUNT ROOT so one NFS server is ONE
//!   key no matter how many Agents' leaves hang off it) and
//!   [`IoKind::Stage`] (per-attempt staging/teardown) -- each capped
//!   process-wide, hung or not ([`MAX_WORKSPACE_IN_FLIGHT`] /
//!   [`MAX_STAGE_IN_FLIGHT`]); beyond the cap a dispatch waits at most the
//!   step budget and is then refused ([`Refusal::Saturated`]), never
//!   queued. A wedged workspace therefore can never block local staging,
//!   and one NFS can never take the whole workspace pool ([`MAX_PER_KEY`]).
//! * The one-call forms share ONE budget between the slot wait and the op:
//!   when the wait leaves less than the dispatch floor
//!   (`exec::MIN_DISPATCH_BUDGET`, re-exported for the tests), the dispatch
//!   is refused the same way (`Saturated`, retryable) instead of spawning
//!   a worker under a `timeout(≈0)` -- nothing ran, nothing is quarantined.
//! * The worker carries PATHS and policy bytes only -- never the broker
//!   config/credential or an attempt token. The async side owns the
//!   cleanup: on a timeout the caller tears the attempt down (broker
//!   revoke, socket + attempt dirs) and releases its slot, so the identity
//!   is released exactly once; the detached worker can only finish its own
//!   I/O and exit.
//! * CLEANUP takes the same lease, EXCLUSIVELY ([`run_isolated_exclusive`]
//!   for the async teardown release, [`try_acquire_exclusive`] for the
//!   synchronous `Attempt::drop`): a key with ANY live worker -- parked
//!   inside its budget or quarantined -- is refused `Busy`, so the cleaner
//!   skips and the leftovers stay for the next safe retry (the next
//!   attempt's idempotent staging) or the boot sweep. There is NO
//!   lease-less cleanup path: a second worker on the same attempt dir
//!   while a staging worker owns it is exactly the race this closes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

#[path = "agent_sandbox_workspace_io_kind.rs"]
mod kind;

#[path = "agent_sandbox_workspace_io_exec.rs"]
mod exec;

/// The dispatch floor is an `exec` implementation detail; only the tests
/// name it (to pin that their sub-floor budgets really are sub-floor).
#[cfg(test)]
pub(crate) use exec::MIN_DISPATCH_BUDGET;
pub(crate) use exec::{acquire_within, run_isolated, run_isolated_exclusive, run_leased};
pub(crate) use kind::{IoKind, IsolatedError, Refusal};

/// Parked WORKSPACE workers allowed process-wide, hung or not (M1: a pool
/// of its own, so a wedged NFS root never competes with local staging).
pub(crate) const MAX_WORKSPACE_IN_FLIGHT: usize = 8;
/// Parked STAGING workers allowed process-wide (the local per-attempt tree).
pub(crate) const MAX_STAGE_IN_FLIGHT: usize = 8;
/// Concurrent workers ONE key may hold (M1 anti-spread: a healthy root
/// still flows two Agents at a time, while a root that wedges under
/// concurrent dispatch can park at most this many threads -- the rest of
/// the pool stays free for other roots and local workspaces).
pub(crate) const MAX_PER_KEY: usize = 2;
/// Default bounded wait for ONE hardened sandbox I/O step (a healthy NFS
/// answers each of them in well under a second; `AgentRunnerConfig` owns
/// the knob). It is also the whole-workspace-stage budget of one attempt.
pub(crate) const DEFAULT_IO_WAIT: Duration = Duration::from_secs(10);
/// The post-verdict audit read is advisory: it never delays the terminal
/// write by the full step wait.
pub(crate) const AUDIT_IO_WAIT_CAP: Duration = Duration::from_secs(3);

/// What one key holds: the generations of its live workers plus the
/// quarantine flag, which only the LAST returning worker clears.
#[derive(Default)]
struct KeyState {
    active: HashSet<u64>,
    quarantined: bool,
}

/// The in-flight registry: leases per key, one cap per pool.
/// Pure map edits (unit-testable without a thread or a runtime).
#[derive(Default)]
struct Registry {
    keys: HashMap<PathBuf, KeyState>,
    live: [usize; 2],
    gen: u64,
}

/// What one worker holds from dispatch until it has really returned.
/// Crate-visible so a multi-step section (`agent_exec_workspace.rs`) can
/// hold ONE lease across its sub-steps; the fields stay private (the
/// registry alone edits them).
pub(crate) struct Lease {
    key: PathBuf,
    gen: u64,
    pool: IoKind,
}

impl Lease {
    /// The quarantined/leased path this worker was dispatched to.
    pub(crate) fn key(&self) -> &Path {
        &self.key
    }

    /// The pool the worker counts against.
    #[cfg_attr(not(test), allow(dead_code))] // the dispatch site already knows the pool
    pub(crate) fn pool(&self) -> IoKind {
        self.pool
    }
}

impl Registry {
    /// Lease `key` for one worker of `pool`. All checks run under the one
    /// lock, so the caps and the quarantine hold under concurrent dispatch:
    /// a quarantined key is refused outright; otherwise the per-key cap and
    /// then the pool cap decide.
    fn acquire(&mut self, key: PathBuf, pool: IoKind) -> Result<Lease, Refusal> {
        if let Some(state) = self.keys.get(&key) {
            if state.quarantined {
                return Err(Refusal::Busy);
            }
            if state.active.len() >= MAX_PER_KEY {
                return Err(Refusal::Contended);
            }
        }
        if self.live[pool.pool_index()] >= pool.cap() {
            return Err(Refusal::Saturated);
        }
        self.gen += 1;
        let gen = self.gen;
        self.keys.entry(key.clone()).or_default().active.insert(gen);
        self.live[pool.pool_index()] += 1;
        Ok(Lease { key, gen, pool })
    }

    /// Lease `key` EXCLUSIVELY for one worker of `pool`: refused `Busy`
    /// while ANY worker of the key is live -- quarantined or still inside
    /// its budget -- and `Saturated` at the pool cap. The form every
    /// CLEANUP step uses (`Attempt::drop`, the teardown release): it must
    /// never run beside a live worker that owns the same paths, which the
    /// per-key concurrency cap of [`Registry::acquire`] would allow.
    fn acquire_exclusive(&mut self, key: PathBuf, pool: IoKind) -> Result<Lease, Refusal> {
        if self.keys.contains_key(&key) {
            return Err(Refusal::Busy);
        }
        if self.live[pool.pool_index()] >= pool.cap() {
            return Err(Refusal::Saturated);
        }
        self.gen += 1;
        let gen = self.gen;
        self.keys.entry(key.clone()).or_default().active.insert(gen);
        self.live[pool.pool_index()] += 1;
        Ok(Lease { key, gen, pool })
    }

    /// Mark `key` quarantined (its worker outlived the wait): no further
    /// dispatch touches it until every live worker of the key returned.
    fn quarantine(&mut self, lease: &Lease) {
        if let Some(state) = self.keys.get_mut(&lease.key) {
            if state.active.contains(&lease.gen) {
                state.quarantined = true;
            }
        }
    }

    /// End a lease -- only the exact lease (`gen` fences a stale release,
    /// which frees neither the key nor capacity). The key entry goes with
    /// its LAST worker, quarantine included: the worker really returned.
    fn release(&mut self, lease: &Lease) {
        let idx = lease.pool.pool_index();
        if let Some(state) = self.keys.get_mut(&lease.key) {
            if state.active.remove(&lease.gen) {
                self.live[idx] = self.live[idx].saturating_sub(1);
                if state.active.is_empty() {
                    self.keys.remove(&lease.key);
                }
            }
        }
    }

    fn in_flight(&self, key: &Path) -> bool {
        self.keys.get(key).is_some_and(|s| s.quarantined)
    }

    fn live(&self, pool: IoKind) -> usize {
        self.live[pool.pool_index()]
    }

    /// The pure pre-flight: what `acquire` would refuse right now.
    fn check(&self, key: &Path, pool: IoKind) -> Option<Refusal> {
        match self.keys.get(key) {
            Some(s) if s.quarantined => return Some(Refusal::Busy),
            Some(s) if s.active.len() >= MAX_PER_KEY => return Some(Refusal::Contended),
            _ => {}
        }
        (self.live(pool) >= pool.cap()).then_some(Refusal::Saturated)
    }
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

fn locked() -> MutexGuard<'static, Registry> {
    registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The last holder's drop releases the key -- however the worker closure
/// ended (return, panic, failed spawn); a holder that outlived the wait
/// keeps it quarantined until THEN.
impl Drop for Lease {
    fn drop(&mut self) {
        locked().release(self);
    }
}

/// `Some(Refused(Busy))` while a worker for `key` is quarantined (in
/// flight past its wait). Pure lookup: the pre-flight of production is
/// [`preflight`] (one lock, no re-entry); the cases observe the quarantine
/// through this one.
#[cfg_attr(not(test), allow(dead_code))] // production reads the verdict through `preflight`
pub(crate) fn refusal_for(key: &Path) -> Option<IsolatedError> {
    locked()
        .in_flight(key)
        .then_some(IsolatedError::Refused(Refusal::Busy))
}

/// Workers currently in flight in `pool`, hung or not (the parked set).
#[cfg_attr(not(test), allow(dead_code))] // the timeout log carries the count
pub(crate) fn live_workers(pool: IoKind) -> usize {
    locked().live(pool)
}

/// The one-shot lease of a SYNCHRONOUS caller (`Attempt::drop` cannot
/// await): lease `key` EXCLUSIVELY for `pool` now, or report the refusal.
/// `Busy` covers a quarantined key AND a key with any live worker (parked
/// inside its budget included): a drop-path cleaner must never touch the
/// paths a live staging/teardown worker owns. `Ok` holds the key until the
/// returned `Arc` drops -- exactly like a dispatched worker.
pub(crate) fn try_acquire_exclusive(key: PathBuf, pool: IoKind) -> Result<Arc<Lease>, Refusal> {
    locked().acquire_exclusive(key, pool).map(Arc::new)
}

/// Quarantine the key of a lease whose HELPER (not a worker) was killed at
/// its bound -- `mount.nfs` / `umount -l` in the workspace stage. The
/// helper process is gone, but the kernel RPC it started can neither be
/// cancelled nor observed, so the key gets the SAME refuse-until-settled
/// fence a timed-out worker's key gets: the lease is moved to a detached
/// thread that holds it for `hold`, then drops it (the LAST holder's drop
/// releases the key -- the generation fence of [`Registry::quarantine`] is
/// untouched). Bounded, unlike a worker's quarantine, because there is no
/// worker left to return; still long enough that the next attempt is not
/// sent into the mount the killed helper may still be settling.
pub(crate) fn quarantine_for(lease: Arc<Lease>, hold: Duration) {
    locked().quarantine(&lease);
    std::thread::spawn(move || {
        std::thread::sleep(hold);
        drop(lease);
    });
}

/// The pre-flight check of `try_hardened` BEFORE any workspace work and
/// again before the Running write: `Refused(Busy)` while a worker for
/// `key` is quarantined, `Refused(Saturated)` when the pool is at its cap
/// -- so a saturated node never spawns a broker just to tear it down.
/// Contention is NOT reported (a contended dispatch waits instead). Pure
/// lookup; `acquire_within` re-checks under its lock, so the pre-flight
/// only saves work, it grants nothing.
pub(crate) fn preflight(key: &Path, pool: IoKind) -> Option<IsolatedError> {
    // The verdict leaves the lock BEFORE it is mapped: a match on
    // `locked().check(..)` keeps the guard alive across the arms, and the
    // Busy arm once re-locked through `refusal_for` -- a self-deadlock on
    // the process-wide registry the first time a key was quarantined.
    let verdict = locked().check(key, pool);
    match verdict {
        Some(Refusal::Busy) => Some(IsolatedError::Refused(Refusal::Busy)),
        Some(Refusal::Saturated) => Some(IsolatedError::Refused(Refusal::Saturated)),
        Some(Refusal::Contended) | None => None,
    }
}

/// Deterministic hang injection for the tests: a gated worker parks BEFORE
/// its op until the test releases it -- never a real NFS stall. A no-op
/// in production builds (split off for the file-size budget).
#[path = "agent_sandbox_workspace_io_hook.rs"]
pub(crate) mod test_hook;

#[cfg(test)] // the executor + quarantine cases (gate-driven, no real stall)
#[path = "agent_sandbox_workspace_io_tests.rs"]
mod tests;
