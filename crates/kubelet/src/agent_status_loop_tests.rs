//! UID/RV fence at the LOOP level (T7.1 Phase B, Q37; T7.7/Q63 review):
//! the orphan reset (watch lag vs. genuine crash) and the Running-write
//! spawn gate of the legacy attempt (no status owner => no execution),
//! over the deterministic fake apiserver of `agent_exec::status::fake`.
//! The watch-driven kill-slot cancellation is in `agents::fence_watch_tests`;
//! the write-level fences in `agent_exec::status::tests`; the pure loop
//! guards (H2/H3) in `agents::tests`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use super::*;
use crate::agent_exec::status::fake::{fake_agent_api, FakeAgentApi, Inject, Live};
use crate::agent_objects as objs;
use crate::agents::slot::AttemptToken;

const KEY: &str = "default/ag-1";
const NODE: &str = "node-1";

/// A bound record of `default/ag-1` on this node, `uid` + `phase` given.
fn record(uid: &str, phase: &str) -> AgentRecord {
    record_with_prompt(uid, phase, "do it")
}

/// [`record`] with an explicit `spec.prompt` (the empty-prompt fast-fail).
fn record_with_prompt(uid: &str, phase: &str, prompt: &str) -> AgentRecord {
    let raw = json!({
        "metadata": {"name": "ag-1", "namespace": "default", "uid": uid},
        "spec": {"prompt": prompt, "nodeName": NODE},
        "status": {"phase": phase}
    });
    AgentRecord {
        view: objs::agent_view(&raw).unwrap(),
        raw,
    }
}

/// The fake serving `ag-1` as a Running orphan (the restart case).
async fn fake_running(uid: &str) -> FakeAgentApi {
    let object = Some(Live::agent("ag-1", uid, objs::PHASE_RUNNING));
    fake_agent_api(Live {
        object,
        rv: 3,
        ..Live::default()
    })
    .await
}

fn terminal_body() -> Value {
    let done = objs::condition(objs::COND_READY, "True", "Completed", "done");
    objs::status_patch(objs::PHASE_SUCCEEDED, &[done])
}

fn reasons(v: &Value) -> Vec<&str> {
    v.pointer("/status/conditions")
        .and_then(Value::as_array)
        .map(|cs| cs.iter().filter_map(|c| c["reason"].as_str()).collect())
        .unwrap_or_default()
}

async fn slot_uid(killers: &Killers, key: &str) -> Option<String> {
    killers.lock().await.get(key).map(|s| s.uid.clone())
}

async fn slot_token(killers: &Killers, key: &str) -> Option<AttemptToken> {
    killers.lock().await.get(key).map(|s| s.token)
}

