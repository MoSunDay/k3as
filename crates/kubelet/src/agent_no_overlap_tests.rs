//! T7.7 no-overlap review: the kill-slot LEASE at the run-loop level, over
//! the deterministic fake apiserver of `agent_exec::status::fake`. A
//! cancelled attempt is signalled, not removed: while its guard lives
//! (`execute_one` drops it only after `run_attempt` and the teardown), the
//! run loop's `SlotGuard::acquire` is refused -- so the replacement
//! attempt, of the SAME instance (rebind) or a NEW one (delete +
//! re-create), starts no process and writes nothing until the old attempt
//! released the key. And an attempt that was already cancelled when it
//! got to run (or whose cancel lands during the Running write) writes no
//! Running status and spawns no runner. The slot-level lease and the
//! token fence: `agents::tests::slot`; the watch-driven cancels:
//! `agents::fence_watch_tests`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::{watch, Mutex};

use super::*;
use crate::agent_exec::status::fake::{fake_agent_api, FakeAgentApi, Inject, Live};
use crate::agent_objects as objs;

const KEY: &str = "default/ag-1";
const NODE: &str = "node-1";

/// A bound record of `default/ag-1` on this node, `uid` + `phase` given.
fn record(uid: &str, phase: &str) -> AgentRecord {
    let raw = json!({
        "metadata": {"name": "ag-1", "namespace": "default", "uid": uid},
        "spec": {"prompt": "do it", "nodeName": NODE},
        "status": {"phase": phase}
    });
    AgentRecord {
        view: objs::agent_view(&raw).unwrap(),
        raw,
    }
}

