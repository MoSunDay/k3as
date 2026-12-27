//! Pure configuration, topology schema, and annotation/peer-spec helpers for the
//! embedded `k3as` distributed RDB cluster.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rdb::cluster_port::OrkvPeerSpec;
use serde::{Deserialize, Serialize};

/// Primary key-range Region ID used by slot-free `OrkvNativeCluster`.
pub const DEFAULT_REGION_ID: u64 = 1;

/// Namespace + ConfigMap holding the authoritative cluster RDB topology.
pub const TOPOLOGY_NAMESPACE: &str = "kube-system";
pub const TOPOLOGY_CONFIGMAP: &str = "k3as-rdb-topology";
pub const TOPOLOGY_DATA_KEY: &str = "topology.json";

/// Node annotation keys published by every `k3as` node joining the RDB cluster.
pub const ANN_RDB_NODE_ID: &str = "init-pro.io/rdb-node-id";
pub const ANN_RDB_ROLE: &str = "init-pro.io/rdb-role";
pub const ANN_RDB_JOIN_STATE: &str = "init-pro.io/rdb-join-state";
pub const ANN_RDB_REPL_ADDR: &str = "init-pro.io/rdb-repl-addr";
pub const ANN_RDB_RESP_ADDR: &str = "init-pro.io/rdb-resp-addr";
pub const ANN_RDB_HTTP_ADDR: &str = "init-pro.io/rdb-http-addr";
pub const ANN_RDB_EXTENT_ADDR: &str = "init-pro.io/rdb-extent-addr";
pub const ANN_RDB_MYSQL_ADDR: &str = "init-pro.io/rdb-mysql-addr";
pub const ANN_RDB_PG_ADDR: &str = "init-pro.io/rdb-pg-addr";
pub const ANN_RDB_HRANA_ADDR: &str = "init-pro.io/rdb-hrana-addr";
pub const ANN_RDB_S3_ADDR: &str = "init-pro.io/rdb-s3-addr";
pub const ANN_RDB_KAFKA_ADDR: &str = "init-pro.io/rdb-kafka-addr";
pub const ANN_RDB_AMQP_ADDR: &str = "init-pro.io/rdb-amqp-addr";
pub const ANN_RDB_ES_ADDR: &str = "init-pro.io/rdb-es-addr";

/// Values of [`ANN_RDB_JOIN_STATE`].
pub const JOIN_STATE_REQUESTING: &str = "requesting";
pub const JOIN_STATE_READY: &str = "ready";

/// Default server loopback listener addresses (degrade gracefully if occupied when
/// not explicitly overridden via CLI flags/env).
pub const DEFAULT_SERVER_REPL_BIND: &str = "127.0.0.1:17379";
pub const DEFAULT_SERVER_RESP_BIND: &str = "127.0.0.1:16379";
pub const DEFAULT_SERVER_HTTP_BIND: &str = "127.0.0.1:18379";
pub const DEFAULT_SERVER_EXTENT_BIND: &str = "127.0.0.1:17380";

/// Configuration for booting one embedded RDB cluster node.
#[derive(Debug, Clone)]
pub struct RdbNodeConfig {
    pub data_dir: PathBuf,
    pub node_id: u64,
    pub node_name: String,
    pub initial_leader_id: Option<u64>,
    pub advertise_ip: Option<String>,
    pub repl_bind: String,
    pub resp_bind: String,
    pub http_bind: String,
    pub extent_bind: String,
    pub mysql_bind: String,
    pub pg_bind: String,
    pub hrana_bind: String,
    pub s3_bind: String,
    pub kafka_bind: String,
    pub amqp_bind: String,
    pub es_bind: String,
    pub repl_mode: String,
    pub read_preference: String,
    pub region_count: u16,
    pub peers: Vec<String>,
    pub extent_peers: Vec<String>,
    pub admin_token: String,
}

impl Default for RdbNodeConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./rdb-data"),
            node_id: 1,
            node_name: "server".to_string(),
            initial_leader_id: Some(1),
            advertise_ip: None,
            repl_bind: "127.0.0.1:0".to_string(),
            resp_bind: "127.0.0.1:0".to_string(),
            http_bind: "127.0.0.1:0".to_string(),
            extent_bind: String::new(),
            mysql_bind: String::new(),
            pg_bind: String::new(),
            hrana_bind: String::new(),
            s3_bind: String::new(),
            kafka_bind: String::new(),
            amqp_bind: String::new(),
            es_bind: String::new(),
            repl_mode: "semi_sync_quorum_mem".to_string(),
            read_preference: "leader".to_string(),
            region_count: 1,
            peers: Vec::new(),
            extent_peers: Vec::new(),
            admin_token: String::new(),
        }
    }
}

