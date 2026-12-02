//! H2/H3 (C14) run-loop guard cases split out of `agents.rs` (file size
//! limit): the `killers` slot drop guard and the pure Pending backoff.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::*;
use crate::agent_exec::status::fake::{fake_agent_api, Live};

/// `prompt` stands in for "the spec": the backoff stamp keys on it.
fn record(key: &str, uid: &str, prompt: &str) -> AgentRecord {
    let raw = json!({
        "metadata": {"name": key.split('/').nth(1).unwrap_or(key),
                     "namespace": key.split('/').next().unwrap_or("default"),
                     "uid": uid, "resourceVersion": "1"},
        "spec": {"prompt": prompt},
        "status": {"phase": "Pending"}
    });
    AgentRecord {
        view: objs::agent_view(&raw).unwrap(),
        raw,
    }
}

/// H3 (C14): the normal path -- the slot exists while the guard lives and
/// is gone once it drops; the receiver is told to stop (sender closed).
#[tokio::test]
async fn slot_guard_releases_the_killers_slot_on_drop() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (slot, mut rx) = SlotGuard::acquire(Arc::clone(&killers), "default/ag-1", "uid-1")
        .await
        .expect("a free key is leased");
    let token = slot.token();
    assert!(killers.lock().await.contains_key("default/ag-1"));
    assert!(*rx.borrow(), "keep going while the slot is live");
    drop(slot);
    assert!(!killers.lock().await.contains_key("default/ag-1"));
    assert!(rx.changed().await.is_err(), "sender dropped => stop");
    // A second release is a no-op (no double free shape): the map stays
    // empty and the inline path simply reports "the lock was taken".
    release_slot(&killers, "default/ag-1", "uid-1", token);
    assert!(!killers.lock().await.contains_key("default/ag-1"));
}

