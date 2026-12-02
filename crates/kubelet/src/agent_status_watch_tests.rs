//! Watch-driven kill-slot cancellation (T7.1 Phase B, Q37 review; T7.7
//! no-overlap review) over the deterministic fake apiserver of
//! `agent_exec::status::fake` (LIST + one NDJSON watch stream): a MODIFIED
//! that unbinds the Agent drops the desired entry and kills the attempt at
//! once, a delete + re-create (new uid) cancels ONLY the old instance's
//! attempt, and -- the regression -- the MODIFIED echo of a running
//! attempt's own status write (same uid) never kills it. A cancel SIGNALS
//! the attempt: its slot stays leased until the attempt's guard drops, and
//! the replacement (same or new uid) is refused until then. Orphan reset /
//! no-spawn cases: `agents::fence_tests`; the run-loop lease:
//! `agents::no_overlap_tests`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::*;
use crate::agent_exec::status::fake::{fake_agent_api, Live};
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

fn event(typ: &str, object: &Value) -> Value {
    json!({"type": typ, "object": object})
}

async fn slot_uid(killers: &Killers, key: &str) -> Option<String> {
    killers.lock().await.get(key).map(|s| s.uid.clone())
}

/// `SlotGuard::acquire` on an occupied key: `None` (the lease invariant).
async fn acquire(killers: &Killers, key: &str, uid: &str) -> Option<SlotGuard> {
    SlotGuard::acquire(Arc::clone(killers), key, uid)
        .await
        .map(|(guard, _rx)| guard)
}

// --- Watch-driven slot cancellation ---------------------------------------------

/// One `watch_cycle` over a fake that LISTs `list_items`, streams
/// `watch_lines` and closes the watch (the cycle ends with
/// "watch stream ended", as against a real server after a disconnect).
async fn watch_with(
    list_items: Vec<Value>,
    watch_lines: Vec<Value>,
    desired: &Desired,
    killers: &Killers,
) {
    let api = fake_agent_api(Live {
        list_items,
        watch_lines,
        ..Live::default()
    })
    .await;
    let shutdown = infra::Shutdown::new();
    let ended = watch_cycle(&api.client(), NODE, desired, killers, &shutdown).await;
    assert_eq!(ended, Err("watch stream ended".to_string()));
}

/// A MODIFIED that moves the Agent to another node (or unbinds it) drops
/// the desired entry at once and kills the in-flight attempt; it never
/// enters this node's desired map (Q37).
#[tokio::test]
async fn watch_unbind_forgets_the_desired_entry_and_kills_the_attempt() {
    let bound = record("uid-1", objs::PHASE_PENDING).raw;
    let elsewhere = {
        let mut v = bound.clone();
        v["spec"]["nodeName"] = json!("node-2");
        v
    };
    let unbound = {
        let mut v = bound.clone();
        v["spec"]["nodeName"] = Value::Null;
        v
    };
    for moved in [elsewhere, unbound] {
        let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(
            KEY.to_string(),
            record("uid-1", objs::PHASE_PENDING),
        )])));
        let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
        let (slot, rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
            .await
            .expect("a free key is leased");

        watch_with(
            vec![bound.clone()],
            vec![event("MODIFIED", &moved)],
            &desired,
            &killers,
        )
        .await;

        assert!(
            !desired.lock().await.contains_key(KEY),
            "stale desired entry"
        );
        // T7.7 no-overlap review: the cancel SIGNALS the attempt; its slot
        // stays leased until the attempt's guard drops (after its teardown).
        assert!(!*rx.borrow(), "the attempt's receiver is told to die");
        assert_eq!(
            slot_uid(&killers, KEY).await.as_deref(),
            Some("uid-1"),
            "the attempt slot is cancelled"
        );
        assert!(
            acquire(&killers, KEY, "uid-1").await.is_none(),
            "no replacement overlaps the cancelled attempt"
        );
        drop(slot);
        assert_eq!(
            slot_uid(&killers, KEY).await,
            None,
            "the guard released the key"
        );
    }
}

/// THE regression: every status write of a running attempt is echoed as a
/// MODIFIED of the SAME uid. The re-create cancellation keys on "another
/// uid", so the echo never kills the attempt that wrote it.
#[tokio::test]
async fn same_uid_modified_echo_never_cancels_the_running_attempt() {
    let running = record("uid-1", objs::PHASE_RUNNING).raw;
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(
        KEY.to_string(),
        record("uid-1", objs::PHASE_PENDING),
    )])));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (slot, rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("a free key is leased");

    watch_with(
        vec![running.clone()],
        vec![event("MODIFIED", &running)],
        &desired,
        &killers,
    )
    .await;

    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-1"));
    assert!(*rx.borrow(), "the attempt keeps going through its own echo");
    let rec = desired.lock().await.get(KEY).cloned().unwrap();
    assert_eq!(rec.view.uid, "uid-1");
    assert_eq!(rec.view.phase, objs::PHASE_RUNNING);
    drop(slot);
}

