//! Embedded HTTP/1.1 Keep-Alive admin plane (`/healthz`, `/readyz`,
//! `/admin/cluster/*`, `/admin/k3as/topology`) and lightweight async HTTP client
//! with chunked decoding and single-connection Keep-Alive reuse for `init-pro rdb`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use infra::Shutdown;
use rdb::cluster_port::{http_admin, orkv_cluster_status, OrkvClusterStatus, OrkvNativeCluster};
use rdb::store::backup::verify_admin_token;
use rdb::{sql, state, store};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::config::RdbTopology;

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_KEEPALIVE_REQS: usize = 128;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Combined health & readiness payload returned by [`fetch_health`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub healthz_status: u16,
    pub healthz: serde_json::Value,
    pub readyz_status: u16,
    pub readyz: serde_json::Value,
}

/// Bind the HTTP admin listener synchronously so the actual port is known up front,
/// then spawn the Keep-Alive accept loop honoring `shutdown`.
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
                    let _ = sock.set_nodelay(true);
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

async fn read_http_head(sock: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos + 4]).to_string();
            buf.drain(..pos + 4);
            return Some(head);
        }
        if buf.len() >= MAX_HEAD_BYTES {
            return None;
        }
        let mut chunk = [0u8; 4096];
        let n = match tokio::time::timeout(IO_TIMEOUT, sock.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return None,
        };
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn wants_close(head: &str) -> bool {
    let mut is_http10 = false;
    if let Some(first) = head.lines().next() {
        is_http10 = first.ends_with("HTTP/1.0");
    }
    let mut saw_keep_alive = false;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("connection") {
                let lv = v.to_ascii_lowercase();
                if lv.contains("close") {
                    return true;
                }
                if lv.contains("keep-alive") {
                    saw_keep_alive = true;
                }
            }
        }
    }
    is_http10 && !saw_keep_alive
}

fn dispatch_admin_request(
    shared: &Arc<state::Shared>,
    cluster: &Arc<OrkvNativeCluster>,
    topology_cache: &Arc<RwLock<Option<RdbTopology>>>,
    token: &str,
    head: &str,
) -> (&'static str, String) {
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let params_vec = rdb::rpc_util::parse_query(qs);
    let params_map: HashMap<String, String> = params_vec.iter().cloned().collect();

    if path == "/admin/k3as/topology" {
        if method != "GET" {
            return (
                "405 Method Not Allowed",
                r#"{"ok":false,"error":"GET required"}"#.to_string(),
            );
        }
        if !token.is_empty() && !verify_admin_token(head, token, &params_map) {
            return (
                "401 Unauthorized",
                r#"{"ok":false,"error":"unauthorized"}"#.to_string(),
            );
        }
        let snap = topology_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        return match snap {
            Some(t) => (
                "200 OK",
                serde_json::to_string(&t).unwrap_or_else(|_| "{}".to_string()),
            ),
            None => (
                "200 OK",
                r#"{"cluster_id":1,"version":0,"leader_id":0,"next_node_id":1,"nodes":[]}"#
                    .to_string(),
            ),
        };
    }

    if let Some(resp) =
        http_admin::route_cluster_admin(shared, cluster, path, method, head, token, &params_map)
    {
        return resp;
    }

    let cs = orkv_cluster_status(cluster);
    match path {
        "/healthz" => store::backup::route_healthz(true, "orkv", "orkv_native_cluster"),
        "/readyz" => store::backup::route_readyz(
            Some(&shared.store),
            "orkv",
            "orkv_native_cluster",
            cs.epoch.term,
            sql::tx::floor::recover(&shared.store),
        ),
        "/admin/backup" => {
            store::backup::route_admin_backup(Some(&shared.store), method, head, token, &params_vec)
        }
        "/admin/scrub" => {
            store::backup::route_admin_scrub(Some(&shared.store), method, head, token, &params_vec)
        }
        _ => (
            "404 Not Found",
            r#"{"ok":false,"error":"not found"}"#.to_string(),
        ),
    }
}

