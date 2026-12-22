//! Pre-compiled TLS connector, bounded HTTP/1.1 Keep-Alive connection pool,
//! and RFC 9112 response framing reader for [`super::HttpClient`].

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

const MAX_IDLE_CONNS: usize = 16;
const IDLE_TTL: Duration = Duration::from_secs(30);

/// Pre-validated TLS connector + SNI server name built once when constructing
/// an HTTPS [`super::HttpClient`].
pub(super) struct PreparedTls {
    connector: tokio_rustls::TlsConnector,
    server_name: rustls::pki_types::ServerName<'static>,
}

/// Compile CA PEM and host SNI once into a reusable [`PreparedTls`].
pub(super) fn compile_tls(ca_pem: &[u8], host: &str) -> Result<PreparedTls, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    let certs: Vec<_> = rustls_pemfile::certs(&mut &ca_pem[..])
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse CA PEM: {e}"))?;
    roots.add_parsable_certificates(certs);
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol versions: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => rustls::pki_types::ServerName::IpAddress(ip.into()),
        Err(_) => rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|_| format!("tls server name {host:?} is not a valid DNS name"))?,
    };
    Ok(PreparedTls {
        connector: tokio_rustls::TlsConnector::from(Arc::new(config)),
        server_name,
    })
}

/// Plain TCP or rustls client stream unified for Keep-Alive pooling.
pub(crate) enum ClientStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for ClientStream {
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

impl AsyncWrite for ClientStream {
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

struct IdleEntry {
    stream: ClientStream,
    idle_since: Instant,
}

/// Bounded LIFO HTTP/1.1 Keep-Alive connection pool shared across `HttpClient`
/// clones. Equality ignores pool state so endpoint comparisons stay pure.
#[derive(Clone, Default)]
pub(crate) struct TransportPool {
    tls: Option<Arc<PreparedTls>>,
    idle: Arc<Mutex<Vec<IdleEntry>>>,
    hits: Arc<AtomicUsize>,
}

impl std::fmt::Debug for TransportPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportPool")
            .field("tls_prepared", &self.tls.is_some())
            .finish()
    }
}

impl PartialEq for TransportPool {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for TransportPool {}

impl TransportPool {
    pub(super) fn plain() -> Self {
        Self::default()
    }