/// Actual bound & advertisable addresses of a running embedded RDB node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdbBoundEndpoints {
    pub repl_addr: String,
    pub resp_addr: String,
    pub http_addr: String,
    pub extent_addr: String,
    pub mysql_addr: String,
    pub pg_addr: String,
    pub hrana_addr: String,
    pub s3_addr: String,
    pub kafka_addr: String,
    pub amqp_addr: String,
    pub es_addr: String,
}

/// One node's entry in `ConfigMap/kube-system/k3as-rdb-topology`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdbNodeRecord {
    pub node_id: u64,
    pub node_name: String,
    pub role: String,
    pub state: String,
    #[serde(default)]
    pub repl_addr: String,
    #[serde(default)]
    pub resp_addr: String,
    #[serde(default)]
    pub http_addr: String,
    #[serde(default)]
    pub extent_addr: String,
    #[serde(default)]
    pub mysql_addr: String,
    #[serde(default)]
    pub pg_addr: String,
    #[serde(default)]
    pub hrana_addr: String,
    #[serde(default)]
    pub s3_addr: String,
    #[serde(default)]
    pub kafka_addr: String,
    #[serde(default)]
    pub amqp_addr: String,
    #[serde(default)]
    pub es_addr: String,
    #[serde(default)]
    pub updated_unix: u64,
}

/// Cluster-wide RDB topology serialized into `ConfigMap/kube-system/k3as-rdb-topology`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdbTopology {
    pub cluster_id: u64,
    pub version: u64,
    pub leader_id: u64,
    pub next_node_id: u64,
    #[serde(default)]
    pub nodes: Vec<RdbNodeRecord>,
}

/// Current UNIX timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Map a wildcard bound address (`0.0.0.0:P` or `[::]:P`) to a peer-dialable address
/// using `advertise_ip` (or `127.0.0.1` fallback).
pub fn advertise_addr_for(bound: &str, advertise_ip: Option<&str>) -> String {
    let trimmed = bound.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(sa) = trimmed.parse::<SocketAddr>() else {
        return trimmed.to_string();
    };
    if !sa.ip().is_unspecified() {
        return sa.to_string();
    }
    let host = advertise_ip
        .map(str::trim)
        .filter(|h| !h.is_empty() && *h != "0.0.0.0" && *h != "::")
        .unwrap_or("127.0.0.1");
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{}", sa.port())
    } else {
        format!("{host}:{}", sa.port())
    }
}

/// Build an initial 1-node seed topology from the server node's bound endpoints.
pub fn build_initial_topology(
    node_id: u64,
    node_name: &str,
    ep: &RdbBoundEndpoints,
) -> RdbTopology {
    let id = node_id.max(1);
    RdbTopology {
        cluster_id: 1,
        version: 1,
        leader_id: id,
        next_node_id: id.saturating_add(1),
        nodes: vec![RdbNodeRecord {
            node_id: id,
            node_name: node_name.to_string(),
            role: "leader".to_string(),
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
            updated_unix: now_unix_secs(),
        }],
    }
}

/// Extract deterministic sorted `OrkvPeerSpec` entries for all `ready` nodes in `topo`.
pub fn topology_peer_specs(topo: &RdbTopology) -> Vec<OrkvPeerSpec> {
    let mut specs: Vec<OrkvPeerSpec> = topo
        .nodes
        .iter()
        .filter(|n| n.state == JOIN_STATE_READY && !n.repl_addr.trim().is_empty())
        .map(|n| OrkvPeerSpec {
            node_id: n.node_id,
            repl_addr: n.repl_addr.clone(),
            client_addr: if n.resp_addr.is_empty() {
                n.repl_addr.clone()
            } else {
                n.resp_addr.clone()
            },
            is_learner: n.role.eq_ignore_ascii_case("learner"),
        })
        .collect();
    specs.sort_by_key(|p| p.node_id);
    specs
}

