//! Watch historical replay + compaction for [`super::RdbStorage`]
//! (T2.3/Q33, semantics from T2.2/Q29).
//!
//! The `log/` prefix IS the event log, so replay is a range scan
//! (`log/<start BE>` forward, revision-ordered by key layout) and compaction
//! is a bounded delete of `log/<rev>` plus the persisted watermark -- both
//! written in ONE atomic `WriteBatch`. Both helpers run while the caller
//! holds the backend state mutex (see [`super`]), which is what makes the
//! replay -> live seam lossless: post-COMMIT broadcasts happen under that
//! same mutex, so no event can fall between the subscription and the scan.
//! The synchronous iterators themselves run on the blocking pool
//! ([`super::scan`]): only the reactor hop changed, not the locking.

use std::sync::Arc;

use rdb::store::ops;
use rdb::store::Store;
use tokio::sync::broadcast;

use super::keys::{self, META_COMPACT};
use super::scan;
use crate::backend::Watch;
use crate::entry::{Revision, WatchEvent};
use crate::error::StorageError;

/// Build a replay-then-live watch starting at revision `n` (inclusive),
/// mirroring the shared backend semantics 1:1. The caller holds the
/// state mutex -- across this `.await` too: subscribe-before-scan plus
/// commit-then-broadcast under the same mutex keep the seam duplicate-free
/// and gap-free (ordering == revision order), whether the scan runs on the
/// calling thread or on the blocking pool (T2.3 hardening).
///
/// The watermark gate runs FIRST, before the subscription: once
/// [`super::compaction_plan`] has dropped `log/` records at or below the
/// watermark there is nothing left to replay from, so a start at or below it
/// must fail loudly with [`StorageError::Compacted`] (etcd `ErrCompacted`,
/// upstream watch `410 Gone`) and the client re-LISTs at the current
/// resourceVersion. Answering with a partial replay would silently lose the
/// events between the watermark and `n` -- the failure mode production
/// compaction (B3) has to rule out.
pub(super) async fn replay(
    db: Arc<Store>,
    tx: &broadcast::Sender<WatchEvent>,
    history: &super::history::ReplayCache,
    path: &str,
    n: Revision,
    watermark: Revision,
) -> Result<Watch, StorageError> {
    if n <= watermark {
        // etcd ErrCompacted; upstream watch 410 Gone.
        return Err(StorageError::Compacted {
            requested: n,
            watermark,
        });
    }
    // Subscribe BEFORE replaying: events committed from here on reach this
    // receiver through the broadcast only (writers are blocked on the state
    // mutex until replay finishes), so nothing is replayed twice.
    let rx = tx.subscribe();
    let replayed = match history.replay(n, path) {
        Some(cached) => cached,
        None => {
            let from = keys::log_key(n); // inclusive lower bound
            scan::replay_events(db, from, path.to_string()).await?
        }
    };
    Ok(Watch::with_replay(rx, path.to_string(), replayed, n))
}

/// Advance the compaction watermark to `target`: delete every retained
/// `log/<rev>` record at or below it AND persist the new watermark in one
/// atomic `WriteBatch` (SQLite compacts watermark + rows in one `BEGIN
/// IMMEDIATE` tx; same durability semantics, different engine). Live objects
/// live under `obj/`, so reads are unaffected (trait contract).
///
/// The caller folds `target` to the current revision (monotonic, never
/// lowered) and bumps the in-memory watermark only after this commit wins.
pub(super) async fn compact(db: Arc<Store>, target: Revision) -> Result<(), StorageError> {
    // Inclusive upper bound of the range to drop.
    let upper = keys::log_key(target);
    // Range scan on the blocking pool (the caller still holds the state
    // mutex across this await); the fsync-ed commit stays off-worker too.
    let mut batch = scan::compaction_batch(Arc::clone(&db), upper).await?;
    batch.put(keys::meta_key(META_COMPACT), target.to_be_bytes());
    // Same commit discipline as the CRUD path: one synchronous batch, fsync
    // parked on the blocking pool, broadcast-free (compaction emits no event).
    ops::batch_write_async(db, batch)
        .await
        .map_err(|e| StorageError::Backend(format!("compaction commit: {e}")))
}
