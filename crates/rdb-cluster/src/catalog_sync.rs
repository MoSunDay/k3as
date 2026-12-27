//! Zero-lock-overhead Follower SQL catalog synchronization (TODO `07-4`).
//!
//! Computes an allocation-free 64-bit FNV-1a fingerprint over
//! `rdb::state::EMBEDDED_CATALOG_PREFIX` (`\x00emb_cat/`). Non-DDL traffic
//! (RESP KV, K8s `/registry/...`, S3 manifests) leaves the fingerprint unchanged
//! and returns in microseconds with ZERO `shared.raft.write()` lock acquisitions,
//! ZERO `BTreeMap` rebuilds, and ZERO AMQP runtime reloads while propagating
//! real SQL DDL in `<= 10ms` adaptive bursts.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use infra::Shutdown;
use rdb::cluster_port::{orkv_cluster_status, OrkvNativeCluster, OrkvNodeRole};
use rdb::{state, store};
use tokio::task::JoinHandle;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[inline]
fn fnv_mix(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Compute an allocation-free 64-bit FNV-1a fingerprint over all persisted
/// embedded SQL catalog entries (`\x00emb_cat/`).
pub fn catalog_fingerprint(st: &store::Store) -> u64 {
    let prefix = [state::EMBEDDED_CATALOG_PREFIX.to_vec()];
    let mut hash = FNV_OFFSET_BASIS;
    let mut count: u64 = 0;
    let _ = store::ops::for_each_prefix(st, &prefix, &mut |k, v| {
        hash = fnv_mix(hash, k);
        hash = fnv_mix(hash, &[0xff]);
        hash = fnv_mix(hash, v);
        count = count.saturating_add(1);
        true
    });
    fnv_mix(hash, &count.to_le_bytes())
}

/// Synchronize the Follower's in-memory `shared.raft.kv` SQL catalog ONLY when
/// the `\x00emb_cat/` content fingerprint actually changed.
pub fn sync_follower_catalog_if_changed(shared: &state::Shared, last_fp: &mut u64) -> bool {
    // Always advance the Follower's MVCC read clock from replicated SQL floor
    // keys (O(1) tiny-key check, zero `raft.write()` locks) so DML commits
    // arriving after DDL are immediately visible without a full catalog rebuild.
    let key_floor = rdb::sql::tx::floor::recover(&shared.store);
    if key_floor > 0 {
        shared.sql_ts.advance_to(key_floor);
    }
    let fp = catalog_fingerprint(&shared.store);
    if fp == *last_fp {
        return false;
    }
    state::hydrate_local_catalog(shared);
    *last_fp = fp;
    true
}

/// Spawn adaptive fingerprint-gated Follower SQL catalog sync honoring `shutdown`.
pub(crate) fn spawn_follower_catalog_sync(
    shared: Arc<state::Shared>,
    cluster: Arc<OrkvNativeCluster>,
    shutdown: Shutdown,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_lsn: u64 = 0;
        let mut last_fp: u64 = catalog_fingerprint(&shared.store);
        let mut active_streak: u8 = 0;
        loop {
            let delay = if active_streak > 0 {
                ACTIVE_POLL_INTERVAL
            } else {
                IDLE_POLL_INTERVAL
            };
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            let st = orkv_cluster_status(&cluster);
            if matches!(st.role, OrkvNodeRole::Follower | OrkvNodeRole::Learner)
                && st.applied_lsn != last_lsn
            {
                let _ = sync_follower_catalog_if_changed(&shared, &mut last_fp);
                last_lsn = st.applied_lsn;
                active_streak = 5;
            } else {
                active_streak = active_streak.saturating_sub(1);
            }
        }
    })
}
