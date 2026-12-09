//! Node-side `Agent` execution loops (TODO **T7.1** Phase B / B1,
//! decisions **Q35** + **Q37**).
//!
//! Mirrors the pod loops in [`crate::runner`]: LIST + WATCH
//! `/apis/init-pro.io/v1/agents` with CLIENT-SIDE `spec.nodeName` filtering
//! (the apiserver ignores ListParams selectors -- G52), then per bound
//! Agent one execution attempt ([`crate::agent_exec::run_attempt`]: anyhome
//! workspace, staged `opencoder` subprocess per **D1**, merge-patch status
//! write-back -- agents have no `/status` subresource).
//!
//! Semantics (Q37): at-least-once. A runner restart finds an orphan
//! `Running` Agent, resets it to `Pending` (reason `Restarted`) and
//! re-executes -- tasks MUST be idempotent. A missing runner binary keeps
//! Agents `Pending` with `Ready=False, reason=RunnerMissing` (observable,
//! never fatal); deletion kills the subprocess and unmounts the workspace.
//! T7.7 (Q63): readiness is per path -- the hardened path needs the node
//! sandbox config + the hardened agent-runner, NOT the legacy runner
//! binary ([`runner_available`]), so a hardened-only node still runs
//! hardened Agents while its legacy Agents keep the RunnerMissing reason.
//! The `RunnerMissing` shortcut itself is per RECORD
//! ([`hardened_branch_owns`]): a hardened request on a node with NOTHING
//! staged still reaches the attempt and hears the actionable
//! `SandboxUnavailable` (a mandating node: `SandboxRequired`).
//!
//! Long-run hardening (C14): an Agent that stays Pending (`SandboxRequired`
//! / `SandboxUnavailable`, H2) is retried with a bounded exponential
//! backoff instead of every scan; the `killers` slot of an attempt is a
//! drop guard (H3) so a panicking attempt cannot pin it forever; the
//! per-attempt sandbox dirs of a crashed kubelet are swept at boot (H4).
//! No-overlap lease (T7.7 review, `agents_slot.rs`): a cancel SIGNALS the
//! attempt and its slot stays leased until the guard drops after the
//! attempt's teardown, and `SlotGuard::acquire` refuses an occupied key --
//! a replacement attempt (same-uid rebind or a new instance) never
//! overlaps the attempt it replaces; a pre-cancelled attempt writes no
//! Running status and spawns nothing (`agent_exec::attempt_alive`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{watch, Mutex};

use crate::agent_exec::status::{last_confirmed_body, patch_if_changed_when, PatchOutcome};
use crate::agent_exec::{dedupe_id, fail_cond, patch_if_changed, run_attempt, Written};
use crate::agent_objects as objs;
use crate::agent_sandbox::sweep_stale_attempt_dirs;
use crate::agent_sandbox_plan::retry_delay;
use crate::http::HttpJson;
use crate::watch_backoff::{log_watch_pause, watch_pause};

#[path = "agents_slot.rs"] // T7.7 review: token-fenced per-attempt kill-slot lease
mod slot;

#[cfg(test)] // the token-fence identity and the raw release path are test seams
pub(crate) use slot::release_slot;
pub(crate) use slot::{cancel_slot, install_reset_marker, Killers, SlotGuard};

/// One execution attempt budget (Q37 fault surface); overridable via
/// `INIT_PRO_AGENT_EXEC_TIMEOUT_SECS` (tests/e2e knob).
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(3600);
/// How often the run loop scans the desired map.
const RUN_PERIOD: Duration = Duration::from_millis(500);
/// The agent collection path (all namespaces; filtered client-side).
const AGENTS_PATH: &str = "/apis/init-pro.io/v1/agents";

