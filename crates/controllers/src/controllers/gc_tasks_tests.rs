//! Leadership ownership of GC tasks (TODO **T3.1b**, decision **Q20**;
//! static-review issue 5): the hand-off (`spawn_gc_on_delete`) and the
//! backstop retry (`poke_due`) run inside `run_task_supervisor`'s `JoinSet`,
//! so aborting the supervisor -- what `runner::abort_set` does on leadership
//! loss -- aborts every in-flight cascade sweep and orphan retry with it. A
//! `Closed` registry drops the task instead of leaking a detached spawn.
//!
//! Deterministic: a [`Client`] double whose `list` never resolves holds a
//! drop probe, so "the task was dropped" is an observable fact, polled with
//! a bounded `eventually!` rather than a fixed sleep.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{Key, KeyPrefix, StoredEntry, Watch, WatchEvent};
use tokio::sync::mpsc;

use super::gc_orphan::run_task_supervisor;
use super::gc_orphan_test_support::eventually;
use super::Caches;
use crate::client::Client;
use crate::error::ControllerError;
use crate::runner_worker::spawn_gc_on_delete;

/// Set when the probe's scope -- the pending `list` future -- is dropped,
/// i.e. when the task holding it was aborted.
struct DropProbe(Arc<AtomicBool>);
impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Every `list` blocks forever (a cascade sweep / orphan pass stuck on the
/// store); the probe it holds is dropped only when the task is dropped.
struct BlockingClient {
    entered: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl BlockingClient {
    fn new() -> Self {
        Self {
            entered: Arc::new(AtomicUsize::new(0)),
            dropped: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl Client for BlockingClient {
    async fn list(&self, _: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let _probe = DropProbe(self.dropped.clone());
        std::future::pending().await
    }
    async fn get(&self, _: &Key) -> Result<Option<Value>, ControllerError> {
        unreachable!("a blocked sweep never gets this far")
    }
    async fn create(&self, _: &Key, _: Value) -> Result<Value, ControllerError> {
        unreachable!("a blocked sweep never writes")
    }
    async fn update(&self, _: &Key, _: Value, _: Option<u64>) -> Result<Value, ControllerError> {
        unreachable!("a blocked sweep never writes")
    }
    async fn delete(&self, _: &Key) -> Result<(), ControllerError> {
        unreachable!("a blocked sweep never deletes")
    }
    async fn delete_if_revision(&self, _: &Key, _: u64) -> Result<(), ControllerError> {
        unreachable!("a blocked sweep never deletes")
    }
    async fn watch(&self, _: &KeyPrefix, _: Option<u64>) -> Result<Watch, ControllerError> {
        unreachable!("a blocked sweep never watches")
    }
}

fn owner_delete_event() -> WatchEvent {
    WatchEvent::Delete {
        key: "/registry/apps/deployments/default/web".into(),
        mod_revision: 2,
        prev: Some(Arc::new(StoredEntry {
            key: "/registry/apps/deployments/default/web".into(),
            value: json!({"kind": "Deployment", "metadata": {"name": "web", "uid": "u"}}),
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        })),
    }
}

/// Both task kinds (cascade hand-off + orphan retry) run inside the
/// supervisor's `JoinSet`; aborting the supervisor aborts them.
#[tokio::test]
async fn aborting_the_supervisor_aborts_every_gc_task() {
    let caches = Arc::new(Caches::new());
    let (tx, rx) = mpsc::unbounded_channel();
    caches.orphan_intents.attach_task_registry(tx);
    let blocking = Arc::new(BlockingClient::new());
    let entered = blocking.entered.clone();
    let dropped = blocking.dropped.clone();
    let client: Arc<dyn Client> = blocking.clone();
    let supervisor = tokio::spawn(run_task_supervisor(rx));

    // 1. Cascade hand-off (Background delete) -> sweep -> blocked `list`.
    caches.mark_all_synced();
    spawn_gc_on_delete(&client, &caches, &owner_delete_event());
    // 2. Orphan retry: an APPLIED, due intent -> `poke_due` -> blocked `list`.
    let identity = super::gc_orphan::identity_of(&json!({
        "kind": "Deployment", "metadata": {"name": "web", "uid": "u"}
    }))
    .unwrap();
    caches.orphan_intents.activate(identity.clone());
    super::gc_orphan::poke_due(&client, &caches);
    eventually!(5000, async { entered.load(Ordering::SeqCst) >= 2 });
    assert!(
        !dropped.load(Ordering::SeqCst),
        "still running under the term"
    );

    // `runner::abort_set` on leadership loss.
    supervisor.abort();
    assert!(supervisor.await.unwrap_err().is_cancelled());
    eventually!(5000, async { dropped.load(Ordering::SeqCst) });
}

/// A registry whose receiver is gone answers `Closed` and the task is
/// DROPPED: nothing runs, so nothing can outlive the term.
#[tokio::test]
async fn a_closed_registry_drops_the_task_instead_of_running_detached() {
    let caches = Arc::new(Caches::new());
    let (tx, rx) = mpsc::unbounded_channel();
    caches.orphan_intents.attach_task_registry(tx);
    let client = Arc::new(BlockingClient::new());
    let entered = client.entered.clone();
    let client: Arc<dyn Client> = client;
    let supervisor = tokio::spawn(run_task_supervisor(rx));
    supervisor.abort();
    let _ = supervisor.await;

    spawn_gc_on_delete(&client, &caches, &owner_delete_event());
    caches.orphan_intents.activate(
        super::gc_orphan::identity_of(&json!({
            "kind": "Deployment", "metadata": {"name": "web", "uid": "u"}
        }))
        .unwrap(),
    );
    super::gc_orphan::poke_due(&client, &caches);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        entered.load(Ordering::SeqCst),
        0,
        "a dropped task never lists"
    );
}

/// Without any supervisor (hand-built caches in unit tests) the hand-off
/// still runs through the documented detached fallback: the cascade sweep
/// completes and the (empty) universe is swept without touching storage.
#[tokio::test]
async fn without_a_registry_the_handoff_falls_back_to_a_detached_task() {
    let caches = Arc::new(Caches::new());
    caches.mark_all_synced();
    let client = super::gc_orphan_test_support::storage_client();
    spawn_gc_on_delete(&client, &caches, &owner_delete_event());
    tokio::task::yield_now().await;
    assert!(caches.orphan_intents.claims() == 0);
}
