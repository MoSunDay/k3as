//! Agent-side embedded distributed RDB cluster node auto-join supervisor.
//!
//! Every `init-pro agent` joins the cluster's ORkv-backed RDB as a Follower node
//! (unless `--disable-rdb` is passed): announces join request on its `Node`,
//! reads its server-assigned persistent `node_id` + leader from
//! `ConfigMap/kube-system/k3as-rdb-topology`, boots `rdb_cluster::start_rdb_node`,
//! publishes all actual bound endpoints to `Node.metadata.annotations`, and
//! reconciles topology updates until `Shutdown`.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use infra::Shutdown;
use kubelet::HttpJson;
use rdb_cluster::{
    node_record_to_annotations, parse_topology_json, reconcile_cluster_peers, start_rdb_node,
    stop_rdb_node, topology_extent_peers, topology_peer_specs, RdbBoundEndpoints, RdbNodeConfig,
    RdbNodeRecord, RdbTopology, ANN_RDB_JOIN_STATE, ANN_RDB_NODE_ID, JOIN_STATE_READY,
    JOIN_STATE_REQUESTING, TOPOLOGY_CONFIGMAP, TOPOLOGY_DATA_KEY, TOPOLOGY_NAMESPACE,
};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::cmd::{normalize_bind_opt, RdbFlags};

const JOIN_POLL_INTERVAL: Duration = Duration::from_millis(500);
const STEADY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const NODE_WAIT_ATTEMPTS: u32 = 4;

/// Inputs needed to run the agent-side embedded RDB cluster join loop.
#[derive(Debug, Clone)]
pub struct AgentRdbSpec {
    pub data_dir: PathBuf,
    pub api_url: String,
    pub node_name: String,
    pub node_ip: String,
    pub token: Option<String>,
    pub flags: RdbFlags,
}

pub fn agent_node_id_path(rdb_data_dir: &Path) -> PathBuf {
    rdb_data_dir.join("node_id")
}

pub fn agent_rdb_endpoints_path(data_dir: &Path) -> PathBuf {
    data_dir.join("agent").join("rdb-endpoints.json")
}

pub fn requesting_join_patch(explicit_node_id: Option<u64>) -> Value {
    let mut anns = serde_json::Map::new();
    anns.insert(
        ANN_RDB_JOIN_STATE.to_string(),
        Value::String(JOIN_STATE_REQUESTING.to_string()),
    );
    if let Some(id) = explicit_node_id.filter(|&v| v >= 2) {
        anns.insert(ANN_RDB_NODE_ID.to_string(), Value::String(id.to_string()));
    }
    json!({ "metadata": { "annotations": anns } })
}

pub fn ready_endpoints_patch(rec: &RdbNodeRecord) -> Value {
    json!({ "metadata": { "annotations": node_record_to_annotations(rec) } })
}

pub fn parse_topology_from_configmap(cm: &Value) -> Option<RdbTopology> {
    let raw = cm.get("data")?.get(TOPOLOGY_DATA_KEY)?.as_str()?;
    parse_topology_json(raw).ok()
}

