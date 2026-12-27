//! Cancel-safe, zero-background-task leader-follower group commit for
//! [`super::RdbStorage`].
//!
//! Concurrent `create` / `update` / `delete` callers push requests into a
//! bounded queue. One elected leader acquires `RdbStorage::state`, drains up
//! to [`MAX_BATCH`] pending ops, evaluates CAS sequentially over an in-batch
//! key overlay, commits all mutating entries in ONE atomic RocksDB
//! `WriteBatch` (single `sync = true` fsync), then publishes `ObjCache`,
//! `ReplayCache`, and broadcast events in strict revision order.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};

use rdb::store::WriteBatch;
use tokio::sync::{oneshot, Notify};

use super::keys::{self, LogRecord};
use super::{RdbStorage, State};
use crate::entry::{Revision, StoredEntry, WatchEvent};
use crate::error::StorageError;

/// Maximum number of concurrent write operations coalesced into one fsync.
const MAX_BATCH: usize = 256;

/// One validated storage mutation awaiting group commit.
pub(super) enum WriteOp {
    Create {
        path: String,
        value: serde_json::Value,
    },
    Update {
        path: String,
        value: serde_json::Value,
        if_revision: Option<Revision>,
    },
    Delete {
        path: String,
        if_revision: Option<Revision>,
    },
}

/// Typed reply returned to the submitting caller after durable commit.
pub(super) enum WriteReply {
    Entry(StoredEntry),
    Deleted(Option<StoredEntry>),
}

type ReplyTx = oneshot::Sender<Result<WriteReply, StorageError>>;

struct PendingWrite {
    op: WriteOp,
    reply: ReplyTx,
}

struct PendingState {
    leader_active: bool,
    queue: VecDeque<PendingWrite>,
}

/// Queue + leader handoff state embedded inside [`super::RdbStorage`].
pub(super) struct WriteGroup {
    pending: StdMutex<PendingState>,
    leader_released: Notify,
}

impl WriteGroup {
    pub(super) fn new() -> Self {
        Self {
            pending: StdMutex::new(PendingState {
                leader_active: false,
                queue: VecDeque::new(),
            }),
            leader_released: Notify::new(),
        }
    }

    /// Submit `op` for durable group commit and await its linearizable result.
    pub(super) async fn submit(
        &self,
        storage: &RdbStorage,
        op: WriteOp,
    ) -> Result<WriteReply, StorageError> {
        let (tx, mut rx) = oneshot::channel();
        {
            let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            q.queue.push_back(PendingWrite { op, reply: tx });
        }

        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            let notified = self.leader_released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let become_leader = {
                let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                if !q.leader_active && !q.queue.is_empty() {
                    q.leader_active = true;
                    true
                } else {
                    false
                }
            };
            if become_leader {
                self.drain_as_leader(storage).await;
                continue;
            }
            tokio::select! {
                biased;
                res = &mut rx => {
                    return res.unwrap_or_else(|_| {
                        Err(StorageError::Backend(
                            "write group leader dropped before commit reply".to_string(),
                        ))
                    });
                }
                _ = notified => {}
            }
        }
    }

    /// Drain queued writes in coalesced batches until empty, acquiring
    /// `storage.state` once per batch so `watch`/`compact` interleave fairly.
    async fn drain_as_leader(&self, storage: &RdbStorage) {
        let _guard = LeaderGuard { group: self };
        loop {
            let batch = {
                let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                if q.queue.is_empty() {
                    q.leader_active = false;
                    break;
                }
                let count = q.queue.len().min(MAX_BATCH);
                q.queue.drain(..count).collect::<Vec<_>>()
            };
            let mut st = storage.state.lock().await;
            commit_batch(storage, &mut st, batch).await;
        }
    }
}

/// Ensures leadership is always released and waiters woken, even on cancel.
struct LeaderGuard<'a> {
    group: &'a WriteGroup,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        {
            let mut q = self.group.pending.lock().unwrap_or_else(|e| e.into_inner());
            q.leader_active = false;
        }
        self.group.leader_released.notify_waiters();
    }
}

struct CommittedOp {
    path: String,
    entry: Option<Arc<StoredEntry>>,
    rev: Revision,
    ev: WatchEvent,
}

struct PlannedReply {
    reply: ReplyTx,
    mutated: bool,
    outcome: Result<WriteReply, StorageError>,
}

struct BatchBuilder<'a> {
    storage: &'a RdbStorage,
    overlay: HashMap<String, Option<Arc<StoredEntry>>>,
    wb: WriteBatch,
    next_rev: Revision,
    committed: Vec<CommittedOp>,
}

impl<'a> BatchBuilder<'a> {
    fn current(&self, path: &str) -> Option<Arc<StoredEntry>> {
        match self.overlay.get(path) {
            Some(v) => v.clone(),
            None => self.storage.cache.get_shared(path),
        }
    }