async fn handle_admin_conn(
    mut sock: TcpStream,
    shared: Arc<state::Shared>,
    cluster: Arc<OrkvNativeCluster>,
    topology_cache: Arc<RwLock<Option<RdbTopology>>>,
    token: String,
) {
    let mut buf = Vec::with_capacity(4096);
    for req_idx in 0..MAX_KEEPALIVE_REQS {
        let Some(head) = read_http_head(&mut sock, &mut buf).await else {
            break;
        };
        let close = wants_close(&head) || req_idx + 1 >= MAX_KEEPALIVE_REQS;
        let (status, body) =
            dispatch_admin_request(&shared, &cluster, &topology_cache, &token, &head);
        let conn_hdr = if close { "close" } else { "keep-alive" };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n{body}",
            body.len()
        );
        if sock.write_all(resp.as_bytes()).await.is_err() || close {
            break;
        }
    }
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

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body.
pub fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    loop {
        let rel_end = raw[idx..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked body: missing size CRLF".to_string())?;
        let size_line = String::from_utf8_lossy(&raw[idx..idx + rel_end]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid chunk size '{hex_part}'"))?;
        idx += rel_end + 2;
        if sz == 0 {
            return Ok(out);
        }
        if idx + sz + 2 > raw.len() {
            return Err("truncated chunked body".to_string());
        }
        out.extend_from_slice(&raw[idx..idx + sz]);
        idx += sz + 2;
    }
}

async fn read_one_response(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<(u16, String), String> {
    let split = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let mut tmp = [0u8; 4096];
        let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
            .await
            .map_err(|_| "read HTTP response header: timeout".to_string())?
            .map_err(|e| format!("read HTTP response header: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF before HTTP response header".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let header_str = String::from_utf8_lossy(&buf[..split]).to_string();
    let status_line = header_str.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;
    let mut content_len: Option<usize> = None;
    let mut is_chunked = false;
    for line in header_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    buf.drain(..split + 4);
    if let Some(len) = content_len {
        while buf.len() < len {
            let mut tmp = [0u8; 4096];
            let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| "read HTTP response body: timeout".to_string())?
                .map_err(|e| format!("read HTTP response body: {e}"))?;
            if n == 0 {
                return Err("truncated HTTP body".to_string());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[..len]).to_string();
        buf.drain(..len);
        return Ok((code, body));
    }
    // Fallback: read until EOF (handles chunked or close-delimited responses).
    let mut rest = Vec::new();
    tokio::time::timeout(IO_TIMEOUT, stream.read_to_end(&mut rest))
        .await
        .map_err(|_| "read HTTP response EOF: timeout".to_string())?
        .map_err(|e| format!("read HTTP response EOF: {e}"))?;
    buf.extend_from_slice(&rest);
    let raw_body = std::mem::take(buf);
    let decoded = if is_chunked {
        decode_chunked_body(&raw_body)?
    } else {
        raw_body
    };
    Ok((code, String::from_utf8_lossy(&decoded).to_string()))
}

/// Execute multiple HTTP GET requests over ONE reused Keep-Alive TCP connection.
pub async fn http_get_batch_keepalive(
    addr: &str,
    paths: &[&str],
    bearer_token: Option<&str>,
) -> Result<Vec<(u16, String)>, String> {
    let host_port = normalize_host_port(addr)?;
    let mut stream = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(&host_port))
        .await
        .map_err(|_| format!("connect {host_port}: timeout"))?
        .map_err(|e| format!("connect {host_port}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let mut req_buf = String::with_capacity(paths.len() * 128);
    let tok_opt = bearer_token.map(str::trim).filter(|t| !t.is_empty());
    for (idx, path) in paths.iter().enumerate() {
        let conn = if idx + 1 == paths.len() {
            "close"
        } else {
            "keep-alive"
        };
        req_buf.push_str(&format!(
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: {conn}\r\n"
        ));
        if let Some(tok) = tok_opt {
            req_buf.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        req_buf.push_str("\r\n");
    }
    stream
        .write_all(req_buf.as_bytes())
        .await
        .map_err(|e| format!("write pipelined requests to {host_port}: {e}"))?;
    let mut buf = Vec::with_capacity(4096);
    let mut out = Vec::with_capacity(paths.len());
    for _ in 0..paths.len() {
        out.push(read_one_response(&mut stream, &mut buf).await?);
    }
    Ok(out)
}

/// Perform a single HTTP/1.1 GET request against an embedded RDB admin endpoint.
pub async fn http_get_json(
    addr: &str,
    path: &str,
    bearer_token: Option<&str>,
) -> Result<(u16, String), String> {
    let mut res = http_get_batch_keepalive(addr, &[path], bearer_token).await?;
    Ok(res.remove(0))
}

/// Fetch `/admin/cluster/status` from an embedded RDB node's HTTP admin port.
pub async fn fetch_cluster_status(
    http_addr: &str,
    token: Option<&str>,
) -> Result<OrkvClusterStatus, String> {
    let (code, body) = http_get_json(http_addr, "/admin/cluster/status", token).await?;
    if code != 200 {
        return Err(format!(
            "GET /admin/cluster/status returned HTTP {code}: {body}"
        ));
    }
    serde_json::from_str(&body).map_err(|e| format!("decode cluster status json: {e}"))
}

/// Fetch `/admin/k3as/topology` from an embedded RDB node's HTTP admin port.
pub async fn fetch_topology(http_addr: &str, token: Option<&str>) -> Result<RdbTopology, String> {
    let (code, body) = http_get_json(http_addr, "/admin/k3as/topology", token).await?;
    if code != 200 {
        return Err(format!(
            "GET /admin/k3as/topology returned HTTP {code}: {body}"
        ));
    }
    serde_json::from_str(&body).map_err(|e| format!("decode topology json: {e}"))
}

/// Fetch `/healthz` and `/readyz` over a single reused Keep-Alive TCP connection.
pub async fn fetch_health(http_addr: &str) -> Result<HealthSnapshot, String> {
    let mut batch = http_get_batch_keepalive(http_addr, &["/healthz", "/readyz"], None).await?;
    let (r_code, r_body) = batch.remove(1);
    let (h_code, h_body) = batch.remove(0);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_http_chunked_transfer_encoding() {
        let wire = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked_body(wire).unwrap(), b"hello world");
    }

    #[test]
    fn detects_keepalive_vs_close_headers() {
        assert!(!wants_close("GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(wants_close(
            "GET /healthz HTTP/1.1\r\nConnection: close\r\n\r\n"
        ));
        assert!(wants_close("GET /healthz HTTP/1.0\r\nHost: x\r\n\r\n"));
        assert!(!wants_close(
            "GET /healthz HTTP/1.0\r\nConnection: keep-alive\r\n\r\n"
        ));
    }
}
