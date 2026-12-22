//! Remote HTTP LIST->WATCH reflector for `init-pro.io/v1 Llm` objects (TODO **05-2** / **04-3**).
//!
//! Enables `init-pro agent --llm-router-listen 0.0.0.0:8180` (e.g. on `node04`)
//! to mirror the cluster's Ready `Llm` routing table directly from the control
//! plane apiserver (`/apis/init-pro.io/v1/llms`) with bounded timeouts,
//! 32 MiB LIST body cap, byte-buffered UTF-8-safe chunked watch line framing,
//! and exponential reconnect backoff.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use infra::Shutdown;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::llm_external::{load_and_probe_external_peers_opt, merge_external_peers};
use crate::llm_watch::{
    compile_llm_table, fold_llm_raw, parse_llm_endpoint, LlmMap, LlmRouteTable,
};

const LLMS_API_PATH: &str = "/apis/init-pro.io/v1/llms";
const EXTERNAL_PROBE_INTERVAL: Duration = Duration::from_secs(10);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const WATCH_HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const WATCH_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

const MAX_LIST_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_WATCH_LINE_BYTES: usize = 8 * 1024 * 1024;

const RECONNECT_MIN: Duration = Duration::from_millis(200);
const RECONNECT_MAX: Duration = Duration::from_secs(10);
const HEALTHY_WATCH_RESET: Duration = Duration::from_secs(30);

/// Pure exponential reconnect backoff (`200ms -> 400ms -> ... -> 10s`).
fn reconnect_backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(6);
    RECONNECT_MIN
        .saturating_mul(1u32 << shift)
        .min(RECONNECT_MAX)
}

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

async fn read_headers<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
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

async fn read_chunked_all<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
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
        if out.len().saturating_add(len) > max_bytes {
            return Err(format!("LIST chunked body exceeds {max_bytes} byte cap"));
        }
        let start = out.len();
        out.resize(start + len, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .map_err(|e| format!("read chunk body: {e}"))?;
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
    http_list_llms_with_timeouts(host, port, token, CONNECT_TIMEOUT, LIST_TIMEOUT).await
}

async fn http_list_llms_with_timeouts(
    host: &str,
    port: u16,
    token: Option<&str>,
    connect_timeout: Duration,
    list_timeout: Duration,
) -> Result<(String, Vec<Value>), String> {
    let mut stream = tokio::time::timeout(connect_timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| format!("connect {host}:{port} timed out"))?
        .map_err(|e| format!("connect {host}:{port}: {e}"))?;
    let head = build_get_head(host, port, LLMS_API_PATH, token);
    let body = tokio::time::timeout(list_timeout, async {
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(|e| format!("write list req: {e}"))?;
        let mut reader = BufReader::new(stream);
        let (code, clen, chunked) = read_headers(&mut reader).await?;
        if !(200..300).contains(&code) {
            return Err(format!("LIST {LLMS_API_PATH} HTTP {code}"));
        }
        if chunked {
            read_chunked_all(&mut reader, MAX_LIST_BODY_BYTES).await
        } else if let Some(n) = clen {
            if n > MAX_LIST_BODY_BYTES {
                return Err(format!(
                    "LIST body content-length {n} exceeds {MAX_LIST_BODY_BYTES} byte cap"
                ));
            }
            let mut b = vec![0u8; n];
            reader
                .read_exact(&mut b)
                .await
                .map_err(|e| format!("read list body: {e}"))?;
            Ok(b)
        } else {
            let mut b = Vec::new();
            let mut limited = reader.take((MAX_LIST_BODY_BYTES + 1) as u64);
            limited
                .read_to_end(&mut b)
                .await
                .map_err(|e| format!("read list eof: {e}"))?;
            if b.len() > MAX_LIST_BODY_BYTES {
                return Err(format!("LIST body exceeds {MAX_LIST_BODY_BYTES} byte cap"));
            }
            Ok(b)
        }
    })
    .await
    .map_err(|_| format!("LIST {LLMS_API_PATH} timed out"))??;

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

/// Read the next newline-delimited JSON event from a chunked or raw HTTP watch
/// stream using a raw byte buffer (`Vec<u8>`) so multi-byte UTF-8 characters
/// split across chunk boundaries are never corrupted.
async fn read_next_watch_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    chunked: bool,
    buf: &mut Vec<u8>,
) -> Result<Option<String>, String> {
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let raw_line: Vec<u8> = buf.drain(..=pos).collect();
            let trimmed = String::from_utf8_lossy(&raw_line).trim().to_string();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed));
            }
            continue;
        }
        if buf.len() > MAX_WATCH_LINE_BYTES {
            return Err(format!(
                "watch line exceeds {MAX_WATCH_LINE_BYTES} byte cap"
            ));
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
            if buf.len().saturating_add(len) > MAX_WATCH_LINE_BYTES {
                return Err(format!(
                    "watch chunk exceeds {MAX_WATCH_LINE_BYTES} byte cap"
                ));
            }
            let start = buf.len();
            buf.resize(start + len, 0);
            reader
                .read_exact(&mut buf[start..])
                .await
                .map_err(|e| format!("watch chunk body: {e}"))?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        } else {
            let mut raw = Vec::new();
            if reader
                .read_until(b'\n', &mut raw)
                .await
                .map_err(|e| format!("watch line: {e}"))?
                == 0
            {
                return Ok(None);
            }
            if buf.len().saturating_add(raw.len()) > MAX_WATCH_LINE_BYTES {
                return Err(format!(
                    "watch line exceeds {MAX_WATCH_LINE_BYTES} byte cap"
                ));
            }
            buf.extend_from_slice(&raw);
        }
    }
}