/// H3 (C14): the bug this guards against -- `run_attempt` panics inside
/// the spawned task. The slot must still be released (the loop can
/// re-spawn the Agent) instead of pinning it out of the scan forever.
#[tokio::test]
async fn slot_guard_releases_the_slot_when_the_attempt_panics() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let task = {
        let killers = Arc::clone(&killers);
        tokio::spawn(async move {
            let (slot, _rx) = SlotGuard::acquire(killers, "default/ag-2", "uid-2")
                .await
                .expect("a free key is leased");
            let _live = &slot; // the guard is alive when the panic hits
            panic!("run_attempt exploded (test)");
        })
    };
    assert!(task.await.is_err(), "the panic is contained by the task");
    let deadline = Instant::now() + Duration::from_secs(2);
    while killers.lock().await.contains_key("default/ag-2") {
        assert!(Instant::now() < deadline, "slot leaked after a panic");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// H3 (C14): a cancelled task (runtime shutdown dropping the future
/// mid-await) drops the guard too.
#[tokio::test]
async fn slot_guard_releases_the_slot_when_the_task_is_cancelled() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let task = {
        let killers = Arc::clone(&killers);
        tokio::spawn(async move {
            let (slot, _rx) = SlotGuard::acquire(killers, "default/ag-3", "uid-3")
                .await
                .expect("a free key is leased");
            std::future::pending::<()>().await;
            drop(slot);
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(killers.lock().await.contains_key("default/ag-3"));
    task.abort();
    let _ = task.await;
    let mut gone = false;
    for _ in 0..200 {
        if !killers.lock().await.contains_key("default/ag-3") {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(gone, "slot leaked after task cancellation");
}

/// H3 (C14): the contended fallback -- the lock is held across the drop,
/// so `release_slot` cannot spin to success and defers to the runtime.
#[tokio::test]
async fn slot_guard_defers_release_when_the_lock_is_held() {
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (slot, _rx) = SlotGuard::acquire(Arc::clone(&killers), "default/ag-4", "uid-4")
        .await
        .expect("a free key is leased");
    assert!(killers.lock().await.contains_key("default/ag-4"));
    let held = killers.clone().lock_owned().await; // contended from here on
    drop(slot); // the spin fails: the guard defers to the runtime
    assert!(killers.try_lock().is_err(), "still held by the test");
    drop(held);
    let mut gone = false;
    for _ in 0..500 {
        if !killers.lock().await.contains_key("default/ag-4") {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(gone, "the deferred async removal never ran");
}

/// H2 (C14): the stamp follows the uid AND the spec, never the status (the
/// runner's own Pending write must not reset the curve); the backoff is
/// active only for the same object inside its window; each failure adds
/// one step on the curve and a spec-edited/recreated object starts over.
#[test]
fn backoff_is_per_object_and_grows_with_each_failure() {
    let a1 = record("default/ag-1", "uid-1", "do it");
    let a2 = record("default/ag-1", "uid-1", "do it, fixed");
    let b = record("default/ag-1", "uid-2", "do it");
    let stamp = object_stamp(&a1.raw);
    assert!(stamp.starts_with("uid-1#{"), "{stamp}");
    assert!(stamp.contains("do it"), "{stamp}");
    // A status write (phase/conditions/resourceVersion bump) keeps it.
    let mut patched = a1.raw.clone();
    patched["status"] = json!({"phase": "Pending", "conditions": []});
    patched["metadata"]["resourceVersion"] = json!("2");
    assert_eq!(
        object_stamp(&patched),
        stamp,
        "status writes keep the stamp"
    );
    assert_ne!(object_stamp(&a2.raw), stamp, "spec edit: new stamp");
    assert_ne!(object_stamp(&b.raw), stamp, "recreated: new stamp");

    let t0 = Instant::now();
    assert!(!backoff_active(None, &stamp, t0));
    let first = backoff_after_failure(None, &stamp, t0);
    assert_eq!((first.failures, first.object.clone()), (1, stamp.clone()));
    assert_eq!(first.next_retry, t0 + Duration::from_millis(500));
    assert!(backoff_active(
        Some(&first),
        &stamp,
        t0 + Duration::from_millis(499)
    ));
    assert!(!backoff_active(
        Some(&first),
        &stamp,
        t0 + Duration::from_millis(500)
    ));
    assert!(
        !backoff_active(Some(&first), &object_stamp(&a2.raw), t0),
        "edited object: reset"
    );
    assert!(
        !backoff_active(Some(&first), &object_stamp(&b.raw), t0),
        "recreated object: reset"
    );

    let second = backoff_after_failure(Some(&first), &stamp, t0);
    assert_eq!(second.next_retry, t0 + Duration::from_secs(1));
    let restarted = backoff_after_failure(Some(&first), &object_stamp(&a2.raw), t0);
    assert_eq!(restarted.failures, 1);
    let capped = (1..=12).fold(None, |prev: Option<PendingBackoff>, _| {
        Some(backoff_after_failure(prev.as_ref(), &stamp, t0))
    });
    assert_eq!(capped.unwrap().next_retry, t0 + Duration::from_secs(300));
}

/// H2 (C14): entries of vanished objects are pruned; live ones stay.
#[tokio::test]
async fn prune_backoff_drops_vanished_objects() {
    let backoff: Backoff = Arc::new(Mutex::new(BTreeMap::new()));
    let now = Instant::now();
    for key in ["default/ag-1", "default/ag-2", "default/ag-3"] {
        backoff
            .lock()
            .await
            .insert(key.to_string(), backoff_after_failure(None, "uid#1", now));
    }
    let snapshot = vec![record("default/ag-2", "uid", "do it")];
    prune_backoff(&backoff, &snapshot).await;
    let keys: Vec<String> = backoff.lock().await.keys().cloned().collect();
    assert_eq!(keys, vec!["default/ag-2".to_string()]);
    assert_eq!(retry_delay(1), Duration::from_millis(500), "curve wired in");
}

/// Q63 review: the run-loop gate must not couple hardened readiness to the
/// LEGACY opencode runner binary — the hardened path never spawns it, so
/// `runner_bin=None` + sandbox config + hardened agent-runner is a ready
/// node (no bogus `RunnerMissing`). Legacy configurations are unchanged.
#[test]
fn hardened_readiness_does_not_require_the_legacy_runner() {
    let mut cfg = AgentRunnerConfig::new(
        "http://127.0.0.1:1".into(),
        "node-1".into(),
        std::env::temp_dir(),
    );
    // Nothing staged: RunnerMissing degradation, as before.
    assert!(!runner_available(&cfg), "no runner at all");
    // The hardened runner alone is not a containment stack.
    cfg.hardened_runner_bin = Some(PathBuf::from("/d/bin/agent-runner"));
    assert!(!runner_available(&cfg), "no sandbox config");
    // + sandbox config => ready WITH the legacy runner still absent.
    cfg.sandbox = Some(crate::agent_sandbox::SandboxNodeConfig {
        baseline: api::agent_policy::PolicyBaseline::deny_all(),
        broker: None,
        require_hardened: false,
    });
    assert!(
        runner_available(&cfg),
        "hardened stack ready: runner_bin must not matter"
    );
    // Legacy shape unchanged: the Q37 runner alone is enough, and dropping
    // the whole hardened stack leaves it enough.
    cfg.runner_bin = Some(PathBuf::from("/d/bin/opencoder"));
    cfg.sandbox = None;
    cfg.hardened_runner_bin = None;
    assert!(runner_available(&cfg), "legacy-only node");
    cfg.runner_bin = None;
    assert!(!runner_available(&cfg), "back to RunnerMissing");
}

/// Q63 review: the missing-reason behavior when the hardened stack is
/// ready but THIS Agent is legacy (no `spec.sandbox`) and the node does
/// not mandate hardening. The loop now lets the attempt through, so
/// `run_attempt` must say `RunnerMissing` and stay Pending (retryable)
/// instead of returning `None` and leaving the object silently Pending.
#[tokio::test]
async fn legacy_agent_on_a_hardened_only_node_reports_runner_missing() {
    let client = HttpJson::parse_url("http://127.0.0.1:1").unwrap(); // never contacted
    let cfg = AgentRunnerConfig {
        hardened_runner_bin: Some(PathBuf::from("/d/bin/agent-runner")),
        sandbox: Some(crate::agent_sandbox::SandboxNodeConfig {
            baseline: api::agent_policy::PolicyBaseline::deny_all(),
            broker: None,
            require_hardened: false,
        }),
        ..AgentRunnerConfig::new(
            "http://127.0.0.1:1".into(),
            "node-1".into(),
            std::env::temp_dir(),
        )
    };
    assert!(runner_available(&cfg));
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let rec = record("default/ag-1", "uid-1", "do it");
    let (tx, mut rx) = watch::channel(true);
    let (phase, cond) = run_attempt(&client, &cfg, &written, &rec, &mut rx)
        .await
        .expect("a missing legacy runner must be observable, not silent");
    assert_eq!(phase, objs::PHASE_PENDING);
    assert_eq!(cond["reason"], "RunnerMissing");
    assert_eq!(cond["status"], "False");
    drop(tx);
}

// --- Q63 final review: the legacy RunnerMissing shortcut is per record ----------
// The run loop used to report the LEGACY `RunnerMissing` globally whenever
// `runner_available` was false. On a node with NOTHING staged that swallowed
// hardened Agents (they never reached `try_hardened`, so never heard the
// actionable `SandboxUnavailable`) and, on a mandating node, legacy Agents
// (never `SandboxRequired`). The cases below pin the per-record routing.

/// A node with nothing staged: no legacy runner, no hardened runner, no
/// sandbox config (`runner_available` is false, `require_hardened` false).
fn empty_node_cfg() -> AgentRunnerConfig {
    let mut cfg = AgentRunnerConfig::new(
        "http://127.0.0.1:1".into(),
        "node-1".into(),
        std::env::temp_dir(),
    );
    cfg.runner_bin = None;
    cfg.hardened_runner_bin = None;
    cfg.sandbox = None;
    cfg
}

/// The standard hardened `spec.sandbox` fragment (the sandbox e2e shape).
fn hardened_sandbox() -> Value {
    json!({
        "mode": "hardened",
        "limits": {"cpuMillis": 500, "memoryBytes": 268435456, "pidsMax": 64}
    })
}

/// `record()` plus a `spec.sandbox` member (`Value::Null` = the wire form
/// of "absent" under the decode convention).
fn record_with_sandbox(key: &str, uid: &str, sandbox: Value) -> AgentRecord {
    let mut rec = record(key, uid, "do it");
    rec.raw["spec"]["sandbox"] = sandbox;
    rec
}

/// The regression: a hardened Agent on a completely empty node must reach
/// `run_attempt` (the loop gate lets it through) and come back
/// Pending/`SandboxUnavailable` -- fail-closed, actionable, never the
/// legacy `RunnerMissing` (which points the operator at the wrong knob).
#[tokio::test]
async fn hardened_agent_on_an_empty_node_reaches_the_hardened_branch() {
    let cfg = empty_node_cfg();
    assert!(!runner_available(&cfg), "premise: nothing staged at all");
    let rec = record_with_sandbox("default/ag-h", "uid-h", hardened_sandbox());
    assert!(
        !runner_available(&cfg) && hardened_branch_owns(&cfg, &rec.raw),
        "the loop gate must let this record through"
    );
    let client = HttpJson::parse_url("http://127.0.0.1:1").unwrap(); // never contacted
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let (tx, mut rx) = watch::channel(true);
    let (phase, cond) = run_attempt(&client, &cfg, &written, &rec, &mut rx)
        .await
        .expect("fail-closed must be observable, not silent");
    assert_eq!(phase, objs::PHASE_PENDING);
    assert_eq!(cond["reason"], "SandboxUnavailable");
    assert_eq!(cond["status"], "False");
    let msg = cond["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("INIT_PRO_AGENT_HARDENED_RUNNER_BIN") && msg.contains("no fallback"),
        "actionable reason: {msg}"
    );
    drop(tx);
}

/// Malformed values take the same route, so `SandboxSpecInvalid` stays
/// observable on an empty node instead of a misleading `RunnerMissing`.
#[tokio::test]
async fn malformed_sandbox_spec_on_an_empty_node_stays_observable() {
    let cfg = empty_node_cfg();
    let rec = record_with_sandbox("default/ag-bad", "uid-bad", json!("not-a-spec"));
    assert!(
        hardened_branch_owns(&cfg, &rec.raw),
        "malformed is still a request"
    );
    let client = HttpJson::parse_url("http://127.0.0.1:1").unwrap(); // never contacted
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let (tx, mut rx) = watch::channel(true);
    let (phase, cond) = run_attempt(&client, &cfg, &written, &rec, &mut rx)
        .await
        .expect("a malformed spec must be observable");
    assert_eq!(phase, objs::PHASE_FAILED);
    assert_eq!(cond["reason"], "SandboxSpecInvalid");
    drop(tx);
}

/// A legacy Agent on a MANDATING node with nothing staged must hear the
/// node-level refusal (`SandboxRequired`), not a legacy `RunnerMissing`.
#[tokio::test]
async fn legacy_agent_on_a_mandating_node_without_runners_reports_sandbox_required() {
    let mut cfg = empty_node_cfg();
    cfg.sandbox = Some(crate::agent_sandbox::SandboxNodeConfig {
        baseline: api::agent_policy::PolicyBaseline::deny_all(),
        broker: None,
        require_hardened: true,
    });
    assert!(!runner_available(&cfg), "premise: no runner staged");
    let rec = record("default/ag-legacy", "uid-req", "do it");
    assert!(
        hardened_branch_owns(&cfg, &rec.raw),
        "the mandate routes sandbox-less records to the hardened branch"
    );
    let client = HttpJson::parse_url("http://127.0.0.1:1").unwrap(); // never contacted
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let (tx, mut rx) = watch::channel(true);
    let (phase, cond) = run_attempt(&client, &cfg, &written, &rec, &mut rx)
        .await
        .expect("the mandate must be observable");
    assert_eq!(phase, objs::PHASE_PENDING);
    assert_eq!(cond["reason"], "SandboxRequired");
    drop(tx);
}

/// Legacy behavior preserved: on an ORDINARY empty node a sandbox-less
/// Agent (absent or null `spec.sandbox`) is still held by the global
/// `RunnerMissing` shortcut -- report once, backoff, no attempt spawned.
#[test]
fn legacy_agent_on_an_empty_ordinary_node_keeps_the_runner_missing_gate() {
    let cfg = empty_node_cfg();
    let absent = record("default/ag-legacy", "uid-l", "do it");
    assert!(!hardened_branch_owns(&cfg, &absent.raw), "no spec.sandbox");
    let null = record_with_sandbox("default/ag-legacy", "uid-l", Value::Null);
    assert!(
        crate::agent_sandbox_plan::decode_sandbox(&null.raw).is_none()
            && !hardened_branch_owns(&cfg, &null.raw),
        "null spec.sandbox is absent under the decode convention"
    );
    // A hardened request on a READY node is unaffected by the gate (it was
    // never blocked): the predicate is only consulted when nothing is staged.
    let mut ready = empty_node_cfg();
    ready.runner_bin = Some(PathBuf::from("/d/bin/opencoder"));
    let hardened = record_with_sandbox("default/ag-h", "uid-h", hardened_sandbox());
    assert!(runner_available(&ready) && hardened_branch_owns(&ready, &hardened.raw));
}

/// Loop-level proof of the same routing: the REAL `run_task` over a desired
/// map holding one hardened Agent on an empty node, against the
/// deterministic fake apiserver of `agent_exec::status::fake` (one live
/// Pending object `ag-h`, the real strategic merge). The first status PATCH
/// must carry Pending/SandboxUnavailable with the live RV as the CAS
/// precondition -- with the old global gate the loop patched the legacy
/// RunnerMissing and `run_attempt` was never reached -- and the scheduler's
/// `Scheduled` condition survives the strategic merge.
#[tokio::test]
async fn run_loop_patches_sandbox_unavailable_for_a_hardened_agent_on_an_empty_node() {
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-h", "uid-h", objs::PHASE_PENDING)),
        rv: 1,
        ..Live::default()
    })
    .await;
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(
        "default/ag-h".to_string(),
        record_with_sandbox("default/ag-h", "uid-h", hardened_sandbox()),
    )])));
    let shutdown = infra::Shutdown::new();
    let loop_task = tokio::spawn(run_task(
        Arc::new(api.client()),
        Arc::new(empty_node_cfg()),
        desired,
        Arc::new(Mutex::new(BTreeMap::new())),
        Arc::new(Mutex::new(BTreeMap::new())),
        shutdown.clone(),
    ));
    // RUN_PERIOD is 500 ms: wait for the first status PATCH, then stop.
    let mut patches: Vec<Value> = Vec::new();
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        patches = api.live().await.patches;
        if !patches.is_empty() {
            break;
        }
    }
    shutdown.trigger();
    let _ = loop_task.await;
    assert!(
        !patches.is_empty(),
        "the loop never reached run_attempt (no status PATCH)"
    );
    let first = &patches[0];
    assert_eq!(
        first["status"]["phase"],
        json!("Pending"),
        "fail-closed must stay retryable Pending: {first}"
    );
    assert_eq!(
        first["metadata"]["resourceVersion"],
        json!("1"),
        "the status write is RV-fenced on the live object: {first}"
    );
    let reasons: Vec<&str> = first["status"]["conditions"]
        .as_array()
        .map(|cs| cs.iter().filter_map(|c| c["reason"].as_str()).collect())
        .unwrap_or_default();
    assert!(
        reasons.contains(&"SandboxUnavailable"),
        "the hardened branch must be reached: {reasons:?}"
    );
    assert!(
        !reasons.contains(&"RunnerMissing"),
        "the legacy gate leaked: {reasons:?}"
    );
    let live = api.live().await;
    let obj = live.object.expect("the Agent is still served");
    assert!(
        obj["status"]["conditions"]
            .as_array()
            .is_some_and(|cs| cs.iter().any(|c| c["type"] == "Scheduled")),
        "the scheduler's condition survives the strategic merge: {obj}"
    );
}

/// Q63 long-run review: the sandbox I/O step wait knob is a positive whole
/// number of seconds -- zero (it would quarantine every step at once) and
/// garbage fall back to the default through `None`.
#[test]
fn sandbox_io_wait_knob_parses_positive_seconds_only() {
    assert_eq!(parse_io_wait_secs(None), None);
    assert_eq!(parse_io_wait_secs(Some("0")), None);
    assert_eq!(parse_io_wait_secs(Some("x")), None);
    assert_eq!(parse_io_wait_secs(Some("-3")), None);
    assert_eq!(
        parse_io_wait_secs(Some("30")),
        Some(Duration::from_secs(30))
    );
    let cfg = AgentRunnerConfig::new(
        "http://127.0.0.1:1".into(),
        "n".into(),
        std::path::PathBuf::from("/d"),
    );
    assert_eq!(
        cfg.sandbox_io_wait,
        parse_io_wait_secs(
            std::env::var("INIT_PRO_AGENT_SANDBOX_IO_WAIT_SECS")
                .ok()
                .as_deref()
        )
        .unwrap_or(crate::agent_sandbox_plan::workspace::isolated::DEFAULT_IO_WAIT)
    );
}
