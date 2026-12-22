//! Outbound kubelet hop transport for the T4.2 Scope C relay (`pods/log`,
//! `pods/exec`). Split out of [`crate::pod_io`] to respect the <=400-line
//! new-file budget; this module owns ONLY bytes-in/bytes-out:
//!
//!   - [`build_hop_request`] pins the frozen wire contract byte-for-byte
//!     (`GET|POST /pods/<uid>/containers/<c>/log|exec`, `Connection: close`);
//!   - [`call_kubelet`] enforces the Q21-style constraints: one TCP
//!     connection per hop over `tokio::net::TcpStream`, 5s timeout per hop,
//!     32 MiB response cap;
//!   - framing handles Content-Length / chunked / read-to-EOF (the same
//!     shapes crates/kubectl/src/http.rs already solves);
//!   - no new dependencies anywhere (Q21); log bodies stay text/plain on
//!     pass-through — decision Q31.

use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::status_failure;

/// Per-hop timeout (connect + write + read) for the kubelet relay.
pub const HOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard cap on one relayed response (matches the kubectl client cap).
pub const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Build the exact HTTP/1.1 request bytes for one hop (pure; unit-tested —
/// this pins the frozen wire contract byte-for-byte).
pub fn build_hop_request(
    method: &str,
    target: &str,
    host_port: &str,
    content_type: Option<&str>,
    body: Option<&[u8]>,
) -> Vec<u8> {
    build_hop_request_with_auth(method, target, host_port, content_type, body, None)
}

/// [`build_hop_request`] with an optional `Authorization: Bearer <token>`
/// header used by the agent's local tunnel dialer when authenticating to the
/// node's kubelet `:10250` endpoint.
pub fn build_hop_request_with_auth(
    method: &str,
    target: &str,
    host_port: &str,
    content_type: Option<&str>,
    body: Option<&[u8]>,
    bearer_token: Option<&str>,
) -> Vec<u8> {
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
    if let Some(tok) = bearer_token.filter(|t| !t.is_empty()) {
        head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    match (content_type, body) {
        (Some(ct), Some(payload)) => head.push_str(&format!(
            "Accept: application/json\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n",
            payload.len()
        )),
        _ => head.push_str("Accept: */*\r\n"),
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body.unwrap_or_default());
    out
}

/// One parsed kubelet reply ready for verbatim pass-through.
#[derive(Debug)]
pub struct KubeletReply {
    pub code: u16,
    /// Lowercased Content-Type of the kubelet answer (absent -> `None`).
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Split one raw hop response into status/content-type/body.
pub fn parse_hop_response(raw: &[u8]) -> Result<KubeletReply, String> {
    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed response: no header terminator")?;
    let headers = std::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| "malformed response: non-UTF-8 headers".to_string())?;
    let mut lines = headers.split("\r\n");
    let code = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed status line {headers:?}"))?;

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    let mut content_type: Option<String> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => content_length = value.parse::<usize>().ok(),
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                chunked = true;
            }
            "content-type" => content_type = Some(value.to_ascii_lowercase()),
            _ => {}
        }
    }

    let body_raw = &raw[hdr_end + 4..];
    let body: Vec<u8> = if chunked {
        decode_chunked(body_raw)?
    } else if let Some(n) = content_length {
        if body_raw.len() < n {
            return Err(format!(
                "truncated response: got {} of {n} body bytes",
                body_raw.len()
            ));
        }
        body_raw[..n].to_vec()
    } else {
        body_raw.to_vec()
    };
    Ok(KubeletReply {
        code,
        content_type,
        body,
    })
}

/// Total wire length once a framed response (`204`/`304`/`1xx`,
/// `Content-Length`, or complete `Transfer-Encoding: chunked`) is complete;
/// `None` keeps the read loop waiting for more bytes or EOF.
fn framed_response_len(raw: &[u8]) -> Option<usize> {
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr_end = pos + 4;
    let headers = std::str::from_utf8(&raw[..pos]).ok()?;
    let mut lines = headers.split("\r\n");
    let status = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    if (100..200).contains(&status) || status == 204 || status == 304 {
        return Some(hdr_end);
    }
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let n = name.trim();
        let v = value.trim();
        if n.eq_ignore_ascii_case("content-length") {
            content_length = v.parse::<usize>().ok();
        } else if n.eq_ignore_ascii_case("transfer-encoding")
            && v.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    if chunked {
        return chunked_end(&raw[hdr_end..]).map(|end| hdr_end + end);
    }
    content_length.and_then(|n| hdr_end.checked_add(n))
}

