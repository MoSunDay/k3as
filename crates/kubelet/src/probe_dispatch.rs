//! Probe DISPATCH (T4.2 Sprint 20 S1 / T4.8 handlers; second-round
//! review): the bounded, concurrent dispatcher behind `runner::probe_pass`
//! -- one task per due probe, results folded by sequence number and pod
//! incarnation. The handler runners themselves are `probes::run`.
//!
//! Before this module the pass awaited every due probe INLINE, one after
//! another: a wedged endpoint held the whole sync cycle for its
//! `timeoutSeconds` (an unbounded `u32` knob) and N due probes cost the
//! SUM of their timeouts -- scheduling, status writes and liveness restarts
//! all queued behind the slowest probe. Now the pass dispatches due probes
//! as independent tasks, bounded by [`MAX_PROBES_IN_FLIGHT`], and waits at
//! most one sync period ([`ProbeDispatcher::with_budget`], capped by
//! [`PROBE_PASS_BUDGET`]) -- and never past the earliest in-flight probe's
//! own expiry -- for their results:
//!
//! * a result landing inside the wait folds into its tracker at once (the
//!   same cycle writes the status, as the inline pass did);
//! * a result landing later stays in the dispatcher's channel and folds at
//!   the start of the NEXT pass (one sync period late, never lost);
//! * a probe whose task reports nothing by `timeoutSeconds + slack`
//!   ([`EXPIRY_SLACK`]) is a FAILURE observed at that pass -- upstream: a
//!   timed-out probe is a failed probe -- and its eventual result is
//!   dropped through the per-dispatch sequence number.
//!
//! Folding is fenced on the pod incarnation
//! ([`PodProbeState::tracks_incarnation`]): a result probed against a
//! restarted container or a deleted-and-recreated pod never touches the
//! new incarnation's trackers. Nothing here panics; errors are values.
//!
//! Third-round review -- FAIR dispatch ([`DueProbe`] / [`order_due`]): the
//! pass collects every due probe first and dispatches them oldest-due
//! first (deterministic key tie-break), instead of walking the pod map in
//! `BTreeMap` order. With more due probes than [`MAX_PROBES_IN_FLIGHT`] the
//! fixed order starved the lexicographic tail for as long as the head
//! stayed due (period <= sync period); the due age rotates the cap across
//! pods, and the seq + incarnation fences and the pass budget are
//! unchanged.
//!
//! Bug sweep -- STARTUP GATE ([`dispatchable`] / [`startup_latched`]): the
//! pass consults the gate before it arms or dispatches a probe. While a
//! startup probe is declared and has not Succeeded, liveness and readiness
//! are not dispatched (a slow-starting app used to accumulate liveness
//! Failures and restart the instant startup passed, and readiness flapped);
//! once startup Succeeded it is not dispatched again and a late Startup
//! result -- a fold or an expiry -- is ignored instead of downgrading the
//! tracker to Unknown (NotReady, liveness restart blocked for good).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::cri_backend::CriBackend;
use crate::probes::run::run_exec_probe;
use crate::probes::{
    run_http_probe, run_tcp_probe, ContainerProbeState, PodProbeState, ProbeHandler, ProbeKind,
    ProbeSpec,
};

/// Most probes running at once across all pods. Beyond the cap a due probe
/// simply stays due and a later pass dispatches it OLDEST FIRST
/// ([`order_due`], third-round review): the cap rotates across pods
/// instead of starving the pod map's tail (a fairness bound, not a
/// correctness one).
pub(crate) const MAX_PROBES_IN_FLIGHT: usize = 32;

/// Longest one pass may wait for results (the hard cap; the runner bounds
/// it further by its sync period, see [`ProbeDispatcher::with_budget`]).
/// Fast probes fold in the same cycle; anything slower folds at the next
/// pass instead of stretching the cycle.
pub(crate) const PROBE_PASS_BUDGET: Duration = Duration::from_secs(5);

/// Grace past `timeoutSeconds` before an in-flight probe that reported
/// nothing is declared failed (task scheduling jitter, never a hang).
pub(crate) const EXPIRY_SLACK: Duration = Duration::from_millis(250);

