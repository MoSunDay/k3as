//! Minimal HTTP/1.1 client over a raw `tokio::TcpStream` (T3.1b, Q21).
//!
//! Q21 deliberately keeps the v1 kubectl transport dependency-free: the
//! apiserver serves plain HTTP/1.1 (axum http1), so one small
//! request/response exchange is all the verbs need (`rollout status` poll,
//! T7.3 Scope A argoproj get/apply/delete). The chunked decoder exists so a
//! future watch-stream surface (T3.4) can reuse this module unchanged.
//!
//! T1.3a (**Q47**) adds the optional auth plane WITHOUT changing the Q21
//! default: [`HttpClient::parse`] keeps rejecting `https://` exactly as
//! before (the G53 pin), while [`HttpClient::connect`] additionally honors
//! an https server that comes from the kubeconfig itself — with its
//! `certificate-authority` as the only trust root — and attaches the
//! kubeconfig `token` as a `Bearer` credential (http and https alike).
//!
//! One connection per request (`Connection: close`): the poll loop is 4 qps
//! at most, so connection churn is irrelevant and the code stays trivial.

use std::time::Duration;

use serde_json::Value;

#[cfg(test)]
use crate::http_pool::{chunked_complete_end, parse_framing, status_has_no_body};
use crate::http_pool::{read_framed, write_request, TransportPool};
use crate::kubeconfig::{Kubeconfig, Resolved};

/// Connect timeout — a refused/unroutable server must fail fast (2s).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Per-read timeout while receiving the response body (5s).
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard cap on a single response (guards against a runaway server).
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Bare-bones HTTP/1.1 endpoint (plain struct + functions; Q21).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpClient {
    pub(crate) host: String,
    pub(crate) port: u16,
    /// CA bundle (PEM bytes) for the https branch (Q47): `None` = the
    /// plain-h2c Q21 transport. Only ever set from the kubeconfig's
    /// `certificate-authority` via [`HttpClient::connect`].
    tls_ca_pem: Option<Vec<u8>>,
    /// Bearer token attached to every request when present (Q47): loaded
    /// from the kubeconfig; sent over http and https alike (the h2c
    /// posture is trusted-loopback by construction, Q47 default).
    token: Option<String>,
    /// Pre-compiled TLS connector + bounded Keep-Alive connection pool.
    pool: TransportPool,
}

impl HttpClient {
    /// Parse a `--server` value: `http://host:port` or bare `host:port`.
    ///
    /// `https://` stays a hard error here forever (Q21, pinned by golden
    /// G53) — the ONLY https path is [`Self::connect`] with a kubeconfig
    /// server. Any other scheme is rejected too. A port-less host
    /// defaults to 80.
    pub(crate) fn parse(server_url: &str) -> Result<Self, String> {
        let url = server_url.trim();
        if url.is_empty() {
            return Err("server address must not be empty".to_string());
        }
        if url.starts_with("https://") {
            return Err("https not supported in v1 (Q21)".to_string());
        }
        let hostport = url.strip_prefix("http://").unwrap_or(url);
        if hostport.contains("://") {
            return Err(format!(
                "unsupported scheme in server address {server_url:?} (Q21: plain HTTP only)"
            ));
        }
        // Tolerate a single trailing '/' but reject real path components.
        let hostport = hostport.strip_suffix('/').unwrap_or(hostport);
        if hostport.contains('/') {
            return Err(format!(
                "server address {server_url:?} must not contain a path"
            ));
        }
        let (host, port) = split_host_port(hostport, 80)
            .map_err(|e| format!("{e} (server address {server_url:?})"))?;
        Ok(HttpClient {
            host,
            port,
            tls_ca_pem: None,
            token: None,
            pool: TransportPool::plain(),
        })
    }

