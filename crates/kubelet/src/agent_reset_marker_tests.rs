//! Reset-marker outcomes at the `reset_orphan` level (T7.7/Q63 review, P3):
//! the marker is kept ONLY by an `Applied` reset -- the one outcome whose
//! `Pending`/`Restarted` echo is coming (L4 cancels it, the 5 s TTL is the
//! backstop). `Gone` (nothing is left to reset) and `Failed` (transport,
//! rejection) have no echo coming, so the key is released at once,
//! token-fenced, and the next scan retries instead of idling behind the
//! TTL. A stale `Deduped` claim (the cache still holds this very body
//! while the object reads Running again) is forgotten BEFORE the write, so
//! the fenced write decides on the live object instead of doing nothing.
//! The crash / L4 / CAS-yield cases live in `agents::fence_tests`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{Mutex, Notify};

use super::slot::SlotOwner;
use super::*;
use crate::agent_exec::status::fake::{fake_agent_api, FakeAgentApi, Inject, Live};

const KEY: &str = "default/ag-1";

/// A bound record of `default/ag-1` on this node, `uid` + `phase` given.
fn record(uid: &str, phase: &str) -> AgentRecord {
    let raw = serde_json::json!({
        "metadata": {"name": "ag-1", "namespace": "default", "uid": uid},
        "spec": {"prompt": "do it", "nodeName": "node-1"},
        "status": {"phase": phase}
    });
    AgentRecord {
        view: objs::agent_view(&raw).unwrap(),
        raw,
    }
}

/// The exact reset body `reset_orphan` builds (the stale-claim fixture).
fn reset_body() -> Value {
    objs::status_patch(
        objs::PHASE_PENDING,
        &[fail_cond(
            "Restarted",
            "runner restarted while the Agent was Running; re-executing (at-least-once, Q37)",
        )],
    )
}

fn terminal_body() -> Value {
    let done = objs::condition(objs::COND_READY, "True", "Completed", "done");
    objs::status_patch(objs::PHASE_SUCCEEDED, &[done])
}

async fn fake_serving(uid: &str, phase: &str) -> FakeAgentApi {
    fake_agent_api(Live {
        object: Some(Live::agent("ag-1", uid, phase)),
        rv: 3,
        ..Live::default()
    })
    .await
}

fn fresh_caches() -> (Written, Killers) {
    (
        Arc::new(Mutex::new(BTreeMap::new())),
        Arc::new(Mutex::new(BTreeMap::new())),
    )
}

/// `(uid, owner)` of the slot at `KEY`, if any.
async fn slot_at(killers: &Killers) -> Option<(String, SlotOwner)> {
    killers
        .lock()
        .await
        .get(KEY)
        .map(|s| (s.uid.clone(), s.owner))
}

async fn live_phase(api: &FakeAgentApi) -> String {
    let live = api.live().await;
    objs::phase_of(live.object.as_ref().expect("the object is served")).to_string()
}

#[tokio::test]
async fn an_applied_reset_keeps_its_marker_for_the_echo() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!(live.patches.len(), 1);
    assert_eq!(objs::phase_of(&live.object.unwrap()), objs::PHASE_PENDING);
    assert_eq!(
        slot_at(&killers).await,
        Some(("uid-1".into(), SlotOwner::Marker)),
        "the echo (or the TTL backstop) releases it, not the outcome"
    );
    assert!(last_confirmed_body(&written, &orphan).await.is_some());
}

/// The cache holds EXACTLY the reset body while the object reads Running
/// again (an earlier reset whose write was lost / rolled back by the
/// controller). The old `Deduped` short-circuit left the Agent unreset for
/// good AND parked the marker behind the TTL.
#[tokio::test]
async fn a_stale_deduped_claim_does_not_silence_a_running_orphan() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;
    written
        .lock()
        .await
        .insert(dedupe_id(&orphan), reset_body());

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!(
        live.gets, 1,
        "the stale claim is forgotten: the live object decides"
    );
    assert_eq!(live.patches.len(), 1, "the reset is really written");
    // Premise guard: the forgotten claim WAS the reset body.
    assert_eq!(
        live.patches[0].pointer("/status"),
        reset_body().pointer("/status")
    );
    assert_eq!(objs::phase_of(&live.object.unwrap()), objs::PHASE_PENDING);
    assert_eq!(
        slot_at(&killers).await,
        Some(("uid-1".into(), SlotOwner::Marker))
    );
    assert_eq!(
        last_confirmed_body(&written, &orphan).await,
        Some(reset_body())
    );
}

