//! Server-side RDB cluster topology keeper:
//! - Maintains authoritative `ConfigMap/kube-system/k3as-rdb-topology` in the
//!   control-plane [`StorageBackend`];
//! - Watches Kubernetes `Node` objects for `init-pro.io/rdb-*` annotations,
//!   allocates monotonic persistent `node_id`s (`2, 3, ...`) for joining agents;
//! - Calls [`rdb_cluster::reconcile_cluster_peers`] whenever the ready peer set
//!   changes so the Server dynamically promotes (`Standalone -> Leader`) and
//!   streams Single-WAL replication + Extent placement to every cluster node.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use infra::Shutdown;
use rdb_cluster::{
    build_initial_topology, parse_topology_json, reconcile_cluster_peers, render_topology_json,
    stop_rdb_node, RdbNodeHandle, RdbNodeRecord, RdbTopology, ANN_RDB_AMQP_ADDR, ANN_RDB_ES_ADDR,
    ANN_RDB_EXTENT_ADDR, ANN_RDB_HRANA_ADDR, ANN_RDB_HTTP_ADDR, ANN_RDB_JOIN_STATE,
    ANN_RDB_KAFKA_ADDR, ANN_RDB_MYSQL_ADDR, ANN_RDB_NODE_ID, ANN_RDB_PG_ADDR, ANN_RDB_REPL_ADDR,
    ANN_RDB_RESP_ADDR, ANN_RDB_ROLE, ANN_RDB_S3_ADDR, JOIN_STATE_READY, TOPOLOGY_CONFIGMAP,
    TOPOLOGY_DATA_KEY, TOPOLOGY_NAMESPACE,
};
use serde_json::{json, Value};
use storage::{Key, KeyPrefix, StorageBackend, StorageError};
use tokio::task::JoinHandle;

const KEEPER_FALLBACK_RESYNC: Duration = Duration::from_secs(15);

fn topology_key() -> Key {
    Key::new("", "configmaps", TOPOLOGY_NAMESPACE, TOPOLOGY_CONFIGMAP)
}

fn kube_system_ns_key() -> Key {
    Key::new("", "namespaces", "", TOPOLOGY_NAMESPACE)
}

fn nodes_prefix() -> KeyPrefix {
    KeyPrefix::new("", "nodes", None)
}