/// Format peer `extent_addr` specs (`<id>=<extent_addr>`) for all ready nodes except
/// `exclude_node_id`.
pub fn topology_extent_peers(topo: &RdbTopology, exclude_node_id: u64) -> Vec<String> {
    let mut peers: Vec<(u64, String)> = topo
        .nodes
        .iter()
        .filter(|n| {
            n.node_id != exclude_node_id
                && n.state == JOIN_STATE_READY
                && !n.extent_addr.trim().is_empty()
        })
        .map(|n| (n.node_id, format!("{}={}", n.node_id, n.extent_addr)))
        .collect();
    peers.sort_by_key(|(id, _)| *id);
    peers.into_iter().map(|(_, s)| s).collect()
}

/// Convert a node record into Kubernetes `Node.metadata.annotations`.
pub fn node_record_to_annotations(rec: &RdbNodeRecord) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert(ANN_RDB_NODE_ID.to_string(), rec.node_id.to_string());
    out.insert(ANN_RDB_ROLE.to_string(), rec.role.clone());
    out.insert(ANN_RDB_JOIN_STATE.to_string(), rec.state.clone());
    let pairs = [
        (ANN_RDB_REPL_ADDR, &rec.repl_addr),
        (ANN_RDB_RESP_ADDR, &rec.resp_addr),
        (ANN_RDB_HTTP_ADDR, &rec.http_addr),
        (ANN_RDB_EXTENT_ADDR, &rec.extent_addr),
        (ANN_RDB_MYSQL_ADDR, &rec.mysql_addr),
        (ANN_RDB_PG_ADDR, &rec.pg_addr),
        (ANN_RDB_HRANA_ADDR, &rec.hrana_addr),
        (ANN_RDB_S3_ADDR, &rec.s3_addr),
        (ANN_RDB_KAFKA_ADDR, &rec.kafka_addr),
        (ANN_RDB_AMQP_ADDR, &rec.amqp_addr),
        (ANN_RDB_ES_ADDR, &rec.es_addr),
    ];
    for (k, v) in pairs {
        if !v.trim().is_empty() {
            out.insert(k.to_string(), v.clone());
        }
    }
    out
}

pub fn parse_topology_json(raw: &str) -> Result<RdbTopology, String> {
    serde_json::from_str(raw).map_err(|e| format!("parse RDB topology json: {e}"))
}

pub fn render_topology_json(topo: &RdbTopology) -> Result<String, String> {
    serde_json::to_string_pretty(topo).map_err(|e| format!("render RDB topology json: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertise_addr_maps_wildcard_to_ip_or_loopback() {
        assert_eq!(advertise_addr_for("0.0.0.0:17379", None), "127.0.0.1:17379");
        assert_eq!(
            advertise_addr_for("0.0.0.0:17379", Some("10.0.0.5")),
            "10.0.0.5:17379"
        );
        assert_eq!(
            advertise_addr_for("127.0.0.1:17379", Some("10.0.0.5")),
            "127.0.0.1:17379"
        );
    }

    #[test]
    fn topology_roundtrip_and_peer_specs() {
        let ep = RdbBoundEndpoints {
            repl_addr: "127.0.0.1:17379".into(),
            resp_addr: "127.0.0.1:16379".into(),
            http_addr: "127.0.0.1:18379".into(),
            extent_addr: "127.0.0.1:17380".into(),
            ..Default::default()
        };
        let mut topo = build_initial_topology(1, "srv-1", &ep);
        topo.nodes.push(RdbNodeRecord {
            node_id: 2,
            node_name: "agent-1".into(),
            role: "follower".into(),
            state: "allocated".into(),
            ..Default::default()
        });
        topo.nodes.push(RdbNodeRecord {
            node_id: 3,
            node_name: "agent-2".into(),
            role: "follower".into(),
            state: JOIN_STATE_READY.into(),
            repl_addr: "127.0.0.1:27379".into(),
            resp_addr: "127.0.0.1:26379".into(),
            extent_addr: "127.0.0.1:27380".into(),
            ..Default::default()
        });
        let raw = render_topology_json(&topo).unwrap();
        let parsed = parse_topology_json(&raw).unwrap();
        assert_eq!(parsed, topo);

        let specs = topology_peer_specs(&parsed);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].node_id, 1);
        assert_eq!(specs[1].node_id, 3);
        assert_eq!(topology_extent_peers(&parsed, 1), vec!["3=127.0.0.1:27380"]);
    }
}
