//! LIST->WATCH reflectors for the gateway plane (Sprint 18 / **S4**, Q28 —
//! recorded S7; extended by workstream A / decision **Q32**): storage watch
//! loops fold the cluster's Services + Endpoints — and, since Q32, the
//! `networking.k8s.io/v1` Ingress set ([`crate::ingress_watch`]) — into the
//! watch channels of [`crate::endpoints::EndpointsResolver`], shared by
//! [`crate::nodeport`] (listener reconciliation) and [`crate::gateway`]
//! (Ingress recompilation). Mirrors the controllers' informer LIST -> WATCH
//! -> re-LIST-on-close pattern (T3.1a).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use infra::Shutdown;
use storage::{KeyPrefix, StorageBackend};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::endpoints::{fold_event, replace_all, EndpointsResolver, ResolverState, Resource};
use crate::ingress_watch::{watch_ingresses, IngressMap};

/// Backoff before re-LISTing once a watch stream closes.
const RECONNECT_DELAY: Duration = Duration::from_millis(100);

/// `/registry/services` — the apiserver's canonical key scheme.
pub fn services_prefix() -> KeyPrefix {
    KeyPrefix::new("", "services", None)
}

/// `/registry/endpoints`.
pub fn endpoints_prefix() -> KeyPrefix {
    KeyPrefix::new("", "endpoints", None)
}

/// Spawn both reflector loops over `store`; returns the live resolver plus
/// the loop handles (they drain on `shutdown`).
pub fn supervise(
    store: Arc<dyn StorageBackend>,
    shutdown: Shutdown,
) -> (EndpointsResolver, Vec<JoinHandle<()>>) {
    let (tx, rx) = watch::channel(Arc::new(ResolverState::default()));
    let state = Arc::new(Mutex::new(ResolverState::default()));
    let services = tokio::spawn(watch_prefix(
        store.clone(),
        Resource::Services,
        services_prefix(),
        state.clone(),
        tx.clone(),
        shutdown.clone(),
    ));
    let endpoints = tokio::spawn(watch_prefix(
        store.clone(),
        Resource::Endpoints,
        endpoints_prefix(),
        state.clone(),
        tx.clone(),
        shutdown.clone(),
    ));
    // T8.2 (Q57): a fourth reflector folds TrafficSplit objects into the
    // same resolver state; the NodePort plane re-plans weighted peers.
    let splits = tokio::spawn(crate::traffic_watch::watch_splits(
        store.clone(),
        state,
        tx.clone(),
        shutdown.clone(),
    ));
    // Q32: a third reflector folds Ingress objects for the gateway.
    let (ing_tx, ing_rx) = watch::channel(Arc::new(IngressMap::default()));
    let ingresses = tokio::spawn(watch_ingresses(
        store,
        Arc::new(Mutex::new(IngressMap::default())),
        ing_tx,
        shutdown,
    ));
    (
        EndpointsResolver {
            rx,
            ingresses: ing_rx,
        },
        vec![services, endpoints, splits, ingresses],
    )
}

/// Fold `entries` (or one event) into the shared state and publish a new
/// snapshot. The mutex serializes the two loops; folds are idempotent.
fn publish(tx: &watch::Sender<Arc<ResolverState>>, state: &ResolverState) {
    let _ = tx.send_replace(Arc::new(state.clone()));
}

/// One resource's LIST -> WATCH loop; on `recv() == None` (stream closed:
/// compaction or backend restart) it backs off and re-LISTs from scratch —
/// the upstream resync path.
async fn watch_prefix(
    store: Arc<dyn StorageBackend>,
    resource: Resource,
    prefix: KeyPrefix,
    state: Arc<Mutex<ResolverState>>,
    tx: watch::Sender<Arc<ResolverState>>,
    shutdown: Shutdown,
) {
    loop {
        // Gap-free ordering: snapshot the revision FIRST, then LIST. The
        // LIST sees some revision >= it, and the watch replays from
        // `rev + 1` inclusive, so no write is lost (folds are idempotent,
        // so a replayed entry the LIST already saw is harmless).
        let rev = tokio::select! {
            _ = shutdown.cancelled() => return,
            res = store.current_revision() => match res {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(prefix = %prefix.as_path(), error = %e,
                        "service-plane revision read failed; retrying");
                    if backoff(&shutdown).await { return; }
                    continue;
                }
            },
        };
        let entries = tokio::select! {
            _ = shutdown.cancelled() => return,
            res = store.list_shared_unordered(&prefix) => match res {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(prefix = %prefix.as_path(), error = %e,
                        "service-plane LIST failed; retrying");
                    if backoff(&shutdown).await { return; }
                    continue;
                }
            },
        };
        {
            let mut st = state.lock().expect("service-plane state poisoned");
            if replace_all(&mut st, resource, &entries) {
                publish(&tx, &st);
            }
        }
        let watch = tokio::select! {
            _ = shutdown.cancelled() => return,
            res = store.watch(&prefix, Some(rev + 1)) => match res {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!(prefix = %prefix.as_path(), error = %e,
                        "service-plane WATCH failed; re-LISTing");
                    if backoff(&shutdown).await { return; }
                    continue;
                }
            },
        };
        tracing::info!(prefix = %prefix.as_path(), revision = rev,
            "service-plane reflector watching");
        let mut watch = watch;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                ev = watch.recv() => match ev {
                    Some(ev) => {
                        let mut st = state.lock().expect("service-plane state poisoned");
                        if fold_event(&mut st, resource, &ev) {
                            publish(&tx, &st);
                        }
                    }
                    None => break, // stream closed -> re-LIST
                },
            }
        }
        if backoff(&shutdown).await {
            return;
        }
    }
}

/// Sleep for [`RECONNECT_DELAY`] unless shutdown fires. `true` = shut down.
async fn backoff(shutdown: &Shutdown) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => true,
        _ = tokio::time::sleep(RECONNECT_DELAY) => false,
    }
}