pub fn build_agent_rdb_config(
    spec: &AgentRdbSpec,
    node_id: u64,
    topo: &RdbTopology,
) -> RdbNodeConfig {
    let rdb_data_dir = spec
        .flags
        .rdb_data_dir
        .clone()
        .unwrap_or_else(|| spec.data_dir.join("rdb"));
    let host = if spec.node_ip.trim().is_empty() {
        "127.0.0.1"
    } else {
        spec.node_ip.trim()
    };
    let ephemeral_bind = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:0")
    } else {
        format!("{host}:0")
    };
    let peers: Vec<String> = if !spec.flags.rdb_peers.is_empty() {
        spec.flags.rdb_peers.clone()
    } else {
        topology_peer_specs(topo)
            .into_iter()
            .filter(|p| p.node_id != node_id)
            .map(|p| format!("{}@{}|{}", p.node_id, p.repl_addr, p.client_addr))
            .collect()
    };
    RdbNodeConfig {
        data_dir: rdb_data_dir,
        node_id,
        node_name: spec.node_name.clone(),
        initial_leader_id: Some(topo.leader_id.max(1)),
        advertise_ip: Some(host.to_string()),
        repl_bind: normalize_bind_opt(spec.flags.rdb_repl_bind.as_deref(), &ephemeral_bind),
        resp_bind: normalize_bind_opt(spec.flags.rdb_resp_bind.as_deref(), &ephemeral_bind),
        http_bind: normalize_bind_opt(spec.flags.rdb_http_bind.as_deref(), &ephemeral_bind),
        extent_bind: normalize_bind_opt(spec.flags.rdb_extent_bind.as_deref(), &ephemeral_bind),
        mysql_bind: normalize_bind_opt(spec.flags.rdb_mysql_bind.as_deref(), ""),
        pg_bind: normalize_bind_opt(spec.flags.rdb_pg_bind.as_deref(), ""),
        hrana_bind: normalize_bind_opt(spec.flags.rdb_hrana_bind.as_deref(), ""),
        s3_bind: normalize_bind_opt(spec.flags.rdb_s3_bind.as_deref(), ""),
        kafka_bind: normalize_bind_opt(spec.flags.rdb_kafka_bind.as_deref(), ""),
        amqp_bind: normalize_bind_opt(spec.flags.rdb_amqp_bind.as_deref(), ""),
        es_bind: normalize_bind_opt(spec.flags.rdb_es_bind.as_deref(), ""),
        repl_mode: spec.flags.rdb_repl_mode.clone(),
        read_preference: "follower_ok".to_string(),
        region_count: spec.flags.rdb_region_count.clamp(1, 1024),
        peers,
        extent_peers: topology_extent_peers(topo, node_id),
        admin_token: spec.flags.rdb_token.clone().unwrap_or_default(),
    }
}

fn load_persisted_node_id(rdb_data_dir: &Path) -> Option<u64> {
    std::fs::read_to_string(agent_node_id_path(rdb_data_dir))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&id| id >= 2)
}

fn persist_node_id(rdb_data_dir: &Path, node_id: u64) {
    let _ = std::fs::create_dir_all(rdb_data_dir);
    let _ = std::fs::write(agent_node_id_path(rdb_data_dir), format!("{node_id}\n"));
}

fn write_agent_endpoints_hint(data_dir: &Path, ep: &RdbBoundEndpoints) {
    let path = agent_rdb_endpoints_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(ep) {
        let _ = std::fs::write(&path, format!("{json}\n"));
    }
}

fn build_ready_record(node_id: u64, node_name: &str, ep: &RdbBoundEndpoints) -> RdbNodeRecord {
    RdbNodeRecord {
        node_id,
        node_name: node_name.to_string(),
        role: "follower".to_string(),
        state: JOIN_STATE_READY.to_string(),
        repl_addr: ep.repl_addr.clone(),
        resp_addr: ep.resp_addr.clone(),
        http_addr: ep.http_addr.clone(),
        extent_addr: ep.extent_addr.clone(),
        mysql_addr: ep.mysql_addr.clone(),
        pg_addr: ep.pg_addr.clone(),
        hrana_addr: ep.hrana_addr.clone(),
        s3_addr: ep.s3_addr.clone(),
        kafka_addr: ep.kafka_addr.clone(),
        amqp_addr: ep.amqp_addr.clone(),
        es_addr: ep.es_addr.clone(),
        updated_unix: 0,
    }
}

