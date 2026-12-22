//! Streaming HTTP/1.1 Kubernetes Watch client over `TransportPool` (Round-5 B46).
//!
//! Reuses `HttpClient`'s pre-compiled TLS connector and Bearer token to stream
//! NDJSON watch events (`{"type":"MODIFIED","object":{...}}\n`) incrementally
//! over `Transfer-Encoding: chunked` or raw HTTP bodies, enforcing a strict
//! caller-supplied `deadline` on every dial, write, and read.

use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use crate::http_pool::{parse_framing, ClientStream, TransportPool};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Result of opening a watch stream request.
pub(crate) enum WatchOpen {
    /// `200 OK` streaming body ready to decode events incrementally.
    Stream(WatchStream),
    /// Non-200 response `(status_code, json_body_or_null)`.
    Status(u16, Value),
}

/// Transport-level failure while opening a watch stream.
pub(crate) enum WatchOpenError {
    TimedOut,
    Transport(String),
}

/// One decoded item from a [`WatchStream`].
pub(crate) enum WatchItem {
    /// Valid Kubernetes watch envelope `{"type": "...", "object": {...}}`.
    Event { event_type: String, object: Value },
    /// Response body was not a Kubernetes watch envelope (e.g. legacy server
    /// that ignored `?watch=1` and returned a plain object).
    NonWatch,
    /// Clean end-of-stream (chunked terminator or peer EOF).
    Eof,
    /// Caller deadline expired before the next event arrived.
    TimedOut,
}

#[derive(Clone, Copy)]
enum ChunkState {
    SizeLine,
    Data(usize),
    TrailerCrLf,
    Done,
}

/// Incremental HTTP/1.1 watch stream reader.
pub(crate) struct WatchStream {
    stream: ClientStream,
    chunked: bool,
    remaining_len: Option<usize>,
    raw_buf: Vec<u8>,
    line_buf: Vec<u8>,
    chunk_state: ChunkState,
    eof: bool,
}

async fn await_budget<F, T>(deadline: Option<Instant>, fut: F) -> Result<T, ()>
where
    F: std::future::Future<Output = T>,
{
    match deadline {
        Some(d) => {
            if Instant::now() >= d {
                return Err(());
            }
            tokio::time::timeout_at(d, fut).await.map_err(|_| ())
        }
        None => Ok(fut.await),
    }
}

/// Open a streaming `GET <path>` watch request using `pool` + optional Bearer token.
pub(crate) async fn open_watch(
    pool: &TransportPool,
    host: &str,
    port: u16,
    token: Option<&str>,
    path: &str,
    deadline: Option<Instant>,
) -> Result<WatchOpen, WatchOpenError> {
    let connect_budget = match deadline {
        Some(d) => {
            let rem = d.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(WatchOpenError::TimedOut);
            }
            rem.min(DEFAULT_CONNECT_TIMEOUT)
        }
        None => DEFAULT_CONNECT_TIMEOUT,
    };
    let mut stream = pool.dial(host, port, connect_budget).await.map_err(|e| {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            WatchOpenError::TimedOut
        } else {
            WatchOpenError::Transport(e)
        }
    })?;

    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");

    await_budget(deadline, async {
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write watch request failed: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("flush watch request failed: {e}"))
    })
    .await
    .map_err(|()| WatchOpenError::TimedOut)?
    .map_err(WatchOpenError::Transport)?;

    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let hdr_deadline = deadline.or_else(|| Some(Instant::now() + DEFAULT_HEADER_TIMEOUT));
    let framing = loop {
        if let Some(f) = parse_framing(&raw) {
            break f;
        }
        if raw.len() > MAX_HEADER_BYTES {
            return Err(WatchOpenError::Transport(
                "watch response headers exceed 64 KiB".to_string(),
            ));
        }
        let read_res = await_budget(hdr_deadline, stream.read(&mut tmp)).await;
        let n = match read_res {
            Err(()) => {
                return if deadline.is_some() {
                    Err(WatchOpenError::TimedOut)
                } else {
                    Err(WatchOpenError::Transport(
                        "timed out reading watch response headers".to_string(),
                    ))
                };
            }
            Ok(Err(e)) => {
                return Err(WatchOpenError::Transport(format!(
                    "read watch response headers failed: {e}"
                )));
            }
            Ok(Ok(n)) => n,
        };
        if n == 0 {
            return Err(WatchOpenError::Transport(
                "watch stream closed before response headers".to_string(),
            ));
        }
        raw.extend_from_slice(&tmp[..n]);
    };

    let body_prefix = raw[framing.hdr_end..].to_vec();
    if framing.status != 200 {
        let mut body = body_prefix;
        while body.len() < 64 * 1024 {
            let Ok(Ok(n)) = await_budget(hdr_deadline, stream.read(&mut tmp)).await else {
                break;
            };
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        let val = serde_json::from_slice(&body).unwrap_or(Value::Null);
        return Ok(WatchOpen::Status(framing.status, val));
    }

    let mut ws = WatchStream {
        stream,
        chunked: framing.chunked,
        remaining_len: if framing.chunked {
            None
        } else {
            framing.content_length
        },
        raw_buf: Vec::new(),
        line_buf: Vec::new(),
        chunk_state: ChunkState::SizeLine,
        eof: false,
    };
    ws.ingest(&body_prefix)?;
    Ok(WatchOpen::Stream(ws))
}

