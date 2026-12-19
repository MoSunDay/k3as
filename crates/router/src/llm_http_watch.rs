//! Remote HTTP LIST->WATCH reflector for `init-pro.io/v1 Llm` objects (TODO **05-2**).
//!
//! Enables `init-pro agent --llm-router-listen 0.0.0.0:8180` (e.g. on `node04`)
//! to mirror the cluster's Ready `Llm` routing table directly from the control
//! plane apiserver (`/apis/init-pro.io/v1/llms`) with zero extra crate dependencies.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use infra::Shutdown;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::llm_watch::{
    compile_llm_table, fold_llm_raw, parse_llm_endpoint, LlmMap, LlmRouteTable,
};

const LLMS_API_PATH: &str = "/apis/init-pro.io/v1/llms";
use crate::llm_external::{load_and_probe_external_peers, merge_external_peers};

const RECONNECT_DELAY: Duration = Duration::from_millis(500);
const EXTERNAL_PROBE_INTERVAL: Duration = Duration::from_secs(10);

fn parse_http_host_port(server_url: &str) -> Option<(String, u16)> {
    let rest = server_url
        .trim()
        .strip_prefix("http://")
        .unwrap_or(server_url.trim());
    let authority = rest.split('/').next()?;
    let (host, port_str) = authority.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host.to_string(), port))
}

fn build_get_head(host: &str, port: u16, path: &str, token: Option<&str>) -> String {
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(t) = token.filter(|s| !s.is_empty()) {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    req
}

async fn read_headers(
    reader: &mut BufReader<TcpStream>,
) -> Result<(u16, Option<usize>, bool), String> {
    let mut status_line = String::new();
    if reader
        .read_line(&mut status_line)
        .await
        .map_err(|e| format!("read status: {e}"))?
        == 0
    {
        return Err("EOF reading HTTP status".to_string());
    }
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed status line: {status_line:?}"))?;
    let mut content_len = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read header: {e}"))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse::<usize>().ok();
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    Ok((code, content_len, chunked))
}

async fn read_chunked_all(reader: &mut BufReader<TcpStream>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader
            .read_line(&mut size_line)
            .await
            .map_err(|e| format!("read chunk size: {e}"))?
            == 0
        {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let len =
            usize::from_str_radix(hex, 16).map_err(|e| format!("bad chunk size {hex:?}: {e}"))?;
        if len == 0 {
            break;
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|e| format!("read chunk body: {e}"))?;
        out.extend_from_slice(&buf);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf).await;
    }
    Ok(out)
}

async fn http_list_llms(
    host: &str,
    port: u16,
    token: Option<&str>,
) -> Result<(String, Vec<Value>), String> {
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("connect {host}:{port}: {e}"))?;
    stream
        .write_all(build_get_head(host, port, LLMS_API_PATH, token).as_bytes())
        .await
        .map_err(|e| format!("write list req: {e}"))?;
    let mut reader = BufReader::new(stream);
    let (code, clen, chunked) = read_headers(&mut reader).await?;
    if !(200..300).contains(&code) {
        return Err(format!("LIST {LLMS_API_PATH} HTTP {code}"));
    }
    let body = if chunked {
        read_chunked_all(&mut reader).await?
    } else if let Some(n) = clen {
        let mut b = vec![0u8; n];
        reader
            .read_exact(&mut b)
            .await
            .map_err(|e| format!("read list body: {e}"))?;
        b
    } else {
        let mut b = Vec::new();
        reader
            .read_to_end(&mut b)
            .await
            .map_err(|e| format!("read list eof: {e}"))?;
        b
    };
    let doc: Value = serde_json::from_slice(&body).map_err(|e| format!("parse list JSON: {e}"))?;
    let rv = doc
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let items = doc
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok((rv, items))
}