/// Isolated per-test data dir (tests share one pid, so the name carries
/// the test too).
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ip-agent-fence-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An executable stand-in runner that only records it was started.
fn marker_runner(dir: &Path, tag: &str) -> (PathBuf, PathBuf) {
    let runner = dir.join(format!("{tag}.sh"));
    let marker = dir.join(format!("{tag}.started"));
    std::fs::write(
        &runner,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&runner, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (runner, marker)
}

fn legacy_cfg(dir: PathBuf, runner: PathBuf) -> AgentRunnerConfig {
    let mut cfg = AgentRunnerConfig::new("http://127.0.0.1:1".into(), NODE.into(), dir);
    cfg.runner_bin = Some(runner);
    cfg.exec_timeout = Duration::from_secs(5);
    cfg
}

// --- Orphan reset (watch lag vs. genuine crash) ----------------------------------

/// A terminal body already CONFIRMED for this instance means the cached
/// Running view merely lags the watch: nothing is read, nothing is patched,
/// no reset slot is taken.
#[tokio::test]
async fn orphan_reset_skips_when_a_terminal_write_is_already_confirmed() {
    let api = fake_running("uid-1").await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;
    written
        .lock()
        .await
        .insert(dedupe_id(&orphan), terminal_body());
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!((live.gets, live.patches.len()), (0, 0), "no reset traffic");
    assert!(killers.lock().await.is_empty(), "no reset slot is taken");
}

/// THE race (Q37 review): the attempt's terminal write lands between the
/// reset's re-read and its PATCH. The stale RV loses the CAS (409), the
/// replay re-reads a Succeeded object and yields: the reset is never
/// written, the terminal status wins.
#[tokio::test]
async fn orphan_reset_yields_to_a_terminal_write_that_wins_the_cas() {
    let api = fake_running("uid-1").await;
    api.inject(Inject::WriteBefore(terminal_body())).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!(live.patches.len(), 1, "exactly one (rejected) reset PATCH");
    assert_eq!(
        live.patches[0]["metadata"]["resourceVersion"],
        json!("3"),
        "the reset is RV-fenced on the object it re-read"
    );
    let obj = live.object.unwrap();
    assert_eq!(objs::phase_of(&obj), objs::PHASE_SUCCEEDED, "{obj}");
    assert!(
        !reasons(&obj).contains(&"Restarted"),
        "the terminal status must not be overwritten: {obj}"
    );
    assert!(
        last_confirmed_body(&written, &orphan).await.is_none(),
        "nothing was confirmed"
    );
}

/// The genuine crash (Q37 at-least-once): a Running orphan without any
/// confirmed terminal body is reset to Pending/Restarted -- RV-fenced, and
/// the guard slot carries the instance's uid.
#[tokio::test]
async fn a_genuine_crashed_running_agent_is_reset_with_a_uid_stamped_slot() {
    let api = fake_running("uid-1").await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!(live.patches.len(), 1);
    assert_eq!(live.patches[0]["metadata"]["resourceVersion"], json!("3"));
    let obj = live.object.unwrap();
    assert_eq!(objs::phase_of(&obj), objs::PHASE_PENDING, "{obj}");
    assert!(reasons(&obj).contains(&"Restarted"), "{obj}");
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-1"));
    assert!(
        last_confirmed_body(&written, &orphan).await.is_some(),
        "the accepted reset is the confirmed body"
    );
}

/// L4: the marker is the reset's LICENSE. The key leased by a LIVE attempt
/// (same instance -- the attempt took it between the orphan scan and the
/// reset) means the `Running` is real: no marker, no read, no PATCH, and
/// the attempt's slot is untouched.
#[tokio::test]
async fn orphan_reset_never_rewrites_a_live_attempt_of_the_same_instance() {
    let api = fake_running("uid-1").await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (guard, rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("a free key is leased");
    let token = guard.token();

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!((live.gets, live.patches.len()), (0, 0), "no reset traffic");
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-1"));
    assert_eq!(
        slot_token(&killers, KEY).await,
        Some(token),
        "the attempt's slot"
    );
    assert!(*rx.borrow(), "the live attempt was not signalled");
    assert!(
        last_confirmed_body(&written, &orphan).await.is_none(),
        "nothing was confirmed"
    );
    drop(guard);
    assert!(killers.lock().await.is_empty());
}

/// Loop level: the real `run_task` never touches the apiserver for an
/// orphan whose terminal write is confirmed (two scans' worth of time).
#[tokio::test]
async fn run_loop_never_resets_an_orphan_whose_terminal_write_is_confirmed() {
    let api = fake_running("uid-1").await;
    let orphan = record("uid-1", objs::PHASE_RUNNING);
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    written
        .lock()
        .await
        .insert(dedupe_id(&orphan.view), terminal_body());
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(KEY.to_string(), orphan)])));
    let shutdown = infra::Shutdown::new();
    let loop_task = tokio::spawn(run_task(
        Arc::new(api.client()),
        Arc::new(legacy_cfg(
            PathBuf::from("/d/none"),
            PathBuf::from("/d/none"),
        )),
        desired,
        Arc::new(Mutex::new(BTreeMap::new())),
        written,
        shutdown.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(1200)).await; // RUN_PERIOD = 500 ms
    shutdown.trigger();
    let _ = loop_task.await;
    let live = api.live().await;
    assert_eq!(
        (live.gets, live.patches.len()),
        (0, 0),
        "the reset must be skipped"
    );
}