/// `Gone` #1: the live object is already Pending (another writer reset it
/// first) -- re-read, nothing written, key released at once.
#[tokio::test]
async fn gone_releases_the_marker_when_the_live_object_is_already_pending() {
    let api = fake_serving("uid-1", objs::PHASE_PENDING).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!(
        (live.gets, live.patches.len()),
        (1, 0),
        "re-read, nothing written"
    );
    assert_eq!(
        slot_at(&killers).await,
        None,
        "nothing is pending: released"
    );
    assert!(last_confirmed_body(&written, &orphan).await.is_none());
}

/// `Gone` #2: a terminal write wins the CAS; the replay yields to the
/// Succeeded object -- the key the reset leased is released, not parked.
#[tokio::test]
async fn gone_releases_the_marker_when_a_terminal_write_wins_the_cas() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    api.inject(Inject::WriteBefore(terminal_body())).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!(live.patches.len(), 1, "the one rejected reset");
    assert_eq!(objs::phase_of(&live.object.unwrap()), objs::PHASE_SUCCEEDED);
    assert_eq!(slot_at(&killers).await, None, "the reset yielded: released");
    assert!(last_confirmed_body(&written, &orphan).await.is_none());
}

/// `Gone` #3: the Agent was deleted (404 on the re-read).
#[tokio::test]
async fn gone_releases_the_marker_when_the_agent_was_deleted() {
    let api = fake_agent_api(Live {
        object: None,
        rv: 3,
        ..Live::default()
    })
    .await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    let live = api.live().await;
    assert_eq!((live.gets, live.patches.len()), (1, 0));
    assert_eq!(
        slot_at(&killers).await,
        None,
        "nothing left to reset: released"
    );
    assert!(last_confirmed_body(&written, &orphan).await.is_none());
}

/// `Failed` #1: a rejected write has no echo coming -- the key is released
/// and nothing is confirmed, so the very next scan resets at once instead
/// of waiting out the 5 s TTL behind a marker that guards nothing.
#[tokio::test]
async fn a_rejected_reset_releases_the_marker_and_the_next_scan_retries_at_once() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    api.inject(Inject::Reject(503)).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    assert_eq!(api.live().await.patches.len(), 1, "the rejected reset");
    assert_eq!(live_phase(&api).await, objs::PHASE_RUNNING);
    assert_eq!(
        slot_at(&killers).await,
        None,
        "a rejected write has no echo coming"
    );
    assert!(last_confirmed_body(&written, &orphan).await.is_none());
    assert!(written.lock().await.is_empty(), "nothing confirmed");

    // The next scan: a free key, so the reset goes out immediately.
    reset_orphan(&api.client(), &written, &killers, &orphan).await;
    assert_eq!(api.live().await.patches.len(), 2);
    assert_eq!(live_phase(&api).await, objs::PHASE_PENDING);
    assert_eq!(
        slot_at(&killers).await,
        Some(("uid-1".into(), SlotOwner::Marker))
    );
}

/// `Failed` #2: a dropped connection (transport) -- same release, same
/// nothing-confirmed.
#[tokio::test]
async fn a_dropped_connection_releases_the_marker_and_nothing_is_confirmed() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    api.inject(Inject::Close).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    reset_orphan(&api.client(), &written, &killers, &orphan).await;

    assert_eq!(api.live().await.patches.len(), 1);
    assert_eq!(live_phase(&api).await, objs::PHASE_RUNNING);
    assert_eq!(slot_at(&killers).await, None);
    assert!(last_confirmed_body(&written, &orphan).await.is_none());
    assert!(written.lock().await.is_empty());
}

