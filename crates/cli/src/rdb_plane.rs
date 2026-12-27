//! Server-side embedded distributed RDB node bootstrap and endpoint hint writer.
//!
//! Boots the seed `OrkvNativeCluster` node (`node_id = 1`, Leader) inside
//! `init-pro server`:
//! - When `--datastore-endpoint rdb-cluster://...` is selected, booting the RDB
//!   node is mandatory and its `Arc<RawRdbStore>` is shared directly with the
//!   Kubernetes control plane (`open_store_with_shared`).
//! - Otherwise, when the operator did not explicitly override `--rdb-*` binds,
//!   default-port conflicts degrade gracefully with a `WARN` so parallel test
//!   processes on loopback never collide (same doctrine as `anyhome`/`registry`).

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use infra::Shutdown;
use rdb_cluster::{
    start_rdb_node, RdbBoundEndpoints, RdbNodeConfig, RdbNodeHandle, DEFAULT_SERVER_EXTENT_BIND,
    DEFAULT_SERVER_HTTP_BIND, DEFAULT_SERVER_REPL_BIND, DEFAULT_SERVER_RESP_BIND,
};

use crate::cmd::{has_explicit_rdb_config, normalize_bind_opt, RdbFlags};
use crate::storage_dsn::{classify_dsn, Dsn};

/// Default path where `init-pro server` persists its bound RDB endpoints JSON
/// (zero secrets) for local `init-pro rdb` discovery.
pub fn server_rdb_endpoints_path(data_dir: &Path) -> PathBuf {
    data_dir.join("server").join("rdb-endpoints.json")
}

/// Resolve the local hostname for the server's RDB node record.
pub fn default_server_node_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "k3as-server".to_string())
}

/// Build an [`RdbNodeConfig`] for `init-pro server` (pure, unit-tested).
pub fn build_server_rdb_config(
    data_dir: &Path,
    server_addr: SocketAddr,
    flags: &RdbFlags,
    datastore_endpoint: Option<&str>,
) -> RdbNodeConfig {
    let dsn_path = match classify_dsn(datastore_endpoint) {
        Dsn::RdbCluster(Some(p)) => Some(p),
        _ => None,
    };
    let rdb_data_dir = flags
        .rdb_data_dir
        .clone()
        .or(dsn_path)
        .unwrap_or_else(|| data_dir.join("rdb"));
    let node_id = flags.rdb_node_id.unwrap_or(1).max(1);
    let advertise_ip = if server_addr.ip().is_unspecified() {
        None
    } else {
        Some(server_addr.ip().to_string())
    };
    RdbNodeConfig {
        data_dir: rdb_data_dir,
        node_id,
        node_name: default_server_node_name(),
        initial_leader_id: Some(node_id),
        advertise_ip,
        repl_bind: normalize_bind_opt(flags.rdb_repl_bind.as_deref(), DEFAULT_SERVER_REPL_BIND),
        resp_bind: normalize_bind_opt(flags.rdb_resp_bind.as_deref(), DEFAULT_SERVER_RESP_BIND),
        http_bind: normalize_bind_opt(flags.rdb_http_bind.as_deref(), DEFAULT_SERVER_HTTP_BIND),
        extent_bind: normalize_bind_opt(
            flags.rdb_extent_bind.as_deref(),
            DEFAULT_SERVER_EXTENT_BIND,
        ),
        mysql_bind: normalize_bind_opt(flags.rdb_mysql_bind.as_deref(), ""),
        pg_bind: normalize_bind_opt(flags.rdb_pg_bind.as_deref(), ""),
        hrana_bind: normalize_bind_opt(flags.rdb_hrana_bind.as_deref(), ""),
        s3_bind: normalize_bind_opt(flags.rdb_s3_bind.as_deref(), ""),
        kafka_bind: normalize_bind_opt(flags.rdb_kafka_bind.as_deref(), ""),
        amqp_bind: normalize_bind_opt(flags.rdb_amqp_bind.as_deref(), ""),
        es_bind: normalize_bind_opt(flags.rdb_es_bind.as_deref(), ""),
        repl_mode: flags.rdb_repl_mode.clone(),
        read_preference: "leader".to_string(),
        region_count: flags.rdb_region_count.clamp(1, 1024),
        peers: flags.rdb_peers.clone(),
        extent_peers: Vec::new(),
        admin_token: flags.rdb_token.clone().unwrap_or_default(),
    }
}

