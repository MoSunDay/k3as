//! Steady-state revision fence for the periodic 2s GC backstop (09-3, Bug B40).
//!
//! Tracks the exact state tuple that could affect a GC sweep:
//! `(cluster_revision, owner_cache_stamps[8], orphan_intents_epoch)`.
//! Only records a clean stamp after a COMPLETE, error-free, mutation-free sweep
//! with ZERO pending orphan intents and matching pre/post stamps. Any storage
//! write, owner-cache mutation/authority flip, or orphan intent invalidates the
//! fence immediately with zero possibility of missed garbage collection.

use std::sync::{Arc, Mutex};

use crate::client::Client;
use crate::controllers::gc::{self, MANAGED_OWNER_KINDS};
use crate::controllers::Caches;
use crate::error::ControllerError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OwnerStamp {
    version: u64,
    synced: bool,
    mounted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SweepStamp {
    cluster_rev: u64,
    owners: [OwnerStamp; MANAGED_OWNER_KINDS.len()],
    intents_epoch: u64,
}

/// Process-local clean-sweep watermark stored on [`Caches`].
#[derive(Default)]
pub(crate) struct GcSweepFence {
    last_clean: Mutex<Option<SweepStamp>>,
}

impl GcSweepFence {
    pub(crate) fn invalidate(&self) {
        *self.last_clean.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn matches(&self, stamp: SweepStamp) -> bool {
        *self.last_clean.lock().unwrap_or_else(|e| e.into_inner()) == Some(stamp)
    }

    fn record(&self, stamp: SweepStamp) {
        *self.last_clean.lock().unwrap_or_else(|e| e.into_inner()) = Some(stamp);
    }
}

async fn capture_stamp(client: &Arc<dyn Client>, caches: &Caches) -> Option<SweepStamp> {
    let (intents_empty, intents_epoch) = caches.orphan_intents.fence_state();
    if !intents_empty {
        return None;
    }
    let cluster_rev = client.current_revision().await.ok()??;
    let mut owners = [OwnerStamp {
        version: 0,
        synced: false,
        mounted: false,
    }; MANAGED_OWNER_KINDS.len()];
    for (slot, kind) in owners.iter_mut().zip(MANAGED_OWNER_KINDS.iter()) {
        if let Some(store) = caches.owner_store(kind) {
            *slot = OwnerStamp {
                version: store.version(),
                synced: store.has_synced(),
                mounted: store.is_mounted(),
            };
        }
    }
    Some(SweepStamp {
        cluster_rev,
        owners,
        intents_epoch,
    })
}

/// Periodic 2s backstop entry point: skips in O(1) when neither storage, nor
/// any managed owner cache, nor orphan intents changed since the last complete,
/// error-free, mutation-free sweep. Returns `Ok(true)` if a sweep ran, or
/// `Ok(false)` when safely skipped.
pub async fn sweep_if_changed(
    client: &Arc<dyn Client>,
    caches: &Arc<Caches>,
) -> Result<bool, ControllerError> {
    let before = capture_stamp(client, caches).await;
    if let Some(stamp) = before {
        if caches.gc_fence.matches(stamp) {
            return Ok(false);
        }
    }

    let mutated_or_conflicted = gc::sweep_reporting(client, caches).await?;
    if !mutated_or_conflicted {
        if let (Some(b), Some(a)) = (before, capture_stamp(client, caches).await) {
            if b == a {
                caches.gc_fence.record(a);
            }
        }
    } else {
        caches.gc_fence.invalidate();
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use storage::{EmbeddedStorage, Key, KeyPrefix, StorageBackend};

    use super::*;
    use crate::client::StorageClient;
    use crate::informer::Informer;
    use crate::Stop;

    #[tokio::test]
    async fn fence_skips_idle_cluster_and_runs_immediately_on_storage_or_cache_change() {
        let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
        let client: Arc<dyn Client> = Arc::new(StorageClient::new(store.clone()));
        let caches = Arc::new(Caches::new());

        let dep_key = Key::new("apps", "deployments", "default", "web");
        store
            .create(
                &dep_key,
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": {"name": "web", "namespace": "default", "uid": "u-dep-1"}
                }),
            )
            .await
            .unwrap();
        let rs_key = Key::new("apps", "replicasets", "default", "web-rs");
        store
            .create(
                &rs_key,
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "ReplicaSet",
                    "metadata": {
                        "name": "web-rs",
                        "namespace": "default",
                        "uid": "u-rs-1",
                        "ownerReferences": [{
                            "apiVersion": "apps/v1",
                            "kind": "Deployment",
                            "name": "web",
                            "uid": "u-dep-1",
                            "controller": true
                        }]
                    }
                }),
            )
            .await
            .unwrap();

        let stop = Stop::new();
        let dep_c = client.clone();
        let dep_store = caches.deployments.clone();
        let dep_stop = stop.clone();
        let h = tokio::spawn(async move {
            Informer::new(KeyPrefix::new("apps", "deployments", None))
                .run(dep_c, dep_store, Arc::new(|_| {}), dep_stop)
                .await;
        });
        while !caches.deployments.has_synced() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // First tick runs full sweep and records clean stamp.
        assert!(sweep_if_changed(&client, &caches).await.unwrap());
        // Second tick on unchanged idle cluster skips in O(1).
        assert!(!sweep_if_changed(&client, &caches).await.unwrap());
        assert!(store.get(&rs_key).await.unwrap().is_some());

        // Delete owner Deployment: informer updates cache & storage rev advances -> fence misses & reaps RS!
        store.delete(&dep_key, None).await.unwrap();
        while caches.deployments.get("default", "web").is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(sweep_if_changed(&client, &caches).await.unwrap());
        assert!(
            store.get(&rs_key).await.unwrap().is_none(),
            "dangling RS must be reaped immediately once owner disappears"
        );

        // Next tick after deletion runs once (mutation invalidated fence), then subsequent idle tick skips.
        assert!(sweep_if_changed(&client, &caches).await.unwrap());
        assert!(!sweep_if_changed(&client, &caches).await.unwrap());

        stop.trigger();
        let _ = h.await;
    }
}
