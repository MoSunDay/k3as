//! Shared embedded distributed RDB cluster CLI flags for both `init-pro server`
//! and `init-pro agent`. Every k3as node joins the ORkv-backed RDB cluster by
//! default (`--disable-rdb` opts a node out).

use std::path::PathBuf;

/// Flattened into both [`crate::cmd::ServerCmd`] and [`crate::cmd::AgentCmd`].
#[derive(Debug, Clone, clap::Args)]
pub struct RdbFlags {
    /// Disable the embedded distributed RDB cluster node on this process.
    /// env `INIT_PRO_DISABLE_RDB`.
    #[arg(
        long = "disable-rdb",
        env = "INIT_PRO_DISABLE_RDB",
        default_value_t = false
    )]
    pub disable_rdb: bool,

    /// Data directory for the embedded RDB node (defaults to `<data-dir>/rdb`).
    /// env `INIT_PRO_RDB_DATA_DIR`.
    #[arg(
        long = "rdb-data-dir",
        env = "INIT_PRO_RDB_DATA_DIR",
        value_name = "DIR"
    )]
    pub rdb_data_dir: Option<PathBuf>,

    /// Explicit numeric RDB node ID (`1` on seed server; auto-assigned monotonically
    /// by server topology keeper on agents when omitted). env `INIT_PRO_RDB_NODE_ID`.
    #[arg(long = "rdb-node-id", env = "INIT_PRO_RDB_NODE_ID", value_name = "ID")]
    pub rdb_node_id: Option<u64>,

    /// ORkv Single-WAL replication TCP bind address (server default `127.0.0.1:17379`,
    /// agent default `<node-ip>:0`). env `INIT_PRO_RDB_REPL_BIND`.
    #[arg(
        long = "rdb-repl-bind",
        env = "INIT_PRO_RDB_REPL_BIND",
        value_name = "ADDR"
    )]
    pub rdb_repl_bind: Option<String>,

    /// Embedded RDB RESP protocol bind address (server default `127.0.0.1:16379`,
    /// agent default `<node-ip>:0`). env `INIT_PRO_RDB_RESP_BIND`.
    #[arg(
        long = "rdb-resp-bind",
        env = "INIT_PRO_RDB_RESP_BIND",
        value_name = "ADDR"
    )]
    pub rdb_resp_bind: Option<String>,

    /// Embedded RDB HTTP admin/health bind address (server default `127.0.0.1:18379`,
    /// agent default `<node-ip>:0`). env `INIT_PRO_RDB_HTTP_BIND`.
    #[arg(
        long = "rdb-http-bind",
        env = "INIT_PRO_RDB_HTTP_BIND",
        value_name = "ADDR"
    )]
    pub rdb_http_bind: Option<String>,

    /// Embedded RDB distributed Extent Store bind address (server default
    /// `127.0.0.1:17380`, agent default `<node-ip>:0`; set `"off"` to disable).
    /// env `INIT_PRO_RDB_EXTENT_BIND`.
    #[arg(
        long = "rdb-extent-bind",
        env = "INIT_PRO_RDB_EXTENT_BIND",
        value_name = "ADDR"
    )]
    pub rdb_extent_bind: Option<String>,

    /// Optional MySQL wire SQL front bind address. env `INIT_PRO_RDB_MYSQL_BIND`.
    #[arg(
        long = "rdb-mysql-bind",
        env = "INIT_PRO_RDB_MYSQL_BIND",
        value_name = "ADDR"
    )]
    pub rdb_mysql_bind: Option<String>,

    /// Optional PostgreSQL v3 wire (`PGWire`) front bind address. env `INIT_PRO_RDB_PG_BIND`.
    #[arg(
        long = "rdb-pg-bind",
        env = "INIT_PRO_RDB_PG_BIND",
        value_name = "ADDR"
    )]
    pub rdb_pg_bind: Option<String>,

    /// Optional libSQL/Turso Hrana HTTP SQL front bind address. env `INIT_PRO_RDB_HRANA_BIND`.
    #[arg(
        long = "rdb-hrana-bind",
        env = "INIT_PRO_RDB_HRANA_BIND",
        value_name = "ADDR"
    )]
    pub rdb_hrana_bind: Option<String>,

    /// Optional S3-compatible HTTP object front bind address (backed by ExtentRuntime
    /// when extent is enabled). env `INIT_PRO_RDB_S3_BIND`.
    #[arg(
        long = "rdb-s3-bind",
        env = "INIT_PRO_RDB_S3_BIND",
        value_name = "ADDR"
    )]
    pub rdb_s3_bind: Option<String>,

    /// Optional Kafka wire front bind address. env `INIT_PRO_RDB_KAFKA_BIND`.
    #[arg(
        long = "rdb-kafka-bind",
        env = "INIT_PRO_RDB_KAFKA_BIND",
        value_name = "ADDR"
    )]
    pub rdb_kafka_bind: Option<String>,

    /// Optional AMQP 0-9-1 front bind address. env `INIT_PRO_RDB_AMQP_BIND`.
    #[arg(
        long = "rdb-amqp-bind",
        env = "INIT_PRO_RDB_AMQP_BIND",
        value_name = "ADDR"
    )]
    pub rdb_amqp_bind: Option<String>,

    /// Optional Elasticsearch-compatible HTTP front bind address. env `INIT_PRO_RDB_ES_BIND`.
    #[arg(
        long = "rdb-es-bind",
        env = "INIT_PRO_RDB_ES_BIND",
        value_name = "ADDR"
    )]
    pub rdb_es_bind: Option<String>,

    /// Replication durability mode (`semi_sync_quorum_mem` | `sync_quorum_disk` |
    /// `async_replica` | `local_bypass`). env `INIT_PRO_RDB_REPL_MODE`.
    #[arg(
        long = "rdb-repl-mode",
        env = "INIT_PRO_RDB_REPL_MODE",
        default_value = "semi_sync_quorum_mem",
        value_name = "MODE"
    )]
    pub rdb_repl_mode: String,

    /// Initial key-range Region count (`1..=1024`). env `INIT_PRO_RDB_REGION_COUNT`.
    #[arg(
        long = "rdb-region-count",
        env = "INIT_PRO_RDB_REGION_COUNT",
        default_value_t = 1,
        value_name = "N"
    )]
    pub rdb_region_count: u16,

    /// Optional static RDB peer specs (`<node_id>@<repl_addr>[|<resp_addr>]`),
    /// repeatable or comma-separated. Auto-discovered via Kubernetes topology when empty.
    /// env `INIT_PRO_RDB_PEERS`.
    #[arg(
        long = "rdb-peers",
        env = "INIT_PRO_RDB_PEERS",
        value_delimiter = ',',
        value_name = "SPEC"
    )]
    pub rdb_peers: Vec<String>,

    /// Optional admin/RESP auth token for embedded RDB (empty = open loopback/cluster).
    /// env `INIT_PRO_RDB_TOKEN`.
    #[arg(long = "rdb-token", env = "INIT_PRO_RDB_TOKEN", value_name = "TOKEN")]
    pub rdb_token: Option<String>,
}

