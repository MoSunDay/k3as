//! Leadership-owned GC task registry (TODO **T3.1b**, decision **Q20**).
//!
//! Static-review issue 5: `spawn_gc_on_delete` and `poke_due` used to
//! `tokio::spawn` detached tasks. Those tasks were invisible to the
//! controller set, so `abort_set` on leadership loss (or shutdown) left
//! every in-flight cascade sweep and orphan retry running against a store
//! the process no longer led -- and a retry could even outlive the
//! leadership term that created it.
//!
//! The fix: event handlers are synchronous and cannot await, so they hand
//! the task to a registry-backed unbounded channel. The controller set
//! spawns ONE supervisor ([`super::gc_orphan::run_task_supervisor`]) that
//! owns a `JoinSet` and is itself a member of `set`; `abort_set` aborts the
//! supervisor, dropping the `JoinSet` and aborting every GC task with it.
//! `SubmitOutcome::Closed` (a registry WAS attached but its receiver is
//! gone) deliberately drops the task instead of falling back to a detached
//! spawn, so the post-abort window cannot leak a task either. The detached
//! fallback exists only for hand-built caches with no supervisor at all
//! (unit tests).
//!
//! Boundary (acknowledged): the registry is process-local memory with no
//! crash safety. A restart forgets queued tasks exactly like it forgets
//! pending intents; the 2s backstop sweep and the owner DELETE events
//! rebuild the work from storage. Nothing here is durable.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc;

use super::gc_orphan_identity::OwnerIdentity;
use super::Caches;
use crate::client::Client;

/// A GC task owned by the leadership task set.
pub(crate) enum GcTask {
    /// Post-apply owner DELETE: activate the Orphan intent / cascade sweep.
    OwnerDeleted {
        client: Arc<dyn Client>,
        caches: Arc<Caches>,
        owner: Value,
    },
    /// Backstop retry of a due Orphan intent.
    Retry {
        client: Arc<dyn Client>,
        caches: Arc<Caches>,
        identity: OwnerIdentity,
    },
}

/// What [`GcTaskRegistry::submit`] did with a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubmitOutcome {
    /// Handed to the leadership-owned supervisor.
    Submitted,
    /// No supervisor was ever attached (hand-built caches in tests): the
    /// caller may fall back to a detached task.
    NoRegistry,
    /// A supervisor was attached but its receiver is gone (leadership lost /
    /// shutting down): DROP the task, never fall back to a detached spawn.
    Closed,
}

/// Leadership-scoped task registry (see the module docs). Explicitly shared
/// through [`super::gc_intents::OrphanIntents`], never a process-global
/// singleton.
#[derive(Default)]
pub(crate) struct GcTaskRegistry {
    /// `None` only until the first leadership term attached a channel; it
    /// is never reset, so `NoRegistry` (the detached fallback) can never
    /// come back once a supervisor existed.
    sender: Mutex<Option<mpsc::UnboundedSender<GcTask>>>,
}

impl GcTaskRegistry {
    /// Attach the receiver end of a fresh controller set (each leadership
    /// acquisition calls this; the previous supervisor is already aborted).
    pub(crate) fn attach(&self, sender: mpsc::UnboundedSender<GcTask>) {
        *self.sender.lock().expect("gc task registry poisoned") = Some(sender);
    }

    pub(crate) fn submit(&self, task: GcTask) -> SubmitOutcome {
        let guard = self.sender.lock().expect("gc task registry poisoned");
        match guard.as_ref() {
            Some(tx) => {
                if tx.send(task).is_ok() {
                    SubmitOutcome::Submitted
                } else {
                    SubmitOutcome::Closed
                }
            }
            None => SubmitOutcome::NoRegistry,
        }
    }
}