/// Identity of one dispatched probe: the pod incarnation (key + uid), the
/// container, the probe kind and the LIVE container id -- so a restarted
/// container dispatches afresh while the stale probe's result is dropped.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ProbeKey {
    pub pod_key: String,
    pub uid: String,
    pub container: String,
    pub kind: ProbeKind,
    pub container_id: String,
}

/// One dispatched-but-unfolded probe.
#[derive(Debug, Clone)]
struct InFlight {
    /// Dispatch generation: only the result carrying THIS number may fold.
    seq: u64,
    /// Container attempt the probe ran against (part of the incarnation).
    attempt: u32,
    /// The declaration the probe was dispatched under (thresholds/period
    /// for the fold; timeout for the expiry).
    spec: ProbeSpec,
    dispatched_at: Instant,
}

impl InFlight {
    fn expires_at(&self) -> Instant {
        self.dispatched_at
            + Duration::from_secs(u64::from(self.spec.timeout_seconds))
            + EXPIRY_SLACK
    }
}

/// A finished probe on its way back to the dispatcher.
#[derive(Debug, Clone)]
pub(crate) struct ProbeResult {
    key: ProbeKey,
    seq: u64,
    ok: bool,
    error: Option<String>,
}

/// One due probe the pass collected but has not dispatched yet (the fair
/// order is decided over ALL of them, never in pod-map order).
#[derive(Debug, Clone)]
pub(crate) struct DueProbe {
    pub key: ProbeKey,
    pub attempt: u32,
    pub spec: ProbeSpec,
    pub host: String,
    /// The tracker's `next_probe_at` (unix seconds) = the DUE AGE. Oldest
    /// first: a probe the cap kept waiting is served before a probe that
    /// just became due, so the tail of a large due set cannot starve.
    pub due_at: u64,
}

/// Deterministic fair order (third-round review): due age ascending, then
/// the full [`ProbeKey`] (pod, uid, container, kind, container id) as the
/// stable tie-break. The old pass dispatched in `BTreeMap` pod order, so
/// with more due probes than [`MAX_PROBES_IN_FLIGHT`] the lexicographic
/// tail never ran while the head stayed due. Here a dispatched probe leaves
/// the due set (`Tracker::observe` arms `next_probe_at = now + period`),
/// so its due age resets and the oldest survivors are served next pass.
pub(crate) fn order_due(due: &mut [DueProbe]) {
    due.sort_by(|a, b| a.due_at.cmp(&b.due_at).then_with(|| a.key.cmp(&b.key)));
}

/// The startup GATE (bug-sweep; upstream `startupProbe` semantics): may a
/// probe of `kind` be dispatched for this container RIGHT NOW? Pure over the
/// tracker view.
///
/// While a startup probe is DECLARED and has not Succeeded yet (no tracker
/// at all, Unknown or Failure), `Liveness` and `Readiness` are not
/// dispatched: before, they ran from container start, so a slow-starting app
/// accumulated liveness Failures and restarted the instant startup finally
/// succeeded, and readiness flapped while startup still owned the gate.
/// Once startup Succeeded, `Startup` itself is no longer dispatched: it ran
/// to its first Success and is done for this incarnation. A container
/// without a startup probe dispatches every declared kind as before.
pub(crate) fn dispatchable(
    state: &ContainerProbeState,
    kind: ProbeKind,
    startup_declared: bool,
) -> bool {
    let gate_open = startup_declared && !state.is_startup_ok(true);
    match kind {
        ProbeKind::Startup => gate_open,
        ProbeKind::Liveness | ProbeKind::Readiness => !gate_open,
    }
}

/// The startup LATCH (bug-sweep): `true` for a Startup probe whose tracker
/// already SUCCEEDED for the live incarnation. Its late result (a dispatch
/// that raced the Success fold, or one declared failed by expiry) must be
/// IGNORED, not observed: a Failure would downgrade the tracker to Unknown
/// -- pod NotReady, and `liveness_failed` (which needs startup Success)
/// blocked for good. Pure read over the tracker map.
pub(crate) fn startup_latched(probes: &PodProbeState, key: &ProbeKey) -> bool {
    key.kind == ProbeKind::Startup && probes.is_startup_ok(&key.pod_key, &key.container, true)
}

