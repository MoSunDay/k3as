//! Embedded distributed RDB (`OrkvNativeCluster` + `ExtentRuntime` + multi-protocol
//! fronts) node lifecycle, dynamic topology reconciliation, and HTTP admin client
//! for `k3as` (`init-pro server` & `init-pro agent`).
//!
//! Every `k3as` node (both `server` and `agent`) boots an embedded ORkv-backed RDB
//! node and joins the same cluster via Kubernetes `Node` annotations +
//! `ConfigMap/kube-system/k3as-rdb-topology`.

#![forbid(unsafe_code)]

pub mod catalog_sync;
pub mod config;
mod fronts;
pub mod http_admin;
pub mod node;
pub mod reconcile;

pub use catalog_sync::{catalog_fingerprint, sync_follower_catalog_if_changed};
pub use config::{
    advertise_addr_for, build_initial_topology, node_record_to_annotations, parse_topology_json,
    render_topology_json, topology_extent_peers, topology_peer_specs, RdbBoundEndpoints,
    RdbNodeConfig, RdbNodeRecord, RdbTopology, ANN_RDB_AMQP_ADDR, ANN_RDB_ES_ADDR,
    ANN_RDB_EXTENT_ADDR, ANN_RDB_HRANA_ADDR, ANN_RDB_HTTP_ADDR, ANN_RDB_JOIN_STATE,
    ANN_RDB_KAFKA_ADDR, ANN_RDB_MYSQL_ADDR, ANN_RDB_NODE_ID, ANN_RDB_PG_ADDR, ANN_RDB_REPL_ADDR,
    ANN_RDB_RESP_ADDR, ANN_RDB_ROLE, ANN_RDB_S3_ADDR, DEFAULT_REGION_ID,
    DEFAULT_SERVER_EXTENT_BIND, DEFAULT_SERVER_HTTP_BIND, DEFAULT_SERVER_REPL_BIND,
    DEFAULT_SERVER_RESP_BIND, JOIN_STATE_READY, JOIN_STATE_REQUESTING, TOPOLOGY_CONFIGMAP,
    TOPOLOGY_DATA_KEY, TOPOLOGY_NAMESPACE,
};
pub use http_admin::{
    fetch_cluster_status, fetch_health, fetch_topology, http_get_batch_keepalive, http_get_json,
    HealthSnapshot,
};
pub use node::{
    node_endpoints, node_status, start_rdb_node, stop_rdb_node, update_cached_topology,
    RdbNodeHandle,
};
pub use rdb::cluster_port::OrkvClusterStatus;
pub use reconcile::{reconcile_cluster_peers, ReconcileOutcome};