/// Configuration for the agent runner (built by the `agent` CLI wiring).
#[derive(Debug, Clone)]
pub struct AgentRunnerConfig {
    pub server_url: String,
    pub node_name: String,
    pub data_dir: PathBuf,
    /// Staged LEGACY opencode runner binary (the Q37 subprocess path);
    /// `None` => `RunnerMissing` degradation. Not part of the Q63
    /// hardened containment stack (see [`runner_available`]).
    pub runner_bin: Option<PathBuf>,
    /// Staged HARDENED agent-runner binary (T7.7 D7, Q63) — the in-process
    /// gated runner executed inside the sandbox. `None` => hardened Agents
    /// stay Pending `SandboxUnavailable` (fail-closed; never the legacy
    /// subprocess and never an ungated runner).
    pub hardened_runner_bin: Option<PathBuf>,
    /// Fallback anyhome NFS address when an Agent carries no workspace
    /// annotation (`--anyhome-addr`; the single-node default needs no flag).
    pub anyhome_addr: Option<String>,
    /// One attempt budget (`INIT_PRO_AGENT_EXEC_TIMEOUT_SECS`).
    pub exec_timeout: Duration,
    /// T7.7 (Q63) node-side sandbox config; `None` keeps hardened Agents
    /// Pending (fail-closed) — never the legacy subprocess path.
    pub sandbox: Option<crate::agent_sandbox::SandboxNodeConfig>,
    /// Static apiserver bearer token (T1.3a, Q47 P3): the Agent watch and
    /// status merge-patches authenticate like the kubelet loops.
    pub server_token: Option<String>,
    /// T7.7 (Q63) long-run review: the bounded wait for ONE hardened sandbox
    /// I/O step (per-attempt staging, the policy write, the chmod walk, the
    /// audit read -- the latter capped at
    /// `agent_sandbox_plan::workspace::isolated::AUDIT_IO_WAIT_CAP`), and
    /// (H1/M1) the budget of the WHOLE workspace STAGE of BOTH exec paths --
    /// the hardened branch and the legacy Q37 runner: root mkdir, mount
    /// probe, (re)mount, scaffold share ONE lease keyed by the mount root.
    /// It also bounds the teardown's socket/dir release (L3). Every step
    /// runs on its own isolated thread; on expiry the attempt is torn down
    /// and stays Pending while the step's key is quarantined
    /// (`agent_sandbox_plan::workspace::isolated`).
    pub sandbox_io_wait: Duration,
}

impl AgentRunnerConfig {
    pub fn new(server_url: String, node_name: String, data_dir: PathBuf) -> Self {
        Self {
            server_url,
            node_name,
            data_dir,
            runner_bin: None,
            hardened_runner_bin: None,
            anyhome_addr: None,
            exec_timeout: exec_timeout_from_env().unwrap_or(DEFAULT_EXEC_TIMEOUT),
            server_token: None,
            sandbox: None,
            sandbox_io_wait: sandbox_io_wait_from_env()
                .unwrap_or(crate::agent_sandbox_plan::workspace::isolated::DEFAULT_IO_WAIT),
        }
    }
}