/// Per-sync-task probe dispatcher: the in-flight bookkeeping plus the
/// channel the spawned probe tasks report on. Owned by `sync_task`, passed
/// down each cycle -- the receiver outlives the pass so late results have
/// somewhere to land.
#[derive(Debug)]
pub(crate) struct ProbeDispatcher {
    in_flight: BTreeMap<ProbeKey, InFlight>,
    next_seq: u64,
    /// How long one pass waits for results at most ([`PROBE_PASS_BUDGET`]
    /// unless bounded by the runner's sync period).
    budget: Duration,
    tx: mpsc::UnboundedSender<ProbeResult>,
    rx: mpsc::UnboundedReceiver<ProbeResult>,
}

impl Default for ProbeDispatcher {
    fn default() -> Self {
        Self::with_budget(PROBE_PASS_BUDGET)
    }
}

impl ProbeDispatcher {
    /// A dispatcher whose pass never waits longer than `budget` (capped by
    /// [`PROBE_PASS_BUDGET`]). The runner passes its sync period, so a slow
    /// probe can stretch a cycle by at most one more period.
    pub(crate) fn with_budget(budget: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            in_flight: BTreeMap::new(),
            next_seq: 1,
            budget: budget.min(PROBE_PASS_BUDGET),
            tx,
            rx,
        }
    }

    /// Number of probes dispatched and not yet folded/expired.
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// True when `key` has a probe running: its tracker stays due but must
    /// not be dispatched again before that result (or its expiry) folds.
    pub(crate) fn is_running(&self, key: &ProbeKey) -> bool {
        self.in_flight.contains_key(key)
    }

    /// True at the cap (nothing more may be dispatched this pass).
    pub(crate) fn is_full(&self) -> bool {
        self.in_flight.len() >= MAX_PROBES_IN_FLIGHT
    }

    /// Drop bookkeeping for pods no longer desired; their late results
    /// find no entry and are discarded.
    pub(crate) fn prune(&mut self, wanted: &BTreeSet<String>) {
        self.in_flight
            .retain(|key, _| wanted.contains(&key.pod_key));
    }

    /// Dispatch `spec` as an independent task against the pod IP `host`
    /// (`exec_ctl` for exec probes). Returns `false` at the cap -- nothing
    /// is spawned and the probe stays due.
    pub(crate) fn dispatch(
        &mut self,
        key: ProbeKey,
        attempt: u32,
        spec: &ProbeSpec,
        host: &str,
        exec_cri: Option<&Arc<dyn CriBackend>>,
    ) -> bool {
        if self.is_full() {
            return false;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.in_flight.insert(
            key.clone(),
            InFlight {
                seq,
                attempt,
                spec: spec.clone(),
                dispatched_at: Instant::now(),
            },
        );
        let task = run_probe(key, seq, spec.clone(), host.to_string(), exec_cri.cloned());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(task.await); // a closed channel = the loop is gone: drop
        });
        true
    }

    /// Fold every result that has already landed (non-blocking): the late
    /// results of earlier passes plus anything that raced the walk.
    pub(crate) fn drain(&mut self, probes: &mut PodProbeState, now: u64) {
        while let Ok(res) = self.rx.try_recv() {
            self.fold(res, probes, now);
        }
    }

    /// Declare every in-flight probe past its expiry failed (upstream
    /// `timeoutSeconds` semantics) and forget it; its task's eventual
    /// result is dropped by the sequence fence. The startup latch applies
    /// too: an overdue Startup dispatch is forgotten, never observed, once
    /// the tracker already Succeeded.
    pub(crate) fn expire(&mut self, probes: &mut PodProbeState, now: u64) {
        let overdue: Vec<ProbeKey> = self
            .in_flight
            .iter()
            .filter(|(_, e)| e.expires_at() <= Instant::now())
            .map(|(k, _)| k.clone())
            .collect();
        for key in overdue {
            let Some(entry) = self.in_flight.remove(&key) else {
                continue;
            };
            if !probes.tracks_incarnation(
                &key.pod_key,
                &key.uid,
                &key.container,
                &key.container_id,
                entry.attempt,
            ) {
                continue; // dead incarnation: nothing to fail
            }
            if startup_latched(probes, &key) {
                continue; // startup already Succeeded: a late expiry is not a result
            }
            tracing::debug!(
                target: "init-pro",
                pod = %key.pod_key,
                container = %key.container,
                kind = ?key.kind,
                timeout_secs = entry.spec.timeout_seconds,
                "kubelet: probe timed out"
            );
            probes
                .entry(&key.pod_key, &key.container)
                .tracker(key.kind)
                .observe(false, now, &entry.spec);
        }
    }

    /// Wait for in-flight results: until they have all folded, the earliest
    /// expiry passes, or the pass budget is spent -- whichever comes first.
    /// Results that land after this fold at the next pass's `drain`.
    pub(crate) async fn settle(&mut self, probes: &mut PodProbeState, now: u64) {
        let cap = Instant::now() + self.budget;
        while let Some(until) = self.in_flight.values().map(InFlight::expires_at).min() {
            let until = until.min(cap);
            let waited =
                tokio::time::timeout_at(tokio::time::Instant::from_std(until), self.rx.recv())
                    .await;
            match waited {
                Err(_elapsed) => break, // budget or expiry reached
                Ok(None) => break,      // no sender can exist: nothing more lands
                Ok(Some(res)) => self.fold(res, probes, now),
            }
        }
        // Whatever the wait ended on, an overdue probe is a failure NOW
        // (same cycle), not at the next pass.
        self.expire(probes, now);
    }

    /// Fold one landed result. Only the dispatch it answers (`seq`) may
    /// touch a tracker, and only if the incarnation it probed is still the
    /// one the trackers describe -- and never a Startup result behind the
    /// latch ([`startup_latched`]).
    fn fold(&mut self, res: ProbeResult, probes: &mut PodProbeState, now: u64) {
        if self.in_flight.get(&res.key).map(|e| e.seq) != Some(res.seq) {
            return; // expired/superseded dispatch: the tracker moved on
        }
        let Some(entry) = self.in_flight.remove(&res.key) else {
            return;
        };
        let live = probes.tracks_incarnation(
            &res.key.pod_key,
            &res.key.uid,
            &res.key.container,
            &res.key.container_id,
            entry.attempt,
        );
        // Startup latch (bug-sweep): a result of a dispatch that raced the
        // Success fold is consumed here but never observed (no downgrade).
        let observed = live && !startup_latched(probes, &res.key);
        if let Some(error) = res.error.filter(|_| !res.ok && observed) {
            tracing::debug!(
                target: "init-pro",
                pod = %res.key.pod_key,
                container = %res.key.container,
                error = %error,
                "kubelet: probe failed"
            );
        }
        if observed {
            probes
                .entry(&res.key.pod_key, &res.key.container)
                .tracker(res.key.kind)
                .observe(res.ok, now, &entry.spec);
        }
    }
}

