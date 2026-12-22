//! Pre-compiled rustls client config + bounded HTTP/1.1 Keep-Alive connection
//! pool + exact Keep-Alive response framing reader for [`super::HttpJson`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;

use crate::framing::{
    chunked_complete_end, find_subsequence, parse_head_keepalive, status_has_no_body,
};

use super::{HttpError, KubeStream};

const MAX_IDLE_CONNS: usize = 8;
const IDLE_TTL: Duration = Duration::from_secs(30);

/// Pre-validated TLS connector + SNI server name built once at [`super::HttpJson`]
/// construction instead of re-parsing CA PEM and rebuilding `RootCertStore` on
/// every request.
pub(super) struct PreparedTls {
    pub(super) connector: tokio_rustls::TlsConnector,
    pub(super) server_name: rustls::pki_types::ServerName<'static>,
}

/// Validate CA PEM + host SNI and build a reusable [`PreparedTls`].
pub(super) fn compile_tls(host: &str, ca_pem: &[u8]) -> Result<PreparedTls, String> {
    let mut roots = rustls::RootCertStore::empty();
    let certs: Vec<_> = rustls_pemfile::certs(&mut &ca_pem[..])
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse server CA PEM: {e}"))?;
    if certs.is_empty() {
        return Err("server CA PEM contains no certificates".to_string());
    }
    for cert in certs {
        roots
            .add(cert)
            .map_err(|e| format!("load server CA cert: {e}"))?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol versions: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| format!("invalid TLS server name {host:?}: {e}"))?;
    Ok(PreparedTls {
        connector: tokio_rustls::TlsConnector::from(Arc::new(cfg)),
        server_name,
    })
}

struct IdleConn {
    stream: KubeStream,
    idle_since: Instant,
}

/// Bounded LIFO HTTP/1.1 Keep-Alive connection pool shared across clones of
/// an [`super::HttpJson`] endpoint.
#[derive(Clone, Default)]
pub(super) struct ConnPool {
    idle: Arc<Mutex<Vec<IdleConn>>>,
    hits: Arc<AtomicUsize>,
}

impl ConnPool {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Pop the most recently used non-expired idle connection, dropping any
    /// expired entries.
    pub(super) async fn take(&self) -> Option<KubeStream> {
        let now = Instant::now();
        let mut guard = self.idle.lock().await;
        while let Some(conn) = guard.pop() {
            if now.saturating_duration_since(conn.idle_since) < IDLE_TTL {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(conn.stream);
            }
        }
        None
    }

    /// Return a clean, reusable connection to the pool (up to `MAX_IDLE_CONNS`).
    pub(super) fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    pub(super) async fn put(&self, stream: KubeStream) {
        let now = Instant::now();
        let mut guard = self.idle.lock().await;
        guard.retain(|c| now.saturating_duration_since(c.idle_since) < IDLE_TTL);
        if guard.len() < MAX_IDLE_CONNS {
            guard.push(IdleConn {
                stream,
                idle_since: now,
            });
        }
    }
}

/// Runtime transport cache attached to [`super::HttpJson`]. Equality is ignored
/// so `HttpJson`'s `PartialEq` compares endpoint configuration cleanly.
#[derive(Clone, Default)]
pub(super) struct HttpTransport {
    pub(super) tls: Option<Arc<PreparedTls>>,
    pub(super) pool: ConnPool,
}

impl std::fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpTransport")
            .field("tls", &self.tls.is_some())
            .finish()
    }
}