fn ann_str(anns: &serde_json::Map<String, Value>, key: &str) -> String {
    anns.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Pure reconciliation of observed Kubernetes `Node` items into `topo`.
/// Returns `true` when topology membership, state, or endpoints changed.
/// Pure reconciliation of observed Kubernetes `Node` items into `topo`.
/// Returns `true` when topology membership, state, or endpoints changed.
#[cfg(test)]
pub fn merge_nodes_into_topology(
    topo: &mut RdbTopology,
    server_node_id: u64,
    node_items: &[Value],
) -> bool {
    let mut sorted_items: Vec<(&str, &serde_json::Map<String, Value>)> = node_items
        .iter()
        .filter_map(extract_rdb_node_annotations)
        .collect();
    sorted_items.sort_by_key(|(name, _)| *name);
    apply_sorted_node_annotations(topo, server_node_id, &sorted_items)
}

/// Zero-clone reconciliation directly over `Arc<StoredEntry>` slices.
pub fn merge_node_entries_into_topology(
    topo: &mut RdbTopology,
    server_node_id: u64,
    entries: &[Arc<storage::StoredEntry>],
) -> bool {
    let mut sorted_items: Vec<(&str, &serde_json::Map<String, Value>)> = entries
        .iter()
        .filter_map(|e| extract_rdb_node_annotations(&e.value))
        .collect();
    sorted_items.sort_by_key(|(name, _)| *name);
    apply_sorted_node_annotations(topo, server_node_id, &sorted_items)
}

fn extract_rdb_node_annotations(item: &Value) -> Option<(&str, &serde_json::Map<String, Value>)> {
    let meta = item.get("metadata")?;
    let name = meta.get("name")?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let anns = meta.get("annotations")?.as_object()?;
    let join_state = ann_str(anns, ANN_RDB_JOIN_STATE);
    let repl_addr = ann_str(anns, ANN_RDB_REPL_ADDR);
    if join_state.is_empty() && repl_addr.is_empty() {
        return None;
    }
    Some((name, anns))
}

fn apply_sorted_node_annotations(
    topo: &mut RdbTopology,
    server_node_id: u64,
    sorted_items: &[(&str, &serde_json::Map<String, Value>)],
) -> bool {
    let mut changed = false;
    for &(name, anns) in sorted_items {
        let join_state = ann_str(anns, ANN_RDB_JOIN_STATE);
        let repl_addr = ann_str(anns, ANN_RDB_REPL_ADDR);
        let desired_state =
            if (join_state == JOIN_STATE_READY || join_state.is_empty()) && !repl_addr.is_empty() {
                JOIN_STATE_READY.to_string()
            } else {
                "allocated".to_string()
            };
        let requested_id = ann_str(anns, ANN_RDB_NODE_ID).parse::<u64>().ok();
        let role = {
            let r = ann_str(anns, ANN_RDB_ROLE);
            if r.is_empty() {
                "follower".to_string()
            } else {
                r
            }
        };

        if let Some(pos) = topo.nodes.iter().position(|n| n.node_name == name) {
            if topo.nodes[pos].node_id == server_node_id {
                continue;
            }
            let rec = &mut topo.nodes[pos];
            let new_rec = RdbNodeRecord {
                node_id: rec.node_id,
                node_name: name.to_string(),
                role,
                state: desired_state,
                repl_addr,
                resp_addr: ann_str(anns, ANN_RDB_RESP_ADDR),
                http_addr: ann_str(anns, ANN_RDB_HTTP_ADDR),
                extent_addr: ann_str(anns, ANN_RDB_EXTENT_ADDR),
                mysql_addr: ann_str(anns, ANN_RDB_MYSQL_ADDR),
                pg_addr: ann_str(anns, ANN_RDB_PG_ADDR),
                hrana_addr: ann_str(anns, ANN_RDB_HRANA_ADDR),
                s3_addr: ann_str(anns, ANN_RDB_S3_ADDR),
                kafka_addr: ann_str(anns, ANN_RDB_KAFKA_ADDR),
                amqp_addr: ann_str(anns, ANN_RDB_AMQP_ADDR),
                es_addr: ann_str(anns, ANN_RDB_ES_ADDR),
                updated_unix: rec.updated_unix,
            };
            if *rec != new_rec {
                *rec = new_rec;
                rec.updated_unix = now_unix();
                changed = true;
            }
            continue;
        }

        let id = match requested_id {
            Some(req) if req >= 2 && !topo.nodes.iter().any(|n| n.node_id == req) => {
                topo.next_node_id = topo.next_node_id.max(req.saturating_add(1));
                req
            }
            _ => {
                let mut alloc = topo.next_node_id.max(server_node_id.saturating_add(1));
                while topo.nodes.iter().any(|n| n.node_id == alloc) {
                    alloc = alloc.saturating_add(1);
                }
                topo.next_node_id = alloc.saturating_add(1);
                alloc
            }
        };

        topo.nodes.push(RdbNodeRecord {
            node_id: id,
            node_name: name.to_string(),
            role,
            state: desired_state,
            repl_addr,
            resp_addr: ann_str(anns, ANN_RDB_RESP_ADDR),
            http_addr: ann_str(anns, ANN_RDB_HTTP_ADDR),
            extent_addr: ann_str(anns, ANN_RDB_EXTENT_ADDR),
            mysql_addr: ann_str(anns, ANN_RDB_MYSQL_ADDR),
            pg_addr: ann_str(anns, ANN_RDB_PG_ADDR),
            hrana_addr: ann_str(anns, ANN_RDB_HRANA_ADDR),
            s3_addr: ann_str(anns, ANN_RDB_S3_ADDR),
            kafka_addr: ann_str(anns, ANN_RDB_KAFKA_ADDR),
            amqp_addr: ann_str(anns, ANN_RDB_AMQP_ADDR),
            es_addr: ann_str(anns, ANN_RDB_ES_ADDR),
            updated_unix: now_unix(),
        });
        topo.nodes.sort_by_key(|n| n.node_id);
        changed = true;
    }

    let live_names: std::collections::HashSet<&str> =
        sorted_items.iter().map(|(name, _)| *name).collect();
    for rec in &mut topo.nodes {
        if rec.node_id == server_node_id {
            continue;
        }
        if !live_names.contains(rec.node_name.as_str()) && rec.state != "departed" {
            rec.state = "departed".to_string();
            rec.updated_unix = now_unix();
            changed = true;
        }
    }

    if changed {
        topo.version = topo.version.saturating_add(1);
    }
    changed
}

async fn ensure_kube_system_namespace(store: &Arc<dyn StorageBackend>) {
    let key = kube_system_ns_key();
    let ns_obj = json!({
        "apiVersion": "v1",
        "kind": "Namespace",
        "metadata": { "name": TOPOLOGY_NAMESPACE }
    });
    match store.create(&key, ns_obj).await {
        Ok(_) | Err(StorageError::AlreadyExists { .. }) => {}
        Err(e) => {
            tracing::debug!(target: "init-pro", error = %e, "rdb_keeper: ensure kube-system ns")
        }
    }
}

async fn load_or_seed_topology(
    store: &Arc<dyn StorageBackend>,
    handle: &RdbNodeHandle,
) -> RdbTopology {
    let seed = build_initial_topology(handle.node_id, &handle.node_name, &handle.endpoints);
    let key = topology_key();
    let existing = match store.get(&key).await {
        Ok(Some(entry)) => entry
            .value
            .get("data")
            .and_then(|d| d.get(TOPOLOGY_DATA_KEY))
            .and_then(|v| v.as_str())
            .and_then(|raw| parse_topology_json(raw).ok()),
        _ => None,
    };
    let Some(mut topo) = existing else {
        return seed;
    };
    // Refresh the seed server's own record with current bound endpoints while keeping
    // all previously assigned peer node_ids intact across restarts.
    let server_rec = seed.nodes[0].clone();
    if let Some(pos) = topo.nodes.iter().position(|n| n.node_id == handle.node_id) {
        topo.nodes[pos] = server_rec;
    } else {
        topo.nodes.insert(0, server_rec);
    }
    topo.leader_id = handle.node_id;
    topo.next_node_id = topo
        .next_node_id
        .max(topo.nodes.iter().map(|n| n.node_id).max().unwrap_or(1) + 1);
    topo.version = topo.version.saturating_add(1);
    topo
}

async fn write_topology_configmap(
    store: &Arc<dyn StorageBackend>,
    topo: &RdbTopology,
) -> Result<(), String> {
    let rendered = render_topology_json(topo)?;
    let cm = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {
            "name": TOPOLOGY_CONFIGMAP,
            "namespace": TOPOLOGY_NAMESPACE,
            "labels": {
                "app.kubernetes.io/managed-by": "init-pro",
                "init-pro.io/component": "rdb-cluster"
            }
        },
        "data": {
            TOPOLOGY_DATA_KEY: rendered
        }
    });
    let key = topology_key();
    match store.get(&key).await {
        Ok(Some(_)) => store
            .update(&key, cm, None)
            .await
            .map(|_| ())
            .map_err(|e| format!("update {TOPOLOGY_CONFIGMAP}: {e}")),
        Ok(None) => store
            .create(&key, cm)
            .await
            .map(|_| ())
            .map_err(|e| format!("create {TOPOLOGY_CONFIGMAP}: {e}")),
        Err(e) => Err(format!("get {TOPOLOGY_CONFIGMAP}: {e}")),
    }
}