/// One probe execution (the pass's former inline `match`): HTTP/TCP dial
/// the pod IP (`host`), exec runs in the dispatched container id via the
/// staged-crictl seam. Every outcome is a value; `Invalid` is unreachable
/// (the pass filters unusable declarations before dispatching).
async fn run_probe(
    key: ProbeKey,
    seq: u64,
    spec: ProbeSpec,
    host: String,
    exec_cri: Option<Arc<dyn CriBackend>>,
) -> ProbeResult {
    let timeout = Duration::from_secs(u64::from(spec.timeout_seconds));
    let res = match &spec.handler {
        ProbeHandler::HttpGet(g) => run_http_probe(g, &host, g.port, timeout).await,
        ProbeHandler::TcpSocket(t) => run_tcp_probe(&host, t.port, timeout).await,
        ProbeHandler::Exec(e) => {
            run_exec_probe(exec_cri.as_ref(), &key.container_id, &e.command, timeout).await
        }
        ProbeHandler::Invalid(reason) => Err(format!("invalid probe cannot run: {reason}")),
    };
    ProbeResult {
        key,
        seq,
        ok: res.is_ok(),
        error: res.err(),
    }
}

#[cfg(test)]
#[path = "probe_dispatch_tests.rs"] // fold fences / expiry / budget cases (file size limit)
mod tests;

#[cfg(test)]
#[path = "probe_dispatch_pass_tests.rs"] // pass over sockets: budget / fairness (file size limit)
mod pass_tests;

#[cfg(test)]
#[path = "probe_dispatch_retire_tests.rs"] // pass-level retirement/expiry fences (file size limit)
mod retire_tests;
