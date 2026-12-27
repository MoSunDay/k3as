//! Dynamic cluster membership reconciliation for embedded `k3as` RDB nodes.
//!
//! - On the Leader node: whenever the set of `ready` cluster peers changes
//!   (growth OR departure, including shrinking back to 1 surviving node), calls
//!   [`orkv_cluster_promote_leader`] with an incremented `RegionEpoch` and the
//!   live peer set so `LeaderReplicator` streams Single-WAL to active Followers
//!   and NEVER stalls `SemiSyncQuorumMem` waiting on departed nodes.
//! - On every node with `ExtentRuntime`: upserts ready peers into the live
//!   `PlacementRegistry` and marks departed/unready peers `healthy = false`.

use rdb::cluster_port::{orkv_cluster_promote_leader, orkv_cluster_status, RegionEpoch};
use rdb::extent::placement::{mark_node_health, upsert_storage_node, StorageNodeInfo};

use crate::config::{topology_peer_specs, RdbTopology, DEFAULT_REGION_ID, JOIN_STATE_READY};
use crate::node::{update_cached_topology, RdbNodeHandle};

/// Result of one topology reconciliation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub promoted: bool,
    pub epoch: RegionEpoch,
    pub active_peers: usize,
    pub extent_peers_upserted: usize,
}

/// Apply `topo` to a live embedded `RdbNodeHandle`.
pub fn reconcile_cluster_peers(
    handle: &RdbNodeHandle,
    topo: &RdbTopology,
) -> Result<ReconcileOutcome, String> {
    update_cached_topology(handle, topo.clone());

    let mut extent_upserted = 0usize;
    if let Some(ref rt) = handle.extent_rt {
        let mut seen_ids = std::collections::HashSet::new();
        for rec in &topo.nodes {
            if rec.node_id == handle.node_id {
                continue;
            }
            seen_ids.insert(rec.node_id);
            if rec.state != JOIN_STATE_READY || rec.extent_addr.trim().is_empty() {
                mark_node_health(&rt.placement, rec.node_id, false);
                continue;
            }
            upsert_storage_node(
                &rt.placement,
                StorageNodeInfo {
                    node_id: rec.node_id,
                    addr: rec.extent_addr.clone(),
                    rack: format!("rack-{}", rec.node_id),
                    free_bytes: 100 << 30,
                    total_bytes: 200 << 30,
                    healthy: true,
                    last_heartbeat_ms: rec.updated_unix.max(1) * 1000,
                },
            );
            extent_upserted += 1;
        }
        // Mark any previously known Extent peer that vanished entirely from
        // `topo.nodes` as unhealthy so placement never routes to a purged node.
        let mut known = handle
            .known_extent_nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for old_id in known.iter().copied() {
            if !seen_ids.contains(&old_id) {
                mark_node_health(&rt.placement, old_id, false);
            }
        }
        *known = seen_ids;
    }

    let ready_specs = topology_peer_specs(topo);
    let active_peers = ready_specs.len();
    let cur_status = orkv_cluster_status(&handle.cluster);

    if handle.node_id == topo.leader_id {
        let mut prev = handle
            .last_reconciled_peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = *prev != ready_specs;
        // Promote when expanding to >= 2 voters, OR when shrinking back down to
        // 1 surviving voter after previously running with >= 2 voters so
        // SemiSyncQuorumMem immediately drops dead peers and never stalls writes.
        let need_reconfig =
            changed && (ready_specs.len() >= 2 || (ready_specs.len() == 1 && prev.len() >= 2));
        if need_reconfig {
            let next_epoch = RegionEpoch {
                term: cur_status.epoch.term.saturating_add(1),
                conf_ver: cur_status.epoch.conf_ver.saturating_add(1),
            };
            let ep = orkv_cluster_promote_leader(
                &handle.cluster,
                DEFAULT_REGION_ID,
                next_epoch,
                Some(ready_specs.clone()),
            )
            .map_err(|e| format!("promote leader for dynamic peer reconcile: {e}"))?;
            {
                let mut r = handle
                    .shared
                    .raft
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                r.is_leader = true;
                r.leader_addr = handle.endpoints.resp_addr.clone();
                r.state_label = "Leader".to_string();
            }
            *prev = ready_specs;
            return Ok(ReconcileOutcome {
                promoted: true,
                epoch: ep,
                active_peers,
                extent_peers_upserted: extent_upserted,
            });
        }
        return Ok(ReconcileOutcome {
            promoted: false,
            epoch: cur_status.epoch,
            active_peers,
            extent_peers_upserted: extent_upserted,
        });
    }

    // Follower: keep leader hint fresh in shared raft state.
    if let Some(leader_rec) = topo.nodes.iter().find(|n| n.node_id == topo.leader_id) {
        let leader_addr = if !leader_rec.resp_addr.is_empty() {
            leader_rec.resp_addr.clone()
        } else {
            leader_rec.repl_addr.clone()
        };
        let mut r = handle
            .shared
            .raft
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        r.is_leader = false;
        r.leader_addr = leader_addr;
        r.state_label = "Follower".to_string();
    }
    Ok(ReconcileOutcome {
        promoted: false,
        epoch: cur_status.epoch,
        active_peers,
        extent_peers_upserted: extent_upserted,
    })
}