/// Spawn an HTTP LIST->WATCH reflector against `server_url` (`http://host:port`).
/// Does NOT implicitly read host `/etc/k3as/llm-external-peers.json`; CLI
/// production callers opt in via [`supervise_llm_http_with_host_peers`].
pub fn supervise_llm_http(
    server_url: String,
    token: Option<String>,
    shutdown: Shutdown,
) -> (watch::Receiver<Arc<LlmRouteTable>>, JoinHandle<()>) {
    supervise_llm_http_with_host_peers(server_url, token, false, shutdown)
}

/// Same as [`supervise_llm_http`], with explicit opt-in for loading
/// `/etc/k3as/llm-external-peers.json`.
pub fn supervise_llm_http_with_host_peers(
    server_url: String,
    token: Option<String>,
    load_default_host_file: bool,
    shutdown: Shutdown,
) -> (watch::Receiver<Arc<LlmRouteTable>>, JoinHandle<()>) {
    let (tx, rx) = watch::channel(Arc::new(LlmRouteTable::default()));
    let state = Arc::new(Mutex::new(LlmMap::new()));
    let handle = tokio::spawn(async move {
        let Some((host, port)) = parse_http_host_port(&server_url) else {
            tracing::error!(target: "init-pro", %server_url, "llm_http_watch: invalid HTTP server URL");
            return;
        };
        let mut failures: u32 = 0;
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
                    failures = failures.saturating_add(1);
                    let delay = reconnect_backoff(failures);
                    tracing::warn!(target: "init-pro", error = %e, delay_ms = delay.as_millis() as u64, "llm_http_watch: LIST failed");
                    if sleep_or_shutdown(&shutdown, delay).await {
                        return;
                    }
                    continue;
                }
            };
            let ext_peers = tokio::task::spawn_blocking(move || {
                load_and_probe_external_peers_opt(load_default_host_file)
            })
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
                format!("{LLMS_API_PATH}?watch=true")
            } else {
                format!("{LLMS_API_PATH}?watch=true&resourceVersion={rv}")
            };
            let mut stream = match tokio::select! {
                _ = shutdown.cancelled() => return,
                r = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port))) => r,
            } {
                Ok(Ok(s)) => s,
                _ => {
                    failures = failures.saturating_add(1);
                    if sleep_or_shutdown(&shutdown, reconnect_backoff(failures)).await {
                        return;
                    }
                    continue;
                }
            };
            let head = build_get_head(&host, port, &watch_path, token.as_deref());
            let watch_open = tokio::time::timeout(WATCH_HEADER_TIMEOUT, async {
                stream
                    .write_all(head.as_bytes())
                    .await
                    .map_err(|e| format!("write watch req: {e}"))?;
                let mut reader = BufReader::new(stream);
                let (code, _, chunked) = read_headers(&mut reader).await?;
                Ok::<_, String>((reader, code, chunked))
            })
            .await;
            let (mut reader, code, chunked) = match watch_open {
                Ok(Ok(v)) => v,
                _ => {
                    failures = failures.saturating_add(1);
                    if sleep_or_shutdown(&shutdown, reconnect_backoff(failures)).await {
                        return;
                    }
                    continue;
                }
            };
            if !(200..300).contains(&code) {
                failures = failures.saturating_add(1);
                if sleep_or_shutdown(&shutdown, reconnect_backoff(failures)).await {
                    return;
                }
                continue;
            }
            let watch_started = Instant::now();
            let mut line_buf: Vec<u8> = Vec::new();
            let mut ext_tick = tokio::time::interval(EXTERNAL_PROBE_INTERVAL);
            ext_tick.tick().await;
            loop {
                let line = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = ext_tick.tick() => {
                        let ext = tokio::task::spawn_blocking(move || load_and_probe_external_peers_opt(load_default_host_file))
                            .await
                            .unwrap_or_default();
                        let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                        merge_external_peers(&mut map, &ext);
                        let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                        continue;
                    }
                    r = tokio::time::timeout(WATCH_IDLE_TIMEOUT, read_next_watch_line(&mut reader, chunked, &mut line_buf)) => match r {
                        Ok(Ok(Some(l))) => l,
                        _ => break,
                    }
                };
                failures = 0;
                if let Ok(ev) = serde_json::from_str::<Value>(&line) {
                    let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
                    if let Some(obj) = ev.get("object") {
                        let mut map = state.lock().unwrap_or_else(|e| e.into_inner());
                        fold_llm_raw(&mut map, ty, obj);
                        let _ = tx.send_replace(Arc::new(compile_llm_table(&map)));
                    }
                }
            }
            if watch_started.elapsed() >= HEALTHY_WATCH_RESET {
                failures = 0;
            } else {
                failures = failures.saturating_add(1);
            }
            if sleep_or_shutdown(&shutdown, reconnect_backoff(failures)).await {
                return;
            }
        }
    });
    (rx, handle)
}