    pub(super) fn with_tls(ca_pem: &[u8], host: &str) -> Result<Self, String> {
        Ok(Self {
            tls: Some(Arc::new(compile_tls(ca_pem, host)?)),
            idle: Arc::new(Mutex::new(Vec::new())),
            hits: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub(super) async fn take(&self) -> Option<ClientStream> {
        let now = Instant::now();
        let mut guard = self.idle.lock().await;
        while let Some(entry) = guard.pop() {
            if now.saturating_duration_since(entry.idle_since) < IDLE_TTL {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(entry.stream);
            }
        }
        None
    }

    pub(super) async fn put(&self, stream: ClientStream) {
        let now = Instant::now();
        let mut guard = self.idle.lock().await;
        guard.retain(|e| now.saturating_duration_since(e.idle_since) < IDLE_TTL);
        if guard.len() < MAX_IDLE_CONNS {
            guard.push(IdleEntry {
                stream,
                idle_since: now,
            });
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(super) fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    pub(crate) async fn dial(
        &self,
        host: &str,
        port: u16,
        connect_timeout: Duration,
    ) -> Result<ClientStream, String> {
        let addr = (host, port);
        let tcp = tokio::time::timeout(connect_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| format!("connection to {host}:{port} timed out"))?
            .map_err(|e| format!("connection to {host}:{port} failed: {e}"))?;
        let _ = tcp.set_nodelay(true);
        match &self.tls {
            Some(prepared) => {
                let tls = tokio::time::timeout(
                    connect_timeout,
                    prepared
                        .connector
                        .connect(prepared.server_name.clone(), tcp),
                )
                .await
                .map_err(|_| format!("tls handshake with {host}:{port} timed out"))?
                .map_err(|e| format!("tls handshake with {host}:{port} failed: {e}"))?;
                Ok(ClientStream::Tls(Box::new(tls)))
            }
            None => Ok(ClientStream::Plain(tcp)),
        }
    }
}

/// True when an HTTP status code carries no message body by RFC 9110.
pub(super) fn status_has_no_body(status: u16) -> bool {
    (100..200).contains(&status) || status == 204 || status == 304
}

/// Return byte offset immediately after a complete HTTP/1.1 chunked body
/// (`0[;ext]\r\n[trailers\r\n]\r\n`), or `None` if more bytes are needed.
pub(super) fn chunked_complete_end(body: &[u8]) -> Option<usize> {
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
            let tail = body.get(pos..)?;
            let end = tail.windows(4).position(|w| w == b"\r\n\r\n")?;
            return Some(pos + end + 4);
        }
        let next = pos.checked_add(size)?.checked_add(2)?;
        if body.len() < next {
            return None;
        }
        pos = next;
    }
}

/// Parsed response head metadata needed for Keep-Alive framing.
pub(crate) struct ResponseFraming {
    pub(crate) hdr_end: usize,
    pub(crate) status: u16,
    pub(crate) content_length: Option<usize>,
    pub(crate) chunked: bool,
    pub(super) keep_alive: bool,
}

/// Parse response headers once `\r\n\r\n` has arrived.
pub(crate) fn parse_framing(raw: &[u8]) -> Option<ResponseFraming> {
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr_end = pos + 4;
    let headers = std::str::from_utf8(&raw[..pos]).ok()?;
    let mut lines = headers.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status = parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let mut keep_alive = version.eq_ignore_ascii_case("HTTP/1.1");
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
        } else if n.eq_ignore_ascii_case("transfer-encoding") {
            if v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        } else if n.eq_ignore_ascii_case("connection") {
            let lv = v.to_ascii_lowercase();
            if lv.contains("close") {
                keep_alive = false;
            } else if lv.contains("keep-alive") {
                keep_alive = true;
            }
        }
    }
    Some(ResponseFraming {
        hdr_end,
        status,
        content_length,
        chunked,
        keep_alive,
    })
}

/// Result of reading one response off a (possibly pooled) stream.
pub(super) struct ReadOutcome {
    pub(super) raw: Vec<u8>,
    pub(super) reusable: bool,
    pub(super) early_eof: bool,
}

/// Read exactly one framed HTTP/1.1 response from `stream`, stopping at the
/// exact frame boundary so Keep-Alive connections stay cleanly reusable.
pub(super) async fn read_framed<S: AsyncRead + Unpin>(
    stream: &mut S,
    method: &str,
    read_timeout: Duration,
    max_bytes: usize,
) -> Result<ReadOutcome, String> {
    let mut raw: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let mut framing: Option<ResponseFraming> = None;
    let head_req = method.eq_ignore_ascii_case("HEAD");

    loop {
        if framing.is_none() {
            framing = parse_framing(&raw);
        }
        if let Some(f) = &framing {
            let done_len = if head_req || status_has_no_body(f.status) {
                Some(f.hdr_end)
            } else if f.chunked {
                chunked_complete_end(&raw[f.hdr_end..]).map(|end| f.hdr_end + end)
            } else {
                f.content_length
                    .and_then(|n| f.hdr_end.checked_add(n))
                    .filter(|&need| raw.len() >= need)
            };
            if let Some(total) = done_len {
                let reusable = f.keep_alive && raw.len() == total;
                raw.truncate(total);
                return Ok(ReadOutcome {
                    raw,
                    reusable,
                    early_eof: false,
                });
            }
        }
        let n = tokio::time::timeout(read_timeout, stream.read(&mut chunk))
            .await
            .map_err(|_| "timed out reading response".to_string())?
            .map_err(|e| format!("read response failed: {e}"))?;
        if n == 0 {
            let early_eof = raw.is_empty();
            return Ok(ReadOutcome {
                raw,
                reusable: false,
                early_eof,
            });
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > max_bytes {
            return Err("response exceeds 32 MiB limit".to_string());
        }
    }
}

/// Write a Keep-Alive HTTP/1.1 request onto `stream`.
pub(super) async fn write_request<S: AsyncWrite + Unpin>(
    stream: &mut S,
    host: &str,
    token: Option<&str>,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Option<&str>,
) -> Result<(), String> {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: keep-alive\r\nAccept: application/json\r\n"
    );
    if let Some(tok) = token {
        request.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(ct) = content_type {
        request.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if let Some(payload) = body {
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| format!("write request failed: {e}"))?;
    if let Some(payload) = body {
        stream
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| format!("write request body failed: {e}"))?;
    }
    stream
        .flush()
        .await
        .map_err(|e| format!("flush failed: {e}"))
}