/// `INIT_PRO_AGENT_EXEC_TIMEOUT_SECS` (invalid values fall back to default).
pub(crate) fn exec_timeout_from_env() -> Option<Duration> {
    std::env::var("INIT_PRO_AGENT_EXEC_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// `INIT_PRO_AGENT_SANDBOX_IO_WAIT_SECS` (Q63 long-run review): the bounded
/// wait for ONE hardened sandbox I/O step -- an operator whose workspace
/// mount is slow but healthy raises it; a zero or invalid value falls back
/// to the default (a zero wait would quarantine every step at once).
pub(crate) fn sandbox_io_wait_from_env() -> Option<Duration> {
    parse_io_wait_secs(
        std::env::var("INIT_PRO_AGENT_SANDBOX_IO_WAIT_SECS")
            .ok()
            .as_deref(),
    )
}

/// Pure: a positive whole number of seconds, nothing else.
fn parse_io_wait_secs(raw: Option<&str>) -> Option<Duration> {
    raw.and_then(|v| v.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
}

/// What the run loop needs per Agent: the extracted view plus the raw
/// object (the workspace annotation is metadata-only, not in the view).
#[derive(Debug, Clone)]
pub(crate) struct AgentRecord {
    pub view: objs::AgentView,
    pub raw: Value,
}

type Desired = Arc<Mutex<BTreeMap<String, AgentRecord>>>;
/// H2 (C14): per-key Pending backoff of the run loop (keyed by
/// `namespace/name`; see [`PendingBackoff`] for the reset rules).
type Backoff = Arc<Mutex<BTreeMap<String, PendingBackoff>>>;

/// H2 (C14): consecutive Pending outcomes of one Agent and when to retry.
/// `object` is the object stamp ([`object_stamp`]: uid + verbatim spec)
/// the failures were counted for: a recreated OR spec-edited object starts
/// over (an operator fix must never wait out a 5 min cap), while the
/// runner's own STATUS writes keep it (a resourceVersion stamp would be
/// bumped by every such write and reset the curve each round).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingBackoff {
    object: String,
    failures: u32,
    next_retry: Instant,
}

/// Pure: the identity the backoff is counted for -- the uid plus the
/// verbatim `spec` (canonical JSON: serde_json sorts keys here, so LIST
/// and WATCH render the same bytes for the same stored spec).
fn object_stamp(raw: &Value) -> String {
    let uid = raw
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or("");
    let spec = raw
        .pointer("/spec")
        .map(Value::to_string)
        .unwrap_or_default();
    format!("{uid}#{spec}")
}

/// Pure: whether the loop must skip this Pending Agent right now.
fn backoff_active(entry: Option<&PendingBackoff>, stamp: &str, now: Instant) -> bool {
    match entry {
        Some(b) => b.object == stamp && now < b.next_retry,
        None => false,
    }
}

/// Pure: the state after one more consecutive Pending outcome (`prev`
/// counts only when it was recorded for the same object stamp).
fn backoff_after_failure(
    prev: Option<&PendingBackoff>,
    stamp: &str,
    now: Instant,
) -> PendingBackoff {
    let failures = match prev {
        Some(b) if b.object == stamp => b.failures.saturating_add(1),
        _ => 1,
    };
    PendingBackoff {
        object: stamp.to_string(),
        failures,
        next_retry: now + retry_delay(failures),
    }
}

/// Spawn the watch + run loops (same shape as [`crate::runner::spawn`]).
pub fn spawn_agent_runner(
    cfg: AgentRunnerConfig,
    shutdown: infra::Shutdown,
) -> Vec<tokio::task::JoinHandle<()>> {
    let client = match HttpJson::parse_for_agent(&cfg.server_url, Some(&cfg.data_dir), None) {
        Ok(c) => Arc::new(c.with_token(cfg.server_token.clone())),
        Err(e) => {
            tracing::error!(target: "init-pro", error = %e, "agent runner: bad server URL; not starting");
            return Vec::new();
        }
    };
    tracing::info!(
        target: "init-pro",
        node = %cfg.node_name,
        runner = ?cfg.runner_bin.as_ref().map(|p| p.display().to_string()),
        hardened_runner = ?cfg.hardened_runner_bin.as_ref().map(|p| p.display().to_string()),
        sandbox_config = cfg.sandbox.is_some(),
        hardened_stack_ready = crate::agent_sandbox::hardened_stack_ready(
            cfg.sandbox.is_some(),
            cfg.hardened_runner_bin.is_some()
        ),
        "agent runner starting (T7.1 Phase B, Q37)"
    );
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::new()));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    // H4 (C14): boot sweep BEFORE the loops start, so no attempt of this
    // boot can race it (bounded: only `<data>/agent-sandbox/<id>` trees
    // whose engine socket is gone; the data dir is small at boot).
    let swept = sweep_stale_attempt_dirs(&cfg.data_dir);
    if swept > 0 {
        tracing::info!(target: "init-pro", swept,
            "agent runner: removed stale sandbox attempt dirs (C14)");
    }
    vec![
        tokio::spawn(watch_task(
            client.clone(),
            cfg.node_name.clone(),
            desired.clone(),
            killers.clone(),
            shutdown.clone(),
        )),
        tokio::spawn(run_task(
            client,
            Arc::new(cfg),
            desired,
            killers,
            written,
            shutdown,
        )),
    ]
}