/// The release is TOKEN-fenced: a cancel removed the marker and a newer
/// LIVE attempt of the same instance took the key while the reset's PATCH
/// was in flight; when that PATCH then fails (the object was re-created
/// under another uid -> `Gone`), the release must leave the attempt alone.
#[tokio::test]
async fn the_release_never_touches_a_newer_attempt_of_the_same_instance() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    let gate = Arc::new(Notify::new());
    api.inject(Inject::Hold(Arc::clone(&gate))).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING).view;

    let reset = tokio::spawn({
        let (client, killers, written, orphan) = (
            api.client(),
            Arc::clone(&killers),
            Arc::clone(&written),
            orphan.clone(),
        );
        async move {
            reset_orphan(&client, &written, &killers, &orphan).await;
        }
    });
    // The PATCH is recorded and held; the marker is the key's tenant.
    let mut held = false;
    for _ in 0..100 {
        if api.live().await.patches.len() == 1 {
            held = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(held, "the reset PATCH reached the server");
    assert_eq!(
        slot_at(&killers).await,
        Some(("uid-1".into(), SlotOwner::Marker))
    );
    // An instance-agnostic cancel removes the marker; a new attempt of
    // the SAME instance leases the key (a fresh token).
    killers.lock().await.remove(KEY);
    let (guard, rx) = SlotGuard::acquire(Arc::clone(&killers), KEY, "uid-1")
        .await
        .expect("the key is free after the cancel");
    let attempt_token = guard.token();
    // The held PATCH is stale on release (another uid, bumped RV): 409,
    // the replay re-reads another instance -> Gone.
    api.replace(Some(Live::agent("ag-1", "uid-2", objs::PHASE_RUNNING)))
        .await;
    gate.notify_one();
    reset.await.unwrap();

    let (uid, owner, token) = {
        let slots = killers.lock().await;
        let slot = slots.get(KEY).expect("the attempt keeps the key");
        (slot.uid.clone(), slot.owner, slot.token)
    };
    assert_eq!((uid.as_str(), owner), ("uid-1", SlotOwner::Attempt));
    assert_eq!(token, attempt_token, "the newer attempt was not touched");
    assert!(*rx.borrow(), "and it was not signalled");
    assert!(
        written.lock().await.is_empty(),
        "the reset was never confirmed"
    );
    assert_eq!(
        objs::phase_of(&api.live().await.object.unwrap()),
        objs::PHASE_RUNNING,
        "the re-created instance was not rewritten"
    );
    drop(guard);
    assert!(killers.lock().await.is_empty());
}

/// Loop level: a reset rejected on one scan is retried on the very next
/// scan (RUN_PERIOD = 500 ms) -- not after the 5 s marker TTL.
#[tokio::test]
async fn run_loop_retries_a_failed_reset_on_the_next_scan() {
    let api = fake_serving("uid-1", objs::PHASE_RUNNING).await;
    api.inject(Inject::Reject(503)).await;
    let (written, killers) = fresh_caches();
    let orphan = record("uid-1", objs::PHASE_RUNNING);
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(KEY.to_string(), orphan)])));
    let cfg = Arc::new(AgentRunnerConfig::new(
        "http://127.0.0.1:1".into(),
        "node-1".into(),
        PathBuf::from("/d/none"),
    ));
    let shutdown = infra::Shutdown::new();
    let loop_task = tokio::spawn(run_task(
        Arc::new(api.client()),
        cfg,
        desired,
        Arc::clone(&killers),
        Arc::clone(&written),
        shutdown.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(1_600)).await; // three scans' worth
    shutdown.trigger();
    let _ = loop_task.await;

    let live = api.live().await;
    assert_eq!(
        live.patches.len(),
        2,
        "the rejected reset, then the retry on the next scan -- nothing within the TTL"
    );
    assert_eq!(objs::phase_of(&live.object.unwrap()), objs::PHASE_PENDING);
    assert_eq!(
        slot_at(&killers).await,
        Some(("uid-1".into(), SlotOwner::Marker)),
        "the landed reset keeps its marker for the echo"
    );
}