    /// Full transport resolution (T1.3a, Q47): see [`Resolved`].
    ///
    /// - [`Resolved::Explicit`] (flag/env/default URL): plain-HTTP-only —
    ///   `https://` hits [`Self::parse`]'s historical hard error (G53).
    /// - [`Resolved::Kubeconfig`]: an `https://` server is honored with its
    ///   `certificate-authority` file as the mandatory trust root; an http
    ///   kubeconfig server parses like an explicit one.
    ///
    /// A kubeconfig `token` rides along in every case (Bearer).
    pub(crate) fn connect(resolved: &Resolved, kc: Option<&Kubeconfig>) -> Result<Self, String> {
        match resolved {
            Resolved::Explicit(url) => {
                let mut c = Self::parse(url)?;
                c.token = kc.and_then(|k| k.token.clone());
                Ok(c)
            }
            Resolved::Kubeconfig(k) => {
                let url = k.server.trim();
                if let Some(rest) = url.strip_prefix("https://") {
                    let rest = rest.strip_suffix('/').unwrap_or(rest);
                    let ca_path = k.certificate_authority.as_deref().ok_or_else(|| {
                        "kubeconfig server is https:// but carries no certificate-authority (Q47)"
                            .to_string()
                    })?;
                    let pem = std::fs::read(ca_path)
                        .map_err(|e| format!("read certificate-authority {ca_path}: {e}"))?;
                    let (host, port) = split_host_port(rest, 443)
                        .map_err(|e| format!("{e} (kubeconfig server)"))?;
                    let pool = TransportPool::with_tls(&pem, &host)?;
                    Ok(HttpClient {
                        host,
                        port,
                        tls_ca_pem: Some(pem),
                        token: k.token.clone(),
                        pool,
                    })
                } else {
                    let mut c = Self::parse(url)?;
                    c.token = k.token.clone();
                    Ok(c)
                }
            }
        }
    }

    /// Issue one HTTP/1.1 request, return `(status_code, json_body)`
    /// (empty body -> Null). Thin wrapper over [`Self::exchange`] +
    /// [`parse_response`](crate::http::parse_response); the T4.2 Scope C
    /// verbs (`logs`, `exec`) share the same machinery via
    /// [`Self::request_bytes`].
    pub(crate) async fn request_json(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: Option<&str>,
    ) -> Result<(u16, Value), String> {
        let raw = self.exchange(method, path, content_type, body).await?;
        parse_response(&raw)
    }

    /// Issue one HTTP/1.1 request, return `(status, lowercase content-type,
    /// utf8-lossy body)`. T4.2 Scope C addition so `kubectl logs` can receive
    /// the kubelet's deliberate non-JSON `text/plain` stream (Q31) while
    /// keeping every Q21 transport property unchanged: connect/read timeouts,
    /// 32 MiB cap, chunked decoding. A missing Content-Type surfaces as `""`.
    pub(crate) async fn request_bytes(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: Option<&str>,
    ) -> Result<(u16, String, String), String> {
        let raw = self.exchange(method, path, content_type, body).await?;
        let parts = parse_raw(&raw)?;
        Ok((
            parts.code,
            parts.content_type,
            String::from_utf8_lossy(&parts.body).to_string(),
        ))
    }

    /// Pooled HTTP/1.1 Keep-Alive exchange with pre-compiled TLS and RFC 9112
    /// single retry when an idle pooled socket closed server-side.
    async fn exchange(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: Option<&str>,
    ) -> Result<Vec<u8>, String> {
        if let Some(mut pooled) = self.pool.take().await {
            let wrote = write_request(
                &mut pooled,
                &self.host,
                self.token.as_deref(),
                method,
                path,
                content_type,
                body,
            )
            .await;
            if wrote.is_ok() {
                if let Ok(outcome) =
                    read_framed(&mut pooled, method, READ_TIMEOUT, MAX_RESPONSE_BYTES).await
                {
                    if !outcome.early_eof {
                        if outcome.reusable {
                            self.pool.put(pooled).await;
                        }
                        return Ok(outcome.raw);
                    }
                }
            }
        }
        let mut stream = self
            .pool
            .dial(&self.host, self.port, CONNECT_TIMEOUT)
            .await?;
        write_request(
            &mut stream,
            &self.host,
            self.token.as_deref(),
            method,
            path,
            content_type,
            body,
        )
        .await?;
        let outcome = read_framed(&mut stream, method, READ_TIMEOUT, MAX_RESPONSE_BYTES).await?;
        if outcome.reusable {
            self.pool.put(stream).await;
        }
        Ok(outcome.raw)
    }

