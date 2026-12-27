//! RocksDB-backed [`StorageBackend`] over the rdb `store` engine
//! (T2.3/Q33).
//!
//! The third interchangeable implementation of the etcd-faithful contract
//! (monotonic cluster revision, create/mod revision per key, CAS, watch
//! replay + compaction), selected by `--datastore-endpoint rdb://<path>`
//! (Q33). It replicates the kine-style write path 1:1 -- only
//! the durability substrate differs:
//!
//! 1. writes are serialized by one state mutex (SQLite: the connection
//!    mutex + `BEGIN IMMEDIATE`);
//! 2. the CAS check runs before the revision is bumped (embedded ordering);
//! 3. the new revision, the `obj/` record and the `log/` history record
//!    commit as ONE atomic RocksDB `WriteBatch` with `sync = true`
//!    (SQLite: one `BEGIN IMMEDIATE` .. `COMMIT` tx, `synchronous = FULL`);
//! 4. the watch event is broadcast only AFTER that commit, while the write
//!    lock is still held -- broadcast order == commit order == revision
//!    order (the seam [`crate::Watch`] replays against).
//!
//! Durability is per-write fsync (rdb `store` writes every batch with
//! `sync = true`), and the revision + compaction watermark are restored from
//! `meta/` on reopen. Compaction is two halves: the mechanism
//! ([`watch::compact`] + [`StorageBackend::compact`], T2.2/T2.3) and the
//! production POLICY ([`compaction_plan`] /
//! [`RdbStorage::compact_retaining`], B3) -- the latter is driven from the
//! server on a timer, never from a thread in here.
//!
//! Single-node, local-directory mode only: the rdb raft / SQL layers are
//! compiled out behind its `store` feature (Q33 mirrors the Q29 stance for
//! SQLite -- the engine is reused, not the server).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use rdb::store::{open as engine_open, ops, Store};
use rdb::store::WriteBatch;
use tokio::sync::{broadcast, Mutex};

use crate::backend::{StorageBackend, Watch};
use crate::entry::{Revision, StoredEntry, WatchEvent};
use crate::error::StorageError;
use crate::key::{validate, Key, KeyPrefix};

mod cache;
mod compaction;
mod history;
mod keys;
mod scan;
#[cfg(test)]
mod tests;
mod watch;
mod write_group;

pub use compaction::{compact_retaining, compaction_plan, DEFAULT_RETAIN};

use cache::ObjCache;
use history::{ReplayCache, HISTORY_CAP};
use write_group::{WriteGroup, WriteOp, WriteReply};

/// Broadcast channel capacity per backend -- parity with the embedded and
/// SQLite stores' `WATCH_CAP` (same Lagged -> close semantics).
const WATCH_CAP: usize = 1024;

/// In-memory mirror of the persisted `meta/` records. Restored on [`open`]
/// and kept in lock-step with the engine: bumped only AFTER a batch commits,
/// so a failed write leaves it untouched.
struct State {
    /// Monotonic cluster-wide revision; bumped once per successful write.
    revision: Revision,
    /// Compaction watermark: the highest revision no longer retained.
    watermark: Revision,
    /// Bounded in-memory event tail for zero-I/O hot watch replay.
    history: ReplayCache,
}

/// File-backed storage on a RocksDB directory (rdb `store` engine).
/// Local-directory mode only (Q33): no replication/sync/remote features are
/// compiled in.
pub struct RdbStorage {
    /// Shared with `ops::batch_write_async`, which parks the fsync on the
    /// blocking pool. Dropping the handle releases the RocksDB directory
    /// lock (a second `open` on the same path fails cleanly).
    db: Arc<Store>,
    /// Write serialization + the replay/live seam. Held across the batch
    /// commit AND the post-commit broadcast (SQLite: the connection mutex).
    state: Mutex<State>,
    /// Read-through, write-through in-memory object mirror populated on `open`
    /// and updated strictly after durable batch commit succeeds.
    cache: ObjCache,
    /// Zero-background-task leader-follower group-commit queue.
    write_group: WriteGroup,
    /// Fan-out for watchers. A dropped backend closes all watches.
    tx: broadcast::Sender<WatchEvent>,
}