/// Task 1: LIST + watch the agent collection (client-side nodeName filter).
/// D (K10): the re-LIST pause backs off along the shared curve
/// ([`watch_pause`]: 500 ms doubling to 5 min, reset by a cycle that ran
/// over a minute) instead of a flat 500 ms -- an apiserver that is down
/// costs one request per pause, not two per second.
async fn watch_task(
    client: Arc<HttpJson>,
    node_name: String,
    desired: Desired,
    killers: Killers,
    shutdown: infra::Shutdown,
) {
    let mut failures = 0u32;
    loop {
        if shutdown.is_triggered() {
            return;
        }
        let started = Instant::now();
        let ended = match watch_cycle(&client, &node_name, &desired, &killers, &shutdown).await {
            Ok(()) => None,
            Err(_) if shutdown.is_triggered() => return,
            Err(e) => Some(e),
        };
        let (streak, pause) = watch_pause(failures, started.elapsed());
        failures = streak;
        if let Some(e) = ended {
            log_watch_pause("agent runner: watch", &e, failures, pause);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

async fn watch_cycle(
    client: &HttpJson,
    node_name: &str,
    desired: &Desired,
    killers: &Killers,
    shutdown: &infra::Shutdown,
) -> Result<(), String> {
    let (code, list) = client
        .get_json(AGENTS_PATH)
        .await
        .map_err(|e| e.to_string())?;
    if code != 200 {
        return Err(format!("agent LIST returned {code}"));
    }
    let mut map = BTreeMap::new();
    for item in list
        .pointer("/items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if objs::agent_node(item).as_deref() != Some(node_name) {
            continue;
        }
        if let Some(view) = objs::agent_view(item) {
            let key = view.key.clone();
            map.insert(
                key,
                AgentRecord {
                    view,
                    raw: item.clone(),
                },
            );
        }
    }
    // A DELETE missed during a watch gap still kills an in-flight execution.
    let live: BTreeSet<String> = map.keys().cloned().collect();
    let stale: Vec<String> = killers
        .lock()
        .await
        .keys()
        .filter(|k| !live.contains(*k))
        .cloned()
        .collect();
    for key in stale {
        cancel_slot(killers, &key, None, false).await;
    }
    // A same-name object re-created under another uid is "live", so the
    // stale sweep above keeps its key -- signal the OLD instance's attempt
    // explicitly (Q37 review). Its slot stays leased until its teardown
    // is over, and only then does the new instance's attempt start (the
    // no-overlap lease, `agents_slot.rs`).
    for (key, record) in &map {
        // L4: the relisted body is the reset's own write only when it says
        // so (`Pending`/`Restarted`); a Running record leaves the marker.
        let reset_echo = objs::is_reset_echo(&record.raw);
        cancel_slot(killers, key, Some(&record.view.uid), reset_echo).await;
    }
    *desired.lock().await = map;
    let rv = list
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap_or("0");
    let mut conn = client
        .watch(&format!("{AGENTS_PATH}?watch=1&resourceVersion={rv}"))
        .await
        .map_err(|e| e.to_string())?;
    loop {
        let line = tokio::select! {
            _ = shutdown.cancelled() => return Err("shutdown".into()),
            line = conn.next_line() => line,
        };
        let Some(line) = line else {
            return Err("watch stream ended".into());
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let typ = ev.pointer("/type").and_then(Value::as_str).unwrap_or("");
        let obj = ev.pointer("/object").cloned().unwrap_or(Value::Null);
        let Some(key) = objs::agent_key(&obj) else {
            continue;
        };
        // DELETED is node-independent (a delete must never be swallowed by
        // the binding filter): forget the desired entry and kill the
        // attempt NOW (Q37; the relist path above stays the backstop).
        if typ == "DELETED" {
            desired.lock().await.remove(&key);
            cancel_slot(killers, &key, None, false).await;
            continue;
        }
        // Bound elsewhere / unbound by a MODIFIED (or ADDED for another
        // node): this event must not ENTER the desired map (Q37: an
        // unfiltered insert let a foreign node execute a bound agent in
        // the e2e). When the entry was OURS, the stale desired record is
        // dropped and its attempt cancelled at once instead of waiting
        // for the next relist (Q37 review; the relist path above stays
        // the backstop). NOTE: this check runs BEFORE the insert, never
        // after an early `continue` -- otherwise the unbind is never seen.
        if objs::agent_node(&obj).as_deref() != Some(node_name) {
            let was_ours = desired.lock().await.remove(&key).is_some();
            if was_ours {
                tracing::debug!(agent = %key, "agent unbound from this node: cancelling the attempt");
                cancel_slot(killers, &key, None, false).await;
            }
            continue;
        }
        if let Some(view) = objs::agent_view(&obj) {
            // Re-create delivered as MODIFIED (DELETE missed): only the OLD
            // instance's slot is cancelled; the new record replaces it.
            // L4: the same instance's echo clears a reset marker only when
            // it IS the reset's own `Pending`/`Restarted` write.
            cancel_slot(killers, &key, Some(&view.uid), objs::is_reset_echo(&obj)).await;
            desired
                .lock()
                .await
                .insert(key, AgentRecord { view, raw: obj });
        }
    }
}

/// Task 2: scan the desired map, drive every Pending Agent through one
/// execution attempt (unbounded concurrency: one OS process per Agent,
/// disjoint workspaces, Q37).
async fn run_task(
    client: Arc<HttpJson>,
    cfg: Arc<AgentRunnerConfig>,
    desired: Desired,
    killers: Killers,
    written: Written,
    shutdown: infra::Shutdown,
) {
    let missing_reported: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let backoff: Backoff = Arc::new(Mutex::new(BTreeMap::new()));
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(RUN_PERIOD) => {}
        }
        let snapshot: Vec<AgentRecord> = desired.lock().await.values().cloned().collect();
        prune_backoff(&backoff, &snapshot).await;
        prune_instance_caches(&written, &missing_reported, &snapshot).await;
        for record in snapshot {
            let view = &record.view;
            if view.phase == objs::PHASE_RUNNING && !killers.lock().await.contains_key(&view.key) {
                reset_orphan(&client, &written, &killers, view).await;
                continue;
            }
            if view.phase != objs::PHASE_PENDING {
                continue; // terminal or already handled
            }
            if killers.lock().await.contains_key(&view.key) {
                continue; // executing or reset in flight
            }
            // H2 (C14): a Pending Agent that keeps failing waits out its
            // backoff (500 ms doubling to 5 min) before the next attempt.
            let stamp = object_stamp(&record.raw);
            if backoff_active(backoff.lock().await.get(&view.key), &stamp, Instant::now()) {
                continue;
            }
            // Q63 final review: per record. The legacy shortcut must not
            // swallow a record the hardened branch of `run_attempt` owns
            // (`spec.sandbox` present, or the node mandates hardening):
            // that branch reports `SandboxUnavailable` /
            // `SandboxSpecInvalid` / `SandboxRequired` instead (fail-closed
            // either way; it never spawns the legacy subprocess).
            if !runner_available(&cfg) && !hardened_branch_owns(&cfg, &record.raw) {
                report_missing_runner(&client, &written, &missing_reported, view).await;
                continue;
            }
            // H3 (C14): the slot lives exactly as long as the guard below.
            // T7.7 no-overlap review: `acquire` REFUSES an occupied key --
            // the cancelled previous attempt (same uid rebind or a new
            // instance) still leases it until its guard drops after its
            // teardown -- so a replacement never overlaps it. The next
            // scan retries once the key is free.
            let Some((slot, rx)) = SlotGuard::acquire(killers.clone(), &view.key, &view.uid).await
            else {
                tracing::debug!(target: "init-pro", agent = %view.key,
                    "agent key still leased by the previous attempt; spawn deferred");
                continue;
            };
            // Re-check AFTER holding the slot (Q37 review): an unbind /
            // delete / re-create that landed between the snapshot above and
            // the acquire either already cancelled this very slot (the
            // watch removes the desired entry FIRST, so the check below
            // sees it) or lands after it (the watch then cancels the slot
            // and the attempt's receiver says die). A stale record never
            // spawns on the strength of a pre-event snapshot alone.
            if !desired
                .lock()
                .await
                .get(&view.key)
                .is_some_and(|r| r.view.uid == view.uid)
            {
                drop(slot);
                continue;
            }
            tokio::spawn(execute_one(
                client.clone(),
                cfg.clone(),
                slot,
                backoff.clone(),
                written.clone(),
                record.clone(),
                rx,
            ));
        }
    }
}

/// H2 (C14): entries of objects that vanished from the desired map (deleted
/// or unscheduled) never accumulate.
async fn prune_backoff(backoff: &Backoff, snapshot: &[AgentRecord]) {
    let live: BTreeSet<&str> = snapshot.iter().map(|r| r.view.key.as_str()).collect();
    backoff
        .lock()
        .await
        .retain(|k, _| live.contains(k.as_str()));
}

/// The uid-scoped caches (dedupe bodies, `RunnerMissing` reported-set)
/// only keep entries of instances still desired: deleted, re-created or
/// unscheduled Agents never accumulate (Q37 review).
async fn prune_instance_caches(
    written: &Written,
    reported: &Mutex<BTreeSet<String>>,
    snapshot: &[AgentRecord],
) {
    let live: BTreeSet<String> = snapshot.iter().map(|r| dedupe_id(&r.view)).collect();
    written.lock().await.retain(|id, _| live.contains(id));
    reported.lock().await.retain(|id| live.contains(id));
}

/// Reset an orphan `Running` Agent to `Pending` (at-least-once, Q37). The
/// cached view may merely lag a terminal write (Q37 review): a confirmed
/// terminal body for THIS instance short-circuits, and otherwise the live
/// object is re-read right before the reset -- same uid and still
/// `Running`, RV-CAS fenced ([`patch_if_changed_when`]) -- so a terminal
/// write landing in between wins the CAS and the reset yields, while a
/// crashed runner's genuine orphan is reset exactly as before. The reset
/// marker slot (uid- and attempt-token-stamped) keeps this to one reset
/// until the watch delivers `Pending` -- whose echo removes the ownerless
/// marker at once ONLY as the reset's own `Pending`/`Restarted` write (L4,
/// `cancel_slot_in`), so the re-execution never waits out the 5 s TTL; that
/// expiry stays the token-fenced backstop, so a late timer never removes a
/// newer attempt of the same instance (T7.7 review, same-uid unbind ->
/// rebind).
///
/// L4: the marker is also the reset's LICENSE. A refused install (`None`:
/// the key is leased by a live attempt or by a previous marker) means the
/// `Running` is real or a reset is already pending -- nothing is written.
/// The write's accept closure re-checks the same fact right before the
/// CAS (the marker can be cancelled and a new attempt take the key in
/// between): the key must be free or hold a marker, never a live attempt.
///
/// Review P3 (reset outcomes): the marker is kept ONLY by an `Applied`
/// write -- the one outcome whose `Pending`/`Restarted` echo is coming.
/// `Gone` (the live object is already Pending / terminal / another uid)
/// and `Failed` (transport, rejection) have nothing pending, so the key is
/// released at once, token-fenced, instead of idling behind the 5 s TTL.
/// A stale `Deduped` claim (the cache still holds this very body while the
/// object reads Running again) is forgotten BEFORE the write, so the fenced
/// write decides on the live object instead of silently doing nothing.
async fn reset_orphan(
    client: &HttpJson,
    written: &Written,
    killers: &Killers,
    view: &objs::AgentView,
) {
    if last_confirmed_body(written, view)
        .await
        .is_some_and(|b| objs::is_terminal_phase(objs::phase_of(&b)))
    {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "orphan reset skipped: a terminal write is already confirmed (watch lag)");
        return;
    }
    let body = objs::status_patch(
        objs::PHASE_PENDING,
        &[fail_cond(
            "Restarted",
            "runner restarted while the Agent was Running; re-executing (at-least-once, Q37)",
        )],
    );
    // The marker refuses an occupied key (`None`: nothing is reset twice
    // and a live attempt's Running is never rewritten to Pending);
    // production detaches the expiry timer.
    let Some(timer) = install_reset_marker(
        Arc::clone(killers),
        &view.key,
        &view.uid,
        Duration::from_secs(5),
    )
    .await
    else {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "orphan reset skipped: the key is leased (live attempt or pending reset)");
        return;
    };
    drop(timer);
    let marker = reset_marker_token(killers, &view.key, &view.uid).await;
    forget_reset_claim(written, view, &body).await;
    let no_live_attempt = || {
        killers.try_lock().ok().is_some_and(|slots| {
            slots
                .get(&view.key)
                .is_none_or(|slot| slot.owner == slot::SlotOwner::Marker)
        })
    };
    let outcome = patch_if_changed_when(client, written, view, &body, |live| {
        objs::phase_of(live) == objs::PHASE_RUNNING && no_live_attempt()
    })
    .await;
    if outcome != PatchOutcome::Applied {
        release_reset_marker(killers, &view.key, &view.uid, marker).await;
    }
}