impl PartialEq for HttpTransport {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for HttpTransport {}

/// Outcome of reading a single HTTP/1.1 response from a potentially pooled
/// stream. `early_eof` is true only when zero bytes arrived before EOF
/// (indicating a peer closed an idle Keep-Alive connection).
pub(super) struct KeepAliveRead {
    pub(super) raw: Vec<u8>,
    pub(super) reusable: bool,
    pub(super) early_eof: bool,
}

/// Read one complete HTTP/1.1 response without waiting for EOF when framing is
/// bounded (`Content-Length`, `Transfer-Encoding: chunked`, `HEAD`, `204`, `304`).
pub(super) async fn read_keepalive_response<S: AsyncRead + Unpin>(
    stream: &mut S,
    method: &str,
    read_timeout: Duration,
    max_bytes: usize,
) -> Result<KeepAliveRead, HttpError> {
    let mut raw: Vec<u8> = Vec::with_capacity(4096);
    let mut buf = [0u8; 8192];
    let mut head_parsed: Option<(usize, u16, Option<u64>, bool, bool)> = None;

    loop {
        if head_parsed.is_none() {
            if let Some(pos) = find_subsequence(&raw, b"\r\n\r\n") {
                let boundary = pos + 4;
                let (code, len, chunked, conn_close) = parse_head_keepalive(&raw[..boundary])?;
                head_parsed = Some((boundary, code, len, chunked, conn_close));
            }
        }
        if let Some((boundary, code, len, chunked, conn_close)) = head_parsed {
            if method == "HEAD" || status_has_no_body(code) {
                let reusable = !conn_close && raw.len() == boundary;
                return Ok(KeepAliveRead {
                    raw,
                    reusable,
                    early_eof: false,
                });
            }
            if chunked {
                if let Some(chunk_end) = chunked_complete_end(&raw[boundary..])? {
                    let exact = boundary + chunk_end;
                    let reusable = !conn_close && raw.len() == exact;
                    return Ok(KeepAliveRead {
                        raw,
                        reusable,
                        early_eof: false,
                    });
                }
            } else if let Some(cl) = len {
                let target = boundary.saturating_add(cl as usize);
                if raw.len() >= target {
                    let reusable = !conn_close && raw.len() == target;
                    return Ok(KeepAliveRead {
                        raw,
                        reusable,
                        early_eof: false,
                    });
                }
            }
        }

        let n = tokio::time::timeout(read_timeout, stream.read(&mut buf))
            .await
            .map_err(|_| HttpError::Io("timed out reading response".to_string()))?
            .map_err(|e| HttpError::Io(format!("read response: {e}")))?;
        if n == 0 {
            return Ok(KeepAliveRead {
                early_eof: raw.is_empty(),
                raw,
                reusable: false,
            });
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > max_bytes {
            return Err(HttpError::BadResponse(format!(
                "response exceeds {max_bytes}-byte limit"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::super::HttpJson;

    #[tokio::test]
    async fn keepalive_reuses_single_tcp_connection_and_handles_204_and_chunked() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = accepts.clone();

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let resp = if req.starts_with("GET /204 ") {
                            "HTTP/1.1 204 No Content\r\n\r\n".to_string()
                        } else if req.starts_with("GET /chunked ") {
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"ok\":1}\r\n0\r\n\r\n"
                                .to_string()
                        } else if req.starts_with("GET /close ") {
                            let body = r#"{"closed":true}"#;
                            let r = format!(
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(r.as_bytes()).await;
                            return;
                        } else {
                            let body = r#"{"ok":true}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        };
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let client = HttpJson::parse_url(&format!("http://{addr}"))
            .unwrap()
            .with_read_timeout(Duration::from_secs(2));

        // 5 standard Content-Length + 204 + chunked MUST all share 1 TCP connection
        // and return immediately without waiting for EOF.
        for _ in 0..5 {
            let (code, body) = client.get_json("/ok").await.unwrap();
            assert_eq!(code, 200);
            assert_eq!(body["ok"], true);
        }
        let (code, body) = client.get_json("/204").await.unwrap();
        assert_eq!(code, 204);
        assert!(body.is_null());
        let (code, body) = client.get_json("/chunked").await.unwrap();
        assert_eq!(code, 200);
        assert_eq!(body["ok"], 1);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "all 7 Keep-Alive requests must reuse a single TCP connection"
        );

        // Connection: close response must not return socket to pool; next call dials fresh.
        let (code, body) = client.get_json("/close").await.unwrap();
        assert_eq!(code, 200);
        assert_eq!(body["closed"], true);
        let (code, _) = client.get_json("/ok").await.unwrap();
        assert_eq!(code, 200);
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        srv.abort();
    }

    #[tokio::test]
    async fn keepalive_retries_transparently_when_server_closes_idle_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = accepts.clone();

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let conn_no = accepts_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = sock.read(&mut buf).await {
                        if n == 0 {
                            return;
                        }
                        let body = format!(r#"{{"conn":{conn_no}}}"#);
                        // First connection advertises keep-alive (no Connection: close)
                        // then immediately closes to simulate server idle eviction!
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                        if conn_no == 0 {
                            drop(sock);
                        } else {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    }
                });
            }
        });

        let client = HttpJson::parse_url(&format!("http://{addr}"))
            .unwrap()
            .with_read_timeout(Duration::from_secs(2));

        let (c1, b1) = client.get_json("/first").await.unwrap();
        assert_eq!((c1, b1["conn"].as_u64()), (200, Some(0)));
        // Give the server task a moment to drop the first socket while it sits idle in pool.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (c2, b2) = client.get_json("/second").await.unwrap();
        assert_eq!((c2, b2["conn"].as_u64()), (200, Some(1)));
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        srv.abort();
    }
}