    fn plan_one(&mut self, op: WriteOp) -> (bool, Result<WriteReply, StorageError>) {
        match op {
            WriteOp::Create { path, value } => {
                if self.current(&path).is_some() {
                    return (false, Err(StorageError::AlreadyExists { key: path }));
                }
                let rev = self.next_rev + 1;
                let entry = StoredEntry {
                    key: path.clone(),
                    value,
                    create_revision: rev,
                    mod_revision: rev,
                    version: 1,
                };
                self.stage_put(path, entry, rev)
            }
            WriteOp::Update {
                path,
                value,
                if_revision,
            } => {
                let Some(cur) = self.current(&path) else {
                    return (false, Err(StorageError::NotFound { key: path }));
                };
                if let Err(e) = check_cas(&path, cur.mod_revision, if_revision) {
                    return (false, Err(e));
                }
                let rev = self.next_rev + 1;
                let entry = StoredEntry {
                    key: path.clone(),
                    value,
                    create_revision: cur.create_revision,
                    mod_revision: rev,
                    version: cur.version + 1,
                };
                self.stage_put(path, entry, rev)
            }
            WriteOp::Delete { path, if_revision } => {
                let Some(cur) = self.current(&path) else {
                    return (false, Ok(WriteReply::Deleted(None)));
                };
                if let Err(e) = check_cas(&path, cur.mod_revision, if_revision) {
                    return (false, Err(e));
                }
                let rev = self.next_rev + 1;
                let ev = WatchEvent::Delete {
                    key: path.clone(),
                    mod_revision: rev,
                    prev: Some(Arc::clone(&cur)),
                };
                let log_bytes = match serde_json::to_vec(&LogRecord::of(&ev)) {
                    Ok(b) => b,
                    Err(e) => return (false, Err(e.into())),
                };
                self.wb.delete(keys::obj_key(&path));
                self.wb.put(keys::log_key(rev), log_bytes);
                self.next_rev = rev;
                self.overlay.insert(path.clone(), None);
                self.committed.push(CommittedOp {
                    path,
                    entry: None,
                    rev,
                    ev,
                });
                (true, Ok(WriteReply::Deleted(Some((*cur).clone()))))
            }
        }
    }

    fn stage_put(
        &mut self,
        path: String,
        entry: StoredEntry,
        rev: Revision,
    ) -> (bool, Result<WriteReply, StorageError>) {
        let arc = Arc::new(entry.clone());
        let ev = WatchEvent::Put(Arc::clone(&arc));
        let obj_bytes = match serde_json::to_vec(&entry) {
            Ok(b) => b,
            Err(e) => return (false, Err(e.into())),
        };
        let log_bytes = match serde_json::to_vec(&LogRecord::of(&ev)) {
            Ok(b) => b,
            Err(e) => return (false, Err(e.into())),
        };
        self.wb.put(keys::obj_key(&path), obj_bytes);
        self.wb.put(keys::log_key(rev), log_bytes);
        self.next_rev = rev;
        self.overlay.insert(path.clone(), Some(Arc::clone(&arc)));
        self.committed.push(CommittedOp {
            path,
            entry: Some(arc),
            rev,
            ev,
        });
        (true, Ok(WriteReply::Entry(entry)))
    }
}

fn check_cas(
    path: &str,
    have: Revision,
    if_revision: Option<Revision>,
) -> Result<(), StorageError> {
    if let Some(want) = if_revision {
        if have != want {
            return Err(StorageError::Conflict {
                key: path.to_string(),
                expected: if_revision,
                have: Some(have),
            });
        }
    }
    Ok(())
}

async fn commit_batch(storage: &RdbStorage, st: &mut State, batch: Vec<PendingWrite>) {
    let mut builder = BatchBuilder {
        storage,
        overlay: HashMap::new(),
        wb: WriteBatch::default(),
        next_rev: st.revision,
        committed: Vec::with_capacity(batch.len()),
    };
    let mut replies: Vec<PlannedReply> = Vec::with_capacity(batch.len());

    for PendingWrite { op, reply } in batch {
        if reply.is_closed() {
            continue;
        }
        let (mutated, outcome) = builder.plan_one(op);
        replies.push(PlannedReply {
            reply,
            mutated,
            outcome,
        });
    }

    if builder.committed.is_empty() {
        for r in replies {
            let _ = r.reply.send(r.outcome);
        }
        return;
    }

    let final_rev = builder.next_rev;
    builder
        .wb
        .put(keys::meta_key(keys::META_REVISION), final_rev.to_be_bytes());
    if let Err(err) = storage.commit(builder.wb).await {
        let msg = err.to_string();
        for r in replies {
            let outcome = if r.mutated {
                Err(StorageError::Backend(msg.clone()))
            } else {
                r.outcome
            };
            let _ = r.reply.send(outcome);
        }
        return;
    }

    st.revision = final_rev;
    storage.cache.apply_batch(
        builder
            .committed
            .iter()
            .map(|c| (c.path.as_str(), c.entry.clone(), c.rev)),
        final_rev,
    );
    for c in builder.committed {
        st.history.push(c.rev, c.ev.clone());
        let _ = storage.tx.send(c.ev);
    }
    for r in replies {
        let _ = r.reply.send(r.outcome);
    }
}