    /// GET `path`, return `(status_code, json_body)` (thin wrapper, Q21).
    pub(crate) async fn get_json(&self, path: &str) -> Result<(u16, Value), String> {
        self.request_json("GET", path, None, None).await
    }

    /// Open a streaming Kubernetes `?watch=1` connection sharing this client's
    /// TLS configuration and Bearer token, bounded by `deadline`.
    pub(crate) async fn open_watch(
        &self,
        path: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<crate::http_watch::WatchOpen, crate::http_watch::WatchOpenError> {
        crate::http_watch::open_watch(
            &self.pool,
            &self.host,
            self.port,
            self.token.as_deref(),
            path,
            deadline,
        )
        .await
    }
}

/// If the buffered bytes carry a determinable total length
/// (headers + Content-Length body), return it. `None` = need more bytes or
/// must wait for EOF (chunked / no length).
#[cfg(test)]
fn complete_response_len(raw: &[u8]) -> Option<usize> {
    let f = parse_framing(raw)?;
    if status_has_no_body(f.status) {
        return Some(f.hdr_end);
    }
    if f.chunked {
        return chunked_complete_end(&raw[f.hdr_end..]).map(|end| f.hdr_end + end);
    }
    f.content_length.and_then(|n| f.hdr_end.checked_add(n))
}

/// One parsed HTTP response with framing applied (headers only in this
/// struct; the body is raw bytes so non-JSON payloads survive — Q31).
struct RawParts {
    code: u16,
    /// Lowercased Content-Type; empty string when the header is absent.
    content_type: String,
    body: Vec<u8>,
}

/// Parse a raw HTTP/1.1 response into status + content-type + framed body
/// (pure, unit-tested).
fn parse_raw(raw: &[u8]) -> Result<RawParts, String> {
    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed response: no header terminator")?;
    let headers = std::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| "malformed response: non-UTF-8 headers".to_string())?;
    let mut lines = headers.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(format!("malformed status line {status_line:?}"));
    }
    let code = parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed status line {status_line:?}"))?;

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    let mut content_type = String::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => content_length = value.parse::<usize>().ok(),
            "transfer-encoding" => chunked |= value.to_ascii_lowercase().contains("chunked"),
            "content-type" => content_type = value.to_ascii_lowercase(),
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
    Ok(RawParts {
        code,
        content_type,
        body,
    })
}

/// Parse a raw HTTP/1.1 response into `(status, json)` (pure, unit-tested).
fn parse_response(raw: &[u8]) -> Result<(u16, Value), String> {
    let parsed = parse_raw(raw)?;
    if parsed.body.is_empty() {
        return Ok((parsed.code, Value::Null));
    }
    let value = serde_json::from_slice(&parsed.body)
        .map_err(|e| format!("invalid JSON response body: {e}"))?;
    Ok((parsed.code, value))
}

/// Decode simple chunked framing: `<hex-size>[;ext]\r\n<data>\r\n` repeated,
/// `0\r\n` then optional trailers terminated by a blank line (or EOF).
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

/// Split `host[:port]` (default `default_port`). Pure; shared by the
/// explicit-URL and kubeconfig-https parsers.
fn split_host_port(hostport: &str, default_port: u16) -> Result<(String, u16), String> {
    let hostport = hostport.trim();
    match hostport.rsplit_once(':') {
        Some((h, p)) => {
            if h.is_empty() {
                return Err("empty host in server address".to_string());
            }
            let port = p.parse::<u16>().map_err(|_| "invalid port".to_string())?;
            Ok((h.to_string(), port))
        }
        None if hostport.is_empty() => Err("empty host in server address".to_string()),
        None => Ok((hostport.to_string(), default_port)),
    }
}