impl WatchStream {
    fn ingest(&mut self, bytes: &[u8]) -> Result<(), WatchOpenError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if !self.chunked {
            let take = match self.remaining_len {
                Some(rem) => bytes.len().min(rem),
                None => bytes.len(),
            };
            self.line_buf.extend_from_slice(&bytes[..take]);
            if let Some(rem) = &mut self.remaining_len {
                *rem = rem.saturating_sub(take);
                if *rem == 0 {
                    self.eof = true;
                }
            }
            return Ok(());
        }
        self.raw_buf.extend_from_slice(bytes);
        self.decode_chunks()
    }

    fn decode_chunks(&mut self) -> Result<(), WatchOpenError> {
        loop {
            match self.chunk_state {
                ChunkState::Done => {
                    self.eof = true;
                    return Ok(());
                }
                ChunkState::SizeLine => {
                    let Some(pos) = self.raw_buf.windows(2).position(|w| w == b"\r\n") else {
                        return Ok(());
                    };
                    let line = std::str::from_utf8(&self.raw_buf[..pos]).map_err(|_| {
                        WatchOpenError::Transport("non-UTF-8 chunk size line".to_string())
                    })?;
                    let hex = line.split(';').next().unwrap_or("").trim();
                    let size = usize::from_str_radix(hex, 16).map_err(|_| {
                        WatchOpenError::Transport(format!("invalid chunk size {hex:?}"))
                    })?;
                    self.raw_buf.drain(..pos + 2);
                    if size == 0 {
                        self.chunk_state = ChunkState::Done;
                        self.eof = true;
                        return Ok(());
                    }
                    self.chunk_state = ChunkState::Data(size);
                }
                ChunkState::Data(rem) => {
                    if self.raw_buf.is_empty() {
                        return Ok(());
                    }
                    let take = self.raw_buf.len().min(rem);
                    self.line_buf.extend_from_slice(&self.raw_buf[..take]);
                    self.raw_buf.drain(..take);
                    if take == rem {
                        self.chunk_state = ChunkState::TrailerCrLf;
                    } else {
                        self.chunk_state = ChunkState::Data(rem - take);
                    }
                }
                ChunkState::TrailerCrLf => {
                    if self.raw_buf.len() < 2 {
                        return Ok(());
                    }
                    if &self.raw_buf[..2] != b"\r\n" {
                        return Err(WatchOpenError::Transport(
                            "malformed chunked trailer".to_string(),
                        ));
                    }
                    self.raw_buf.drain(..2);
                    self.chunk_state = ChunkState::SizeLine;
                }
            }
        }
    }

    fn pop_line(&mut self) -> Option<Vec<u8>> {
        if let Some(nl) = self.line_buf.iter().position(|&b| b == b'\n') {
            let line = self.line_buf[..nl].to_vec();
            self.line_buf.drain(..=nl);
            return Some(line);
        }
        if self.eof && !self.line_buf.is_empty() {
            return Some(std::mem::take(&mut self.line_buf));
        }
        None
    }

    /// Read the next watch event line, bounded strictly by `deadline`.
    pub(crate) async fn next_item(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<WatchItem, String> {
        let mut tmp = [0u8; 4096];
        loop {
            while let Some(line) = self.pop_line() {
                let trimmed = line
                    .iter()
                    .copied()
                    .skip_while(|b| b.is_ascii_whitespace())
                    .collect::<Vec<_>>();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_slice::<Value>(&trimmed) else {
                    return Ok(WatchItem::NonWatch);
                };
                if let (Some(ty), Some(obj)) = (val["type"].as_str(), val.get("object")) {
                    if obj.is_object() {
                        return Ok(WatchItem::Event {
                            event_type: ty.to_string(),
                            object: obj.clone(),
                        });
                    }
                }
                return Ok(WatchItem::NonWatch);
            }
            if self.eof {
                return Ok(WatchItem::Eof);
            }
            if self.line_buf.len() > MAX_LINE_BYTES {
                return Err("watch event line exceeds 16 MiB limit".to_string());
            }
            let n = match await_budget(deadline, self.stream.read(&mut tmp)).await {
                Err(()) => return Ok(WatchItem::TimedOut),
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(format!("read watch stream failed: {e}")),
            };
            if n == 0 {
                self.eof = true;
                continue;
            }
            self.ingest(&tmp[..n]).map_err(|e| match e {
                WatchOpenError::TimedOut => "watch stream timed out".to_string(),
                WatchOpenError::Transport(m) => m,
            })?;
        }
    }
}
