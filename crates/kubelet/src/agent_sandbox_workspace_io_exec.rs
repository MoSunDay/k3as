//! The EXECUTOR half of the isolated sandbox-I/O executor, split out of
//! `agent_sandbox_workspace_io.rs` for the file-size budget: the bounded
//! lease wait ([`acquire_within`]), the detached worker run + quarantine
//! ([`run_leased`]) and the one-call form ([`run_isolated`]). The pools,
//! verdicts and registry live in the parent and `kind`.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::test_hook;
use super::{locked, IoKind, IsolatedError, Lease, Refusal};

/// How often a contended/saturated dispatch re-checks the registry while
/// it waits out the step budget (cheap: one lock + map lookup).
const ACQUIRE_POLL: Duration = Duration::from_millis(25);

/// The least budget a dispatch must still have to be worth a worker
/// (bug-sweep). `run_isolated` / `run_isolated_exclusive` share ONE budget
/// between the slot wait and the op, and the acquire loop only returns at
/// its deadline when the pool never freed up -- leaving `remaining` at ~0.
/// Dispatching on that spawned a worker whose `timeout(≈0)` expired at
/// once: a spurious `TimedOut`, a QUARANTINED key and backoff growth while
/// the op was about to run (or running with nobody waiting). Below the
/// floor the dispatch is refused instead -- the retryable `Saturated`
/// shape, never a quarantine; `Stage::run` refuses a zero budget the same
/// way.
pub(crate) const MIN_DISPATCH_BUDGET: Duration = Duration::from_millis(250);

/// What is left of the step budget for the op itself, or the retryable
/// `Saturated` refusal ("nothing dispatched") when the slot wait consumed
/// it: no worker is spawned, nothing is quarantined, and the caller's
/// lease drops with the early return (the key is free). Pure.
fn budget_left(remaining: Duration) -> Result<Duration, IsolatedError> {
    if remaining < MIN_DISPATCH_BUDGET {
        Err(IsolatedError::Refused(Refusal::Saturated))
    } else {
        Ok(remaining)
    }
}

/// Lease `key` for `pool`, waiting at most `max_wait` for a slot when the
/// key merely CONTENDS or its pool is saturated (a healthy burst frees up
/// in well under a second; no spurious Pending). A QUARANTINED key is
/// refused at once -- waiting on a wedged path is exactly what must not
/// happen.
pub(crate) async fn acquire_within(
    key: PathBuf,
    pool: IoKind,
    max_wait: Duration,
) -> Result<Arc<Lease>, IsolatedError> {
    let deadline = Instant::now() + max_wait;
    loop {
        let refused = {
            let mut reg = locked();
            match reg.acquire(key.clone(), pool) {
                Ok(lease) => return Ok(Arc::new(lease)),
                Err(Refusal::Busy) => return Err(IsolatedError::Refused(Refusal::Busy)),
                Err(r) => r,
            }
        };
        if Instant::now() >= deadline {
            return Err(IsolatedError::Refused(refused));
        }
        tokio::time::sleep(ACQUIRE_POLL.min(deadline.saturating_duration_since(Instant::now())))
            .await;
    }
}

/// Run `op` once on a detached thread under the lease (see the module
/// docs). `Ok(v)` = the op's own result; the async side never applies a
/// result that arrives after the wait. On expiry the lease -- still held
/// by the parked worker -- turns into the key's quarantine.
pub(crate) async fn run_leased<T, F>(
    lease: &Arc<Lease>,
    wait: Duration,
    op: F,
) -> Result<T, IsolatedError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let started = Instant::now();
    let worker_key = lease.key.clone();
    // The worker holds its OWN Arc: the key stays leased (quarantined)
    // until the op really returned -- also when the async side is long
    // gone. It drops BEFORE the result is sent, so an observed result
    // never races a still-leased key.
    let worker_lease = Arc::clone(lease);
    let worker = std::thread::Builder::new()
        .name("init-pro-sbx-io".to_string())
        .spawn(move || {
            test_hook::park(&worker_key);
            let out = op();
            drop(worker_lease);
            if tx.send(out).is_err() {
                tracing::info!(target: "init-pro", key = %worker_key.display(),
                    took = ?started.elapsed(),
                    "T7.7 quarantined sandbox I/O worker returned; its key is released (Q63)");
            }
        });
    // A failed spawn drops the closure (with its Arc): the async side's Arc
    // is the last one, so the key is free as soon as this returns.
    worker.map_err(IsolatedError::Worker)?;
    match tokio::time::timeout(wait, rx).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err(IsolatedError::Worker(io::Error::other(
            "sandbox I/O worker exited without a result (panic)",
        ))),
        Err(_) => {
            let in_flight = locked().live(lease.pool);
            locked().quarantine(lease);
            tracing::warn!(target: "init-pro", key = %lease.key.display(), waited = ?wait,
                pool = ?lease.pool, in_flight,
                "T7.7 sandbox I/O timed out; the worker is quarantined until it returns \
                 (Q63: a kernel I/O cannot be cancelled, nothing pretends to kill it)");
            Err(IsolatedError::TimedOut(started.elapsed()))
        }
    }
}

/// Lease `key` EXCLUSIVELY for `pool`, waiting at most `max_wait` for the
/// POOL while ANY live worker of the key refuses at once (`Busy`): the
/// form a cleanup step uses, which must never run beside a live worker of
/// the same key (the teardown release beside a staging worker).
pub(crate) async fn acquire_exclusive_within(
    key: PathBuf,
    pool: IoKind,
    max_wait: Duration,
) -> Result<Arc<Lease>, IsolatedError> {
    let deadline = Instant::now() + max_wait;
    loop {
        let refused = {
            let mut reg = locked();
            match reg.acquire_exclusive(key.clone(), pool) {
                Ok(lease) => return Ok(Arc::new(lease)),
                Err(Refusal::Busy) => return Err(IsolatedError::Refused(Refusal::Busy)),
                Err(r) => r,
            }
        };
        if Instant::now() >= deadline {
            return Err(IsolatedError::Refused(refused));
        }
        tokio::time::sleep(ACQUIRE_POLL.min(deadline.saturating_duration_since(Instant::now())))
            .await;
    }
}

/// [`acquire_exclusive_within`] + [`run_leased`] under ONE budget: the
/// cleanup-step form. A live/quarantined key is refused at once and left
/// to the next safe retry; only pool saturation waits inside `wait`.
pub(crate) async fn run_isolated_exclusive<T, F>(
    key: PathBuf,
    pool: IoKind,
    wait: Duration,
    op: F,
) -> Result<T, IsolatedError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let deadline = Instant::now() + wait;
    let lease = acquire_exclusive_within(key, pool, wait).await?;
    let remaining = budget_left(deadline.saturating_duration_since(Instant::now()))?;
    run_leased(&lease, remaining, op).await
}

/// [`acquire_within`] + [`run_leased`] under ONE budget: the slot wait and
/// the op share `wait`. The one-call form every single-step caller uses.
pub(crate) async fn run_isolated<T, F>(
    key: PathBuf,
    pool: IoKind,
    wait: Duration,
    op: F,
) -> Result<T, IsolatedError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let deadline = Instant::now() + wait;
    let lease = acquire_within(key, pool, wait).await?;
    let remaining = budget_left(deadline.saturating_duration_since(Instant::now()))?;
    run_leased(&lease, remaining, op).await
}