// --- Legacy attempt: no spawn without a confirmed Running status -----------------

/// An unconfirmed Running write (rejected here) means no execution: the
/// runner is never spawned, the Agent stays Pending with an observable
/// `StatusWriteRejected`, and nothing is cached as confirmed.
#[tokio::test]
async fn legacy_attempt_never_spawns_when_the_running_write_is_rejected() {
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING)),
        rv: 2,
        ..Live::default()
    })
    .await;
    api.inject(Inject::Reject(503)).await;
    let dir = temp_dir("rejected");
    let (runner, marker) = marker_runner(&dir, "runner");
    let cfg = legacy_cfg(dir, runner);
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let rec = record("uid-1", objs::PHASE_PENDING);
    let (tx, mut rx) = watch::channel(true);

    let outcome = run_attempt(&api.client(), &cfg, &written, &rec, &mut rx).await;

    let (phase, cond) = outcome.expect("a rejected Running write must be observable");
    assert_eq!(phase, objs::PHASE_PENDING);
    assert_eq!(cond["type"], json!(objs::COND_READY));
    assert_eq!(cond["status"], json!("False"));
    assert_eq!(cond["reason"], json!("StatusWriteRejected"));
    assert!(
        !marker.exists(),
        "no execution without a confirmed Running status"
    );
    let live = api.live().await;
    assert_eq!(
        live.patches.len(),
        1,
        "the Running PATCH was sent (and rejected)"
    );
    assert_eq!(
        objs::phase_of(live.object.as_ref().unwrap()),
        objs::PHASE_PENDING
    );
    assert!(written.lock().await.is_empty(), "nothing was confirmed");
    drop(tx);
}

/// Deleted (404) before the Running write: `None` -- nothing left to
/// patch, and still no execution.
#[tokio::test]
async fn legacy_attempt_has_nothing_to_patch_when_the_agent_was_deleted() {
    let api = fake_agent_api(Live {
        object: None,
        rv: 4,
        ..Live::default()
    })
    .await;
    let dir = temp_dir("deleted");
    let (runner, marker) = marker_runner(&dir, "runner");
    let cfg = legacy_cfg(dir, runner);
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let rec = record("uid-1", objs::PHASE_PENDING);
    let (tx, mut rx) = watch::channel(true);

    assert!(run_attempt(&api.client(), &cfg, &written, &rec, &mut rx)
        .await
        .is_none());
    assert!(!marker.exists());
    let live = api.live().await;
    assert_eq!(live.gets, 1, "one re-read, then gone");
    assert!(live.patches.is_empty());
    drop(tx);
}

// --- Stale non-Pending claim forgotten at attempt start ---------------------------

/// The deterministic `Running` body `run_attempt` writes (agent_exec.rs).
fn running_body() -> Value {
    objs::status_patch(
        objs::PHASE_RUNNING,
        &[objs::condition(
            objs::COND_READY,
            "True",
            "Executing",
            "runner started",
        )],
    )
}