/// Isolated per-test data dir (tests share one pid, so the name carries
/// the test too).
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ip-agent-lease-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An executable stand-in runner that only records it was started (then
/// exits 0). The shell-builtin redirect needs no PATH: the runner's PATH
/// is `<workspace>/tools` only (`build_spawn_plan`, Q37), so an external
/// `touch` would exit 127 and masquerade as a RunnerFailed.
fn marker_runner(dir: &Path, tag: &str) -> (PathBuf, PathBuf) {
    let runner = dir.join(format!("{tag}.sh"));
    let marker = dir.join(format!("{tag}.started"));
    std::fs::write(&runner, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&runner, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (runner, marker)
}

/// A LEGACY node (runner staged, no sandbox config): `run_attempt` takes
/// the direct-subprocess path, so the marker file is the spawn evidence.
fn legacy_cfg(dir: PathBuf, runner: PathBuf) -> AgentRunnerConfig {
    let mut cfg = AgentRunnerConfig::new("http://127.0.0.1:1".into(), NODE.into(), dir);
    cfg.runner_bin = Some(runner);
    cfg.exec_timeout = Duration::from_secs(5);
    cfg
}

async fn slot_uid(killers: &Killers, key: &str) -> Option<String> {
    killers.lock().await.get(key).map(|s| s.uid.clone())
}

/// Poll `what` until it holds or the budget is spent (`false` on timeout).
async fn wait_until(budget: Duration, what: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + budget;
    while !what() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    true
}

/// Wait until the fake has recorded `at_least` PATCH bodies (3 s budget).
async fn wait_for_patches(api: &FakeAgentApi, at_least: usize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while api.live().await.patches.len() < at_least {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    true
}

// --- The lease at the run-loop level ---------------------------------------------

/// THE run-loop regression, both races in one shape: the OLD attempt
/// (`old_uid`) was cancelled by `cancel_as` (the unbind / delete / another
/// instance) and is still tearing down -- its guard leases the key. The
/// NEW record (`new_uid`, Pending) is desired, yet the loop starts nothing
/// for it: two scans' worth of time, zero PATCHes, no runner. Once the old
/// guard drops, the next scan drives the new attempt (Running -> runner).
async fn assert_deferred_until_release(
    tag: &str,
    old_uid: &str,
    new_uid: &str,
    cancel_as: Option<&str>,
) {
    let dir = temp_dir(tag);
    let (runner, marker) = marker_runner(&dir, "runner");
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", new_uid, objs::PHASE_PENDING)),
        rv: 1,
        ..Live::default()
    })
    .await;
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(
        KEY.to_string(),
        record(new_uid, objs::PHASE_PENDING),
    )])));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old, old_rx) = SlotGuard::acquire(killers.clone(), KEY, old_uid)
        .await
        .expect("the old attempt leases the key");
    cancel_slot(&killers, KEY, cancel_as, false).await;
    assert!(!*old_rx.borrow(), "the old attempt is told to die");

    let shutdown = infra::Shutdown::new();
    let loop_task = tokio::spawn(run_task(
        Arc::new(api.client()),
        Arc::new(legacy_cfg(dir.clone(), runner)),
        desired,
        killers.clone(),
        Arc::new(Mutex::new(BTreeMap::new())),
        shutdown.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(1200)).await; // RUN_PERIOD = 500 ms: >= 2 scans
    let live = api.live().await;
    assert!(
        live.patches.is_empty(),
        "no attempt may start while the cancelled attempt still leases the key: {:?}",
        live.patches
    );
    assert!(!marker.exists(), "no runner under the old lease");
    assert_eq!(
        slot_uid(&killers, KEY).await.as_deref(),
        Some(old_uid),
        "the old attempt still holds the key"
    );

    drop(old); // the old attempt's teardown is over: the lease ends HERE
    assert_eq!(slot_uid(&killers, KEY).await, None);
    assert!(
        wait_until(Duration::from_secs(3), || marker.exists()).await,
        "the new attempt runs once the key is free"
    );
    assert!(
        wait_for_patches(&api, 2).await,
        "the replacement attempt's terminal write never landed"
    );
    shutdown.trigger();
    let _ = loop_task.await;
    let patches = api.live().await.patches;
    assert_eq!(
        patches[0]["status"]["phase"],
        json!(objs::PHASE_RUNNING),
        "the replacement attempt wrote Running first: {patches:?}"
    );
    assert_eq!(
        patches[1]["status"]["phase"],
        json!(objs::PHASE_SUCCEEDED),
        "then its own terminal write (the stand-in runner exits 0): {patches:?}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Delete + re-create (new uid): the re-create cancelled the OLD
/// instance's attempt; the new instance's attempt waits for its teardown.
#[tokio::test]
async fn run_loop_defers_a_new_instance_attempt_until_the_old_attempt_released_the_key() {
    assert_deferred_until_release("loop-new-uid", "uid-1", "uid-2", Some("uid-2")).await;
}

/// Unbind -> rebind (same uid): the unbind cancelled attempt #1; attempt
/// #2 of the SAME instance waits for its teardown exactly the same way.
#[tokio::test]
async fn run_loop_defers_a_same_uid_rebind_attempt_until_the_old_attempt_released_the_key() {
    assert_deferred_until_release("loop-same-uid", "uid-1", "uid-1", None).await;
}

// --- Pre-spawn cancellation: nothing written, nothing spawned --------------------

/// The cancelled attempt's own task: the slot was signalled BEFORE the
/// task got to run (the usual shape -- the watch cancels right after the
/// spawn). `execute_one` must write no Running status, spawn no runner,
/// record no backoff, and release the lease only at its end.
#[tokio::test]
async fn a_pre_cancelled_attempt_writes_nothing_and_spawns_nothing() {
    let dir = temp_dir("pre-cancelled");
    let (runner, marker) = marker_runner(&dir, "runner");
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING)),
        rv: 1,
        ..Live::default()
    })
    .await;
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (slot, rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("a free key is leased");
    cancel_slot(&killers, KEY, None, false).await; // the DELETED lands before the task ran
    assert_eq!(
        slot_uid(&killers, KEY).await.as_deref(),
        Some("uid-1"),
        "still leased"
    );

    let backoff: Backoff = Arc::new(Mutex::new(BTreeMap::new()));
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    execute_one(
        Arc::new(api.client()),
        Arc::new(legacy_cfg(dir.clone(), runner)),
        slot,
        backoff.clone(),
        written.clone(),
        record("uid-1", objs::PHASE_PENDING),
        rx,
    )
    .await;

    let live = api.live().await;
    assert_eq!((live.gets, live.patches.len()), (0, 0), "no traffic at all");
    assert!(
        !marker.exists(),
        "no runner spawned for a cancelled attempt"
    );
    assert!(
        written.lock().await.is_empty(),
        "nothing cached as confirmed"
    );
    assert!(
        backoff.lock().await.is_empty(),
        "a cancel is not a Pending failure"
    );
    assert!(
        killers.lock().await.is_empty(),
        "the guard released the key after the attempt"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The same pre-cancel at the attempt function: `run_attempt` returns
/// `None` at once -- no re-read, no Running write, no runner.
#[tokio::test]
async fn a_pre_cancelled_legacy_attempt_returns_at_once() {
    let dir = temp_dir("pre-cancelled-fn");
    let (runner, marker) = marker_runner(&dir, "runner");
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING)),
        rv: 1,
        ..Live::default()
    })
    .await;
    let (tx, mut rx) = watch::channel(true);
    tx.send(false).expect("receiver alive");

    assert!(run_attempt(
        &api.client(),
        &legacy_cfg(dir.clone(), runner),
        &Arc::new(Mutex::new(BTreeMap::new())),
        &record("uid-1", objs::PHASE_PENDING),
        &mut rx,
    )
    .await
    .is_none());
    let live = api.live().await;
    assert_eq!((live.gets, live.patches.len()), (0, 0));
    assert!(!marker.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The gate after the Running stage: the cancel lands WHILE the Running
/// write is in flight (the fake holds the PATCH response). The write is
/// then applied (the status owner existed when it was sent), the attempt
/// is abandoned like a mid-flight cancel (`None`: no terminal write) and
/// NO runner is spawned. The Running status it leaves behind is exactly
/// the orphan the next scan resets (Running + no slot, Q37 at-least-once).
#[tokio::test]
async fn a_cancel_during_the_running_write_abandons_the_attempt_before_the_spawn() {
    let dir = temp_dir("cancel-in-running");
    let (runner, marker) = marker_runner(&dir, "runner");
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING)),
        rv: 1,
        ..Live::default()
    })
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    api.inject(Inject::Hold(Arc::clone(&gate))).await;
    let (tx, mut rx) = watch::channel(true);
    let attempt = {
        let (client, cfg, written, record) = (
            api.client(),
            Arc::new(legacy_cfg(dir.clone(), runner)),
            Arc::new(Mutex::new(BTreeMap::new())) as Written,
            record("uid-1", objs::PHASE_PENDING),
        );
        tokio::spawn(async move { run_attempt(&client, &cfg, &written, &record, &mut rx).await })
    };
    assert!(
        wait_for_patches(&api, 1).await,
        "the Running PATCH never arrived"
    );
    assert_eq!(
        api.live().await.patches.len(),
        1,
        "the Running write is in flight (held)"
    );

    tx.send(false).expect("the attempt is still listening"); // the DELETED lands now
    gate.notify_one(); // ... the Running write is applied and confirmed
    assert!(
        attempt.await.unwrap().is_none(),
        "abandoned after the Running stage: no terminal write"
    );
    assert!(
        !marker.exists(),
        "no runner spawned for a cancelled attempt"
    );
    let live = api.live().await;
    assert_eq!(live.patches.len(), 1, "exactly the Running write");
    assert_eq!(
        objs::phase_of(live.object.as_ref().unwrap()),
        objs::PHASE_RUNNING,
        "the Running status stays for the orphan reset (Q37)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