async fn ensure_node_and_announce_join(
    client: &HttpJson,
    spec: &AgentRdbSpec,
    preferred_id: Option<u64>,
    shutdown: &Shutdown,
) -> bool {
    let node_path = format!("/api/v1/nodes/{}", spec.node_name);
    let patch = requesting_join_patch(preferred_id);
    let mut attempts = 0u32;
    loop {
        match client.get_json(&node_path).await {
            Ok((200, _)) => {
                if let Ok((code, _)) = client.patch_json(&node_path, &patch).await {
                    if (200..300).contains(&code) {
                        return true;
                    }
                }
            }
            Ok((404, _)) if attempts >= NODE_WAIT_ATTEMPTS => {
                let mut anns = serde_json::Map::new();
                anns.insert(
                    ANN_RDB_JOIN_STATE.to_string(),
                    Value::String(JOIN_STATE_REQUESTING.to_string()),
                );
                if let Some(id) = preferred_id.filter(|&v| v >= 2) {
                    anns.insert(ANN_RDB_NODE_ID.to_string(), Value::String(id.to_string()));
                }
                let node_obj = json!({
                    "apiVersion": "v1",
                    "kind": "Node",
                    "metadata": { "name": spec.node_name, "annotations": anns },
                    "status": { "addresses": [{ "type": "InternalIP", "address": spec.node_ip }] }
                });
                if let Ok((code, _)) = client.post_json("/api/v1/nodes", &node_obj).await {
                    if (200..300).contains(&code) || code == 409 {
                        return true;
                    }
                }
            }
            _ => {}
        }
        attempts = attempts.saturating_add(1);
        tokio::select! {
            _ = shutdown.cancelled() => return false,
            _ = tokio::time::sleep(JOIN_POLL_INTERVAL) => {}
        }
    }
}

async fn wait_for_assignment(
    client: &HttpJson,
    node_name: &str,
    explicit_id: Option<u64>,
    shutdown: &Shutdown,
) -> Option<(u64, RdbTopology)> {
    let cm_path = format!("/api/v1/namespaces/{TOPOLOGY_NAMESPACE}/configmaps/{TOPOLOGY_CONFIGMAP}");
    loop {
        if let Ok((200, body)) = client.get_json(&cm_path).await {
            if let Some(topo) = parse_topology_from_configmap(&body) {
                let leader_ready = topo.nodes.iter().any(|n| {
                    n.node_id == topo.leader_id
                        && n.state == JOIN_STATE_READY
                        && !n.repl_addr.is_empty()
                });
                let assigned = topo
                    .nodes
                    .iter()
                    .find(|n| n.node_name == node_name)
                    .map(|n| n.node_id)
                    .or(explicit_id.filter(|&id| id >= 2));
                if leader_ready {
                    if let Some(nid) = assigned {
                        return Some((nid, topo));
                    }
                }
            }
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            _ = tokio::time::sleep(JOIN_POLL_INTERVAL) => {}
        }
    }
}