impl RdbStorage {
    /// Open (or create) the datastore directory at `path` and restore the
    /// persisted revision + compaction watermark.
    ///
    /// Async to keep the backend-agnostic open surface (the
    /// DSN dispatch is substrate-agnostic); the engine call itself is
    /// synchronous and cheap. Opening a directory another handle still locks
    /// fails with [`StorageError::Backend`] -- never a panic.
    pub async fn open(path: &Path) -> Result<Self, StorageError> {
        // The DSN path IS the engine directory (no leaf component to spare),
        // so create the whole chain (sqlite creates the parent likewise).
        std::fs::create_dir_all(path).map_err(|e| {
            StorageError::Backend(format!("create datastore dir {}: {e}", path.display()))
        })?;
        let dir = path.to_str().ok_or_else(|| {
            StorageError::Backend(format!(
                "datastore path is not valid UTF-8: {}",
                path.display()
            ))
        })?;
        let db = Arc::new(engine_open(dir).map_err(|e| {
            StorageError::Backend(format!("open rdb datastore at {}: {e}", path.display()))
        })?);
        Self::from_shared_store(db).await
    }

    /// Mount [`RdbStorage`] atop an already-opened [`rdb::store::Store`]
    /// (for example one attached to an `OrkvNativeCluster` replication
    /// dispatcher). Restores the persisted `meta/` revision/watermark and
    /// `obj/` cache snapshot identically to [`Self::open`].
    pub async fn from_shared_store(db: Arc<Store>) -> Result<Self, StorageError> {
        let revision = keys::meta_revision(&db)?;
        let watermark = keys::meta_compact_revision(&db)?;
        let tail_floor = revision
            .saturating_sub((HISTORY_CAP as u64).saturating_sub(1))
            .max(watermark + 1);
        let tail_events = if revision >= tail_floor {
            scan::replay_events(Arc::clone(&db), keys::log_key(tail_floor), "/".to_string()).await?
        } else {
            Vec::new()
        };
        let state = State {
            revision,
            watermark,
            history: ReplayCache::from_tail(tail_floor, tail_events, HISTORY_CAP),
        };
        let loaded = scan::list_entries(Arc::clone(&db), keys::OBJ_PREFIX.to_vec()).await?;
        let cache = ObjCache::from_loaded(state.revision, loaded);
        let (tx, _rx) = broadcast::channel(WATCH_CAP);
        Ok(Self {
            db,
            state: Mutex::new(state),
            cache,
            write_group: WriteGroup::new(),
            tx,
        })
    }

    /// Borrow the underlying ORkv-backed [`rdb::store::Store`].
    pub fn raw_store(&self) -> Arc<Store> {
        Arc::clone(&self.db)
    }

    /// Commit one atomic record group, fsync parked off the reactor.
    async fn commit(&self, batch: WriteBatch) -> Result<(), StorageError> {
        ops::batch_write_async(Arc::clone(&self.db), batch)
            .await
            .map_err(StorageError::Backend)
    }

    /// The current cluster revision -- the read side of the production
    /// compaction policy (B3, T2.3/Q33). The periodic caller lives in the
    /// server (this crate owns no runtime and spawns no threads), so it
    /// pairs this with [`Self::compact_retaining`] on its own schedule.
    pub async fn revision(&self) -> Result<Revision, StorageError> {
        Ok(self.cache.revision())
    }

    /// Production compaction entry point (B3, T2.3/Q33): keep at least the
    /// latest `retain` revisions of `log/` history and drop everything older.
    ///
    /// This is the retain-based front door over
    /// [`StorageBackend::compact`], which takes an absolute watermark: the
    /// plan is [`compaction_plan`] (pure, unit-tested), so a caller never
    /// has to do revision arithmetic. At least `retain` revisions always
    /// stay replayable, CAS is untouched (`obj/` records are never
    /// compacted) and a watch that starts at or below the resulting
    /// watermark answers [`StorageError::Compacted`] (upstream `410 Gone`)
    /// so the client re-LISTs instead of silently missing events.
    ///
    /// Returns the effective watermark. A short history (or a large `retain`)
    /// compacts nothing and reports the standing watermark, so calling this
    /// on a timer is always safe.
    pub async fn compact_retaining(&self, retain: u64) -> Result<Revision, StorageError> {
        compaction::compact_retaining(self, retain).await
    }
}