/// Forget a confirmed-body claim that contradicts the observation (review
/// P3): the cache holds exactly the reset `body` while the view reads
/// Running, so the claim is stale and must not silence the write as a
/// no-op `Deduped` (which used to leave the Agent unreset for good).
async fn forget_reset_claim(written: &Written, view: &objs::AgentView, body: &Value) {
    let mut cache = written.lock().await;
    if cache.get(&dedupe_id(view)) == Some(body) {
        cache.remove(&dedupe_id(view));
    }
}

/// The token of the reset marker THIS instance holds at `key`, if any: a
/// cancel (delete, unbind, re-create, the reset's own echo) may have
/// removed it already -- then there is nothing left to release.
async fn reset_marker_token(killers: &Killers, key: &str, uid: &str) -> Option<slot::AttemptToken> {
    killers
        .lock()
        .await
        .get(key)
        .filter(|s| s.owner == slot::SlotOwner::Marker && s.uid == uid)
        .map(|s| s.token)
}

/// Release the reset marker by its token (review P3): the expiry timer's
/// own fence (`take_attempt_slot`), so a newer attempt of the same instance
/// that took the key after a cancel is never touched.
async fn release_reset_marker(
    killers: &Killers,
    key: &str,
    uid: &str,
    token: Option<slot::AttemptToken>,
) {
    let Some(token) = token else { return };
    slot::take_attempt_slot(&mut *killers.lock().await, key, uid, token);
}