fn write_endpoints_hint(data_dir: &Path, ep: &RdbBoundEndpoints) {
    let path = server_rdb_endpoints_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(ep) {
        let _ = std::fs::write(&path, format!("{json}\n"));
    }
}

/// Start the server's embedded distributed RDB node according to `flags` and DSN.
pub async fn start_server_rdb(
    role: &'static str,
    data_dir: &Path,
    server_addr: SocketAddr,
    flags: &RdbFlags,
    datastore_endpoint: Option<&str>,
    rdb_stop: Shutdown,
) -> std::io::Result<Option<Arc<RdbNodeHandle>>> {
    let dsn = classify_dsn(datastore_endpoint);
    let is_cluster_dsn = matches!(dsn, Dsn::RdbCluster(_));

    if flags.disable_rdb {
        if is_cluster_dsn {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot use --disable-rdb together with --datastore-endpoint rdb-cluster://",
            ));
        }
        tracing::info!(target: "init-pro", role, "embedded RDB cluster node disabled (--disable-rdb)");
        return Ok(None);
    }

    let cfg = build_server_rdb_config(data_dir, server_addr, flags, datastore_endpoint);
    let strict = is_cluster_dsn || has_explicit_rdb_config(flags);
    match start_rdb_node(cfg, rdb_stop).await {
        Ok(handle) => {
            write_endpoints_hint(data_dir, &handle.endpoints);
            tracing::info!(
                target: "init-pro",
                role,
                node_id = handle.node_id,
                repl = %handle.endpoints.repl_addr,
                resp = %handle.endpoints.resp_addr,
                http = %handle.endpoints.http_addr,
                extent = %handle.endpoints.extent_addr,
                "embedded RDB cluster seed node ready (OrkvNativeCluster)"
            );
            Ok(Some(Arc::new(handle)))
        }
        Err(e) if strict => Err(std::io::Error::other(format!(
            "embedded RDB cluster node failed to start: {e}"
        ))),
        Err(e) => {
            tracing::warn!(
                target: "init-pro",
                role,
                error = %e,
                "embedded RDB cluster node degraded (default ports unavailable; pass explicit --rdb-* flags to require)"
            );
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_server_rdb_config_respects_dsn_and_overrides() {
        let addr: SocketAddr = "127.0.0.1:6443".parse().unwrap();
        let mut f = RdbFlags::default();
        let cfg = build_server_rdb_config(
            Path::new("/tmp/k3as-test"),
            addr,
            &f,
            Some("rdb-cluster:///var/lib/rdb-custom"),
        );
        assert_eq!(cfg.data_dir, PathBuf::from("/var/lib/rdb-custom"));
        assert_eq!(cfg.node_id, 1);
        assert_eq!(cfg.repl_bind, DEFAULT_SERVER_REPL_BIND);
        assert_eq!(cfg.advertise_ip.as_deref(), Some("127.0.0.1"));

        f.rdb_extent_bind = Some("off".to_string());
        f.rdb_hrana_bind = Some("127.0.0.1:18080".to_string());
        let cfg2 = build_server_rdb_config(Path::new("/tmp/k3as-test"), addr, &f, None);
        assert_eq!(cfg2.data_dir, PathBuf::from("/tmp/k3as-test/rdb"));
        assert!(cfg2.extent_bind.is_empty());
        assert_eq!(cfg2.hrana_bind, "127.0.0.1:18080");
    }
}