async fn read_next_watch_line(
    reader: &mut BufReader<TcpStream>,
    chunked: bool,
    buf: &mut String,
) -> Result<Option<String>, String> {
    loop {
        if let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim().to_string();
            buf.drain(..=pos);
            if !line.is_empty() {
                return Ok(Some(line));
            }
            continue;
        }
        if chunked {
            let mut size_line = String::new();
            if reader
                .read_line(&mut size_line)
                .await
                .map_err(|e| format!("watch chunk size: {e}"))?
                == 0
            {
                return Ok(None);
            }
            let hex = size_line.trim().split(';').next().unwrap_or("").trim();
            if hex.is_empty() {
                continue;
            }
            let len = usize::from_str_radix(hex, 16)
                .map_err(|e| format!("watch bad chunk {hex:?}: {e}"))?;
            if len == 0 {
                return Ok(None);
            }
            let mut chunk = vec![0u8; len];
            reader
                .read_exact(&mut chunk)
                .await
                .map_err(|e| format!("watch chunk body: {e}"))?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        } else {
            let mut line = String::new();
            if reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("watch line: {e}"))?
                == 0
            {
                return Ok(None);
            }
            buf.push_str(&line);
        }
    }
}

/// Spawn an HTTP LIST->WATCH reflector against `server_url` (`http://host:port`).
pub fn supervise_llm_http(
    server_url: String,
    token: Option<String>,
    shutdown: Shutdown,
) -> (watch::Receiver<Arc<LlmRouteTable>>, JoinHandle<()>) {
    let (tx, rx) = watch::channel(Arc::new(LlmRouteTable::default()));
    let state = Arc::new(Mutex::new(LlmMap::new()));
    let handle = tokio::spawn(async move {
        let Some((host, port)) = parse_http_host_port(&server_url) else {
            tracing::error!(target: "init-pro", %server_url, "llm_http_watch: invalid HTTP server URL");
            return;
        };
        loop {
            if shutdown.is_triggered() {
                return;
            }
            let (rv, items) = match tokio::select! {
                _ = shutdown.cancelled() => return,
                r = http_list_llms(&host, port, token.as_deref()) => r,
            } {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(target: "init-pro", error = %e, "llm_http_watch: LIST failed");
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(RECONNECT_DELAY) => continue,
                    }
                }
            };
            let ext_peers = tokio::task::spawn_blocking(load_and_probe_external_peers)
                .await
                .unwrap_or_default();
            {
                let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                map.clear();
                for item in items {
                    if let Some(v) = parse_llm_endpoint(&item) {
                        map.insert(v.key.clone(), v);
                    }
                }
                merge_external_peers(&mut map, &ext_peers);
                let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
            }
            let watch_path = if rv.is_empty() {
                format!("{LLMS_API_PATH}?watch=1")
            } else {
                format!("{LLMS_API_PATH}?watch=1&resourceVersion={rv}")
            };
            let Ok(mut stream) = TcpStream::connect((host.as_str(), port)).await else {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(RECONNECT_DELAY) => continue,
                }
            };
            if stream
                .write_all(build_get_head(&host, port, &watch_path, token.as_deref()).as_bytes())
                .await
                .is_err()
            {
                continue;
            }
            let mut reader = BufReader::new(stream);
            let Ok((code, _, chunked)) = read_headers(&mut reader).await else {
                continue;
            };
            if !(200..300).contains(&code) {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(RECONNECT_DELAY) => continue,
                }
            }
            let mut line_buf = String::new();
            let mut ext_tick = tokio::time::interval(EXTERNAL_PROBE_INTERVAL);
            ext_tick.tick().await;
            loop {
                let line = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = ext_tick.tick() => {
                        let ext = tokio::task::spawn_blocking(load_and_probe_external_peers)
                            .await
                            .unwrap_or_default();
                        let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                        merge_external_peers(&mut map, &ext);
                        let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                        continue;
                    }
                    r = read_next_watch_line(&mut reader, chunked, &mut line_buf) => match r {
                        Ok(Some(l)) => l,
                        _ => break,
                    }
                };
                if let Ok(ev) = serde_json::from_str::<Value>(&line) {
                    let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
                    if let Some(obj) = ev.get("object") {
                        let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                        fold_llm_raw(&mut map, ty, obj);
                        let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                    }
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            }
        }
    });
    (rx, handle)
}