/// Q63 review: the run loop can drive an attempt when EITHER the legacy
/// opencode runner is staged (the Q37 path) OR the full hardened
/// containment stack is (sandbox config + hardened agent-runner). The
/// hardened path never spawns the legacy CLI, so its absence must not
/// hold hardened Agents `Pending` with a bogus `RunnerMissing`.
pub(crate) fn runner_available(cfg: &AgentRunnerConfig) -> bool {
    cfg.runner_bin.is_some()
        || crate::agent_sandbox::hardened_stack_ready(
            cfg.sandbox.is_some(),
            cfg.hardened_runner_bin.is_some(),
        )
}

/// Q63 final review: whether the hardened branch of `run_attempt`
/// ([`crate::agent_exec_sandbox::try_hardened`]) owns this record, i.e.
/// the legacy `RunnerMissing` shortcut must NOT fire for it even when
/// [`runner_available`] is false. True for a non-null `spec.sandbox` --
/// malformed included, so `SandboxSpecInvalid` stays observable -- and
/// for a node that mandates hardening (its sandbox-less Agents must hear
/// `SandboxRequired`, never a legacy `RunnerMissing` pointing at the
/// wrong knob). Reuses the decode convention of
/// [`crate::agent_sandbox_plan::decode_sandbox`]: `None` = absent or null.
/// Pure; fail-closed either way (the hardened branch never spawns the
/// legacy subprocess).
pub(crate) fn hardened_branch_owns(cfg: &AgentRunnerConfig, raw: &Value) -> bool {
    crate::agent_sandbox_plan::decode_sandbox(raw).is_some()
        || cfg.sandbox.as_ref().is_some_and(|n| n.require_hardened)
}

