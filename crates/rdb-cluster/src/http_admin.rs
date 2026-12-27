//! Embedded HTTP/1.1 admin plane (`/healthz`, `/readyz`, `/admin/cluster/*`,
//! `/admin/k3as/topology`) and lightweight async HTTP client for `init-pro rdb`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use infra::Shutdown;
use rdb::cluster_port::{http_admin, orkv_cluster_status, OrkvClusterStatus, OrkvNativeCluster};
use rdb::{sql, state, store};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::config::RdbTopology;

/// Combined health & readiness payload returned by [`fetch_health`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub healthz_status: u16,
    pub healthz: serde_json::Value,
    pub readyz_status: u16,
    pub readyz: serde_json::Value,
}

/// Bind the HTTP admin listener synchronously so the actual port is known up front,
/// then spawn the accept loop honoring `shutdown`.
pub fn bind_and_spawn_admin(
    bind_addr: &str,
    shared: Arc<state::Shared>,
    cluster: Arc<OrkvNativeCluster>,
    topology_cache: Arc<RwLock<Option<RdbTopology>>>,
    token: String,
    shutdown: Shutdown,
) -> Result<(String, JoinHandle<()>), String> {
    let std_listener = std::net::TcpListener::bind(bind_addr)
        .map_err(|e| format!("bind rdb http admin {bind_addr}: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking rdb http admin {bind_addr}: {e}"))?;
    let local_addr = std_listener
        .local_addr()
        .map_err(|e| format!("local_addr rdb http admin {bind_addr}: {e}"))?
        .to_string();
    let listener = TcpListener::from_std(std_listener)
        .map_err(|e| format!("tokio TcpListener rdb http admin {bind_addr}: {e}"))?;

    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((sock, _peer)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    };
                    let sh = Arc::clone(&shared);
                    let cl = Arc::clone(&cluster);
                    let tc = Arc::clone(&topology_cache);
                    let tok = token.clone();
                    tokio::spawn(handle_admin_conn(sock, sh, cl, tc, tok));
                }
            }
        }
    });
    Ok((local_addr, task))
}

async fn handle_admin_conn(
    mut sock: TcpStream,
    shared: Arc<state::Shared>,
    cluster: Arc<OrkvNativeCluster>,
    topology_cache: Arc<RwLock<Option<RdbTopology>>>,
    token: String,
) {
    let mut buf = vec![0u8; 8192];
    let n = match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let params_vec = rdb::rpc_util::parse_query(qs);
    let params_map: HashMap<String, String> = params_vec.iter().cloned().collect();

    let (status, body) = if path == "/admin/k3as/topology" {
        if method != "GET" {
            ("405 Method Not Allowed", r#"{"ok":false,"error":"GET required"}"#.to_string())
        } else {
            let snap = topology_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match snap {
                Some(t) => (
                    "200 OK",
                    serde_json::to_string(&t).unwrap_or_else(|_| "{}".to_string()),
                ),
                None => ("200 OK", r#"{"cluster_id":1,"version":0,"leader_id":0,"next_node_id":1,"nodes":[]}"#.to_string()),
            }
        }
    } else if let Some(resp) = http_admin::route_cluster_admin(
        &shared,
        &cluster,
        path,
        method,
        &head,
        &token,
        &params_map,
    ) {
        resp
    } else {
        let cs = orkv_cluster_status(&cluster);
        match path {
            "/healthz" => store::backup::route_healthz(true, "orkv", "orkv_native_cluster"),
            "/readyz" => store::backup::route_readyz(
                Some(&shared.store),
                "orkv",
                "orkv_native_cluster",
                cs.epoch.term,
                sql::tx::floor::recover(&shared.store),
            ),
            "/admin/backup" => store::backup::route_admin_backup(
                Some(&shared.store),
                method,
                &head,
                &token,
                &params_vec,
            ),
            "/admin/scrub" => store::backup::route_admin_scrub(
                Some(&shared.store),
                method,
                &head,
                &token,
                &params_vec,
            ),
            _ => ("404 Not Found", r#"{"ok":false,"error":"not found"}"#.to_string()),
        }
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
}

/// Normalize an HTTP endpoint string (strip `http://`, trailing slash) into `host:port`.
fn normalize_host_port(addr: &str) -> Result<String, String> {
    let trimmed = addr.trim();
    let no_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host_port = no_scheme.split('/').next().unwrap_or("").trim();
    if host_port.is_empty() || !host_port.contains(':') {
        return Err(format!("invalid HTTP address '{addr}': expected host:port"));
    }
    Ok(host_port.to_string())
}

/// Perform a minimal HTTP/1.1 GET request against an embedded RDB admin or apiserver
/// loopback/TCP endpoint and return `(status_code, body)`.
pub async fn http_get_json(
    addr: &str,
    path: &str,
    bearer_token: Option<&str>,
) -> Result<(u16, String), String> {
    let host_port = normalize_host_port(addr)?;
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&host_port))
        .await
        .map_err(|_| format!("connect {host_port}: timeout"))?
        .map_err(|e| format!("connect {host_port}: {e}"))?;

    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(tok) = bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write request to {host_port}: {e}"))?;

    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw))
        .await
        .map_err(|_| format!("read response from {host_port}: timeout"))?
        .map_err(|e| format!("read response from {host_port}: {e}"))?;

    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: missing header terminator".to_string())?;
    let header_str = String::from_utf8_lossy(&raw[..split]);
    let status_line = header_str.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;
    let body = String::from_utf8_lossy(&raw[split + 4..]).to_string();
    Ok((code, body))
}

/// Fetch `/admin/cluster/status` from an embedded RDB node's HTTP admin port.
pub async fn fetch_cluster_status(
    http_addr: &str,
    token: Option<&str>,
) -> Result<OrkvClusterStatus, String> {
    let (code, body) = http_get_json(http_addr, "/admin/cluster/status", token).await?;
    if code != 200 {
        return Err(format!("GET /admin/cluster/status returned HTTP {code}: {body}"));
    }
    serde_json::from_str(&body).map_err(|e| format!("decode cluster status json: {e}"))
}

/// Fetch `/admin/k3as/topology` from an embedded RDB node's HTTP admin port.
pub async fn fetch_topology(http_addr: &str, token: Option<&str>) -> Result<RdbTopology, String> {
    let (code, body) = http_get_json(http_addr, "/admin/k3as/topology", token).await?;
    if code != 200 {
        return Err(format!("GET /admin/k3as/topology returned HTTP {code}: {body}"));
    }
    serde_json::from_str(&body).map_err(|e| format!("decode topology json: {e}"))
}

/// Fetch `/healthz` and `/readyz` from an embedded RDB node's HTTP admin port.
pub async fn fetch_health(http_addr: &str) -> Result<HealthSnapshot, String> {
    let (h_code, h_body) = http_get_json(http_addr, "/healthz", None).await?;
    let (r_code, r_body) = http_get_json(http_addr, "/readyz", None).await?;
    let healthz = serde_json::from_str(&h_body)
        .unwrap_or_else(|_| serde_json::json!({ "raw": h_body.trim() }));
    let readyz = serde_json::from_str(&r_body)
        .unwrap_or_else(|_| serde_json::json!({ "raw": r_body.trim() }));
    Ok(HealthSnapshot {
        healthz_status: h_code,
        healthz,
        readyz_status: r_code,
        readyz,
    })
}
