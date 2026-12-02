//! Test support (TODO **T8.3**/**T8.5**): a delegating [`Client`] with ONE
//! deterministic interleaving for the pipeline tests. The tests name the
//! exact call -- the Nth `get` of a key, a succeeded `update`, or a
//! compare-and-delete -- at which another writer lands a concurrent update
//! ([`Hook::Touch`], [`Hook::Rewrite`]) or the worker dies ([`Hook::Crash`]).
//! Everything else reaches the inner storage untouched; `fail_deletes`
//! turns every compare-and-delete into a backend failure (the degraded
//! sweep). No timing, no sleeps: the order of the calls IS the interleave.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::error::ControllerError;
use crate::object::resource_version;

/// The client type every pipeline test hands to `reconcile`.
pub(super) type TestClient = Arc<dyn Client>;

/// The client call a [`Trigger`] watches.
#[derive(PartialEq, Eq)]
pub(super) enum Call {
    Get,
    /// An update that SUCCEEDED: the hook fires between the stored write
    /// and the caller's next step (a finalizer drop that landed, then a
    /// concurrent write or a crash before the terminal delete).
    Update,
    DeleteIfRevision,
}

/// What the injected interleaving does when its trigger fires.
pub(super) enum Hook {
    /// Another writer CASes an annotation onto the object right after this
    /// client's read took its snapshot: the snapshot's revision is stale.
    Touch,
    /// Another writer CASes a JSON merge patch onto the live object right
    /// after this client's read took its snapshot (a reactivated child, a
    /// same-name recreation, ...): the read still returns the pre-write
    /// snapshot, so a CAS / compare-and-delete on its revision loses.
    Rewrite(Value),
    /// Another writer CASes a JSON merge patch onto the live object right
    /// after this client's read took its snapshot AND the read returns the
    /// post-write object: the controller observes the edit on this very
    /// read (an operator flip-back landing between a commit and the
    /// `still_current` re-read of the same pass). A read-only hook: on an
    /// [`Call::Update`] it is a no-op (the caller already holds the
    /// post-write object).
    Edit(Value),
    /// The worker dies here (the caller sees an error); on a delete the
    /// delete never reaches the storage, on an update the write has landed
    /// and only the caller's NEXT step never runs.
    Crash,
}

/// RFC 7386-style merge (objects recurse, `null` deletes, anything else
/// replaces) of `patch` into `target`. Pure.
fn merge_into(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(fields), Value::Object(changes)) => {
            for (key, change) in changes {
                match change {
                    Value::Null => {
                        fields.remove(key);
                    }
                    _ => merge_into(fields.entry(key.clone()).or_insert(Value::Null), change),
                }
            }
        }
        (slot, change) => *slot = change.clone(),
    }
}

pub(super) struct Trigger {
    pub call: Call,
    pub key: Key,
    /// 1-based occurrence of `call` on `key` that fires the hook (one-shot).
    pub hit: usize,
    pub hook: Hook,
}

/// Delegates everything to `inner` except the one trigger and the
/// delete-failure switch.
pub(super) struct Interleave {
    inner: TestClient,
    trigger: Mutex<Option<(Trigger, usize)>>,
    /// Every `delete_if_revision` fails while set (a stuck backend).
    pub fail_deletes: AtomicBool,
}

pub(super) fn interleave(inner: TestClient, trigger: Option<Trigger>) -> Arc<Interleave> {
    Arc::new(Interleave {
        inner,
        trigger: Mutex::new(trigger.map(|t| (t, 0))),
        fail_deletes: AtomicBool::new(false),
    })
}

impl Interleave {
    /// Count the call and hand out the hook when the trigger's hit lands.
    fn fire(&self, call: Call, key: &Key) -> Option<Hook> {
        let mut slot = self.trigger.lock().unwrap();
        let (trigger, seen) = slot.as_mut()?;
        if trigger.call != call || &trigger.key != key {
            return None;
        }
        *seen += 1;
        if *seen != trigger.hit {
            return None;
        }
        slot.take().map(|(trigger, _)| trigger.hook)
    }

    /// The other writer's CAS: it reads the LIVE object, merges the hook's
    /// edit onto it and writes (it wins); returns what it wrote. The
    /// caller keeps whatever it had, so a CAS / compare-and-delete on that
    /// revision loses. `Hook::Crash` never reaches here.
    async fn land(&self, key: &Key, hook: Hook) -> Result<Value, ControllerError> {
        let live = self
            .inner
            .get(key)
            .await?
            .expect("interleave: the object vanished under the trigger");
        let mut next = live.clone();
        match hook {
            Hook::Touch => {
                next["metadata"]["annotations"] = json!({"init-pro.io/interleaved": "true"});
            }
            Hook::Rewrite(patch) | Hook::Edit(patch) => merge_into(&mut next, &patch),
            Hook::Crash => unreachable!("handled by the caller"),
        }
        self.inner.update(key, next, resource_version(&live)).await
    }
}

fn crash(key: &Key) -> ControllerError {
    ControllerError::Internal(format!("injected worker crash at {}", key.as_path()))
}

#[async_trait]
impl Client for Interleave {
    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<Value>, ControllerError> {
        self.inner.list(prefix).await
    }

    async fn get(&self, key: &Key) -> Result<Option<Value>, ControllerError> {
        let read = self.inner.get(key).await?;
        match self.fire(Call::Get, key) {
            None => Ok(read),
            Some(Hook::Crash) => Err(crash(key)),
            Some(hook) => {
                // `Edit` lets the controller observe the edit on this very
                // read; every other hook leaves it the stale snapshot.
                let observed = matches!(hook, Hook::Edit(_));
                let written = self.land(key, hook).await?;
                match observed {
                    true => Ok(Some(written)),
                    false => Ok(read),
                }
            }
        }
    }

    async fn create(&self, key: &Key, value: Value) -> Result<Value, ControllerError> {
        self.inner.create(key, value).await
    }

    async fn update(
        &self,
        key: &Key,
        value: Value,
        if_revision: Option<u64>,
    ) -> Result<Value, ControllerError> {
        let written = self.inner.update(key, value, if_revision).await?;
        match self.fire(Call::Update, key) {
            // `Edit` is a no-op here: `written` IS the post-write object.
            None | Some(Hook::Edit(_)) => Ok(written),
            // The write landed; the worker died right after it.
            Some(Hook::Crash) => Err(crash(key)),
            Some(hook) => {
                self.land(key, hook).await?;
                Ok(written)
            }
        }
    }

    async fn delete(&self, key: &Key) -> Result<(), ControllerError> {
        self.inner.delete(key).await
    }

    async fn delete_if_revision(&self, key: &Key, rv: u64) -> Result<(), ControllerError> {
        if self.fail_deletes.load(Ordering::SeqCst) {
            return Err(ControllerError::Internal(format!(
                "delete blocked for {}",
                key.as_path()
            )));
        }
        if self.fire(Call::DeleteIfRevision, key).is_some() {
            return Err(crash(key)); // only `Hook::Crash` is meaningful here
        }
        self.inner.delete_if_revision(key, rv).await
    }

    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<u64>,
    ) -> Result<storage::Watch, ControllerError> {
        self.inner.watch(prefix, start_revision).await
    }
}