/// `RunnerMissing` degradation: stay Pending, say why ONCE per object
/// instance (`name#uid`, see [`crate::agent_exec::dedupe_id`]) per boot.
/// The reported-set is confirmed only by an ACCEPTED (or already
/// confirmed) PATCH: a failed write must stay reportable, otherwise a
/// transient apiserver failure would silence the condition forever.
async fn report_missing_runner(
    client: &HttpJson,
    written: &Written,
    reported: &Mutex<BTreeSet<String>>,
    view: &objs::AgentView,
) {
    let id = dedupe_id(view);
    if reported.lock().await.contains(&id) {
        return;
    }
    let body = objs::status_patch(
        objs::PHASE_PENDING,
        &[fail_cond(
            "RunnerMissing",
            crate::agent_exec::RUNNER_MISSING_MSG,
        )],
    );
    if patch_if_changed(client, written, view, &body)
        .await
        .is_confirmed()
    {
        reported.lock().await.insert(id);
    }
}

/// Execute one Agent to a terminal phase, then release its slot (the
/// `SlotGuard` does that on every exit path, H3/C14 -- including a panic
/// inside `run_attempt`). T7.7 no-overlap review: the guard is held
/// THROUGH `run_attempt` (which includes the attempt's own teardown:
/// process-group kill, broker revoke, dir cleanup) and through the
/// terminal write, so the key stays leased until here -- a cancelled
/// attempt that was signalled mid-flight keeps the replacement (same-uid
/// rebind or a new instance) from starting until this point.
async fn execute_one(
    client: Arc<HttpJson>,
    cfg: Arc<AgentRunnerConfig>,
    slot: SlotGuard,
    backoff: Backoff,
    written: Written,
    record: AgentRecord,
    mut keep_going: watch::Receiver<bool>,
) {
    let view = &record.view;
    let outcome = run_attempt(&client, &cfg, &written, &record, &mut keep_going).await;
    if let Some((phase, cond)) = outcome {
        // Fenced like every status write (uid + RV, Q37 review): a deleted
        // or re-created instance is never patched (`Gone`); a failed write
        // stays retryable -- the orphan reset on a later scan re-executes.
        let outcome =
            patch_if_changed(&client, &written, view, &objs::status_patch(phase, &[cond])).await;
        if !outcome.is_confirmed() {
            tracing::debug!(target: "init-pro", agent = %view.key, outcome = ?outcome,
                "terminal status write not confirmed");
        }
        // H2 (C14): a Pending outcome is "retry later" (SandboxRequired /
        // SandboxUnavailable) -> count it; anything terminal resets.
        let mut backoff = backoff.lock().await;
        if phase == objs::PHASE_PENDING {
            let next = backoff_after_failure(
                backoff.get(&view.key),
                &object_stamp(&record.raw),
                Instant::now(),
            );
            tracing::debug!(target: "init-pro", agent = %view.key, failures = next.failures,
                retry_in = ?next.next_retry.saturating_duration_since(Instant::now()),
                "agent stays Pending (C14 backoff)");
            backoff.insert(view.key.clone(), next);
        } else {
            backoff.remove(&view.key);
        }
    }
    drop(slot);
}

#[cfg(test)] // H2/H3 (C14) loop-guard cases split out (file size limit)
#[path = "agents_tests.rs"]
mod tests;

#[cfg(test)] // status write-back dedupe regression (patch_if_changed / RunnerMissing)
#[path = "agents_patch_tests.rs"]
mod patch_tests;

#[cfg(test)] // UID/RV fence at the loop level: orphan reset + no-spawn gate
#[path = "agent_status_loop_tests.rs"]
mod fence_tests;

#[cfg(test)] // watch-driven kill-slot cancellation (unbind / re-create / echo)
#[path = "agent_status_watch_tests.rs"]
mod fence_watch_tests;

#[cfg(test)] // T7.7 no-overlap review: the lease at the run-loop level
#[path = "agent_no_overlap_tests.rs"]
mod no_overlap_tests;

#[cfg(test)] // review P3: reset-marker outcomes (Applied keeps, Gone/Failed release)
#[path = "agent_reset_marker_tests.rs"]
mod reset_marker_tests;
