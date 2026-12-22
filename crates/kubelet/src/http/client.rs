//! T4.2 (Q21 parity): the JSON/watch face of the kubelet's minimal HTTP/1.1
//! client -- [`HttpJson`], one `Connection: close` exchange per call, plus
//! the long-lived chunked watch stream. Supports verified TLS (`https://`)
//! over the single workspace `rustls` (ring) stack when a CA bundle is
//! supplied via [`HttpJson::parse_url_with_ca`] or [`HttpJson::parse_for_agent`].

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

#[cfg(test)]
use crate::framing::response_shape;
use crate::framing::{find_subsequence, parse_head, parse_response};
use crate::watch::WatchConn;

use super::pool::{compile_tls, read_keepalive_response, ConnPool, HttpTransport};
use super::{tcp_connect, HttpError, CONNECT_TIMEOUT, READ_TIMEOUT};

/// Hard upper bound on a single buffered HTTP response from the apiserver
/// (matches `kubectl` and `apiserver::kubelet_hop`, guarding against OOM).
pub(super) const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Hard upper bound on watch response headers before `\r\n\r\n`.
pub(super) const MAX_WATCH_HEADER_BYTES: usize = 64 * 1024;

fn validate_request_inputs(
    method: &str,
    path: &str,
    content_type: &str,
    token: Option<&str>,
) -> Result<(), HttpError> {
    let has_ctl = |s: &str| s.bytes().any(|b| b < 0x20 || b == 0x7f);
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || path.is_empty()
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || has_ctl(content_type)
        || token.is_some_and(has_ctl)
    {
        return Err(HttpError::BadResponse(
            "invalid HTTP request parameters (control characters or whitespace)".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn read_response_capped<S: AsyncRead + Unpin>(
    stream: &mut S,
    read_timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpError> {
    let mut raw: Vec<u8> = Vec::with_capacity(4096);
    let mut buf = [0u8; 8192];
    loop {
        if let Some((start, Some(len))) = response_shape(&raw) {
            if raw.len() >= start + len as usize {
                break;
            }
        }
        let n = tokio::time::timeout(read_timeout, stream.read(&mut buf))
            .await
            .map_err(|_| HttpError::Io("timed out reading response".to_string()))?
            .map_err(|e| HttpError::Io(format!("read response: {e}")))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > max_bytes {
            return Err(HttpError::BadResponse(format!(
                "response exceeds {max_bytes}-byte limit"
            )));
        }
    }
    Ok(raw)
}

/// Underlying transport stream for [`HttpJson`] and [`WatchConn`]: plain TCP
/// or rustls-verified TLS.
pub enum KubeStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for KubeStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for KubeStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// HTTP/HTTPS JSON endpoint: host + port + optional base path + optional TLS CA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpJson {
    host: String,
    port: u16,
    /// Request-base path (empty unless the URL carried one); `pub(super)`
    /// for the module tests.
    pub(super) base_path: String,
    /// PEM-encoded root CA bundle for `https://` endpoints (`None` = plain HTTP).
    tls_ca_pem: Option<Vec<u8>>,
    /// Static bearer token (T1.3a, Q47): `Some` stamps
    /// `Authorization: Bearer <t>` on every request/watch the kubelet
    /// loops issue — inert when the server runs auth-open (v1 default).
    token: Option<String>,
    /// Per-read timeout for one request/response exchange. Defaults to
    /// [`READ_TIMEOUT`]; the T4.5 reverse-tunnel dialer widens it past the
    /// apiserver's 25s long-poll window (Q65) via [`Self::with_read_timeout`].
    read_timeout: Duration,
    /// Pre-compiled rustls connector + bounded HTTP/1.1 Keep-Alive pool.
    transport: HttpTransport,
}

impl HttpJson {
    /// Parse `http://host:port[/base/path]`; port defaults to 80.
    /// `https://` without an explicit CA bundle is rejected fail-closed; use
    /// [`Self::parse_url_with_ca`] or [`Self::parse_for_agent`] for TLS.
    pub fn parse_url(url: &str) -> Result<Self, String> {
        Self::parse_url_with_ca(url, None)
    }

    /// Parse `http://` or `https://` URL. `https://` requires a non-empty PEM
    /// CA bundle in `ca_pem` (fail-closed: never disables verification).
    pub fn parse_url_with_ca(url: &str, ca_pem: Option<Vec<u8>>) -> Result<Self, String> {
        let url = url.trim();
        if url.is_empty() {
            return Err("server address must not be empty".to_string());
        }
        let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            (false, url)
        };
        if rest.contains("://") {
            return Err(format!("unsupported scheme in server address {url:?}"));
        }
        let tls_ca_pem = if is_https {
            match ca_pem.filter(|b| !b.is_empty()) {
                Some(pem) => Some(pem),
                None => {
                    return Err(
                        "https requires a CA bundle (set INIT_PRO_SERVER_CA or place \
                         server-ca.crt under <data-dir>/server/tls/)"
                            .to_string(),
                    )
                }
            }
        } else {
            None
        };
        let (hostport, base) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')),
            None => (rest, ""),
        };
        let default_port = if is_https { 443 } else { 80 };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (
                h.to_string(),
                p.parse::<u16>()
                    .map_err(|_| format!("invalid port in {url:?}"))?,
            ),
            None => (hostport.to_string(), default_port),
        };
        if host.is_empty() {
            return Err(format!("server address {url:?} has an empty host"));
        }
        let tls = match tls_ca_pem.as_deref() {
            Some(pem) => Some(Arc::new(compile_tls(&host, pem)?)),
            None => None,
        };
        Ok(Self {
            host,
            port,
            base_path: base.to_string(),
            tls_ca_pem,
            token: None,
            read_timeout: READ_TIMEOUT,
            transport: HttpTransport {
                tls,
                pool: ConnPool::new(),
            },
        })
    }

    /// Resolve a CA PEM bundle for agent/kubelet `https://` connections from
    /// `INIT_PRO_SERVER_CA` (env var path) or `<data_dir>/server/tls/server-ca.crt`.
    pub fn load_ca_pem(data_dir: Option<&std::path::Path>) -> Result<Option<Vec<u8>>, String> {
        if let Ok(path) = std::env::var("INIT_PRO_SERVER_CA") {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                let bytes = std::fs::read(trimmed)
                    .map_err(|e| format!("read INIT_PRO_SERVER_CA {trimmed:?}: {e}"))?;
                return Ok(Some(bytes));
            }
        }
        if let Some(dir) = data_dir {
            let candidate = dir.join("server").join("tls").join("server-ca.crt");
            if candidate.is_file() {
                let bytes = std::fs::read(&candidate)
                    .map_err(|e| format!("read {}: {e}", candidate.display()))?;
                return Ok(Some(bytes));
            }
        }
        Ok(None)
    }

    /// Parse a server URL for agent/kubelet components: auto-loads the server
    /// CA bundle when `url` uses `https://` (or uses `explicit_ca` if given).
    pub fn parse_for_agent(
        url: &str,
        data_dir: Option<&std::path::Path>,
        explicit_ca: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        if url.trim().starts_with("https://") {
            let ca = match explicit_ca {
                Some(pem) => Some(pem),
                None => Self::load_ca_pem(data_dir)?,
            };
            Self::parse_url_with_ca(url, ca)
        } else {
            Self::parse_url(url)
        }
    }

    /// Widen the per-read timeout (T4.5, Q65): the tunnel dialer's
    /// long-poll parks ~25s server-side before the first byte, so it
    /// passes ~35s here; everything else keeps the 10s default.
    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// Attach the static bearer token (T1.3a, Q47, P3): kubelet-side
    /// `--token` passthrough for token-file-authenticated servers.
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Number of requests served by reusing an idle Keep-Alive connection.
    pub fn keepalive_pool_hits(&self) -> usize {
        self.transport.pool.hits()
    }

    pub(super) fn target(&self, path: &str) -> String {
        format!("{}{}", self.base_path, path)
    }

    async fn connect(&self) -> Result<KubeStream, HttpError> {
        let tcp = tcp_connect(&self.host, self.port).await?;
        let Some(prepared) = &self.transport.tls else {
            return Ok(KubeStream::Plain(tcp));
        };
        let tls = tokio::time::timeout(
            CONNECT_TIMEOUT,
            prepared
                .connector
                .connect(prepared.server_name.clone(), tcp),
        )
        .await
        .map_err(|_| {
            HttpError::Connect(format!(
                "TLS handshake to {}:{} timed out",
                self.host, self.port
            ))
        })?
        .map_err(|e| {
            HttpError::Connect(format!(
                "TLS handshake to {}:{} failed: {e}",
                self.host, self.port
            ))
        })?;
        Ok(KubeStream::Tls(Box::new(tls)))
    }

    pub(super) fn request_head(&self, method: &str, path: &str, payload: Option<&str>) -> String {
        self.request_head_ct(method, path, payload, "application/json")
    }

    /// [`request_head`] with an explicit request Content-Type (PATCH needs
    /// `application/merge-patch+json`; T7.1 Phase B / Q37).
    pub(super) fn request_head_ct(
        &self,
        method: &str,
        path: &str,
        payload: Option<&str>,
        content_type: &str,
    ) -> String {
        let mut req = format!(
            "{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: keep-alive\r\nAccept: application/json\r\n",
            target = self.target(path),
            host = self.host,
        );
        if let Some(t) = &self.token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        if let Some(p) = payload {
            req.push_str(&format!(
                "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
                p.len()
            ));
        }
        req.push_str("\r\n");
        if let Some(p) = payload {
            req.push_str(p);
        }
        req
    }

    /// One request/response exchange on a fresh connection. The body is
    /// decoded per Content-Length, chunked framing, or read-to-EOF.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>), HttpError> {
        self.request_ct(method, path, body, "application/json")
            .await
    }

    /// [`request`] with an explicit request Content-Type.
    async fn request_ct(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        content_type: &str,
    ) -> Result<(u16, Vec<u8>), HttpError> {
        validate_request_inputs(method, path, content_type, self.token.as_deref())?;
        let payload = body.map(|v| v.to_string());
        let req = self.request_head_ct(method, path, payload.as_deref(), content_type);

        // Try one idle Keep-Alive connection first; if the peer already closed
        // it before sending any response byte (RFC 9112 §6.3.1), transparently
        // dial a fresh connection and retry once.
        if let Some(mut pooled) = self.transport.pool.take().await {
            if pooled.write_all(req.as_bytes()).await.is_ok() && pooled.flush().await.is_ok() {
                match read_keepalive_response(
                    &mut pooled,
                    method,
                    self.read_timeout,
                    MAX_RESPONSE_BYTES,
                )
                .await
                {
                    Ok(res) if !res.early_eof => {
                        let parsed = parse_response(&res.raw)?;
                        if res.reusable {
                            self.transport.pool.put(pooled).await;
                        }
                        return Ok(parsed);
                    }
                    Ok(_) | Err(_) => {}
                }
            }
        }

        let mut stream = self.connect().await?;
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| HttpError::Io(format!("write request: {e}")))?;
        stream
            .flush()
            .await
            .map_err(|e| HttpError::Io(format!("flush request: {e}")))?;

        let res =
            read_keepalive_response(&mut stream, method, self.read_timeout, MAX_RESPONSE_BYTES)
                .await?;
        let parsed = parse_response(&res.raw)?;
        if res.reusable {
            self.transport.pool.put(stream).await;
        }
        Ok(parsed)
    }

    /// GET returning `(status, json)` (empty body -> `Value::Null`).
    pub async fn get_json(&self, path: &str) -> Result<(u16, Value), HttpError> {
        self.json_exchange("GET", path, None).await
    }

    /// PUT with a JSON body, returning `(status, json)`.
    pub async fn put_json(&self, path: &str, body: &Value) -> Result<(u16, Value), HttpError> {
        self.json_exchange("PUT", path, Some(body)).await
    }

    /// POST with a JSON body, returning `(status, json)`.
    pub async fn post_json(&self, path: &str, body: &Value) -> Result<(u16, Value), HttpError> {
        self.json_exchange("POST", path, Some(body)).await
    }

    /// PATCH with an RFC 7386 merge-patch body (agents carry no `/status`
    /// subresource: the runner patches `status` on the main resource, Q37).
    pub async fn patch_json(&self, path: &str, body: &Value) -> Result<(u16, Value), HttpError> {
        self.json_exchange_ct("PATCH", path, Some(body), "application/merge-patch+json")
            .await
    }

    /// PATCH with a strategic-merge body. T4.3 S51 (D7): the apiserver's
    /// `status/conditions` merge key (`type`) makes a single-condition
    /// status patch upsert in place instead of replacing the array.
    pub async fn patch_json_strategic(
        &self,
        path: &str,
        body: &Value,
    ) -> Result<(u16, Value), HttpError> {
        self.json_exchange_ct(
            "PATCH",
            path,
            Some(body),
            "application/strategic-merge-patch+json",
        )
        .await
    }

    async fn json_exchange_ct(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        content_type: &str,
    ) -> Result<(u16, Value), HttpError> {
        let (code, bytes) = self.request_ct(method, path, body, content_type).await?;
        if bytes.is_empty() {
            return Ok((code, Value::Null));
        }
        let value = serde_json::from_slice(&bytes)
            .map_err(|e| HttpError::BadResponse(format!("invalid JSON body: {e}")))?;
        Ok((code, value))
    }

    /// DELETE, returning `(status, json)`.
    pub async fn delete_json(&self, path: &str) -> Result<(u16, Value), HttpError> {
        self.json_exchange("DELETE", path, None).await
    }

    async fn json_exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), HttpError> {
        let (code, bytes) = self.request(method, path, body).await?;
        if bytes.is_empty() {
            return Ok((code, Value::Null));
        }
        let value = serde_json::from_slice(&bytes)
            .map_err(|e| HttpError::BadResponse(format!("invalid JSON body: {e}")))?;
        Ok((code, value))
    }

    /// Open a watch stream (`GET` with the connection kept open). The caller
    /// consumes events via [`WatchConn::next_line`] until it returns `None`.
    pub async fn watch(&self, path: &str) -> Result<WatchConn<KubeStream>, HttpError> {
        validate_request_inputs("GET", path, "application/json", self.token.as_deref())?;
        let mut stream = self.connect().await?;
        let req = self.request_head("GET", path, None);
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| HttpError::Io(format!("write watch request: {e}")))?;
        stream
            .flush()
            .await
            .map_err(|e| HttpError::Io(format!("flush watch request: {e}")))?;

        // Read until the header/body boundary; leftover bytes are body start.
        let mut head: Vec<u8> = Vec::with_capacity(512);
        let mut buf = [0u8; 1024];
        let boundary = loop {
            if let Some(pos) = find_subsequence(&head, b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut buf))
                .await
                .map_err(|_| HttpError::Io("timed out reading watch headers".to_string()))?
                .map_err(|e| HttpError::Io(format!("read watch headers: {e}")))?;
            if n == 0 {
                return Err(HttpError::BadResponse("watch closed before headers".into()));
            }
            head.extend_from_slice(&buf[..n]);
            if head.len() > MAX_WATCH_HEADER_BYTES {
                return Err(HttpError::BadResponse(format!(
                    "watch response headers exceed {MAX_WATCH_HEADER_BYTES}-byte limit"
                )));
            }
        };
        let (code, content_length, chunked) = parse_head(&head[..boundary])?;
        if code != 200 {
            return Err(HttpError::BadResponse(format!(
                "watch rejected with status {code}"
            )));
        }
        let mut conn = WatchConn::from_parts(stream, chunked, content_length);
        conn.raw.extend_from_slice(&head[boundary..]);
        conn.decode_available();
        Ok(conn)
    }
}