impl Default for RdbFlags {
    fn default() -> Self {
        Self {
            disable_rdb: false,
            rdb_data_dir: None,
            rdb_node_id: None,
            rdb_repl_bind: None,
            rdb_resp_bind: None,
            rdb_http_bind: None,
            rdb_extent_bind: None,
            rdb_mysql_bind: None,
            rdb_pg_bind: None,
            rdb_hrana_bind: None,
            rdb_s3_bind: None,
            rdb_kafka_bind: None,
            rdb_amqp_bind: None,
            rdb_es_bind: None,
            rdb_repl_mode: "semi_sync_quorum_mem".to_string(),
            rdb_region_count: 1,
            rdb_peers: Vec::new(),
            rdb_token: None,
        }
    }
}

/// True when the operator explicitly customized any RDB bind/identity/peer option
/// (making port bind failures fatal rather than silently degraded).
pub fn has_explicit_rdb_config(f: &RdbFlags) -> bool {
    f.rdb_node_id.is_some()
        || f.rdb_data_dir.is_some()
        || f.rdb_repl_bind.is_some()
        || f.rdb_resp_bind.is_some()
        || f.rdb_http_bind.is_some()
        || f.rdb_extent_bind.is_some()
        || f.rdb_mysql_bind.is_some()
        || f.rdb_pg_bind.is_some()
        || f.rdb_hrana_bind.is_some()
        || f.rdb_s3_bind.is_some()
        || f.rdb_kafka_bind.is_some()
        || f.rdb_amqp_bind.is_some()
        || f.rdb_es_bind.is_some()
        || !f.rdb_peers.is_empty()
}

/// Interpret `"off"` / `"none"` / `""` as disabled for optional bind strings.
pub fn normalize_bind_opt(raw: Option<&str>, default_val: &str) -> String {
    match raw.map(str::trim) {
        Some(v)
            if v.is_empty() || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none") =>
        {
            String::new()
        }
        Some(v) => v.to_string(),
        None => default_val.to_string(),
    }
}