/// Delete + re-create delivered as MODIFIED (new uid): only the OLD
/// instance's slot is cancelled; when the new instance's attempt takes
/// the key, the old guard's drop must not remove it.
#[tokio::test]
async fn recreated_instance_cancels_only_the_old_slot() {
    let old = record("uid-1", objs::PHASE_PENDING).raw;
    let new = record("uid-2", objs::PHASE_PENDING).raw;
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(
        KEY.to_string(),
        record("uid-1", objs::PHASE_PENDING),
    )])));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old_slot, old_rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("a free key is leased");

    watch_with(vec![old], vec![event("MODIFIED", &new)], &desired, &killers).await;

    assert!(
        !*old_rx.borrow(),
        "the old instance's attempt is told to die"
    );
    // T7.7 no-overlap review: only the OLD instance's attempt is
    // cancelled -- signalled, its slot stays leased until its guard drops.
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-1"));
    assert_eq!(desired.lock().await.get(KEY).unwrap().view.uid, "uid-2");
    assert!(
        acquire(&killers, KEY, "uid-2").await.is_none(),
        "the new instance's attempt waits out the old attempt's teardown"
    );
    drop(old_slot); // the old attempt is done
    assert_eq!(slot_uid(&killers, KEY).await, None);
    let (new_slot, new_rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-2")
        .await
        .expect("the released key is leased to the new instance");
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-2"));
    assert!(*new_rx.borrow());
    drop(new_slot);
}

/// The LIST backstop: a slot of an instance that is no longer the live
/// object (re-created while the watch was down) is cancelled on relist.
/// (A same-uid slot surviving the relist is covered by the echo case
/// above, whose LIST runs first with the very same uid.)
#[tokio::test]
async fn relist_cancels_the_slot_of_an_instance_that_no_longer_exists() {
    let new = record("uid-2", objs::PHASE_PENDING).raw;
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::new()));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old_slot, old_rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("a free key is leased");

    watch_with(vec![new], Vec::new(), &desired, &killers).await;

    assert!(!*old_rx.borrow(), "the dead instance's slot is cancelled");
    // Signalled, still leased by the dead instance until its guard drops.
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-1"));
    assert!(acquire(&killers, KEY, "uid-2").await.is_none());
    assert_eq!(
        desired.lock().await.get(KEY).unwrap().view.uid,
        "uid-2",
        "the relist installs the live instance"
    );
    drop(old_slot);
    assert_eq!(slot_uid(&killers, KEY).await, None);
}

/// Same-UID unbind -> rebind (the T7.7 review regression): the unbind
/// kills attempt #1, the rebind restores the desired entry, and the new
/// attempt (same uid, NEW attempt token) must survive attempt #1's delayed
/// guard drop -- the old uid-only release used to remove it here, which
/// let the run loop spawn a duplicate.
#[tokio::test]
async fn same_uid_unbind_rebind_keeps_the_new_attempt_slot() {
    let bound = record("uid-1", objs::PHASE_PENDING).raw;
    let elsewhere = {
        let mut v = bound.clone();
        v["spec"]["nodeName"] = json!("node-2");
        v
    };
    let desired: Desired = Arc::new(Mutex::new(BTreeMap::from([(
        KEY.to_string(),
        record("uid-1", objs::PHASE_PENDING),
    )])));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let (old, old_rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("a free key is leased");

    watch_with(
        vec![bound.clone()],
        vec![event("MODIFIED", &elsewhere), event("MODIFIED", &bound)],
        &desired,
        &killers,
    )
    .await;

    assert!(!*old_rx.borrow(), "the unbind kills attempt #1");
    assert_eq!(
        desired.lock().await.get(KEY).unwrap().view.uid,
        "uid-1",
        "the rebind restores the desired entry"
    );
    // T7.7 no-overlap review: the rebound entry is desired, but attempt #1
    // (same uid) still leases the key -- the run loop's acquire is refused
    // until attempt #1's guard drops; only then does attempt #2 start.
    assert!(
        acquire(&killers, KEY, "uid-1").await.is_none(),
        "the rebind must not overlap the attempt it replaces"
    );
    assert_eq!(slot_uid(&killers, KEY).await.as_deref(), Some("uid-1"));
    drop(old);
    assert_eq!(slot_uid(&killers, KEY).await, None);
    let (new, new_rx) = SlotGuard::acquire(killers.clone(), KEY, "uid-1")
        .await
        .expect("the released key is leased to the rebound attempt");
    assert!(*new_rx.borrow(), "the new attempt keeps going");
    drop(new);
}