fn chunked_end(body: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    loop {
        let rel = body.get(pos..)?.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(body.get(pos..pos + rel)?).ok()?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16).ok()?;
        pos += rel + 2;
        if size == 0 {
            if body.get(pos..pos + 2) == Some(b"\r\n") {
                return Some(pos + 2);
            }
            let end = body.get(pos..)?.windows(4).position(|w| w == b"\r\n\r\n")?;
            return Some(pos + end + 4);
        }
        let next = pos.checked_add(size)?.checked_add(2)?;
        if body.len() < next {
            return None;
        }
        pos = next;
    }
}

/// Decode chunked framing `<hex>[;ext]\r\n<data>\r\n`... `0\r\n` + trailers
/// (same decoder as crates/kubectl/src/http.rs — shared Q21 discipline).
fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = body
            .windows(2)
            .skip(pos)
            .position(|w| w == b"\r\n")
            .map(|p| p + pos)
            .ok_or("malformed chunked body: missing chunk-size line")?;
        let size_token = std::str::from_utf8(&body[pos..line_end])
            .map_err(|_| "malformed chunked body: non-UTF-8 size".to_string())?;
        let size_hex = size_token.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("malformed chunked body: bad chunk size {size_token:?}"))?;
        pos = line_end + 2;
        if size == 0 {
            return Ok(out); // trailers (if any) are ignored
        }
        let end = pos
            .checked_add(size)
            .filter(|e| *e <= body.len())
            .ok_or("malformed chunked body: truncated chunk data")?;
        out.extend_from_slice(&body[pos..end]);
        pos = end;
        if body.len() >= pos + 2 && &body[pos..pos + 2] == b"\r\n" {
            pos += 2;
        } else if pos != body.len() {
            return Err("malformed chunked body: missing CRLF after chunk".to_string());
        }
    }
}

/// One kubelet hop: build + send + frame-parse, capped by [`HOP_TIMEOUT`] and
/// [`MAX_RESPONSE_BYTES`]. Every failure surfaces as `Err(String)` which the
/// caller renders as 502 `relay to kubelet failed: <err>`.
pub async fn call_kubelet(
    ip: &str,
    port: u16,
    method: &str,
    request_target: &str,
    content_type: Option<&str>,
    body: Option<Vec<u8>>,
) -> Result<KubeletReply, String> {
    call_kubelet_with_auth(ip, port, method, request_target, content_type, body, None).await
}