/// Spawn the background RDB cluster auto-join supervisor on `init-pro agent`.
pub fn spawn_agent_rdb(spec: AgentRdbSpec, shutdown: Shutdown) -> Option<JoinHandle<()>> {
    if spec.flags.disable_rdb {
        tracing::info!(target: "init-pro", "agent embedded RDB cluster node disabled (--disable-rdb)");
        return None;
    }
    let client = match HttpJson::parse_for_agent(&spec.api_url, Some(&spec.data_dir), None) {
        Ok(c) => c.with_token(spec.token.clone()),
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "agent RDB join skipped: invalid server URL");
            return None;
        }
    };
    Some(tokio::spawn(async move {
        let rdb_dir = spec
            .flags
            .rdb_data_dir
            .clone()
            .unwrap_or_else(|| spec.data_dir.join("rdb"));
        let preferred_id = spec
            .flags
            .rdb_node_id
            .or_else(|| load_persisted_node_id(&rdb_dir));

        if !ensure_node_and_announce_join(&client, &spec, preferred_id, &shutdown).await {
            return;
        }
        let Some((node_id, init_topo)) =
            wait_for_assignment(&client, &spec.node_name, preferred_id, &shutdown).await
        else {
            return;
        };
        persist_node_id(&rdb_dir, node_id);

        let handle = match start_rdb_node(build_agent_rdb_config(&spec, node_id, &init_topo), shutdown.clone()).await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(target: "init-pro", node = %spec.node_name, node_id, error = %e, "agent RDB start failed");
                return;
            }
        };
        write_agent_endpoints_hint(&spec.data_dir, &handle.endpoints);

        let ready_patch =
            ready_endpoints_patch(&build_ready_record(node_id, &spec.node_name, &handle.endpoints));
        let node_path = format!("/api/v1/nodes/{}", spec.node_name);
        let cm_path =
            format!("/api/v1/namespaces/{TOPOLOGY_NAMESPACE}/configmaps/{TOPOLOGY_CONFIGMAP}");
        for _ in 0..10 {
            if let Ok((code, _)) = client.patch_json(&node_path, &ready_patch).await {
                if (200..300).contains(&code) {
                    break;
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => {
                    stop_rdb_node(&handle);
                    return;
                }
                _ = tokio::time::sleep(JOIN_POLL_INTERVAL) => {}
            }
        }
        tracing::info!(
            target: "init-pro",
            node = %spec.node_name,
            node_id,
            repl = %handle.endpoints.repl_addr,
            resp = %handle.endpoints.resp_addr,
            http = %handle.endpoints.http_addr,
            extent = %handle.endpoints.extent_addr,
            "agent joined distributed RDB cluster as Follower"
        );

        let mut last_version = 0u64;
        loop {
            if let Ok((200, body)) = client.get_json(&cm_path).await {
                if let Some(topo) = parse_topology_from_configmap(&body) {
                    if topo.version > last_version && reconcile_cluster_peers(&handle, &topo).is_ok() {
                        last_version = topo.version;
                    }
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(STEADY_POLL_INTERVAL) => {}
            }
        }
        stop_rdb_node(&handle);
        tracing::info!(target: "init-pro", node = %spec.node_name, node_id, "agent RDB cluster node stopped");
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdb_cluster::build_initial_topology;

    #[test]
    fn build_agent_rdb_config_uses_ephemeral_ports_and_leader_peers() {
        let srv_ep = RdbBoundEndpoints {
            repl_addr: "127.0.0.1:17379".into(),
            resp_addr: "127.0.0.1:16379".into(),
            http_addr: "127.0.0.1:18379".into(),
            extent_addr: "127.0.0.1:17380".into(),
            ..Default::default()
        };
        let topo = build_initial_topology(1, "srv-1", &srv_ep);
        let spec = AgentRdbSpec {
            data_dir: PathBuf::from("/tmp/agent-a"),
            api_url: "http://127.0.0.1:6443".into(),
            node_name: "agent-a".into(),
            node_ip: "127.0.0.1".into(),
            token: None,
            flags: RdbFlags::default(),
        };
        let cfg = build_agent_rdb_config(&spec, 2, &topo);
        assert_eq!(cfg.node_id, 2);
        assert_eq!(cfg.initial_leader_id, Some(1));
        assert_eq!(cfg.read_preference, "follower_ok");
        assert_eq!(cfg.repl_bind, "127.0.0.1:0");
        assert_eq!(cfg.peers, vec!["1@127.0.0.1:17379|127.0.0.1:16379"]);
        assert_eq!(cfg.extent_peers, vec!["1=127.0.0.1:17380"]);
    }

    #[test]
    fn requesting_and_ready_patches_contain_expected_annotations() {
        let req = requesting_join_patch(Some(3));
        assert_eq!(req["metadata"]["annotations"][ANN_RDB_JOIN_STATE], "requesting");
        assert_eq!(req["metadata"]["annotations"][ANN_RDB_NODE_ID], "3");

        let rec = build_ready_record(
            2,
            "agent-a",
            &RdbBoundEndpoints {
                repl_addr: "127.0.0.1:37379".into(),
                resp_addr: "127.0.0.1:36379".into(),
                ..Default::default()
            },
        );
        let ready = ready_endpoints_patch(&rec);
        assert_eq!(ready["metadata"]["annotations"][ANN_RDB_JOIN_STATE], "ready");
        assert_eq!(ready["metadata"]["annotations"]["init-pro.io/rdb-repl-addr"], "127.0.0.1:37379");
    }
}