async fn sleep_or_shutdown(shutdown: &Shutdown, delay: Duration) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn chunked_watch_reassembles_multibyte_utf8_across_chunk_boundaries() {
        // Split a 3-byte Chinese UTF-8 character (`通` = E9 80 9A) across two HTTP chunks.
        let event = "{\"type\":\"ADDED\",\"object\":{\"note\":\"通义千问中文模型\"}}\n";
        let bytes = event.as_bytes();
        let split_at = event.find("通").unwrap() + 1; // mid-character!
        let c1 = &bytes[..split_at];
        let c2 = &bytes[split_at..];

        let mut wire = Vec::new();
        wire.extend_from_slice(format!("{:x}\r\n", c1.len()).as_bytes());
        wire.extend_from_slice(c1);
        wire.extend_from_slice(b"\r\n");
        wire.extend_from_slice(format!("{:x}\r\n", c2.len()).as_bytes());
        wire.extend_from_slice(c2);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");

        let mut reader = BufReader::new(std::io::Cursor::new(wire));
        let mut buf = Vec::new();
        let line = read_next_watch_line(&mut reader, true, &mut buf)
            .await
            .unwrap()
            .expect("expected decoded watch event");
        assert!(
            !line.contains('\u{FFFD}'),
            "must not corrupt split UTF-8: {line}"
        );
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["object"]["note"], "通义千问中文模型");
    }

    #[tokio::test]
    async fn http_list_times_out_on_silent_tcp_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _accept = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let t0 = Instant::now();
        let err = http_list_llms_with_timeouts(
            "127.0.0.1",
            addr.port(),
            None,
            Duration::from_secs(1),
            Duration::from_millis(120),
        )
        .await
        .expect_err("silent peer must time out");
        assert!(err.contains("timed out"), "got: {err}");
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn http_list_rejects_oversized_content_length_and_backoff_curves() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n")
                .await;
        });

        let err = http_list_llms_with_timeouts(
            "127.0.0.1",
            addr.port(),
            None,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .await
        .expect_err("oversized content-length must be rejected");
        assert!(err.contains("exceeds"), "got: {err}");

        assert_eq!(reconnect_backoff(1), Duration::from_millis(200));
        assert_eq!(reconnect_backoff(2), Duration::from_millis(400));
        assert_eq!(reconnect_backoff(10), RECONNECT_MAX);
    }
}