#[async_trait]
impl StorageBackend for RdbStorage {
    async fn create(
        &self,
        key: &Key,
        value: serde_json::Value,
    ) -> Result<StoredEntry, StorageError> {
        validate(key)?;
        match self
            .write_group
            .submit(
                self,
                WriteOp::Create {
                    path: key.as_path(),
                    value,
                },
            )
            .await?
        {
            WriteReply::Entry(entry) => Ok(entry),
            WriteReply::Deleted(_) => Err(StorageError::Backend(
                "internal: create returned delete reply".to_string(),
            )),
        }
    }

    async fn get(&self, key: &Key) -> Result<Option<StoredEntry>, StorageError> {
        Ok(self.cache.get_shared(&key.as_path()).map(|e| (*e).clone()))
    }

    async fn get_shared(&self, key: &Key) -> Result<Option<Arc<StoredEntry>>, StorageError> {
        Ok(self.cache.get_shared(&key.as_path()))
    }

    async fn list(&self, prefix: &KeyPrefix) -> Result<Vec<StoredEntry>, StorageError> {
        Ok(self.list_with_revision(prefix).await?.0)
    }

    async fn list_with_revision(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<(Vec<StoredEntry>, Revision), StorageError> {
        let (shared, rev) = self.list_shared_with_revision(prefix).await?;
        Ok((shared.into_iter().map(|e| (*e).clone()).collect(), rev))
    }

    async fn list_shared_with_revision(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<(Vec<Arc<StoredEntry>>, Revision), StorageError> {
        let p = format!("{}/", prefix.as_path());
        Ok(self.cache.list_shared_with_revision(&p))
    }

    async fn list_shared_unordered(
        &self,
        prefix: &KeyPrefix,
    ) -> Result<Vec<Arc<StoredEntry>>, StorageError> {
        let p = format!("{}/", prefix.as_path());
        Ok(self.cache.list_shared_unordered(&p))
    }

    async fn update(
        &self,
        key: &Key,
        value: serde_json::Value,
        if_revision: Option<Revision>,
    ) -> Result<StoredEntry, StorageError> {
        validate(key)?;
        match self
            .write_group
            .submit(
                self,
                WriteOp::Update {
                    path: key.as_path(),
                    value,
                    if_revision,
                },
            )
            .await?
        {
            WriteReply::Entry(entry) => Ok(entry),
            WriteReply::Deleted(_) => Err(StorageError::Backend(
                "internal: update returned delete reply".to_string(),
            )),
        }
    }

    async fn delete(
        &self,
        key: &Key,
        if_revision: Option<Revision>,
    ) -> Result<Option<StoredEntry>, StorageError> {
        validate(key)?;
        match self
            .write_group
            .submit(
                self,
                WriteOp::Delete {
                    path: key.as_path(),
                    if_revision,
                },
            )
            .await?
        {
            WriteReply::Deleted(prev) => Ok(prev),
            WriteReply::Entry(_) => Err(StorageError::Backend(
                "internal: delete returned entry reply".to_string(),
            )),
        }
    }

    async fn current_revision(&self) -> Result<Revision, StorageError> {
        Ok(self.cache.revision())
    }

    async fn group_revision(&self, group: &str) -> Result<Revision, StorageError> {
        Ok(self.cache.group_revision(group))
    }

    async fn watch(
        &self,
        prefix: &KeyPrefix,
        start_revision: Option<Revision>,
    ) -> Result<Watch, StorageError> {
        let path = format!("{}/", prefix.as_path());
        match start_revision {
            None | Some(0) => Ok(Watch::live(self.tx.subscribe(), path)),
            Some(n) => {
                // Snapshot history AND subscribe under one lock: events
                // committed after this point flow via the broadcast only, so
                // the replay -> live seam is lossless and duplicate-free.
                let st = self.state.lock().await;
                watch::replay(
                    Arc::clone(&self.db),
                    &self.tx,
                    &st.history,
                    &path,
                    n,
                    st.watermark,
                )
                .await
            }
        }
    }

    async fn compact(&self, revision: Revision) -> Result<Revision, StorageError> {
        let mut st = self.state.lock().await;
        // Fold future requests to the current revision (documented on the
        // trait): a periodic policy would reach this watermark anyway.
        let target = revision.min(st.revision);
        if target > st.watermark {
            watch::compact(Arc::clone(&self.db), target).await?;
            st.watermark = target;
            st.history.compact(target);
            return Ok(target);
        }
        Ok(st.watermark)
    }
}