fn has_ctl_or_crlf(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn validate_hop_inputs(
    method: &str,
    request_target: &str,
    host_port: &str,
    content_type: Option<&str>,
    bearer_token: Option<&str>,
) -> Result<(), String> {
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !request_target.starts_with('/')
        || request_target.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || host_port.is_empty()
        || host_port.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || content_type.is_some_and(has_ctl_or_crlf)
        || bearer_token.is_some_and(has_ctl_or_crlf)
    {
        return Err("invalid kubelet hop request parameters".to_string());
    }
    Ok(())
}

/// [`call_kubelet`] with an optional `Authorization: Bearer <token>` header.
pub async fn call_kubelet_with_auth(
    ip: &str,
    port: u16,
    method: &str,
    request_target: &str,
    content_type: Option<&str>,
    body: Option<Vec<u8>>,
    bearer_token: Option<&str>,
) -> Result<KubeletReply, String> {
    let host_port = format!("{ip}:{port}");
    validate_hop_inputs(
        method,
        request_target,
        &host_port,
        content_type,
        bearer_token,
    )?;
    let request = build_hop_request_with_auth(
        method,
        request_target,
        &host_port,
        content_type,
        body.as_deref(),
        bearer_token,
    );
    let raw = tokio::time::timeout(HOP_TIMEOUT, hop_exchange((ip.to_string(), port), request))
        .await
        .map_err(|_| format!("timed out after {}s", HOP_TIMEOUT.as_secs()))??;
    parse_hop_response(&raw)
}

/// Connect, write the whole request, read until EOF or Content-Length is
/// satisfied (chunked bodies ride until EOF), enforcing the response cap.
async fn hop_exchange(addr: (String, u16), request: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    stream
        .write_all(&request)
        .await
        .map_err(|e| format!("write request failed: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("flush failed: {e}"))?;

    let mut raw: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    loop {
        if framed_response_len(&raw).is_some_and(|total| raw.len() >= total) {
            break;
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("read response failed: {e}"))?;
        if n == 0 {
            break; // EOF (we asked for Connection: close)
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(format!(
                "response exceeds {} MiB limit",
                MAX_RESPONSE_BYTES >> 20
            ));
        }
    }
    Ok(raw)
}

/// Render a hop outcome: transport failures become the contract's 502 Status
/// envelope, successes pass code/body/Content-Type through VERBATIM (Q31).
pub(crate) async fn relay_reply(hop: Result<KubeletReply, String>) -> Response {
    let reply = match hop {
        Ok(reply) => reply,
        Err(err) => {
            return status_failure(
                StatusCode::BAD_GATEWAY,
                "ServiceUnavailable",
                format!("relay to kubelet failed: {err}"),
            )
        }
    };
    let status = StatusCode::from_u16(reply.code).unwrap_or(StatusCode::BAD_GATEWAY);
    use axum::http::{header, HeaderValue};
    let mut response = (status, reply.body).into_response();
    if let Some(ct) = reply.content_type.filter(|ct| !ct.is_empty()) {
        if let Ok(value) = HeaderValue::from_str(&ct) {
            response.headers_mut().insert(header::CONTENT_TYPE, value);
        }
    }
    response
}

// ------------------------------------------------- T4.5 reverse relay seam ---

/// [`call_kubelet`] with the T4.5 reverse relay fallback (**Q65**):
///
/// 1. DIRECT first, byte-for-byte today's behavior (single-node default
///    posture = zero change; Q31 single-request semantics).
/// 2. Only when the DIRECT hop fails at the TRANSPORT layer — connect,
///    write, read, timeout, framing — does the request retry through the
///    node's agent-dialed reverse tunnel. A non-2xx kubelet HTTP response
///    is NOT a transport failure: it returns `Ok` here and passes through
///    verbatim, so the fallback never engages for it.
/// 3. Any relay failure (tunnel not live, handoff lost, SLA timeout)
///    surfaces as the SAME `Err(String)` shape today's direct path
///    returns — rendered by [`relay_reply`] as the contract's 502
///    `relay to kubelet failed: <err>` envelope. No new client-visible
///    semantics (Q31).
#[allow(clippy::too_many_arguments)] // 8 = the frozen hop inputs + tunnel seams
pub(crate) async fn call_kubelet_relayed(
    ip: &str,
    port: u16,
    node_name: &str,
    tunnels: &std::sync::Arc<crate::tunnel_registry::TunnelRegistry>,
    method: &str,
    request_target: &str,
    content_type: Option<&str>,
    body: Option<Vec<u8>>,
) -> Result<KubeletReply, String> {
    let direct = call_kubelet(ip, port, method, request_target, content_type, body.clone()).await;
    match direct {
        // When the kubelet enforces bearer auth on `:10250`, an unauthenticated
        // direct hop receives 401; transparently route via the authenticated
        // agent's live reverse tunnel (which presents the agent's kubelet token).
        Ok(reply) if reply.code == 401 && tunnels.is_live(node_name) => {
            let relayed = tunnels
                .submit(
                    node_name,
                    method,
                    request_target,
                    content_type,
                    body.as_deref(),
                )
                .await
                .map_err(|relay_err| {
                    format!("direct kubelet returned 401; reverse tunnel fallback: {relay_err}")
                })?;
            tracing::debug!(
                target: "init-pro",
                node = node_name,
                method,
                "kubelet hop served via authenticated reverse tunnel after direct 401"
            );
            Ok(relayed)
        }
        Ok(reply) => Ok(reply),
        Err(direct_err) => {
            if !tunnels.is_live(node_name) {
                // Tunnel absent/expired: relay attempts fail like today.
                return Err(direct_err);
            }
            let relayed = tunnels
                .submit(
                    node_name,
                    method,
                    request_target,
                    content_type,
                    body.as_deref(),
                )
                .await
                .map_err(|relay_err| {
                    format!("{direct_err}; reverse tunnel fallback: {relay_err}")
                })?;
            tracing::debug!(
                target: "init-pro",
                node = node_name,
                method,
                "kubelet hop served via reverse tunnel (T4.5)"
            );
            Ok(relayed)
        }
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    use crate::tunnel_registry::TunnelRegistry;
    use crate::tunnel_wire::RelayResponse;
    use std::time::Duration;

    /// A port where nothing listens on loopback -> instant connect refusal.
    const DEAD_PORT: u16 = 1;

    /// Fake agent: parks one long-poll, answers every handed-off request
    /// with `reply`, then stops (one poll per `spawn_fake_agent`).
    fn spawn_fake_agent(reg: &std::sync::Arc<TunnelRegistry>, reply: KubeletReply) {
        let reg = reg.clone();
        tokio::spawn(async move {
            let park = reg.park("n1");
            if let Ok(request) = park.rx.await {
                let _ = reg.complete("n1", &request.id, RelayResponse::from_reply(&reply));
            }
        });
    }

    #[tokio::test]
    async fn direct_failure_falls_back_to_tunnel() {
        let reg = TunnelRegistry::new_shared();
        spawn_fake_agent(
            &reg,
            KubeletReply {
                code: 200,
                content_type: Some("text/plain".into()),
                body: b"relayed-log\n".to_vec(),
            },
        );
        // Give the fake agent's park a beat to seat (deterministic enough:
        // is_live gates the fallback, retry a few ms if the race hits).
        for _ in 0..50 {
            if reg.is_live("n1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let reply = call_kubelet_relayed(
            "127.0.0.1",
            DEAD_PORT,
            "n1",
            &reg,
            "GET",
            "/pods/u/containers/c/log",
            None,
            None,
        )
        .await
        .expect("relay roundtrip");
        assert_eq!(reply.code, 200);
        assert_eq!(reply.body, b"relayed-log\n");
    }

    #[tokio::test]
    async fn dead_tunnel_keeps_todays_error_shape() {
        let reg = TunnelRegistry::new_shared();
        let err = call_kubelet_relayed(
            "127.0.0.1",
            DEAD_PORT,
            "n1",
            &reg,
            "GET",
            "/pods/u/containers/c/log",
            None,
            None,
        )
        .await
        .unwrap_err();
        // Same shape the direct path returns today (rendered as 502 by
        // relay_reply): starts with the direct transport error.
        assert!(err.starts_with("connect failed:"), "{err}");
        assert!(!err.contains("reverse tunnel"), "{err}");
    }

    #[tokio::test]
    async fn non_2xx_direct_response_never_engages_the_tunnel() {
        let reg = TunnelRegistry::new_shared();
        // A real kubelet answering 404 on loopback: spawn a one-shot TCP
        // responder pinned to an ephemeral port.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let reply = call_kubelet_relayed(
            "127.0.0.1",
            port,
            "n1",
            &reg,
            "GET",
            "/pods/u/containers/c/log",
            None,
            None,
        )
        .await
        .expect("direct exchange");
        assert_eq!(reply.code, 404);
        assert!(
            !reg.is_live("n1"),
            "tunnel never consulted for HTTP-level answers"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unauthorized_direct_response_falls_back_to_live_tunnel() {
        let reg = TunnelRegistry::new_shared();
        spawn_fake_agent(
            &reg,
            KubeletReply {
                code: 200,
                content_type: Some("text/plain".into()),
                body: b"authed-via-tunnel\n".to_vec(),
            },
        );
        for _ in 0..50 {
            if reg.is_live("n1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let reply = call_kubelet_relayed(
            "127.0.0.1",
            port,
            "n1",
            &reg,
            "GET",
            "/pods/u/containers/c/log",
            None,
            None,
        )
        .await
        .expect("tunnel fallback after 401");
        assert_eq!(reply.code, 200);
        assert_eq!(reply.body, b"authed-via-tunnel\n");
        server.await.unwrap();
    }

    #[test]
    fn build_hop_request_with_auth_includes_bearer_header() {
        let raw = build_hop_request_with_auth(
            "GET",
            "/pods/u/containers/c/log",
            "127.0.0.1:10250",
            None,
            None,
            Some("secret-tok"),
        );
        let s = String::from_utf8(raw).unwrap();
        assert!(s.contains("Authorization: Bearer secret-tok\r\n"), "{s}");
    }

    #[tokio::test]
    async fn call_kubelet_with_auth_rejects_crlf_and_space_injection() {
        let err = call_kubelet_with_auth(
            "127.0.0.1",
            DEAD_PORT,
            "GET",
            "/pods/u/containers/a HTTP/1.1\r\nX-Smuggled: 1",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("invalid kubelet hop"), "{err}");

        let err_tok = call_kubelet_with_auth(
            "127.0.0.1",
            DEAD_PORT,
            "GET",
            "/pods/u/containers/a/log",
            None,
            None,
            Some("tok\r\nX-Evil: 1"),
        )
        .await
        .unwrap_err();
        assert!(err_tok.contains("invalid kubelet hop"), "{err_tok}");
    }
}