/// Spawn the server RDB topology keeper. Stops the RDB node cleanly when
/// `rdb_stop` is triggered (after apiserver/controllers drain).
pub fn spawn_server_rdb_keeper(
    handle: Arc<RdbNodeHandle>,
    store: Arc<dyn StorageBackend>,
    rdb_stop: Shutdown,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        ensure_kube_system_namespace(&store).await;
        let mut topo = load_or_seed_topology(&store, &handle).await;
        if let Err(e) = write_topology_configmap(&store, &topo).await {
            tracing::warn!(target: "init-pro", error = %e, "rdb_keeper: initial ConfigMap publish failed");
        }
        if let Err(e) = reconcile_cluster_peers(&handle, &topo) {
            tracing::warn!(target: "init-pro", error = %e, "rdb_keeper: initial reconcile failed");
        }

        let prefix = nodes_prefix();
        // Initial zero-clone list + revision establishes a gap-free watch seam.
        let mut watch = match store.list_shared_with_revision(&prefix).await {
            Ok((entries, rev)) => {
                if merge_node_entries_into_topology(&mut topo, handle.node_id, &entries) {
                    let _ = write_topology_configmap(&store, &topo).await;
                    let _ = reconcile_cluster_peers(&handle, &topo);
                }
                store.watch(&prefix, Some(rev + 1)).await.ok()
            }
            Err(_) => store.watch(&prefix, None).await.ok(),
        };

        loop {
            let mut resub = false;
            tokio::select! {
                _ = rdb_stop.cancelled() => break,
                ev = async {
                    match watch.as_mut() {
                        Some(w) => w.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if ev.is_none() {
                        resub = true;
                    }
                }
                _ = tokio::time::sleep(KEEPER_FALLBACK_RESYNC) => {}
            }
            let entries = match store.list_shared_with_revision(&prefix).await {
                Ok((v, rev)) => {
                    if resub || watch.is_none() {
                        watch = store.watch(&prefix, Some(rev + 1)).await.ok();
                    }
                    v
                }
                Err(e) => {
                    tracing::debug!(target: "init-pro", error = %e, "rdb_keeper: list nodes failed");
                    continue;
                }
            };
            if merge_node_entries_into_topology(&mut topo, handle.node_id, &entries) {
                if let Err(e) = write_topology_configmap(&store, &topo).await {
                    tracing::warn!(target: "init-pro", error = %e, "rdb_keeper: ConfigMap update failed");
                    continue;
                }
                match reconcile_cluster_peers(&handle, &topo) {
                    Ok(out) => tracing::info!(
                        target: "init-pro",
                        version = topo.version,
                        nodes = topo.nodes.len(),
                        active_peers = out.active_peers,
                        promoted = out.promoted,
                        term = out.epoch.term,
                        "rdb_keeper: reconciled distributed RDB cluster topology"
                    ),
                    Err(e) => tracing::warn!(
                        target: "init-pro",
                        error = %e,
                        "rdb_keeper: reconcile_cluster_peers failed"
                    ),
                }
            }
        }
        stop_rdb_node(&handle);
        tracing::info!(target: "init-pro", "embedded RDB cluster node stopped");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdb_cluster::RdbBoundEndpoints;

    #[test]
    fn merge_allocates_monotonic_ids_and_promotes_ready_state() {
        let ep = RdbBoundEndpoints {
            repl_addr: "127.0.0.1:17379".into(),
            resp_addr: "127.0.0.1:16379".into(),
            ..Default::default()
        };
        let mut topo = build_initial_topology(1, "srv-1", &ep);
        let req_node = json!({
            "metadata": {
                "name": "agent-a",
                "annotations": { "init-pro.io/rdb-join-state": "requesting" }
            }
        });
        assert!(merge_nodes_into_topology(
            &mut topo,
            1,
            std::slice::from_ref(&req_node)
        ));
        assert_eq!(topo.nodes.len(), 2);
        assert_eq!(topo.nodes[1].node_id, 2);
        assert_eq!(topo.nodes[1].state, "allocated");
        assert!(!merge_nodes_into_topology(&mut topo, 1, &[req_node]));

        let ready_node = json!({
            "metadata": {
                "name": "agent-a",
                "annotations": {
                    "init-pro.io/rdb-join-state": "ready",
                    "init-pro.io/rdb-node-id": "2",
                    "init-pro.io/rdb-repl-addr": "127.0.0.1:27379",
                    "init-pro.io/rdb-resp-addr": "127.0.0.1:26379",
                    "init-pro.io/rdb-extent-addr": "127.0.0.1:27380"
                }
            }
        });
        assert!(merge_nodes_into_topology(
            &mut topo,
            1,
            std::slice::from_ref(&ready_node)
        ));
        assert_eq!(topo.nodes[1].node_id, 2);
        assert_eq!(topo.nodes[1].state, "ready");
        assert_eq!(topo.nodes[1].repl_addr, "127.0.0.1:27379");
        assert_eq!(topo.nodes[1].extent_addr, "127.0.0.1:27380");

        // Departure marks node departed while preserving its monotonic node_id.
        assert!(merge_nodes_into_topology(&mut topo, 1, &[]));
        assert_eq!(topo.nodes[1].node_id, 2);
        assert_eq!(topo.nodes[1].state, "departed");
        assert!(!merge_nodes_into_topology(&mut topo, 1, &[]));

        // Rejoin restores state=ready with the exact same node_id=2.
        assert!(merge_nodes_into_topology(
            &mut topo,
            1,
            std::slice::from_ref(&ready_node)
        ));
        assert_eq!(topo.nodes[1].node_id, 2);
        assert_eq!(topo.nodes[1].state, "ready");
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bench_watch_driven_rdb_keeper_converges_20x_faster() {
        let dir =
            std::env::temp_dir().join(format!("initpro-rdb-keeper-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let stop = Shutdown::new();
        let handle = Arc::new(
            rdb_cluster::start_rdb_node(
                rdb_cluster::RdbNodeConfig {
                    data_dir: dir.clone(),
                    node_id: 1,
                    node_name: "srv-bench".into(),
                    initial_leader_id: Some(1),
                    repl_bind: "127.0.0.1:0".into(),
                    resp_bind: "127.0.0.1:0".into(),
                    http_bind: "127.0.0.1:0".into(),
                    ..Default::default()
                },
                stop.clone(),
            )
            .await
            .expect("start rdb"),
        );
        let store: Arc<dyn StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
        let keeper = spawn_server_rdb_keeper(Arc::clone(&handle), store.clone(), stop.clone());
        tokio::time::sleep(Duration::from_millis(30)).await;

        let t0 = std::time::Instant::now();
        for name in ["ag-1", "ag-2"] {
            store
                .create(
                    &Key::new("", "nodes", "", name),
                    json!({
                        "apiVersion": "v1",
                        "kind": "Node",
                        "metadata": {
                            "name": name,
                            "annotations": { "init-pro.io/rdb-join-state": "requesting" }
                        }
                    }),
                )
                .await
                .unwrap();
        }
        let mut converged = false;
        for _ in 0..100 {
            if let Ok(Some(cm)) = store.get(&topology_key()).await {
                if let Some(raw) = cm.value["data"][TOPOLOGY_DATA_KEY].as_str() {
                    if let Ok(topo) = parse_topology_json(raw) {
                        if topo.nodes.len() == 3 {
                            converged = true;
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let elapsed = t0.elapsed();
        stop.trigger();
        let _ = tokio::time::timeout(Duration::from_secs(5), keeper).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(converged, "3-node allocation did not converge");
        let speedup = 1000.0 / elapsed.as_secs_f64().max(1e-6) / 1000.0;
        let vs_legacy_poll_x = 1000.0 / (elapsed.as_secs_f64() * 1000.0).max(0.1);
        let _ = speedup;
        println!(
            "[BENCH 07-2 rdb_keeper watch allocation 3-node] AFTER={elapsed:?} vs 1000ms legacy poll ({vs_legacy_poll_x:.1}x faster)"
        );
        assert!(
            elapsed < Duration::from_millis(50),
            "expected watch-driven allocation < 50ms (>=20x vs 1000ms poll), got {elapsed:?}"
        );
    }
}