/// A stand-in runner that records it was started AND exits 0 (the
/// `agent_no_overlap_tests` shape): the shell-builtin redirect needs no
/// PATH -- the runner's PATH is `<workspace>/tools` only, so an external
/// `touch` would exit 127 and masquerade as a RunnerFailed.
fn recording_runner(dir: &Path, tag: &str) -> (PathBuf, PathBuf) {
    let runner = dir.join(format!("{tag}.sh"));
    let marker = dir.join(format!("{tag}.started"));
    std::fs::write(&runner, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&runner, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (runner, marker)
}

/// A previous attempt's terminal `EmptyPrompt` body is still cached while
/// the live object reads Pending again (user reset / cancelled attempt):
/// the dedupe used to answer `Deduped` for the early Failed verdict BEFORE
/// any GET, so the live object stayed Pending while `backoff.remove` saw a
/// terminal outcome -- a re-attempt every scan, forever. The attempt now
/// forgets the stale claim first: the verdict is a real fenced PATCH.
#[tokio::test]
async fn attempt_start_forgets_a_stale_terminal_claim_so_the_first_verdict_lands() {
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING)),
        rv: 2,
        ..Live::default()
    })
    .await;
    let dir = temp_dir("stale-terminal");
    let (runner, marker) = marker_runner(&dir, "runner");
    let cfg = legacy_cfg(dir, runner);
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let rec = record_with_prompt("uid-1", objs::PHASE_PENDING, "   ");
    let stale = objs::status_patch(
        objs::PHASE_FAILED,
        &[fail_cond(
            "EmptyPrompt",
            "spec.prompt is empty; nothing to execute",
        )],
    );
    written
        .lock()
        .await
        .insert(dedupe_id(&rec.view), stale.clone());
    let (tx, mut rx) = watch::channel(true);

    let Some((phase, cond)) = run_attempt(&api.client(), &cfg, &written, &rec, &mut rx).await
    else {
        panic!("the empty-prompt verdict must be observable");
    };
    assert_eq!(phase, objs::PHASE_FAILED);
    assert_eq!(cond["reason"], json!("EmptyPrompt"));
    // Exactly what `execute_one` does with the verdict -- a REAL write.
    let outcome = patch_if_changed(
        &api.client(),
        &written,
        &rec.view,
        &objs::status_patch(phase, &[cond]),
    )
    .await;
    assert_eq!(outcome, PatchOutcome::Applied, "not silenced as Deduped");
    let live = api.live().await;
    assert_eq!(live.patches.len(), 1, "exactly one fenced PATCH");
    assert_eq!(
        live.patches[0]["status"], stale["status"],
        "the very status that was stale a moment ago"
    );
    assert_eq!(
        objs::phase_of(live.object.as_ref().unwrap()),
        objs::PHASE_FAILED,
        "live ends Failed"
    );
    assert!(!marker.exists(), "no execution for an empty prompt");
    drop(tx);
}

/// Same hazard on the Running gate (the `agent_no_overlap_tests`
/// Running-first shape): a previous attempt's `Running` echo is cached
/// while the live object reads Pending. The gate used to answer `Deduped`
/// -> `is_confirmed()` -> the runner spawned on an UNCONFIRMED status.
/// Now the attempt's FIRST patch is the Running write.
#[tokio::test]
async fn attempt_start_forgets_a_stale_running_claim_so_running_is_really_written() {
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING)),
        rv: 2,
        ..Live::default()
    })
    .await;
    let dir = temp_dir("stale-running");
    let (runner, marker) = recording_runner(&dir, "runner");
    let cfg = legacy_cfg(dir, runner);
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let rec = record("uid-1", objs::PHASE_PENDING);
    written
        .lock()
        .await
        .insert(dedupe_id(&rec.view), running_body());
    let (tx, mut rx) = watch::channel(true);

    let outcome = run_attempt(&api.client(), &cfg, &written, &rec, &mut rx).await;

    let patches = api.live().await.patches;
    assert_eq!(
        patches[0]["status"]["phase"],
        json!(objs::PHASE_RUNNING),
        "the attempt wrote Running first: {patches:?}"
    );
    assert!(
        marker.exists(),
        "the runner started on a confirmed Running status"
    );
    assert!(
        matches!(outcome, Some((phase, _)) if phase == objs::PHASE_SUCCEEDED),
        "the stand-in runner exits 0: {outcome:?}"
    );
    drop(tx);
}