/// TLS branch of the connect step (Q47): trust ONLY the kubeconfig CA
/// bundle; rustls + ring, TLS 1.2/1.3, no client cert (the bearer token
/// is the credential). One handshake per request — same profile as the
/// plain transport (Connection: close).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_http_url_and_bare_hostport() {
        let c = HttpClient::parse("http://127.0.0.1:6443").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("127.0.0.1", 6443));
        let c = HttpClient::parse("127.0.0.1:8080").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("127.0.0.1", 8080));
        let c = HttpClient::parse("http://localhost/").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("localhost", 80));
    }

    #[test]
    fn parse_rejects_https_and_bad_addresses() {
        assert_eq!(
            HttpClient::parse("https://127.0.0.1:6443").unwrap_err(),
            "https not supported in v1 (Q21)"
        );
        assert!(HttpClient::parse("ftp://x:1").is_err());
        assert!(HttpClient::parse("").is_err());
        assert!(HttpClient::parse("http://:80").is_err());
        assert!(HttpClient::parse("http://h:notaport").is_err());
        assert!(HttpClient::parse("http://h:80/some/path").is_err());
    }

    #[test]
    fn parse_response_content_length_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n{\"a\":1}";
        let (code, v) = parse_response(raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(v, serde_json::json!({"a": 1}));
    }

    #[test]
    fn parse_response_empty_body_is_null() {
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let (code, v) = parse_response(raw).unwrap();
        assert_eq!(code, 404);
        assert!(v.is_null());
    }

    #[test]
    fn parse_response_chunked_body() {
        // `{"a":1}` split as 5-byte + 2-byte chunks, then the 0 terminator.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"a\":\r\n2\r\n1}\r\n0\r\n\r\n";
        let (code, v) = parse_response(raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(v, serde_json::json!({"a": 1}));
    }

    #[test]
    fn parse_response_chunked_ignores_trailers_and_extensions() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7;ext=1\r\n{\"a\":2}\r\n0\r\nX-Trailer: y\r\n\r\n";
        let (code, v) = parse_response(raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(v, serde_json::json!({"a": 2}));
    }

    #[test]
    fn parse_response_rejects_garbage() {
        assert!(parse_response(b"not http at all").is_err());
        assert!(parse_response(b"HTTP/1.1 xyz bad\r\n\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{\"a\":1}").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n\r\nnot json").is_err());
    }

    #[test]
    fn complete_response_len_requires_full_body() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n";
        assert_eq!(complete_response_len(&head[..]), Some(head.len() + 5));
        let partial = [head.as_slice(), b"{\"a\""].concat();
        assert_eq!(complete_response_len(&partial), Some(head.len() + 5));
        // Chunked: length not determinable -> None (wait for EOF).
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"";
        assert_eq!(complete_response_len(chunked), None);
    }

    #[test]
    fn complete_response_len_handles_204_304_1xx_and_complete_chunked() {
        let no_content = b"HTTP/1.1 204 No Content\r\n\r\n";
        assert_eq!(complete_response_len(no_content), Some(no_content.len()));
        let not_mod = b"HTTP/1.1 304 Not Modified\r\n\r\n";
        assert_eq!(complete_response_len(not_mod), Some(not_mod.len()));
        let complete_chunk =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        assert_eq!(
            complete_response_len(complete_chunk),
            Some(complete_chunk.len())
        );
    }

    #[test]
    fn parse_raw_preserves_chunked_across_multiple_transfer_encoding_headers() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n\r\n7\r\n{\"a\":1}\r\n0\r\n\r\n";
        let (code, v) = parse_response(raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(v, serde_json::json!({"a": 1}));
    }
}
